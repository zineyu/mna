use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use mna::agent::{AgentConfig, AgentEngine, SessionController, ToolRegistry};
use mna::core::{CancellationToken, EnvSnapshot, MemorySessionStore, SessionStatus, ToolMetadata};
use mna::env::{
    run_process_group, Environment, ExecError, ExecOptions, ExecOutput, ProcessOptions,
};
use mna::model::{DeterministicModel, DeterministicStep};
use mna::tools::{materialize_tool_bin_dir, CliToolRegistry, ENV_TOOLS_BIN_INTERNAL};
use serde_json::{json, Value};
use tempfile::TempDir;

fn mna_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mna"))
}

struct LocalBashEnv {
    cwd: PathBuf,
}

#[async_trait]
impl Environment for LocalBashEnv {
    async fn execute_streaming(
        &self,
        command: &str,
        opts: ExecOptions<'_>,
    ) -> Result<ExecOutput, ExecError> {
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        if let Some(extra) = opts.extra_env {
            for (k, v) in extra {
                env.insert(k.clone(), v.clone());
            }
            if let Some(bin_dir) = extra.get(ENV_TOOLS_BIN_INTERNAL) {
                let current_path = env.get("PATH").cloned().unwrap_or_default();
                let new_path = if current_path.is_empty() {
                    bin_dir.clone()
                } else {
                    format!("{bin_dir}:{current_path}")
                };
                env.insert("PATH".to_string(), new_path);
            }
        }
        let argv = vec!["bash".to_string(), "-c".to_string(), command.to_string()];
        run_process_group(
            &argv,
            command,
            ProcessOptions {
                cwd: &self.cwd,
                env: &env,
                timeout_secs: opts.timeout.unwrap_or(15),
                max_output_bytes: 64 * 1024,
                on_chunk: opts.on_chunk,
                cancel: opts.cancel,
            },
        )
        .await
    }

    fn env_snapshot(&self) -> EnvSnapshot {
        EnvSnapshot {
            cwd: self.cwd.display().to_string(),
            project_root: self.cwd.display().to_string(),
            is_git_project: true,
            agent_flake_nix: self.cwd.join(".mna/flake.nix").display().to_string(),
            project_flake_uri: "none".to_string(),
            devshell_attr: "default".to_string(),
            nix_pure: false,
            env_type: "local-bash".to_string(),
            system: std::env::consts::OS.to_string(),
            release: "test".to_string(),
            machine: std::env::consts::ARCH.to_string(),
        }
    }
}

fn run_bash_with_tools(bin_dir: &Path, script: &str) -> std::process::Output {
    let current_path = std::env::var("PATH").unwrap_or_default();
    Command::new("bash")
        .arg("-c")
        .arg(script)
        .env("PATH", format!("{}:{current_path}", bin_dir.display()))
        .output()
        .expect("bash execution failed")
}

#[test]
fn multicall_cli_tools_support_help_json_and_real_pipes() {
    let tmp = TempDir::new().unwrap();
    let bin_dir = tmp.path().join("bin");
    let names = CliToolRegistry::with_builtins().names();
    materialize_tool_bin_dir(&bin_dir, &mna_bin(), &names).unwrap();

    // Every tool supports --help via symlink.
    for name in &names {
        let out = run_bash_with_tools(&bin_dir, &format!("{name} --help"));
        assert!(
            out.status.success(),
            "{name} --help failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_ne!(String::from_utf8_lossy(&out.stdout).trim(), "");
    }

    // `mna tool <name> --help` also works directly.
    let sub_help = Command::new(mna_bin())
        .args(["tool", "mna-submit", "--help"])
        .output()
        .unwrap();
    assert!(sub_help.status.success());
    assert!(String::from_utf8_lossy(&sub_help.stdout).contains("mna-submit"));

    // Real pipe: stdin JSON -> mna-tools -> stdout JSON.
    let out = run_bash_with_tools(&bin_dir, r#"echo '{"name":"mna-env"}' | mna-tools"#);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["tools"][0]["name"], "mna-env");

    // Multi-stage pipeline: mna-env | jq transform | mna-submit | downstream jq reader.
    let pipeline = r#"set -euo pipefail
mna-env --field project_root \
  | jq -c '{summary: ("checked:" + .env.project_root), data: .env}' \
  | mna-submit \
  | jq -er 'select(.ok == true and .status == "submitted") | .summary'"#;
    let out = run_bash_with_tools(&bin_dir, pipeline);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout)
        .trim()
        .starts_with("checked:"));
}

#[tokio::test]
async fn agent_uses_only_shell_tool_and_completes_via_piped_mna_submit() {
    let tmp = TempDir::new().unwrap();
    let expected_root = tmp.path().display().to_string();

    let model = Arc::new(DeterministicModel::from_steps(vec![
        DeterministicStep::tool_call("c1", "shell", json!({ "command": "mna-tools" })),
        DeterministicStep::tool_call(
            "c2",
            "shell",
            json!({
                "command": "set -euo pipefail; echo '{\"fields\":[\"project_root\"]}' | mna-env | jq -c '{summary: (\"done:\" + .env.project_root)}' | mna-submit"
            }),
        ),
    ]));

    let store = Arc::new(MemorySessionStore::new());
    let tools = ToolRegistry::with_shell_dispatcher(mna_bin());
    let env = Arc::new(LocalBashEnv {
        cwd: tmp.path().to_path_buf(),
    });
    let engine = AgentEngine::new(
        Arc::clone(&model) as Arc<dyn mna::model::Model>,
        env,
        tools,
        AgentConfig::default(),
    );
    let mut ctrl = SessionController::new(engine, store);

    let outcome = ctrl
        .run_turn(
            Some("Inspect tools and submit via pipeline"),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(outcome.status, SessionStatus::Submitted);
    assert_eq!(outcome.summary, format!("done:{expected_root}"));

    // Verify ONLY the single `shell` tool was ever exposed to the model.
    let recorded_tools = model.recorded_tools();
    assert_eq!(recorded_tools.len(), 2);
    for turn_tools in recorded_tools {
        assert_eq!(turn_tools.len(), 1);
        assert_eq!(turn_tools[0].name, "shell");
    }

    // Verify last tool result metadata marks `submitted = true`.
    let last_msg = ctrl.session().unwrap().messages.last().unwrap();
    match last_msg {
        mna::core::Message::Tool {
            tool_name, result, ..
        } => {
            assert_eq!(tool_name, "shell");
            assert!(matches!(
                result.metadata,
                ToolMetadata::Shell {
                    exit_code: 0,
                    submitted: true,
                    ..
                }
            ));
        }
        other => panic!("expected tool message, got {other:?}"),
    }
}
