use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;

use clap::Parser;
use mna_core::SessionStatus;
use serde_json::{json, Value};

use crate::control::{write_submit_payload, SubmitPayload, ENV_SUBMIT_FILE};
use crate::protocol::{
    parse_cli_args, read_json_input, write_json_error, write_json_stdout, CliToolSpec,
};
use crate::registry::CliTool;

const TOOL_NAME: &str = "mna-submit";

#[derive(Parser, Debug)]
#[command(
    name = "mna-submit",
    about = "Finish the current agent task and emit a structured JSON submission result.",
    after_help = r#"JSON INPUT (stdin pipe or --json):
  {"summary": "Fixed bug and verified tests", "data": {...}}
  or a JSON string: "Fixed bug and verified tests"

JSON OUTPUT (stdout):
  {"ok":true,"tool":"mna-submit","status":"submitted","summary":"...","data":...}

EXAMPLES:
  mna-submit --summary "All tests pass"
  echo '{"summary":"Done","data":{"tests":12}}' | mna-submit
  mna-submit --json '{"summary":"Done"}' --pretty
  echo '{"summary":"Done"}' | mna-submit | jq -r '.status'"#
)]
struct SubmitArgs {
    /// Concise summary of changes made and verification performed
    #[arg(short = 's', long)]
    summary: Option<String>,
    /// Optional structured JSON data attached to the submission
    #[arg(long)]
    data: Option<String>,
    /// Read JSON input directly from this argument instead of stdin
    #[arg(long)]
    json: Option<String>,
    /// Pretty-print JSON output
    #[arg(long)]
    pretty: bool,
    /// Optional positional summary (overrides JSON input summary)
    #[arg(value_name = "SUMMARY")]
    positional_summary: Option<String>,
}

pub struct SubmitCli;

impl CliTool for SubmitCli {
    fn name(&self) -> &'static str {
        TOOL_NAME
    }

    fn spec(&self) -> CliToolSpec {
        CliToolSpec {
            name: TOOL_NAME.to_string(),
            description: "Finish the task once changes are complete and verified.".to_string(),
            usage: "mna-submit [--summary <TEXT> | --json <JSON> | <SUMMARY>] [--data <JSON>] [--pretty]".to_string(),
            input_schema: json!({
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "summary": { "type": "string" },
                            "data": {}
                        },
                        "required": ["summary"]
                    },
                    { "type": "string" }
                ]
            }),
            output_schema: json!({
                "type": "object",
                "properties": {
                    "ok": { "type": "boolean" },
                    "tool": { "type": "string", "const": TOOL_NAME },
                    "status": { "type": "string", "const": "submitted" },
                    "summary": { "type": "string" },
                    "data": {}
                },
                "required": ["ok", "tool", "status", "summary"]
            }),
            examples: vec![
                "mna-submit --summary \"All checks pass\"".to_string(),
                "echo '{\"summary\":\"All checks pass\"}' | mna-submit".to_string(),
                "echo '{\"summary\":\"Done\"}' | mna-submit | jq -r '.summary'".to_string(),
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
        let parsed: SubmitArgs = match parse_cli_args(TOOL_NAME, args, stdout, stderr) {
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

        let (mut summary, mut data) = match json_input {
            None => (None, None),
            Some(Value::String(s)) => (Some(s), None),
            Some(Value::Object(map)) => {
                let s = match map.get("summary") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => {
                        write_json_error(
                            stderr,
                            TOOL_NAME,
                            "JSON field `summary` must be a string",
                        );
                        return 1;
                    }
                };
                let d = map.get("data").cloned();
                (s, d)
            }
            Some(_) => {
                write_json_error(
                    stderr,
                    TOOL_NAME,
                    "JSON input must be an object {\"summary\": \"...\", \"data\"?: ...} or a string",
                );
                return 1;
            }
        };

        if let Some(cli_summary) = parsed.summary.or(parsed.positional_summary) {
            summary = Some(cli_summary);
        }

        if let Some(raw_data) = parsed.data {
            match serde_json::from_str::<Value>(&raw_data) {
                Ok(val) => data = Some(val),
                Err(err) => {
                    write_json_error(
                        stderr,
                        TOOL_NAME,
                        &format!("invalid JSON passed to --data: {err}"),
                    );
                    return 1;
                }
            }
        }

        let Some(final_summary) = summary
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            write_json_error(
                stderr,
                TOOL_NAME,
                "missing non-empty `summary` (pass --summary, a positional argument, or JSON {\"summary\": \"...\"})",
            );
            return 1;
        };

        let payload = SubmitPayload {
            status: SessionStatus::Submitted,
            summary: final_summary.clone(),
            data: data.clone(),
        };

        if let Some(submit_path) = std::env::var_os(ENV_SUBMIT_FILE).filter(|v| !v.is_empty()) {
            if let Err(err) = write_submit_payload(Path::new(&submit_path), &payload) {
                write_json_error(stderr, TOOL_NAME, &format!("{err:#}"));
                return 1;
            }
        }

        let mut response = json!({
            "ok": true,
            "tool": TOOL_NAME,
            "status": payload.status.as_str(),
            "summary": final_summary,
        });
        if let (Some(obj), Some(extra_data)) = (response.as_object_mut(), data) {
            obj.insert("data".to_string(), extra_data);
        }
        write_json_stdout(stdout, &response, parsed.pretty)
    }
}
