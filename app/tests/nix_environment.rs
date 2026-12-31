use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use mna::env::{
    build_flake_shell_expr, clean_cache_dir, collect_flake_files, collect_project_flake_files,
    ensure_project_flake_file, merge_dev_envs, percent_encode_uri_path, project_flake_path,
    render_dev_env_script, run_process_group, CancellationToken, DevEnvJson, DevEnvVar, EnvHealth,
    Environment, ExecError, HostEnv, NixEnvironment, NixEnvironmentConfig, ProcessOptions,
    AGENT_FLAKE_DIR_NAME, DEFAULT_FLAKE_NIX, WRAPPER_SCRIPT,
};
use tempfile::TempDir;

fn git_init_and_commit(dir: &Path, files: &[(&str, &str)]) {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git command failed");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init"]);
    run(&["config", "user.name", "Test User"]);
    run(&["config", "user.email", "test@example.com"]);
    for (name, content) in files {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }
    run(&["add", "-A"]);
    run(&["commit", "-m", "initial"]);
}

#[test]
fn per_project_flake_path_shared_across_subdirs_and_unique_per_repo() {
    let agent_tmp = TempDir::new().unwrap();
    let alpha_parent = TempDir::new().unwrap();
    let beta_parent = TempDir::new().unwrap();

    let repo_a = alpha_parent.path().join("myproj");
    let repo_b = beta_parent.path().join("myproj");
    std::fs::create_dir_all(repo_a.join("sub/nested")).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();

    git_init_and_commit(&repo_a, &[("README.md", "a\n")]);
    git_init_and_commit(&repo_b, &[("README.md", "b\n")]);

    let env_root = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_a.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        ..Default::default()
    });
    let env_sub = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_a.join("sub/nested").display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        ..Default::default()
    });
    let env_b = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_b.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        ..Default::default()
    });

    let r_root = env_root.resolve_shell(None);
    let r_sub = env_sub.resolve_shell(None);
    let r_b = env_b.resolve_shell(None);

    assert!(r_root.is_git_project);
    assert_eq!(r_root.project_root, r_sub.project_root);
    assert_eq!(r_root.agent_flake_nix, r_sub.agent_flake_nix);
    assert!(r_root
        .agent_flake_nix
        .ends_with(format!("{AGENT_FLAKE_DIR_NAME}/flake.nix")));
    assert!(r_root.agent_flake_nix.starts_with(&r_root.project_root));
    assert_ne!(r_root.agent_flake_nix, r_b.agent_flake_nix);
}

#[test]
fn ensure_project_flake_file_creates_preserves_and_resets() {
    let repo_tmp = TempDir::new().unwrap();
    let flake_path = project_flake_path(repo_tmp.path());

    assert!(ensure_project_flake_file(&flake_path, repo_tmp.path(), false).unwrap());
    let initial = std::fs::read_to_string(&flake_path).unwrap();
    assert!(initial.contains(DEFAULT_FLAKE_NIX));
    assert!(initial.contains(&repo_tmp.path().display().to_string()));
    assert_eq!(
        std::fs::read_to_string(flake_path.parent().unwrap().join(".gitignore")).unwrap(),
        "*\n"
    );

    std::fs::write(&flake_path, "# custom edit\n").unwrap();
    assert!(!ensure_project_flake_file(&flake_path, repo_tmp.path(), false).unwrap());
    assert_eq!(
        std::fs::read_to_string(&flake_path).unwrap(),
        "# custom edit\n"
    );

    // reset=true restores the default flake template.
    assert!(ensure_project_flake_file(&flake_path, repo_tmp.path(), true).unwrap());
    assert!(std::fs::read_to_string(&flake_path)
        .unwrap()
        .contains(DEFAULT_FLAKE_NIX));
}

