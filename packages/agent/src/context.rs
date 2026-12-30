use mini_nix_agent_model::{Message, Role};

pub const FOLD_MIN_CHARS: usize = 600;
pub const FOLD_PREVIEW_CHARS: usize = 200;

fn is_observation_message(idx: usize, msg: &Message) -> bool {
    if msg.role == Role::Tool {
        return true;
    }
    msg.role == Role::User && idx > 1 && msg.content.contains("<returncode>")
}

fn extract_returncode(content: &str) -> Option<String> {
    let start = content.find("<returncode>")? + "<returncode>".len();
    let rest = &content[start..];
    let end = rest.find("</returncode>")?;
    Some(rest[..end].trim().to_string())
}

fn preview_text(text: &str, max_chars: usize) -> String {
    let single_line: String = text
        .chars()
        .take(max_chars)
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    single_line.trim().to_string()
}

/// Build the message window sent to the model by folding older large observations
/// while keeping the original `messages` vector untouched for persistence/replay.
pub fn build_model_context(
    messages: &[Message],
    keep_recent_observations: usize,
    fold_min_chars: usize,
    fold_preview_chars: usize,
) -> Vec<Message> {
    if keep_recent_observations == 0 {
        return messages.to_vec();
    }

    let obs_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| is_observation_message(idx, m).then_some(idx))
        .collect();

    if obs_indices.len() <= keep_recent_observations {
        return messages.to_vec();
    }

    let fold_upto = obs_indices.len() - keep_recent_observations;
    let fold_set = &obs_indices[..fold_upto];

    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            if fold_set.binary_search(&idx).is_err() {
                return msg.clone();
            }
            let char_len = msg.content.chars().count();
            if char_len < fold_min_chars {
                return msg.clone();
            }
            let rc_part = extract_returncode(&msg.content)
                .map(|rc| format!(", rc={rc}"))
                .unwrap_or_default();
            let preview = preview_text(&msg.content, fold_preview_chars);
            let mut folded = msg.clone();
            folded.content =
                format!("[folded observation: {char_len} chars{rc_part}; preview: {preview}...]");
            folded
        })
        .collect()
}
