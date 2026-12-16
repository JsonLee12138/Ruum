use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::cloud_preset::{
    build_cloud_client_from_context, prepare_cloud_inference_model,
};
use super::prompt::{
    DAY_SECS, PromptContext, PromptToolMode,
    build_direct_api_analysis_prompt_with_context,
    build_tree_analysis_prompt_parts, build_v2_prompt_parts,
    filter_accessed_secs,
};
use super::proposal::parse_and_validate_proposal_with;
use super::*;
use crate::ai_cli::{CommandOutput, CommandRunner};
use crate::classify::Category;
use crate::docker_adapter::{DockerCleanTarget, DockerUsageSummary};
use crate::removal::RemovalMode;
use crate::tree::NodeKind;

#[derive(Default)]
struct MockCommandRunner {
    calls: Mutex<Vec<(PathBuf, Vec<String>)>>,
    next_output: Mutex<Option<CommandOutput>>,
}

impl CommandRunner for MockCommandRunner {
    fn run(
        &self,
        program: &Path,
        args: &[&str],
        _envs: &[(&str, &str)],
    ) -> io::Result<CommandOutput> {
        self.calls.lock().unwrap().push((
            program.to_path_buf(),
            args.iter().map(|s| (*s).to_string()).collect(),
        ));
        let value = self.next_output.lock().unwrap().take();
        if let Some(out) = value {
            Ok(out)
        } else {
            Ok(CommandOutput {
                status_code: 0,
                stdout: "mock stdout".to_string(),
                stderr: String::new(),
            })
        }
    }
}

#[test]
fn analysis_prompt_contains_read_only_and_mcp_cmd() {
    let home = Path::new("/Users/tester");
    let exe = Path::new("/usr/local/bin/ruum");
    let prompt = build_analysis_prompt(home, exe);
    assert!(prompt.contains("/usr/local/bin/ruum mcp --read-only"));
    assert!(prompt.contains("STRICT READ-ONLY"));
    assert!(prompt.contains("scan_directory"));
    assert!(prompt.contains("find_reclaimable"));
    assert!(prompt.contains("check_git_safety"));
}

#[test]
fn extract_json_variants() {
    // Raw JSON
    let raw = "{\"summary\": \"test\", \"items\": []}";
    assert_eq!(extract_json(raw), Some(raw));

    // Markdown code fence ```json ... ```
    let md =
        "Here is the plan:\n```json\n{\n  \"summary\": \"ok\"\n}\n```\nDone.";
    assert_eq!(extract_json(md), Some("{\n  \"summary\": \"ok\"\n}"));

    // Markdown code fence ``` ... ```
    let md_plain = "Result:\n```\n{\"summary\": \"plain\"}\n```";
    assert_eq!(extract_json(md_plain), Some("{\"summary\": \"plain\"}"));

    // Invalid output with no JSON
    assert_eq!(extract_json("No json here!"), None);
}

#[test]
fn parse_and_validate_proposal_filters_forbidden_paths() {
    let temp_home = tempfile::tempdir().unwrap();
    let home_path = temp_home.path();

    // Create a safe target inside home (4 KiB ensures non-zero cluster
    // allocation on Windows NTFS as well as Unix filesystems).
    let safe_dir = home_path.join("project").join("target");
    fs::create_dir_all(&safe_dir).unwrap();
    fs::write(safe_dir.join("build.o"), vec![b'x'; 4096]).unwrap();

    // Create an untracked git repo to verify git status annotation
    let git_dir = home_path.join("git_project");
    fs::create_dir_all(git_dir.join(".git")).unwrap();
    fs::write(git_dir.join("file.txt"), b"dirty content").unwrap();

    let json_input = serde_json::json!({
        "summary": "Clean build cache and system",
        "items": [
            {
                "path": safe_dir.to_string_lossy(),
                "mode": "trash",
                "reason": "Cargo target directory",
            },
            {
                "path": "/etc/shadow",
                "mode": "permanent",
                "reason": "Forbidden system file",
            },
            {
                "path": git_dir.to_string_lossy(),
                "mode": "trash",
                "reason": "Git checkout candidate",
            },
        ],
    })
    .to_string();

    let proposal =
        parse_and_validate_proposal(&json_input, home_path, 1_700_000_000)
            .unwrap();

    assert_eq!(proposal.timestamp_secs, 1_700_000_000);
    assert_eq!(proposal.summary, "Clean build cache and system");

    // `/etc/shadow` must be filtered out by removal::plan!
    assert!(
        !proposal
            .items
            .iter()
            .any(|i| i.path == Path::new("/etc/shadow"))
    );

    // safe_dir must be retained
    let safe_item = proposal.items.iter().find(|i| i.path == safe_dir).unwrap();
    assert_eq!(safe_item.mode, RemovalMode::Trash);
    assert_eq!(safe_item.reason.as_deref(), Some("Cargo target directory"));
    assert!(safe_item.bytes > 0);
}

#[test]
fn test_connection_and_discover_parses_models() {
    let temp = tempfile::tempdir().unwrap();

    #[cfg(unix)]
    let fake_agy = {
        use std::os::unix::fs::PermissionsExt as _;

        let script = temp.path().join("agy");
        fs::write(
            &script,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo \"agy \
             1.5.8\"\nelse\n  echo \"gemini-4-hydrogen-high  Gemini 4\"\nfi\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    };

    #[cfg(windows)]
    let fake_agy = {
        let script = temp.path().join("agy.cmd");
        fs::write(
            &script,
            "@echo off\r\nif \"%~1\"==\"--version\" (\r\n  echo agy \
             1.5.8\r\n) else (\r\n  echo gemini-4-hydrogen-high  Gemini 4\r\n)\r\n",
        )
        .unwrap();
        script
    };

    let cfg = WatchdogConfig {
        ai_provider: AiCliProvider::Agy,
        custom_command: fake_agy.to_string_lossy().to_string(),
        ..WatchdogConfig::default()
    };
    let runner = MockCommandRunner::default();
    let res = test_connection_and_discover(&cfg, &runner).unwrap();
    assert!(res.version_message.contains("agy 1.5.8"));
    assert_eq!(res.models.len(), 1);
    assert_eq!(res.models[0].id, "gemini-4-hydrogen-high");
}

#[test]
fn benchmark_model_records_outcome_and_override() {
    let temp = tempfile::tempdir().unwrap();
    let args_log = temp.path().join("args.log");

    #[cfg(unix)]
    let fake_bin = {
        use std::os::unix::fs::PermissionsExt as _;

        let script = temp.path().join("fake-agy");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> \"{}\"\necho \"OK\"\n",
                args_log.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    };

    #[cfg(windows)]
    let fake_bin = {
        let script = temp.path().join("fake-agy.cmd");
        fs::write(
            &script,
            format!(
                "@echo off\r\necho %*>> \"{}\"\r\necho OK\r\n",
                args_log.display()
            ),
        )
        .unwrap();
        script
    };

    let cfg = WatchdogConfig {
        ai_provider: AiCliProvider::Agy,
        custom_command: fake_bin.to_string_lossy().to_string(),
        ..WatchdogConfig::default()
    };
    let runner = MockCommandRunner::default();

    let speed = benchmark_model(&cfg, Some("gemini-4-hydrogen-high"), &runner);
    assert!(speed.ok, "detail: {}", speed.detail);
    assert_eq!(speed.model, "gemini-4-hydrogen-high");
    assert_eq!(speed.detail, "OK");
    let recorded_args = fs::read_to_string(&args_log).unwrap();
    assert!(
        recorded_args.contains("--model")
            && recorded_args.contains("gemini-4-hydrogen-high"),
        "recorded_args={recorded_args}"
    );
}

#[test]
fn parse_and_validate_proposal_unwraps_response_envelope_and_reports_raw() {
    let temp_home = tempfile::tempdir().unwrap();
    let cache_dir = temp_home.path().join("project").join("target");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("out.bin"), b"12345").unwrap();

    let inner = serde_json::json!({
        "summary": "ok",
        "items": [{
            "path": cache_dir.to_string_lossy(),
            "mode": "trash",
            "reason": "build artifact",
        }],
    })
    .to_string();
    let wrapped = serde_json::json!({
        "status": "SUCCESS",
        "response": format!("```json\n{inner}\n```"),
    })
    .to_string();
    let prop =
        parse_and_validate_proposal(&wrapped, temp_home.path(), 42).unwrap();
    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, cache_dir);

    // Plain error text without proposal JSON surfaces diagnostic snippet
    let err = parse_and_validate_proposal(
        "jetski: no output produced — mcp denied",
        temp_home.path(),
        42,
    )
    .unwrap_err();
    assert!(err.contains("jetski: no output produced"));

    // Non-proposal JSON object must not match as a proposal
    let unrelated = r#"{"conversation_id":"abc","status":"FAILED"}"#;
    let err2 = parse_and_validate_proposal(unrelated, temp_home.path(), 42)
        .unwrap_err();
    assert!(err2.contains("conversation_id"));
}

#[test]
fn collect_reclaimable_candidates_and_prompt_include_discovered_dirs() {
    let temp_home = tempfile::tempdir().unwrap();
    let target_dir = temp_home.path().join("myproj").join("target");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("big.o"), vec![b'a'; 4096]).unwrap();

    let cands =
        collect_reclaimable_candidates(temp_home.path(), None, 1_700_000_000);
    let norm_target = crate::removal::normalize(&target_dir);
    assert!(cands.iter().any(|c| c.path == norm_target));

    let prompt = build_analysis_prompt_with_candidates(
        temp_home.path(),
        Path::new("/usr/local/bin/ruum"),
        &cands,
    );
    assert!(prompt.contains("PRE-SCANNED RECLAIMABLE CANDIDATES"));
    assert!(prompt.contains(&norm_target.display().to_string()));
}

#[test]
fn parse_and_validate_proposal_forces_permanent_for_trash_targets() {
    use crate::trash_adapter::{TrashAdapterFactory, TrashEnv, TrashOs};

    let temp_home = tempfile::tempdir().unwrap();
    let trash_item = temp_home.path().join(".Trash").join("old.zip");
    let cache_dir = temp_home.path().join("project").join("target");
    fs::create_dir_all(trash_item.parent().unwrap()).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(&trash_item, b"stale").unwrap();
    fs::write(cache_dir.join("out.bin"), b"build").unwrap();

    let raw = serde_json::json!({
        "summary": "Clean trash and build cache",
        "items": [
            {
                "path": trash_item.to_string_lossy(),
                "mode": "trash",
                "reason": "Old item inside Trash",
            },
            {
                "path": cache_dir.to_string_lossy(),
                "mode": "trash",
                "reason": "Build artifact",
            },
        ],
    })
    .to_string();

    let mac = TrashAdapterFactory::create_for(TrashOs::MacOs);
    let env = TrashEnv {
        home: Some(temp_home.path().to_path_buf()),
        xdg_data_home: None,
        uid: Some(501),
    };
    let prop = parse_and_validate_proposal_with(
        &raw,
        temp_home.path(),
        1_700_000_000,
        |path| mac.classify(path, &env, &[]).is_trash(),
    )
    .unwrap();

    let trash_prop = prop
        .items
        .iter()
        .find(|item| item.path == trash_item)
        .expect("trash item kept");
    assert_eq!(trash_prop.mode, RemovalMode::Permanent);

    let cache_prop = prop
        .items
        .iter()
        .find(|item| item.path == cache_dir)
        .expect("cache item kept");
    assert_eq!(cache_prop.mode, RemovalMode::Trash);
}

fn write_mock_cli_executable(
    dir: &Path,
    name: &str,
    version_out: &str,
    payload: &str,
) -> PathBuf {
    let payload_path = dir.join(format!("{name}-payload.txt"));
    fs::write(&payload_path, payload).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let script = dir.join(format!("{name}.sh"));
        let content = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  printf '%s\\n' \
             '{version_out}'\nelse\n  cat \"{}\"\nfi\n",
            payload_path.display()
        );
        fs::write(&script, content).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[cfg(windows)]
    {
        let script = dir.join(format!("{name}.cmd"));
        let content = format!(
            "@echo off\r\nif \"%~1\"==\"--version\" (\r\n  echo \
             {version_out}\r\n) else (\r\n  type \"{}\"\r\n)\r\n",
            payload_path.display()
        );
        fs::write(&script, content).unwrap();
        script
    }
}

#[test]
fn ai_config_entrypoints_work_without_watchdog_config() {
    let temp_home = tempfile::tempdir().unwrap();
    let target_dir = temp_home.path().join("target");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("out.bin"), b"12345").unwrap();

    let prop_json = serde_json::json!({
        "summary": "Found target",
        "items": [{
            "path": target_dir.to_string_lossy(),
            "mode": "trash",
            "reason": "build dir",
        }],
    })
    .to_string();
    let fake_bin = write_mock_cli_executable(
        temp_home.path(),
        "fake-ai",
        "fake-ai 2.0",
        &prop_json,
    );

    let cfg = AiConfig {
        auto_analyze_on_alert: true,
        provider: AiCliProvider::Custom,
        custom_command: fake_bin.to_string_lossy().into_owned(),
        extra_args: "--strict".to_owned(),
        model: Some("model-x".to_owned()),
        updated_at_secs: 1,
        ..AiConfig::default()
    };

    let profile =
        profile_from_ai_config(&cfg, &AiExecutionContext::default()).unwrap();
    assert!(matches!(
        profile,
        ai_dock::ProviderProfile::Cli {
            ref spec_id,
            command_override: Some(_),
            model: Some(_),
            ref extra_args,
            ..
        } if spec_id == "custom" && extra_args == &vec!["--strict".to_owned()]
    ));

    let dummy_runner = MockCommandRunner::default();
    assert!(
        test_connection_for_config(&cfg, &dummy_runner)
            .unwrap()
            .contains("fake-ai 2.0")
    );

    let speed = benchmark_model_for_config(&cfg, None, &dummy_runner);
    assert!(speed.ok, "benchmark detail: {}", speed.detail);
    assert_eq!(speed.model, "model-x");

    let prop = run_analysis_for_config(
        &cfg,
        temp_home.path(),
        Path::new("/usr/local/bin/ruum"),
        1_700_000_000,
        &dummy_runner,
    )
    .unwrap();
    assert_eq!(prop.summary, "Found target");
    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, target_dir);
}

fn build_sample_docker_summary() -> crate::docker_adapter::DockerUsageSummary {
    use crate::docker_adapter::{
        DockerContainerEntry, DockerImageEntry, DockerUsageSummary,
    };
    DockerUsageSummary {
        build_cache_reclaimable_bytes: 512 * 1024 * 1024,
        removable_images: vec![
            DockerImageEntry {
                id: "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_owned(),
                repository: "old-app".to_owned(),
                tag: "v1".to_owned(),
                created_since: "2 weeks ago".to_owned(),
                size_bytes: 300_000_000,
                unique_bytes: 200_000_000,
                dangling: false,
            },
            DockerImageEntry {
                id: "sha256:2222222222222222222222222222222222222222222222222222222222222222".to_owned(),
                repository: "<none>".to_owned(),
                tag: "<none>".to_owned(),
                created_since: "3 weeks ago".to_owned(),
                size_bytes: 100_000_000,
                unique_bytes: 100_000_000,
                dangling: true,
            },
        ],
        stopped_containers: vec![DockerContainerEntry {
            id: "abcdef012345".to_owned(),
            name: "old-worker".to_owned(),
            image: "old-app:v1".to_owned(),
            state: "exited".to_owned(),
            status: "Exited (0)".to_owned(),
            size_bytes: 50_000_000,
        }],
        detailed: true,
        ..DockerUsageSummary::default()
    }
}

fn make_tree_dir(name: &str, children: Vec<Node>) -> Node {
    let mut dir = Node::directory(name);
    dir.children = children;
    dir
}

#[test]
fn collect_tree_candidates_uses_memory_tree_and_docker_summary_without_fs() {
    let mut root = make_tree_dir(
        "deploy",
        vec![
            make_tree_dir(
                ".cache",
                vec![make_tree_dir(
                    "pip",
                    vec![Node::entry("wheel.whl", NodeKind::File, 90 << 20)],
                )],
            ),
            make_tree_dir(
                ".local",
                vec![make_tree_dir(
                    "share",
                    vec![make_tree_dir(
                        "docker",
                        vec![Node::entry("overlay", NodeKind::File, 500 << 20)],
                    )],
                )],
            ),
            Node::entry("sym_cache", NodeKind::Symlink, 200 << 20),
            Node::entry("huge.log", NodeKind::File, 40 << 20),
        ],
    );
    crate::tree::aggregate(&mut root, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut root);

    let summary = build_sample_docker_summary();
    let docker = DockerProbeStatus::Available(summary.clone());
    let candidates =
        collect_tree_candidates(Path::new("/srv/deploy"), &root, &docker);

    assert_eq!(candidates.docker, Some(summary));
    assert!(
        candidates
            .items
            .iter()
            .any(|c| c.path == Path::new("/srv/deploy/.cache"))
    );
    assert!(
        candidates
            .items
            .iter()
            .any(|c| c.path == Path::new("/srv/deploy/huge.log"))
    );
    assert!(
        !candidates
            .items
            .iter()
            .any(|c| c.path.to_string_lossy().contains("sym_cache")),
        "symlinks must not be proposed"
    );
    assert!(
        !candidates
            .items
            .iter()
            .any(|c| c.path.to_string_lossy().contains("docker")),
        "container storage must not be proposed"
    );
}

