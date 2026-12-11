//! Turning marked paths into deletions, safely.
//!
//! Three things matter here, in this order: never remove something the user did
//! not point at, never descend into a different filesystem, and always be able
//! to say what happened.
//!
//! Two mechanisms are offered:
//!
//! * [`RemovalMode::Permanent`] — `rm -rf --one-file-system` semantics,
//!   implemented here rather than by shelling out, so no path ever reaches a
//!   shell and no filename can be misread as an option.
//! * [`RemovalMode::Trash`] — move to the desktop trash. On macOS that is
//!   always the system Trash, through `NSFileManager`, and on Windows the
//!   Recycle Bin. Elsewhere it is `trash-put`, then `gio trash`, then a
//!   built-in XDG implementation. The backend is detected once and named in
//!   the UI so the user knows what actually happens.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;

use crate::i18n::Locale;
use crate::identity::HostIdentity;
use crate::remote::Header;
use crate::scan::{ScanOptions, scan};
use crate::tool_cleaner::{
    StdToolCommandRunner, ToolCleanOutcome, ToolCleanerAdapter, ToolCleanerEnv,
    ToolCleanerFactory, ToolCleanerOs, ToolCommandRunner,
};
use crate::trash_adapter::{
    ALREADY_IN_TRASH_REASON, TrashAdapter, TrashAdapterFactory,
    TrashDisposition, TrashEnv, TrashOs,
};

/// Guard reason when a target touches or contains container runtime storage.
pub const CONTAINER_STORAGE_REASON: &str = "Docker/容器底层存储文件由守护进程管理，直接删除会丢失所有容器与数据卷；请使用 Docker 专项清理";

/// Guard reason when a target is a tool-home root holding binaries, global
/// packages, or credentials rather than a standalone cache subdirectory.
pub const TOOL_HOME_ROOT_REASON: &str = "This directory holds installed tool binaries, global packages, or credentials; mark its cache subdirectory (e.g. store, registry/cache, install/cache) instead";

/// One path the user asked to remove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub path: PathBuf,
    /// Bytes measured when the path was marked; used for the projection.
    pub bytes: u64,
    pub is_dir: bool,
    pub hidden: bool,
}

/// How a removal should be carried out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemovalMode {
    /// Delete now. Not recoverable.
    #[default]
    Permanent,
    /// Move to the desktop trash so the removal can be undone.
    Trash,
}

impl RemovalMode {
    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized action label for this removal mode.
    #[must_use]
    pub const fn label_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::Permanent, Locale::En) => "Delete permanently",
            (Self::Permanent, Locale::Zh) => "永久删除",
            (Self::Permanent, Locale::Ja) => "完全に削除",
            (Self::Permanent, Locale::Ko) => "영구 삭제",
            (Self::Trash, Locale::En) => "Move to trash",
            (Self::Trash, Locale::Zh) => "移至废纸篓",
            (Self::Trash, Locale::Ja) => "ゴミ箱へ移動",
            (Self::Trash, Locale::Ko) => "휴지통으로 이동",
        }
    }

    pub const fn detail(self) -> &'static str {
        self.detail_in(Locale::En)
    }

    /// Localized explanation of this removal mode's behaviour.
    #[must_use]
    pub const fn detail_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::Permanent, Locale::En) => "rm -rf: unrecoverable",
            (Self::Permanent, Locale::Zh) => "直接从磁盘抹除：不可恢复",
            (Self::Permanent, Locale::Ja) => "完全削除：復元できません",
            (Self::Permanent, Locale::Ko) => "즉시 삭제: 복구할 수 없음",
            (Self::Trash, Locale::En) => {
                "recoverable until the trash is emptied"
            }
            (Self::Trash, Locale::Zh) => "在清空废纸篓前可恢复",
            (Self::Trash, Locale::Ja) => "ゴミ箱を空にするまで復元可能",
            (Self::Trash, Locale::Ko) => "휴지통을 비우기 전까지 복구 가능",
        }
    }
}

/// A target that will not be touched, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub path: PathBuf,
    pub reason: String,
}

/// The work a [`RemovalMode`] will actually do.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// Targets to act on, with any target contained in another removed first.
    pub targets: Vec<Target>,
    /// Marked paths covered by a target above; reported, not acted on.
    pub covered: Vec<Target>,
    /// Marked paths that must not be touched.
    pub blocked: Vec<Blocked>,
    /// The scanned root the targets were judged against.
    pub root: PathBuf,
    /// Bytes the targets free on `root`'s volume; see [`Self::reclaim`].
    reclaim: u64,
    /// Bytes the targets free on other volumes; see [`Self::foreign`].
    foreign: u64,
}

impl Plan {
    pub fn bytes(&self) -> u64 {
        self.targets.iter().map(|target| target.bytes).sum()
    }

    /// Bytes the targets free on the volume `root` is on: the only ones the
    /// free space meter may add to that volume's projection.
    ///
    /// [`Self::bytes`] counts every target, which is what a delete list
    /// wants. A mark on another volume — `-X` crosses filesystems, and a
    /// disk mounted under the root can be marked — gives its space back
    /// there, so projecting it here would lend one disk another's bytes.
    pub const fn reclaim(&self) -> u64 {
        self.reclaim
    }

    /// Bytes the targets free on other volumes, which the meter leaves out.
    pub const fn foreign(&self) -> u64 {
        self.foreign
    }

    /// Bytes whose volume could not be told: no saving is claimed for them
    /// either, since a projection the meter cannot stand behind is worse
    /// than a smaller one.
    pub fn unattributed(&self) -> u64 {
        self.bytes().saturating_sub(self.reclaim + self.foreign)
    }

    pub const fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
}

/// Build the plan for `targets`, which must all live under `root`.
///
/// Paths outside `root` are blocked rather than removed: the tree the user was
/// looking at is the only thing they consented to act on.
pub fn plan(targets: &[Target], root: &Path) -> Plan {
    plan_for_mode(targets, root, RemovalMode::Permanent)
}

/// Build the plan for `targets` under `root` for a specific [`RemovalMode`].
pub fn plan_for_mode(
    targets: &[Target],
    root: &Path,
    mode: RemovalMode,
) -> Plan {
    let adapter = TrashAdapterFactory::create();
    let env = TrashEnv::current();
    plan_against(targets, root, mode, &mount_points(), adapter.as_ref(), &env)
}

/// Build the plan using an explicit [`TrashAdapter`] and [`TrashEnv`], for
/// cross-OS testing.
pub fn plan_with_trash_adapter(
    targets: &[Target],
    root: &Path,
    mode: RemovalMode,
    adapter: &dyn TrashAdapter,
    env: &TrashEnv,
) -> Plan {
    plan_against(targets, root, mode, &mount_points(), adapter, env)
}

/// Whether `path` resolves to a trash container or item inside one on the
/// current OS.
pub fn is_trash_target(path: &Path) -> bool {
    let adapter = TrashAdapterFactory::create();
    let env = TrashEnv::current();
    let mounts = mount_points();
    adapter
        .classify(&normalize(path), &env, &mounts.points)
        .is_trash()
}

/// [`plan_for_mode`] against a given read of the mount table, for testing.
///
/// One read answers both what may be removed and which volume each target's
/// bytes belong to, so the projection cannot be built from a state of the
/// machine the guards never saw.
fn plan_against(
    targets: &[Target],
    root: &Path,
    mode: RemovalMode,
    mounts: &MountTable,
    adapter: &dyn TrashAdapter,
    env: &TrashEnv,
) -> Plan {
    let root = normalize(root);
    let mut plan = Plan {
        root: root.clone(),
        ..Plan::default()
    };
    let mut accepted: Vec<Target> = Vec::new();

    if targets.is_empty() {
        return plan;
    }
    // Once per plan, not per target: the review screen plans every frame.
    let home = env.home.as_deref().map(Home::of);
    let real_root = fs::canonicalize(host_syscall_path(&root)).ok();

    for target in targets {
        let path = normalize(&target.path);
        let reason =
            refuse(&path, &root, home.as_ref(), &mounts.points, &mounts.media)
                .or_else(|| {
                    linked(&path, &root, real_root.as_deref(), home.as_ref())
                })
                .or_else(|| {
                    match adapter.classify(&path, env, &mounts.points) {
                        TrashDisposition::NotTrash => None,
                        TrashDisposition::BlockedAlways(reason) => {
                            Some(reason.to_owned())
                        }
                        TrashDisposition::Container(_)
                        | TrashDisposition::Entry { .. } => (mode
                            == RemovalMode::Trash)
                            .then(|| ALREADY_IN_TRASH_REASON.to_owned()),
                    }
                });
        if let Some(reason) = reason {
            plan.blocked.push(Blocked {
                path: target.path.clone(),
                reason,
            });
            continue;
        }
        accepted.push(Target {
            path,
            ..target.clone()
        });
    }

    // A path inside another target is removed with it. Keep the outer one and
    // report the inner one so the review screen can explain the nesting.
    accepted.sort_by(|left, right| left.path.cmp(&right.path));
    let mut outer: Vec<Target> = Vec::new();
    for target in accepted {
        if outer
            .iter()
            .any(|candidate| within(&target.path, &candidate.path))
        {
            plan.covered.push(target);
        } else {
            outer.push(target);
        }
    }
    plan.targets = outer;

    // Which volume each target's bytes come back to. Only what comes back to
    // the scanned volume may be shown against its free space.
    for target in &plan.targets {
        let bytes = target.bytes;
        match crate::space::attribution(
            mounts.mounts.as_deref(),
            &plan.root,
            &target.path,
        ) {
            crate::space::Attribution::Scanned => plan.reclaim += bytes,
            crate::space::Attribution::Other => plan.foreign += bytes,
            crate::space::Attribution::Unknown => {}
        }
    }
    plan
}

/// Trees the operating system owns. A whole-disk scan shows them, because
/// they are part of what fills the disk, but files there belong to packages
/// and removing them by hand breaks the system; pacman, paccache,
/// `journalctl --vacuum` or `brew cleanup` are the right tools. Refused even
/// where permissions would allow it, and even inside them.
///
/// One list for every platform: a macOS tree never exists on Linux, and the
/// other way round, so the extra entries cost nothing. On macOS `/etc`,
/// `/var` and `/tmp` are links into `/private`, which a whole-disk scan
/// reaches by its real name. `/Applications` is left out on purpose: moving
/// an app to the Trash is how macOS uninstalls it, and the apps macOS ships
/// live on the read-only system volume anyway.
#[cfg(not(windows))]
const SYSTEM_TREES: [&str; 24] = [
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib64",
    "/lib32",
    "/libx32",
    "/nix/store",
    "/gnu/store",
    "/proc",
    "/run",
    "/sbin",
    "/sys",
    "/usr",
    "/var/lib",
    "/efi",
    // Homebrew on Linux, where it lives outside every user's home.
    "/home/linuxbrew/.linuxbrew",
    // macOS.
    "/System",
    "/Library",
    "/private",
    "/cores",
    "/opt/homebrew",
    "/Network",
];

/// How the guards compare paths: lexically normalized, and where the
/// platform has more than one spelling for a place, in one of them.
///
/// macOS reaches the same directory under two names — `/Users/x` and
/// `/System/Volumes/Data/Users/x` — and its disks ignore case by default, so
/// `/library/caches` is `/Library/Caches`. Windows ignores case too, and
/// `\\?\C:\` is `C:\`. A guard that compared the spelling would be passed by
/// the other one. Only for judging: what is removed is always the path as
/// marked.
pub(crate) fn guard_key(path: &Path) -> PathBuf {
    if cfg!(windows) {
        return windows_key(&normalize(path));
    }
    guard_key_for(path, cfg!(target_os = "macos"))
}

pub(crate) fn host_syscall_path(path: &Path) -> PathBuf {
    crate::removal_adapter::RemovalAdapterFactory::create().syscall_path(path)
}

pub(crate) fn guard_key_for(path: &Path, macos: bool) -> PathBuf {
    let path = normalize(path);
    if !macos {
        return path;
    }
    // The Data volume's own root stays as it is: it is under /System.
    let path = match path.strip_prefix(crate::space::MACOS_DATA_VOLUME) {
        Ok(rest) if !rest.as_os_str().is_empty() => Path::new("/").join(rest),
        _ => path,
    };
    PathBuf::from(path.to_string_lossy().to_lowercase())
}

#[cfg(windows)]
fn windows_key(path: &Path) -> PathBuf {
    crate::windows::guard_key(path)
}

#[cfg(not(windows))]
fn windows_key(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// `path` is `base` or inside it, by whole components, as the guards
/// compare them.
fn within(path: &Path, base: &Path) -> bool {
    guard_key(path).starts_with(guard_key(base))
}

/// The system trees with their guard keys, computed once: the review screen
/// plans on every frame, for every mark.
fn system_tree_keys() -> &'static [(String, PathBuf)] {
    static KEYS: std::sync::LazyLock<Vec<(String, PathBuf)>> =
        std::sync::LazyLock::new(|| {
            system_trees()
                .into_iter()
                .map(|tree| {
                    let key = guard_key(&tree);
                    (tree.display().to_string(), key)
                })
                .collect()
        });
    &KEYS
}

#[cfg(not(windows))]
fn system_trees() -> Vec<PathBuf> {
    SYSTEM_TREES.iter().map(PathBuf::from).collect()
}

/// [`SYSTEM_TREES`] on Windows: Windows itself, installed programs and
/// their machine-wide data, and what Windows keeps at the top of its drive
/// for restore points, recovery and booting. Taken from the environment, so
/// a system elsewhere is still recognized, and the usual places on the
/// system drive besides.
#[cfg(windows)]
fn system_trees() -> Vec<PathBuf> {
    let drive = system_drive();
    let mut trees: Vec<PathBuf> = [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ]
    .into_iter()
    .filter_map(std::env::var_os)
    .map(PathBuf::from)
    // An empty or relative value would match too much or nothing at all.
    .filter(|tree| tree.is_absolute())
    .collect();
    trees.extend(
        [
            "Windows",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "System Volume Information",
            "Recovery",
            "Boot",
            "bootmgr",
            // Windows' memory: turned off in Settings (`powercfg /h off` for
            // hibernation), never deleted by hand.
            "pagefile.sys",
            "hiberfil.sys",
            "swapfile.sys",
        ]
        .map(|name| drive.join(name)),
    );
    trees
}

/// The root of the drive Windows runs from, such as `C:\`.
#[cfg(windows)]
fn system_drive() -> PathBuf {
    let mut drive =
        std::env::var_os("SystemDrive").unwrap_or_else(|| "C:".into());
    // `C:` alone is the current directory on C:, not its root.
    drive.push(r"\");
    PathBuf::from(drive)
}

/// What to use instead, said when a system tree is refused.
#[cfg(not(windows))]
const SYSTEM_TOOLS: &str = "remove it with the tool that installed it";

#[cfg(windows)]
const SYSTEM_TOOLS: &str = "use Settings, or the program's own uninstaller";

/// The system tree the path keyed `key` is in, if any. The home directory is
/// never system, wherever it lives.
fn system_tree(key: &Path, home: Option<&Path>) -> Option<&'static str> {
    if home.is_some_and(|home| key.starts_with(home)) {
        return None;
    }
    system_tree_keys()
        .iter()
        .find(|(_, tree)| key.starts_with(tree))
        .map(|(name, _)| name.as_str())
}

/// A system tree strictly inside the path keyed `key`: removing `/opt` takes
/// `/opt/homebrew` with it, and `/var` takes `/var/lib`.
fn system_tree_below(key: &Path) -> Option<&'static str> {
    system_tree_keys()
        .iter()
        .find(|(_, tree)| tree != key && tree.starts_with(key))
        .map(|(name, _)| name.as_str())
}

/// The home directory, as the guards compare it: by key, and by identity.
#[derive(Debug)]
struct Home {
    key: PathBuf,
    /// The key of the path with every link resolved: `/home` may be a link
    /// to `/data/home`, and a scan of `/data` then shows home under a
    /// spelling [`Self::key`] does not match.
    real: Option<PathBuf>,
    /// Device and inode (volume and file id on Windows), so a spelling
    /// [`guard_key`] cannot fold still matches.
    id: Option<(u64, u64)>,
}

impl Home {
    fn of(path: &Path) -> Self {
        Self {
            key: guard_key(path),
            real: fs::canonicalize(path).ok().map(|real| guard_key(&real)),
            id: identity(path, true),
        }
    }
}

fn refuse(
    path: &Path,
    root: &Path,
    home: Option<&Home>,
    mounts: &[PathBuf],
    media: &[PathBuf],
) -> Option<String> {
    let key = guard_key(path);
    let root_key = guard_key(root);
    let home_key = home.map(|home| home.key.as_path());
    if path.parent().is_none() {
        return Some("the filesystem root cannot be removed".into());
    }
    if key == root_key {
        return Some("the scanned root cannot be removed".into());
    }
    if cfg!(windows)
        && let Some(name) = path.components().find_map(|part| match part {
            Component::Normal(name) => {
                misread_by_win32(&name.to_string_lossy()).then_some(name)
            }
            _ => None,
        })
    {
        return Some(format!(
            "Windows would read {} as a different name, and remove that",
            name.display()
        ));
    }
    if home_key.is_some_and(|home| key == home)
        || home
            .and_then(|home| home.id)
            .is_some_and(|id| identity(path, false) == Some(id))
    {
        return Some("the home directory cannot be removed".into());
    }
    // On Linux `/home` is usually a mount point of its own and refused as
    // one; on macOS `/Users` is on the same volume as `/`, and removing it
    // would empty the home directory before failing on `/Users` itself.
    if home_key.is_some_and(|home| home.starts_with(&key)) {
        return Some("it contains the home directory".into());
    }
    // Elevated through another account's credentials, home is that admin's,
    // and the user's own profile is just another folder; elevation opens
    // every other profile too. So on Windows each directory in the profiles
    // folder (`C:\Users\tobi`, `Public`, `Default`) is refused, taken from
    // Windows and not from home, whose parent could be anything. What is
    // inside a profile stays removable, as under one's own home.
    if profiles_key().is_some_and(|profiles| is_profile(path, &key, profiles)) {
        return Some("a user profile cannot be removed".into());
    }
    // By spelling too: the Data volume's root keeps its name as a key, while
    // everything under it is keyed as under `/`.
    if !key.starts_with(&root_key) && !path.starts_with(root) {
        return Some("outside the scanned root".into());
    }
    let container_roots = local_container_storage_roots(home_key);
    if container_roots.iter().any(|base| key.starts_with(base))
        || (cfg!(windows) && is_windows_docker_vhdx(&key.to_string_lossy()))
    {
        return Some(CONTAINER_STORAGE_REASON.to_owned());
    }
    if let Some(system) = system_tree(&key, home_key)
        && !(system == "/run"
            && on_media(&key, mounts, media)
            && fs::canonicalize(path).is_ok_and(|real| real == path))
    {
        return Some(format!(
            "part of the system under {system}: {SYSTEM_TOOLS}"
        ));
    }
    if let Some(system) = system_tree_below(&key) {
        return Some(format!(
            "it contains {system}, which is part of the system"
        ));
    }
    if container_roots
        .iter()
        .any(|base| base != &key && base.starts_with(&key))
    {
        return Some(CONTAINER_STORAGE_REASON.to_owned());
    }
    let tool_roots = local_tool_home_keys(home_key);
    if tool_roots
        .iter()
        .any(|troot| key == *troot || troot.starts_with(&key))
    {
        return Some(TOOL_HOME_ROOT_REASON.to_owned());
    }
    if mounts.contains(&key) || is_mount_point(path) {
        return Some(
            "a mount point: removing it would cross onto another filesystem"
                .into(),
        );
    }
    if let Some(mount) = mount_below(&key, mounts) {
        return Some(format!(
            "{} is mounted inside it: removing it would reach into another \
             filesystem",
            mount.display()
        ));
    }
    None
}

