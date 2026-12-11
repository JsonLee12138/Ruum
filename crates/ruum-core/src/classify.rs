//! What a directory *is*, and whether its space can be had back.
//!
//! Colour in the treemap means a kind of data, and a hatch means reclaimable
//! space, so the two questions a cleanup tool exists to answer — "what is it"
//! and "can I delete it" — can be read off a tile at a glance.
//!
//! Both come from names. A short lookup of well-known directory names covers
//! most of a home directory; anything unmatched takes its parent's kind, and a
//! top-level directory with an unknown name takes the kind of its largest
//! recognisable child (`~/world` is mostly `.git`, so it is git). Reclaimable
//! space is the same idea, plus a sibling check where a name alone is too
//! common to trust: `target` is only a build directory beside a `Cargo.toml`.

use std::borrow::Cow;

use rayon::prelude::*;

use crate::i18n::Locale;
use crate::tree::Node;

/// A kind of data, for colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Category {
    /// Source code and checkouts.
    Code,
    /// Space agents write into: worktrees, sandboxes, experiments.
    AgentScratch,
    /// Compilers, package managers and their installs.
    Toolchain,
    /// Folders a sync client owns.
    Synced,
    /// Version-control object stores.
    Git,
    /// Pictures, music, video, games and models.
    Media,
    /// Documents, downloads and the desktop.
    Documents,
    /// Caches and other regenerable state.
    Cache,
    /// Container/VM runtime backing storage (Docker, `OrbStack`, Colima, Lima).
    Container,
    /// Nothing recognisable.
    #[default]
    Other,
}

impl Category {
    /// The categories the legend lists, in its order.
    pub const LEGEND: [Self; 9] = [
        Self::Code,
        Self::AgentScratch,
        Self::Toolchain,
        Self::Synced,
        Self::Git,
        Self::Media,
        Self::Documents,
        Self::Cache,
        Self::Container,
    ];

    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized display label for this category.
    #[must_use]
    pub const fn label_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::Code, Locale::En) => "Code",
            (Self::Code, Locale::Zh) => "代码",
            (Self::Code, Locale::Ja) => "コード",
            (Self::Code, Locale::Ko) => "코드",
            (Self::AgentScratch, Locale::En) => "Agent scratch",
            (Self::AgentScratch, Locale::Zh) => "Agent 临时区",
            (Self::AgentScratch, Locale::Ja) => "エージェント作業",
            (Self::AgentScratch, Locale::Ko) => "에이전트 작업",
            (Self::Toolchain, Locale::En) => "Toolchains",
            (Self::Toolchain, Locale::Zh) => "工具链",
            (Self::Toolchain, Locale::Ja) => "ツールチェーン",
            (Self::Toolchain, Locale::Ko) => "툴체인",
            (Self::Synced, Locale::En) => "Synced",
            (Self::Synced, Locale::Zh) => "同步盘",
            (Self::Synced, Locale::Ja) => "同期",
            (Self::Synced, Locale::Ko) => "동기화",
            (Self::Git, _) => "Git",
            (Self::Media, Locale::En) => "Media",
            (Self::Media, Locale::Zh) => "媒体",
            (Self::Media, Locale::Ja) => "メディア",
            (Self::Media, Locale::Ko) => "미디어",
            (Self::Documents, Locale::En) => "Documents",
            (Self::Documents, Locale::Zh) => "文档",
            (Self::Documents, Locale::Ja) => "書類",
            (Self::Documents, Locale::Ko) => "문서",
            (Self::Cache, Locale::En) => "Cache",
            (Self::Cache, Locale::Zh) => "缓存",
            (Self::Cache, Locale::Ja) => "キャッシュ",
            (Self::Cache, Locale::Ko) => "캐시",
            (Self::Container, Locale::En) => "Containers",
            (Self::Container, Locale::Zh) => "容器",
            (Self::Container, Locale::Ja) => "コンテナ",
            (Self::Container, Locale::Ko) => "컨테이너",
            (Self::Other, Locale::En) => "Other",
            (Self::Other, Locale::Zh) => "其他",
            (Self::Other, Locale::Ja) => "その他",
            (Self::Other, Locale::Ko) => "기타",
        }
    }
}

/// Why a directory's space can be had back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reclaim {
    /// A cache: whatever wrote it will write it again.
    Regenerable,
    /// A sync client's old versions of files.
    SyncHistory,
    /// A package manager's content store.
    PackageStore,
    /// Compiler or bundler output beside its sources.
    BuildOutput,
    /// Installed dependencies beside their manifest.
    Reinstallable,
    /// Container or sandbox image layers.
    SandboxLayers,
    /// Sandbox or VM snapshots.
    Snapshots,
    /// Already deleted, still on disk.
    Trash,
    /// Scratch space meant to be thrown away.
    Temporary,
}