#[test]
fn project_flake_uri_resolution_tracked_untracked_and_disabled() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let repo = std::fs::canonicalize(repo_tmp.path()).unwrap();

    // Untracked flake.nix -> path: prefix.
    std::fs::write(repo.join("flake.nix"), "{ outputs = { self }: {}; }\n").unwrap();
    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        ..Default::default()
    });
    assert_eq!(
        env.resolve_shell(None).project_flake_uri.as_deref(),
        Some(format!("path:{}", percent_encode_uri_path(&repo)).as_str())
    );

    // Git-tracked flake.nix -> git+file:// prefix.
    git_init_and_commit(&repo, &[("flake.nix", "{ outputs = { self }: {}; }\n")]);
    assert_eq!(
        env.resolve_shell(None).project_flake_uri.as_deref(),
        Some(format!("git+file://{}", percent_encode_uri_path(&repo)).as_str())
    );

    // --no-flake disables merging.
    let env_no_flake = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        disable_flake: true,
        ..Default::default()
    });
    assert!(env_no_flake.resolve_shell(None).project_flake_uri.is_none());

    // Explicit --flake overrides auto detection.
    let env_explicit = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        flake: Some("github:org/repo#ci".to_string()),
        ..Default::default()
    });
    let resolved = env_explicit.resolve_shell(None);
    assert_eq!(
        resolved.project_flake_uri.as_deref(),
        Some("github:org/repo")
    );
    assert_eq!(resolved.devshell_attr.as_deref(), Some("ci"));
}

