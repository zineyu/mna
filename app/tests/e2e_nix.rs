use std::process::Command;

use mini_nix_agent::agent::{Agent, AgentConfig, ExitStatus};
use mini_nix_agent::env::{NixEnvironment, NixEnvironmentConfig, AGENT_FLAKE_DIR_NAME};
use mini_nix_agent::model::{DeterministicModel, DeterministicStep};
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

    let model = Box::new(DeterministicModel::from_steps(
        vec![
            DeterministicStep::tool_call(
                "c1",
                "bash",
                json!({ "command": "echo \"BEFORE FLAKE=$FLAKE_ONLY PAGER=$PAGER\"" }),
            ),
            DeterministicStep::tool_call(
                "c2",
                "bash",
                json!({
                    "command": format!(
                        "python3 -c \"from pathlib import Path; p=Path('{flake_path_str}'); p.write_text(p.read_text().replace('PAGER = \\\"cat\\\";', 'PAGER = \\\"cat\\\";\\n            AGENT_EDITED_VAR = \\\"updated_on_the_fly\\\";', 1))\""
                    )
                }),
            ),
            DeterministicStep::tool_call(
                "c3",
                "bash",
                json!({ "command": "echo \"AFTER FLAKE=$FLAKE_ONLY EDITED=$AGENT_EDITED_VAR\"" }),
            ),
            DeterministicStep::tool_call(
                "c4",
                "submit",
                json!({ "summary": "updated and verified" }),
            ),
        ],
        0.0,
    ));

    let mut agent = Agent::new(model, Box::new(nix_env), AgentConfig::default());
    let res = agent
        .run("Update your dedicated flake.nix and verify")
        .await
        .unwrap_or_else(|err| {
            let flake_now = std::fs::read_to_string(&resolved.agent_flake_nix).unwrap_or_default();
            panic!(
                "agent run failed: {err}\nflake.nix:\n{flake_now}\nmessages:\n{:#?}",
                agent.messages
            );
        });

    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert!(agent.messages[0].content.contains(&flake_path_str));
    assert!(agent.messages[0]
        .content
        .contains("allowed to inspect and edit"));
    assert!(agent.messages[3]
        .content
        .contains("BEFORE FLAKE=from_project_flake PAGER=cat"));
    assert!(agent.messages[7]
        .content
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