impl Reclaim {
    /// The reason, as the "Worth a look" list says it.
    pub const fn label(self) -> &'static str {
        self.label_in(Locale::En)
    }

    /// Localized reason for why this space can be reclaimed.
    #[must_use]
    pub const fn label_in(self, locale: Locale) -> &'static str {
        match (self, locale) {
            (Self::Regenerable, Locale::En) => "regenerable",
            (Self::Regenerable, Locale::Zh) => "可重建",
            (Self::Regenerable, Locale::Ja) => "再生成可能",
            (Self::Regenerable, Locale::Ko) => "재생성 가능",
            (Self::SyncHistory, Locale::En) => "sync history",
            (Self::SyncHistory, Locale::Zh) => "同步历史",
            (Self::SyncHistory, Locale::Ja) => "同期履歴",
            (Self::SyncHistory, Locale::Ko) => "동기화 기록",
            (Self::PackageStore, Locale::En) => "package store",
            (Self::PackageStore, Locale::Zh) => "包缓存",
            (Self::PackageStore, Locale::Ja) => "パッケージストア",
            (Self::PackageStore, Locale::Ko) => "패키지 저장소",
            (Self::BuildOutput, Locale::En) => "build output",
            (Self::BuildOutput, Locale::Zh) => "构建产物",
            (Self::BuildOutput, Locale::Ja) => "ビルド出力",
            (Self::BuildOutput, Locale::Ko) => "빌드 출력",
            (Self::Reinstallable, Locale::En) => "reinstallable",
            (Self::Reinstallable, Locale::Zh) => "可重装依赖",
            (Self::Reinstallable, Locale::Ja) => "再インストール可",
            (Self::Reinstallable, Locale::Ko) => "재설치 가능",
            (Self::SandboxLayers, Locale::En) => "sandbox layers",
            (Self::SandboxLayers, Locale::Zh) => "沙箱镜像层",
            (Self::SandboxLayers, Locale::Ja) => "サンドボックス層",
            (Self::SandboxLayers, Locale::Ko) => "샌드박스 레이어",
            (Self::Snapshots, Locale::En) => "snapshots",
            (Self::Snapshots, Locale::Zh) => "快照",
            (Self::Snapshots, Locale::Ja) => "スナップショット",
            (Self::Snapshots, Locale::Ko) => "스냅샷",
            (Self::Trash, Locale::En) => "trash",
            (Self::Trash, Locale::Zh) => "废纸篓",
            (Self::Trash, Locale::Ja) => "ゴミ箱",
            (Self::Trash, Locale::Ko) => "휴지통",
            (Self::Temporary, Locale::En) => "temporary",
            (Self::Temporary, Locale::Zh) => "临时文件",
            (Self::Temporary, Locale::Ja) => "一時ファイル",
            (Self::Temporary, Locale::Ko) => "임시 파일",
        }
    }
}

/// Bytes of a name lowercased on the stack.
const LOWERED: usize = 32;

/// `name` lowercased, on the stack when it fits in [`LOWERED`] bytes: a
/// directory on a whole disk is looked up twice for each of hundreds of
/// thousands, and a string allocated each time was most of what
/// classifying cost. A longer name is rare enough to allocate.
fn lowered<'a>(name: &str, buffer: &'a mut [u8; LOWERED]) -> Cow<'a, str> {
    let Some(bytes) = buffer.get_mut(..name.len()) else {
        return Cow::Owned(name.to_ascii_lowercase());
    };
    bytes.copy_from_slice(name.as_bytes());
    bytes.make_ascii_lowercase();
    // ASCII lowercasing keeps UTF-8.
    Cow::Borrowed(std::str::from_utf8(bytes).unwrap_or_default())
}