#[test]
fn prepare_json_command_uses_print_dev_env_json_and_scrubs_secrets() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let mut host_env = BTreeMap::new();
    host_env.insert("OPENAI_API_KEY".to_string(), "sk-secret".to_string());
    host_env.insert("ANTHROPIC_API_KEY".to_string(), "ant-secret".to_string());
    host_env.insert("MY_TOKEN".to_string(), "tok-secret".to_string());
    host_env.insert("HOME".to_string(), "/tmp/fake-home".to_string());
    host_env.insert("PATH".to_string(), "/usr/bin:/bin".to_string());

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_tmp.path().display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        pure: true,
        ..Default::default()
    });
    let resolved = env.ensure_and_resolve(None).unwrap();
    let expr = build_flake_shell_expr(&resolved.agent_flake_uri, None, None);
    let prepared = env.prepare_json_command(&expr, &host_env);

    assert_eq!(
        &prepared.argv[..4],
        &["nix", "print-dev-env", "--json", "--impure"]
    );
    assert!(prepared.argv.iter().any(|t| t == "--expr"));
    assert!(prepared.expr.contains("builtins.getFlake \"path:"));
    assert!(!prepared.env.contains_key("OPENAI_API_KEY"));
    assert!(!prepared.env.contains_key("ANTHROPIC_API_KEY"));
    assert!(!prepared.env.contains_key("MY_TOKEN"));
    assert_eq!(
        prepared.env.get("HOME").map(String::as_str),
        Some("/tmp/fake-home")
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn dev_env_json_merge_handles_paths_hooks_flags_toolchain_and_overrides() {
    let mut proj = DevEnvJson::default();
    proj.variables.insert(
        "PATH".into(),
        DevEnvVar::Exported {
            value: "/proj/bin:/shared/bin".into(),
        },
    );
    proj.variables.insert(
        "NIX_CFLAGS_COMPILE".into(),
        DevEnvVar::Exported {
            value: "-I/proj".into(),
        },
    );
    proj.variables.insert(
        "shellHook".into(),
        DevEnvVar::Exported {
            value: "export P_HOOK=1".into(),
        },
    );
    proj.variables.insert(
        "CC".into(),
        DevEnvVar::Exported {
            value: "proj-cc".into(),
        },
    );
    proj.variables.insert(
        "SHARED".into(),
        DevEnvVar::Exported {
            value: "from_proj".into(),
        },
    );
    proj.variables.insert(
        "PROJ_ONLY".into(),
        DevEnvVar::Exported {
            value: "yes".into(),
        },
    );
    proj.variables.insert(
        "NIX_BUILD_TOP".into(),
        DevEnvVar::Exported {
            value: "/old-tmp".into(),
        },
    );

    let mut agent = DevEnvJson::default();
    agent.variables.insert(
        "PATH".into(),
        DevEnvVar::Exported {
            value: "/shared/bin:/agent/bin".into(),
        },
    );
    agent.variables.insert(
        "NIX_CFLAGS_COMPILE".into(),
        DevEnvVar::Exported {
            value: "-I/agent".into(),
        },
    );
    agent.variables.insert(
        "shellHook".into(),
        DevEnvVar::Exported {
            value: "export A_HOOK=1".into(),
        },
    );
    agent.variables.insert(
        "CC".into(),
        DevEnvVar::Exported {
            value: "agent-cc".into(),
        },
    );
    agent.variables.insert(
        "SHARED".into(),
        DevEnvVar::Exported {
            value: "from_agent".into(),
        },
    );
    agent.variables.insert(
        "AGENT_ONLY".into(),
        DevEnvVar::Exported {
            value: "yes".into(),
        },
    );

    let merged = merge_dev_envs(Some(&proj), &agent);
    assert_eq!(
        merged
            .variables
            .get("PATH")
            .and_then(DevEnvVar::as_str_value),
        Some("/proj/bin:/shared/bin:/agent/bin")
    );
    assert_eq!(
        merged
            .variables
            .get("NIX_CFLAGS_COMPILE")
            .and_then(DevEnvVar::as_str_value),
        Some("-I/proj -I/agent")
    );
    assert_eq!(
        merged
            .variables
            .get("shellHook")
            .and_then(DevEnvVar::as_str_value),
        Some("export P_HOOK=1\nexport A_HOOK=1")
    );
    // Toolchain identity prefers project.
    assert_eq!(
        merged.variables.get("CC").and_then(DevEnvVar::as_str_value),
        Some("proj-cc")
    );
    // Regular env prefers agent override.
    assert_eq!(
        merged
            .variables
            .get("SHARED")
            .and_then(DevEnvVar::as_str_value),
        Some("from_agent")
    );
    assert!(merged.variables.contains_key("PROJ_ONLY"));
    assert!(merged.variables.contains_key("AGENT_ONLY"));
    assert!(!merged.variables.contains_key("NIX_BUILD_TOP"));
}

#[test]
fn render_dev_env_script_escapes_values_arrays_functions_and_skips_readonly() {
    let mut env = DevEnvJson::default();
    env.variables.insert(
        "QUOTED".into(),
        DevEnvVar::Exported {
            value: "it's ok".into(),
        },
    );
    env.variables.insert(
        "ARR".into(),
        DevEnvVar::Array {
            value: vec!["a".into(), "b'c".into()],
        },
    );
    env.variables.insert(
        "UID".into(),
        DevEnvVar::Var {
            value: "1000".into(),
        },
    );
    env.bash_functions
        .insert("my_helper".into(), "echo hi".into());

    let script = render_dev_env_script(&env);
    assert!(script.contains("QUOTED='it'\\''s ok'"));
    assert!(script.contains("export QUOTED"));
    assert!(script.contains("declare -a ARR=('a' 'b'\\''c')"));
    assert!(script.contains("my_helper ()\n{\necho hi\n}"));
    assert!(!script.contains("UID='1000'"));
    assert!(script.contains("eval \"${shellHook:-}\""));
}

#[test]
fn pure_env_filtering_keeps_only_allowed_vars() {
    let env = NixEnvironment::new(NixEnvironmentConfig {
        pure: true,
        ..Default::default()
    });
    let mut host_env = BTreeMap::new();
    host_env.insert("HOME".to_string(), "/tmp/home".to_string());
    host_env.insert("USER".to_string(), "alice".to_string());
    host_env.insert("RANDOM_HOST_VAR".to_string(), "leak".to_string());
    host_env.insert("OPENAI_API_KEY".to_string(), "sk-secret".to_string());

    let pure_env = env.build_host_env(&host_env, true);
    assert_eq!(pure_env.get("HOME").map(String::as_str), Some("/tmp/home"));
    assert_eq!(pure_env.get("USER").map(String::as_str), Some("alice"));
    assert!(!pure_env.contains_key("RANDOM_HOST_VAR"));
    assert!(!pure_env.contains_key("OPENAI_API_KEY"));
}

#[test]
fn uri_percent_encoding_handles_spaces_and_special_chars() {
    let encoded = percent_encode_uri_path(Path::new("/tmp/my proj/100%#a?b"));
    assert_eq!(encoded, "/tmp/my%20proj/100%25%23a%3Fb");
}

#[tokio::test]
async fn process_group_timeout_kills_descendants() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("child.pid");
    let script = format!(
        "sleep 30 & child=$!; echo $child > '{}'; echo started; wait $child",
        pid_file.display()
    );
    let argv = vec!["bash".to_string(), "-c".to_string(), script.clone()];
    let env: BTreeMap<String, String> = std::env::vars().collect();

    let err = run_process_group(
        &argv,
        &script,
        ProcessOptions {
            cwd: tmp.path(),
            env: &env,
            timeout_secs: 1,
            max_output_bytes: 64 * 1024,
            on_chunk: None,
            cancel: None,
        },
    )
    .await
    .unwrap_err();
    match err {
        ExecError::Timeout {
            timeout_secs,
            partial_output,
            ..
        } => {
            assert_eq!(timeout_secs, 1);
            assert!(partial_output.contains("started"));
        }
        other => panic!("expected Timeout error, got {other:?}"),
    }

    let child_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let alive = unsafe { libc::kill(child_pid, 0) } == 0;
    assert!(!alive, "child process {child_pid} should have been killed");
}

