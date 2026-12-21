# ruum — agent guide

A GPUI + gpui-omarchy treemap explorer for disk usage on Omarchy. Read
`README.md` for the product; this file is the working contract.

## What this is

Find what is eating a volume, mark paths for removal, review the list, and
remove it — with the volume's free space live on screen the whole time. Two
phases after choosing a local/SSH source and root: explore (treemap,
breadcrumbs, selection and status) and review (the marked list,
the removal mode, the confirmation). Marking is never destructive.

## Commands

```sh
make build                      # release build
make run                        # build and open the source/root chooser
make install                    # ~/.local: binary, desktop entry, icon
make install PREFIX=/usr/local  # system-wide (needs root)
make uninstall
make bundle                     # macOS: target/bundle/ruum.app and its zip
make lint                       # rustfmt --check, then clippy --all-targets -D warnings
make test                       # core and window-harness tests
make ci                         # lint, then test
make fmt                        # format in place
```

`make install` is the supported way to put this on a machine: it installs the
release binary, `packaging/ruum.desktop.in` (rendered with the real install
prefix and the crate version) and `assets/ruum.svg`. Keep the desktop
entry's `Categories` to a single main category plus additional ones, or
`desktop-file-validate` complains.

On macOS `make install` installs `target/bundle/ruum.app` into
`~/Applications` instead, built by `cargo xtask bundle` from
`packaging/macos/` (the `Info.plist` template and the icon's SVG). The bundle
identifier there keys every macOS permission grant; do not change it lightly.

`cargo xtask lint` is the gate. It must be green before anything is called
done, and it must not fix anything: a red local run is the same signal CI gives.
On Windows, where there is no make, run `cargo xtask lint`, `cargo xtask test`
and `cargo build --release` directly; CI runs the gate on both systems.

## House rules

* **Strict lints from omatrack's style + `rust-lint`.** `clippy::all` and
  `clippy::pedantic` are errors, `clippy::nursery` warns, anti-slop rules
  (`unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`,
  `wildcard_imports`, `indexing_slicing`) and `unreachable_pub` / `dead_code`
  are enforced, and `-D warnings` promotes the rest. `clippy.toml` permits
  `unwrap`/`expect`/`panic`/indexing inside tests. Every deliberate exception is
  listed with its reason in the workspace `Cargo.toml` or as an
  `#[expect(..., reason = "...")]` on the item (`#[allow]` is banned;
  `unfulfilled_lint_expectations` is denied). Run `lefthook install` for
  `lefthook.yml` pre-commit checks, and `cargo xtask machete` for unused
  dependencies.
* **80 columns**, 4-space indent, by `rustfmt.toml`. Only stable rustfmt
  options, because the gate runs on stable; unstable options would be ignored
  with a warning instead of applying.
* **Comments say why.** The code says what. Any non-obvious number, ordering or
  boundary deserves the reason next to it.
* **Tests live beside the promise they make.** `ruum-core` tests size
  accounting, layout and deletion guards against real temporary trees;
  `ruum-app/src/tests.rs` drives the real window harness — draw a frame,
  press keys — so a screen that panics while painting fails a test.
* **Never delete anything outside a marked path.** See `removal.rs`; the guards
  are load-bearing and are covered by tests.
* **Tri-platform parity & Factory + Adapter.** Windows, macOS, and Linux are
  first-class targets; never leave a platform as `Unsupported` or a stub without
  an explicit decision in `.artifacts/SPEC.md`. Encapsulate OS-specific logic
  behind `<Domain>Os`, `<Domain>Env::current()`, `pub trait <Domain>Adapter`,
  stateless `MacOs*`/`Linux*`/`Windows*` adapters, and `<Domain>Factory` (see
  `auth.rs`, `trash_adapter.rs`, `watchdog_service.rs`, `cli_install.rs`)
  rather than scattering `cfg!(target_os = ...)` branches, and keep all three
  adapters compiled unconditionally for cross-OS unit tests. Resolve home via
  `std::env::home_dir()`, and apply `CREATE_NO_WINDOW` (`0x0800_0000`) to
  Windows helper subprocesses.

## Invariants

1. **Sizes come from `st_blocks * 512` unless apparent size was asked for.**
   That is the number that comes back when a file is deleted. On macOS the
   directory listing reports it and `st_size` for a whole buffer of entries:
   every fork's allocation, and the data fork's length; see `macos.rs`. On
   Windows it is the allocation the directory listing reports; see
   `windows.rs`. An
   elevated scan of a whole NTFS drive reads it from the master file table
   instead, keeping the walk's rules for hidden entries, links, cloud
   folders and depth; see `mft.rs`. That path counts every stream's
   allocation, alternate data streams included since they go when the file
   goes, so for a file with alternate streams it can exceed the walk's
   number.
2. **Totals are derived, never tracked.** A leaf's `bytes` is the only
   input: `tree::aggregate` computes every directory's `bytes`, `files` and
   `dirs` from its children, and `own_bytes()`/`own_files()` read the direct
   children when asked. Hardlink de-duplication zeroes a duplicate leaf's
   `bytes` while that pass runs; anything that patches a directory's `bytes`
   directly will be overwritten. `Node` is paid for tens of millions of
   times, so `a_node_stays_small` holds its size.
3. **A directory is only built when its own scan *and* every subdirectory task
   has finished.** That is the `+1` sentinel in `PendingDir::pending`. Building
   early silently drops whole subtrees — it has happened once.
4. **Only paths under the scanned root may be removed**, and mount points, the
   root, the home directory, any directory holding it, and symlink targets are
   refused. On Windows so is every directory directly in the profiles folder
   Windows reports (`FOLDERID_UserProfiles`, usually `C:\Users`); what is
   inside a profile stays removable.
5. **Marks are keyed by absolute path**, not tree position, so they survive a
   re-scan; `Marks::refresh` re-reads their sizes and drops what is gone.
6. **The treemap is painted, not composed of elements.** Thousands of
   rectangles belong in one canvas callback; labels are shaped there too so they
   clip to their own tile.
7. **Tile crumbs are absolute.** `treemap::layout` takes the drawn node's
   crumbs and every tile extends them, so a tile resolves from the scanned
   root at any depth. Relative crumbs look right at `~` and silently point
   at other directories after descending — including for marks. Any code that
   turns a path into crumbs walks from the scanned root, too.
8. **The view transform is the only thing zoom changes.** Layout runs in
   base-space pixels and is cached; `screen = (base - origin) * scale`.
9. **The status bar never claims a saving it cannot measure.** Projections come
   from marked bytes *on the volume the meter measures*, which is the scan's own
   notion of a volume — the mount *source* — so a mark on a disk mounted inside
   the tree, which `-X` and the media exception allow, is reported and never
   added to this volume's free space; see `space::attribution`. The final number
   comes from `statvfs` before and after.

10. **Discovery is not a scan.** No implicit home walk at startup. List
    mounts in the selected machine's namespace without probing them; scans
    stop at nested mounts, including bind mounts and same-device subvolumes.
    Switching machines clears marks and identity. The Unix SSH helper streams
    records and never retains the tree.

11. **A live overview is not an actionable tree.** Keep provisional,
    bounded display summaries separate from `Ruum::tree` and all path,
    mark and removal APIs. Only a complete scan may replace the real tree.
    Counters and sampled paths belong in fixed, monospace progress lanes.

12. **Single scanner source of truth & 60s TTL single-flight reuse.** All
    directory and file size accounting across GUI, AI, MCP, and CLI comes from
    `ruum_core::scan` (`st_blocks * 512` + hardlink de-duplication) and
    `ruum_core::remote::RemoteScan` via `Node` trees — never ad-hoc
    `fs::read_dir` or `meta.len()` directory walkers. Normal callers coalesce
    and reuse 60-second snapshots (including clean ancestor subtree slices)
    through `ruum_core::scan_cache` and never cancel an already-running scan;
    only explicit user refreshes, option toggles, or post-deletion invalidation
    may supersede an in-flight scan.

## Where changes belong

| change | where |
| --- | --- |
| bounded Unix SSH traversal | `crates/ruum-core/src/remote_walk.rs` |
| SSH protocol, discovery and transport | `crates/ruum-core/src/remote.rs` |
| measurement, filtering, parallelism | `crates/ruum-core/src/scan.rs` |
| 60s scan cache & single-flight coordinator | `crates/ruum-core/src/scan_cache.rs` |
| what a node is, or a derived total | `crates/ruum-core/src/tree.rs` |
| unified AI routing, prompt & proposal rules | `crates/ruum-core/src/ai/` |
| external AI CLI invocation & subprocess runner | `crates/ruum-core/src/ai_cli.rs` |
| watchdog service lifecycle & OS autostart | `crates/ruum-core/src/watchdog_service.rs` |
| self-CLI PATH registration across OSes | `crates/ruum-core/src/cli_install.rs` |
| tile geometry, nesting, the merged tail | `crates/ruum-core/src/treemap.rs` |
| anything that deletes, or refuses to | `crates/ruum-core/src/removal.rs` |
| free space and projections | `crates/ruum-core/src/space.rs` |
| what macOS lists and measures in bulk | `crates/ruum-core/src/macos.rs` — `unsafe` for `getattrlistbulk` |
| what Windows lists, measures and compares differently | `crates/ruum-core/src/windows.rs` — `unsafe` for Win32 |
| reading a whole NTFS drive from its file table | `crates/ruum-core/src/mft.rs` |
| a key, a screen transition, a mark | `crates/ruum-app/src/state.rs` |
| spacing, type and size | `crates/ruum-app/src/ui.rs` — tokens only, no `px` in layout |
| the mosaic's painting or labels | `crates/ruum-app/src/treemap_view.rs` |
| layout of a screen | `crates/ruum-app/src/views.rs` |
| colours derived from the theme | `crates/ruum-app/src/palette.rs` |

## Verification expectations

* Size accounting, hardlinks, symlinks, hidden entries, depth limits, the
  removal guards and squarified layout are covered by `ruum-core` tests
  against real temporary trees.
* The screens are covered by window-harness tests that draw frames and press
  keys, including one that marks a directory, confirms the removal and checks
  the files are gone while unmarked neighbours are untouched.
* Rendering was verified by those tests and by running the app against a real
  home directory; it has not been eyeballed in every theme and font size.
* QA business test case specs live in `.artifacts/test-cases/` (not
  `.test-cases/`).


### 严苛的技术调研与方案引用规范（违者视为调研失败）：

当你被要求“参考某代码/模块/库”编写技术方案或分析报告时：

1. 【禁止空洞引用】：严禁仅罗列类名、文件名或通用概念（如“参考了 UserModule”）。
2. 【行号级代码快照（Code Snippet with Line Numbers）】：
   - 提到的每一个参考结论，必须用引用块展示真实代码片段，并标明文件路径与精确行号（如 `src/auth/service.py#L45-L62`）。
3. 【调用链与数据流实质证据】：
   - 必须明确写出：输入参数是什么 -> 经过了哪个核心判断分支 -> 发生了什么副作用（如写 DB/发 MQ） -> 返回了什么。
4. 【批判性对比（Diff Analysis）】：
   - 必须回答：该参考模块的实现存在哪些缺陷或边界条件限制（如高并发下的死锁风险、缺少超时控制）？新方案是在哪一行代码逻辑上做出的改进？

<!-- lernstoff:start -->
### Lernstoff Wiki & Memory Routing Rules

1. **Search Before Research**:
   - Before researching unfamiliar code, diagnosing recurring issues, or formulating architecture designs, always query repository memory via `lernstoff_search_memory`.

2. **Triggering `lernstoff-wiki` Skill**:
   - Invoke `skills/lernstoff-wiki` (or `/lernstoff-wiki`) whenever:
     * Post-research or post-debugging yields durable, falsifiable engineering propositions.
     * Open inquiries reach >= 5 related concept notes and require higher-order synthesis (`SYNTHESIZE_CLUSTER`).
     * Periodic maintenance or buffer promotion (`lernstoff_consolidate_scratchpad`) is requested.

3. **Cognitive Gatekeeping Red Line**:
   - **Never bypass the hippocampal gate**: All candidate claims, external findings, and notes must pass through `lernstoff_probe_delta` and `lernstoff_crystallize_note` with Socratic defense.
   - Direct unstructured edits to `wiki/` or `inbox/scratchpad.md` are strictly prohibited.
<!-- lernstoff:end -->