/// The kind a directory name announces on its own, if any.
pub fn category_of_name(name: &str) -> Option<Category> {
    let mut buffer = [0; LOWERED];
    let lower = lowered(name, &mut buffer);
    // Windows: a work or school account's folder carries the organisation,
    // `OneDrive - Contoso`, and Dropbox's does the same, `Dropbox (Contoso)`.
    if lower.starts_with("onedrive - ") || lower.starts_with("dropbox (") {
        return Some(Category::Synced);
    }
    let category = match &*lower {
        "src" | "code" | "projects" | "repos" | "dev" | "work"
        | "workspace" | "workspaces" | "github.com" | "gitlab.com"
        | "sites" | "development" => Category::Code,
        ".codex" | ".claude" | ".herdr" | ".pi" | ".cursor" | ".aider"
        | ".gemini" | ".continue" | ".windsurf" | ".microsandbox" | ".omp"
        | ".agents" | ".openai" | "tries" | "worktrees" | "experiments"
        | "scratch" | "playground" => Category::AgentScratch,
        ".cargo" | ".rustup" | ".local" | ".npm" | ".pnpm-store" | "pnpm"
        | ".bun" | ".deno" | "go" | ".gradle" | ".m2" | ".platformio"
        | "mise" | ".mise" | ".pyenv" | ".nvm" | ".gem" | "gem" | ".rbenv"
        | ".espressif" | ".arduino15" | ".config" | ".vscode" | ".zig"
        | ".rye" | ".conda" | "anaconda3" | "miniconda3" | ".opam"
        | ".ghcup" | ".stack" | ".julia" | ".dotnet" | ".android"
        | ".sdkman" | ".volta" | ".yarn" | ".java" | ".nuget"
        // macOS: Xcode's and the simulators' state in ~/Library/Developer.
        // Not `Developer` itself: ~/Developer is where Apple puts projects.
        | "xcode" | "coresimulator" => Category::Toolchain,
        "sync" | "dropbox" | "nextcloud" | "google drive" | "onedrive"
        | "pclouddrive" | "mega" | ".stversions"
        // macOS: iCloud Drive, and the File Provider clients (Dropbox,
        // Google Drive, OneDrive) since macOS 12.
        | "mobile documents" | "cloudstorage"
        // Windows: iCloud for Windows.
        | "iclouddrive" => Category::Synced,
        ".git" => Category::Git,
        "pictures" | "photos" | "music" | "videos" | "movies" | "steam"
        | "steamlibrary" | "steamapps" | "emulation"
        | "models" | ".ollama" | ".lmstudio" | "games" | "wineprefix" => {
            Category::Media
        }
        "documents" | "desktop" | "downloads" | "books" | "notes"
        | "obsidian" | "public" | "templates" => Category::Documents,
        ".cache" | "cache" | "caches" | ".ccache" | ".sccache" | "_cacache"
        | "__pycache__" | "node_modules" | "trash" | ".trash" | "tmp"
        | ".tmp" | "deriveddata" | "ios devicesupport"
        | "watchos devicesupport"
        // Windows: see `reclaim_of`.
        | "temp" | "$recycle.bin" | "npm-cache" | "v3-cache" | "inetcache"
        | "d3dscache" | "dxcache" | "glcache" | "crashdumps" => Category::Cache,
        "com.docker.docker" | "orbstack" | ".orbstack" | ".colima"
        | ".lima" => Category::Container,
        _ => return None,
    };
    Some(category)
}

/// Whether a directory's space can be had back, judged from its name, the
/// kind of the directory holding it, and its siblings' names.
pub fn reclaim_of(
    name: &str,
    parent: Category,
    has_sibling: impl Fn(&str) -> bool,
) -> Option<Reclaim> {
    if parent == Category::Container {
        return None;
    }
    let mut buffer = [0; LOWERED];
    let lower = lowered(name, &mut buffer);
    let reclaim = match &*lower {
        ".cache" | "cache" | "caches" | ".ccache" | ".sccache" | "_cacache"
        // Windows' own caches in AppData\Local: npm's, NuGet's downloads,
        // the browser engine's, and compiled shaders, Direct3D's and the
        // graphics driver's, all rebuilt as they are needed.
        | "npm-cache" | "v3-cache" | "inetcache" | "d3dscache" | "dxcache"
        | "glcache"
        // Symbols Xcode copies off a device it meets, and copies again the
        // next time that device is plugged in.
        | "ios devicesupport" | "watchos devicesupport" => Reclaim::Regenerable,
        ".stversions" => Reclaim::SyncHistory,
        ".pnpm-store" => Reclaim::PackageStore,
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache"
        | ".next" | ".turbo" | ".parcel-cache"
        // Xcode's build products and indexes, rebuilt on the next build.
        | "deriveddata" => Reclaim::BuildOutput,
        // ~/Library/Logs, told apart from a project's logs by its neighbour.
        "logs" if has_sibling("Application Support") => Reclaim::Temporary,
        // Too common to trust alone: only a build directory beside a manifest.
        "target" if has_sibling("Cargo.toml") => Reclaim::BuildOutput,
        "node_modules" if has_sibling("package.json") => Reclaim::Reinstallable,
        // Layers and snapshots are only disposable inside sandbox state.
        "layers" if parent == Category::AgentScratch => Reclaim::SandboxLayers,
        "snapshots" if parent == Category::AgentScratch => Reclaim::Snapshots,
        "trash" | ".trash" | "$recycle.bin" => Reclaim::Trash,
        // `Temp` is where Windows puts temporary files, in AppData\Local;
        // `CrashDumps` beside it holds dumps of programs that crashed.
        "tmp" | ".tmp" | "temp" | "crashdumps" => Reclaim::Temporary,
        _ => return None,
    };
    Some(reclaim)
}