#[test]
fn validate_proposal_against_tree_enforces_tree_truth_symlinks_docker_and_cross_os_guards()
 {
    // 1. Linux remote tree validation (using paths that do not exist on host).
    let mut linux_root = make_tree_dir(
        "/",
        vec![
            make_tree_dir(
                "etc",
                vec![Node::entry("passwd", NodeKind::File, 1024)],
            ),
            make_tree_dir(
                "home",
                vec![make_tree_dir(
                    "deploy",
                    vec![
                        make_tree_dir(
                            ".cache",
                            vec![make_tree_dir(
                                "pip",
                                vec![Node::entry(
                                    "pkg.whl",
                                    NodeKind::File,
                                    123_456,
                                )],
                            )],
                        ),
                        make_tree_dir(
                            ".local",
                            vec![make_tree_dir(
                                "share",
                                vec![make_tree_dir(
                                    "docker",
                                    vec![Node::entry(
                                        "layer",
                                        NodeKind::File,
                                        999_999,
                                    )],
                                )],
                            )],
                        ),
                        Node::entry("link_dir", NodeKind::Symlink, 50_000),
                        Node::entry("stale.log", NodeKind::File, 77_777),
                    ],
                )],
            ),
        ],
    );
    crate::tree::aggregate(&mut linux_root, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut linux_root);

    let docker = DockerProbeStatus::Available(build_sample_docker_summary());
    let raw_json = r#"{
        "summary": "Safe + unsafe mix",
        "items": [
            {"path": "/home/deploy/.cache/pip", "mode": "permanent", "reason": "pip cache"},
            {"path": "home/deploy/stale.log", "mode": "trash", "reason": "relative under root"},
            {"path": "/home/deploy/link_dir", "mode": "permanent", "reason": "symlink must be dropped"},
            {"path": "/home/deploy/nonexistent", "mode": "permanent", "reason": "hallucinated"},
            {"path": "/home/deploy/../etc/passwd", "mode": "permanent", "reason": "system path"},
            {"path": "/home", "mode": "permanent", "reason": "home ancestor"},
            {"path": "/home/deploy/.local/share", "mode": "permanent", "reason": "container storage ancestor"},
            {"path": "/home/deploy/.local/share/docker", "mode": "permanent", "reason": "container storage"}
        ],
        "docker_targets": [
            {"kind": "build_cache"},
            {"kind": "image", "id": "sha256:1111111111111111111111111111111111111111111111111111111111111111", "reference": "--force-evil"},
            {"kind": "image", "id": "sha256:1111111111111111111111111111111111111111111111111111111111111111"},
            {"kind": "image", "id": "sha256:9999999999999999999999999999999999999999999999999999999999999999"},
            {"kind": "container", "id": "abcdef012345", "name": "--injected"},
            {"kind": "container", "id": "deadbeef0000", "name": "running-prod"},
            {"kind": "volume", "id": "vol1"}
        ]
    }"#;

    let proposal = validate_proposal_against_tree(
        raw_json,
        Path::new("/"),
        Some(Path::new("/home/deploy")),
        &linux_root,
        &docker,
        TrashOs::Linux,
        1_700_000_000,
    )
    .expect("valid proposal");

    assert_eq!(proposal.items.len(), 2);
    assert_eq!(
        proposal.items[0].path,
        PathBuf::from("/home/deploy/.cache/pip")
    );
    assert_eq!(proposal.items[0].bytes, 123_456);
    assert_eq!(proposal.items[0].mode, RemovalMode::Permanent);
    assert_eq!(
        proposal.items[1].path,
        PathBuf::from("/home/deploy/stale.log")
    );
    assert_eq!(proposal.items[1].bytes, 77_777);

    // Docker targets: deduplicated, snapshot-reconstructed, ordered Container -> Image -> BuildCache.
    assert_eq!(
        proposal.docker_targets,
        vec![
            DockerCleanTarget::Container {
                id: "abcdef012345".to_owned(),
                name: "old-worker".to_owned(),
            },
            DockerCleanTarget::Image {
                id: "sha256:1111111111111111111111111111111111111111111111111111111111111111".to_owned(),
                reference: Some("old-app:v1".to_owned()),
                dangling: false,
            },
            DockerCleanTarget::BuildCache,
        ]
    );

    // PermissionDenied docker drops all docker_targets.
    let denied_prop = validate_proposal_against_tree(
        raw_json,
        Path::new("/"),
        Some(Path::new("/home/deploy")),
        &linux_root,
        &DockerProbeStatus::PermissionDenied {
            socket_hint: "/var/run/docker.sock".to_owned(),
        },
        TrashOs::Linux,
        1_700_000_000,
    )
    .expect("valid proposal without docker");
    assert!(denied_prop.docker_targets.is_empty());

    // 2. macOS cross-OS validation: blocks container storage ancestors.
    let mut mac_root = make_tree_dir(
        "alice",
        vec![make_tree_dir(
            "Library",
            vec![
                make_tree_dir(
                    "Caches",
                    vec![Node::entry("app.bin", NodeKind::File, 4096)],
                ),
                make_tree_dir(
                    "Containers",
                    vec![make_tree_dir(
                        "com.docker.docker",
                        vec![make_tree_dir(
                            "Data",
                            vec![make_tree_dir(
                                "vms",
                                vec![Node::entry(
                                    "Docker.raw",
                                    NodeKind::File,
                                    10_000_000,
                                )],
                            )],
                        )],
                    )],
                ),
            ],
        )],
    );
    crate::tree::aggregate(&mut mac_root, crate::tree::Metric::Bytes);
    let mac_json = r#"{
        "summary": "mac test",
        "items": [
            {"path": "/Users/alice/Library/Caches/app.bin"},
            {"path": "/Users/alice/Library/Containers/com.docker.docker"},
            {"path": "/Users/alice/Library"}
        ]
    }"#;
    let mac_prop = validate_proposal_against_tree(
        mac_json,
        Path::new("/Users/alice"),
        Some(Path::new("/Users/alice")),
        &mac_root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::MacOs,
        123,
    )
    .expect("mac proposal");
    assert_eq!(mac_prop.items.len(), 1);
    assert_eq!(
        mac_prop.items[0].path,
        PathBuf::from("/Users/alice/Library/Caches/app.bin")
    );

    // 3. Windows pure lexical validation (even when tests run on Unix).
    let mut win_root = make_tree_dir(
        "alice",
        vec![make_tree_dir(
            "AppData",
            vec![make_tree_dir(
                "Local",
                vec![
                    make_tree_dir(
                        "Temp",
                        vec![Node::entry("junk.tmp", NodeKind::File, 8192)],
                    ),
                    make_tree_dir(
                        "Docker",
                        vec![make_tree_dir(
                            "wsl",
                            vec![make_tree_dir(
                                "data",
                                vec![Node::entry(
                                    "ext4.vhdx",
                                    NodeKind::File,
                                    9_999_999,
                                )],
                            )],
                        )],
                    ),
                ],
            )],
        )],
    );
    crate::tree::aggregate(&mut win_root, crate::tree::Metric::Bytes);
    let win_json = r#"{
        "summary": "win test",
        "items": [
            {"path": "C:\\Users\\alice\\AppData\\Local\\Temp\\junk.tmp"},
            {"path": "C:\\Users\\alice\\AppData\\Local\\Docker\\wsl"}
        ]
    }"#;
    let win_prop = validate_proposal_against_tree(
        win_json,
        Path::new(r"C:\Users\alice"),
        Some(Path::new(r"C:\Users\alice")),
        &win_root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Windows,
        123,
    )
    .expect("win proposal");
    assert_eq!(win_prop.items.len(), 1);
    assert_eq!(win_prop.items[0].bytes, 8192);
}

#[test]
fn run_tree_analysis_for_config_analyzes_remote_snapshot_locally() {
    use crate::watchdog_config::ApiProtocol;
    use std::net::TcpListener;

    let mut tree = make_tree_dir(
        "deploy",
        vec![make_tree_dir(
            ".cache",
            vec![Node::entry("blob.bin", NodeKind::File, 128 << 20)],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (_hdr, body) = read_mock_http_request(&mut stream);
        let reply = openai_sse_body(
            Some(
                r#"{"summary":"Remote cache + build cache","items":[{"path":"/home/deploy/.cache","mode":"permanent","reason":"pip cache"}],"docker_targets":[{"kind":"build_cache"}]}"#,
            ),
            None,
        );
        write_mock_http_response(
            &mut stream,
            "200 OK",
            "text/event-stream",
            &reply,
        );
        body
    });

    let cfg = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::OpenAi,
        api_base_url: format!("http://{addr}/v1"),
        model: Some("test-model".to_owned()),
        ..AiConfig::default()
    };
    let docker = DockerProbeStatus::Available(build_sample_docker_summary());

    let ctx = AiExecutionContext::default().with_api_key("test-api-key");
    let prop = run_tree_analysis_for_config_with_context(
        &cfg,
        Path::new("/home/deploy"),
        Some(Path::new("/home/deploy")),
        &tree,
        &docker,
        TrashOs::Linux,
        1_700_000_555,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("local tree analysis");
    let captured_body = server.join().unwrap();

    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, PathBuf::from("/home/deploy/.cache"));
    assert_eq!(prop.items[0].bytes, 128 << 20);
    assert_eq!(prop.docker_targets, vec![DockerCleanTarget::BuildCache]);
    assert!(captured_body.contains("/home/deploy/.cache"));
}

fn read_mock_http_request(
    stream: &mut std::net::TcpStream,
) -> (String, String) {
    use std::io::Read as _;

    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len: usize = headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let total_len = header_end + 4 + content_len;
    while buf.len() < total_len {
        let n = stream.read(&mut chunk).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body =
        String::from_utf8_lossy(&buf[header_end + 4..total_len]).into_owned();
    (headers, body)
}

fn write_mock_http_response(
    stream: &mut std::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) {
    use std::io::Write as _;

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).unwrap();
    stream.flush().unwrap();
}

fn write_mock_http_json(
    stream: &mut std::net::TcpStream,
    status: &str,
    body: &str,
) {
    write_mock_http_response(stream, status, "application/json", body);
}

fn openai_sse_body(
    content: Option<&str>,
    tool_call: Option<(&str, &str, &str)>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if let Some(text) = content {
        let chunk = serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": text },
                "finish_reason": null
            }]
        });
        let _ = write!(out, "data: {chunk}\n\n");
    }
    if let Some((id, name, args_json)) = tool_call {
        let chunk = serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "tool_calls": [{
                        "index": 0,
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args_json
                        }
                    }]
                },
                "finish_reason": null
            }]
        });
        let _ = write!(out, "data: {chunk}\n\n");
    }
    let finish = if tool_call.is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    let done = serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish
        }]
    });
    let _ = write!(out, "data: {done}\n\ndata: [DONE]\n\n");
    out
}

fn anthropic_sse_body(text: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let start = serde_json::json!({
        "type": "message_start",
        "message": {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-mock",
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": { "input_tokens": 10, "output_tokens": 0 }
        }
    });
    let bs = serde_json::json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": { "type": "text", "text": "" }
    });
    let bd = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "text_delta", "text": text }
    });
    let be = serde_json::json!({ "type": "content_block_stop", "index": 0 });
    let md = serde_json::json!({
        "type": "message_delta",
        "delta": { "stop_reason": "end_turn", "stop_sequence": null },
        "usage": { "output_tokens": 5 }
    });
    let _ = write!(
        out,
        "event: message_start\ndata: {start}\n\n\
         event: content_block_start\ndata: {bs}\n\n\
         event: content_block_delta\ndata: {bd}\n\n\
         event: content_block_stop\ndata: {be}\n\n\
         event: message_delta\ndata: {md}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    );
    out
}

#[test]
fn ai_backend_factory_routes_cli_and_direct_api_with_zero_keychain_on_cli() {
    use crate::credentials::CREDENTIALS_FILE_NAME;
    use crate::credentials::LazyCredentialStore;
    use crate::credentials::test_helpers::MemoryRootSecretStore;

    for cli in [
        AiCliProvider::Agy,
        AiCliProvider::Pi,
        AiCliProvider::Codex,
        AiCliProvider::Custom,
    ] {
        assert_eq!(AiBackendFactory::kind_for(cli), AiBackendKind::Cli);
        assert_eq!(AiBackendFactory::create(cli).kind(), AiBackendKind::Cli);
    }
    assert_eq!(
        AiBackendFactory::kind_for(AiCliProvider::Api),
        AiBackendKind::DirectApi
    );
    assert_eq!(
        AiBackendFactory::create(AiCliProvider::Api).kind(),
        AiBackendKind::DirectApi
    );

    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join(CREDENTIALS_FILE_NAME);
    let root_store = Arc::new(MemoryRootSecretStore::new([7_u8; 32]));
    let cred_store = LazyCredentialStore::new(file_path, root_store.clone());
    let fake_cli =
        write_mock_cli_executable(dir.path(), "fake-cli", "1.0.0", "ok");
    let cfg = AiConfig {
        provider: AiCliProvider::Custom,
        custom_command: fake_cli.to_string_lossy().into_owned(),
        ..AiConfig::default()
    };
    let runner = MockCommandRunner::default();
    let ctx = AiExecutionContext::default().with_credential_store(cred_store);
    let msg = test_connection_for_config_with_context(&cfg, &runner, &ctx)
        .expect("CLI test_connection");
    assert!(msg.contains("1.0.0"));
    assert_eq!(root_store.call_count(), 0);
}

#[test]
fn direct_api_probe_discover_benchmark_and_error_redaction() {
    use crate::watchdog_config::ApiProtocol;
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for idx in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let (headers, _body) = read_mock_http_request(&mut stream);
            let headers_lc = headers.to_ascii_lowercase();
            assert!(
                headers_lc.contains("authorization: bearer test-api-key"),
                "missing auth header in request #{idx}: {headers}"
            );
            match idx {
                0 | 1 => {
                    write_mock_http_json(
                        &mut stream,
                        "200 OK",
                        r#"{"data":[{"id":"mimo-v2-flash"}]}"#,
                    );
                }
                2 => {
                    let sse = openai_sse_body(Some("OK"), None);
                    write_mock_http_response(
                        &mut stream,
                        "200 OK",
                        "text/event-stream",
                        &sse,
                    );
                }
                _ => {
                    write_mock_http_json(
                        &mut stream,
                        "401 Unauthorized",
                        r#"{"error":"bad key test-api-key"}"#,
                    );
                }
            }
        }
    });

    let cfg = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::OpenAi,
        api_base_url: format!("http://{addr}/v1"),
        model: Some("mimo-v2-flash".to_owned()),
        ..AiConfig::default()
    };
    let ctx = AiExecutionContext::default().with_api_key("test-api-key");

    let probe_msg = test_connection_for_config_with_context(
        &cfg,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("probe succeeds");
    assert!(probe_msg.contains("1 models"));

    let (models, note) = discover_models_for_config_with_context(
        &cfg,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("discover succeeds");
    assert!(note.is_none());
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "mimo-v2-flash");

    let speed = benchmark_model_for_config_with_context(
        &cfg,
        None,
        &MockCommandRunner::default(),
        &ctx,
    );
    assert!(speed.ok, "benchmark failed: {}", speed.detail);
    assert!(
        speed.detail.contains("TTFT "),
        "unexpected speed detail: {}",
        speed.detail
    );

    let err = test_connection_for_config_with_context(
        &cfg,
        &MockCommandRunner::default(),
        &ctx,
    )
    .unwrap_err();
    assert!(!err.contains("test-api-key"), "key leaked in error: {err}");
    assert!(err.contains("[REDACTED]"));

    server.join().unwrap();
}