#[tokio::test]
async fn process_group_stdin_is_null() {
    let tmp = TempDir::new().unwrap();
    let argv = vec!["bash".to_string(), "-c".to_string(), "cat".to_string()];
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let out = run_process_group(
        &argv,
        "cat",
        ProcessOptions {
            cwd: tmp.path(),
            env: &env,
            timeout_secs: 2,
            max_output_bytes: 64 * 1024,
            on_chunk: None,
            cancel: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(out.returncode, 0);
    assert_eq!(out.stdout, "");
}

#[tokio::test]
async fn process_group_bounded_output_truncates_huge_stream() {
    let tmp = TempDir::new().unwrap();
    let cmd = "printf 'HEAD-%04096d-TAIL' 0";
    let argv = vec!["bash".to_string(), "-c".to_string(), cmd.to_string()];
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let out = run_process_group(
        &argv,
        cmd,
        ProcessOptions {
            cwd: tmp.path(),
            env: &env,
            timeout_secs: 5,
            max_output_bytes: 512,
            on_chunk: None,
            cancel: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(out.returncode, 0);
    assert!(out.truncated_stdout_bytes > 0);
    assert!(out.stdout.contains("HEAD-"));
    assert!(out.stdout.contains("-TAIL"));
    assert!(out.stdout.contains("[truncated "));
    assert!(out.stdout.len() < 600);
}

#[tokio::test]
async fn process_group_separates_stdout_and_stderr() {
    let tmp = TempDir::new().unwrap();
    let cmd = "echo out_line && echo err_line >&2";
    let argv = vec!["bash".to_string(), "-c".to_string(), cmd.to_string()];
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let out = run_process_group(
        &argv,
        cmd,
        ProcessOptions {
            cwd: tmp.path(),
            env: &env,
            timeout_secs: 5,
            max_output_bytes: 64 * 1024,
            on_chunk: None,
            cancel: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(out.returncode, 0);
    assert_eq!(out.stdout.trim(), "out_line");
    assert_eq!(out.stderr.trim(), "err_line");
    assert!(out.combined_output().contains("out_line"));
    assert!(out.combined_output().contains("err_line"));
}

#[tokio::test]
async fn process_group_cancellation_kills_descendants() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("cancel.pid");
    let script = format!(
        "sleep 30 & child=$!; echo $child > '{}'; echo ready; wait $child",
        pid_file.display()
    );
    let argv = vec!["bash".to_string(), "-c".to_string(), script.clone()];
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let cancel = CancellationToken::new();
    let cancel_rx = cancel.clone();

    let handle = tokio::spawn(async move {
        let dir = tmp;
        let res = run_process_group(
            &argv,
            &script,
            ProcessOptions {
                cwd: dir.path(),
                env: &env,
                timeout_secs: 30,
                max_output_bytes: 64 * 1024,
                on_chunk: None,
                cancel: Some(cancel_rx),
            },
        )
        .await;
        (res, dir)
    });

    for _ in 0..50 {
        if pid_file.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cancel.cancel();

    let (res, _dir) = handle.await.unwrap();
    let err = res.unwrap_err();
    assert!(matches!(err, ExecError::Cancelled { .. }), "got {err:?}");
    let child_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let alive = unsafe { libc::kill(child_pid, 0) } == 0;
    assert!(!alive, "child process {child_pid} should have been killed");
}

#[tokio::test]
async fn wrapper_script_preserves_bash_state_and_pure_in_shell_hook() {
    let tmp = TempDir::new().unwrap();
    let mut dev_env = DevEnvJson::default();
    dev_env.variables.insert(
        "LOCAL_VAR".into(),
        DevEnvVar::Var {
            value: "kept".into(),
        },
    );
    dev_env.variables.insert(
        "ARR".into(),
        DevEnvVar::Array {
            value: vec!["one".into(), "two".into()],
        },
    );
    dev_env.variables.insert(
        "shellHook".into(),
        DevEnvVar::Exported {
            value: "HOOK_SEEN_IN_NIX_SHELL=\"${IN_NIX_SHELL:-unset}\"".into(),
        },
    );
    dev_env
        .bash_functions
        .insert("greet".into(), "echo \"hello:$1\"".into());

    let dev_env_path = tmp.path().join("dev-env.sh");
    let hook_log = tmp.path().join("hook.log");
    std::fs::write(&dev_env_path, render_dev_env_script(&dev_env)).unwrap();

    let cmd = r#"printf "%s|%s|%s|%s|%s\n" "$LOCAL_VAR" "${ARR[1]}" "$(greet world)" "$HOOK_SEEN_IN_NIX_SHELL" "$#""#;
    let argv = vec![
        "bash".to_string(),
        "-c".to_string(),
        WRAPPER_SCRIPT.to_string(),
        "--".to_string(),
        dev_env_path.display().to_string(),
        cmd.to_string(),
        hook_log.display().to_string(),
        "bash".to_string(),
        "1".to_string(),
    ];
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let out = run_process_group(
        &argv,
        cmd,
        ProcessOptions {
            cwd: tmp.path(),
            env: &env,
            timeout_secs: 5,
            max_output_bytes: 64 * 1024,
            on_chunk: None,
            cancel: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(out.returncode, 0, "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "kept|two|hello:world|pure|0");
}

#[tokio::test]
async fn wrapper_script_injects_tools_bin_into_path_and_unsets_internal_var() {
    let tmp = TempDir::new().unwrap();
    let tools_bin = tmp.path().join("tools-bin");
    std::fs::create_dir_all(&tools_bin).unwrap();

    let dev_env_path = tmp.path().join("dev-env.sh");
    let hook_log = tmp.path().join("hook.log");
    std::fs::write(&dev_env_path, render_dev_env_script(&DevEnvJson::default())).unwrap();

    let cmd = r#"printf "%s|%s\n" "${PATH%%:*}" "${__MNA_TOOLS_BIN:-unset}""#;
    let argv = vec![
        "bash".to_string(),
        "-c".to_string(),
        WRAPPER_SCRIPT.to_string(),
        "--".to_string(),
        dev_env_path.display().to_string(),
        cmd.to_string(),
        hook_log.display().to_string(),
        "bash".to_string(),
        "1".to_string(),
    ];
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.insert(
        "__MNA_TOOLS_BIN".to_string(),
        tools_bin.display().to_string(),
    );
    let out = run_process_group(
        &argv,
        cmd,
        ProcessOptions {
            cwd: tmp.path(),
            env: &env,
            timeout_secs: 5,
            max_output_bytes: 64 * 1024,
            on_chunk: None,
            cancel: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(out.returncode, 0, "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), format!("{}|unset", tools_bin.display()));
}

#[test]
fn collect_flake_files_recurses_and_skips_agent_dir_and_explicit_flake_updates_fp() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let other_tmp = TempDir::new().unwrap();

    std::fs::create_dir_all(repo_tmp.path().join("nix")).unwrap();
    std::fs::create_dir_all(repo_tmp.path().join(AGENT_FLAKE_DIR_NAME)).unwrap();
    std::fs::write(repo_tmp.path().join("flake.nix"), "{}").unwrap();
    std::fs::write(repo_tmp.path().join("nix/shell.nix"), "{ a = 1; }").unwrap();
    std::fs::write(
        repo_tmp.path().join(AGENT_FLAKE_DIR_NAME).join("flake.nix"),
        "{ agent = 1; }",
    )
    .unwrap();

    let collected = collect_flake_files(repo_tmp.path(), &[AGENT_FLAKE_DIR_NAME]);
    assert!(collected.iter().any(|p| p.ends_with("nix/shell.nix")));
    assert!(!collected
        .iter()
        .any(|p| p.to_string_lossy().contains(AGENT_FLAKE_DIR_NAME)));

    std::fs::write(other_tmp.path().join("flake.nix"), "{ other = 1; }").unwrap();
    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_tmp.path().display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        flake: Some(other_tmp.path().display().to_string()),
        ..Default::default()
    });
    let resolved = env.resolve_shell(None);
    let fp1 = env.compute_project_fingerprint(&resolved);
    std::fs::write(other_tmp.path().join("flake.nix"), "{ other = 2; }").unwrap();
    let fp2 = env.compute_project_fingerprint(&resolved);
    assert_ne!(fp1, fp2);
}

#[tokio::test]
#[ignore = "requires live nix daemon"]
async fn live_dedicated_flake_standalone() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_tmp.path().display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        disable_flake: true,
        ..Default::default()
    });
    let res = env
        .execute(
            "jq -n '{standalone: true}' && echo PAGER=$PAGER",
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(res.returncode, 0, "output: {}", res.combined_output());
    assert!(res.stdout.contains("\"standalone\": true"));
    assert!(res.stdout.contains("PAGER=cat"));
}

#[tokio::test]
#[ignore = "requires live nix daemon"]
async fn live_merge_project_and_agent_flakes_with_pure_isolation() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let repo = std::fs::canonicalize(repo_tmp.path()).unwrap();

    let project_flake = r#"{
  inputs.nixpkgs.url = "nixpkgs";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [ pkgs.hello ];
          env = {
            FLAKE_VAR = "from_project_flake";
            SHARED_VAR = "project_value";
          };
          shellHook = ''
            export PROJECT_HOOK_RAN=1
          '';
        };
      });
    };
}
"#;
    git_init_and_commit(&repo, &[("flake.nix", project_flake)]);

    let mut injected = BTreeMap::new();
    injected.insert("HOME".to_string(), "/tmp/fake-home".to_string());
    injected.insert("OPENAI_API_KEY".to_string(), "should-not-leak".to_string());
    injected.insert("RANDOM_HOST_VAR".to_string(), "also-isolated".to_string());

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        pure: true,
        host_env: Some(HostEnv::from_map(injected)),
        ..Default::default()
    });
    let resolved = env.ensure_and_resolve(None).unwrap();
    std::fs::write(
        &resolved.agent_flake_nix,
        r#"{
  inputs.nixpkgs.url = "nixpkgs";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [ pkgs.jq pkgs.coreutils ];
          env = {
            PAGER = "cat";
            AGENT_VAR = "from_agent_flake";
            SHARED_VAR = "agent_value";
          };
          shellHook = ''
            export AGENT_HOOK_RAN=1
          '';
        };
      });
    };
}
"#,
    )
    .unwrap();

    let res = env
        .execute(
            r#"printf "hello=%s jq=%s FLAKE=%s AGENT=%s SHARED=%s PAGER=%s PH=%s AH=%s KEY=[%s] HOST=[%s]\n" "$(command -v hello)" "$(command -v jq)" "$FLAKE_VAR" "$AGENT_VAR" "$SHARED_VAR" "$PAGER" "$PROJECT_HOOK_RAN" "$AGENT_HOOK_RAN" "${OPENAI_API_KEY:-}" "${RANDOM_HOST_VAR:-}""#,
            None,
            None,
        )
        .await
        .unwrap();
    let out = res.combined_output();
    assert_eq!(res.returncode, 0, "output: {out}");
    assert!(out.contains("/bin/hello"), "output: {out}");
    assert!(out.contains("/bin/jq"), "output: {out}");
    assert!(out.contains("FLAKE=from_project_flake"), "output: {out}");
    assert!(out.contains("AGENT=from_agent_flake"), "output: {out}");
    assert!(out.contains("SHARED=agent_value"), "output: {out}");
    assert!(out.contains("PAGER=cat"), "output: {out}");
    assert!(out.contains("PH=1"), "output: {out}");
    assert!(out.contains("AH=1"), "output: {out}");
    assert!(out.contains("KEY=[]"), "output: {out}");
    assert!(out.contains("HOST=[]"), "output: {out}");
}