/// Assign a category and a reclaim reason to every node beneath `root`.
///
/// Top-down: a node's own name wins, otherwise it inherits. Reclaimable
/// space is inherited too, so everything under a cache is hatched.
pub fn classify(root: &mut Node) {
    root.category = Category::Other;
    root.reclaim = None;
    for index in 0..root.children.len() {
        let siblings = &root.children;
        let has_sibling =
            |wanted: &str| siblings.iter().any(|name| &*name.name == wanted);
        let child = &siblings[index];
        // A top-level directory with an unknown name takes the kind of its
        // largest recognisable child: `~/world` is mostly `.git`.
        let category = category_of_name(&child.name)
            .or_else(|| {
                is_container_storage(child, Category::Other, Some(&root.name))
                    .then_some(Category::Container)
            })
            .or_else(|| is_git_store(child).then_some(Category::Git))
            .or_else(|| dominant_child_category(child))
            .unwrap_or(Category::Other);
        let reclaim = (category != Category::Container && child.is_dir())
            .then(|| reclaim_of(&child.name, Category::Other, has_sibling))
            .flatten();
        classify_below(
            &mut root.children[index],
            category,
            reclaim,
            Some(&root.name),
            1,
        );
    }
}

fn classify_below(
    node: &mut Node,
    category: Category,
    reclaim: Option<Reclaim>,
    parent_name: Option<&str>,
    depth: usize,
) {
    node.category = category;
    node.reclaim = reclaim;
    // Most directories hold only files, which take this one's kind as
    // they are: no list of kinds to build, no call per file.
    if !node.children.iter().any(Node::is_dir) {
        for child in &mut node.children {
            child.category = category;
            child.reclaim = reclaim;
        }
        return;
    }
    // See `tree::PARALLEL_LEVELS`: parallel only near the top. Deeper, the
    // children are decided and descended one at a time, with no list of
    // decisions: there are half a million directories to get through.
    if depth < crate::tree::PARALLEL_LEVELS {
        let kinds: Vec<(Category, Option<Reclaim>)> = (0..node.children.len())
            .map(|index| {
                kind_of(
                    &node.children,
                    index,
                    category,
                    reclaim,
                    Some(&node.name),
                    parent_name,
                )
            })
            .collect();
        let node_name: &str = &node.name;
        let children = &mut node.children;
        children.par_iter_mut().zip(kinds).for_each(
            |(child, (category, reclaim))| {
                classify_below(
                    child,
                    category,
                    reclaim,
                    Some(node_name),
                    depth + 1,
                );
            },
        );
    } else {
        let node_name: &str = &node.name;
        let children = &mut node.children;
        for index in 0..children.len() {
            let (category, reclaim) = kind_of(
                children,
                index,
                category,
                reclaim,
                Some(node_name),
                parent_name,
            );
            classify_below(
                &mut children[index],
                category,
                reclaim,
                Some(node_name),
                depth + 1,
            );
        }
    }
}

fn reclaim_of_with_ancestors(
    name: &str,
    parent: Category,
    parent_name: Option<&str>,
    grandparent_name: Option<&str>,
    has_sibling: impl Fn(&str) -> bool,
) -> Option<(Option<Category>, Reclaim)> {
    if parent == Category::Container {
        return None;
    }
    let mut buffer = [0; LOWERED];
    let lower = lowered(name, &mut buffer);
    let eq_ci = |opt: Option<&str>, expected: &str| {
        opt.is_some_and(|val| val.eq_ignore_ascii_case(expected))
    };
    let specific = match &*lower {
        "store" if eq_ci(parent_name, "pnpm") => {
            Some((Some(Category::Cache), Reclaim::PackageStore))
        }
        "cache" | "src"
            if eq_ci(parent_name, "registry")
                && eq_ci(grandparent_name, ".cargo") =>
        {
            Some((Some(Category::Cache), Reclaim::PackageStore))
        }
        "db" | "checkouts"
            if eq_ci(parent_name, "git")
                && eq_ci(grandparent_name, ".cargo") =>
        {
            Some((Some(Category::Cache), Reclaim::PackageStore))
        }
        "cache"
            if eq_ci(parent_name, "install")
                && eq_ci(grandparent_name, ".bun") =>
        {
            Some((Some(Category::Cache), Reclaim::PackageStore))
        }
        "mod" if eq_ci(parent_name, "pkg") && eq_ci(grandparent_name, "go") => {
            Some((Some(Category::Cache), Reclaim::PackageStore))
        }
        "cache" if eq_ci(parent_name, "uv") => {
            Some((Some(Category::Cache), Reclaim::Regenerable))
        }
        "go-build" if eq_ci(parent_name, "local") => {
            Some((Some(Category::Cache), Reclaim::Regenerable))
        }
        _ => None,
    };
    if specific.is_some() {
        return specific;
    }
    reclaim_of(name, parent, has_sibling).map(|base| (None, base))
}