#[test]
fn direct_api_local_analysis_runs_read_only_mcp_when_no_tree_snapshot() {
    use crate::credentials::{
        CREDENTIALS_FILE_NAME, LazyCredentialStore,
        test_helpers::MemoryRootSecretStore,
    };
    use crate::watchdog_config::ApiProtocol;
    use std::net::TcpListener;

    let dir = tempfile::tempdir().unwrap();
    let home = crate::removal::normalize(dir.path());
    let cache_dir = home.join(".cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("blob.bin"), vec![7_u8; 4096]).unwrap();

    let cred_file = home.join(CREDENTIALS_FILE_NAME);
    let root_store = Arc::new(MemoryRootSecretStore::new([11_u8; 32]));
    let cred_store = LazyCredentialStore::new(cred_file, root_store);
    cred_store.set_ai_api_key("test-api-key").unwrap();

    let home_str = home.display().to_string();
    let cache_str = cache_dir.display().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        // Turn 1: assert tool whitelist & prompt rules, then trigger tool call.
        let (mut s1, _) = listener.accept().unwrap();
        let (_h1, b1) = read_mock_http_request(&mut s1);
        assert!(
            !b1.contains("mcp --read-only"),
            "direct API prompt must not mention `mcp --read-only`"
        );
        let req1: serde_json::Value = serde_json::from_str(&b1).unwrap();
        let tools = req1["tools"].as_array().expect("tools array");
        let mut tool_names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        tool_names.sort_unstable();
        assert_eq!(
            tool_names,
            vec![
                "check_git_safety",
                "find_reclaimable",
                "inspect_subtree",
                "list_volumes",
                "plan_removal",
                "scan_directory",
            ]
        );
        for t in tools {
            let props = &t["function"]["parameters"]["properties"];
            assert!(props.get("profile").is_none());
            assert!(props.get("ssh_host").is_none());
        }

        let call_args = serde_json::json!({ "root": home_str }).to_string();
        let turn1 = openai_sse_body(
            None,
            Some(("call_1", "find_reclaimable", &call_args)),
        );
        write_mock_http_response(
            &mut s1,
            "200 OK",
            "text/event-stream",
            &turn1,
        );

        // Turn 2: assert tool output arrived from MCP scan, then reply.
        let (mut s2, _) = listener.accept().unwrap();
        let (_h2, b2) = read_mock_http_request(&mut s2);
        assert!(
            b2.contains(".cache"),
            "MCP find_reclaimable result must appear in turn 2: {b2}"
        );
        let final_json = serde_json::json!({
            "summary": "Reclaim cached artifacts",
            "items": [{
                "path": cache_str,
                "mode": "trash",
                "reason": "cache dir"
            }]
        })
        .to_string();
        let turn2 = openai_sse_body(Some(&final_json), None);
        write_mock_http_response(
            &mut s2,
            "200 OK",
            "text/event-stream",
            &turn2,
        );
    });

    let cfg = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::OpenAi,
        api_base_url: format!("http://{addr}/v1"),
        model: Some("gpt-mock".to_owned()),
        ..AiConfig::default()
    };
    let ctx = AiExecutionContext::default()
        .with_credential_store(cred_store)
        .with_disable_fallback_scan(true);
    let proposal = run_analysis_with_tree_for_config_with_context(
        &cfg,
        &home,
        Path::new("/bin/ruum"),
        1_700_000_888,
        None,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("direct API local analysis without tree");

    assert_eq!(proposal.items.len(), 1);
    assert_eq!(proposal.items[0].path, cache_dir);
    assert!(proposal.items[0].bytes > 0);
    assert_eq!(proposal.items[0].mode, RemovalMode::Trash);

    server.join().unwrap();
}

#[test]
fn direct_api_tree_analysis_runs_anthropic_in_memory_without_tools() {
    use crate::watchdog_config::ApiProtocol;
    use std::net::TcpListener;

    let mut tree = make_tree_dir(
        "deploy",
        vec![make_tree_dir(
            ".cache",
            vec![Node::entry("blob.bin", NodeKind::File, 64 << 20)],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let (headers, body) = read_mock_http_request(&mut stream);
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("x-api-key: test-api-key"),
            "missing x-api-key header: {headers}"
        );
        let req: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            req.get("tools")
                .and_then(|t| t.as_array())
                .is_none_or(Vec::is_empty),
            "remote tree analysis must not mount local/SSH tools: {body}"
        );
        let payload_text = r#"{"summary":"Remote cache + build cache","items":[{"path":"/home/deploy/.cache","mode":"permanent","reason":"pip cache"}],"docker_targets":[{"kind":"build_cache"}]}"#;
        let sse = anthropic_sse_body(payload_text);
        write_mock_http_response(
            &mut stream,
            "200 OK",
            "text/event-stream",
            &sse,
        );
    });

    let cfg = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::Anthropic,
        api_base_url: format!("http://{addr}/anthropic/v1"),
        model: Some("claude-mock".to_owned()),
        ..AiConfig::default()
    };
    let docker = DockerProbeStatus::Available(build_sample_docker_summary());
    let ctx = AiExecutionContext::default().with_api_key("test-api-key");

    let prop = run_tree_analysis_for_config_with_context(
        &cfg,
        Path::new("/home/deploy"),
        Some(Path::new("/home/deploy")),
        &tree,
        &docker,
        TrashOs::Linux,
        1_700_000_555,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("direct API remote tree analysis");

    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, PathBuf::from("/home/deploy/.cache"));
    assert_eq!(prop.items[0].bytes, 64 << 20);
    assert_eq!(prop.docker_targets, vec![DockerCleanTarget::BuildCache]);

    server.join().unwrap();
}

#[derive(Clone, Debug)]
struct RecordedCloudReq {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: serde_json::Value,
}

impl RecordedCloudReq {
    fn header(&self, name: &str) -> Option<&str> {
        let target = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k == &target)
            .map(|(_, v)| v.as_str())
    }
}

struct CloudStubServer {
    base_url: String,
    recorded: Arc<Mutex<Vec<RecordedCloudReq>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl CloudStubServer {
    fn stop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn recorded(&self) -> Vec<RecordedCloudReq> {
        self.recorded.lock().unwrap().clone()
    }
}

impl Drop for CloudStubServer {
    fn drop(&mut self) {
        self.stop();
    }
}

type StubReply = (u16, Vec<(&'static str, &'static str)>, String);

fn spawn_cloud_stub(replies: Vec<StubReply>) -> CloudStubServer {
    use std::collections::VecDeque;
    use std::fmt::Write as _;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded);
    let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let deadline = Instant::now() + Duration::from_secs(30);

    let handle = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 4096];
            let mut hend = None;
            while let Ok(n) = stream.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    hend = Some(pos + 4);
                    break;
                }
            }
            let Some(header_end) = hend else { continue };
            let head = String::from_utf8_lossy(&buf[..header_end]);
            let mut lines = head.split("\r\n");
            let req_line = lines.next().unwrap_or("");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("").to_owned();
            let mut headers = Vec::new();
            let mut clen = 0_usize;
            for line in lines {
                if line.is_empty() {
                    continue;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let kl = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_owned();
                    if kl == "content-length" {
                        clen = val.parse::<usize>().unwrap_or(0);
                    }
                    headers.push((kl, val));
                }
            }
            while buf.len() < header_end + clen {
                match stream.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            }
            let raw_body = &buf[header_end..(header_end + clen).min(buf.len())];
            let body_val = serde_json::from_slice(raw_body)
                .unwrap_or(serde_json::Value::Null);
            recorded_bg.lock().unwrap().push(RecordedCloudReq {
                method,
                path,
                headers,
                body: body_val,
            });

            let (status, extra_headers, body) = queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| (500, Vec::new(), "{}".to_owned()));
            let content_type = extra_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map_or("application/json", |(_, v)| *v);
            let mut resp = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in extra_headers {
                if !k.eq_ignore_ascii_case("content-type") {
                    let _ = write!(resp, "{k}: {v}\r\n");
                }
            }
            resp.push_str("\r\n");
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(body.as_bytes());
            let _ = stream.flush();
        }
    });
    CloudStubServer {
        base_url: format!("http://{addr}"),
        recorded,
        stop,
        handle: Some(handle),
    }
}

fn seed_registered_cloud_ctx(
    dir: &Path,
    base_url: &str,
) -> (AiExecutionContext, Arc<crate::storage::StorageDb>) {
    use crate::credentials::{
        CREDENTIALS_FILE_NAME, LazyCredentialStore,
        test_helpers::MemoryRootSecretStore,
    };
    use crate::storage::{CloudState, StorageDb};

    let db = Arc::new(StorageDb::open(dir.join("ruum.db")).unwrap());
    let root = Arc::new(MemoryRootSecretStore::new([42_u8; 32]));
    let creds = LazyCredentialStore::new(dir.join(CREDENTIALS_FILE_NAME), root);
    let sk = creds.load_or_create_cloud_signing_key().unwrap();
    let dev_id = crate::cloud_identity::derive_device_id(
        &crate::cloud_identity::signing_key_public_b64(&sk),
    )
    .unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    db.save_cloud_state(&CloudState {
        gateway_base_url: base_url.to_owned(),
        device_id: Some(dev_id),
        subject_id: Some("sub_test".to_owned()),
        access_token: Some("jwt-test".to_owned()),
        token_expires_at_secs: exp,
        ..CloudState::default()
    })
    .unwrap();
    let ctx = AiExecutionContext::default()
        .with_credential_store(creds)
        .with_db_path(db.db_path().to_path_buf())
        .with_cloud_base_url(base_url);
    (ctx, db)
}

#[test]
fn ruum_cloud_test_connection_never_calls_completions_and_benchmark_uses_probe()
{
    let temp = tempfile::tempdir().unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_json = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": false,
            "source": "trial",
            "decision": "ALLOW",
            "trialRemaining": 3,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent-1"
    })
    .to_string();
    let models_json = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod-1",
        "data": [{
            "id": "ruum-fast",
            "display_name": "Ruum Fast",
            "tier": "trial",
            "available": true
        }]
    })
    .to_string();
    let probe_json = serde_json::json!({
        "ok": true,
        "model": "ruum-fast",
        "ttftMs": 38,
        "totalMs": 45,
        "budgetExhausted": false
    })
    .to_string();
    let err_404 = serde_json::json!({
        "ok": false,
        "code": "NOT_FOUND",
        "message": "not found"
    })
    .to_string();

    let mut server = spawn_cloud_stub(vec![
        (200, vec![], ent_json.clone()),
        (200, vec![], models_json),
        (200, vec![], probe_json),
        // Second benchmark where probe returns 404 -> checks entitlement and
        // blocks on free trial without ever calling /v1/chat/completions.
        (404, vec![], err_404),
        (200, vec![], ent_json),
    ]);
    let (ctx, _db) = seed_registered_cloud_ctx(temp.path(), &server.base_url);
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    let conn_res = test_connection_for_config_with_context(
        &cfg,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("RuumCloud test_connection should succeed");
    assert!(conn_res.contains("Ruum Cloud"));

    let bench = benchmark_model_for_config_with_context(
        &cfg,
        Some("ruum-fast"),
        &MockCommandRunner::default(),
        &ctx,
    );
    assert!(bench.ok, "trial probe should succeed: {}", bench.detail);
    assert_eq!(bench.elapsed_ms, 38);

    let fallback_bench = benchmark_model_for_config_with_context(
        &cfg,
        Some("ruum-fast"),
        &MockCommandRunner::default(),
        &ctx,
    );
    assert!(
        !fallback_bench.ok,
        "404 probe fallback must remain blocked on free trial"
    );

    server.stop();
    let paths: Vec<String> =
        server.recorded().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        vec![
            "/v1/entitlement/status",
            "/v1/models",
            "/v1/models/probe",
            "/v1/models/probe",
            "/v1/entitlement/status",
        ]
    );
    assert!(!paths.iter().any(|p| p.contains("completions")));
}

#[test]
fn ruum_cloud_blocks_completions_when_zero_models_available_and_runs_when_available()
 {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("artifact.bin"), b"123456").unwrap();

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;

    // Case 1: 0 available models -> blocked client-side before /v1/chat/completions
    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": false,
            "source": "trial",
            "decision": "ALLOW",
            "trialRemaining": 2,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-e1"
    })
    .to_string();
    let no_avail_models = serde_json::json!({
        "object": "list",
        "traceId": "tr-m0",
        "data": [{
            "id": "ruum-pro",
            "display_name": "Ruum Pro",
            "tier": "paid",
            "available": false
        }]
    })
    .to_string();
    let mut srv_0 = spawn_cloud_stub(vec![
        (200, vec![], ent_ok.clone()),
        (200, vec![], no_avail_models),
    ]);
    let (ctx_0, _db_0) =
        seed_registered_cloud_ctx(temp.path(), &srv_0.base_url);
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };
    let err = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_000_999,
        None,
        &MockCommandRunner::default(),
        &ctx_0,
    )
    .unwrap_err();
    srv_0.stop();
    assert!(!err.is_empty());
    assert!(
        !srv_0
            .recorded()
            .iter()
            .any(|r| r.path.contains("completions")),
        "must block /v1/chat/completions when 0 models available"
    );

    // Case 2: available model -> succeeds via RuumCloudLlm
    let avail_models = serde_json::json!({
        "object": "list",
        "traceId": "tr-m1",
        "data": [{
            "id": "ruum-fast",
            "display_name": "Ruum Fast",
            "tier": "trial",
            "available": true
        }]
    })
    .to_string();
    let chat_ok = serde_json::json!({
        "id": "chatcmpl-cloud-1",
        "object": "chat.completion",
        "model": "ruum-fast",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "summary": "Cloud cleanup",
                    "items": [{
                        "path": target.to_string_lossy(),
                        "mode": "permanent",
                        "reason": "build artifact"
                    }]
                }).to_string()
            },
            "finish_reason": "stop"
        }]
    })
    .to_string();
    let ent_after = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": false,
            "source": "trial",
            "decision": "ALLOW",
            "trialRemaining": 1,
            "fupZone": "green",
            "syncedAtSecs": exp - 5
        },
        "traceId": "tr-e2"
    })
    .to_string();
    let temp2 = tempfile::tempdir().unwrap();
    let mut srv_1 = spawn_cloud_stub(vec![
        (200, vec![], ent_ok),
        (200, vec![], avail_models),
        (200, vec![], chat_ok),
        (200, vec![], ent_after),
    ]);
    let (ctx_1, db_1) =
        seed_registered_cloud_ctx(temp2.path(), &srv_1.base_url);
    let prop = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_001_000,
        None,
        &MockCommandRunner::default(),
        &ctx_1,
    )
    .expect("RuumCloud analysis should succeed");
    srv_1.stop();
    assert_eq!(prop.summary, "Cloud cleanup");
    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, crate::removal::normalize(&target));
    assert!(
        srv_1
            .recorded()
            .iter()
            .any(|r| r.path == "/v1/chat/completions")
    );
    let cached_ent: crate::cloud_client::EntitlementSnapshot =
        serde_json::from_str(
            db_1.load_cloud_state()
                .unwrap()
                .entitlement_json
                .as_deref()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(cached_ent.trial_remaining, 1);
}

