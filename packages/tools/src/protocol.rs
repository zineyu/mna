use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};

use anyhow::{anyhow, Result};
use clap::error::ErrorKind as ClapErrorKind;
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CliToolSpec {
    pub name: String,
    pub description: String,
    pub usage: String,
    pub input_schema: Value,
    pub output_schema: Value,
    pub examples: Vec<String>,
}

pub fn read_json_input(
    json_arg: Option<&str>,
    stdin: &mut dyn Read,
    stdin_is_tty: bool,
) -> Result<Option<Value>> {
    if let Some(raw) = json_arg {
        let value = serde_json::from_str::<Value>(raw)
            .map_err(|err| anyhow!("invalid JSON passed to --json: {err}"))?;
        return Ok(Some(value));
    }

    if !stdin_is_tty {
        let mut raw = String::new();
        stdin
            .read_to_string(&mut raw)
            .map_err(|err| anyhow!("failed to read stdin: {err}"))?;
        if raw.trim().is_empty() {
            return Ok(None);
        }
        let value = serde_json::from_str::<Value>(&raw)
            .map_err(|err| anyhow!("invalid JSON on stdin: {err}"))?;
        return Ok(Some(value));
    }

    Ok(None)
}

pub fn write_json_stdout(stdout: &mut dyn Write, value: &Value, pretty: bool) -> i32 {
    let encoded = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };
    let Ok(text) = encoded else {
        return 1;
    };
    if let Err(err) = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
    {
        return i32::from(err.kind() != ErrorKind::BrokenPipe);
    }
    0
}

pub fn write_json_error(stderr: &mut dyn Write, tool: &str, message: &str) {
    let payload = json!({
        "ok": false,
        "tool": tool,
        "error": message,
    });
    if let Ok(text) = serde_json::to_string(&payload) {
        let _ = stderr
            .write_all(text.as_bytes())
            .and_then(|()| stderr.write_all(b"\n"))
            .and_then(|()| stderr.flush());
    }
}

pub fn parse_cli_args<T: Parser>(
    tool_name: &str,
    args: &[OsString],
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<T, i32> {
    match T::try_parse_from(args) {
        Ok(parsed) => Ok(parsed),
        Err(err) => match err.kind() {
            ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion => {
                let text = err.to_string();
                let res = stdout
                    .write_all(text.as_bytes())
                    .and_then(|()| stdout.flush());
                match res {
                    Ok(()) => Err(0),
                    Err(io_err) if io_err.kind() == ErrorKind::BrokenPipe => Err(0),
                    Err(_) => Err(1),
                }
            }
            _ => {
                write_json_error(stderr, tool_name, &err.to_string());
                Err(2)
            }
        },
    }
}
