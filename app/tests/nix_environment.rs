use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use mini_nix_agent::env::{
    ensure_project_flake_file, project_flake_path, run_process_group, Environment, ExecError,
    NixEnvironment, NixEnvironmentConfig, DEFAULT_FLAKE_NIX,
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
        Some(format!("path:{}", repo.display()).as_str())
    );

    // Git-tracked flake.nix -> git+file:// prefix.
    git_init_and_commit(&repo, &[("flake.nix", "{ outputs = { self }: {}; }\n")]);
    assert_eq!(
        env.resolve_shell(None).project_flake_uri.as_deref(),
        Some(format!("git+file://{}", repo.display()).as_str())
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
fn build_command_merges_two_flakes_scrubs_secrets_and_applies_pure() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let mut host_env = BTreeMap::new();
    host_env.insert("OPENAI_API_KEY".to_string(), "sk-secret".to_string());
    host_env.insert("ANTHROPIC_API_KEY".to_string(), "ant-secret".to_string());
    host_env.insert("MY_TOKEN".to_string(), "tok-secret".to_string());
    host_env.insert("HOME".to_string(), "/tmp/fake-home".to_string());

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo_tmp.path().display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        pure: true,
        ..Default::default()
    });
    let prepared = env
        .build_command_with_host_env("echo hi", None, &host_env)
        .unwrap();

    assert_eq!(&prepared.argv[..3], &["nix", "develop", "--impure"]);
    assert!(prepared.argv.iter().any(|t| t == "--ignore-environment"));
    assert!(prepared.argv.iter().any(|t| t == "--expr"));
    assert!(prepared.resolved.agent_flake_nix.is_file());
    assert!(prepared.resolved.agent_flake_nix.ends_with("flake.nix"));
    assert!(prepared
        .merge_expr
        .contains("agentFlake = builtins.getFlake \"path:"));
    assert!(prepared.merge_expr.contains("projectFlakeUri = null;"));
    assert!(!prepared.env.contains_key("OPENAI_API_KEY"));
    assert!(!prepared.env.contains_key("ANTHROPIC_API_KEY"));
    assert!(!prepared.env.contains_key("MY_TOKEN"));
    assert_eq!(
        prepared.env.get("HOME").map(String::as_str),
        Some("/tmp/fake-home")
    );
}

#[test]
fn process_group_timeout_kills_descendants() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("child.pid");
    let script = format!(
        "sleep 30 & child=$!; echo $child > '{}'; echo started; wait $child",
        pid_file.display()
    );
    let argv = vec!["bash".to_string(), "-c".to_string(), script.clone()];
    let env: BTreeMap<String, String> = std::env::vars().collect();

    let err = run_process_group(&argv, &script, tmp.path(), &env, 1).unwrap_err();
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
    std::thread::sleep(Duration::from_millis(200));
    let alive = unsafe { libc::kill(child_pid, 0) } == 0;
    assert!(!alive, "child process {child_pid} should have been killed");
}

#[test]
#[ignore = "requires live nix daemon"]
fn live_dedicated_flake_standalone() {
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
        .unwrap();
    assert_eq!(res.returncode, 0, "output: {}", res.output);
    assert!(res.output.contains("\"standalone\": true"));
    assert!(res.output.contains("PAGER=cat"));
}

#[test]
#[ignore = "requires live nix daemon"]
fn live_merge_project_and_agent_flakes_with_pure_isolation() {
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
        .unwrap();
    assert_eq!(res.returncode, 0, "output: {}", res.output);
    assert!(res.output.contains("/bin/hello"), "output: {}", res.output);
    assert!(res.output.contains("/bin/jq"), "output: {}", res.output);
    assert!(
        res.output.contains("FLAKE=from_project_flake"),
        "output: {}",
        res.output
    );
    assert!(
        res.output.contains("AGENT=from_agent_flake"),
        "output: {}",
        res.output
    );
    assert!(
        res.output.contains("SHARED=agent_value"),
        "output: {}",
        res.output
    );
    assert!(res.output.contains("PAGER=cat"), "output: {}", res.output);
    assert!(res.output.contains("PH=1"), "output: {}", res.output);
    assert!(res.output.contains("AH=1"), "output: {}", res.output);
    assert!(res.output.contains("KEY=[]"), "output: {}", res.output);
    assert!(res.output.contains("HOST=[]"), "output: {}", res.output);
}

#[test]
#[ignore = "requires live nix daemon"]
fn live_project_flake_without_devshells_falls_back_to_agent_flake() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let repo = std::fs::canonicalize(repo_tmp.path()).unwrap();
    git_init_and_commit(&repo, &[("flake.nix", "{ outputs = { self }: {}; }\n")]);

    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        ..Default::default()
    });
    let res = env.execute("jq -n '{fallback: true}'", None, None).unwrap();
    assert_eq!(res.returncode, 0, "output: {}", res.output);
    assert!(res.output.contains("\"fallback\": true"));
}