fn local_container_storage_roots(home_key: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if cfg!(target_os = "macos") {
        if let Some(home) = home_key {
            roots.push(
                home.join("library/containers/com.docker.docker/data/vms"),
            );
            roots.push(home.join("orbstack"));
            roots.push(home.join(".colima"));
            roots.push(home.join(".lima"));
        }
    } else if cfg!(windows) {
        if let Some(home) = home_key {
            roots.push(home.join(r"appdata\local\docker\wsl\data"));
            roots.push(home.join(r"appdata\local\docker\wsl\disk"));
        }
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local_appdata);
            if base.is_absolute() {
                roots.push(guard_key(&base.join(r"Docker\wsl\data")));
                roots.push(guard_key(&base.join(r"Docker\wsl\disk")));
            }
        }
    } else {
        roots.push(PathBuf::from("/var/lib/docker"));
        roots.push(PathBuf::from("/var/lib/containerd"));
        if let Some(home) = home_key {
            roots.push(home.join(".local/share/docker"));
            roots.push(home.join(".local/share/containers/storage"));
        }
    }
    roots
}

fn push_abs_guard_key(roots: &mut Vec<PathBuf>, candidate: &Path) {
    if candidate.is_absolute() {
        let key = guard_key(candidate);
        if !roots.contains(&key) {
            roots.push(key);
        }
    }
}

fn local_tool_home_keys(home_key: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home_key {
        for sub in [".cargo", ".bun"] {
            let key = home.join(sub);
            if !roots.contains(&key) {
                roots.push(key);
            }
        }
        let pnpm_default = if cfg!(target_os = "macos") {
            home.join("library/pnpm")
        } else if cfg!(windows) {
            home.join(r"appdata\local\pnpm")
        } else {
            home.join(".local/share/pnpm")
        };
        if !roots.contains(&pnpm_default) {
            roots.push(pnpm_default);
        }
    }
    for env_key in ["PNPM_HOME", "CARGO_HOME", "BUN_INSTALL"] {
        if let Some(val) = std::env::var_os(env_key) {
            push_abs_guard_key(&mut roots, Path::new(&val));
        }
    }
    if cfg!(windows) {
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local_appdata);
            if base.is_absolute() {
                push_abs_guard_key(&mut roots, &base.join("pnpm"));
            }
        }
    } else if !cfg!(target_os = "macos")
        && let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME")
    {
        let base = PathBuf::from(xdg_data);
        if base.is_absolute() {
            push_abs_guard_key(&mut roots, &base.join("pnpm"));
        }
    }
    roots
}

fn is_windows_docker_vhdx(key_lower: &str) -> bool {
    let lower = key_lower.to_ascii_lowercase();
    Path::new(&lower)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("vhdx"))
        && lower.contains(r"\docker\wsl\")
}

/// A name Win32 reads as some other one. It strips trailing dots and
/// spaces, so `C:\Users.` opens `C:\Users`; it reads `NUL` or `COM1` in
/// any directory as a device; and after a colon comes a stream of another
/// file. NTFS keeps such names when they arrive through `\\?\` or WSL,
/// and the scan lists them as stored, but the trash and the removal open
/// them through Win32.
fn misread_by_win32(name: &str) -> bool {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    if name.ends_with(['.', ' ']) || name.contains(':') {
        return true;
    }
    // `nul.txt` was a device too, before Windows 11: refused either way.
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_lowercase();
    let numbered = ["com", "lpt"].iter().any(|device| {
        stem.strip_prefix(device).is_some_and(|number| {
            matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8")
                || matches!(number, "9" | "\u{b9}" | "\u{b2}" | "\u{b3}")
        })
    });
    numbered || DEVICES.contains(&stem.as_str())
}

/// Why `path`, inside `root` as spelled, is somewhere else in fact, if it
/// is. The guards compare spellings, and a link or junction on the way
/// down makes a spelling inside the root name something outside it: the
/// trash, and removal on Windows, follow it. Links above the root are the
/// user's own choice of root, so the real path is compared with the real
/// root. The home directory is looked for again by real path, too.
///
/// Anything that cannot be resolved passes: the removal of a path that is
/// gone fails on its own.
fn linked(
    path: &Path,
    root: &Path,
    real_root: Option<&Path>,
    home: Option<&Home>,
) -> Option<String> {
    let (parent, name) = (path.parent()?, path.file_name()?);
    let real = guard_key(
        &fs::canonicalize(host_syscall_path(parent)).ok()?.join(name),
    );
    if let (Some(real_root), Ok(rest)) = (real_root, path.strip_prefix(root))
        && real != guard_key(&real_root.join(rest))
    {
        return Some(format!(
            "reached through a link: it is really {}",
            real.display()
        ));
    }
    if home
        .and_then(|home| home.real.as_ref())
        .is_some_and(|home| home.starts_with(&real))
    {
        return Some("it contains the home directory".into());
    }
    None
}

/// `(device, inode)`: what makes two spellings one directory entry.
/// `follow` decides whether a symlink at `path` answers for itself or for
/// what it points to.
#[cfg(unix)]
fn identity(path: &Path, follow: bool) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = if follow {
        fs::metadata(path)
    } else {
        fs::symlink_metadata(path)
    };
    meta.ok().map(|meta| (meta.dev(), meta.ino()))
}

/// `(volume serial, file id)`. Always what a link leads to: a junction to
/// the home directory is refused as the home directory, which is only ever
/// too careful.
#[cfg(windows)]
fn identity(path: &Path, _follow: bool) -> Option<(u64, u64)> {
    crate::windows::identity(path)
}

#[cfg(not(any(unix, windows)))]
const fn identity(_path: &Path, _follow: bool) -> Option<(u64, u64)> {
    None
}

/// How long a read of the mount table is used before it is read again. A
/// disk plugged in is noticed within this, and the removal itself stops at a
/// mount boundary whatever the table said.
const MOUNTS_FRESH: std::time::Duration = std::time::Duration::from_secs(2);

/// Paths and safe media exceptions must come from the same snapshot.
#[derive(Default)]
struct MountTable {
    points: Vec<PathBuf>,
    media: Vec<PathBuf>,
    /// The table itself where the platform keeps one, which tells the
    /// scanned volume from another for the meter's projection. `None` where
    /// there is none to read, and the platform's own device test answers.
    mounts: Option<Vec<crate::space::Mount>>,
}

fn read_mount_table() -> MountTable {
    // The same table the scan reads for its volume, so a projection is
    // judged by the rule the tree itself was built under.
    let mounts = crate::space::mount_table();
    if let Ok(table) = fs::read_to_string("/proc/self/mountinfo") {
        let views = crate::space::parse_mountinfo(&table);
        return MountTable {
            points: views.iter().map(|mount| guard_key(&mount.point)).collect(),
            media: media_roots(&views),
            mounts,
        };
    }
    MountTable {
        points: read_mount_points(),
        media: Vec::new(),
        mounts,
    }
}

/// Only real disks mounted by the desktop under /run/media qualify. A
/// directory with that spelling, a bind of a system tree, and virtual
/// filesystems retain the /run guard. Missing information fails closed.
fn media_roots(mounts: &[crate::space::MountView]) -> Vec<PathBuf> {
    mounts
        .iter()
        .filter(|mount| {
            mount.point.starts_with("/run/media")
                && mount.point != Path::new("/run/media")
                // An overmounted disk can remain in mountinfo. Ambiguous
                // stacked views must never grant a deletion exception.
                && mounts.iter().filter(|other| other.point == mount.point).count() == 1
                && mount.fs_root == Path::new("/")
                && mount.source.starts_with("/dev/")
                && matches!(
                    mount.fstype.as_str(),
                    "ext2"
                        | "ext3"
                        | "ext4"
                        | "btrfs"
                        | "xfs"
                        | "f2fs"
                        | "vfat"
                        | "exfat"
                        | "ntfs"
                        | "ntfs3"
                        | "fuseblk"
                        | "fuse.ntfs-3g"
                )
                && !mounts.iter().any(|other| {
                    !other.point.starts_with("/run/media")
                        && (other.point == Path::new("/")
                            || system_tree(&other.point, None).is_some())
                        && (other.device == mount.device
                            || other.source == mount.source)
                })
        })
        .map(|mount| mount.point.clone())
        .collect()
}

fn on_media(key: &Path, mounts: &[PathBuf], media: &[PathBuf]) -> bool {
    // Nested mounts do not inherit their parent's exception.
    mounts
        .iter()
        .filter(|point| key.starts_with(point))
        .max_by_key(|point| point.components().count())
        .is_some_and(|point| key != point && media.contains(point))
}

/// The last read of the mount table, and whether a read is under way.
struct MountCache {
    read: Option<std::time::Instant>,
    mounts: Option<Arc<MountTable>>,
    refreshing: bool,
}

static MOUNTS: std::sync::Mutex<MountCache> =
    std::sync::Mutex::new(MountCache {
        read: None,
        mounts: None,
        refreshing: false,
    });

/// Every mount point on this machine, as guard keys, as last read.
///
/// Never blocks on the read: the review screen plans on every frame, and on
/// macOS the table comes from running `mount`. A stale table starts a read on
/// its own thread and is used meanwhile; before the first read lands it is
/// empty, which is why the app primes it at start with
/// [`prime_mount_points`].
fn mount_points() -> Arc<MountTable> {
    let mut cache = MOUNTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fresh = cache.read.is_some_and(|read| read.elapsed() < MOUNTS_FRESH);
    if !fresh && !cache.refreshing {
        cache.refreshing = true;
        let spawned =
            thread::Builder::new().name("ruum-mounts".into()).spawn(|| {
                let mounts = Arc::new(read_mount_table());
                let mut cache = MOUNTS
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.mounts = Some(mounts);
                cache.read = Some(std::time::Instant::now());
                cache.refreshing = false;
            });
        if spawned.is_err() {
            cache.refreshing = false;
        }
    }
    cache.mounts.clone().unwrap_or_default()
}

/// Start reading the mount table, so it is there by the time anything is
/// marked.
pub fn prime_mount_points() {
    let _ = mount_points();
}

/// Read the mount points now: from `/proc/self/mounts`, on macOS from
/// `mount`, which has no `/proc`, and on Windows from the volume list.
/// Empty where none can be read.
fn read_mount_points() -> Vec<PathBuf> {
    let points: Vec<PathBuf> = if cfg!(windows) {
        windows_mount_points()
    } else if let Ok(table) = fs::read_to_string("/proc/self/mounts") {
        crate::space::parse_mounts(&table)
            .into_iter()
            .map(|mount| mount.point)
            .collect()
    } else if cfg!(target_os = "macos") {
        Command::new("/sbin/mount")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| {
                crate::space::parse_macos_mounts(&String::from_utf8_lossy(
                    &output.stdout,
                ))
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    points.iter().map(|point| guard_key(point)).collect()
}

#[cfg(windows)]
fn windows_mount_points() -> Vec<PathBuf> {
    crate::windows::mount_points()
}

#[cfg(not(windows))]
const fn windows_mount_points() -> Vec<PathBuf> {
    Vec::new()
}

/// The key of the folder every user profile is in, `C:\Users` as
/// installed; asked of Windows once, since it does not move while running.
#[cfg(windows)]
fn profiles_key() -> Option<&'static Path> {
    static PROFILES: std::sync::LazyLock<Option<PathBuf>> =
        std::sync::LazyLock::new(|| {
            crate::windows::user_profiles_dir().map(|dir| guard_key(&dir))
        });
    PROFILES.as_deref()
}

#[cfg(not(windows))]
const fn profiles_key() -> Option<&'static Path> {
    None
}

/// Whether `path`, keyed `key`, is a profile: a directory directly in
/// `profiles`. A file or a link there is no profile and stays removable.
fn is_profile(path: &Path, key: &Path, profiles: &Path) -> bool {
    key.parent() == Some(profiles)
        && fs::symlink_metadata(host_syscall_path(path))
            .is_ok_and(|meta| meta.is_dir())
}

/// A mount point strictly inside the path keyed `key`, if there is one. A
/// scan that stays on one filesystem never shows what is mounted there, so
/// the user cannot have meant to remove it.
fn mount_below<'a>(key: &Path, mounts: &'a [PathBuf]) -> Option<&'a Path> {
    mounts
        .iter()
        .find(|mount| mount.as_path() != key && mount.starts_with(key))
        .map(PathBuf::as_path)
}

/// Whether `path` sits on a different device than its parent, i.e. is a
/// mount point. Descending into one would delete data the user never marked.
#[cfg(unix)]
pub fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let Some(parent) = path.parent() else {
        return true;
    };
    match fs::symlink_metadata(parent) {
        Ok(parent_meta) => parent_meta.dev() != meta.dev(),
        // A directory whose parent cannot be stat'ed is not worth the risk.
        Err(_) => true,
    }
}

/// Whether `path` is a folder another volume is mounted on.
#[cfg(windows)]
pub fn is_mount_point(path: &Path) -> bool {
    crate::windows::is_mount_point(path)
}

#[cfg(not(any(unix, windows)))]
pub fn is_mount_point(_path: &Path) -> bool {
    false
}

/// Lexically normalize a path: resolve `.` and `..` without touching the
/// filesystem, so a symlink can never redirect a guard.
///
/// A `..` at the root has nowhere to go, so `/..` is `/` rather than the empty
/// path. A leading `..` on a relative path is preserved.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    out.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    out.pop();
                } else if !out.has_root() && out.as_os_str().is_empty() {
                    out.push("..");
                }
            }
            Component::Prefix(_)
            | Component::RootDir
            | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

/// Which tool, if any, moves files to the desktop trash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrashBackend {
    /// The macOS Trash, through `NSFileManager`: the same move as Finder's
    /// Move to Trash, into the Trash of the volume the item is on.
    MacOs,
    /// `trash-put` from trash-cli.
    TrashPut,
    /// `gio trash`, present anywhere `GLib` is installed.
    Gio,
    /// The XDG trash directory, implemented here.
    XdgHome,
    /// The Windows Recycle Bin, through the shell's own file operation.
    RecycleBin,
    /// No way to move files to a trash on this machine.
    #[default]
    Unavailable,
}

impl TrashBackend {
    pub const fn is_available(self) -> bool {
        match self {
            Self::MacOs
            | Self::TrashPut
            | Self::Gio
            | Self::XdgHome
            | Self::RecycleBin => true,
            Self::Unavailable => false,
        }
    }

    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized display name for this trash backend.
    #[must_use]
    pub const fn label_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::MacOs, Locale::En) => "the Trash",
            (Self::MacOs, Locale::Zh) => "废纸篓",
            (Self::MacOs, Locale::Ja) => "ゴミ箱",
            (Self::MacOs | Self::RecycleBin, Locale::Ko) => "휴지통",
            (Self::TrashPut, _) => "trash-put",
            (Self::Gio, _) => "gio trash",
            (Self::XdgHome, Locale::En) => "XDG trash",
            (Self::XdgHome, Locale::Zh) => "XDG 回收站",
            (Self::XdgHome, Locale::Ja) => "XDG ゴミ箱",
            (Self::XdgHome, Locale::Ko) => "XDG 휴지통",
            (Self::RecycleBin, Locale::En) => "the Recycle Bin",
            (Self::RecycleBin, Locale::Zh) => "回收站",
            (Self::RecycleBin, Locale::Ja) => "ごみ箱",
            (Self::Unavailable, Locale::En) => "no trash tool found",
            (Self::Unavailable, Locale::Zh) => "未找到回收站工具",
            (Self::Unavailable, Locale::Ja) => "ゴミ箱ツールが見つかりません",
            (Self::Unavailable, Locale::Ko) => "휴지통 도구를 찾을 수 없음",
        }
    }

    pub const fn detail(self) -> &'static str {
        self.detail_in(Locale::En)
    }

    /// Localized explanation for this trash backend.
    #[must_use]
    pub const fn detail_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::MacOs, Locale::En) => {
                "the same Trash as Finder, on the item's own disk"
            }
            (Self::MacOs, Locale::Zh) => "与访达共用，移至项目所在磁盘的废纸篓",
            (Self::MacOs, Locale::Ja) => {
                "Finder と同じ各ボリュームのゴミ箱へ移動"
            }
            (Self::MacOs, Locale::Ko) => {
                "Finder와 동일한 해당 볼륨의 휴지통으로 이동"
            }
            (Self::TrashPut, Locale::En) => {
                "uses trash-cli, the same trash as your file manager"
            }
            (Self::TrashPut, Locale::Zh) => {
                "使用 trash-cli，与文件管理器共用回收站"
            }
            (Self::TrashPut, Locale::Ja) => {
                "trash-cli を使用（ファイルマネージャと同じゴミ箱）"
            }
            (Self::TrashPut, Locale::Ko) => {
                "trash-cli 사용(파일 관리자와 동일한 휴지통)"
            }
            (Self::Gio, Locale::En) => {
                "uses GLib, the same trash as your file manager"
            }
            (Self::Gio, Locale::Zh) => "使用 GLib，与文件管理器共用回收站",
            (Self::Gio, Locale::Ja) => {
                "GLib を使用（ファイルマネージャと同じゴミ箱）"
            }
            (Self::Gio, Locale::Ko) => "GLib 사용(파일 관리자와 동일한 휴지통)",
            (Self::XdgHome, Locale::En) => {
                "moves into ~/.local/share/Trash on the same volume"
            }
            (Self::XdgHome, Locale::Zh) => "移至同卷下的 ~/.local/share/Trash",
            (Self::XdgHome, Locale::Ja) => {
                "同一ボリュームの ~/.local/share/Trash へ移動"
            }
            (Self::XdgHome, Locale::Ko) => {
                "동일 볼륨의 ~/.local/share/Trash로 이동"
            }
            (Self::RecycleBin, Locale::En) => {
                "the same Recycle Bin as File Explorer"
            }
            (Self::RecycleBin, Locale::Zh) => "与文件资源管理器共用回收站",
            (Self::RecycleBin, Locale::Ja) => "エクスプローラーと同じごみ箱",
            (Self::RecycleBin, Locale::Ko) => "파일 탐색기와 동일한 휴지통",
            (Self::Unavailable, Locale::En) => {
                "install trash-cli or keep deleting permanently"
            }
            (Self::Unavailable, Locale::Zh) => {
                "请安装 trash-cli 或继续使用永久删除"
            }
            (Self::Unavailable, Locale::Ja) => {
                "trash-cli をインストールするか完全削除を使用"
            }
            (Self::Unavailable, Locale::Ko) => {
                "trash-cli를 설치하거나 영구 삭제를 사용하세요"
            }
        }
    }
}