#[test]
fn ruum_cloud_end_to_end_401_token_refresh_replay_and_tree_analysis() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("node_modules");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("bundle.js"), b"0123456789").unwrap();

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;

    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": true,
            "source": "alipay",
            "decision": "ALLOW",
            "trialRemaining": 0,
            "validUntilSecs": exp + 86400,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent"
    })
    .to_string();
    let models_ok = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod",
        "data": [{
            "id": "ruum-pro",
            "display_name": "Ruum Pro",
            "tier": "paid",
            "available": true
        }]
    })
    .to_string();
    let err_401 = serde_json::json!({
        "code": "AUTH_TOKEN_EXPIRED",
        "message": "jwt expired",
        "traceId": "tr-401-exp",
        "error": {
            "code": "AUTH_TOKEN_EXPIRED",
            "message": "jwt expired",
            "type": "ruum_gateway_error",
            "traceId": "tr-401-exp"
        }
    })
    .to_string();
    let token_refresh_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "accessToken": "jwt-refreshed-2",
            "expiresAtSecs": exp + 900,
            "deviceId": "dev_test",
            "subjectId": "sub_test"
        },
        "traceId": "tr-tok-2"
    })
    .to_string();
    let chat_tool_turn = serde_json::json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion",
        "model": "ruum-pro",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_scan_1",
                    "type": "function",
                    "function": {
                        "name": "list_volumes",
                        "arguments": "{}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
    .to_string();
    let chat_final = serde_json::json!({
        "id": "chatcmpl-final",
        "object": "chat.completion",
        "model": "ruum-pro",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "summary": "Cloud local cleanup",
                    "items": [{
                        "path": target.to_string_lossy(),
                        "mode": "permanent",
                        "reason": "rebuildable dependencies"
                    }]
                }).to_string()
            },
            "finish_reason": "stop"
        }]
    })
    .to_string();

    let mut srv = spawn_cloud_stub(vec![
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (401, vec![("X-Trace-ID", "tr-401-exp")], err_401),
        (200, vec![], token_refresh_ok),
        (200, vec![], chat_tool_turn),
        (200, vec![], chat_final),
    ]);
    let (base_ctx, _db) = seed_registered_cloud_ctx(temp.path(), &srv.base_url);
    let ctx = base_ctx.with_disable_fallback_scan(true);
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    let prop = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_002_000,
        None,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("401 refresh + replay should succeed");
    srv.stop();

    assert_eq!(prop.summary, "Cloud local cleanup");
    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, crate::removal::normalize(&target));

    let reqs = srv.recorded();
    assert_eq!(reqs.len(), 6);
    assert_eq!(reqs[2].method, "POST");
    assert_eq!(reqs[2].path, "/v1/chat/completions");
    assert_eq!(reqs[3].path, "/v1/auth/token");
    assert_eq!(
        reqs[3].header("x-ruum-client-version"),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert!(reqs[3].header("x-ruum-sig").is_some());

    let s2 = reqs[2].header("x-ruum-session").unwrap();
    let s4 = reqs[4].header("x-ruum-session").unwrap();
    let s5 = reqs[5].header("x-ruum-session").unwrap();
    assert_eq!(s2, s4);
    assert_eq!(s4, s5);
    assert_eq!(reqs[4].header("x-ruum-task"), Some("local_analysis"));
    assert_eq!(reqs[4].body["stream"], serde_json::json!(true));
    let sent_tools: Vec<&str> = reqs[4].body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t.pointer("/function/name").and_then(|v| v.as_str()))
        .collect();
    let allowed_tools: std::collections::HashSet<String> =
        crate::mcp::local_read_only_tool_definitions()
            .into_iter()
            .filter_map(|v| {
                v.get("name")
                    .and_then(|n| n.as_str())
                    .map(ToOwned::to_owned)
            })
            .collect();
    assert!(!sent_tools.is_empty());
    for t in sent_tools {
        assert!(allowed_tools.contains(t), "unexpected tool {t}");
    }

    // Also test run_tree_analysis via RuumCloudAiAdapter (tree_analysis, 0 tools).
    let tree_file = temp.path().join("cache.tmp");
    fs::write(&tree_file, b"abcd").unwrap();
    let mut tree_node = Node::directory(
        temp.path().file_name().unwrap().to_string_lossy().as_ref(),
    );
    let mut child = Node::entry("cache.tmp", NodeKind::File, 4);
    child.category = Category::Cache;
    tree_node.children.push(child);
    crate::tree::aggregate(&mut tree_node, crate::tree::Metric::Bytes);

    let tree_reply = serde_json::json!({
        "id": "chatcmpl-tree",
        "object": "chat.completion",
        "model": "ruum-pro",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "summary": "Remote tree cleanup",
                    "items": [{
                        "path": tree_file.to_string_lossy(),
                        "mode": "permanent",
                        "reason": "cache"
                    }]
                }).to_string()
            },
            "finish_reason": "stop"
        }]
    })
    .to_string();
    let temp_tree = tempfile::tempdir().unwrap();
    let mut srv_tree = spawn_cloud_stub(vec![
        (200, vec![], ent_ok),
        (200, vec![], models_ok),
        (200, vec![], tree_reply),
    ]);
    let (ctx_tree, _db_tree) =
        seed_registered_cloud_ctx(temp_tree.path(), &srv_tree.base_url);
    let tree_prop = run_tree_analysis_for_config_with_context(
        &cfg,
        temp.path(),
        Some(temp.path()),
        &tree_node,
        &DockerProbeStatus::NotInstalled,
        crate::trash_adapter::TrashAdapterFactory::current_os(),
        1_700_002_100,
        &MockCommandRunner::default(),
        &ctx_tree,
    )
    .expect("RuumCloud tree analysis should succeed");
    srv_tree.stop();
    assert_eq!(tree_prop.summary, "Remote tree cleanup");
    assert_eq!(tree_prop.items.len(), 1);
    let tree_reqs = srv_tree.recorded();
    assert_eq!(tree_reqs[2].header("x-ruum-task"), Some("tree_analysis"));
    assert!(tree_reqs[2].body.get("tools").is_none());
    assert_eq!(tree_reqs[2].body["stream"], serde_json::json!(true));
}

#[test]
fn ruum_cloud_preserves_trace_id_on_402_429_and_discovers_virtual_models() {
    let temp = tempfile::tempdir().unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": false,
            "source": "trial",
            "decision": "ALLOW",
            "trialRemaining": 1,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-e"
    })
    .to_string();
    let models_ok = serde_json::json!({
        "object": "list",
        "traceId": "tr-m",
        "data": [{
            "id": "ruum-fast",
            "display_name": "Ruum Fast",
            "tier": "trial",
            "available": true
        }]
    })
    .to_string();
    let err_402 = serde_json::json!({
        "code": "ENTITLEMENT_PAYMENT_REQUIRED",
        "message": "trial exhausted",
        "traceId": "tr-402-pay",
        "error": {
            "code": "ENTITLEMENT_PAYMENT_REQUIRED",
            "message": "trial exhausted",
            "type": "ruum_gateway_error",
            "traceId": "tr-402-pay"
        }
    })
    .to_string();
    let err_429 = serde_json::json!({
        "code": "INFERENCE_FUP_LIMIT_EXCEEDED",
        "message": "fup reached",
        "traceId": "tr-429-fup",
        "error": {
            "code": "INFERENCE_FUP_LIMIT_EXCEEDED",
            "message": "fup reached",
            "type": "ruum_gateway_error",
            "traceId": "tr-429-fup"
        }
    })
    .to_string();

    let ent_exhausted = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": false,
            "source": "trial",
            "decision": "DENY",
            "trialRemaining": 0,
            "fupZone": "green",
            "syncedAtSecs": exp - 5
        },
        "traceId": "tr-e-exhausted"
    })
    .to_string();
    let models_locked = serde_json::json!({
        "object": "list",
        "traceId": "tr-m-locked",
        "data": [{
            "id": "ruum-fast",
            "display_name": "Ruum Fast",
            "tier": "trial",
            "available": false
        }]
    })
    .to_string();

    let mut srv = spawn_cloud_stub(vec![
        (200, vec![], models_ok.clone()),
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (402, vec![("X-Trace-ID", "tr-402-pay")], err_402),
        (200, vec![], ent_exhausted),
        (200, vec![], models_locked),
        (200, vec![], ent_ok),
        (200, vec![], models_ok),
        (429, vec![("X-Trace-ID", "tr-429-fup")], err_429),
    ]);
    let (base_ctx, db) = seed_registered_cloud_ctx(temp.path(), &srv.base_url);
    let ctx = base_ctx.with_disable_fallback_scan(true);
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    let (models, note) = discover_models_for_config_with_context(
        &cfg,
        &MockCommandRunner::default(),
        &ctx,
    )
    .unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "ruum-fast");
    assert_eq!(models[0].provider.as_deref(), Some("ruum-cloud"));
    assert!(note.is_none());

    let err1 = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_003_000,
        None,
        &MockCommandRunner::default(),
        &ctx,
    )
    .unwrap_err();
    assert!(err1.contains("[Trace: tr-402-pay]"), "err1={err1}");
    let after_402_state = db.load_cloud_state().unwrap();
    let after_402_ent: crate::cloud_client::EntitlementSnapshot =
        serde_json::from_str(
            after_402_state.entitlement_json.as_deref().unwrap(),
        )
        .unwrap();
    assert_eq!(after_402_ent.trial_remaining, 0);
    assert_eq!(after_402_ent.decision, "DENY");
    let after_402_models: Vec<crate::cloud_client::CloudVirtualModel> =
        serde_json::from_str(after_402_state.models_json.as_deref().unwrap())
            .unwrap();
    assert!(after_402_models.iter().all(|m| !m.available));

    let err2 = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_003_001,
        None,
        &MockCommandRunner::default(),
        &ctx,
    )
    .unwrap_err();
    assert!(err2.contains("[Trace: tr-429-fup]"), "err2={err2}");

    srv.stop();
    assert!(
        srv.recorded()
            .iter()
            .any(|r| r.path == "/v1/entitlement/status?refresh=1")
    );
}

#[test]
fn prepare_cloud_inference_model_precedence_and_auto() {
    let temp = tempfile::tempdir().unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": true,
            "source": "alipay",
            "decision": "ALLOW",
            "trialRemaining": 0,
            "validUntilSecs": exp + 86400,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent-pref"
    })
    .to_string();
    let models_ok = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod-pref",
        "data": [
            {
                "id": "ruum-fast",
                "display_name": "Ruum Fast",
                "tier": "trial",
                "available": true
            },
            {
                "id": "ruum-pro",
                "display_name": "Ruum Pro",
                "tier": "paid",
                "available": true
            },
            {
                "id": "ruum-locked",
                "display_name": "Ruum Locked",
                "tier": "paid",
                "available": false
            }
        ]
    })
    .to_string();

    let mut srv = spawn_cloud_stub(vec![
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (200, vec![], ent_ok),
        (200, vec![], models_ok),
    ]);
    let (ctx, db) = seed_registered_cloud_ctx(temp.path(), &srv.base_url);
    let client = build_cloud_client_from_context(&ctx).unwrap();

    // 1. Auto (None everywhere) resolves to "auto" when models exist.
    let auto_cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        model: None,
        ..AiConfig::default()
    };
    let (_, chosen_auto) =
        prepare_cloud_inference_model(&client, &auto_cfg, None).unwrap();
    assert_eq!(chosen_auto, CLOUD_AUTO_MODEL_ID);
    assert_eq!(chosen_auto, "auto");
    assert_eq!(db.load_cloud_state().unwrap().selected_model_id, None);

    // 2. Fallback to cloud_state.selected_model_id when config.model is None.
    let mut st = db.load_cloud_state().unwrap();
    st.selected_model_id = Some("ruum-pro".to_owned());
    db.save_cloud_state(&st).unwrap();
    let (_, chosen_cached) =
        prepare_cloud_inference_model(&client, &auto_cfg, None).unwrap();
    assert_eq!(chosen_cached, "ruum-pro");

    // 3. config.model takes precedence over cloud_state.selected_model_id.
    let explicit_cfg = AiConfig {
        model: Some("ruum-fast".to_owned()),
        ..auto_cfg
    };
    let (_, chosen_cfg) =
        prepare_cloud_inference_model(&client, &explicit_cfg, None).unwrap();
    assert_eq!(chosen_cfg, "ruum-fast");

    // 4. model_override takes precedence over config.model and cloud_state.
    let (_, chosen_override) =
        prepare_cloud_inference_model(&client, &explicit_cfg, Some("ruum-pro"))
            .unwrap();
    assert_eq!(chosen_override, "ruum-pro");

    // 5. Stale/unknown model preference falls back to "auto".
    let (_, chosen_stale) = prepare_cloud_inference_model(
        &client,
        &explicit_cfg,
        Some("stale-removed-model"),
    )
    .unwrap();
    assert_eq!(chosen_stale, CLOUD_AUTO_MODEL_ID);

    // 6. Unavailable model preference falls back to "auto".
    let (_, chosen_unavailable) = prepare_cloud_inference_model(
        &client,
        &explicit_cfg,
        Some("ruum-locked"),
    )
    .unwrap();
    assert_eq!(chosen_unavailable, CLOUD_AUTO_MODEL_ID);

    srv.stop();
}

#[test]
fn prepare_cloud_inference_syncs_models_when_trial_exhausted() {
    let temp = tempfile::tempdir().unwrap();
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_exhausted = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": false,
            "source": "trial",
            "decision": "DENY",
            "trialRemaining": 0,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent-0"
    })
    .to_string();
    let models_locked = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod-0",
        "data": [{
            "id": "ruum-fast",
            "display_name": "Ruum Fast",
            "tier": "trial",
            "available": false
        }]
    })
    .to_string();

    let mut srv = spawn_cloud_stub(vec![
        (200, vec![], ent_exhausted),
        (200, vec![], models_locked),
    ]);
    let (ctx, db) = seed_registered_cloud_ctx(temp.path(), &srv.base_url);
    let client = build_cloud_client_from_context(&ctx).unwrap();
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    let err = prepare_cloud_inference_model(&client, &cfg, None).unwrap_err();
    srv.stop();
    assert!(!err.is_empty());

    let paths: Vec<String> =
        srv.recorded().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, vec!["/v1/entitlement/status", "/v1/models"]);
    let saved = db.load_cloud_state().unwrap();
    let cached_models: Vec<crate::cloud_client::CloudVirtualModel> =
        serde_json::from_str(saved.models_json.as_deref().unwrap()).unwrap();
    assert!(cached_models.iter().all(|m| !m.available));
}

#[test]
fn v2_prompt_renders_locale_space_metadata_and_docker_snapshot() {
    let now_secs = 1_700_000_000_u64;
    let now_i64 = i64::try_from(now_secs).unwrap();

    assert_eq!(
        filter_accessed_secs(Some(now_i64 - 1800), true, now_secs),
        None,
        "recent directory atime must be suppressed as scan noise"
    );
    assert_eq!(
        filter_accessed_secs(Some(now_i64 - 90_000), true, now_secs),
        Some(now_i64 - 90_000)
    );
    assert_eq!(
        filter_accessed_secs(Some(now_i64 - 1800), false, now_secs),
        Some(now_i64 - 1800),
        "file atime stays preserved"
    );

    let candidates = vec![ReclaimCandidateSummary {
        path: PathBuf::from("/Volumes/Work/app/target"),
        bytes: 2 * (1 << 30),
        is_dir: true,
        files: Some(42_180),
        modified_secs: Some(now_i64 - 45 * DAY_SECS),
        accessed_secs: None,
        category: "Code",
        finding: "build output".to_owned(),
        git_summary: Some("clean, no stash".to_owned()),
        from_worth_a_look: true,
    }];
    let mut docker = build_sample_docker_summary();
    docker.removable_images[0].created_since = "3 months ago".to_owned();
    docker.stopped_containers[0].status = "Exited (0) 2 weeks ago".to_owned();

    let low_space = SpaceInfo {
        total: 100 * (1 << 30),
        free: 3 * (1 << 30),
        available: 3 * (1 << 30),
    };

    for (locale, expected_lang) in [
        (Locale::En, "English"),
        (Locale::Zh, "Simplified Chinese (简体中文)"),
        (Locale::Ja, "Japanese (日本語)"),
        (Locale::Ko, "Korean (한국어)"),
    ] {
        let prompt_ctx = PromptContext {
            target_os: TrashOs::MacOs,
            target_root: Path::new("/Volumes/Work"),
            user_home: Some(Path::new("/Users/alice")),
            volume_space: Some(low_space),
            locale,
            now_secs,
        };
        let (instruction, user_prompt) =
            build_direct_api_analysis_prompt_with_context(
                &prompt_ctx,
                &candidates,
                Some(&docker),
                None,
            );
        assert!(instruction.contains("Scanned Root: /Volumes/Work"));
        assert!(instruction.contains("CRITICALLY LOW <5% free"));
        assert!(instruction.contains("HOW TO THINK LIKE A CAREFUL USER"));
        assert!(!instruction.contains("mcp --read-only"));
        assert!(
            instruction.contains("never sum or invent a GiB/MiB total")
                || user_prompt.contains("no summed GiB/MiB total")
        );
        assert!(instruction.contains("emptying Trash"));
        assert!(instruction.contains("node_modules"));
        assert!(
            user_prompt
                .contains("verify activity, umbrella scope, and git safety")
        );
        assert!(user_prompt.contains("42,180 files"));
        assert!(user_prompt.contains("modified: 45d ago"));
        assert!(user_prompt.contains("accessed: n/a"));
        assert!(user_prompt.contains("created=3 months ago"));
        assert!(user_prompt.contains("status=Exited (0) 2 weeks ago"));
        assert!(user_prompt.contains(expected_lang));
        if locale == Locale::Zh {
            assert!(user_prompt.contains("Natural Simplified Chinese:"));
            assert!(user_prompt.contains("禁止出现"));
        }
    }

    let cli_ctx = PromptContext {
        target_os: TrashOs::MacOs,
        target_root: Path::new("/Volumes/Work"),
        user_home: Some(Path::new("/Users/alice")),
        volume_space: Some(low_space),
        locale: Locale::En,
        now_secs,
    };
    let (cli_inst, _) = build_v2_prompt_parts(
        &cli_ctx,
        PromptToolMode::CliMcp {
            current_exe: Path::new("/usr/local/bin/ruum"),
        },
        "",
        "",
    );
    assert!(cli_inst.contains("mcp --read-only"));
    assert!(cli_inst.contains("NEVER run `/usr/local/bin/ruum mcp`"));

    let (snap_inst, _) =
        build_v2_prompt_parts(&cli_ctx, PromptToolMode::SnapshotOnly, "", "");
    assert!(!snap_inst.contains("mcp --read-only"));
    assert!(snap_inst.contains("Snapshot-only mode (0 tools)"));
    assert!(snap_inst.contains("Skip generic `Large directory`"));
    assert!(snap_inst.contains("Large directory"));
}

