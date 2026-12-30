use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;

use mini_nix_agent_env::ExecOutput;
use mini_nix_agent_model::ToolDefinition;

pub const SUBMISSION_MARKER: &str = "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT";

pub fn builtin_tools() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "bash".to_string(),
            description: "Execute a single non-interactive bash command inside the merged Nix flake shell environment.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The bash command to execute."
                    }
                },
                "required": ["command"]
            }),
        },
        ToolDefinition {
            name: "submit".to_string(),
            description: "Finish the task once all changes are complete and verified, returning a concise summary.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "Concise summary of changes made and verification performed."
                    }
                },
                "required": ["summary"]
            }),
        },
    ]
}

pub fn now_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn truncate_output(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let reserve = 64;
    if max_chars <= reserve {
        return chars[..max_chars].iter().collect();
    }
    let keep = max_chars - reserve;
    let head = keep / 2;
    let tail = keep - head;
    let omitted = chars.len() - head - tail;
    let head_str: String = chars[..head].iter().collect();
    let tail_str: String = chars[chars.len() - tail..].iter().collect();
    format!("{head_str}\n... [truncated {omitted} chars] ...\n{tail_str}")
}

/// Check whether command stdout signals task submission.
/// Deliberately inspects `output.stdout` only (never `stderr`, `hook_output`, or `env_warning`).
pub fn check_submission(output: &ExecOutput) -> Option<String> {
    if output.returncode != 0 {
        return None;
    }
    let trimmed = output.stdout.trim_start();
    let (first_line, rest) = match trimmed.split_once('\n') {
        Some((first, r)) => (first, r),
        None => (trimmed, ""),
    };
    if first_line.trim() == SUBMISSION_MARKER {
        Some(rest.to_string())
    } else {
        None
    }
}