/// Detect the best available trash backend for this machine. Windows
/// always has its Recycle Bin.
#[cfg(windows)]
pub const fn detect_trash_backend() -> TrashBackend {
    TrashBackend::RecycleBin
}

/// Detect the best available trash backend for this machine.
///
/// On macOS the system Trash is always there, and the Linux tools are not
/// a substitute: Homebrew's `trash-put` writes the XDG layout, which Finder
/// never shows, so their files would look recoverable and not be.
#[cfg(target_os = "macos")]
pub const fn detect_trash_backend() -> TrashBackend {
    TrashBackend::MacOs
}

/// Detect the best available trash backend for this machine.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn detect_trash_backend() -> TrashBackend {
    if which("trash-put") {
        TrashBackend::TrashPut
    } else if which("gio") {
        TrashBackend::Gio
    } else if home_trash_dir().is_some() {
        TrashBackend::XdgHome
    } else {
        TrashBackend::Unavailable
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn which(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(program);
        fs::metadata(candidate).is_ok_and(|meta| meta.is_file())
    })
}

fn home_trash_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME").map_or_else(
        || {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(".local/share"))
        },
        |value| Some(PathBuf::from(value)),
    )?;
    Some(data.join("Trash"))
}

/// What a running removal reports.
#[derive(Clone, Debug)]
pub enum RemovalEvent {
    Start {
        total: usize,
    },
    Item {
        path: PathBuf,
        bytes: u64,
        outcome: Result<(), String>,
    },
    Done {
        removed: u64,
        bytes: u64,
        failed: usize,
    },
}

/// A removal running on its own thread.
#[derive(Debug)]
pub struct RemovalHandle {
    events: Receiver<RemovalEvent>,
    cancel: Arc<AtomicBool>,
}

impl RemovalHandle {
    /// Construct a handle from pre-built channel and cancel parts in tests.
    #[cfg(test)]
    pub(crate) const fn from_parts(
        events: Receiver<RemovalEvent>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self { events, cancel }
    }

    /// Take the next event, if one has arrived.
    pub fn poll(&self) -> Option<RemovalEvent> {
        // Empty and Disconnected mean the same thing to the caller: there is
        // nothing more to do this tick.
        self.events.try_recv().ok()
    }

    /// Stop before the next target starts.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Start removing the plan's targets on a worker thread.
/// Run the removal worker for `plan` in `mode` on a background thread.
pub fn spawn(plan: Plan, mode: RemovalMode) -> RemovalHandle {
    spawn_with_trash_adapter(
        plan,
        mode,
        TrashAdapterFactory::create(),
        TrashEnv::current(),
    )
}

/// Run the removal worker using an explicit [`TrashAdapter`] and [`TrashEnv`],
/// for deterministic cross-OS testing.
pub fn spawn_with_trash_adapter(
    plan: Plan,
    mode: RemovalMode,
    trash_adapter: Box<dyn TrashAdapter>,
    trash_env: TrashEnv,
) -> RemovalHandle {
    spawn_with_adapters(
        plan,
        mode,
        trash_adapter,
        trash_env,
        ToolCleanerFactory::create(),
        ToolCleanerEnv::current(),
        Arc::new(StdToolCommandRunner),
    )
}

/// Run the removal worker with explicit Trash and `ToolCleaner` adapters and
/// command runner, for deterministic cross-OS testing.
pub fn spawn_with_adapters(
    plan: Plan,
    mode: RemovalMode,
    trash_adapter: Box<dyn TrashAdapter>,
    trash_env: TrashEnv,
    tool_adapter: Box<dyn ToolCleanerAdapter>,
    tool_env: ToolCleanerEnv,
    tool_runner: Arc<dyn ToolCommandRunner>,
) -> RemovalHandle {
    let (sender, events) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let backend = if mode == RemovalMode::Trash {
        detect_trash_backend()
    } else {
        TrashBackend::Unavailable
    };

    let worker = thread::Builder::new().name("ruum-remove".into()).spawn({
        let sender = sender.clone();
        move || {
            run(
                &plan,
                mode,
                backend,
                trash_adapter.as_ref(),
                &trash_env,
                tool_adapter.as_ref(),
                &tool_env,
                tool_runner.as_ref(),
                &worker_cancel,
                &sender,
            );
        }
    });
    if let Err(error) = worker {
        let _ = sender.send(RemovalEvent::Item {
            path: PathBuf::new(),
            bytes: 0,
            outcome: Err(format!(
                "could not start the removal worker: {error}"
            )),
        });
    }

    RemovalHandle { events, cancel }
}

#[allow(
    clippy::too_many_arguments,
    reason = "worker entrypoint accepts injected trash and tool cleaner adapters for tests"
)]
fn run(
    plan: &Plan,
    mode: RemovalMode,
    backend: TrashBackend,
    trash_adapter: &dyn TrashAdapter,
    trash_env: &TrashEnv,
    tool_adapter: &dyn ToolCleanerAdapter,
    tool_env: &ToolCleanerEnv,
    tool_runner: &dyn ToolCommandRunner,
    cancel: &AtomicBool,
    sender: &mpsc::Sender<RemovalEvent>,
) {
    let _ = sender.send(RemovalEvent::Start {
        total: plan.targets.len(),
    });
    let mut removed = 0_u64;
    let mut bytes = 0_u64;
    let mut failed = 0_usize;
    // The plan was judged against a mount table up to `MOUNTS_FRESH` old,
    // or, right after start, not read yet. Judged again against a fresh
    // read, here on the worker, before anything is touched.
    let mounts = read_mount_table();
    // Links too: one put on the way down since the plan was made would lead
    // the trash out of the root. Permanent removal on Unix refuses that by
    // itself; see [`open_parent`].
    let home = trash_env.home.as_deref().map(Home::of);
    let real_root = fs::canonicalize(host_syscall_path(&plan.root)).ok();

    for target in &plan.targets {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        // The /run/media exception must still hold when removal starts;
        // a disk may have been unmounted since the review was displayed.
        let reason = target
            .path
            .starts_with("/run/media")
            .then(|| {
                refuse(
                    &target.path,
                    &plan.root,
                    home.as_ref(),
                    &mounts.points,
                    &mounts.media,
                )
            })
            .flatten()
            .or_else(|| mounted(&target.path, &mounts.points))
            .or_else(|| {
                linked(
                    &target.path,
                    &plan.root,
                    real_root.as_deref(),
                    home.as_ref(),
                )
            });
        let (outcome, item_bytes, was_cancelled) = if let Some(reason) = reason
        {
            (Err(io::Error::other(reason)), target.bytes, false)
        } else {
            let disposition =
                trash_adapter.classify(&target.path, trash_env, &mounts.points);
            match disposition {
                TrashDisposition::BlockedAlways(reason) => {
                    (Err(io::Error::other(reason)), target.bytes, false)
                }
                TrashDisposition::Container(_)
                | TrashDisposition::Entry { .. }
                    if mode == RemovalMode::Trash =>
                {
                    (
                        Err(io::Error::other(ALREADY_IN_TRASH_REASON)),
                        target.bytes,
                        false,
                    )
                }
                _ => execute_target_with_tool_or_fallback(
                    target,
                    &plan.root,
                    mode,
                    backend,
                    trash_adapter,
                    &disposition,
                    tool_adapter,
                    tool_env,
                    tool_runner,
                    cancel,
                ),
            }
        };
        if was_cancelled {
            break;
        }
        if outcome.is_ok() {
            removed += 1;
            bytes += item_bytes;
        } else {
            failed += 1;
        }
        let _ = sender.send(RemovalEvent::Item {
            path: target.path.clone(),
            bytes: item_bytes,
            outcome: outcome.map_err(|error| error.to_string()),
        });
    }

    // NTFS writes the file table's records lazily, and the elevated rescan
    // of a whole drive reads that table from disk, past the cache:
    // unflushed, the removed entries would still show. Only then; a folder
    // is walked. Failing only lets the table lag again.
    #[cfg(windows)]
    if removed > 0
        && plan.root.parent().is_none()
        && crate::access::administrator() == Some(true)
    {
        let _ = crate::windows::flush_volume(&plan.root);
    }

    let _ = sender.send(RemovalEvent::Done {
        removed,
        bytes,
        failed,
    });
}

#[allow(
    clippy::too_many_arguments,
    reason = "native tool dispatch requires target, fallback adapters, and cancel flag"
)]
fn execute_target_with_tool_or_fallback(
    target: &Target,
    root: &Path,
    mode: RemovalMode,
    backend: TrashBackend,
    trash_adapter: &dyn TrashAdapter,
    disposition: &TrashDisposition,
    tool_adapter: &dyn ToolCleanerAdapter,
    tool_env: &ToolCleanerEnv,
    tool_runner: &dyn ToolCommandRunner,
    cancel: &AtomicBool,
) -> (io::Result<()>, u64, bool) {
    if cancel.load(Ordering::Acquire) {
        return (
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
            0,
            true,
        );
    }

    if let Some(spec) = tool_adapter.match_path(&target.path, tool_env) {
        let sys_path = host_syscall_path(&target.path);
        // Never pass a symlink or junction to an external CLI: external CLIs
        // follow links and could destroy data outside the scanned root.
        let is_real_dir = fs::symlink_metadata(&sys_path).is_ok_and(|meta| {
            !meta.file_type().is_symlink()
                && !is_dir_link(&meta)
                && meta.is_dir()
        });
        if is_real_dir {
            let before_bytes = scan(&target.path, ScanOptions::default())
                .map_or(target.bytes, |node| node.bytes);
            match tool_adapter.clean_with(
                &spec,
                tool_env,
                tool_runner,
                Some(cancel),
            ) {
                ToolCleanOutcome::Cleaned => {
                    let after_bytes = if fs::symlink_metadata(&sys_path).is_ok()
                    {
                        scan(&target.path, ScanOptions::default())
                            .map_or(0, |node| node.bytes)
                    } else {
                        0
                    };
                    return (
                        Ok(()),
                        before_bytes.saturating_sub(after_bytes),
                        false,
                    );
                }
                ToolCleanOutcome::Cancelled => {
                    return (
                        Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "cancelled",
                        )),
                        0,
                        true,
                    );
                }
                ToolCleanOutcome::FallbackNeeded(_) => {
                    if cancel.load(Ordering::Acquire) {
                        return (
                            Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "cancelled",
                            )),
                            0,
                            true,
                        );
                    }
                }
            }
        }
    }

    let res = match mode {
        RemovalMode::Permanent => {
            trash_adapter.remove_permanent(&target.path, root, disposition)
        }
        RemovalMode::Trash => move_to_trash(&target.path, backend),
    };
    (res, target.bytes, false)
}

/// Why `path` would reach into another filesystem, if it would: the
/// mount-point rules of [`refuse`], asked again at removal time.
fn mounted(path: &Path, mounts: &[PathBuf]) -> Option<String> {
    if is_mount_point(path) {
        return Some("it became a mount point since it was marked".into());
    }
    mount_below(&guard_key(path), mounts).map(|mount| {
        format!(
            "{} is mounted inside it: removing it would reach into another \
             filesystem",
            mount.display()
        )
    })
}

/// Permanently remove `path` under `root` via the host [`RemovalAdapter`].
pub fn remove_permanently(path: &Path, root: &Path) -> io::Result<()> {
    crate::removal_adapter::RemovalAdapterFactory::create()
        .remove_permanently(path, root)
}

/// `rm -rf --one-file-system` semantics: a symlink is unlinked, never
/// followed, and nothing on another filesystem is touched.
///
/// `fs::remove_dir_all` would descend into anything mounted inside `path` and
/// empty it before failing on the mount point itself, so the walk is done here
/// instead: every directory is opened relative to its parent with
/// `O_NOFOLLOW`, and one on a different device or mount stops the removal.
/// (From tobi/ruum#10.)
///
/// The same goes for the way down to `path` from `root`, the scanned root:
/// see [`open_parent`].
#[cfg(unix)]
pub(crate) fn remove_permanently_unix(
    path: &Path,
    root: &Path,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, statat, unlinkat};

    let (parent, name) = open_parent(path, root)?;
    let stat = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        unlinkat(&parent, name, AtFlags::empty())?;
        return Ok(());
    }
    let dir = open_dir(&parent, name)?;
    let top = Volume::of(&dir)?;
    remove_contents(&dir, &top, path)?;
    drop(dir);
    unlinkat_chmod_on_acces(&parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

#[cfg(unix)]
fn unlinkat_chmod_on_acces<P: rustix::path::Arg + Copy>(
    dir: &std::os::fd::OwnedFd,
    name: P,
    flags: rustix::fs::AtFlags,
) -> io::Result<()> {
    use rustix::fs::{Mode, fchmod, fstat, unlinkat};
    use rustix::io::Errno;

    match unlinkat(dir, name, flags) {
        Ok(()) => Ok(()),
        Err(Errno::ACCESS | Errno::PERM) => {
            let stat = fstat(dir)?;
            let mode = Mode::from_raw_mode(stat.st_mode)
                | Mode::RUSR
                | Mode::WUSR
                | Mode::XUSR;
            fchmod(dir, mode)?;
            unlinkat(dir, name, flags).map_err(Into::into)
        }
        Err(err) => Err(err.into()),
    }
}

/// The directory holding `path`, and `path`'s own name in it.
///
/// Opened one component at a time from `root`, none of them followed if it
/// is a symlink. The scan does not follow links, so no marked path has one
/// between the root and itself; one that does now was put there after the
/// scan, and following it would remove whatever it points to — a directory
/// swapped for a link to `~` would take `~/x` in place of the `/tmp/d/x`
/// that was marked. `rm -rf` has the same race; this closes it. Links above
/// the root are followed: they are how the user named it, and on macOS
/// `/tmp` and `/var` are links themselves.
#[cfg(unix)]
pub(crate) fn open_parent<'a>(
    path: &'a Path,
    root: &Path,
) -> io::Result<(std::os::fd::OwnedFd, &'a std::ffi::OsStr)> {
    use rustix::io::Errno;

    let not_marked = || {
        io::Error::other(format!(
            "{} is not an absolute, normalized path",
            path.display()
        ))
    };
    let name = path.file_name().ok_or_else(not_marked)?;
    let below = path
        .parent()
        .and_then(|parent| parent.strip_prefix(root).ok())
        .ok_or_else(|| {
            io::Error::other(format!(
                "{} is not inside the scanned root {}",
                path.display(),
                root.display()
            ))
        })?;
    let mut dir = open_root(root)?;
    for component in below.components() {
        match component {
            Component::Normal(part) => {
                dir = open_step(&dir, part).map_err(|error| match error {
                    Errno::LOOP | Errno::NOTDIR => io::Error::other(format!(
                        "{} changed since the scan: {} is no longer a \
                         directory, so nothing was removed",
                        path.display(),
                        part.display()
                    )),
                    error => error.into(),
                })?;
            }
            _ => return Err(not_marked()),
        }
    }
    Ok((dir, name))
}

