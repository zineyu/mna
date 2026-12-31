use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;

use clap::Parser;
use mna_core::EnvSnapshot;
use serde_json::{json, Map, Value};

use crate::control::{read_env_snapshot, ENV_SNAPSHOT_FILE};
use crate::protocol::{
    parse_cli_args, read_json_input, write_json_error, write_json_stdout, CliToolSpec,
};
use crate::registry::CliTool;

const TOOL_NAME: &str = "mna-env";

#[derive(Parser, Debug)]
#[command(
    name = "mna-env",
    about = "Inspect the current mna Nix shell environment snapshot as JSON.",
    after_help = r#"JSON INPUT (stdin pipe or --json):
  {"fields": ["project_root", "agent_flake_nix"]}

JSON OUTPUT (stdout):
  {"ok":true,"tool":"mna-env","env":{...}}

EXAMPLES:
  mna-env
  mna-env --field project_root --field agent_flake_nix --pretty
  echo '{"fields":["project_root"]}' | mna-env
  mna-env | jq -r '.env.project_root'"#
)]
struct EnvInfoArgs {
    /// Return only specific snapshot fields (repeatable)
    #[arg(short = 'f', long = "field")]
    fields: Vec<String>,
    /// Read JSON input directly from this argument instead of stdin
    #[arg(long)]
    json: Option<String>,
    /// Pretty-print JSON output
    #[arg(long)]
    pretty: bool,
}

fn fallback_snapshot() -> EnvSnapshot {
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    EnvSnapshot {
        cwd: cwd.clone(),
        project_root: cwd,
        env_type: "host".to_string(),
        system: std::env::consts::OS.to_string(),
        machine: std::env::consts::ARCH.to_string(),
        ..Default::default()
    }
}

pub struct EnvInfoCli;

impl CliTool for EnvInfoCli {
    fn name(&self) -> &'static str {
        TOOL_NAME
    }

    fn spec(&self) -> CliToolSpec {
        CliToolSpec {
            name: TOOL_NAME.to_string(),
            description: "Inspect the current Nix shell environment snapshot as JSON.".to_string(),
            usage: "mna-env [--field <FIELD>]... [--json <JSON>] [--pretty]".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "fields": {
                        "type": "array",
                        "items": { "type": "string" }
                    }
                }
            }),
            output_schema: json!({
                "type": "object",
                "properties": {
                    "ok": { "type": "boolean" },
                    "tool": { "type": "string", "const": TOOL_NAME },
                    "env": { "type": "object" }
                },
                "required": ["ok", "tool", "env"]
            }),
            examples: vec![
                "mna-env".to_string(),
                "mna-env --field project_root --field agent_flake_nix".to_string(),
                "echo '{\"fields\":[\"project_root\"]}' | mna-env".to_string(),
            ],
        }
    }

    fn run(
        &self,
        args: &[OsString],
        stdin: &mut dyn Read,
        stdin_is_tty: bool,
        stdout: &mut dyn Write,
        stderr: &mut dyn Write,
    ) -> i32 {
        let parsed: EnvInfoArgs = match parse_cli_args(TOOL_NAME, args, stdout, stderr) {
            Ok(a) => a,
            Err(code) => return code,
        };

        let json_input = match read_json_input(parsed.json.as_deref(), stdin, stdin_is_tty) {
            Ok(val) => val,
            Err(err) => {
                write_json_error(stderr, TOOL_NAME, &err.to_string());
                return 1;
            }
        };

        let mut fields = match json_input {
            None => Vec::new(),
            Some(Value::Object(map)) => match map.get("fields") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        if let Value::String(s) = item {
                            out.push(s.clone());
                        } else {
                            write_json_error(
                                stderr,
                                TOOL_NAME,
                                "JSON field `fields` must be an array of strings",
                            );
                            return 1;
                        }
                    }
                    out
                }
                Some(_) => {
                    write_json_error(
                        stderr,
                        TOOL_NAME,
                        "JSON field `fields` must be an array of strings",
                    );
                    return 1;
                }
            },
            Some(_) => {
                write_json_error(
                    stderr,
                    TOOL_NAME,
                    "JSON input must be an object {\"fields\"?: [string]}",
                );
                return 1;
            }
        };

        if !parsed.fields.is_empty() {
            fields = parsed.fields;
        }

        let snapshot = std::env::var_os(ENV_SNAPSHOT_FILE)
            .filter(|v| !v.is_empty())
            .and_then(|p| read_env_snapshot(Path::new(&p)).ok().flatten())
            .unwrap_or_else(fallback_snapshot);

        let Ok(Value::Object(full_value)) = serde_json::to_value(snapshot) else {
            write_json_error(
                stderr,
                TOOL_NAME,
                "failed to serialize environment snapshot",
            );
            return 1;
        };

        let env_obj = if fields.is_empty() {
            Value::Object(full_value)
        } else {
            let valid_fields: Vec<&str> = full_value.keys().map(String::as_str).collect();
            let mut filtered = Map::new();
            for key in fields {
                if let Some(val) = full_value.get(&key) {
                    filtered.insert(key, val.clone());
                } else {
                    write_json_error(
                        stderr,
                        TOOL_NAME,
                        &format!(
                            "unknown field `{key}`; valid fields: {}",
                            valid_fields.join(", ")
                        ),
                    );
                    return 1;
                }
            }
            Value::Object(filtered)
        };

        let response = json!({
            "ok": true,
            "tool": TOOL_NAME,
            "env": env_obj,
        });
        write_json_stdout(stdout, &response, parsed.pretty)
    }
}
