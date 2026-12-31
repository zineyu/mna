use std::ffi::OsString;
use std::io::{Read, Write};

use clap::Parser;
use serde_json::{json, Value};

use crate::protocol::{
    parse_cli_args, read_json_input, write_json_error, write_json_stdout, CliToolSpec,
};
use crate::registry::{CliTool, CliToolRegistry};

const TOOL_NAME: &str = "mna-tools";

#[derive(Parser, Debug)]
#[command(
    name = "mna-tools",
    about = "List and inspect shell-internal Unix-style agent CLI tools as JSON.",
    after_help = r#"JSON INPUT (stdin pipe or --json):
  {"name": "mna-submit", "query": "finish"}

JSON OUTPUT (stdout):
  {"ok":true,"tool":"mna-tools","convention":{"json_io":true,"pipes":true,"help_flag":"--help"},"tools":[...]}

EXAMPLES:
  mna-tools
  mna-tools --name mna-submit --pretty
  echo '{"query":"env"}' | mna-tools
  mna-tools | jq -r '.tools[].name'"#
)]
struct ListArgs {
    /// Filter to an exact CLI tool name
    #[arg(short = 'n', long)]
    name: Option<String>,
    /// Case-insensitive substring filter on tool name or description
    #[arg(short = 'q', long)]
    query: Option<String>,
    /// Read JSON input directly from this argument instead of stdin
    #[arg(long)]
    json: Option<String>,
    /// Pretty-print JSON output
    #[arg(long)]
    pretty: bool,
}

pub struct ListToolsCli;

impl CliTool for ListToolsCli {
    fn name(&self) -> &'static str {
        TOOL_NAME
    }

    fn spec(&self) -> CliToolSpec {
        CliToolSpec {
            name: TOOL_NAME.to_string(),
            description: "List registered shell-internal agent CLI tools and their JSON schemas."
                .to_string(),
            usage: "mna-tools [--name <NAME>] [--query <TEXT>] [--json <JSON>] [--pretty]"
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "query": { "type": "string" }
                }
            }),
            output_schema: json!({
                "type": "object",
                "properties": {
                    "ok": { "type": "boolean" },
                    "tool": { "type": "string", "const": TOOL_NAME },
                    "convention": { "type": "object" },
                    "tools": { "type": "array" }
                },
                "required": ["ok", "tool", "convention", "tools"]
            }),
            examples: vec![
                "mna-tools".to_string(),
                "mna-tools --name mna-submit --pretty".to_string(),
                "echo '{\"query\":\"env\"}' | mna-tools".to_string(),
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
        let parsed: ListArgs = match parse_cli_args(TOOL_NAME, args, stdout, stderr) {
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

        let (mut name_filter, mut query_filter) = match json_input {
            None => (None, None),
            Some(Value::Object(map)) => {
                let name = match map.get("name") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => {
                        write_json_error(stderr, TOOL_NAME, "JSON field `name` must be a string");
                        return 1;
                    }
                };
                let query = match map.get("query") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => {
                        write_json_error(stderr, TOOL_NAME, "JSON field `query` must be a string");
                        return 1;
                    }
                };
                (name, query)
            }
            Some(_) => {
                write_json_error(
                    stderr,
                    TOOL_NAME,
                    "JSON input must be an object {\"name\"?: string, \"query\"?: string}",
                );
                return 1;
            }
        };

        if let Some(cli_name) = parsed.name {
            name_filter = Some(cli_name);
        }
        if let Some(cli_query) = parsed.query {
            query_filter = Some(cli_query);
        }

        let needle = query_filter.map(|q| q.to_ascii_lowercase());
        let tools: Vec<CliToolSpec> = CliToolRegistry::with_builtins()
            .specs()
            .into_iter()
            .filter(|spec| {
                if let Some(ref exact) = name_filter {
                    if &spec.name != exact {
                        return false;
                    }
                }
                if let Some(ref q) = needle {
                    let hay_name = spec.name.to_ascii_lowercase();
                    let hay_desc = spec.description.to_ascii_lowercase();
                    if !hay_name.contains(q) && !hay_desc.contains(q) {
                        return false;
                    }
                }
                true
            })
            .collect();

        let response = json!({
            "ok": true,
            "tool": TOOL_NAME,
            "convention": {
                "json_io": true,
                "pipes": true,
                "help_flag": "--help"
            },
            "tools": tools,
        });
        write_json_stdout(stdout, &response, parsed.pretty)
    }
}
