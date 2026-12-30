use mini_nix_agent_core::Message;

use crate::config::ContextConfig;

pub fn truncate_output(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return text.to_string();
    }
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let reserve = 64;
    if max_chars <= reserve {
        let end_byte = text
            .char_indices()
            .nth(max_chars)
            .map_or(text.len(), |(idx, _)| idx);
        return text[..end_byte].to_string();
    }
    let keep = max_chars - reserve;
    let head_chars = keep / 2;
    let tail_chars = keep - head_chars;
    let omitted = total_chars - head_chars - tail_chars;

    let head_end = text
        .char_indices()
        .nth(head_chars)
        .map_or(text.len(), |(idx, _)| idx);
    let tail_start = text
        .char_indices()
        .nth(total_chars - tail_chars)
        .map_or(text.len(), |(idx, _)| idx);

    format!(
        "{}\n... [truncated {omitted} chars] ...\n{}",
        &text[..head_end],
        &text[tail_start..]
    )
}

pub fn prepare_model_messages(
    messages: &[Message],
    cfg: &ContextConfig,
    last_prompt_tokens: u64,
) -> Vec<Message> {
    let should_compact = cfg
        .max_context_tokens
        .is_some_and(|limit| limit > 0 && last_prompt_tokens > (limit * 4) / 5);

    if !should_compact {
        return messages.to_vec();
    }

    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, msg)| matches!(msg, Message::Tool { .. }).then_some(idx))
        .collect();
    let keep_from = tool_indices
        .len()
        .saturating_sub(cfg.keep_recent_tool_results);
    let compact_cutoff = tool_indices.get(keep_from).copied().unwrap_or(0);

    messages
        .iter()
        .enumerate()
        .map(|(idx, msg)| {
            if idx < compact_cutoff {
                if let Message::Tool {
                    call_id,
                    tool_name,
                    result,
                    timestamp,
                } = msg
                {
                    if result.output.len() > 256 {
                        let char_count = result.output.chars().count();
                        let mut compacted = result.clone();
                        compacted.output =
                            format!("[compacted earlier tool output ({char_count} chars)]");
                        return Message::Tool {
                            call_id: call_id.clone(),
                            tool_name: tool_name.clone(),
                            result: compacted,
                            timestamp: *timestamp,
                        };
                    }
                }
            }
            msg.clone()
        })
        .collect()
}
