pub mod control;
pub mod protocol;
pub mod registry;
pub mod tools;

pub use control::{
    read_env_snapshot, read_submit_payload, write_env_snapshot, write_submit_payload,
    SubmitPayload, ENV_SNAPSHOT_FILE, ENV_SUBMIT_FILE, ENV_TOOLS_BIN_INTERNAL,
    ENV_TOOL_BIN_OVERRIDE,
};
pub use protocol::{
    parse_cli_args, read_json_input, write_json_error, write_json_stdout, CliToolSpec,
};
pub use registry::{
    dispatch_argv0, materialize_tool_bin_dir, print_unknown_tool_error, resolve_tool_dispatcher,
    CliTool, CliToolRegistry,
};
pub use tools::{EnvInfoCli, ListToolsCli, SubmitCli};

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::Cursor;
    use std::sync::Mutex;

    use mna_core::{EnvSnapshot, SessionStatus};
    use serde_json::{json, Value};
    use tempfile::TempDir;

    use super::*;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn run_tool(
        tool: &dyn CliTool,
        args: &[&str],
        stdin_bytes: &[u8],
        stdin_is_tty: bool,
    ) -> (i32, String, String) {
        let mut os_args = vec![OsString::from(tool.name())];
        os_args.extend(args.iter().map(OsString::from));
        let mut stdin = Cursor::new(stdin_bytes);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = tool.run(&os_args, &mut stdin, stdin_is_tty, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    #[test]
    fn all_builtin_cli_tools_satisfy_contract() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reg = CliToolRegistry::with_builtins();
        assert_ne!(reg.names(), [] as [&str; 0]);

        for name in reg.names() {
            let tool = reg.get(name).unwrap();

            // 1. --help succeeds with exit 0 and writes help text to stdout.
            let (code, stdout, stderr) = run_tool(tool.as_ref(), &["--help"], b"", false);
            assert_eq!(code, 0, "{name} --help failed: stderr={stderr}");
            assert!(!stdout.trim().is_empty(), "{name} --help stdout empty");
            assert!(stderr.is_empty(), "{name} --help stderr not empty");

            // 2. Valid invocation returns valid JSON with ok=true and tool=<name>.
            let valid_stdin = if name == "mna-submit" {
                br#"{"summary":"contract ok"}"#.as_slice()
            } else {
                b"".as_slice()
            };
            let (code, stdout, stderr) = run_tool(tool.as_ref(), &[], valid_stdin, false);
            assert_eq!(code, 0, "{name} valid run failed: stderr={stderr}");
            let parsed: Value = serde_json::from_str(&stdout)
                .unwrap_or_else(|e| panic!("{name} stdout not JSON: {e}\n{stdout}"));
            assert_eq!(parsed["ok"], true, "{name} ok!=true: {parsed}");
            assert_eq!(parsed["tool"], name, "{name} tool mismatch: {parsed}");

            // 3. Invalid JSON on piped stdin returns non-zero and JSON error on stderr.
            let (code, stdout, stderr) = run_tool(tool.as_ref(), &[], b"{not-json", false);
            assert_ne!(code, 0, "{name} should reject invalid JSON");
            assert!(stdout.is_empty(), "{name} should not write stdout on error");
            let err_json: Value = serde_json::from_str(&stderr)
                .unwrap_or_else(|e| panic!("{name} stderr not JSON: {e}\n{stderr}"));
            assert_eq!(err_json["ok"], false);
            assert_eq!(err_json["tool"], name);

            // 4. Unknown flag returns exit 2 and JSON error on stderr.
            let (code, stdout, stderr) =
                run_tool(tool.as_ref(), &["--nonexistent-flag"], b"", false);
            assert_eq!(code, 2, "{name} unknown flag should exit 2");
            assert_eq!(stdout, "");
            let err_json: Value = serde_json::from_str(&stderr)
                .unwrap_or_else(|e| panic!("{name} flag stderr not JSON: {e}\n{stderr}"));
            assert_eq!(err_json["ok"], false);
            assert_eq!(err_json["tool"], name);
        }
    }

    #[test]
    fn submit_cli_supports_json_stdin_flags_override_and_atomic_file() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = TempDir::new().unwrap();
        let submit_file = tmp.path().join("submit.json");
        std::env::set_var(ENV_SUBMIT_FILE, &submit_file);

        let tool = SubmitCli;

        // Missing summary fails without writing submit file.
        let (code, _out, err) = run_tool(&tool, &[], b"", false);
        assert_eq!(code, 1);
        let err_json: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(err_json["ok"], false);
        assert!(!submit_file.exists());

        // JSON string input on stdin.
        let (code, out, err) = run_tool(&tool, &[], br#""from string""#, false);
        assert_eq!(code, 0, "stderr={err}");
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["summary"], "from string");
        assert_eq!(
            read_submit_payload(&submit_file).unwrap(),
            Some(SubmitPayload {
                status: SessionStatus::Submitted,
                summary: "from string".to_string(),
                data: None,
            })
        );

        // CLI flag overrides JSON stdin summary; JSON data preserved; --pretty formats multi-line.
        let (code, out, err) = run_tool(
            &tool,
            &["--summary", "from flag", "--pretty"],
            br#"{"summary":"from json","data":{"passed":5}}"#,
            false,
        );
        assert_eq!(code, 0, "stderr={err}");
        assert!(out.contains('\n') && out.lines().count() > 2);
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["summary"], "from flag");
        assert_eq!(val["data"], json!({"passed": 5}));
        assert_eq!(
            read_submit_payload(&submit_file).unwrap(),
            Some(SubmitPayload {
                status: SessionStatus::Submitted,
                summary: "from flag".to_string(),
                data: Some(json!({"passed": 5})),
            })
        );

        // --json argument works when stdin is TTY (not read).
        let (code, out, err) = run_tool(
            &tool,
            &["--json", r#"{"summary":"via --json"}"#],
            b"ignored",
            true,
        );
        assert_eq!(code, 0, "stderr={err}");
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(val["summary"], "via --json");

        std::env::remove_var(ENV_SUBMIT_FILE);
    }

    #[test]
    fn list_tools_cli_filters_by_name_and_query_and_stdin_json() {
        let tool = ListToolsCli;

        let (code, out, err) = run_tool(&tool, &[], b"", false);
        assert_eq!(code, 0, "stderr={err}");
        let all: Value = serde_json::from_str(&out).unwrap();
        let names: Vec<&str> = all["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"mna-submit"));
        assert!(names.contains(&"mna-tools"));
        assert!(names.contains(&"mna-env"));

        let (code, out, _) = run_tool(&tool, &["--name", "mna-submit"], b"", false);
        assert_eq!(code, 0);
        let filtered: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(filtered["tools"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["tools"][0]["name"], "mna-submit");

        let (code, out, _) = run_tool(&tool, &[], br#"{"query":"nix shell"}"#, false);
        assert_eq!(code, 0);
        let queried: Value = serde_json::from_str(&out).unwrap();
        assert!(queried["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "mna-env"));
    }

    #[test]
    fn env_info_cli_reads_snapshot_and_filters_fields() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = TempDir::new().unwrap();
        let snap_path = tmp.path().join("env.json");
        let snap = EnvSnapshot {
            cwd: "/proj/sub".to_string(),
            project_root: "/proj".to_string(),
            is_git_project: true,
            agent_flake_nix: "/proj/.mna/flake.nix".to_string(),
            project_flake_uri: "git+file:///proj".to_string(),
            devshell_attr: "default".to_string(),
            nix_pure: true,
            env_type: "nix".to_string(),
            system: "Linux".to_string(),
            release: "6.x".to_string(),
            machine: "x86_64".to_string(),
        };
        write_env_snapshot(&snap_path, &snap).unwrap();
        std::env::set_var(ENV_SNAPSHOT_FILE, &snap_path);

        let tool = EnvInfoCli;

        let (code, out, err) = run_tool(
            &tool,
            &[],
            br#"{"fields":["project_root","nix_pure"]}"#,
            false,
        );
        assert_eq!(code, 0, "stderr={err}");
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            val["env"],
            json!({"project_root": "/proj", "nix_pure": true})
        );

        let (code, out, err) = run_tool(
            &tool,
            &["--field", "agent_flake_nix"],
            br#"{"fields":["project_root"]}"#,
            false,
        );
        assert_eq!(code, 0, "stderr={err}");
        let val: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            val["env"],
            json!({"agent_flake_nix": "/proj/.mna/flake.nix"})
        );

        let (code, _out, err) = run_tool(&tool, &["--field", "no_such_field"], b"", false);
        assert_eq!(code, 1);
        let err_json: Value = serde_json::from_str(&err).unwrap();
        assert_eq!(err_json["ok"], false);
        assert!(err_json["error"]
            .as_str()
            .unwrap()
            .contains("unknown field"));

        std::env::remove_var(ENV_SNAPSHOT_FILE);
    }
}