#[tokio::test]
#[ignore = "requires live nix daemon"]
async fn live_project_flake_without_devshells_falls_back_to_agent_flake() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let repo = std::fs::canonicalize(repo_tmp.path()).unwrap();
    git_init_and_commit(&repo, &[("flake.nix", "{ outputs = { self }: {}; }\n")]);

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        ..Default::default()
    });
    let res = env
        .execute("jq -n '{fallback: true}'", None, None)
        .await
        .unwrap();
    assert_eq!(res.returncode, 0, "output: {}", res.combined_output());
    assert!(res.stdout.contains("\"fallback\": true"));
}

#[tokio::test]
#[ignore = "requires live nix daemon"]
async fn live_materialized_env_caches_across_commands_and_isolates_hook_output() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_tmp.path().display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        disable_flake: true,
        ..Default::default()
    });
    let resolved = env.ensure_and_resolve(None).unwrap();
    std::fs::write(
        &resolved.agent_flake_nix,
        r#"{
  inputs.nixpkgs.url = "nixpkgs";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = [ pkgs.coreutils ];
          shellHook = ''
            echo "NOISY_HOOK_BANNER"
          '';
        };
      });
    };
}
"#,
    )
    .unwrap();

    let first = env.execute("echo hello", None, None).await.unwrap();
    assert_eq!(first.returncode, 0);
    assert_eq!(first.stdout.trim(), "hello");
    assert!(!first.stdout.contains("NOISY_HOOK_BANNER"));
    assert!(first.hook_output.contains("NOISY_HOOK_BANNER"));
    assert_eq!(env.materialize_count().await, 1);

    let second = env.execute("echo done", None, None).await.unwrap();
    assert_eq!(env.materialize_count().await, 1);
    assert_eq!(second.stdout.trim(), "done");
}

