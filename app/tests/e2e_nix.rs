use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use mna::agent::{AgentConfig, AgentEngine, SessionController, ToolRegistry};
use mna::core::{CancellationToken, MemorySessionStore, Message, SessionStatus};
use mna::env::{NixEnvironment, NixEnvironmentConfig, AGENT_FLAKE_DIR_NAME};
use mna::model::{DeterministicModel, DeterministicStep};
use serde_json::json;
use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires live nix daemon"]
#[allow(clippy::too_many_lines)]
async fn e2e_agent_merges_two_flakes_and_edits_own_flake_nix() {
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
            FLAKE_ONLY = "from_project_flake";
          };
        };
      });
    };
}
"#;
    std::fs::write(repo.join("flake.nix"), project_flake).unwrap();
    for args in [
        &["init"][..],
        &["config", "user.name", "Test User"][..],
        &["config", "user.email", "test@example.com"][..],
        &["add", "flake.nix"][..],
        &["commit", "-m", "init"][..],
    ] {
        assert!(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .unwrap()
            .success());
    }

    let nix_env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: repo.display().to_string(),
        agent_dir: Some(agent_tmp.path().to_path_buf()),
        pure: true,
        ..Default::default()
    });
    let resolved = nix_env.ensure_and_resolve(None).unwrap();
    assert!(resolved.agent_flake_nix.starts_with(&repo));
    assert!(resolved
        .agent_flake_nix
        .ends_with(format!("{AGENT_FLAKE_DIR_NAME}/flake.nix")));
    let flake_path_str = resolved.agent_flake_nix.display().to_string();

    let model = Arc::new(DeterministicModel::from_steps(vec![
        DeterministicStep::tool_call(
            "c1",
            "shell",
            json!({ "command": "echo \"BEFORE FLAKE=$FLAKE_ONLY PAGER=$PAGER\" && mna-tools --help >/dev/null && mna-env --field project_root" }),
        ),
        DeterministicStep::tool_call(
            "c2",
            "shell",
            json!({
                "command": format!(
                    "python3 -c \"from pathlib import Path; p=Path('{flake_path_str}'); p.write_text(p.read_text().replace('PAGER = \\\"cat\\\";', 'PAGER = \\\"cat\\\";\\n            AGENT_EDITED_VAR = \\\"updated_on_the_fly\\\";', 1))\""
                )
            }),
        ),
        DeterministicStep::tool_call(
            "c3",
            "shell",
            json!({ "command": "echo \"AFTER FLAKE=$FLAKE_ONLY EDITED=$AGENT_EDITED_VAR\"" }),
        ),
        DeterministicStep::tool_call(
            "c4",
            "shell",
            json!({ "command": "echo '{\"summary\":\"updated and verified\"}' | mna-submit" }),
        ),
    ]));

    let store = Arc::new(MemorySessionStore::new());
    let tools = ToolRegistry::with_shell_dispatcher(PathBuf::from(env!("CARGO_BIN_EXE_mna")));
    let engine = AgentEngine::new(model, Arc::new(nix_env), tools, AgentConfig::default());
    let mut ctrl = SessionController::new(engine, store);
    let res = ctrl
        .run_turn(
            Some("Update your dedicated flake.nix and verify"),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap_or_else(|err| {
            let flake_now = std::fs::read_to_string(&resolved.agent_flake_nix).unwrap_or_default();
            panic!(
                "agent run failed: {err}\nflake.nix:\n{flake_now}\nsession:\n{:#?}",
                ctrl.session()
            );
        });

    assert_eq!(res.status, SessionStatus::Submitted);
    assert_eq!(res.summary, "updated and verified");
    let msgs = &ctrl.session().unwrap().messages;
    let Message::System { content: sys, .. } = &msgs[0] else {
        panic!("expected system message");
    };
    assert!(sys.contains(&flake_path_str));
    assert!(sys.contains("allowed to inspect and edit"));
    let Message::Tool { result: r1, .. } = &msgs[3] else {
        panic!("expected tool message");
    };
    assert!(r1
        .output
        .contains("BEFORE FLAKE=from_project_flake PAGER=cat"));
    assert!(r1.output.contains("\"ok\":true"));
    let Message::Tool { result: r3, .. } = &msgs[7] else {
        panic!("expected tool message");
    };
    assert!(r3
        .output
        .contains("AFTER FLAKE=from_project_flake EDITED=updated_on_the_fly"));

    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "repo should remain clean, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}