/// Open the scanned root, following links: see [`open_parent`].
#[cfg(unix)]
fn open_root(root: &Path) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, open};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let access = OFlags::PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let access = OFlags::RDONLY;
    open(
        root,
        access | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Open a directory on the way down to a target, not following a symlink.
/// Only a handle to walk through: on Linux `O_PATH`, which needs no read
/// permission, just as a path lookup does not.
#[cfg(unix)]
fn open_step<P: rustix::path::Arg>(
    parent: impl std::os::fd::AsFd,
    name: P,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let access = OFlags::PATH;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let access = OFlags::RDONLY;
    openat(
        parent,
        name,
        access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Where a directory lives, as far as crossing into another filesystem goes.
#[cfg(unix)]
pub(crate) struct Volume {
    device: rustix::fs::Stat,
    /// The mount the directory belongs to, where the kernel reports it (Linux,
    /// `statx`). See [`Self::contains`].
    mount: Option<u64>,
}

#[cfg(unix)]
impl Volume {
    pub(crate) fn of(dir: &std::os::fd::OwnedFd) -> io::Result<Self> {
        Ok(Self {
            device: rustix::fs::fstat(dir)?,
            mount: mount_id(dir),
        })
    }

    /// Whether `other` is on the same mount. Where the kernel names mounts,
    /// that decides: a btrfs subvolume that is not mounted has its own
    /// `st_dev` but is the same mount, and the scan showed it as part of the
    /// volume, so it goes with the directory it is in; a bind mount keeps
    /// `st_dev` but is a mount of its own, and stops the removal. Without
    /// mount IDs (macOS) the device decides.
    pub(crate) const fn contains(&self, other: &Self) -> bool {
        match (self.mount, other.mount) {
            (Some(one), Some(two)) => one == two,
            _ => self.device.st_dev == other.device.st_dev,
        }
    }
}

#[cfg(target_os = "linux")]
fn mount_id(dir: &std::os::fd::OwnedFd) -> Option<u64> {
    use rustix::fs::{AtFlags, StatxFlags, statx};
    statx(dir, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
        .ok()
        .filter(|stat| stat.stx_mask & StatxFlags::MNT_ID.bits() != 0)
        .map(|stat| stat.stx_mnt_id)
}

#[cfg(all(unix, not(target_os = "linux")))]
const fn mount_id(_dir: &std::os::fd::OwnedFd) -> Option<u64> {
    None
}

#[cfg(unix)]
pub(crate) fn open_dir<P: rustix::path::Arg>(
    parent: impl std::os::fd::AsFd,
    name: P,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

#[cfg(unix)]
fn read_dir_entries(
    dir: &std::os::fd::OwnedFd,
) -> io::Result<Vec<(std::ffi::CString, rustix::fs::FileType)>> {
    use rustix::fs::Dir;

    // Names first, then removal: unlinking while a directory stream is open
    // on the same directory may skip entries.
    let mut entries = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            entries.push((name.to_owned(), entry.file_type()));
        }
    }
    Ok(entries)
}

/// Empty the directory open at `dir`, staying on the volume of `top`.
#[cfg(unix)]
fn remove_contents(
    dir: &std::os::fd::OwnedFd,
    top: &Volume,
    path: &Path,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    for (name, kind) in read_dir_entries(dir)? {
        if !matches!(kind, FileType::Directory | FileType::Unknown) {
            unlinkat_chmod_on_acces(dir, &name, AtFlags::empty())?;
            continue;
        }
        let child = match open_dir(dir, &name) {
            Ok(child) => child,
            // Not a directory after all: a symlink, or a file on a
            // filesystem that does not report types.
            Err(Errno::NOTDIR | Errno::LOOP) => {
                unlinkat_chmod_on_acces(dir, &name, AtFlags::empty())?;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        // Only directories need their path, for the message below.
        let child_path = path.join(OsStr::from_bytes(name.to_bytes()));
        if !top.contains(&Volume::of(&child)?) {
            return Err(io::Error::other(format!(
                "stopped at {}: another filesystem is mounted there, and \
                 nothing on it was touched",
                child_path.display()
            )));
        }
        remove_contents(&child, top, &child_path)?;
        drop(child);
        unlinkat_chmod_on_acces(dir, &name, AtFlags::REMOVEDIR)?;
    }
    Ok(())
}

/// Remove one entry inside `parent` best-effort, never following symlinks or
/// crossing mount boundaries.
#[cfg(unix)]
fn remove_entry_at_best_effort(
    parent: &std::os::fd::OwnedFd,
    top: &Volume,
    parent_path: &Path,
    name: &std::ffi::CStr,
    kind: rustix::fs::FileType,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, unlinkat};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    if !matches!(kind, FileType::Directory | FileType::Unknown) {
        unlinkat(parent, name, AtFlags::empty())?;
        return Ok(());
    }
    let child = match open_dir(parent, name) {
        Ok(child) => child,
        Err(Errno::NOTDIR | Errno::LOOP) => {
            unlinkat(parent, name, AtFlags::empty())?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let child_path = parent_path.join(OsStr::from_bytes(name.to_bytes()));
    if !top.contains(&Volume::of(&child)?) {
        return Err(io::Error::other(format!(
            "stopped at {}: another filesystem is mounted there, and nothing \
             on it was touched",
            child_path.display()
        )));
    }
    drain_dir_best_effort(&child, top, &child_path)?;
    drop(child);
    unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

/// Best-effort drain of a container directory, continuing past per-entry
/// failures and summarizing any errors at the end.
#[cfg(unix)]
pub(crate) fn drain_dir_best_effort(
    dir: &std::os::fd::OwnedFd,
    top: &Volume,
    dir_path: &Path,
) -> io::Result<()> {
    let entries = read_dir_entries(dir)?;
    let mut failures = 0_usize;
    let mut first_error: Option<io::Error> = None;
    for (name, kind) in entries {
        if let Err(err) =
            remove_entry_at_best_effort(dir, top, dir_path, &name, kind)
        {
            failures += 1;
            if first_error.is_none() {
                first_error = Some(err);
            }
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(summarize_drain_errors(failures, first_error))
    }
}

/// Best-effort drain of an XDG `files/` directory, unlinking each entry's
/// `info/<name>.trashinfo` only after the entry itself is removed.
#[cfg(unix)]
pub(crate) fn drain_xdg_files_best_effort(
    files_dir: &std::os::fd::OwnedFd,
    files_vol: &Volume,
    files_path: &Path,
    info_dir: Option<&std::os::fd::OwnedFd>,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, unlinkat};
    use rustix::io::Errno;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt as _;

    let entries = read_dir_entries(files_dir)?;
    let mut failures = 0_usize;
    let mut first_error: Option<io::Error> = None;
    for (name, kind) in entries {
        match remove_entry_at_best_effort(
            files_dir, files_vol, files_path, &name, kind,
        ) {
            Ok(()) => {
                if let Some(info_fd) = info_dir {
                    let mut info_name =
                        OsString::from(OsStr::from_bytes(name.to_bytes()));
                    info_name.push(".trashinfo");
                    match unlinkat(info_fd, &info_name, AtFlags::empty()) {
                        Ok(()) | Err(Errno::NOENT) => {}
                        Err(err) => {
                            failures += 1;
                            if first_error.is_none() {
                                first_error = Some(err.into());
                            }
                        }
                    }
                }
            }
            Err(err) => {
                failures += 1;
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(summarize_drain_errors(failures, first_error))
    }
}

/// Remove a paired `<xdg_root>/info/<name>.trashinfo` safely via `O_NOFOLLOW`
/// and a [`Volume::contains`] check from `<xdg_root>`, tolerating `NotFound`.
#[cfg(unix)]
pub(crate) fn remove_paired_trashinfo(info_path: &Path) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, statat, unlinkat};
    use rustix::io::Errno;

    let Some(info_dir) = info_path.parent() else {
        return Ok(());
    };
    let Some(info_name) = info_path.file_name() else {
        return Ok(());
    };
    let Some(xdg_root) = info_dir.parent() else {
        return Ok(());
    };
    let xdg_fd = match open_dir(rustix::fs::CWD, xdg_root) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return Err(io::Error::other(format!(
                "refused to follow symlink or non-directory at {}",
                xdg_root.display()
            )));
        }
        Err(err) => return Err(err.into()),
    };
    let xdg_vol = Volume::of(&xdg_fd)?;
    match statat(&xdg_fd, "info", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            let kind = FileType::from_raw_mode(stat.st_mode);
            if kind == FileType::Symlink {
                return Err(io::Error::other(format!(
                    "refused to follow symlink at {}",
                    info_dir.display()
                )));
            }
            if kind != FileType::Directory {
                return Err(io::Error::other(format!(
                    "{} is not a directory",
                    info_dir.display()
                )));
            }
        }
        Err(Errno::NOENT) => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    let info_fd = match open_dir(&xdg_fd, "info") {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(()),
        Err(Errno::LOOP | Errno::NOTDIR) => {
            return Err(io::Error::other(format!(
                "refused to follow symlink at {}",
                info_dir.display()
            )));
        }
        Err(err) => return Err(err.into()),
    };
    if !xdg_vol.contains(&Volume::of(&info_fd)?) {
        return Err(io::Error::other(format!(
            "stopped at {}: another filesystem is mounted there, and nothing \
             on it was touched",
            info_dir.display()
        )));
    }
    match unlinkat(&info_fd, info_name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Summarize one or more best-effort drain failures into a single `io::Error`.
pub(crate) fn summarize_drain_errors(
    failures: usize,
    first_error: Option<io::Error>,
) -> io::Error {
    let noun = if failures == 1 { "item" } else { "items" };
    match first_error {
        Some(first) => io::Error::new(
            first.kind(),
            format!(
                "failed to remove {failures} {noun} (first error: {first})"
            ),
        ),
        None => io::Error::other(format!("failed to remove {failures} {noun}")),
    }
}

#[cfg(windows)]
pub(crate) fn is_dir_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::FileTypeExt as _;
    meta.file_type().is_symlink_dir()
}

#[cfg(not(windows))]
pub(crate) const fn is_dir_link(_meta: &fs::Metadata) -> bool {
    false
}

/// Move one path to the desktop trash.
pub fn move_to_trash(path: &Path, backend: TrashBackend) -> io::Result<()> {
    match backend {
        TrashBackend::TrashPut => run_tool(Path::new("trash-put"), &[], path),
        TrashBackend::Gio => run_tool(Path::new("gio"), &["trash"], path),
        TrashBackend::XdgHome => trash_via_xdg(path),
        TrashBackend::MacOs => trash_via_macos(path),
        TrashBackend::RecycleBin => recycle(path),
        TrashBackend::Unavailable => Err(io::Error::other(
            "no trash tool is installed; use permanent deletion instead",
        )),
    }
}

/// Move one path to the macOS Trash.
///
/// The `trash` crate resolves the parent directory and keeps the final name,
/// so a symlink is trashed itself and its target is left alone. A name that is
/// not UTF-8 is refused rather than handed over: the crate would
/// percent-encode it into a different path.
#[cfg(target_os = "macos")]
fn trash_via_macos(path: &Path) -> io::Result<()> {
    use trash::macos::{DeleteMethod, TrashContextExtMacos as _};

    if path.to_str().is_none() {
        return Err(io::Error::other(
            "the name is not UTF-8, which the Trash cannot take; \
             use permanent deletion",
        ));
    }
    let mut context = trash::TrashContext::default();
    // Finder's method asks for permission to control Finder and plays a
    // sound per call; NSFileManager does neither.
    context.set_delete_method(DeleteMethod::NsFileManager);
    context.delete(path).map_err(|error| {
        io::Error::other(format!(
            "could not move to the Trash ({error}); network and read-only \
             disks have none, so use permanent deletion there"
        ))
    })
}

#[cfg(not(target_os = "macos"))]
fn trash_via_macos(_path: &Path) -> io::Result<()> {
    Err(io::Error::other("the macOS Trash only exists on macOS"))
}

/// Hand `path` to the Recycle Bin. `trash` asks the shell to warn before it
/// destroys anything rather than recycling it (`FOF_WANTNUKEWARNING`), so
/// the reversible path cannot turn into a permanent one silently.
#[cfg(windows)]
fn recycle(path: &Path) -> io::Result<()> {
    use crate::removal_adapter::{
        RemovalAdapterFactory, RemovalOs, TrashErrorKind,
        classify_windows_trash_hresult,
    };

    trash::delete(path).map_err(|error| {
        let kind = match error {
            trash::Error::CanonicalizePath { .. } => {
                TrashErrorKind::LongPathOrRecycleLimit
            }
            trash::Error::Os { code, .. } => {
                classify_windows_trash_hresult(code.cast_unsigned())
            }
            trash::Error::Unknown { ref description }
                if description.to_ascii_lowercase().contains("aborted") =>
            {
                TrashErrorKind::LongPathOrRecycleLimit
            }
            _ => TrashErrorKind::Other,
        };
        let msg = RemovalAdapterFactory::create_for(RemovalOs::Windows)
            .format_trash_error(kind, &error.to_string());
        io::Error::other(msg)
    })
}

#[cfg(not(windows))]
fn recycle(_path: &Path) -> io::Result<()> {
    Err(io::Error::other("the Recycle Bin is only on Windows"))
}

/// Run one trash tool on one path.
///
/// `--` is passed before the path so that a file named `-rf` is read as a path
/// and never as an option. Splitting this out is also what makes the argument
/// order testable without writing to anybody's real trash.
fn run_tool(program: &Path, arguments: &[&str], path: &Path) -> io::Result<()> {
    let output = Command::new(program)
        .args(arguments)
        .arg("--")
        .arg(path)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(format!(
            "{} failed: {}",
            program.display(),
            stderr.trim()
        )))
    }
}

/// The XDG trash layout, implemented directly so the app still has a trash on
/// machines without `trash-cli` or `GLib`.
///
/// Only same-volume paths can be trashed this way: the specification forbids
/// copying a file into a trash directory on another filesystem.
fn trash_via_xdg(path: &Path) -> io::Result<()> {
    let trash = home_trash_dir().ok_or_else(|| {
        io::Error::other("neither XDG_DATA_HOME nor HOME is set")
    })?;
    trash_into(path, &trash)
}

/// Move `path` into the trash directory at `trash`.
#[cfg(unix)]
pub fn trash_into(path: &Path, trash: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let files = trash.join("files");
    let info = trash.join("info");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;

    let source = fs::symlink_metadata(path)?;
    let trash_meta = fs::metadata(&files)?;
    if source.dev() != trash_meta.dev() {
        return Err(io::Error::other(
            "on a different filesystem than the trash; use permanent deletion",
        ));
    }

    let name = path
        .file_name()
        .ok_or_else(|| {
            io::Error::other("refusing to trash a path without a name")
        })?
        .to_string_lossy()
        .into_owned();
    let (candidate, trashed_name) = unique_name(&files, &name);
    fs::rename(path, &candidate)?;

    let info_path = info.join(format!("{trashed_name}.trashinfo"));
    let contents = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode(&path.to_string_lossy()),
        deletion_date()
    );
    if let Err(error) = fs::write(&info_path, contents) {
        // Put it back rather than leaving an entry the trash UI cannot restore.
        let _ = fs::rename(&candidate, path);
        return Err(error);
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn trash_into(_path: &Path, _trash: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "the XDG trash is only implemented on Unix",
    ))
}

/// `name`, or `name.1`, `name.2`, … until the name is free in `dir`.
#[cfg(unix)]
fn unique_name(dir: &Path, name: &str) -> (PathBuf, String) {
    let first = dir.join(name);
    if !first.exists() {
        return (first, name.to_string());
    }
    for index in 1..10_000 {
        let candidate = format!("{name}.{index}");
        let path = dir.join(&candidate);
        if !path.exists() {
            return (path, candidate);
        }
    }
    (dir.join(name), name.to_string())
}

/// Percent-encode a path for a `.trashinfo` file: everything outside the
/// unreserved set is escaped, so spaces and newlines survive.
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(unix)]
fn deletion_date() -> String {
    // The specification wants ISO 8601 in local time; chrono is already in the
    // dependency graph, so use it rather than approximating the offset.
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

const REMOTE_SYSTEM_TREES: [&str; 24] = [
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib64",
    "/lib32",
    "/libx32",
    "/nix/store",
    "/gnu/store",
    "/proc",
    "/run",
    "/sbin",
    "/sys",
    "/usr",
    "/var/lib",
    "/efi",
    "/home/linuxbrew/.linuxbrew",
    "/System",
    "/Library",
    "/private",
    "/cores",
    "/opt/homebrew",
    "/Network",
];

const WINDOWS_REMOTE_SYSTEM_NAMES: [&str; 11] = [
    "Windows",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "System Volume Information",
    "Recovery",
    "Boot",
    "bootmgr",
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
];

/// Outcome of planning a remote cleanup against a captured [`Header`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemotePlan {
    pub targets: Vec<Target>,
    pub covered: Vec<Target>,
    pub blocked: Vec<Blocked>,
    pub root: PathBuf,
    pub reclaim: u64,
}

impl RemotePlan {
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.targets.iter().map(|target| target.bytes).sum()
    }

    #[must_use]
    pub const fn reclaim(&self) -> u64 {
        self.reclaim
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
}

/// Map a remote `Header.platform` string onto [`TrashOs`].
#[must_use]
pub const fn trash_os_for_platform(platform: &str) -> TrashOs {
    if platform.eq_ignore_ascii_case("macos") {
        TrashOs::MacOs
    } else if platform.eq_ignore_ascii_case("windows") {
        TrashOs::Windows
    } else {
        TrashOs::Linux
    }
}

/// Validate that a remote [`Header`] has a usable [`HostIdentity`] and root.
pub fn validate_header(header: &Header) -> io::Result<&HostIdentity> {
    let identity = validate_identity(header.identity.as_ref())
        .map_err(io::Error::other)?;
    let os = trash_os_for_platform(&header.platform);
    normalize_remote(&header.root, os).map_err(io::Error::other)?;
    if let Some(home) = &header.home {
        normalize_remote(home, os).map_err(io::Error::other)?;
    }
    Ok(identity)
}

/// Plan remote cleanup targets against a captured scan [`Header`].
#[must_use]
pub fn plan_remote(targets: &[Target], header: &Header) -> RemotePlan {
    plan_remote_for_os(targets, header, trash_os_for_platform(&header.platform))
}

/// Pure in-memory remote cleanup planning for an explicit target [`TrashOs`].
#[must_use]
pub fn plan_remote_for_os(
    targets: &[Target],
    header: &Header,
    os: TrashOs,
) -> RemotePlan {
    let root_norm = normalize_remote(&header.root, os).ok();
    let root_path = root_norm
        .as_deref()
        .map_or_else(|| header.root.clone(), PathBuf::from);
    let mut plan = RemotePlan {
        root: root_path,
        ..RemotePlan::default()
    };
    if targets.is_empty() {
        return plan;
    }

    if let Err(reason) = validate_identity(header.identity.as_ref()) {
        for target in targets {
            plan.blocked.push(Blocked {
                path: target.path.clone(),
                reason: reason.to_owned(),
            });
        }
        return plan;
    }

    let Some(root_norm) = root_norm else {
        for target in targets {
            plan.blocked.push(Blocked {
                path: target.path.clone(),
                reason: "remote scan root is not a valid absolute path".into(),
            });
        }
        return plan;
    };

    let root_key = remote_key(&root_norm, os);
    let home_key = header
        .home
        .as_deref()
        .and_then(|home| normalize_remote(home, os).ok())
        .map(|home| remote_key(&home, os));
    let trash_adapter = TrashAdapterFactory::create_for(os);
    let trash_env = TrashEnv {
        home: header.home.clone(),
        xdg_data_home: None,
        uid: None,
    };
    let remote_mounts =
        remote_mount_roots(&root_norm, header.disk_root.as_deref(), os);

    let mut accepted: Vec<(String, Target)> = Vec::new();
    for target in targets {
        let norm = match normalize_remote(&target.path, os) {
            Ok(norm) => norm,
            Err(reason) => {
                plan.blocked.push(Blocked {
                    path: target.path.clone(),
                    reason: reason.to_owned(),
                });
                continue;
            }
        };
        let key = remote_key(&norm, os);
        if let Some(reason) = refuse_remote(
            &norm,
            &key,
            &root_norm,
            &root_key,
            home_key.as_deref(),
            os,
            trash_adapter.as_ref(),
            &trash_env,
            &remote_mounts,
        ) {
            plan.blocked.push(Blocked {
                path: target.path.clone(),
                reason,
            });
            continue;
        }
        accepted.push((
            key,
            Target {
                path: PathBuf::from(norm),
                ..target.clone()
            },
        ));
    }

    accepted.sort_by(|left, right| left.1.path.cmp(&right.1.path));
    let mut outer: Vec<(String, Target)> = Vec::new();
    for (key, target) in accepted {
        if outer
            .iter()
            .any(|(candidate_key, _)| within_remote(&key, candidate_key, os))
        {
            plan.covered.push(target);
        } else {
            outer.push((key, target));
        }
    }
    plan.targets = outer.into_iter().map(|(_, target)| target).collect();
    plan.reclaim = plan.targets.iter().map(|target| target.bytes).sum();
    plan
}

fn validate_identity(
    identity: Option<&HostIdentity>,
) -> Result<&HostIdentity, &'static str> {
    let Some(identity) = identity else {
        return Err("remote scan has no host identity");
    };
    if identity.hostname.is_empty()
        || !identity
            .hostname
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
    {
        return Err("remote scan has an invalid hostname");
    }
    if let Some(id) = &identity.machine_id
        && (id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err("remote scan has an invalid machine ID");
    }
    Ok(identity)
}

fn normalize_remote(path: &Path, os: TrashOs) -> Result<String, &'static str> {
    match os {
        TrashOs::Linux | TrashOs::MacOs => normalize_unix(path),
        TrashOs::Windows => normalize_windows_remote(path),
    }
}

fn normalize_unix(path: &Path) -> Result<String, &'static str> {
    let Some(text) = path.to_str() else {
        return Err("path is not valid UTF-8");
    };
    if text.is_empty() || !text.starts_with('/') {
        return Err("relative path cannot be removed");
    }
    if text.chars().any(char::is_control) {
        return Err("path contains control characters");
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in text.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn normalize_windows_remote(path: &Path) -> Result<String, &'static str> {
    let Some(text) = path.to_str() else {
        return Err("path is not valid UTF-8");
    };
    if text.chars().any(char::is_control) {
        return Err("path contains control characters");
    }
    let stripped = text.strip_prefix(r"\\?\").unwrap_or(text);
    let bytes = stripped.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return Err("relative path cannot be removed");
    }
    let drive = bytes[0].to_ascii_uppercase() as char;
    let mut parts: Vec<&str> = Vec::new();
    for segment in stripped[3..].split(['\\', '/']) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        Ok(format!("{drive}:\\"))
    } else {
        Ok(format!("{drive}:\\{}", parts.join("\\")))
    }
}