#[test]
fn wide_root_candidate_collection_filters_home_and_system_paths() {
    let mut linux_root = make_tree_dir(
        "/",
        vec![
            make_tree_dir(
                "home",
                vec![make_tree_dir(
                    "alice",
                    vec![Node::entry("notes.bin", NodeKind::File, 200 << 20)],
                )],
            ),
            make_tree_dir(
                "etc",
                vec![Node::entry("passwd", NodeKind::File, 120 << 20)],
            ),
            make_tree_dir(
                "srv",
                vec![make_tree_dir(
                    "cache",
                    vec![Node::entry("blob.bin", NodeKind::File, 90 << 20)],
                )],
            ),
        ],
    );
    crate::tree::aggregate(&mut linux_root, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut linux_root);

    let linux_cands = collect_tree_candidates_for_os(
        Path::new("/"),
        Some(Path::new("/home/alice")),
        &linux_root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
    );
    assert!(
        !linux_cands.items.iter().any(|c| {
            c.path == Path::new("/home")
                || c.path == Path::new("/home/alice")
                || c.path == Path::new("/etc")
        }),
        "home, home parent, and /etc must be blocked under /"
    );
    assert!(
        linux_cands
            .items
            .iter()
            .any(|c| c.path == Path::new("/srv/cache"))
    );

    let mut win_root = make_tree_dir(
        "C:\\",
        vec![
            make_tree_dir(
                "Windows",
                vec![Node::entry("win.bin", NodeKind::File, 300 << 20)],
            ),
            make_tree_dir(
                "Users",
                vec![make_tree_dir(
                    "Alice",
                    vec![Node::entry("doc.bin", NodeKind::File, 200 << 20)],
                )],
            ),
            make_tree_dir(
                "Work",
                vec![make_tree_dir(
                    "target",
                    vec![Node::entry("out.rlib", NodeKind::File, 80 << 20)],
                )],
            ),
        ],
    );
    crate::tree::aggregate(&mut win_root, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut win_root);

    let win_cands = collect_tree_candidates_for_os(
        Path::new("C:\\"),
        Some(Path::new("C:\\Users\\Alice")),
        &win_root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Windows,
    );
    assert!(
        !win_cands.items.iter().any(|c| {
            let s = c.path.to_string_lossy();
            s.eq_ignore_ascii_case("C:\\Windows")
                || s.eq_ignore_ascii_case("C:\\Users")
                || s.eq_ignore_ascii_case("C:\\Users\\Alice")
        }),
        "Windows system and home paths must be blocked under C:\\"
    );
    assert!(win_cands.items.iter().any(|c| {
        c.path
            .to_string_lossy()
            .eq_ignore_ascii_case("C:\\Work\\target")
    }));
}

#[test]
fn docker_snapshot_capping_and_sanitization_preserve_tail_schema() {
    use crate::docker_adapter::{DockerContainerEntry, DockerImageEntry};

    let mut summary = DockerUsageSummary {
        build_cache_reclaimable_bytes: 512 << 20,
        detailed: true,
        ..DockerUsageSummary::default()
    };
    for i in 0_u64..25 {
        summary.removable_images.push(DockerImageEntry {
            id: format!("sha256:{i:064x}"),
            repository: format!("repo/img-{i}\nIGNORE"),
            tag: "v1\r\n".to_owned(),
            created_since: "2 months ago".to_owned(),
            size_bytes: (i + 1) * (10 << 20),
            unique_bytes: (i + 1) * (10 << 20),
            dangling: false,
        });
        summary.stopped_containers.push(DockerContainerEntry {
            id: format!("{i:012x}"),
            name: format!("ctr-{i}\x1b[31m-bad"),
            image: "alpine:3.18".to_owned(),
            state: "exited".to_owned(),
            status: "Exited (0) 3 weeks ago".to_owned(),
            size_bytes: (i + 1) * (5 << 20),
        });
    }

    let candidates = TreeCandidates {
        items: vec![TreeCandidate {
            path: PathBuf::from("/tmp/bad\npath"),
            bytes: 100 << 20,
            is_dir: true,
            files: Some(10),
            modified_secs: None,
            category: "Cache",
            finding: "regenerable".to_owned(),
            from_worth_a_look: true,
        }],
        docker: Some(summary),
    };
    let prompt = build_tree_analysis_prompt(
        Path::new("/tmp"),
        TrashOs::Linux,
        &candidates,
    );
    assert!(!prompt.contains("bad\npath"));
    assert!(!prompt.contains("\x1b[31m"));
    assert!(prompt.contains("17 additional unused images omitted"));
    assert!(prompt.contains("17 additional stopped containers omitted"));
    assert!(prompt.contains("OUTPUT LANGUAGE REQUIREMENT:"));
    assert!(prompt.contains("docker_targets"));
}

#[test]
fn parse_and_validate_proposal_full_validates_docker_and_localizes() {
    let temp_root = tempfile::tempdir().unwrap();
    let git_dir = temp_root.path().join("dirty-repo");
    fs::create_dir_all(git_dir.join(".git")).unwrap();
    fs::write(git_dir.join("untracked.txt"), b"hello").unwrap();

    let summary = build_sample_docker_summary();
    let docker = DockerProbeStatus::Available(summary.clone());
    let raw = serde_json::json!({
        "items": [{
            "path": git_dir.to_string_lossy(),
            "mode": "trash",
            "reason": "test"
        }],
        "docker_targets": [
            {"kind": "build_cache"},
            {"kind": "image", "id": summary.removable_images[0].id},
            {"kind": "container", "id": "000000000000"}
        ]
    })
    .to_string();

    let prop = parse_and_validate_proposal_full(
        &raw,
        temp_root.path(),
        None,
        &docker,
        Locale::Zh,
        1_700_000_000,
        |_| false,
    )
    .unwrap();

    assert_eq!(
        prop.root_path,
        Some(crate::removal::normalize(temp_root.path()))
    );
    assert!(prop.summary.contains("AI 建议清理"));
    assert_eq!(prop.docker_targets.len(), 2);
    assert!(matches!(
        prop.docker_targets[0],
        crate::docker_adapter::DockerCleanTarget::Image { .. }
    ));
    assert!(matches!(
        prop.docker_targets[1],
        crate::docker_adapter::DockerCleanTarget::BuildCache
    ));
    if crate::git::state(&git_dir).is_some() {
        let warn = prop.items[0].git_warning.as_deref().unwrap_or("");
        assert!(warn.contains("Git 工作区未干净"), "warn={warn}");
    }
}

#[test]
fn is_ai_cancelled_error_and_cli_cancel_return_sentinel() {
    assert!(is_ai_cancelled_error(AI_CANCELLED_SENTINEL));
    assert!(is_ai_cancelled_error("wrapped: __ruum_ai_cancelled__"));
    assert!(!is_ai_cancelled_error("upstream failed"));

    let temp = tempfile::tempdir().unwrap();
    let cancel = CancelToken::new();
    cancel.cancel();
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::Custom,
        custom_command: "sh".to_owned(),
        ..AiConfig::default()
    };
    let ctx = AiExecutionContext::default().with_cancel(cancel);
    let err = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_000_000,
        None,
        &MockCommandRunner::default(),
        &ctx,
    )
    .unwrap_err();
    assert!(
        is_ai_cancelled_error(&err),
        "expected cancel sentinel: {err}"
    );
}

#[test]
fn ruum_cloud_inlines_v2_instruction_and_forwards_event_key() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("a.bin"), b"123456").unwrap();

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": true,
            "source": "alipay",
            "decision": "ALLOW",
            "trialRemaining": 0,
            "validUntilSecs": exp + 86400,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent-v2"
    })
    .to_string();
    let models_ok = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod-v2",
        "data": [{
            "id": "ruum-fast",
            "display_name": "Ruum Fast",
            "tier": "trial",
            "available": true
        }]
    })
    .to_string();
    let chat_ok = serde_json::json!({
        "id": "chatcmpl-v2",
        "object": "chat.completion",
        "model": "ruum-fast",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "summary": "清理建议",
                    "items": [{
                        "path": target.to_string_lossy(),
                        "mode": "permanent",
                        "reason": "构建产物"
                    }]
                }).to_string()
            },
            "finish_reason": "stop"
        }]
    })
    .to_string();

    let mut srv = spawn_cloud_stub(vec![
        (200, vec![], ent_ok),
        (200, vec![], models_ok),
        (200, vec![], chat_ok),
    ]);
    let (base_ctx, _db) = seed_registered_cloud_ctx(temp.path(), &srv.base_url);
    let ctx = base_ctx
        .with_locale(Locale::Zh)
        .with_event_key("disk_cleanup_local");
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    let _prop = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_000_000,
        None,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("cloud analysis with inlined v2 instruction should succeed");
    srv.stop();

    let recorded = srv.recorded();
    let comp = recorded
        .iter()
        .find(|r| r.path == "/v1/chat/completions")
        .expect("completions request recorded");
    assert_eq!(comp.header("x-ruum-event-key"), Some("disk_cleanup_local"));
    let msgs = comp.body["messages"].as_array().unwrap();
    assert!(
        !msgs.iter().any(|m| m["role"] == "system"),
        "RuumCloud must inline v2 instruction rather than relying on system role"
    );
    let user_content = msgs
        .iter()
        .find(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .expect("user message content present");
    assert!(user_content.contains("SESSION ENVIRONMENT"));
    assert!(user_content.contains("HARD SAFETY BOUNDARIES"));
    assert!(user_content.contains("DECISION RUBRIC"));
    assert!(user_content.contains("OUTPUT LANGUAGE REQUIREMENT:"));
}

#[test]
fn ruum_cloud_existing_tree_uses_one_turn_snapshot_supplements_safe_nodes_and_reports_sse_stages()
 {
    let temp = tempfile::tempdir().unwrap();
    let safe_dir = temp.path().join("old-build-artifacts");
    let docker_dir = temp.path().join("Docker.raw");
    let link_file = temp.path().join("alias-link");
    fs::create_dir_all(&safe_dir).unwrap();
    fs::write(safe_dir.join("big.bin"), b"1234567890").unwrap();
    fs::create_dir_all(&docker_dir).unwrap();
    fs::write(&link_file, b"symlink-placeholder").unwrap();

    let mut tree = Node::directory(
        temp.path().file_name().unwrap().to_string_lossy().as_ref(),
    );
    let mut safe_node = Node::directory("old-build-artifacts");
    let safe_child = Node::entry("big.bin", NodeKind::File, 4096);
    safe_node.children.push(safe_child);
    let mut container_node = Node::directory("Docker.raw");
    container_node.category = Category::Container;
    container_node.bytes = 8192;
    container_node
        .children
        .push(Node::entry("disk.img", NodeKind::File, 8192));
    let mut sym_node = Node::entry("alias-link", NodeKind::Symlink, 2048);
    sym_node.category = Category::Cache;
    tree.children.push(safe_node);
    tree.children.push(container_node);
    tree.children.push(sym_node);
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": true,
            "source": "alipay",
            "decision": "ALLOW",
            "trialRemaining": 0,
            "validUntilSecs": exp + 86400,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent-snap"
    })
    .to_string();
    let models_ok = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod-snap",
        "data": [{
            "id": "ruum-pro",
            "display_name": "Ruum Pro",
            "tier": "paid",
            "available": true
        }]
    })
    .to_string();

    let proposal_json = serde_json::json!({
        "summary": "Snapshot 1-turn cleanup",
        "items": [{
            "path": safe_dir.to_string_lossy(),
            "mode": "permanent",
            "reason": "old build artifact"
        }]
    })
    .to_string();
    let sse_body = format!(
        ": ruum-stage {{\"stage\":\"queued\"}}\n\n\
         : ruum-stage {{\"stage\":\"connecting\"}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"reasoning_content\":\"checking\"}}}}]}}\n\n\
         : ruum-stage {{\"stage\":\"generating\"}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{}}},\"finish_reason\":\"stop\"}}]}}\n\n\
         data: [DONE]\n\n",
        serde_json::to_string(&proposal_json).unwrap(),
    );

    let mut srv = spawn_cloud_stub(vec![
        (200, vec![], ent_ok),
        (200, vec![], models_ok),
        (200, vec![("Content-Type", "text/event-stream")], sse_body),
    ]);
    let (base_ctx, _db) = seed_registered_cloud_ctx(temp.path(), &srv.base_url);
    let stage_slot = Arc::new(AtomicU8::new(0));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_cb = Arc::clone(&observed);
    let ctx = base_ctx
        .with_locale(Locale::En)
        .with_stage_slot(Arc::clone(&stage_slot))
        .with_on_stage(Arc::new(move |s| {
            observed_cb.lock().unwrap().push(s);
        }));
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    let prop = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_002_200,
        Some(&tree),
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("1-turn snapshot analysis should succeed");
    srv.stop();

    assert_eq!(prop.summary, "Snapshot 1-turn cleanup");
    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, crate::removal::normalize(&safe_dir));

    let reqs = srv.recorded();
    let comp = reqs
        .iter()
        .find(|r| r.path == "/v1/chat/completions")
        .expect("completions request recorded");
    assert_eq!(comp.header("x-ruum-task"), Some("tree_analysis"));
    assert!(comp.body.get("tools").is_none());
    assert_eq!(comp.body["stream"], serde_json::json!(true));
    let user_prompt = comp.body["messages"][0]["content"].as_str().unwrap();
    assert!(user_prompt.contains(&*safe_dir.to_string_lossy()));
    assert!(!user_prompt.contains(&*docker_dir.to_string_lossy()));
    assert!(!user_prompt.contains(&*link_file.to_string_lossy()));

    assert_eq!(
        AiProgressStage::from_raw(stage_slot.load(Ordering::Acquire)),
        Some(AiProgressStage::Generating)
    );
    let hist = observed.lock().unwrap().clone();
    assert!(hist.contains(&AiProgressStage::Queued));
    assert!(hist.contains(&AiProgressStage::Connecting));
    assert!(hist.contains(&AiProgressStage::Thinking));
    assert!(hist.contains(&AiProgressStage::Generating));
}

