use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use mini_nix_agent::agent::check_submission;
use mini_nix_agent::env::{
    build_flake_shell_expr, ensure_project_flake_file, generate_seatbelt_profile, merge_dev_envs,
    percent_encode_uri_path, project_flake_path, render_dev_env_script, resolve_sandbox,
    run_process_group, BwrapSandbox, DevEnvJson, DevEnvVar, Environment, ExecError, NixEnvironment,
    NixEnvironmentConfig, ProcessSandbox, SandboxMode, SandboxSpec, DEFAULT_FLAKE_NIX,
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
    let repo_a_parent = TempDir::new().unwrap();
    let repo_b_parent = TempDir::new().unwrap();

    let repo_a = repo_a_parent.path().join("myproj");
    let repo_b = repo_b_parent.path().join("myproj");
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
    assert!(r_root.agent_flake_nix.ends_with("flake.nix"));
    assert!(r_root.agent_flake_nix.starts_with(agent_tmp.path()));
    assert!(!r_root.agent_flake_nix.starts_with(&repo_a));
    assert_ne!(r_root.agent_flake_nix, r_b.agent_flake_nix);
}

#[test]
fn ensure_project_flake_file_creates_preserves_and_resets() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let flake_path = project_flake_path(agent_tmp.path(), repo_tmp.path());

    assert!(ensure_project_flake_file(&flake_path, repo_tmp.path(), false).unwrap());
    let initial = std::fs::read_to_string(&flake_path).unwrap();
    assert!(initial.contains(DEFAULT_FLAKE_NIX));
    assert!(initial.contains(&repo_tmp.path().display().to_string()));

    // User/agent edits are preserved when reset=false.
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
fn bwrap_sandbox_builds_expected_args_and_excludes_home() {
    let proj = TempDir::new().unwrap();
    let rw = TempDir::new().unwrap();
    let ro = TempDir::new().unwrap();
    let spec = SandboxSpec {
        project_root: proj.path().to_path_buf(),
        exec_cwd: proj.path().to_path_buf(),
        rw_paths: vec![rw.path().to_path_buf()],
        ro_paths: vec![ro.path().to_path_buf()],
        allow_network: false,
    };
    let sandbox = BwrapSandbox::new(PathBuf::from("/usr/bin/bwrap"));
    let wrapped = sandbox
        .wrap_command(
            &["bash".to_string(), "-c".to_string(), "ls".to_string()],
            &spec,
        )
        .unwrap();

    assert_eq!(wrapped[0], "/usr/bin/bwrap");
    assert!(wrapped.contains(&"--unshare-net".to_string()));
    assert!(wrapped.contains(&"--tmpfs".to_string()));
    assert!(wrapped.contains(&proj.path().to_string_lossy().into_owned()));
    assert!(wrapped.contains(&rw.path().to_string_lossy().into_owned()));
    assert!(wrapped.contains(&ro.path().to_string_lossy().into_owned()));
    if let Ok(home) = std::env::var("HOME") {
        assert!(!wrapped.contains(&home), "HOME must not be bind-mounted");
    }
}

#[test]
fn seatbelt_sandbox_generates_profile_with_rw_ro_and_network_toggle() {
    let spec_no_net = SandboxSpec {
        project_root: PathBuf::from("/workspace/proj"),
        exec_cwd: PathBuf::from("/workspace/proj"),
        rw_paths: vec![PathBuf::from("/agent/dir")],
        ro_paths: vec![PathBuf::from("/cache/dir")],
        allow_network: false,
    };
    let p_no_net = generate_seatbelt_profile(&spec_no_net);
    assert!(p_no_net.contains("(deny default)"));
    assert!(p_no_net.contains("(allow file-read* file-write* (subpath \"/workspace/proj\"))"));
    assert!(p_no_net.contains("(allow file-read* file-write* (subpath \"/agent/dir\"))"));
    assert!(p_no_net.contains("(allow file-read* (subpath \"/cache/dir\"))"));
    assert!(!p_no_net.contains("(allow network*)"));

    let mut spec_net = spec_no_net;
    spec_net.allow_network = true;
    let p_net = generate_seatbelt_profile(&spec_net);
    assert!(p_net.contains("(allow network*)"));
}

#[test]
fn resolve_sandbox_auto_degrades_and_explicit_missing_errors() {
    let none = resolve_sandbox(SandboxMode::None).unwrap();
    assert_eq!(none.name(), "none");
    let auto = resolve_sandbox(SandboxMode::Auto).unwrap();
    assert!(matches!(auto.name(), "none" | "bwrap" | "sandbox-exec"));

    #[cfg(target_os = "linux")]
    {
        let res = resolve_sandbox(SandboxMode::SandboxExec);
        assert!(res.is_err());
    }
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

    let err = run_process_group(&argv, &script, tmp.path(), &env, 1, 64 * 1024, None)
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
    let out = run_process_group(&argv, "cat", tmp.path(), &env, 2, 64 * 1024, None)
        .await
        .unwrap();
    assert_eq!(out.returncode, 0);
    assert!(out.stdout.is_empty());
}

#[tokio::test]
async fn process_group_bounded_output_truncates_huge_stream() {
    let tmp = TempDir::new().unwrap();
    let cmd = "printf 'HEAD-%04096d-TAIL' 0";
    let argv = vec!["bash".to_string(), "-c".to_string(), cmd.to_string()];
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let out = run_process_group(&argv, cmd, tmp.path(), &env, 5, 512, None)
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
    let out = run_process_group(&argv, cmd, tmp.path(), &env, 5, 64 * 1024, None)
        .await
        .unwrap();
    assert_eq!(out.returncode, 0);
    assert_eq!(out.stdout.trim(), "out_line");
    assert_eq!(out.stderr.trim(), "err_line");
    assert!(out.combined_output().contains("out_line"));
    assert!(out.combined_output().contains("err_line"));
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

    std::env::set_var("OPENAI_API_KEY", "should-not-leak");
    std::env::set_var("RANDOM_HOST_VAR", "also-isolated");

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        pure: true,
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

    let second = env
        .execute(
            "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo done",
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(env.materialize_count().await, 1);
    assert_eq!(check_submission(&second).as_deref(), Some("done\n"));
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

    // Retry while flake is still broken -> executes in LKG fallback shell with warning.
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