fn remote_key(norm: &str, os: TrashOs) -> String {
    match os {
        TrashOs::Linux => norm.to_owned(),
        TrashOs::MacOs => {
            let folded = match norm.strip_prefix("/System/Volumes/Data/") {
                Some(rest) if !rest.is_empty() => format!("/{rest}"),
                _ => norm.to_owned(),
            };
            folded.to_ascii_lowercase()
        }
        TrashOs::Windows => {
            let stripped = norm.strip_prefix(r"\\?\").unwrap_or(norm);
            stripped.replace('/', "\\").to_ascii_lowercase()
        }
    }
}

fn is_remote_fs_root(norm: &str, key: &str, os: TrashOs) -> bool {
    match os {
        TrashOs::Linux | TrashOs::MacOs => norm == "/" || key == "/",
        TrashOs::Windows => {
            let bytes = key.as_bytes();
            bytes.len() == 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
        }
    }
}

fn within_remote(path: &str, base: &str, os: TrashOs) -> bool {
    match os {
        TrashOs::Linux | TrashOs::MacOs => within_unix(path, base),
        TrashOs::Windows => {
            if path == base {
                return true;
            }
            if is_remote_fs_root(base, base, TrashOs::Windows) {
                return path
                    .get(..3)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(base));
            }
            path.strip_prefix(base)
                .is_some_and(|rest| rest.starts_with('\\'))
        }
    }
}

fn within_unix(path: &str, base: &str) -> bool {
    if base == "/" {
        return path.starts_with('/');
    }
    path == base
        || path
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn remote_mount_roots(
    root_norm: &str,
    disk_root: Option<&Path>,
    os: TrashOs,
) -> Vec<PathBuf> {
    let mut mounts = vec![PathBuf::from(root_norm)];
    if let Some(disk_root) = disk_root
        .and_then(|dir| normalize_remote(dir, os).ok())
        .map(PathBuf::from)
        && !mounts.contains(&disk_root)
    {
        mounts.push(disk_root);
    }
    let fs_root = match os {
        TrashOs::Linux | TrashOs::MacOs => PathBuf::from("/"),
        TrashOs::Windows => {
            let drive = root_norm
                .as_bytes()
                .first()
                .filter(|b| b.is_ascii_alphabetic())
                .map_or('C', |b| (*b as char).to_ascii_uppercase());
            PathBuf::from(format!("{drive}:\\"))
        }
    };
    if !mounts.contains(&fs_root) {
        mounts.push(fs_root);
    }
    mounts
}

fn windows_drive_prefix(norm: &str) -> Option<String> {
    let bytes = norm.as_bytes();
    (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        .then(|| format!("{}:\\", bytes[0].to_ascii_uppercase() as char))
}

#[allow(
    clippy::too_many_arguments,
    reason = "remote guard checks pass pre-normalized keys and reused trash adapter state"
)]
fn refuse_remote(
    norm: &str,
    key: &str,
    root_norm: &str,
    root_key: &str,
    home_key: Option<&str>,
    os: TrashOs,
    trash_adapter: &dyn TrashAdapter,
    trash_env: &TrashEnv,
    remote_mounts: &[PathBuf],
) -> Option<String> {
    if is_remote_fs_root(norm, key, os) {
        return Some("the filesystem root cannot be removed".into());
    }
    if key == root_key || norm == root_norm {
        return Some("the scanned root cannot be removed".into());
    }
    if os == TrashOs::Windows
        && let Some(bad) = norm
            .split('\\')
            .skip(1)
            .find(|seg| !seg.is_empty() && misread_by_win32(seg))
    {
        return Some(format!(
            "Windows would read {bad} as a different name, and remove that"
        ));
    }
    if let Some(home) = home_key {
        if key == home {
            return Some("the home directory cannot be removed".into());
        }
        if within_remote(home, key, os) {
            return Some("it contains the home directory".into());
        }
    }
    if !within_remote(key, root_key, os) && !within_remote(norm, root_norm, os)
    {
        return Some("outside the scanned root".into());
    }
    let container_roots = remote_container_storage_roots(home_key, os);
    if container_roots
        .iter()
        .any(|base| within_remote(key, base, os))
        || (os == TrashOs::Windows && is_windows_docker_vhdx(key))
    {
        return Some(CONTAINER_STORAGE_REASON.to_owned());
    }
    let in_home = home_key.is_some_and(|home| within_remote(key, home, os));
    match os {
        TrashOs::Linux | TrashOs::MacOs => {
            if !in_home {
                for tree in REMOTE_SYSTEM_TREES {
                    let tree_key = remote_key(tree, os);
                    if within_remote(key, &tree_key, os) {
                        return Some(format!(
                            "part of the system under {tree}: \
                             remove it with the tool that installed it"
                        ));
                    }
                }
            }
            for tree in REMOTE_SYSTEM_TREES {
                let tree_key = remote_key(tree, os);
                if tree_key != key && within_remote(&tree_key, key, os) {
                    return Some(format!(
                        "it contains {tree}, which is part of the system"
                    ));
                }
            }
        }
        TrashOs::Windows => {
            if let Some(drive) = windows_drive_prefix(norm) {
                if !in_home {
                    for name in WINDOWS_REMOTE_SYSTEM_NAMES {
                        let tree = format!("{drive}{name}");
                        let tree_key = remote_key(&tree, os);
                        if within_remote(key, &tree_key, os) {
                            return Some(format!(
                                "part of the system under {tree}: use Settings, \
                                 or the program's own uninstaller"
                            ));
                        }
                    }
                }
                for name in WINDOWS_REMOTE_SYSTEM_NAMES {
                    let tree = format!("{drive}{name}");
                    let tree_key = remote_key(&tree, os);
                    if tree_key != key && within_remote(&tree_key, key, os) {
                        return Some(format!(
                            "it contains {tree}, which is part of the system"
                        ));
                    }
                }
            }
        }
    }
    if container_roots
        .iter()
        .any(|base| base != key && within_remote(base, key, os))
    {
        return Some(CONTAINER_STORAGE_REASON.to_owned());
    }
    let tool_os = match os {
        TrashOs::MacOs => ToolCleanerOs::MacOs,
        TrashOs::Linux => ToolCleanerOs::Linux,
        TrashOs::Windows => ToolCleanerOs::Windows,
    };
    let tool_env = ToolCleanerEnv::with_home(trash_env.home.as_deref());
    let tool_roots: Vec<String> = ToolCleanerFactory::create_for(tool_os)
        .tool_home_roots(&tool_env)
        .into_iter()
        .map(|p| remote_key(&p.to_string_lossy(), os))
        .collect();
    if tool_roots
        .iter()
        .any(|troot| key == troot || within_remote(troot, key, os))
    {
        return Some(TOOL_HOME_ROOT_REASON.to_owned());
    }
    match trash_adapter.classify(Path::new(norm), trash_env, remote_mounts) {
        TrashDisposition::NotTrash => None,
        TrashDisposition::BlockedAlways(reason) => Some(reason.to_owned()),
        TrashDisposition::Container(_) | TrashDisposition::Entry { .. } => {
            Some(ALREADY_IN_TRASH_REASON.to_owned())
        }
    }
}