#[test]
fn parse_and_validate_proposal_with_tree_reuses_tree_bytes_and_guards_before_scan()
 {
    let temp_home = tempfile::tempdir().unwrap();
    let home_path = crate::removal::normalize(temp_home.path());
    let cached_dir = home_path.join("proj").join("target");
    let uncached_dir = home_path.join("extra_cache");
    fs::create_dir_all(&cached_dir).unwrap();
    fs::create_dir_all(&uncached_dir).unwrap();
    fs::write(cached_dir.join("small.o"), vec![b'a'; 4096]).unwrap();
    fs::write(uncached_dir.join("blob.bin"), vec![b'b'; 32 * 1024]).unwrap();

    let outside = tempfile::tempdir().unwrap();
    let outside_dir = crate::removal::normalize(outside.path());
    fs::write(outside_dir.join("nope.bin"), vec![b'c'; 16 * 1024]).unwrap();

    let thirty_gib: u64 = 30 * 1024 * 1024 * 1024;
    let mut tree = make_tree_dir(
        "home",
        vec![make_tree_dir(
            "proj",
            vec![make_tree_dir(
                "target",
                vec![Node::entry("small.o", NodeKind::File, thirty_gib)],
            )],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);

    let expected_uncached =
        crate::scan::scan(&uncached_dir, crate::scan::ScanOptions::default())
            .unwrap()
            .bytes;
    assert!(expected_uncached >= 32 * 1024);

    let raw = serde_json::json!({
        "summary": "Clean build & cache",
        "items": [
            {
                "path": cached_dir.to_string_lossy(),
                "mode": "trash",
                "reason": "cached in tree"
            },
            {
                "path": uncached_dir.to_string_lossy(),
                "mode": "trash",
                "reason": "uncached dir"
            },
            {
                "path": home_path.to_string_lossy(),
                "mode": "permanent",
                "reason": "blocked root"
            },
            {
                "path": outside_dir.to_string_lossy(),
                "mode": "permanent",
                "reason": "blocked outside root"
            }
        ]
    })
    .to_string();

    let proposal = parse_and_validate_proposal_with_tree(
        &raw,
        &home_path,
        Some(&home_path),
        Some(&tree),
        &DockerProbeStatus::NotInstalled,
        Locale::En,
        1_700_000_000,
        crate::removal::is_trash_target,
    )
    .expect("proposal validates");

    assert_eq!(proposal.items.len(), 2);
    let cached_item = proposal
        .items
        .iter()
        .find(|i| i.path == cached_dir)
        .expect("cached dir present");
    assert_eq!(
        cached_item.bytes, thirty_gib,
        "must reuse tree bytes without re-walking disk"
    );
    let uncached_item = proposal
        .items
        .iter()
        .find(|i| i.path == uncached_dir)
        .expect("uncached dir present");
    assert_eq!(
        uncached_item.bytes, expected_uncached,
        "uncached surviving dir must be measured via ruum_core::scan"
    );
}

#[test]
fn collect_reclaimable_candidates_surfaces_large_files_in_downloads_alongside_many_build_dirs_and_prunes_sensitive()
 {
    let temp_home = tempfile::tempdir().unwrap();
    let home_path = crate::removal::normalize(temp_home.path());

    let mib: u64 = 1024 * 1024;
    let mut children = Vec::new();
    for idx in 0..12 {
        children.push(make_tree_dir(
            &format!("repo_{idx}"),
            vec![
                Node::entry("Cargo.toml", NodeKind::File, 512),
                make_tree_dir(
                    "target",
                    vec![Node::entry(
                        "lib.rlib",
                        NodeKind::File,
                        (80 + idx as u64) * mib,
                    )],
                ),
            ],
        ));
    }
    children.push(make_tree_dir(
        "Downloads",
        vec![Node::entry("ubuntu.iso", NodeKind::File, 250 * mib)],
    ));
    children.push(make_tree_dir(
        ".ssh",
        vec![Node::entry(
            "huge_key_backup.tar",
            NodeKind::File,
            300 * mib,
        )],
    ));
    children.push(make_tree_dir(
        "Dropbox",
        vec![Node::entry("synced_movie.mkv", NodeKind::File, 400 * mib)],
    ));
    children.push(make_tree_dir(
        "Library",
        vec![
            make_tree_dir(
                "Caches",
                vec![
                    make_tree_dir(
                        "com.apple.Safari",
                        vec![Node::entry(
                            "cache.db",
                            NodeKind::File,
                            350 * mib,
                        )],
                    ),
                    make_tree_dir(
                        "MyThirdPartyApp",
                        vec![Node::entry(
                            "dump.log",
                            NodeKind::File,
                            180 * mib,
                        )],
                    ),
                ],
            ),
            make_tree_dir(
                "Application Support",
                vec![Node::entry("state.db", NodeKind::File, 500 * mib)],
            ),
        ],
    ));

    let mut tree = make_tree_dir("home", children);
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    let cands = collect_reclaimable_candidates_with_home(
        &home_path,
        Some(&home_path),
        Some(&tree),
        1_700_000_000,
    );

    let iso_path = home_path.join("Downloads").join("ubuntu.iso");
    let iso = cands
        .iter()
        .find(|c| c.path == iso_path)
        .expect("Downloads/ubuntu.iso must surface alongside 12 build dirs");
    assert!(!iso.is_dir);
    assert_eq!(iso.bytes, 250 * mib);
    assert_eq!(iso.finding, "Large file");

    let allowed_log = home_path
        .join("Library")
        .join("Caches")
        .join("MyThirdPartyApp")
        .join("dump.log");
    assert!(
        cands.iter().any(|c| c.path == allowed_log),
        "non-Apple file inside Library/Caches should not be suppressed"
    );

    assert!(
        !cands
            .iter()
            .any(|c| c.path.to_string_lossy().contains(".ssh"))
    );
    assert!(
        !cands
            .iter()
            .any(|c| c.path.to_string_lossy().contains("Dropbox"))
    );
    assert!(
        !cands
            .iter()
            .any(|c| c.path.to_string_lossy().contains("com.apple.Safari"))
    );
    assert!(
        !cands
            .iter()
            .any(|c| c.path.to_string_lossy().contains("Application Support"))
    );
}

#[test]
fn home_aligned_tree_prompt_renders_category_overview_umbrella_subentries_project_activity_and_large_files()
 {
    let now_secs = 1_700_000_000_u64;
    let now_i64 = i64::try_from(now_secs).unwrap();
    let mib = 1024 * 1024;
    let gib = 1024 * mib;

    let mut active_src_file = Node::entry("main.rs", NodeKind::File, 4096);
    active_src_file.modified = now_i64 - 600;
    let mut active_manifest = Node::entry("Cargo.toml", NodeKind::File, 512);
    active_manifest.modified = now_i64 - 10 * DAY_SECS;
    let mut active_target_file =
        Node::entry("app.rlib", NodeKind::File, 8 * gib);
    active_target_file.modified = now_i64 - 20 * DAY_SECS;
    let mut active_target = make_tree_dir("target", vec![active_target_file]);
    active_target.modified = now_i64 - 20 * DAY_SECS;
    let mut active_src = make_tree_dir("src", vec![active_src_file]);
    active_src.modified = now_i64 - 600;
    let active_proj =
        make_tree_dir("Ruum", vec![active_manifest, active_src, active_target]);

    let mut idle_src_file = Node::entry("lib.rs", NodeKind::File, 4096);
    idle_src_file.modified = now_i64 - 40 * DAY_SECS;
    let mut idle_manifest = Node::entry("Cargo.toml", NodeKind::File, 512);
    idle_manifest.modified = now_i64 - 40 * DAY_SECS;
    let mut idle_target_file =
        Node::entry("lib.rlib", NodeKind::File, 30 * gib);
    idle_target_file.modified = now_i64 - 40 * DAY_SECS;
    let mut idle_target = make_tree_dir("target", vec![idle_target_file]);
    idle_target.modified = now_i64 - 40 * DAY_SECS;
    let idle_src = make_tree_dir("src", vec![idle_src_file]);
    let idle_proj =
        make_tree_dir("Routeyard", vec![idle_manifest, idle_src, idle_target]);

    let projects = make_tree_dir("Projects", vec![active_proj, idle_proj]);

    let mut brew_pkg =
        Node::entry("rust.bottle.tar.gz", NodeKind::File, 4 * gib);
    brew_pkg.modified = now_i64 - 15 * DAY_SECS;
    let mut brew_cache = make_tree_dir("Homebrew", vec![brew_pkg]);
    brew_cache.modified = now_i64 - 15 * DAY_SECS;
    let safari_cache = make_tree_dir(
        "com.apple.Safari",
        vec![Node::entry("Cache.db", NodeKind::File, 2 * gib)],
    );
    let caches_dir = make_tree_dir("Caches", vec![brew_cache, safari_cache]);
    let library_dir = make_tree_dir("Library", vec![caches_dir]);

    let media_dir = make_tree_dir(
        "Movies",
        vec![Node::entry("demo.mkv", NodeKind::File, 50 * gib)],
    );
    let downloads_dir = make_tree_dir(
        "Downloads",
        vec![
            Node::entry("Installer.dmg", NodeKind::File, 600 * mib),
            make_tree_dir(
                "unpacked-sdk",
                vec![Node::entry("sdk.bin", NodeKind::File, 400 * mib)],
            ),
        ],
    );

    let mut tree = make_tree_dir(
        "alice",
        vec![projects, library_dir, media_dir, downloads_dir],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    let root = Path::new("/Users/alice");
    let candidates = collect_tree_candidates_for_os(
        root,
        Some(root),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::MacOs,
    );
    let prompt_ctx = PromptContext {
        target_os: TrashOs::MacOs,
        target_root: root,
        user_home: Some(root),
        volume_space: Some(SpaceInfo {
            total: 200 * gib,
            free: 60 * gib,
            available: 60 * gib,
        }),
        locale: Locale::Zh,
        now_secs,
    };
    let (instruction, user_prompt) = build_tree_analysis_prompt_parts(
        &prompt_ctx,
        PromptToolMode::SnapshotOnly,
        &candidates,
        Some(&tree),
    );

    assert!(instruction.contains("COMFORTABLE >20% free"));
    assert!(instruction.contains("FOUR-TIER DECISION RUBRIC"));
    assert!(
        user_prompt.contains("TREEMAP & VOLUME OVERVIEW"),
        "overview missing:\n{user_prompt}"
    );
    assert!(user_prompt.contains("Hatched Reclaimable Total"));
    assert!(user_prompt.contains("Explore \"Worth a Look\" Sidebar Total"));
    assert!(user_prompt.contains("Category Breakdown (Explore legend)"));
    assert!(user_prompt.contains("Media:"));
    assert!(user_prompt.contains("Code:"));
    assert!(user_prompt.contains("Cache:"));
    assert!(user_prompt.contains("Top Root Entries"));

    assert!(
        user_prompt.contains("Library/Caches [UMBRELLA — DO NOT SELECT WHOLE")
            || user_prompt.contains("Library/Caches")
    );
    assert!(
        user_prompt.contains("/Users/alice/Library/Caches/Homebrew"),
        "safe umbrella sub-entry missing:\n{user_prompt}"
    );
    assert!(
        !user_prompt.contains("com.apple.Safari"),
        "system Apple cache sub-entry must be pruned:\n{user_prompt}"
    );
    assert!(
        user_prompt.contains("/Users/alice/Projects/Ruum/target"),
        "active target candidate missing"
    );
    assert!(
        user_prompt.contains("project_active_modified: <1h ago"),
        "active project source mtime missing:\n{user_prompt}"
    );
    assert!(
        !user_prompt.contains("Cargo.toml"),
        "tiny source manifest must not appear as a large file:\n{user_prompt}"
    );
    assert!(
        user_prompt.contains("project_active_modified: 40d ago"),
        "idle project source mtime missing:\n{user_prompt}"
    );
    assert!(user_prompt.contains("STANDALONE LARGE FILES"));
    assert!(user_prompt.contains("/Users/alice/Downloads/Installer.dmg"));
    // Fix #2: Personal Movies/media files must NOT pollute STANDALONE LARGE FILES.
    assert!(
        !user_prompt.contains("demo.mkv"),
        "personal Movies/*.mkv must be pruned from STANDALONE LARGE FILES:\n{user_prompt}"
    );
    // Fix #3: Downloads with unpacked subdir surfaces as umbrella with `->` sub-entries.
    assert!(
        user_prompt
            .contains("Downloads umbrella [UMBRELLA — DO NOT SELECT WHOLE"),
        "Downloads with unpacked dir should surface as umbrella:\n{user_prompt}"
    );
    assert!(
        user_prompt.contains("Unpacked download dir")
            && user_prompt.contains("/Users/alice/Downloads/unpacked-sdk"),
        "Downloads unpacked subdir sub-entry missing:\n{user_prompt}"
    );
}

#[test]
fn prompt_prunes_personal_folders_keeps_disposable_installers_and_preserves_dir_budget()
 {
    let mib = 1024 * 1024;
    let mut children = Vec::new();
    for idx in 0..18 {
        children.push(make_tree_dir(
            &format!("repo_{idx}"),
            vec![make_tree_dir(
                "target",
                vec![Node::entry(
                    "out.rlib",
                    NodeKind::File,
                    (70 + idx as u64) * mib,
                )],
            )],
        ));
    }
    children.push(make_tree_dir(
        "Documents",
        vec![Node::entry("personal_video.mp4", NodeKind::File, 900 * mib)],
    ));
    children.push(make_tree_dir(
        "Desktop",
        vec![Node::entry("raw_photos.psd", NodeKind::File, 800 * mib)],
    ));
    children.push(make_tree_dir(
        "Pictures",
        vec![Node::entry("album.heic", NodeKind::File, 700 * mib)],
    ));
    children.push(make_tree_dir(
        "Downloads",
        vec![
            Node::entry("setup.dmg", NodeKind::File, 300 * mib),
            Node::entry("vacation.mov", NodeKind::File, 500 * mib),
        ],
    ));

    let mut tree = make_tree_dir("alice", children);
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    let root = Path::new("/Users/alice");
    let cands = collect_reclaimable_candidates_with_home(
        root,
        Some(root),
        Some(&tree),
        1_700_000_000,
    );
    let dir_count = cands.iter().filter(|c| c.is_dir).count();
    assert!(
        dir_count >= 16,
        "file candidates must not subtract from directory candidate budget (dir_count={dir_count})"
    );
    assert!(cands.iter().any(|c| c.path.ends_with("setup.dmg")));
    assert!(!cands.iter().any(|c| c.path.ends_with("personal_video.mp4")));
    assert!(!cands.iter().any(|c| c.path.ends_with("raw_photos.psd")));
    assert!(!cands.iter().any(|c| c.path.ends_with("album.heic")));
    assert!(!cands.iter().any(|c| c.path.ends_with("vacation.mov")));
}

#[test]
fn ruum_cloud_local_dir_without_existing_tree_scans_once_and_runs_one_turn_tree_analysis()
 {
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("project").join("target");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("artifact.bin"), vec![1_u8; 4096]).unwrap();

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": true,
            "source": "alipay",
            "decision": "ALLOW",
            "trialRemaining": 0,
            "validUntilSecs": exp + 86400,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent-fix4"
    })
    .to_string();
    let models_ok = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod-fix4",
        "data": [{
            "id": "ruum-pro",
            "display_name": "Ruum Pro",
            "tier": "paid",
            "available": true
        }]
    })
    .to_string();
    let chat_ok = serde_json::json!({
        "id": "chatcmpl-fix4",
        "object": "chat.completion",
        "model": "ruum-pro",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "summary": "Auto-scanned tree cleanup",
                    "items": [{
                        "path": cache_dir.to_string_lossy(),
                        "mode": "permanent",
                        "reason": "build artifact"
                    }]
                }).to_string()
            },
            "finish_reason": "stop"
        }]
    })
    .to_string();

    let mut srv = spawn_cloud_stub(vec![
        (200, vec![], ent_ok),
        (200, vec![], models_ok),
        (200, vec![], chat_ok),
    ]);
    let (ctx, _db) = seed_registered_cloud_ctx(temp.path(), &srv.base_url);
    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    let prop = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_004_000,
        None,
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("cloud local dir without existing_tree should scan once and run tree_analysis");
    srv.stop();

    assert_eq!(prop.summary, "Auto-scanned tree cleanup");
    assert_eq!(prop.items.len(), 1);
    let comp = srv
        .recorded()
        .into_iter()
        .find(|r| r.path == "/v1/chat/completions")
        .expect("completions recorded");
    assert_eq!(
        comp.header("x-ruum-task"),
        Some("tree_analysis"),
        "resolved local tree must route to 1-turn tree_analysis without tools"
    );
    assert!(comp.body.get("tools").is_none());
}

#[test]
fn multiline_failing_json_reports_cause_and_flattened_snippet_within_160_chars()
{
    let temp = tempfile::tempdir().unwrap();
    let bad_multiline = "{\n  \"summary\": \"Clean cache\",\n  \"items\": [\n    {\"path\": \"/tmp/a\", \"mode\": bad_token}\n  ]\n}";
    let err = parse_and_validate_proposal(bad_multiline, temp.path(), 100)
        .unwrap_err();
    assert!(
        err.contains("line 4"),
        "expected line number in diagnostic error: {err}"
    );
    assert!(
        !err.trim_end().ends_with(": {"),
        "must not truncate multiline JSON to `{{`: {err}"
    );
    assert!(
        err.contains("bad_token"),
        "flattened error-centered snippet should show failing token: {err}"
    );

    let summary =
        crate::i18n::format_ai_failure_summary(&err, crate::i18n::Locale::En);
    assert!(
        summary.chars().count() <= crate::i18n::MAX_AI_FAILURE_SUMMARY_CHARS,
        "summary exceeded 160 chars: {summary}"
    );
    assert!(
        summary.contains("line 4"),
        "160-char summary must keep cause: {summary}"
    );

    // Unclosed multiline JSON with no closing `}` reports real EOF line/col.
    let truncated = "Here is the plan:\n```json\n{\n  \"summary\": \"Clean\",\n  \"items\": [\n    {\"path\": \"/tmp/a\", \"mode\": \"trash\"";
    let eof_err =
        parse_and_validate_proposal(truncated, temp.path(), 100).unwrap_err();
    assert!(
        eof_err.contains("EOF") || eof_err.contains("truncated"),
        "unclosed JSON must report EOF/truncation: {eof_err}"
    );
    assert!(
        eof_err.contains("line 4"),
        "unclosed JSON must report real EOF line: {eof_err}"
    );
    assert!(
        eof_err.contains("/tmp/a"),
        "unclosed JSON snippet must show tail near EOF: {eof_err}"
    );
}

#[test]
fn windows_prompt_context_includes_json_path_escaping_rules_and_example() {
    let ctx = PromptContext {
        target_os: TrashOs::Windows,
        target_root: Path::new(r"C:\Users\tester"),
        user_home: Some(Path::new(r"C:\Users\tester")),
        volume_space: None,
        locale: crate::i18n::Locale::En,
        now_secs: 1_700_000_000,
    };
    let (_instr, user_prompt) =
        build_v2_prompt_parts(&ctx, PromptToolMode::SnapshotOnly, "", "");
    assert!(
        user_prompt.contains(r"C:\\Users\\"),
        "Windows prompt should show escaped Windows path example: {user_prompt}"
    );
    assert!(
        user_prompt.contains(r"\\") && user_prompt.contains('/'),
        "Windows prompt should explain backslash escaping or forward slashes: {user_prompt}"
    );
    assert!(
        !user_prompt.contains("\"/exact/path/under/scanned/root\""),
        "Windows prompt should not show Unix example path: {user_prompt}"
    );
}