/// What the child at `index` is, given what its parent is: its own name
/// wins, otherwise it inherits. A file always inherits.
fn kind_of(
    siblings: &[Node],
    index: usize,
    category: Category,
    reclaim: Option<Reclaim>,
    parent_name: Option<&str>,
    grandparent_name: Option<&str>,
) -> (Category, Option<Reclaim>) {
    let child = &siblings[index];
    if !child.is_dir() {
        return (category, reclaim);
    }
    let has_sibling =
        |wanted: &str| siblings.iter().any(|name| &*name.name == wanted);
    let ancestor_match = (category != Category::Container).then(|| {
        reclaim_of_with_ancestors(
            &child.name,
            category,
            parent_name,
            grandparent_name,
            has_sibling,
        )
    });
    let (override_cat, matched_reclaim) = match ancestor_match.flatten() {
        Some((cat, rec)) => (cat, Some(rec)),
        None => (None, None),
    };
    let child_category = override_cat
        .or_else(|| category_of_name(&child.name))
        .or_else(|| {
            is_container_storage(child, category, parent_name)
                .then_some(Category::Container)
        })
        .or_else(|| is_git_store(child).then_some(Category::Git))
        .unwrap_or(category);
    let child_reclaim = if child_category == Category::Container {
        None
    } else {
        reclaim.or(matched_reclaim)
    };
    (child_category, child_reclaim)
}

fn is_container_storage(
    node: &Node,
    parent: Category,
    parent_name: Option<&str>,
) -> bool {
    if !node.is_dir() {
        return false;
    }
    let has_child = |wanted: &str| {
        node.children
            .iter()
            .any(|child| child.name.eq_ignore_ascii_case(wanted))
    };
    let mut buffer = [0; LOWERED];
    let lower = lowered(&node.name, &mut buffer);
    match &*lower {
        "com.docker.docker" | "orbstack" | ".orbstack" | ".colima"
        | ".lima" => true,
        "docker" => {
            parent == Category::Container
                || parent_name.is_some_and(|p| {
                    p.eq_ignore_ascii_case("local")
                        || p.eq_ignore_ascii_case("share")
                        || p.eq_ignore_ascii_case("lib")
                })
                || has_child("wsl")
                || has_child("vms")
                || has_child("overlay2")
                || has_child("buildkit")
                || has_child("containers")
                || has_child("volumes")
                || has_child("image")
        }
        "containerd" => {
            parent == Category::Container
                || parent_name.is_some_and(|p| p.eq_ignore_ascii_case("lib"))
                || has_child("tmpmounts")
                || node
                    .children
                    .iter()
                    .any(|child| child.name.starts_with("io.containerd."))
        }
        "containers" => parent == Category::Container || has_child("storage"),
        "wsl" | "vms" => {
            parent == Category::Container
                || parent_name.is_some_and(|p| {
                    p.eq_ignore_ascii_case("docker")
                        || p.eq_ignore_ascii_case("data")
                })
                || has_child("data")
                || has_child("disk")
                || has_child("Docker.raw")
        }
        _ => false,
    }
}

/// The kind of an unknown directory, from what fills it: the first
/// recognisable name down the largest children, a few levels deep.
fn dominant_child_category(node: &Node) -> Option<Category> {
    let mut node = node;
    for _ in 0..3 {
        if let Some(category) = node
            .children
            .iter()
            .filter(|child| child.is_dir())
            .find_map(|child| {
                category_of_name(&child.name)
                    .or_else(|| is_git_store(child).then_some(Category::Git))
            })
        {
            return Some(category);
        }
        node = node.children.iter().find(|child| child.is_dir())?;
    }
    None
}