fn remote_container_storage_roots(
    home_key: Option<&str>,
    os: TrashOs,
) -> Vec<String> {
    let mut roots = Vec::new();
    match os {
        TrashOs::MacOs => {
            if let Some(home) = home_key {
                let prefix = if home == "/" { "" } else { home };
                roots.push(format!(
                    "{prefix}/library/containers/com.docker.docker/data/vms"
                ));
                roots.push(format!("{prefix}/orbstack"));
                roots.push(format!("{prefix}/.colima"));
                roots.push(format!("{prefix}/.lima"));
            }
        }
        TrashOs::Linux => {
            roots.push("/var/lib/docker".to_owned());
            roots.push("/var/lib/containerd".to_owned());
            if let Some(home) = home_key {
                let prefix = if home == "/" { "" } else { home };
                roots.push(format!("{prefix}/.local/share/docker"));
                roots.push(format!("{prefix}/.local/share/containers/storage"));
            }
        }
        TrashOs::Windows => {
            if let Some(home) = home_key {
                let prefix = home.trim_end_matches('\\');
                roots.push(format!(r"{prefix}\appdata\local\docker\wsl\data"));
                roots.push(format!(r"{prefix}\appdata\local\docker\wsl\disk"));
            }
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn target(path: &Path, bytes: u64) -> Target {
        Target {
            path: path.to_path_buf(),
            bytes,
            is_dir: path.is_dir(),
            hidden: false,
        }
    }

    /// [`system_tree`] for plain paths, keyed the way [`refuse`] keys them.
    #[cfg(not(windows))]
    fn tree_of(path: &Path, home: &Path) -> Option<&'static str> {
        system_tree(&guard_key(path), Some(&guard_key(home)))
    }

    fn tree() -> TempDir {
        let temp = TempDir::new().expect("tempdir");
        fs::create_dir_all(temp.path().join("a/b")).expect("mkdir");
        fs::write(temp.path().join("a/one.bin"), vec![b'x'; 10])
            .expect("write");
        fs::write(temp.path().join("a/c.bin"), vec![b'x'; 20]).expect("write");
        fs::create_dir_all(temp.path().join("other")).expect("mkdir");
        temp
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_media_exception_requires_an_independent_disk() {
        let views = crate::space::parse_mountinfo(
            "1 0 8:1 / / rw - ext4 /dev/root rw\n\
             2 1 0:20 / /run rw - tmpfs tmpfs rw\n\
             3 2 8:2 / /run/media/user/Games rw - ext4 /dev/sdb rw\n\
             4 2 8:1 / /run/media/user/System rw - ext4 /dev/root rw\n\
             5 2 8:2 /folder /run/media/user/Bind rw - ext4 /dev/sdb rw\n\
             6 2 0:21 / /run/media/user/Virtual rw - tmpfs tmpfs rw\n\
             7 3 8:1 /etc /run/media/user/Games/nested rw - ext4 /dev/root rw\n",
        );
        let media = media_roots(&views);
        assert_eq!(media, [PathBuf::from("/run/media/user/Games")]);
        let points: Vec<_> =
            views.iter().map(|view| view.point.clone()).collect();
        assert!(on_media(
            Path::new("/run/media/user/Games/game"),
            &points,
            &media
        ));
        for path in [
            "/run/media/user/Games",
            "/run/media/user/Games/nested/file",
            "/run/media/user/System/etc",
            "/run/media/user/Bind/file",
            "/run/media/user/Virtual/file",
            "/run/media/user/NotMounted/file",
            "/run/user/1000/file",
        ] {
            assert!(!on_media(Path::new(path), &points, &media), "{path}");
        }
        let mut stacked = views.clone();
        let mut covering = views[3].clone();
        covering.point = PathBuf::from("/run/media/user/Games");
        stacked.push(covering);
        assert!(media_roots(&stacked).is_empty(), "overmounted disk");
        assert!(media_roots(&[]).is_empty());
    }

    /// Run in a private mount namespace with the fixture described in
    /// scripts/test-linux-mounts.sh. Never changes the host's mount table.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires the isolated mount fixture"]
    fn mounted_media_and_repeated_views() {
        let table =
            fs::read_to_string("/proc/self/mountinfo").expect("mountinfo");
        assert!(
            crate::space::parse_mountinfo(&table)
                .iter()
                .any(|mount| mount.point == Path::new("/run")
                    && mount.source == "ruum-test-run")
        );
        let root = Path::new("/run/media/ruum-test");
        let mounts = read_mount_points();
        // User namespaces cannot mount a block device. Supply the media
        // classification separately; the table-policy test above covers it.
        let media = vec![root.to_path_buf()];
        let file = root.join("game");
        fs::write(&file, b"game").expect("fixture");
        assert_eq!(refuse(&file, root, None, &mounts, &media), None);
        assert!(refuse(root, Path::new("/"), None, &mounts, &media).is_some());
        assert!(refuse(&file, root, None, &mounts, &[]).is_some());
        std::os::unix::fs::symlink("/etc", root.join("link")).expect("link");
        assert!(
            refuse(
                &root.join("link/passwd"),
                &root.join("link"),
                None,
                &mounts,
                &media
            )
            .is_some()
        );
        fs::write(root.join("nested/keep"), b"keep").expect("nested");
        assert!(
            refuse(&root.join("nested/keep"), root, None, &mounts, &media)
                .is_some()
        );
        remove_permanently(&file, root).expect("delete marked game");
        assert!(!file.exists());
        assert!(root.join("nested/keep").exists());

        let scan_root = Path::new("/run/ruum-scan");
        let options = crate::scan::ScanOptions {
            apparent_size: true,
            one_filesystem: false,
            ..crate::scan::ScanOptions::default()
        };
        let tree = crate::scan::scan(scan_root, options.clone()).expect("scan");
        for name in ["one", "two", "original"] {
            assert!(
                tree.children.iter().any(|child| &*child.name == name),
                "{name}"
            );
        }
        assert!(!tree.children.iter().any(|child| &*child.name == "alias"));
        assert_eq!(tree.files, 3);
        assert_eq!(tree.bytes, 12);
        assert!(
            std::process::Command::new("mount")
                .args(["-t", "tmpfs", "tmpfs", "/run/ruum-scan/alias/nested"])
                .status()
                .expect("nested mount")
                .success()
        );
        fs::write(scan_root.join("alias/nested/unique"), b"unique")
            .expect("unique");
        let tree = crate::scan::scan(scan_root, options).expect("rescan");
        let alias = tree
            .children
            .iter()
            .find(|child| &*child.name == "alias")
            .expect("alias retained");
        assert!(
            alias
                .children
                .iter()
                .any(|child| &*child.name == "nested" && child.files == 1)
        );
    }

    #[test]
    fn a_plan_keeps_only_the_outermost_targets() {
        let temp = tree();
        let root = temp.path();
        let inner = target(&root.join("a/b"), 5);
        let outer = target(&root.join("a"), 30);
        let separate = target(&root.join("other"), 0);

        let plan =
            plan(&[inner.clone(), outer.clone(), separate.clone()], root);
        assert_eq!(plan.targets.len(), 2);
        assert!(plan.targets.contains(&outer));
        assert!(plan.targets.contains(&separate));
        assert_eq!(plan.covered.len(), 1);
        assert_eq!(plan.covered[0].path, inner.path);
        assert_eq!(plan.bytes(), 30);
    }

    /// Marks may sit on another volume — `-X` crosses filesystems, and a
    /// disk mounted under the root can be marked — but the meter measures
    /// the scanned volume, so only the marks whose bytes come back to it may
    /// be projected onto its free space.
    #[test]
    fn only_the_scanned_volumes_marks_are_projected() {
        let table = "\
/dev/mapper/root / btrfs rw,subvol=/@ 0 0
/dev/mapper/root /home btrfs rw,subvol=/@home 0 0
/dev/mapper/root /.snapshots btrfs rw,subvol=/@snapshots 0 0
/dev/mapper/data /data ext4 rw 0 0
";
        let mounts = MountTable {
            points: crate::space::parse_mounts(table)
                .iter()
                .map(|mount| guard_key(&mount.point))
                .collect(),
            media: Vec::new(),
            mounts: Some(crate::space::parse_mounts(table)),
        };
        let marked = [
            target(Path::new("/home/tobi/junk"), 100),
            target(Path::new("/data/junk"), 200),
            target(Path::new("/.snapshots/7/junk"), 400),
        ];
        let adapter = TrashAdapterFactory::create();
        let env = TrashEnv::default();
        let plan = plan_against(
            &marked,
            Path::new("/"),
            RemovalMode::Permanent,
            &mounts,
            adapter.as_ref(),
            &env,
        );
        assert!(
            plan.blocked.is_empty(),
            "a mark inside another volume is legal: {:?}",
            plan.blocked
        );
        assert_eq!(plan.bytes(), 700);
        assert_eq!(plan.reclaim(), 100, "the Btrfs subvolume is this disk");
        assert_eq!(plan.foreign(), 600, "another disk, and a snapshot");
        assert_eq!(plan.unattributed(), 0);

        // A mark inside another is removed with it, so its bytes are counted
        // once here as they are in the total.
        let nested = [
            target(Path::new("/home/tobi/junk"), 100),
            target(Path::new("/home/tobi/junk/deeper"), 60),
        ];
        let plan = plan_against(
            &nested,
            Path::new("/"),
            RemovalMode::Permanent,
            &mounts,
            adapter.as_ref(),
            &env,
        );
        assert_eq!(plan.covered.len(), 1);
        assert_eq!(plan.bytes(), 100);
        assert_eq!(plan.reclaim(), 100);

        // Where the table cannot place the paths, nothing is claimed: a
        // projection the meter cannot stand behind is worse than none.
        let partial = MountTable {
            mounts: Some(crate::space::parse_mounts(
                "/dev/mapper/data /data ext4 rw 0 0\n",
            )),
            ..MountTable::default()
        };
        let root = Path::new("/ruum-untabled");
        let plan = plan_against(
            &[target(&root.join("junk"), 50)],
            root,
            RemovalMode::Permanent,
            &partial,
            adapter.as_ref(),
            &env,
        );
        assert_eq!(plan.bytes(), 50);
        assert_eq!(plan.reclaim(), 0);
        assert_eq!(plan.foreign(), 0);
        assert_eq!(plan.unattributed(), 50, "no saving may be claimed");
    }

    #[test]
    fn the_root_and_home_are_refused() {
        let temp = tree();
        let root = temp.path();
        let home = std::env::home_dir();
        let mut targets = vec![target(Path::new("/"), 0), target(root, 0)];
        if let Some(home) = &home {
            targets.push(target(home, 0));
        }

        let plan = plan(&targets, root);
        assert!(plan.is_empty());
        assert_eq!(plan.blocked.len(), targets.len());
        assert!(
            plan.blocked
                .iter()
                .any(|blocked| blocked.reason.contains("home directory"))
                || home.is_none()
        );
    }

    /// Removing a directory takes what is inside it, so the directories
    /// above home are refused too: in a whole-disk scan, `C:\Users` is an
    /// ordinary directory, and so is `/home` without a separate volume.
    #[test]
    fn the_directories_above_home_are_refused() {
        let home = Home::of(Path::new("/home/ruum-test-user"));
        let reason =
            refuse(Path::new("/home"), Path::new("/"), Some(&home), &[], &[]);
        assert!(
            reason.is_some_and(|reason| reason.contains("home directory")),
            "the home directory is inside it"
        );
        assert_eq!(
            refuse(
                Path::new("/home/other"),
                Path::new("/"),
                Some(&home),
                &[],
                &[]
            ),
            None,
            "a sibling of home is not above it"
        );
    }

    #[test]
    fn paths_outside_the_root_are_refused() {
        let temp = tree();
        let plan = plan(&[target(Path::new("/etc/passwd"), 1)], temp.path());
        assert!(plan.is_empty());
        assert_eq!(plan.blocked[0].reason, "outside the scanned root");
    }

    #[test]
    fn sibling_prefixes_are_not_treated_as_containment() {
        let temp = tree();
        let root = temp.path();
        fs::create_dir_all(root.join("a-real")).expect("mkdir");
        let plan = plan(
            &[target(&root.join("a"), 1), target(&root.join("a-real"), 1)],
            root,
        );
        assert_eq!(plan.targets.len(), 2, "a-real is not inside a");
        assert!(plan.covered.is_empty());
    }

    #[test]
    fn normalize_resolves_dots_without_the_filesystem() {
        assert_eq!(
            normalize(Path::new("/home/tobi/./src/../src/")),
            PathBuf::from("/home/tobi/src")
        );
        assert_eq!(normalize(Path::new("a/../b")), PathBuf::from("b"));
        assert_eq!(normalize(Path::new("/..")), PathBuf::from("/"));
        assert_eq!(normalize(Path::new("../x")), PathBuf::from("../x"));
    }

    #[test]
    fn mount_points_are_recognized() {
        let temp = tree();
        assert!(!is_mount_point(temp.path()));
        // /proc is a mount point everywhere Linux runs this test.
        if Path::new("/proc/self").exists() {
            assert!(is_mount_point(Path::new("/proc")));
        }
    }

    #[test]
    fn a_directory_holding_the_home_directory_is_refused() {
        // /Users in a whole-disk scan on macOS: the same volume as /, so no
        // mount point, and removing it would empty home first.
        let home = Path::new("/Users/tobi");
        let reason = refuse(
            Path::new("/Users"),
            Path::new("/"),
            Some(&Home::of(home)),
            &[],
            &[],
        )
        .expect("refused");
        assert!(reason.contains("home directory"), "{reason}");
        assert!(
            refuse(
                Path::new("/Users/tobi/src"),
                Path::new("/"),
                Some(&Home::of(home)),
                &[],
                &[]
            )
            .is_none(),
            "inside home is the user's"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_directory_holding_a_system_tree_is_refused() {
        let home = Path::new("/Users/tobi");
        for (path, inside) in [("/opt", "/opt/homebrew"), ("/var", "/var/lib")]
        {
            let reason = refuse(
                Path::new(path),
                Path::new("/"),
                Some(&Home::of(home)),
                &[],
                &[],
            )
            .expect("refused");
            assert!(reason.contains(inside), "{path}: {reason}");
        }
        assert!(
            refuse(
                Path::new("/opt/local"),
                Path::new("/"),
                Some(&Home::of(home)),
                &[],
                &[]
            )
            .is_none(),
            "a sibling of a system tree is not its parent"
        );
    }

    #[test]
    fn a_target_with_a_mount_inside_is_refused() {
        let temp = tree();
        let root = temp.path();
        let mounts =
            vec![guard_key(&root.join("a/b")), guard_key(&root.join("other"))];
        assert_eq!(
            mount_below(&guard_key(&root.join("a")), &mounts),
            Some(guard_key(&root.join("a/b")).as_path())
        );
        assert_eq!(
            mount_below(&guard_key(&root.join("a/b")), &mounts),
            None,
            "itself"
        );
        let reason =
            refuse(&root.join("a"), root, None, &mounts, &[]).expect("refused");
        assert!(reason.contains("mounted inside"), "{reason}");
        assert_eq!(
            refuse(&root.join("a/one.bin"), root, None, &mounts, &[]),
            None
        );
    }

    #[test]
    fn nothing_is_mounted_below_a_temp_dir() {
        let temp = tree();
        assert_eq!(
            mount_below(&guard_key(temp.path()), &read_mount_points()),
            None
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn this_macs_mount_table_is_read_without_proc() {
        let mounts = read_mount_points();
        assert!(mounts.contains(&guard_key(Path::new("/"))), "{mounts:?}");
        // Asked of `mount_below` itself: `refuse` would turn /System/Volumes
        // away as a system tree before it looked at the mounts.
        assert!(
            mount_below(&guard_key(Path::new("/System/Volumes")), &mounts)
                .is_some(),
            "the Data volume is mounted there"
        );
    }

    #[test]
    fn the_mount_table_is_read_off_the_calling_thread_and_then_kept() {
        prime_mount_points();
        // The first read lands on its own thread; wait for it, briefly.
        let mut mounts = mount_points();
        for _ in 0..500 {
            if !mounts.points.is_empty() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
            mounts = mount_points();
        }
        assert_eq!(
            mounts.points,
            read_mount_table().points,
            "the same table, cached"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_volume_is_judged_by_its_mount_where_the_kernel_names_one() {
        let temp = tree();
        let dir = open_dir(rustix::fs::CWD, temp.path()).expect("open");
        let here = Volume::of(&dir).expect("volume");
        let mut other = Volume::of(&dir).expect("volume");
        assert!(here.contains(&other));
        // A btrfs subvolume: another device, the same mount.
        other.device.st_dev = other.device.st_dev.wrapping_add(1);
        other.mount = Some(7);
        let mount = Volume {
            device: here.device,
            mount: Some(7),
        };
        assert!(mount.contains(&other), "same mount, other device");
        // A bind mount: the same device, another mount.
        let bind = Volume {
            device: here.device,
            mount: Some(8),
        };
        assert!(!mount.contains(&bind));
        // No mount IDs, as on macOS: the device decides.
        let (mut plain, mut moved) = (
            Volume::of(&dir).expect("volume"),
            Volume::of(&dir).expect("volume"),
        );
        plain.mount = None;
        moved.mount = None;
        moved.device.st_dev = moved.device.st_dev.wrapping_add(1);
        assert!(!plain.contains(&moved));
    }

    #[test]
    fn macos_guard_keys_fold_the_data_volume_and_case() {
        let key = |path: &str| guard_key_for(Path::new(path), true);
        assert_eq!(
            key("/System/Volumes/Data/Users/Tobi/src"),
            PathBuf::from("/users/tobi/src")
        );
        assert_eq!(key("/Library/./Caches"), PathBuf::from("/library/caches"));
        assert_eq!(
            key("/System/Volumes/Data"),
            PathBuf::from("/system/volumes/data"),
            "the Data volume itself stays under /System"
        );
        assert_eq!(
            guard_key_for(Path::new("/Library/X"), false),
            PathBuf::from("/Library/X"),
            "Linux paths are compared as spelled"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_guards_see_through_other_spellings() {
        let home = Path::new("/Users/tobi");
        let data = Path::new(crate::space::MACOS_DATA_VOLUME);
        assert!(
            refuse(
                &data.join("Users/tobi/src"),
                data,
                Some(&Home::of(home)),
                &[],
                &[]
            )
            .is_none(),
            "home under the Data volume's name is still home"
        );
        let reason = refuse(
            Path::new("/library/caches"),
            Path::new("/"),
            Some(&Home::of(home)),
            &[],
            &[],
        )
        .expect("refused");
        assert!(reason.contains("/Library"), "{reason}");
    }

    #[test]
    fn permanent_removal_takes_nested_trees_and_hidden_files() {
        let temp = tree();
        let doomed = temp.path().join("a");
        fs::create_dir_all(doomed.join("b/c/d")).expect("mkdir");
        fs::write(doomed.join("b/c/d/.hidden"), "x").expect("write");
        fs::write(doomed.join("b/c/f"), "x").expect("write");
        remove_permanently(&doomed, temp.path()).expect("remove tree");
        assert!(!doomed.exists());
        assert!(temp.path().join("other").exists());
    }

    #[test]
    fn permanent_removal_unlinks_nested_symlinks_without_following_them() {
        let temp = tree();
        let outside = TempDir::new().expect("tempdir");
        fs::write(outside.path().join("keep"), "x").expect("write");
        link_dir(outside.path(), &temp.path().join("a/link"));
        remove_permanently(&temp.path().join("a"), temp.path())
            .expect("remove tree");
        assert!(outside.path().join("keep").exists());
    }

    #[test]
    fn permanent_removal_takes_directories_and_leaves_siblings() {
        let temp = tree();
        let doomed = temp.path().join("a/b");
        remove_permanently(&doomed, temp.path()).expect("remove dir");
        assert!(!doomed.exists());
        assert!(temp.path().join("a/c.bin").exists());
    }

    /// A link to a directory: a symbolic link on Unix, a junction on
    /// Windows, which needs no privilege to make.
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).expect("symlink");
        #[cfg(windows)]
        assert!(crate::windows::make_junction(link, target), "junction");
    }

    #[test]
    fn permanent_removal_unlinks_a_symlink_instead_of_following_it() {
        let temp = tree();
        let keep = TempDir::new().expect("tempdir");
        fs::write(keep.path().join("precious.bin"), b"data").expect("write");
        let link = temp.path().join("link");
        link_dir(keep.path(), &link);

        remove_permanently(&link, temp.path()).expect("remove link");
        assert!(fs::symlink_metadata(&link).is_err(), "the link is gone");
        assert!(keep.path().join("precious.bin").exists());
    }

    /// Marked as `a/b/x`, then `a/b` swapped for a link to somewhere else
    /// holding an `x`: that other `x` must survive.
    #[test]
    #[cfg(unix)]
    fn permanent_removal_does_not_follow_a_link_put_on_the_way_down() {
        let temp = tree();
        let keep = TempDir::new().expect("tempdir");
        fs::create_dir(keep.path().join("x")).expect("mkdir");
        fs::write(keep.path().join("x/precious.bin"), b"data").expect("write");
        let marked = temp.path().join("a/b/x");
        fs::remove_dir_all(temp.path().join("a/b")).expect("clear");
        link_dir(keep.path(), &temp.path().join("a/b"));

        let error =
            remove_permanently(&marked, temp.path()).expect_err("refused");
        assert!(error.to_string().contains("changed since"), "{error}");
        assert!(keep.path().join("x/precious.bin").exists());
    }

    #[test]
    fn a_target_reached_through_a_link_is_refused() {
        let temp = tree();
        let keep = TempDir::new().expect("tempdir");
        fs::write(keep.path().join("precious.bin"), b"data").expect("write");
        link_dir(keep.path(), &temp.path().join("link"));

        let plan = plan(
            &[target(&temp.path().join("link/precious.bin"), 4)],
            temp.path(),
        );
        assert!(plan.is_empty());
        assert!(
            plan.blocked[0].reason.contains("through a link"),
            "{}",
            plan.blocked[0].reason
        );
    }

    /// The trash follows links on the way down, so the worker asks again,
    /// whatever the mode.
    #[test]
    fn a_link_put_on_the_way_down_after_planning_stops_the_worker() {
        let temp = tree();
        let keep = TempDir::new().expect("tempdir");
        fs::create_dir(keep.path().join("x")).expect("mkdir");
        fs::write(keep.path().join("x/precious.bin"), b"data").expect("write");
        fs::create_dir(temp.path().join("a/b/x")).expect("mkdir");
        let plan = plan(&[target(&temp.path().join("a/b/x"), 0)], temp.path());
        assert_eq!(plan.targets.len(), 1);
        fs::remove_dir_all(temp.path().join("a/b")).expect("clear");
        link_dir(keep.path(), &temp.path().join("a/b"));

        let handle = spawn(plan, RemovalMode::Permanent);
        let mut outcome = None;
        for _ in 0..2000 {
            while let Some(event) = handle.poll() {
                if let RemovalEvent::Item { outcome: item, .. } = event {
                    outcome = Some(item);
                }
            }
            if outcome.is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        let error = outcome.expect("an item").expect_err("refused");
        assert!(error.contains("through a link"), "{error}");
        assert!(keep.path().join("x/precious.bin").exists());
    }

    #[test]
    fn home_is_found_by_its_real_path_too() {
        let temp = tree();
        let real = temp.path().join("data");
        fs::create_dir_all(real.join("home/user")).expect("mkdir");
        let spelled = TempDir::new().expect("tempdir");
        link_dir(&real.join("home"), &spelled.path().join("home"));
        let home = Home::of(&spelled.path().join("home/user"));
        let root = fs::canonicalize(temp.path()).expect("real root");

        let reason =
            linked(&root.join("data"), &root, Some(&root), Some(&home))
                .expect("refused");
        assert!(reason.contains("home directory"), "{reason}");
        assert_eq!(
            linked(&root.join("other"), &root, Some(&root), Some(&home)),
            None
        );
    }

    #[test]
    fn names_win32_would_misread_are_recognized() {
        for name in [
            "Users.",
            "Users ",
            "a. .",
            "NUL",
            "nul.txt",
            "Com1",
            "LPT9.log",
            "con ",
            "file:stream",
            "COM\u{b9}",
        ] {
            assert!(misread_by_win32(name), "{name:?}");
        }
        for name in ["Users", ".git", "..hidden", "console", "COM0", "LPT10"] {
            assert!(!misread_by_win32(name), "{name:?}");
        }
    }

    /// On macOS the temporary directory is under `/var`, itself a link to
    /// `/private/var`: a link above the scanned root is how it was named.
    #[test]
    fn permanent_removal_follows_links_above_the_root() {
        let temp = tree();
        let spelled = TempDir::new().expect("tempdir");
        let root = spelled.path().join("root");
        link_dir(temp.path(), &root);

        remove_permanently(&root.join("a/b"), &root).expect("removed");
        assert!(!temp.path().join("a/b").exists());
        assert!(temp.path().join("a/one.bin").exists());
    }

    #[test]
    fn a_mount_below_a_target_is_caught_again_at_removal_time() {
        let temp = tree();
        let root = temp.path();
        let mounts = vec![guard_key(&root.join("a/b"))];
        let reason = mounted(&root.join("a"), &mounts).expect("caught");
        assert!(reason.contains("mounted inside"), "{reason}");
        assert_eq!(mounted(&root.join("other"), &mounts), None);
    }

    /// Git keeps its objects read-only, which on Windows stops a plain
    /// delete; clearing an old checkout must still work.
    #[test]
    fn read_only_files_are_removed_too() {
        let temp = tree();
        let objects = temp.path().join("a/b/objects");
        fs::create_dir_all(&objects).expect("mkdir");
        let object = objects.join("pack.idx");
        fs::write(&object, b"x").expect("write");
        let mut permissions =
            fs::metadata(&object).expect("stat").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&object, permissions).expect("read-only");
        let lone = temp.path().join("a/lone.idx");
        fs::write(&lone, b"x").expect("write");
        let mut permissions = fs::metadata(&lone).expect("stat").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&lone, permissions).expect("read-only");

        remove_permanently(&lone, temp.path()).expect("a read-only file");
        remove_permanently(&temp.path().join("a/b"), temp.path())
            .expect("a directory");
        assert!(!lone.exists());
        assert!(!temp.path().join("a/b").exists());
        assert!(temp.path().join("a/c.bin").exists());
    }

    #[test]
    fn a_missing_target_reports_not_found() {
        let temp = tree();
        let error =
            remove_permanently(&temp.path().join("absent"), temp.path())
                .expect_err("missing");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn percent_encoding_escapes_what_the_spec_requires() {
        assert_eq!(percent_encode("/home/tobi/a b"), "/home/tobi/a%20b");
        assert_eq!(percent_encode("/a/b-c.d_e~f"), "/a/b-c.d_e~f");
        assert_eq!(percent_encode("/a/néw"), "/a/n%C3%A9w");
        assert_eq!(percent_encode("/a\nb"), "/a%0Ab");
    }

    #[cfg(unix)]
    #[test]
    fn trash_names_avoid_collisions() {
        let temp = TempDir::new().expect("tempdir");
        let (first, first_name) = unique_name(temp.path(), "notes");
        assert_eq!(first_name, "notes");
        fs::write(&first, b"x").expect("write");

        let (second, second_name) = unique_name(temp.path(), "notes");
        assert_eq!(second_name, "notes.1");
        assert_ne!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn the_xdg_trash_moves_a_file_and_records_where_it_came_from() {
        // A private trash directory keeps the test out of the real trash can.
        let trash = TempDir::new().expect("tempdir");
        let work = TempDir::new().expect("tempdir");
        let file = work.path().join("doomed.bin");
        fs::write(&file, b"payload").expect("write");

        trash_into(&file, trash.path()).expect("trashed");

        assert!(!file.exists());
        let moved = trash.path().join("files/doomed.bin");
        assert!(moved.exists(), "moved into the trash");
        assert_eq!(fs::read(&moved).expect("read"), b"payload");
        let info =
            fs::read_to_string(trash.path().join("info/doomed.bin.trashinfo"))
                .expect("info file");
        assert!(info.starts_with("[Trash Info]\nPath="), "{info}");
        assert!(info.contains("doomed.bin"));
        assert!(info.contains("DeletionDate="));
    }

    #[cfg(unix)]
    #[test]
    fn a_trash_info_path_is_restorable() {
        let trash = TempDir::new().expect("tempdir");
        let work = TempDir::new().expect("tempdir");
        let file = work.path().join("with space.bin");
        fs::write(&file, b"x").expect("write");
        trash_into(&file, trash.path()).expect("trashed");

        let info = fs::read_to_string(
            trash.path().join("info/with space.bin.trashinfo"),
        )
        .expect("info file");
        let recorded = info
            .lines()
            .find_map(|line| line.strip_prefix("Path="))
            .expect("a path");
        assert_eq!(recorded, percent_encode(&file.to_string_lossy()));
        assert!(recorded.ends_with("with%20space.bin"));
    }

    #[test]
    fn a_removal_run_reports_every_item_and_a_total() {
        let temp = tree();
        let root = temp.path();
        let plan = plan(
            &[
                target(&root.join("a/b"), 0),
                target(&root.join("a/c.bin"), 20),
                target(&root.join("absent"), 0),
            ],
            root,
        );
        assert_eq!(plan.targets.len(), 3);

        let handle = spawn(plan, RemovalMode::Permanent);
        let mut events = Vec::new();
        for _ in 0..2000 {
            while let Some(event) = handle.poll() {
                events.push(event);
            }
            if matches!(events.last(), Some(RemovalEvent::Done { .. })) {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }

        assert!(matches!(events[0], RemovalEvent::Start { total: 3 }));
        let items = events
            .iter()
            .filter(|event| matches!(event, RemovalEvent::Item { .. }))
            .count();
        assert_eq!(items, 3);
        match events.last() {
            Some(RemovalEvent::Done {
                removed,
                bytes,
                failed,
            }) => {
                assert_eq!(*removed, 2);
                assert_eq!(*failed, 1);
                assert_eq!(*bytes, 20);
            }
            other => panic!("expected Done, got {other:?}"),
        }
        assert!(!root.join("a/b").exists());
        assert!(root.join("a/one.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_trash_tool_is_called_with_the_path_after_a_separator() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = TempDir::new().expect("tempdir");
        let recording = temp.path().join("argv");
        let script = temp.path().join("fake-trash-put");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
                recording.display()
            ),
        )
        .expect("write the script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
            .expect("chmod");

        // A path that would be an option if the separator were missing.
        let doomed = temp.path().join("-rf");
        fs::write(&doomed, b"not this time").expect("write");
        run_tool(&script, &[], &doomed).expect("the tool ran");

        let recorded = fs::read_to_string(&recording).expect("the argv");
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, vec!["--", doomed.to_string_lossy().as_ref()]);
        assert!(doomed.exists(), "the real tool would have moved it");
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_trash_tool_reports_its_stderr() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = TempDir::new().expect("tempdir");
        let script = temp.path().join("angry-trash-put");
        fs::write(&script, "#!/bin/sh\necho 'no trash here' >&2\nexit 3\n")
            .expect("write");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
            .expect("chmod");

        let error = run_tool(&script, &[], temp.path()).expect_err("it failed");
        assert!(error.to_string().contains("no trash here"), "{error}");
    }

    #[cfg(not(windows))]
    #[test]
    #[cfg(not(any(target_os = "macos", windows)))]
    fn detection_prefers_a_tool_this_machine_has() {
        let backend = detect_trash_backend();
        if which("trash-put") {
            assert_eq!(backend, TrashBackend::TrashPut);
        }
        assert!(backend.is_available());
    }

    #[cfg(windows)]
    #[test]
    fn windows_trashes_into_the_recycle_bin() {
        let backend = detect_trash_backend();
        assert_eq!(backend, TrashBackend::RecycleBin);
        assert!(backend.is_available());
    }

    #[cfg(windows)]
    #[test]
    fn windows_system_trees_are_refused_in_a_whole_disk_scan() {
        let drive = system_drive();
        let home = drive.join(r"Users\tobi");
        let system = |relative: &str| {
            system_tree(
                &guard_key(&drive.join(relative)),
                Some(&guard_key(&home)),
            )
            .map(str::to_lowercase)
        };
        let windows = drive.join("Windows").display().to_string();
        assert!(
            system(r"WINDOWS\System32\drivers\etc\hosts").is_some(),
            "without regard to case"
        );
        assert!(system(r"Program Files\App\app.exe").is_some());
        assert!(system(r"Program Files (x86)\App").is_some());
        assert!(system(r"ProgramData\Vendor\state.db").is_some());
        assert!(system("System Volume Information").is_some());
        assert!(system("pagefile.sys").is_some());
        assert!(system("HIBERFIL.SYS").is_some());
        assert_eq!(system("Windows.old"), None, "components, not prefixes");
        assert_eq!(system(r"Users\tobi\AppData\Local\Temp"), None);
        assert_eq!(system("Games"), None);
        let reason = refuse(
            &drive.join(r"Windows\Temp"),
            &drive,
            Some(&Home::of(&home)),
            &[],
            &[],
        );
        assert!(
            reason.is_some_and(|reason| reason
                .to_lowercase()
                .contains(&windows.to_lowercase())),
            "refused as part of {windows}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_profiles_are_refused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let profiles = temp.path();
        fs::create_dir_all(profiles.join(r"tobi\Downloads")).expect("mkdir");
        fs::write(profiles.join("notes.txt"), b"x").expect("write");
        let profile = |relative: &str| {
            let path = profiles.join(relative);
            is_profile(&path, &guard_key(&path), &guard_key(profiles))
        };
        assert!(profile("tobi"));
        assert!(profile("TOBI"), "compared as Windows compares names");
        assert!(!profile("notes.txt"), "a file there is no profile");
        assert!(!profile(r"tobi\Downloads"), "inside a profile is not one");
        assert!(!profile("gone"), "nothing there is no profile");

        // The rule itself, against the profiles folder Windows reports.
        let public = crate::windows::user_profiles_dir()
            .expect("profiles folder")
            .join("Public");
        let reason = refuse(&public, &system_drive(), None, &[], &[]);
        assert!(reason.is_some_and(|reason| reason.contains("profile")));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_always_uses_the_system_trash() {
        // Whatever Homebrew put on PATH: its trash tools write a trash
        // Finder never shows.
        assert_eq!(detect_trash_backend(), TrashBackend::MacOs);
        assert!(TrashBackend::MacOs.is_available());
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "puts a file in this Mac's real Trash"]
    fn the_macos_trash_takes_a_file_and_leaves_a_linked_target() {
        let temp = TempDir::new().expect("tempdir");
        let file = temp.path().join("ruum-trash-check.txt");
        fs::write(&file, b"x").expect("write");
        let keep = temp.path().join("keep.txt");
        fs::write(&keep, b"kept").expect("write");
        let link = temp.path().join("ruum-trash-check-link");
        std::os::unix::fs::symlink(&keep, &link).expect("symlink");

        move_to_trash(&file, TrashBackend::MacOs).expect("trashed");
        move_to_trash(&link, TrashBackend::MacOs).expect("trashed");

        assert!(!file.exists());
        assert!(fs::symlink_metadata(&link).is_err(), "the link went");
        assert_eq!(fs::read(&keep).expect("read"), b"kept", "not its target");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_name_that_is_not_utf8_is_refused_before_the_trash_sees_it() {
        use std::os::unix::ffi::OsStrExt as _;
        let temp = TempDir::new().expect("tempdir");
        let odd = temp
            .path()
            .join(std::ffi::OsStr::from_bytes(b"not-\xff-utf8"));
        let error = trash_via_macos(&odd).expect_err("refused");
        assert!(error.to_string().contains("UTF-8"), "{error}");
    }

    #[test]
    #[cfg(not(windows))]
    fn system_trees_are_refused_in_a_whole_disk_scan() {
        let home = Path::new("/home/tobi");
        assert_eq!(
            tree_of(Path::new("/usr/lib/libfoo.so"), home),
            Some("/usr")
        );
        assert_eq!(
            tree_of(Path::new("/var/lib/pacman"), home),
            Some("/var/lib")
        );
        assert_eq!(tree_of(Path::new("/var/cache/pacman/pkg"), home), None);
        assert_eq!(tree_of(Path::new("/opt/thing"), home), None);
        assert_eq!(
            tree_of(Path::new("/home/linuxbrew/.linuxbrew/Cellar"), home),
            Some("/home/linuxbrew/.linuxbrew")
        );
        assert_eq!(
            tree_of(Path::new("/gnu/store/abc-hello"), home),
            Some("/gnu/store")
        );
        assert_eq!(
            tree_of(Path::new("/usrlocal"), home),
            None,
            "components, not prefixes"
        );
        let odd_home = Path::new("/usr/home/tobi");
        assert_eq!(tree_of(Path::new("/usr/home/tobi/.cache"), odd_home), None);
        let reason = refuse(
            Path::new("/etc/hosts"),
            Path::new("/"),
            Some(&Home::of(home)),
            &[],
            &[],
        );
        assert!(reason.is_some_and(|reason| reason.contains("/etc")));
    }

    #[test]
    #[cfg(not(windows))]
    fn macos_system_trees_are_refused_but_apps_are_not() {
        let home = Path::new("/Users/tobi");
        for (path, tree) in [
            ("/System/Library/Fonts", "/System"),
            ("/Library/Caches/com.apple.x", "/Library"),
            ("/private/etc/hosts", "/private"),
            ("/private/var/folders/xy", "/private"),
            ("/opt/homebrew/Cellar/git", "/opt/homebrew"),
        ] {
            assert_eq!(tree_of(Path::new(path), home), Some(tree));
        }
        // An app is uninstalled by moving it to the Trash, and a user's own
        // Library is theirs.
        for path in ["/Applications/Xcode.app", "/Users/tobi/Library/Caches"] {
            assert_eq!(tree_of(Path::new(path), home), None, "{path}");
        }
    }

    #[test]
    fn plan_for_mode_blocks_trash_targets_in_trash_mode() {
        let temp = tree();
        let root = temp.path();
        let trash = root.join(".Trash");
        fs::create_dir_all(&trash).expect("mkdir");
        fs::write(trash.join("item.bin"), b"123").expect("write");

        let mac = TrashAdapterFactory::create_for(
            crate::trash_adapter::TrashOs::MacOs,
        );
        let env = TrashEnv {
            home: Some(root.to_path_buf()),
            xdg_data_home: None,
            uid: Some(501),
        };
        let targets = [target(&trash, 3)];

        let trash_plan = plan_with_trash_adapter(
            &targets,
            root,
            RemovalMode::Trash,
            mac.as_ref(),
            &env,
        );
        assert!(trash_plan.is_empty());
        assert_eq!(trash_plan.blocked.len(), 1);
        assert_eq!(trash_plan.blocked[0].reason, ALREADY_IN_TRASH_REASON);

        let perm_plan = plan_with_trash_adapter(
            &targets,
            root,
            RemovalMode::Permanent,
            mac.as_ref(),
            &env,
        );
        assert_eq!(perm_plan.targets.len(), 1);
        assert!(perm_plan.blocked.is_empty());
    }

    #[test]
    fn plan_with_trash_adapter_blocks_other_user_and_desktop_ini_always() {
        let temp = tree();
        let root = temp.path();
        let mounts = MountTable {
            points: vec![guard_key(root)],
            media: Vec::new(),
            mounts: None,
        };
        let mac = TrashAdapterFactory::create_for(
            crate::trash_adapter::TrashOs::MacOs,
        );
        let env = TrashEnv {
            home: None,
            xdg_data_home: None,
            uid: Some(501),
        };
        let other_trashes = root.join(".Trashes/502");
        fs::create_dir_all(&other_trashes).expect("mkdir");
        for mode in [RemovalMode::Trash, RemovalMode::Permanent] {
            let p = plan_against(
                &[target(&other_trashes, 10)],
                root,
                mode,
                &mounts,
                mac.as_ref(),
                &env,
            );
            assert!(p.is_empty(), "other user's .Trashes blocked in {mode:?}");
            assert_eq!(
                p.blocked[0].reason,
                crate::trash_adapter::OTHER_USER_TRASH_REASON
            );
        }

        let win = TrashAdapterFactory::create_for(
            crate::trash_adapter::TrashOs::Windows,
        );
        let ini = root.join("$Recycle.Bin/S-1-5-21-100/desktop.ini");
        fs::create_dir_all(ini.parent().expect("parent")).expect("mkdir");
        fs::write(&ini, b"[.ShellClassInfo]").expect("write");
        for mode in [RemovalMode::Trash, RemovalMode::Permanent] {
            let p = plan_against(
                &[target(&ini, 10)],
                root,
                mode,
                &mounts,
                win.as_ref(),
                &env,
            );
            assert!(p.is_empty(), "desktop.ini blocked in {mode:?}");
            assert_eq!(
                p.blocked[0].reason,
                crate::trash_adapter::RECYCLE_BIN_METADATA_REASON
            );
        }
    }

    #[test]
    fn is_trash_target_identifies_host_trash() {
        let env = TrashEnv::current();
        if cfg!(target_os = "macos")
            && let Some(home) = env.home
        {
            assert!(is_trash_target(&home.join(".Trash")));
            assert!(is_trash_target(&home.join(".Trash/some-file")));
            assert!(!is_trash_target(&home.join("Documents")));
        } else if cfg!(windows) {
            assert!(is_trash_target(Path::new(r"C:\$Recycle.Bin")));
            assert!(is_trash_target(Path::new(r"D:\$Recycle.Bin")));
            assert!(!is_trash_target(Path::new(r"C:\Temp")));
        } else if let Some(home) = env.home {
            let xdg = env
                .xdg_data_home
                .unwrap_or_else(|| home.join(".local/share"));
            assert!(is_trash_target(&xdg.join("Trash")));
            assert!(!is_trash_target(&home.join("Documents")));
        }
    }

    #[test]
    fn worker_fails_closed_when_trash_target_reaches_spawn_in_trash_mode() {
        let env = TrashEnv::current();
        let target_path = if cfg!(target_os = "macos") {
            env.home
                .as_ref()
                .map(|h| h.join(".Trash/ruum-never-touched"))
        } else if cfg!(windows) {
            Some(PathBuf::from(r"D:\$Recycle.Bin\S-1-5-21\$RNOPE"))
        } else {
            env.home.as_ref().map(|h| {
                env.xdg_data_home
                    .as_ref()
                    .map_or_else(|| h.join(".local/share"), Clone::clone)
                    .join("Trash/files/ruum-never-touched")
            })
        };
        let Some(target_path) = target_path else {
            return;
        };
        let root = if cfg!(windows) {
            PathBuf::from(r"D:\")
        } else {
            PathBuf::from("/")
        };
        let manual_plan = Plan {
            targets: vec![target(&target_path, 1)],
            covered: Vec::new(),
            blocked: Vec::new(),
            root,
            reclaim: 0,
            foreign: 0,
        };
        let handle = spawn(manual_plan, RemovalMode::Trash);
        let mut item_outcome = None;
        for _ in 0..2000 {
            while let Some(event) = handle.poll() {
                if let RemovalEvent::Item { outcome, .. } = event {
                    item_outcome = Some(outcome);
                }
            }
            if item_outcome.is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(1));
        }
        let err = item_outcome.expect("item event").expect_err("must block");
        assert_eq!(err, ALREADY_IN_TRASH_REASON);
    }

    fn remote_target(path: &str, bytes: u64, is_dir: bool) -> Target {
        Target {
            path: PathBuf::from(path),
            bytes,
            is_dir,
            hidden: false,
        }
    }

    fn linux_remote_header(root: &str, home: Option<&str>) -> Header {
        Header::new(
            PathBuf::from(root),
            home.map(PathBuf::from),
            "linux",
            Some(HostIdentity {
                hostname: "prod-box-01".into(),
                machine_id: Some("0123456789abcdef0123456789abcdef".into()),
            }),
        )
    }

    fn macos_remote_header(root: &str, home: Option<&str>) -> Header {
        Header::new(
            PathBuf::from(root),
            home.map(PathBuf::from),
            "macos",
            Some(HostIdentity {
                hostname: "mac-studio.local".into(),
                machine_id: None,
            }),
        )
    }

    fn windows_remote_header(root: &str, home: Option<&str>) -> Header {
        Header::new(
            PathBuf::from(root),
            home.map(PathBuf::from),
            "windows",
            Some(HostIdentity {
                hostname: "win-box-01".into(),
                machine_id: None,
            }),
        )
    }

    #[test]
    fn plan_remote_blocks_missing_or_invalid_identity() {
        let mut header = linux_remote_header("/home/me", Some("/home/me"));
        header.identity = None;
        let plan = plan_remote(
            &[remote_target("/home/me/cache", 1024, true)],
            &header,
        );
        assert!(plan.targets.is_empty());
        assert_eq!(plan.blocked.len(), 1);
        assert!(
            plan.blocked[0].reason.contains("identity"),
            "{}",
            plan.blocked[0].reason
        );
        assert!(validate_header(&header).is_err());

        let mut bad_host = linux_remote_header("/home/me", Some("/home/me"));
        bad_host.identity = Some(HostIdentity {
            hostname: "bad host; rm".into(),
            machine_id: None,
        });
        assert!(validate_header(&bad_host).is_err());

        let mut bad_id = linux_remote_header("/home/me", Some("/home/me"));
        bad_id.identity = Some(HostIdentity {
            hostname: "valid-host".into(),
            machine_id: Some("short".into()),
        });
        assert!(validate_header(&bad_id).is_err());
    }

    #[test]
    fn plan_remote_blocks_outside_root_home_system_trees_and_control_chars() {
        let header = linux_remote_header("/", Some("/home/me"));
        let targets = [
            remote_target("/", 100, true),
            remote_target("/home/me", 100, true),
            remote_target("/home", 100, true),
            remote_target("/usr/local", 100, true),
            remote_target("/var", 100, true),
            remote_target("/home/me/bad\nname", 100, false),
            remote_target("/home/me/cache", 500, true),
            remote_target("/home/me/cache/nested", 200, false),
        ];
        let plan = plan_remote(&targets, &header);
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].path, PathBuf::from("/home/me/cache"));
        assert_eq!(plan.reclaim(), 500);
        assert_eq!(plan.bytes(), 500);
        assert_eq!(plan.covered.len(), 1);
        assert_eq!(
            plan.covered[0].path,
            PathBuf::from("/home/me/cache/nested")
        );
        assert_eq!(plan.blocked.len(), 6);

        let sub_header = linux_remote_header("/home/me/work", Some("/home/me"));
        let sub_plan = plan_remote(
            &[
                remote_target("/home/me/work", 100, true),
                remote_target("/home/me/other", 100, true),
                remote_target("/home/me/work/../other", 100, true),
            ],
            &sub_header,
        );
        assert!(sub_plan.targets.is_empty());
        assert_eq!(sub_plan.blocked.len(), 3);
    }

    #[test]
    fn plan_remote_folds_macos_case_and_data_volume_prefix() {
        let header = macos_remote_header("/Users/me", Some("/Users/me"));
        let plan = plan_remote(
            &[
                remote_target("/Users/me", 100, true),
                remote_target("/System/Volumes/Data/Users/me", 100, true),
                remote_target("/System/Volumes/Data/Library/Caches", 100, true),
                remote_target("/Users/me/Library/Caches/pip", 4096, true),
            ],
            &header,
        );
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(
            plan.targets[0].path,
            PathBuf::from("/Users/me/Library/Caches/pip")
        );
        assert_eq!(plan.blocked.len(), 3);
    }

    #[test]
    fn plan_remote_blocks_macos_and_linux_trash_containers_and_other_users() {
        use crate::trash_adapter::{
            ALREADY_IN_TRASH_REASON, OTHER_USER_TRASH_REASON,
        };

        let mac = macos_remote_header("/Users/me", Some("/Users/me"));
        let mac_plan = plan_remote(
            &[
                remote_target("/Users/me/.Trash", 100, true),
                remote_target("/Users/me/.Trash/old.zip", 50, false),
                remote_target(
                    "/System/Volumes/Data/Users/me/.Trash/alias.bin",
                    25,
                    false,
                ),
                remote_target("/Users/me/Library/Caches/pip", 4096, true),
            ],
            &mac,
        );
        assert_eq!(mac_plan.targets.len(), 1);
        assert_eq!(
            mac_plan.targets[0].path,
            PathBuf::from("/Users/me/Library/Caches/pip")
        );
        assert_eq!(mac_plan.blocked.len(), 3);
        for blocked in &mac_plan.blocked {
            assert_eq!(blocked.reason, ALREADY_IN_TRASH_REASON);
        }

        let mut mac_vol =
            macos_remote_header("/Volumes/USB", Some("/Users/me"));
        mac_vol.disk_root = Some(PathBuf::from("/Volumes/USB"));
        let mac_vol_plan = plan_remote(
            &[
                remote_target("/Volumes/USB/.Trashes", 100, true),
                remote_target("/Volumes/USB/.Trashes/502", 100, true),
            ],
            &mac_vol,
        );
        assert!(mac_vol_plan.targets.is_empty());
        assert_eq!(mac_vol_plan.blocked.len(), 2);
        assert_eq!(mac_vol_plan.blocked[0].reason, ALREADY_IN_TRASH_REASON);
        assert_eq!(mac_vol_plan.blocked[1].reason, OTHER_USER_TRASH_REASON);

        let linux = linux_remote_header("/home/me", Some("/home/me"));
        let linux_plan = plan_remote(
            &[
                remote_target("/home/me/.local/share/Trash", 100, true),
                remote_target(
                    "/home/me/.local/share/Trash/files/old.iso",
                    50,
                    false,
                ),
                remote_target("/home/me/.cache/pip", 2048, true),
            ],
            &linux,
        );
        assert_eq!(linux_plan.targets.len(), 1);
        assert_eq!(
            linux_plan.targets[0].path,
            PathBuf::from("/home/me/.cache/pip")
        );
        assert_eq!(linux_plan.blocked.len(), 2);
        for blocked in &linux_plan.blocked {
            assert_eq!(blocked.reason, ALREADY_IN_TRASH_REASON);
        }

        let mut linux_vol = linux_remote_header("/mnt/disk", Some("/home/me"));
        linux_vol.disk_root = Some(PathBuf::from("/mnt/disk"));
        let linux_vol_plan = plan_remote(
            &[
                remote_target("/mnt/disk/.Trash", 100, true),
                remote_target("/mnt/disk/.Trash/1000", 100, true),
                remote_target("/mnt/disk/.Trash-1000", 100, true),
            ],
            &linux_vol,
        );
        assert!(linux_vol_plan.targets.is_empty());
        assert_eq!(linux_vol_plan.blocked.len(), 3);
        assert_eq!(linux_vol_plan.blocked[0].reason, ALREADY_IN_TRASH_REASON);
        assert_eq!(linux_vol_plan.blocked[1].reason, OTHER_USER_TRASH_REASON);
        assert_eq!(linux_vol_plan.blocked[2].reason, OTHER_USER_TRASH_REASON);
    }

    #[test]
    fn plan_remote_for_explicit_trash_os_supports_windows_paths_anywhere() {
        let header = windows_remote_header(r"C:\", Some(r"C:\Users\me"));
        let plan = plan_remote_for_os(
            &[
                remote_target(r"C:\", 100, true),
                remote_target(r"C:\Users\me", 100, true),
                remote_target(r"C:\Users", 100, true),
                remote_target(r"C:\Windows\Temp", 100, true),
                remote_target(r"C:\$Recycle.Bin\S-1-5-21\old", 100, true),
                remote_target(r"C:\Users\me\nul.txt", 100, false),
                remote_target(r"C:\Users\me\AppData\Local\Temp", 4096, true),
            ],
            &header,
            TrashOs::Windows,
        );
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(
            plan.targets[0].path,
            PathBuf::from(r"C:\Users\me\AppData\Local\Temp")
        );
        assert_eq!(plan.blocked.len(), 6);
        assert_eq!(
            plan.blocked[4].reason,
            crate::trash_adapter::ALREADY_IN_TRASH_REASON
        );
    }

    #[test]
    fn plan_remote_blocks_container_storage_and_ancestors_across_all_oses() {
        let mac = macos_remote_header("/", Some("/Users/me"));
        let mac_plan = plan_remote(
            &[
                remote_target(
                    "/Users/me/Library/Containers/com.docker.docker/Data/vms/0/Docker.raw",
                    100,
                    false,
                ),
                remote_target(
                    "/Users/me/Library/Containers/com.docker.docker/Data/vms",
                    100,
                    true,
                ),
                remote_target(
                    "/Users/me/Library/Containers/com.docker.docker",
                    100,
                    true,
                ),
                remote_target("/Users/me/Library/Containers", 100, true),
                remote_target("/Users/me/Library", 100, true),
                remote_target("/Users/me/OrbStack", 100, true),
                remote_target("/Users/me/.colima", 100, true),
                remote_target("/Users/me/.lima/default", 100, true),
                remote_target("/Users/me/Library/Caches/pip", 100, true),
            ],
            &mac,
        );
        assert_eq!(mac_plan.targets.len(), 1);
        assert_eq!(
            mac_plan.targets[0].path,
            PathBuf::from("/Users/me/Library/Caches/pip")
        );
        assert_eq!(mac_plan.blocked.len(), 8);
        for blocked in &mac_plan.blocked {
            assert_eq!(blocked.reason, CONTAINER_STORAGE_REASON);
        }

        let linux = linux_remote_header("/", Some("/home/me"));
        let linux_plan = plan_remote(
            &[
                remote_target("/var/lib/docker", 100, true),
                remote_target("/var/lib/docker/overlay2", 100, true),
                remote_target("/var/lib/containerd", 100, true),
                remote_target("/home/me/.local/share/docker", 100, true),
                remote_target(
                    "/home/me/.local/share/containers/storage",
                    100,
                    true,
                ),
                remote_target("/home/me/.local/share", 100, true),
                remote_target("/home/me/.local", 100, true),
                remote_target(
                    "/home/me/.local/share/Trash/files/x",
                    100,
                    false,
                ),
                remote_target("/home/me/.cache/pip", 100, true),
            ],
            &linux,
        );
        assert_eq!(linux_plan.targets.len(), 1);
        assert_eq!(
            linux_plan.targets[0].path,
            PathBuf::from("/home/me/.cache/pip")
        );
        assert_eq!(linux_plan.blocked.len(), 8);
        for blocked in &linux_plan.blocked[..7] {
            assert_eq!(blocked.reason, CONTAINER_STORAGE_REASON);
        }

        let win = windows_remote_header(r"C:\", Some(r"C:\Users\me"));
        let win_plan = plan_remote_for_os(
            &[
                remote_target(
                    r"C:\Users\me\AppData\Local\Docker\wsl\data\ext4.vhdx",
                    100,
                    false,
                ),
                remote_target(
                    r"C:\Users\me\AppData\Local\Docker\wsl\disk\docker_data.vhdx",
                    100,
                    false,
                ),
                remote_target(
                    r"C:\Users\me\AppData\Local\Docker\wsl",
                    100,
                    true,
                ),
                remote_target(r"C:\Users\me\AppData\Local\Docker", 100, true),
                remote_target(r"C:\Users\me\AppData\Local", 100, true),
                remote_target(r"C:\Users\me\AppData", 100, true),
                remote_target(r"C:\Users\me\AppData\Local\Temp", 100, true),
            ],
            &win,
            TrashOs::Windows,
        );
        assert_eq!(win_plan.targets.len(), 1);
        assert_eq!(
            win_plan.targets[0].path,
            PathBuf::from(r"C:\Users\me\AppData\Local\Temp")
        );
        assert_eq!(win_plan.blocked.len(), 6);
        for blocked in &win_plan.blocked {
            assert_eq!(blocked.reason, CONTAINER_STORAGE_REASON);
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn local_refuse_blocks_container_storage_and_ancestors() {
        let home_dir = Path::new("/tmp/ruum-test-home");
        let home = Home::of(home_dir);
        let root = Path::new("/");
        let blocked_paths: Vec<PathBuf> = if cfg!(target_os = "macos") {
            vec![
                home_dir.join("Library/Containers/com.docker.docker/Data/vms"),
                home_dir.join("Library/Containers/com.docker.docker"),
                home_dir.join("Library/Containers"),
                home_dir.join("OrbStack/data"),
                home_dir.join(".colima"),
                home_dir.join(".lima"),
            ]
        } else {
            vec![
                PathBuf::from("/var/lib/docker"),
                PathBuf::from("/var/lib/containerd"),
                home_dir.join(".local/share/docker"),
                home_dir.join(".local/share/containers/storage"),
                home_dir.join(".local/share"),
            ]
        };
        for path in blocked_paths {
            let reason = refuse(&path, root, Some(&home), &[], &[])
                .unwrap_or_else(|| {
                    panic!("expected block for {}", path.display())
                });
            assert_eq!(reason, CONTAINER_STORAGE_REASON, "{}", path.display());
        }
        assert_eq!(
            refuse(
                &home_dir.join("Library/Caches/pip"),
                root,
                Some(&home),
                &[],
                &[],
            ),
            None
        );
    }

    type StubToolResponder = Box<
        dyn Fn(
                &Path,
                &[&str],
            )
                -> io::Result<crate::tool_cleaner::ToolCommandOutput>
            + Send
            + Sync,
    >;

    struct StubToolRunner {
        calls: std::sync::Mutex<usize>,
        responder: StubToolResponder,
    }

    impl StubToolRunner {
        fn new<F>(f: F) -> Self
        where
            F: Fn(
                    &Path,
                    &[&str],
                )
                    -> io::Result<crate::tool_cleaner::ToolCommandOutput>
                + Send
                + Sync
                + 'static,
        {
            Self {
                calls: std::sync::Mutex::new(0),
                responder: Box::new(f),
            }
        }
    }

    impl ToolCommandRunner for StubToolRunner {
        fn run_cancellable(
            &self,
            program: &Path,
            args: &[&str],
            _envs: &[(&str, std::ffi::OsString)],
            _current_dir: &Path,
            _timeouts: crate::tool_cleaner::ToolCommandTimeouts,
            cancel: Option<&AtomicBool>,
        ) -> io::Result<crate::tool_cleaner::ToolCommandOutput> {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "cancelled",
                ));
            }
            *self.calls.lock().expect("lock") += 1;
            (self.responder)(program, args)
        }
    }

    fn make_stub_bin(dir: &Path, name: &str) -> PathBuf {
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        let exe = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_owned()
        };
        let path = bin_dir.join(exe);
        fs::write(&path, b"stub").expect("write bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        path
    }

    #[test]
    fn remote_and_local_refuse_tool_home_roots_while_allowing_cache_subdirs() {
        let mac = macos_remote_header("/Users/me", Some("/Users/me"));
        let mac_plan = plan_remote_for_os(
            &[
                remote_target("/Users/me/Library/pnpm", 100, true),
                remote_target("/Users/me/.cargo", 100, true),
                remote_target("/Users/me/.bun", 100, true),
                remote_target("/Users/me/Library/pnpm/store", 100, true),
                remote_target("/Users/me/.cargo/registry/cache", 100, true),
                remote_target("/Users/me/.bun/install/cache", 100, true),
                remote_target("/Users/me/app/node_modules/pnpm", 100, true),
            ],
            &mac,
            TrashOs::MacOs,
        );
        assert_eq!(mac_plan.blocked.len(), 3);
        for b in &mac_plan.blocked {
            assert_eq!(b.reason, TOOL_HOME_ROOT_REASON);
        }
        assert_eq!(mac_plan.targets.len(), 4);

        let linux = linux_remote_header("/home/me", Some("/home/me"));
        let linux_plan = plan_remote_for_os(
            &[
                remote_target("/home/me/.local/share/pnpm", 100, true),
                remote_target("/home/me/.cargo", 100, true),
                remote_target("/home/me/.bun", 100, true),
                remote_target("/home/me/.local/share/pnpm/store", 100, true),
                remote_target("/home/me/.cargo/git/checkouts", 100, true),
            ],
            &linux,
            TrashOs::Linux,
        );
        assert_eq!(linux_plan.blocked.len(), 3);
        for b in &linux_plan.blocked {
            assert_eq!(b.reason, TOOL_HOME_ROOT_REASON);
        }
        assert_eq!(linux_plan.targets.len(), 2);

        let dir = TempDir::new().expect("tempdir");
        let home_dir = dir.path();
        let home = Home::of(home_dir);
        for blocked in [home_dir.join(".cargo"), home_dir.join(".bun")] {
            assert_eq!(
                refuse(&blocked, home_dir, Some(&home), &[], &[]),
                Some(TOOL_HOME_ROOT_REASON.to_owned())
            );
        }
        assert_eq!(
            refuse(
                &home_dir.join(".cargo/registry/cache"),
                home_dir,
                Some(&home),
                &[],
                &[],
            ),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_at_tool_cache_target_bypasses_native_cli_and_preserves_target() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("home");
        let external = dir.path().join("outside");
        fs::create_dir_all(&root).expect("mkdir root");
        fs::create_dir_all(&external).expect("mkdir external");
        let kept = external.join("important.txt");
        fs::write(&kept, b"keep-me").expect("write");

        let link_path = root.join(".pnpm-store");
        std::os::unix::fs::symlink(&external, &link_path).expect("symlink");
        let bin = make_stub_bin(dir.path(), "pnpm");

        let tool_env = ToolCleanerEnv {
            home: Some(root.clone()),
            path: Some(bin.parent().expect("bin").as_os_str().to_os_string()),
            ..ToolCleanerEnv::default()
        };
        let runner = Arc::new(StubToolRunner::new(|_, _| {
            panic!("external CLI must never be invoked for a symlink target");
        }));
        let plan = Plan {
            targets: vec![Target {
                path: link_path.clone(),
                bytes: 64,
                is_dir: false,
                hidden: true,
            }],
            root: root.clone(),
            ..Plan::default()
        };
        let trash_env = TrashEnv {
            home: Some(root),
            ..TrashEnv::default()
        };
        let handle = spawn_with_adapters(
            plan,
            RemovalMode::Permanent,
            TrashAdapterFactory::create(),
            trash_env,
            ToolCleanerFactory::create(),
            tool_env,
            runner.clone(),
        );
        while let Ok(ev) = handle.events.recv() {
            if let RemovalEvent::Done {
                removed, failed, ..
            } = ev
            {
                assert_eq!(removed, 1);
                assert_eq!(failed, 0);
                break;
            }
        }
        assert_eq!(*runner.calls.lock().expect("lock"), 0);
        assert!(kept.exists(), "symlink target must remain untouched");
        assert!(fs::symlink_metadata(&link_path).is_err());
    }

    #[test]
    fn cancelled_tool_clean_never_falls_back_to_file_deletion() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("home");
        let store = root.join(".pnpm-store");
        fs::create_dir_all(&store).expect("mkdir store");
        let payload = store.join("pkg.bin");
        fs::write(&payload, vec![b'x'; 4096]).expect("write");
        let bin = make_stub_bin(dir.path(), "pnpm");

        let tool_env = ToolCleanerEnv {
            home: Some(root.clone()),
            path: Some(bin.parent().expect("bin").as_os_str().to_os_string()),
            ..ToolCleanerEnv::default()
        };
        let runner = Arc::new(StubToolRunner::new(|_, _| {
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
        }));
        let plan = Plan {
            targets: vec![Target {
                path: store,
                bytes: 4096,
                is_dir: true,
                hidden: true,
            }],
            root: root.clone(),
            ..Plan::default()
        };
        let trash_env = TrashEnv {
            home: Some(root),
            ..TrashEnv::default()
        };
        let handle = spawn_with_adapters(
            plan,
            RemovalMode::Permanent,
            TrashAdapterFactory::create(),
            trash_env,
            ToolCleanerFactory::create(),
            tool_env,
            runner,
        );
        while let Ok(ev) = handle.events.recv() {
            if let RemovalEvent::Done {
                removed, failed, ..
            } = ev
            {
                assert_eq!(removed, 0);
                assert_eq!(failed, 0);
                break;
            }
        }
        assert!(
            payload.exists(),
            "cancelled tool command must not fall back to deleting files"
        );
    }

    #[test]
    fn prune_command_measures_actual_reclaimed_bytes_and_falls_back_on_error() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().join("home");
        let store = root.join(".pnpm-store");
        fs::create_dir_all(&store).expect("mkdir store");
        let drop_file = store.join("unused.bin");
        let keep_file = store.join("used.bin");
        fs::write(&drop_file, vec![b'a'; 8192]).expect("write drop");
        fs::write(&keep_file, vec![b'b'; 8192]).expect("write keep");
        let bin = make_stub_bin(dir.path(), "pnpm");

        let tool_env = ToolCleanerEnv {
            home: Some(root.clone()),
            path: Some(bin.parent().expect("bin").as_os_str().to_os_string()),
            ..ToolCleanerEnv::default()
        };
        let runner = Arc::new(StubToolRunner::new(move |_, _| {
            fs::remove_file(&drop_file).expect("prune removes unused file");
            Ok(crate::tool_cleaner::ToolCommandOutput {
                status_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }));
        let initial_bytes =
            scan(&store, ScanOptions::default()).expect("scan").bytes;
        let plan = Plan {
            targets: vec![Target {
                path: store.clone(),
                bytes: initial_bytes,
                is_dir: true,
                hidden: true,
            }],
            root: root.clone(),
            ..Plan::default()
        };
        let trash_env = TrashEnv {
            home: Some(root.clone()),
            ..TrashEnv::default()
        };
        let handle = spawn_with_adapters(
            plan,
            RemovalMode::Permanent,
            TrashAdapterFactory::create(),
            trash_env.clone(),
            ToolCleanerFactory::create(),
            tool_env.clone(),
            runner,
        );
        let mut reported_bytes = 0;
        while let Ok(ev) = handle.events.recv() {
            match ev {
                RemovalEvent::Item { bytes, outcome, .. } => {
                    assert!(outcome.is_ok());
                    reported_bytes = bytes;
                }
                RemovalEvent::Done { removed, .. } => {
                    assert_eq!(removed, 1);
                    break;
                }
                RemovalEvent::Start { .. } => {}
            }
        }
        let after_bytes = scan(&store, ScanOptions::default())
            .expect("scan after")
            .bytes;
        assert_eq!(
            reported_bytes,
            initial_bytes.saturating_sub(after_bytes),
            "prune must report exact scan delta rather than full dir size"
        );
        assert!(keep_file.exists());

        // Now verify automatic fallback when CLI exits non-zero.
        let failing_runner = Arc::new(StubToolRunner::new(|_, _| {
            Ok(crate::tool_cleaner::ToolCommandOutput {
                status_code: 1,
                stdout: String::new(),
                stderr: "boom".to_owned(),
            })
        }));
        let fallback_plan = Plan {
            targets: vec![Target {
                path: store.clone(),
                bytes: after_bytes,
                is_dir: true,
                hidden: true,
            }],
            root,
            ..Plan::default()
        };
        let handle2 = spawn_with_adapters(
            fallback_plan,
            RemovalMode::Permanent,
            TrashAdapterFactory::create(),
            trash_env,
            ToolCleanerFactory::create(),
            tool_env,
            failing_runner,
        );
        while let Ok(ev) = handle2.events.recv() {
            if let RemovalEvent::Done {
                removed, failed, ..
            } = ev
            {
                assert_eq!(removed, 1);
                assert_eq!(failed, 0);
                break;
            }
        }
        assert!(!store.exists(), "fallback must remove dir when CLI failed");
    }

    #[cfg(unix)]
    #[test]
    fn unix_permanent_removal_clears_readonly_dir_mode_like_go_modcache() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().to_path_buf();
        let mod_dir = root.join("go/pkg/mod/example.com");
        fs::create_dir_all(&mod_dir).expect("mkdir");
        let mod_file = mod_dir.join("go.mod");
        fs::write(&mod_file, b"module example.com\n").expect("write");
        fs::set_permissions(&mod_file, fs::Permissions::from_mode(0o444))
            .expect("chmod file");
        fs::set_permissions(&mod_dir, fs::Permissions::from_mode(0o555))
            .expect("chmod dir");

        let target_root = root.join("go/pkg/mod");
        remove_permanently_unix(&target_root, &root).expect("remove 0555 tree");
        assert!(!target_root.exists());
    }
}