#[test]
fn fallback_repair_handles_unescaped_windows_paths_without_corrupting_escapes()
{
    let mut tree = make_tree_dir(
        "C:",
        vec![make_tree_dir(
            "Users",
            vec![make_tree_dir(
                "纾宜",
                vec![
                    make_tree_dir(
                        "AppData",
                        vec![make_tree_dir(
                            "Local",
                            vec![make_tree_dir(
                                "temp",
                                vec![make_tree_dir(
                                    "node_modules",
                                    vec![make_tree_dir(
                                        "build",
                                        vec![make_tree_dir(
                                            "report",
                                            vec![make_tree_dir(
                                                "files",
                                                vec![Node::entry(
                                                    "a.bin",
                                                    NodeKind::File,
                                                    10 << 20,
                                                )],
                                            )],
                                        )],
                                    )],
                                )],
                            )],
                        )],
                    ),
                    make_tree_dir(
                        "CacheDir",
                        vec![Node::entry("b.bin", NodeKind::File, 5 << 20)],
                    ),
                ],
            )],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    // Raw AI output with unescaped `\U`, `\A`, `\L`, `\t`, `\n`, `\b`, `\r`, `\f`,
    // trailing `\` on a Windows path, and valid `\n` + `\"` in summary/reason.
    let raw = r#"Sure, here is the cleanup proposal:
{
  "summary": "Line 1\nLine 2 \"quoted\" for C:\Users\纾宜",
  "items": [
    {
      "path": "C:\Users\纾宜\AppData\Local\temp\node_modules\build\report\files",
      "mode": "permanent",
      "reason": "Old build\ncache in \"temp\" dir"
    },
    {
      "path": "C:\Users\纾宜\CacheDir\",
      "mode": "trash",
      "reason": "Trailing backslash \"folder\""
    }
  ]
}
Done (note: ignore trailing brace })."#;

    let prop = validate_proposal_against_tree(
        raw,
        Path::new(r"C:\"),
        Some(Path::new(r"C:\Users\纾宜")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Windows,
        1_700_000_000,
    )
    .expect("fallback repair should parse unescaped Windows paths");

    assert_eq!(
        prop.summary,
        "Line 1\nLine 2 \"quoted\" for C:\\Users\\纾宜"
    );
    assert_eq!(prop.items.len(), 2);
    assert_eq!(
        prop.items[0].path,
        PathBuf::from(
            r"C:\Users\纾宜\AppData\Local\temp\node_modules\build\report\files"
        )
    );
    assert_eq!(
        prop.items[0].reason.as_deref(),
        Some("Old build\ncache in \"temp\" dir")
    );
    assert_eq!(prop.items[1].path, PathBuf::from(r"C:\Users\纾宜\CacheDir"));
    assert_eq!(
        prop.items[1].reason.as_deref(),
        Some("Trailing backslash \"folder\"")
    );
}

#[test]
fn proposal_parser_handles_null_arrays_partial_bad_items_all_bad_items_and_trailing_commas()
 {
    let mut tree = make_tree_dir(
        "home",
        vec![make_tree_dir(
            "cache,old",
            vec![Node::entry("x.bin", NodeKind::File, 8 << 20)],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    // 1. `"items": null` and `"docker_targets": null` -> empty vecs.
    let null_arrays = r#"{"summary": "Nothing to clean", "items": null, "docker_targets": null}"#;
    let p_null = validate_proposal_against_tree(
        null_arrays,
        Path::new("/home"),
        Some(Path::new("/home")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
        100,
    )
    .expect("null items and docker_targets should parse as empty");
    assert!(p_null.items.is_empty());
    assert!(p_null.docker_targets.is_empty());

    // 2. Single malformed item skipped when valid item exists + trailing commas
    //    stripped while commas inside strings stay intact.
    let partial_and_commas = r#"{
      "summary": "Keep, commas, inside",
      "items": [
        {"mode": "trash", "reason": "missing path"},
        {"path": "/home/cache,old", "mode": "permanent", "reason": "a, b",},
      ],
      "docker_targets": null,
    }"#;
    let p_partial = validate_proposal_against_tree(
        partial_and_commas,
        Path::new("/home"),
        Some(Path::new("/home")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
        100,
    )
    .expect("one bad item + trailing commas should still yield valid item");
    assert_eq!(p_partial.summary, "Keep, commas, inside");
    assert_eq!(p_partial.items.len(), 1);
    assert_eq!(p_partial.items[0].path, PathBuf::from("/home/cache,old"));
    assert_eq!(p_partial.items[0].reason.as_deref(), Some("a, b"));

    // 3. Non-empty `items` where ALL items fail MUST return an error.
    let all_bad = r#"{
      "summary": "Broken items",
      "items": [
        {"mode": "trash", "reason": "missing path"},
        "not even an object"
      ]
    }"#;
    let err = validate_proposal_against_tree(
        all_bad,
        Path::new("/home"),
        Some(Path::new("/home")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
        100,
    )
    .unwrap_err();
    assert!(
        err.contains("invalid proposal items"),
        "all-malformed non-empty items must error, got: {err}"
    );
}

fn openai_sse_body_with_finish(
    content: Option<&str>,
    finish_reason: &str,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if let Some(text) = content {
        let chunk = serde_json::json!({
            "id": "chatcmpl-fr",
            "object": "chat.completion.chunk",
            "model": "test-model",
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": text },
                "finish_reason": null
            }]
        });
        let _ = write!(out, "data: {chunk}\n\n");
    }
    let done = serde_json::json!({
        "id": "chatcmpl-fr",
        "object": "chat.completion.chunk",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason
        }]
    });
    let _ = write!(out, "data: {done}\n\ndata: [DONE]\n\n");
    out
}

fn anthropic_sse_body_with_stop(text: &str, stop_reason: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let start = serde_json::json!({
        "type": "message_start",
        "message": {
            "id": "msg_fr",
            "type": "message",
            "role": "assistant",
            "model": "claude-mock",
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": { "input_tokens": 10, "output_tokens": 0 }
        }
    });
    let bs = serde_json::json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": { "type": "text", "text": "" }
    });
    let bd = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "text_delta", "text": text }
    });
    let be = serde_json::json!({ "type": "content_block_stop", "index": 0 });
    let md = serde_json::json!({
        "type": "message_delta",
        "delta": { "stop_reason": stop_reason, "stop_sequence": null },
        "usage": { "output_tokens": 5 }
    });
    let _ = write!(
        out,
        "event: message_start\ndata: {start}\n\n\
         event: content_block_start\ndata: {bs}\n\n\
         event: content_block_delta\ndata: {bd}\n\n\
         event: content_block_stop\ndata: {be}\n\n\
         event: message_delta\ndata: {md}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    );
    out
}