/// A git object store by its shape, whatever it is called: a bare
/// repository, or a `.git` directory, has `objects`, `refs` and `HEAD`.
pub fn is_git_store(node: &Node) -> bool {
    let has =
        |wanted: &str| node.children.iter().any(|child| &*child.name == wanted);
    node.is_dir() && has("objects") && has("refs") && has("HEAD")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Metric, NodeKind, aggregate};

    fn file(name: &str, bytes: u64) -> Node {
        Node::entry(name, NodeKind::File, bytes)
    }

    fn dir(name: &str, children: Vec<Node>) -> Node {
        let mut node = Node::directory(name);
        node.children = children;
        node
    }

    fn home() -> Node {
        let mut home = dir(
            "tobi",
            vec![
                dir(
                    "src",
                    vec![dir(
                        "tries",
                        vec![dir("2026-09-01", vec![file("a", 1)])],
                    )],
                ),
                dir(
                    ".cache",
                    vec![dir("kache", vec![dir("store", vec![file("b", 1)])])],
                ),
                dir(
                    "world",
                    vec![
                        dir(".git", vec![dir("objects", vec![file("c", 9)])]),
                        file("README", 1),
                    ],
                ),
                dir(
                    "rust-thing",
                    vec![
                        file("Cargo.toml", 1),
                        dir("target", vec![file("d", 5)]),
                    ],
                ),
                dir("js-thing", vec![dir("target", vec![file("e", 5)])]),
                dir(
                    ".microsandbox",
                    vec![
                        dir("cache", vec![dir("layers", vec![file("f", 1)])]),
                        dir("snapshots", vec![file("g", 1)]),
                    ],
                ),
                dir("Sync", vec![dir(".stversions", vec![file("h", 1)])]),
                dir("mystery", vec![file("i", 1)]),
                dir(
                    "monorepo",
                    vec![dir(
                        "git",
                        vec![
                            file("HEAD", 1),
                            dir("refs", vec![]),
                            dir("objects", vec![file("pack", 50)]),
                        ],
                    )],
                ),
            ],
        );
        aggregate(&mut home, Metric::Bytes);
        classify(&mut home);
        home
    }

    fn named<'a>(node: &'a Node, path: &[&str]) -> &'a Node {
        let mut node = node;
        for part in path {
            node = node
                .children
                .iter()
                .find(|child| &*child.name == *part)
                .unwrap_or_else(|| panic!("no {part}"));
        }
        node
    }

    /// Regression: a Steam library on a second drive was named by the
    /// `temp` folder Steam keeps in `steamapps`, so a disk of games showed
    /// as cache.
    #[test]
    fn a_steam_library_on_another_drive_is_media_not_its_temp_folder() {
        let mut root = dir(
            "data",
            vec![dir(
                "SteamLibrary",
                vec![dir(
                    "steamapps",
                    vec![
                        dir("temp", vec![file("partial", 1)]),
                        dir("common", vec![file("game.pak", 1_000)]),
                    ],
                )],
            )],
        );
        aggregate(&mut root, Metric::Bytes);
        classify(&mut root);
        let library = &root.children[0];
        assert_eq!(library.category, Category::Media);
        let common = library.children[0].child_named("common").expect("common");
        assert_eq!(common.category, Category::Media);
        assert_eq!(common.reclaim, None, "installed games are not hatched");
    }

    #[test]
    fn steam_libraries_and_emulation_are_media_not_disposable_caches() {
        for name in ["SteamLibrary", "steamapps", "Emulation"] {
            assert_eq!(category_of_name(name), Some(Category::Media));
            assert_eq!(reclaim_of(name, Category::Other, |_| false), None);
        }
    }

    #[test]
    fn names_announce_their_kind_and_children_inherit_it() {
        let home = home();
        assert_eq!(named(&home, &["src"]).category, Category::Code);
        // `tries` is agent scratch even inside code: it is what agents write.
        assert_eq!(
            named(&home, &["src", "tries"]).category,
            Category::AgentScratch
        );
        assert_eq!(
            named(&home, &["src", "tries", "2026-09-01"]).category,
            Category::AgentScratch,
            "an unknown name inherits"
        );
        assert_eq!(
            named(&home, &["src", "tries", "2026-09-01", "a"]).category,
            Category::AgentScratch,
            "files inherit too"
        );
    }

    #[test]
    fn an_unknown_top_level_directory_takes_its_largest_known_child() {
        let home = home();
        assert_eq!(named(&home, &["world"]).category, Category::Git);
        assert_eq!(named(&home, &["mystery"]).category, Category::Other);
        // A bare repository is git by its shape, whatever it is called.
        assert_eq!(named(&home, &["monorepo"]).category, Category::Git);
        assert_eq!(named(&home, &["monorepo", "git"]).category, Category::Git);
    }

    #[test]
    fn caches_are_reclaimable_all_the_way_down() {
        let home = home();
        assert_eq!(
            named(&home, &[".cache"]).reclaim,
            Some(Reclaim::Regenerable)
        );
        assert_eq!(
            named(&home, &[".cache", "kache", "store"]).reclaim,
            Some(Reclaim::Regenerable)
        );
        assert_eq!(
            named(&home, &["Sync", ".stversions"]).reclaim,
            Some(Reclaim::SyncHistory)
        );
        assert_eq!(named(&home, &["src"]).reclaim, None);
    }

    #[test]
    fn target_is_build_output_only_beside_a_cargo_manifest() {
        let home = home();
        assert_eq!(
            named(&home, &["rust-thing", "target"]).reclaim,
            Some(Reclaim::BuildOutput)
        );
        assert_eq!(named(&home, &["js-thing", "target"]).reclaim, None);
    }

    #[test]
    fn sandbox_layers_and_snapshots_are_reclaimable_only_in_sandbox_state() {
        let home = home();
        // .microsandbox/cache is already a regenerable cache, so its layers
        // inherit that; the snapshots are judged on their own.
        assert!(
            named(&home, &[".microsandbox", "cache", "layers"])
                .reclaim
                .is_some()
        );
        assert_eq!(
            named(&home, &[".microsandbox", "snapshots"]).reclaim,
            Some(Reclaim::Snapshots)
        );
        assert_eq!(
            reclaim_of("snapshots", Category::Documents, |_| false),
            None
        );
    }

    #[test]
    fn macos_developer_leftovers_are_reclaimable_and_its_risks_are_not() {
        let none = |_: &str| false;
        assert_eq!(
            reclaim_of("DerivedData", Category::Toolchain, none),
            Some(Reclaim::BuildOutput)
        );
        assert_eq!(
            reclaim_of("iOS DeviceSupport", Category::Toolchain, none),
            Some(Reclaim::Regenerable)
        );
        let library = |name: &str| name == "Application Support";
        assert_eq!(
            reclaim_of("Logs", Category::Other, library),
            Some(Reclaim::Temporary)
        );
        assert_eq!(reclaim_of("logs", Category::Code, none), None);
        // Big, but not safe to offer: Archives hold the symbols crash
        // reports need, and Backup is an iPhone's only backup.
        assert_eq!(reclaim_of("Archives", Category::Toolchain, none), None);
        assert_eq!(reclaim_of("Backup", Category::Other, none), None);
        assert_eq!(
            category_of_name("Mobile Documents"),
            Some(Category::Synced)
        );
        // ~/Developer holds a user's projects, not a toolchain.
        assert_eq!(category_of_name("Developer"), None);
        assert_eq!(category_of_name("Xcode"), Some(Category::Toolchain));
    }

    #[test]
    fn windows_caches_and_sync_folders_are_recognized() {
        let none = |_: &str| false;
        for (name, reclaim) in [
            ("Temp", Reclaim::Temporary),
            ("CrashDumps", Reclaim::Temporary),
            ("npm-cache", Reclaim::Regenerable),
            ("v3-cache", Reclaim::Regenerable),
            ("INetCache", Reclaim::Regenerable),
            ("D3DSCache", Reclaim::Regenerable),
            ("DXCache", Reclaim::Regenerable),
            ("$Recycle.Bin", Reclaim::Trash),
        ] {
            assert_eq!(
                reclaim_of(name, Category::Other, none),
                Some(reclaim),
                "{name}"
            );
            assert_eq!(category_of_name(name), Some(Category::Cache), "{name}");
        }
        for name in [
            "OneDrive - Contoso",
            // Past the stack buffer for lowercasing.
            "OneDrive - Contoso Pharmaceuticals International",
            "Dropbox (Contoso)",
            "iCloudDrive",
        ] {
            assert_eq!(
                category_of_name(name),
                Some(Category::Synced),
                "{name}"
            );
        }
        assert_eq!(category_of_name(".nuget"), Some(Category::Toolchain));
        assert_eq!(category_of_name("OneDriveSetup"), None);
    }

    #[test]
    fn container_storage_directories_are_classified_and_never_reclaimable() {
        let mut root = dir(
            "tobi",
            vec![
                dir(
                    "Library",
                    vec![dir(
                        "Containers",
                        vec![dir(
                            "com.docker.docker",
                            vec![dir(
                                "Data",
                                vec![
                                    dir("vms", vec![file("Docker.raw", 1024)]),
                                    dir("cache", vec![file("c.bin", 64)]),
                                ],
                            )],
                        )],
                    )],
                ),
                dir("OrbStack", vec![dir("tmp", vec![file("t.img", 512)])]),
                dir(".colima", vec![dir("default", vec![file("disk", 256)])]),
                dir(".lima", vec![dir("ubuntu", vec![file("diffdisk", 256)])]),
                dir(
                    "Docker",
                    vec![dir(
                        "wsl",
                        vec![dir("data", vec![file("ext4.vhdx", 4096)])],
                    )],
                ),
            ],
        );
        aggregate(&mut root, Metric::Bytes);
        classify(&mut root);

        let docker_desktop =
            named(&root, &["Library", "Containers", "com.docker.docker"]);
        assert_eq!(docker_desktop.category, Category::Container);
        assert_eq!(docker_desktop.reclaim, None);
        assert_eq!(
            named(
                &root,
                &["Library", "Containers", "com.docker.docker", "Data", "vms"]
            )
            .category,
            Category::Container
        );
        assert_eq!(
            named(
                &root,
                &[
                    "Library",
                    "Containers",
                    "com.docker.docker",
                    "Data",
                    "cache"
                ]
            )
            .reclaim,
            None,
            "caches inside container storage must never be reclaimable"
        );

        for top in ["OrbStack", ".colima", ".lima", "Docker"] {
            let node = named(&root, &[top]);
            assert_eq!(node.category, Category::Container, "{top}");
            assert_eq!(node.reclaim, None, "{top}");
        }
        assert_eq!(
            named(&root, &["OrbStack", "tmp"]).reclaim,
            None,
            "tmp inside OrbStack must never be reclaimable"
        );
        assert_eq!(
            named(&root, &["Docker", "wsl"]).category,
            Category::Container
        );
    }

    #[test]
    fn the_legend_lists_every_named_category_once() {
        let mut seen = std::collections::HashSet::new();
        for category in Category::LEGEND {
            assert!(seen.insert(category));
            assert_ne!(category, Category::Other);
            assert!(!category.label().is_empty());
        }
    }

    #[test]
    fn tool_homes_are_not_reclaimable_while_their_cache_subdirs_are() {
        let mut root = dir(
            "alice",
            vec![
                dir(
                    "Library",
                    vec![dir(
                        "pnpm",
                        vec![
                            dir("global", vec![file("cli", 100)]),
                            dir("store", vec![file("pkg", 500)]),
                        ],
                    )],
                ),
                dir(
                    ".cargo",
                    vec![
                        dir("bin", vec![file("cargo", 100)]),
                        dir(
                            "registry",
                            vec![
                                dir("cache", vec![file("c.crate", 300)]),
                                dir("src", vec![file("lib.rs", 200)]),
                            ],
                        ),
                        dir(
                            "git",
                            vec![
                                dir("db", vec![file("pack", 150)]),
                                dir("checkouts", vec![file("src.rs", 150)]),
                            ],
                        ),
                    ],
                ),
                dir(
                    ".bun",
                    vec![
                        dir("bin", vec![file("bun", 100)]),
                        dir(
                            "install",
                            vec![dir("cache", vec![file("b.tgz", 250)])],
                        ),
                    ],
                ),
                dir(
                    "go",
                    vec![dir("pkg", vec![dir("mod", vec![file("m", 400)])])],
                ),
            ],
        );
        aggregate(&mut root, Metric::Bytes);
        classify(&mut root);

        assert_eq!(named(&root, &["Library", "pnpm"]).reclaim, None);
        assert_eq!(named(&root, &["Library", "pnpm", "global"]).reclaim, None);
        assert_eq!(
            named(&root, &["Library", "pnpm", "store"]).reclaim,
            Some(Reclaim::PackageStore)
        );
        assert_eq!(named(&root, &[".cargo"]).reclaim, None);
        assert_eq!(named(&root, &[".cargo", "bin"]).reclaim, None);
        assert_eq!(
            named(&root, &[".cargo", "registry", "cache"]).reclaim,
            Some(Reclaim::PackageStore)
        );
        assert_eq!(
            named(&root, &[".cargo", "registry", "src"]).category,
            Category::Cache
        );
        assert_eq!(
            named(&root, &[".cargo", "registry", "src"]).reclaim,
            Some(Reclaim::PackageStore)
        );
        assert_eq!(
            named(&root, &[".cargo", "git", "db"]).reclaim,
            Some(Reclaim::PackageStore)
        );
        assert_eq!(
            named(&root, &[".cargo", "git", "checkouts"]).reclaim,
            Some(Reclaim::PackageStore)
        );
        assert_eq!(named(&root, &[".bun"]).reclaim, None);
        assert_eq!(named(&root, &[".bun", "bin"]).reclaim, None);
        assert_eq!(
            named(&root, &[".bun", "install", "cache"]).reclaim,
            Some(Reclaim::PackageStore)
        );
        assert_eq!(
            named(&root, &["go", "pkg", "mod"]).reclaim,
            Some(Reclaim::PackageStore)
        );
    }
}