#[tokio::test]
#[ignore = "requires live nix daemon"]
async fn live_json_merge_caches_project_shell_independently_on_agent_edit() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let repo = std::fs::canonicalize(repo_tmp.path()).unwrap();

    let project_flake = r#"{
  inputs.nixpkgs.url = "nixpkgs";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShellNoCC {
          packages = [ pkgs.hello ];
          env = {
            NOCC_PROJ = "ok";
          };
        };
      });
    };
}
"#;
    git_init_and_commit(&repo, &[("flake.nix", project_flake)]);

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        ..Default::default()
    });
    let resolved = env.ensure_and_resolve(None).unwrap();

    let out1 = env
        .execute("echo $NOCC_PROJ $(command -v hello)", None, None)
        .await
        .unwrap();
    assert_eq!(out1.returncode, 0, "output: {}", out1.combined_output());
    assert!(out1.stdout.contains("ok"));
    assert!(out1.stdout.contains("/bin/hello"));
    assert_eq!(env.project_materialize_count().await, 1);
    assert_eq!(env.agent_materialize_count().await, 1);

    // Edit only the agent flake.nix -> project shell must NOT be re-evaluated.
    let updated = std::fs::read_to_string(&resolved.agent_flake_nix)
        .unwrap()
        .replacen(
            "PAGER = \"cat\";",
            "PAGER = \"cat\";\n            AGENT_V2 = \"fresh\";",
            1,
        );
    std::fs::write(&resolved.agent_flake_nix, updated).unwrap();

    let out2 = env
        .execute("echo $NOCC_PROJ $AGENT_V2", None, None)
        .await
        .unwrap();
    assert_eq!(out2.returncode, 0, "output: {}", out2.combined_output());
    assert!(out2.stdout.contains("ok fresh"));
    assert_eq!(env.project_materialize_count().await, 1);
    assert_eq!(env.agent_materialize_count().await, 2);
}