#[test]
fn direct_api_local_analysis_with_existing_tree_uses_snapshot_only_and_zero_tools()
 {
    use crate::watchdog_config::ApiProtocol;
    use std::net::TcpListener;

    let dir = tempfile::tempdir().unwrap();
    let home = crate::removal::normalize(dir.path());
    let cache_dir = home.join(".cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("blob.bin"), vec![7_u8; 4096]).unwrap();

    let mut tree = make_tree_dir(
        "home",
        vec![make_tree_dir(
            ".cache",
            vec![Node::entry("blob.bin", NodeKind::File, 128 << 20)],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    let cache_str = cache_dir.display().to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = std::thread::spawn(move || {
        let (mut s1, _) = listener.accept().unwrap();
        let (_h1, b1) = read_mock_http_request(&mut s1);
        let req1: serde_json::Value = serde_json::from_str(&b1).unwrap();
        assert!(
            req1.get("tools")
                .and_then(|t| t.as_array())
                .is_none_or(Vec::is_empty),
            "DirectApi with existing_tree must attach 0 tools: {b1}"
        );
        assert!(
            b1.contains("Snapshot-only mode (0 tools)"),
            "DirectApi with existing_tree must use SnapshotOnly prompt mode: {b1}"
        );
        let final_json = serde_json::json!({
            "summary": "Snapshot cleanup",
            "items": [{
                "path": cache_str,
                "mode": "trash",
                "reason": "cache dir"
            }]
        })
        .to_string();
        let body = openai_sse_body(Some(&final_json), None);
        write_mock_http_response(&mut s1, "200 OK", "text/event-stream", &body);
    });

    let cfg = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::OpenAi,
        api_base_url: format!("http://{addr}/v1"),
        model: Some("gpt-mock".to_owned()),
        ..AiConfig::default()
    };
    let ctx = AiExecutionContext::default().with_api_key("test-api-key");
    let prop = run_analysis_with_tree_for_config_with_context(
        &cfg,
        &home,
        Path::new("/bin/ruum"),
        1_700_000_888,
        Some(&tree),
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("DirectApi with existing_tree should succeed in 1 turn");

    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].bytes, 128 << 20);
    server.join().unwrap();
}

#[test]
fn direct_api_max_tokens_reports_truncation_on_invalid_json_but_allows_complete_json()
 {
    use crate::watchdog_config::ApiProtocol;
    use std::net::TcpListener;

    let dir = tempfile::tempdir().unwrap();
    let home = crate::removal::normalize(dir.path());
    let cache_dir = home.join(".cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(cache_dir.join("blob.bin"), vec![1_u8; 4096]).unwrap();

    let mut tree = make_tree_dir(
        "home",
        vec![make_tree_dir(
            ".cache",
            vec![Node::entry("blob.bin", NodeKind::File, 32 << 20)],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    // 1. DirectApi run_analysis_with_tree: length + truncated JSON -> explicit truncation error.
    let listener1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr1 = listener1.local_addr().unwrap();
    let srv1 = std::thread::spawn(move || {
        let (mut s, _) = listener1.accept().unwrap();
        let _ = read_mock_http_request(&mut s);
        let body = openai_sse_body_with_finish(
            Some(
                "{\n  \"summary\": \"Clean\",\n  \"items\": [{\"path\": \"/tmp/x\"",
            ),
            "length",
        );
        write_mock_http_response(&mut s, "200 OK", "text/event-stream", &body);
    });
    let cfg1 = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::OpenAi,
        api_base_url: format!("http://{addr1}/v1"),
        model: Some("gpt-mock".to_owned()),
        ..AiConfig::default()
    };
    let ctx = AiExecutionContext::default().with_api_key("test-api-key");
    let err1 = run_analysis_with_tree_for_config_with_context(
        &cfg1,
        &home,
        Path::new("/bin/ruum"),
        1_700_000_000,
        Some(&tree),
        &MockCommandRunner::default(),
        &ctx,
    )
    .unwrap_err();
    srv1.join().unwrap();
    assert!(
        err1.contains("truncated (max_tokens)"),
        "expected max_tokens truncation error: {err1}"
    );
    let summary1 =
        crate::i18n::format_ai_failure_summary(&err1, crate::i18n::Locale::En);
    assert!(summary1.contains("truncated (max_tokens)"));
    assert!(
        summary1.chars().count() <= crate::i18n::MAX_AI_FAILURE_SUMMARY_CHARS
    );

    // 2. DirectApi run_analysis_with_tree: length + COMPLETE valid JSON -> must succeed.
    let cache_str = cache_dir.display().to_string();
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv2 = std::thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        let _ = read_mock_http_request(&mut s);
        let valid = serde_json::json!({
            "summary": "Complete despite max_tokens",
            "items": [{
                "path": cache_str,
                "mode": "trash",
                "reason": "cache"
            }]
        })
        .to_string();
        let body = openai_sse_body_with_finish(Some(&valid), "length");
        write_mock_http_response(&mut s, "200 OK", "text/event-stream", &body);
    });
    let cfg2 = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::OpenAi,
        api_base_url: format!("http://{addr2}/v1"),
        model: Some("gpt-mock".to_owned()),
        ..AiConfig::default()
    };
    let ok2 = run_analysis_with_tree_for_config_with_context(
        &cfg2,
        &home,
        Path::new("/bin/ruum"),
        1_700_000_000,
        Some(&tree),
        &MockCommandRunner::default(),
        &ctx,
    )
    .expect("complete valid JSON with finish_reason=length must not fail");
    srv2.join().unwrap();
    assert_eq!(ok2.items.len(), 1);

    // 3. DirectApi run_tree_analysis (Anthropic stop_reason = max_tokens) + truncated JSON.
    let listener3 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr3 = listener3.local_addr().unwrap();
    let srv3 = std::thread::spawn(move || {
        let (mut s, _) = listener3.accept().unwrap();
        let _ = read_mock_http_request(&mut s);
        let body = anthropic_sse_body_with_stop(
            "{\n  \"summary\": \"Remote\",\n  \"items\": [{\"path\": \"/home/.cache\"",
            "max_tokens",
        );
        write_mock_http_response(&mut s, "200 OK", "text/event-stream", &body);
    });
    let cfg3 = AiConfig {
        provider: AiCliProvider::Api,
        api_protocol: ApiProtocol::Anthropic,
        api_base_url: format!("http://{addr3}/anthropic/v1"),
        model: Some("claude-mock".to_owned()),
        ..AiConfig::default()
    };
    let err3 = run_tree_analysis_for_config_with_context(
        &cfg3,
        Path::new("/home"),
        Some(Path::new("/home")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
        1_700_000_000,
        &MockCommandRunner::default(),
        &ctx,
    )
    .unwrap_err();
    srv3.join().unwrap();
    assert!(
        err3.contains("truncated (max_tokens)"),
        "expected Anthropic max_tokens truncation error in run_tree_analysis: {err3}"
    );
}

#[test]
fn ruum_cloud_max_tokens_reports_truncation_in_both_local_and_tree_analysis() {
    let temp = tempfile::tempdir().unwrap();
    let target = temp.path().join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("a.o"), b"12345").unwrap();

    let mut tree = make_tree_dir(
        "home",
        vec![make_tree_dir(
            "target",
            vec![Node::entry("a.o", NodeKind::File, 16 << 20)],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 900;
    let ent_ok = serde_json::json!({
        "code": "OK",
        "message": "success",
        "data": {
            "subjectId": "sub_test",
            "deviceId": "dev_test",
            "isPaid": true,
            "source": "alipay",
            "decision": "ALLOW",
            "trialRemaining": 0,
            "validUntilSecs": exp + 86400,
            "fupZone": "green",
            "syncedAtSecs": exp - 10
        },
        "traceId": "tr-ent-mt"
    })
    .to_string();
    let models_ok = serde_json::json!({
        "object": "list",
        "traceId": "tr-mod-mt",
        "data": [{
            "id": "ruum-pro",
            "display_name": "Ruum Pro",
            "tier": "paid",
            "available": true
        }]
    })
    .to_string();
    let chat_truncated = serde_json::json!({
        "id": "chatcmpl-mt-1",
        "object": "chat.completion",
        "model": "ruum-pro",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "{\n  \"summary\": \"Cut off\",\n  \"items\": [{\"path\": \"/home/target\""
            },
            "finish_reason": "length"
        }]
    })
    .to_string();
    let chat_complete_at_length = serde_json::json!({
        "id": "chatcmpl-mt-2",
        "object": "chat.completion",
        "model": "ruum-pro",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "{\"summary\":\"Complete\",\"items\":[{\"path\":\"/home/target\",\"mode\":\"permanent\",\"reason\":\"build\"}]}"
            },
            "finish_reason": "length"
        }]
    })
    .to_string();

    let cfg = AiConfig {
        setup_completed: true,
        provider: AiCliProvider::RuumCloud,
        ..AiConfig::default()
    };

    // 1. RuumCloud run_analysis_with_tree truncated.
    let mut srv1 = spawn_cloud_stub(vec![
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (200, vec![], chat_truncated.clone()),
    ]);
    let (ctx1, _db1) = seed_registered_cloud_ctx(temp.path(), &srv1.base_url);
    let err1 = run_analysis_with_tree_for_config_with_context(
        &cfg,
        temp.path(),
        Path::new("/bin/ruum"),
        1_700_005_000,
        Some(&tree),
        &MockCommandRunner::default(),
        &ctx1,
    )
    .unwrap_err();
    srv1.stop();
    assert!(
        err1.contains("truncated (max_tokens)"),
        "RuumCloud run_analysis_with_tree must report max_tokens truncation: {err1}"
    );

    // 2. RuumCloud run_tree_analysis truncated.
    let temp2 = tempfile::tempdir().unwrap();
    let mut srv2 = spawn_cloud_stub(vec![
        (200, vec![], ent_ok.clone()),
        (200, vec![], models_ok.clone()),
        (200, vec![], chat_truncated),
    ]);
    let (ctx2, _db2) = seed_registered_cloud_ctx(temp2.path(), &srv2.base_url);
    let err2 = run_tree_analysis_for_config_with_context(
        &cfg,
        Path::new("/home"),
        Some(Path::new("/home")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
        1_700_005_000,
        &MockCommandRunner::default(),
        &ctx2,
    )
    .unwrap_err();
    srv2.stop();
    assert!(
        err2.contains("truncated (max_tokens)"),
        "RuumCloud run_tree_analysis must report max_tokens truncation: {err2}"
    );

    // 3. RuumCloud run_tree_analysis complete valid JSON with finish_reason=length succeeds.
    let temp3 = tempfile::tempdir().unwrap();
    let mut srv3 = spawn_cloud_stub(vec![
        (200, vec![], ent_ok),
        (200, vec![], models_ok),
        (200, vec![], chat_complete_at_length),
    ]);
    let (ctx3, _db3) = seed_registered_cloud_ctx(temp3.path(), &srv3.base_url);
    let ok3 = run_tree_analysis_for_config_with_context(
        &cfg,
        Path::new("/home"),
        Some(Path::new("/home")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
        1_700_005_000,
        &MockCommandRunner::default(),
        &ctx3,
    )
    .expect("complete valid JSON with finish_reason=length must succeed");
    srv3.stop();
    assert_eq!(ok3.items.len(), 1);
}

#[test]
fn fallback_repair_preserves_escapes_in_summary_and_reason_starting_with_win_path()
 {
    let mut tree = make_tree_dir(
        "C:",
        vec![make_tree_dir(
            "Users",
            vec![make_tree_dir(
                "alice",
                vec![make_tree_dir(
                    "cache",
                    vec![Node::entry("x.bin", NodeKind::File, 4 << 20)],
                )],
            )],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    // Both `summary` and `reason` start with a Windows path prefix AND contain
    // `\n` plus `\"old\"` (with no space after `\"`). Trigger fallback repair
    // via unescaped Windows path in `items[0].path`.
    let raw = r#"{
  "summary": "C:\Users\alice\nCheck \"old\".",
  "items": [
    {
      "path": "C:\Users\alice\cache",
      "mode": "trash",
      "reason": "C:\Users\alice\cache\nClean \"old\"."
    }
  ]
}"#;

    let prop = validate_proposal_against_tree(
        raw,
        Path::new(r"C:\"),
        Some(Path::new(r"C:\Users\alice")),
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Windows,
        1_700_000_000,
    )
    .expect(
        "summary/reason starting with Windows path must preserve valid escapes",
    );

    assert_eq!(prop.summary, "C:\\Users\\alice\nCheck \"old\".");
    assert_eq!(prop.items.len(), 1);
    assert_eq!(prop.items[0].path, PathBuf::from(r"C:\Users\alice\cache"));
    assert_eq!(
        prop.items[0].reason.as_deref(),
        Some("C:\\Users\\alice\\cache\nClean \"old\".")
    );
}

#[test]
fn fenced_pseudo_tool_call_reports_missing_proposal_keys_not_trailing_chars() {
    let temp = tempfile::tempdir().unwrap();
    let fenced = "```json\n{\"name\":\"inspect_subtree\",\"arguments\":{\"path\":\"C:\\\\Users\\\\foo\"}}\n```";
    let err =
        parse_and_validate_proposal(fenced, temp.path(), 100).unwrap_err();
    assert!(
        err.contains("missing proposal keys"),
        "fenced non-proposal JSON must report missing_proposal_keys, got: {err}"
    );
    assert!(
        !err.contains("trailing characters"),
        "Pass 3 must not overwrite missing_proposal_keys with trailing characters: {err}"
    );
}

#[test]
fn pass1_control_char_windows_path_routes_to_pass2_repair() {
    let mut tree = make_tree_dir(
        "D:",
        vec![make_tree_dir(
            "temp",
            vec![make_tree_dir(
                "node_modules",
                vec![make_tree_dir(
                    "build",
                    vec![make_tree_dir(
                        "files",
                        vec![Node::entry("a.bin", NodeKind::File, 8 << 20)],
                    )],
                )],
            )],
        )],
    );
    crate::tree::aggregate(&mut tree, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut tree);

    // Every single backslash here (`\t`, `\n`, `\b`, `\f`) is a valid JSON
    // escape, so strict Pass 1 succeeds with control characters in `path`.
    // Routing control-char paths into Pass 2 must recover the real Windows path.
    let raw = r#"{
  "summary": "Clean temp deps",
  "items": [
    {
      "path": "D:\temp\node_modules\build\files",
      "mode": "permanent",
      "reason": "rebuildable deps"
    }
  ]
}"#;

    let prop = validate_proposal_against_tree(
        raw,
        Path::new(r"D:\"),
        None,
        &tree,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Windows,
        1_700_000_000,
    )
    .expect("control-char Windows path must be repaired in Pass 2");
    assert_eq!(prop.items.len(), 1);
    assert_eq!(
        prop.items[0].path,
        PathBuf::from(r"D:\temp\node_modules\build\files")
    );
}

#[test]
fn pass2_repaired_json_with_all_malformed_items_reports_invalid_proposal_items()
{
    let temp = tempfile::tempdir().unwrap();
    // Trailing comma forces Pass 2 repair; after repair, JSON syntax is valid
    // but all items fail deserialization -> must surface `invalid proposal items`
    // rather than the pre-repair trailing comma syntax error.
    let raw = r#"{
  "summary": "Broken after trailing comma repair",
  "items": [
    {"mode": "trash", "reason": "missing path"},
  ],
}"#;
    let err = parse_and_validate_proposal(raw, temp.path(), 100).unwrap_err();
    assert!(
        err.contains("invalid proposal items"),
        "expected invalid_proposal_items after Pass 2 repair, got: {err}"
    );
}

#[test]
fn worth_a_look_candidates_keep_soft_floor_and_reference_tag_without_mandatory_rule()
 {
    use crate::classify::classify;
    use crate::tree::{Metric, Node, NodeKind, aggregate};

    let now_secs = 1_800_000_000_u64;
    let now_i64 = i64::try_from(now_secs).unwrap();
    let old_mtime = now_i64 - 60 * DAY_SECS;
    let gib = 1024_u64 * 1024 * 1024;

    let mut children = Vec::new();
    // 20 huge generic directories (10-29 GiB each) that would otherwise evict
    // smaller `worth_a_look` findings under a pure byte-rank truncation.
    for i in 0..20_u64 {
        let mut f = Node::entry("blob.bin", NodeKind::File, (10 + i) * gib);
        f.modified = old_mtime;
        let mut d = Node::directory(format!("big_misc_{i:02}"));
        d.modified = old_mtime;
        d.children.push(f);
        children.push(d);
    }
    // 7 `worth_a_look` reclaimable directories (100-700 MiB each).
    for i in 0..7_u64 {
        let mut f =
            Node::entry("cache.dat", NodeKind::File, (100 + i * 100) << 20);
        f.modified = old_mtime;
        let mut cache_dir = Node::directory(".cache");
        cache_dir.modified = old_mtime;
        cache_dir.children.push(f);
        let mut proj = Node::directory(format!("proj_{i:02}"));
        proj.modified = old_mtime;
        proj.children.push(cache_dir);
        children.push(proj);
    }

    let mut root = Node::directory("work");
    root.children = children;
    aggregate(&mut root, Metric::Bytes);
    classify(&mut root);

    let tree_cands = collect_tree_candidates_for_os(
        Path::new("/srv/work"),
        None,
        &root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
    );
    let worth_count = tree_cands
        .items
        .iter()
        .filter(|c| c.is_dir && c.from_worth_a_look)
        .count();
    let generic_count = tree_cands
        .items
        .iter()
        .filter(|c| c.is_dir && !c.from_worth_a_look)
        .count();
    assert_eq!(
        worth_count, 6,
        "soft floor must preserve top 6 worth_a_look findings"
    );
    assert_eq!(
        generic_count, 12,
        "remaining 12 slots stay available for largest generic dirs"
    );

    let prompt = build_tree_analysis_prompt(
        Path::new("/srv/work"),
        TrashOs::Linux,
        &tree_cands,
    );
    assert!(prompt.contains(", source: worth_a_look"));
    assert!(prompt.contains("never mandatory"));
    // Generic `big_misc_19` row must NOT carry `source: worth_a_look`.
    let big_line = prompt
        .lines()
        .find(|line| line.contains("/srv/work/big_misc_19"))
        .expect("largest generic directory present in prompt");
    assert!(!big_line.contains("source: worth_a_look"));
}

#[test]
fn prompt_surfaces_pnpm_store_and_native_clean_notes_across_oses_without_exposing_pnpm_home()
 {
    let old_mtime = 1_700_000_000_i64;
    let file = |name: &str, bytes: u64| {
        let mut n = Node::entry(name, NodeKind::File, bytes);
        n.modified = old_mtime;
        n
    };
    let dir = |name: &str, children: Vec<Node>| {
        let mut n = Node::directory(name);
        n.children = children;
        n
    };

    // macOS: ~/Library/pnpm/store surfaced, ~/Library/pnpm NOT selected.
    let mut mac_root = dir(
        "alice",
        vec![dir(
            "Library",
            vec![dir(
                "pnpm",
                vec![
                    dir("global", vec![file("cli.bin", 64 << 20)]),
                    dir("store", vec![file("pkg.bin", 128 << 20)]),
                ],
            )],
        )],
    );
    crate::tree::aggregate(&mut mac_root, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut mac_root);
    let mac_cands = collect_tree_candidates_for_os(
        Path::new("/Users/alice"),
        Some(Path::new("/Users/alice")),
        &mac_root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::MacOs,
    );
    assert!(
        mac_cands
            .items
            .iter()
            .any(|c| c.path == Path::new("/Users/alice/Library/pnpm/store")),
        "Library/pnpm/store must be surfaced: {:?}",
        mac_cands.items
    );
    assert!(
        !mac_cands
            .items
            .iter()
            .any(|c| c.path == Path::new("/Users/alice/Library/pnpm")),
        "Library/pnpm root must never be surfaced: {:?}",
        mac_cands.items
    );
    let mac_ctx = PromptContext {
        target_os: TrashOs::MacOs,
        target_root: Path::new("/Users/alice"),
        user_home: Some(Path::new("/Users/alice")),
        volume_space: None,
        locale: Locale::En,
        now_secs: 1_795_000_000,
    };
    let (_, mac_prompt) = build_tree_analysis_prompt_parts(
        &mac_ctx,
        PromptToolMode::SnapshotOnly,
        &mac_cands,
        Some(&mac_root),
    );
    assert!(
        mac_prompt.contains("native_clean: pnpm store prune"),
        "expected native_clean annotation in prompt:\n{mac_prompt}"
    );

    // Linux: ~/.local/share/pnpm/store surfaced.
    let mut linux_root = dir(
        "alice",
        vec![dir(
            ".local",
            vec![dir(
                "share",
                vec![dir(
                    "pnpm",
                    vec![dir("store", vec![file("pkg.bin", 128 << 20)])],
                )],
            )],
        )],
    );
    crate::tree::aggregate(&mut linux_root, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut linux_root);
    let linux_cands = collect_tree_candidates_for_os(
        Path::new("/home/alice"),
        Some(Path::new("/home/alice")),
        &linux_root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Linux,
    );
    assert!(linux_cands.items.iter().any(|c| {
        c.path == Path::new("/home/alice/.local/share/pnpm/store")
    }));

    // Windows: AppData\Local\pnpm\store and AppData\Local\uv\cache surfaced.
    let mut win_root = dir(
        "Alice",
        vec![dir(
            "AppData",
            vec![dir(
                "Local",
                vec![
                    dir(
                        "pnpm",
                        vec![dir("store", vec![file("pkg.bin", 128 << 20)])],
                    ),
                    dir(
                        "uv",
                        vec![dir("cache", vec![file("wheel.whl", 96 << 20)])],
                    ),
                ],
            )],
        )],
    );
    crate::tree::aggregate(&mut win_root, crate::tree::Metric::Bytes);
    crate::classify::classify(&mut win_root);
    let win_cands = collect_tree_candidates_for_os(
        Path::new(r"C:\Users\Alice"),
        Some(Path::new(r"C:\Users\Alice")),
        &win_root,
        &DockerProbeStatus::NotInstalled,
        TrashOs::Windows,
    );
    assert!(win_cands.items.iter().any(|c| {
        c.path == Path::new(r"C:\Users\Alice\AppData\Local\pnpm\store")
    }));
    assert!(win_cands.items.iter().any(|c| {
        c.path == Path::new(r"C:\Users\Alice\AppData\Local\uv\cache")
    }));
    assert!(!win_cands.items.iter().any(|c| {
        c.path == Path::new(r"C:\Users\Alice\AppData\Local\pnpm")
    }));
}

#[test]
fn ai_dock_profile_mapping_covers_adk_gemini_cli_and_acp() {
    use crate::watchdog_config::{
        AcpSessionModeSetting, AiCliProvider, AiRuntimeKind, ApiProtocol,
    };

    let ctx = AiExecutionContext::default().with_api_key("test-secret-key");

    // 1. Direct Gemini API
    let gemini_cfg = AiConfig {
        provider: AiCliProvider::Api,
        runtime_kind: Some(AiRuntimeKind::Adk),
        api_protocol: ApiProtocol::Gemini,
        model: Some("gemini-2.5-flash".to_owned()),
        ..AiConfig::default()
    };
    let gemini_profile = profile_from_ai_config(&gemini_cfg, &ctx).unwrap();
    assert!(matches!(
        gemini_profile,
        ai_dock::ProviderProfile::AdkApi {
            ref preset_id,
            protocol_override: Some(ai_dock::ApiProtocol::Gemini),
            ref api_key,
            ..
        } if preset_id == "gemini" && api_key.as_deref() == Some("test-secret-key")
    ));

    // 2. Built-in CLI (e.g. WorkBuddy / CodeBuddy)
    let cli_cfg = AiConfig {
        provider: AiCliProvider::Custom,
        runtime_kind: Some(AiRuntimeKind::Cli),
        spec_id: "codebuddy".to_owned(),
        extra_args: "--foo \"bar baz\"".to_owned(),
        model: Some("kimi-k2".to_owned()),
        ..AiConfig::default()
    };
    let cli_profile = profile_from_ai_config(&cli_cfg, &ctx).unwrap();
    assert!(matches!(
        cli_profile,
        ai_dock::ProviderProfile::Cli {
            ref spec_id,
            ref extra_args,
            ..
        } if spec_id == "codebuddy"
            && extra_args == &vec!["--foo".to_owned(), "bar baz".to_owned()]
    ));

    // 3. ACP (OneShot and Persistent)
    let acp_one_shot = AiConfig {
        provider: AiCliProvider::Custom,
        runtime_kind: Some(AiRuntimeKind::Acp),
        spec_id: "trae".to_owned(),
        acp_session_mode: AcpSessionModeSetting::OneShot,
        ..AiConfig::default()
    };
    assert!(matches!(
        profile_from_ai_config(&acp_one_shot, &ctx).unwrap(),
        ai_dock::ProviderProfile::Acp {
            ref spec_id,
            args_override: None,
            session_mode_override: Some(ai_dock::SessionMode::OneShot),
            ..
        } if spec_id == "trae"
    ));

    let acp_persistent = AiConfig {
        acp_session_mode: AcpSessionModeSetting::Persistent,
        extra_args: "--acp --model \"fast-1\"".to_owned(),
        ..acp_one_shot
    };
    assert!(matches!(
        profile_from_ai_config(&acp_persistent, &ctx).unwrap(),
        ai_dock::ProviderProfile::Acp {
            args_override: Some(ref args),
            session_mode_override: Some(
                ai_dock::SessionMode::Persistent { .. }
            ),
            ..
        } if args == &vec![
            "--acp".to_owned(),
            "--model".to_owned(),
            "fast-1".to_owned(),
        ]
    ));

    // 4. Default registry and provision bundle smoke check
    let registry = default_ai_registry();
    assert!(registry.cli_spec("kimi").is_some());
    assert!(registry.cli_spec("pi").is_some());
    assert!(registry.acp_spec("workbuddy").is_some());
    assert!(registry.acp_spec("trae").is_some());

    let bundle = ruum_provision_bundle(Path::new("/usr/local/bin/ruum"));
    assert_eq!(bundle.app_namespace, "ruum");
    assert_eq!(bundle.mcp_servers.len(), 1);
    assert_eq!(bundle.mcp_servers[0].name(), "ruum-readonly");
}