#[tokio::test]
#[ignore = "requires live nix daemon"]
async fn live_broken_agent_flake_falls_back_to_lkg_and_recovers() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_tmp.path().display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        disable_flake: true,
        ..Default::default()
    });
    let resolved = env.ensure_and_resolve(None).unwrap();
    let original = std::fs::read_to_string(&resolved.agent_flake_nix).unwrap();

    // Populate LKG.
    let ok1 = env.execute("echo lkg_ok", None, None).await.unwrap();
    assert_eq!(ok1.returncode, 0);
    assert!(ok1.env_warning.is_none());

    // Break dedicated flake.nix.
    std::fs::write(&resolved.agent_flake_nix, "{ broken syntax ;;;").unwrap();

    let err = env
        .execute("echo should_fail_first", None, None)
        .await
        .unwrap_err();
    match err {
        ExecError::EnvBuildFailed { lkg_available, .. } => {
            assert!(lkg_available, "expected LKG shell to be available");
        }
        other => panic!("expected EnvBuildFailed, got {other:?}"),
    }

    let fallback_out = env
        .execute("echo repaired_in_lkg", None, None)
        .await
        .unwrap();
    assert_eq!(fallback_out.returncode, 0);
    assert!(fallback_out.stdout.contains("repaired_in_lkg"));
    assert!(fallback_out.env_warning.is_some());

    // Restore valid flake.nix -> next command re-materializes cleanly without warning.
    std::fs::write(&resolved.agent_flake_nix, original).unwrap();
    let recovered = env
        .execute("echo back_to_normal", None, None)
        .await
        .unwrap();
    assert_eq!(recovered.returncode, 0);
    assert!(recovered.stdout.contains("back_to_normal"));
    assert!(recovered.env_warning.is_none());
}

#[test]
fn git_aware_project_fingerprint_skips_untracked_dirs_and_honors_watch_files() {
    let repo_tmp = TempDir::new().unwrap();
    let repo = std::fs::canonicalize(repo_tmp.path()).unwrap();
    git_init_and_commit(
        &repo,
        &[
            ("flake.nix", "{ outputs = { self }: {}; }\n"),
            ("nix/shell.nix", "{ a = 1; }\n"),
        ],
    );
    std::fs::create_dir_all(repo.join("untracked_dir")).unwrap();
    std::fs::write(repo.join("untracked_dir/noise.nix"), "{ noise = 1; }\n").unwrap();
    std::fs::write(repo.join("custom.env"), "FOO=bar\n").unwrap();

    let files = collect_project_flake_files(&repo, true, &["custom.env".to_string()]);
    assert!(files.iter().any(|p| p.ends_with("flake.nix")));
    assert!(files.iter().any(|p| p.ends_with("nix/shell.nix")));
    assert!(files.iter().any(|p| p.ends_with("custom.env")));
    assert!(!files
        .iter()
        .any(|p| p.to_string_lossy().contains("noise.nix")));
}

#[tokio::test]
async fn encapsulated_degraded_health_falls_back_and_recovers_without_caller_flag() {
    use std::os::unix::fs::PermissionsExt;

    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let bin_tmp = TempDir::new().unwrap();
    let fake_nix = bin_tmp.path().join("fake-nix");
    let flag_file = bin_tmp.path().join("fail.flag");

    let bash_path = Command::new("which")
        .arg("bash")
        .output()
        .ok()
        .and_then(|o| {
            o.status
                .success()
                .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "/bin/bash".to_string());

    let script = format!(
        "#!/bin/sh\nif [ -f '{}' ]; then\n  echo 'simulated nix eval error' >&2\n  exit 1\nfi\ncat <<'JSON'\n{{\"bashFunctions\":{{}},\"variables\":{{\"BASH\":{{\"type\":\"exported\",\"value\":\"{bash_path}\"}},\"PATH\":{{\"type\":\"exported\",\"value\":\"/usr/bin:/bin\"}}}}}}\nJSON\n",
        flag_file.display()
    );
    std::fs::write(&fake_nix, script).unwrap();
    let mut perms = std::fs::metadata(&fake_nix).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_nix, perms).unwrap();

    let mut host_map = BTreeMap::new();
    host_map.insert("PATH".to_string(), "/usr/bin:/bin".to_string());
    host_map.insert("HOME".to_string(), repo_tmp.path().display().to_string());

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_tmp.path().display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        disable_flake: true,
        nix_bin: fake_nix.display().to_string(),
        host_env: Some(HostEnv::from_map(host_map)),
        ..Default::default()
    });
    let resolved = env.ensure_and_resolve(None).unwrap();
    let original = std::fs::read_to_string(&resolved.agent_flake_nix).unwrap();

    // 1. Initial healthy materialize + execute.
    let out1 = env.execute("echo ok1", None, None).await.unwrap();
    assert_eq!(out1.returncode, 0);
    assert!(out1.env_warning.is_none());
    assert_eq!(env.health().await, EnvHealth::Healthy);

    // 2. Break flake -> first call returns EnvBuildFailed and marks health Degraded.
    std::fs::write(&flag_file, "1").unwrap();
    std::fs::write(&resolved.agent_flake_nix, "# broken v1\n").unwrap();
    let err = env.execute("echo fail", None, None).await.unwrap_err();
    match err {
        ExecError::EnvBuildFailed { lkg_available, .. } => assert!(lkg_available),
        other => panic!("expected EnvBuildFailed, got {other:?}"),
    }
    assert!(matches!(env.health().await, EnvHealth::Degraded { .. }));

    // 3. Same broken fingerprint -> automatically runs in LKG with env_warning (NO caller flag!).
    let fallback = env.execute("echo in_lkg", None, None).await.unwrap();
    assert_eq!(fallback.returncode, 0);
    assert_eq!(fallback.stdout.trim(), "in_lkg");
    assert!(fallback.env_warning.is_some());

    // 4. Fix flake -> fingerprint changes -> automatically re-evaluates and becomes Healthy.
    std::fs::remove_file(&flag_file).unwrap();
    std::fs::write(&resolved.agent_flake_nix, original).unwrap();
    let recovered = env.execute("echo healed", None, None).await.unwrap();
    assert_eq!(recovered.returncode, 0);
    assert_eq!(recovered.stdout.trim(), "healed");
    assert!(recovered.env_warning.is_none());
    assert_eq!(env.health().await, EnvHealth::Healthy);

    // 5. clean_cache removes cached entries.
    let removed = env.clean_cache(None).unwrap();
    assert!(removed >= 1);
    assert_eq!(
        clean_cache_dir(&mna::env::project_cache_dir(
            agent_tmp.path(),
            &resolved.project_root
        ))
        .unwrap(),
        0
    );
}
