use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use genai::adapter::AdapterKind;
use genai::chat::{
    CacheControl, ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, ContentPart,
    MessageContent, Tool, ToolCall as GenAiToolCall, ToolResponse, Usage,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{Client, ModelIden, WebConfig};
use mini_nix_agent_core::{CancellationToken, Message, TokenUsage, ToolCall, ToolDefinition};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    is_retryable_status, Model, ModelConfig, ModelDelta, ModelDescriptor, ModelError, ModelRequest,
    ModelResponse,
};

pub struct GenAiModel {
    pub config: ModelConfig,
    descriptor: ModelDescriptor,
    adapter_kind: AdapterKind,
    client: Client,
    options: ChatOptions,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

fn resolve_base_url(config: &ModelConfig, adapter_kind: AdapterKind) -> Option<String> {
    let env_name = match adapter_kind {
        AdapterKind::OpenAI | AdapterKind::OpenAIResp => Some("OPENAI_BASE_URL"),
        AdapterKind::Anthropic => Some("ANTHROPIC_BASE_URL"),
        AdapterKind::Gemini => Some("GEMINI_BASE_URL"),
        AdapterKind::DeepSeek => Some("DEEPSEEK_BASE_URL"),
        AdapterKind::Ollama => Some("OLLAMA_HOST"),
        _ => None,
    };
    let raw = config
        .base_url
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| env_name.and_then(env_nonempty))?;
    let trimmed = raw.trim_end_matches('/');
    Some(match adapter_kind {
        AdapterKind::Anthropic => {
            if trimmed.ends_with("/v1") {
                format!("{trimmed}/")
            } else {
                format!("{trimmed}/v1/")
            }
        }
        _ => format!("{trimmed}/"),
    })
}

fn resolve_auth(config: &ModelConfig, adapter_kind: AdapterKind) -> AuthData {
    if let Some(key) = config.api_key.as_deref().filter(|s| !s.is_empty()) {
        return AuthData::from_single(key.to_string());
    }
    if let Some(env_name) = config.api_key_env.as_deref().filter(|s| !s.is_empty()) {
        return AuthData::from_env(env_name.to_string());
    }
    match adapter_kind.default_key_env_name() {
        Some(env_name) => AuthData::from_env(env_name.to_string()),
        None => AuthData::None,
    }
}

fn is_retryable_error(err: &genai::Error) -> bool {
    if let Some(status) = err.status() {
        return is_retryable_status(status.as_u16());
    }
    matches!(
        err,
        genai::Error::WebModelCall { .. } | genai::Error::WebAdapterCall { .. }
    )
}

fn retry_delay_ms(attempt: usize) -> u64 {
    let base_ms = ((1u64 << attempt.min(3)).min(8)) * 1000;
    let jitter_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::from(d.subsec_nanos()) % 500);
    base_ms + jitter_ms
}

fn extract_usage(usage: &Usage) -> TokenUsage {
    TokenUsage {
        prompt_tokens: nonnegative_u64(usage.prompt_tokens.unwrap_or(0)),
        cached_tokens: nonnegative_u64(
            usage
                .prompt_tokens_details
                .as_ref()
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0),
        ),
        completion_tokens: nonnegative_u64(usage.completion_tokens.unwrap_or(0)),
    }
}

fn extract_response_parts(
    content_parts: Vec<ContentPart>,
    top_reasoning: Option<String>,
) -> (String, Option<String>, Vec<String>, Vec<ToolCall>) {
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut thought_signatures = Vec::new();
    let mut reasoning_parts = Vec::new();
    if let Some(rc) = top_reasoning {
        if !rc.is_empty() {
            reasoning_parts.push(rc);
        }
    }
    for part in content_parts {
        match part {
            ContentPart::Text(t) => text_parts.push(t),
            ContentPart::ToolCall(tc) => tool_calls.push(ToolCall {
                id: tc.call_id,
                name: tc.fn_name,
                arguments: tc.fn_arguments,
                thought_signatures: tc.thought_signatures,
            }),
            ContentPart::ThoughtSignature(sig) => thought_signatures.push(sig),
            ContentPart::ReasoningContent(rc)
                if !rc.is_empty() && !reasoning_parts.iter().any(|existing| existing == &rc) =>
            {
                reasoning_parts.push(rc);
            }
            _ => {}
        }
    }
    let content = text_parts.join("\n");
    let reasoning = (!reasoning_parts.is_empty()).then(|| reasoning_parts.join("\n"));
    (content, reasoning, thought_signatures, tool_calls)
}

fn emit(tx: Option<&UnboundedSender<ModelDelta>>, delta: ModelDelta) {
    if let Some(tx) = tx {
        let _ = tx.send(delta);
    }
}

fn finalize_stream_end(
    end: genai::chat::StreamEnd,
    streamed_text: String,
    streamed_reasoning: String,
    streamed_sigs: Vec<String>,
    streamed_tool_calls: Vec<ToolCall>,
) -> ModelResponse {
    let usage = end
        .captured_usage
        .as_ref()
        .map_or_else(TokenUsage::default, extract_usage);
    let parts = end
        .captured_content
        .map(MessageContent::into_parts)
        .unwrap_or_default();
    let (mut content, mut reasoning, mut thought_signatures, mut tool_calls) =
        extract_response_parts(parts, end.captured_reasoning_content);
    if content.is_empty() && !streamed_text.is_empty() {
        content = streamed_text;
    }
    if reasoning.is_none() && !streamed_reasoning.is_empty() {
        reasoning = Some(streamed_reasoning);
    }
    if thought_signatures.is_empty() && !streamed_sigs.is_empty() {
        thought_signatures = streamed_sigs;
    }
    if tool_calls.is_empty() && !streamed_tool_calls.is_empty() {
        tool_calls = streamed_tool_calls;
    }
    ModelResponse {
        content,
        reasoning,
        thought_signatures,
        tool_calls,
        usage,
    }
}

impl GenAiModel {
    pub fn new(config: ModelConfig, adapter_kind: AdapterKind) -> Result<Self> {
        let base_url = resolve_base_url(&config, adapter_kind);
        let auth = resolve_auth(&config, adapter_kind);
        let web_config =
            WebConfig::default().with_timeout(Duration::from_secs(config.timeout_secs.max(1)));

        let client = Client::builder()
            .with_adapter_kind(adapter_kind)
            .with_web_config(web_config)
            .with_auth_resolver_fn(move |_model: ModelIden| Ok(Some(auth.clone())))
            .with_service_target_resolver_fn(move |mut target: genai::ServiceTarget| {
                if let Some(url) = base_url.clone() {
                    target.endpoint = Endpoint::from_owned(url);
                }
                Ok(target)
            })
            .build()
            .context("failed to build genai client")?;

        let use_anthropic_cache =
            config.prompt_caching && matches!(adapter_kind, AdapterKind::Anthropic);

        let mut options = ChatOptions::default();
        if let Some(temperature) = config.temperature {
            options = options.with_temperature(temperature);
        }
        if let Some(max_tokens) = config.max_tokens {
            options = options.with_max_tokens(max_tokens);
        }
        if let Some(top_p) = config.top_p {
            options = options.with_top_p(top_p);
        }
        if use_anthropic_cache {
            options = options.with_cache_control(CacheControl::Ephemeral);
        }

        let provider = if config.provider.trim().is_empty() {
            adapter_kind.as_lower_str().to_string()
        } else {
            config.provider.clone()
        };
        let descriptor = ModelDescriptor {
            provider,
            model_name: config.model_name.clone(),
        };

        Ok(Self {
            config,
            descriptor,
            adapter_kind,
            client,
            options,
        })
    }

    fn use_anthropic_cache(&self) -> bool {
        self.config.prompt_caching && matches!(self.adapter_kind, AdapterKind::Anthropic)
    }

    fn build_request(&self, messages: &[Message], tools: &[ToolDefinition]) -> ChatRequest {
        let use_cache = self.use_anthropic_cache();
        let mut system_parts = Vec::new();
        let mut chat_messages = Vec::new();

        for message in messages {
            match message {
                Message::System { content, .. } => system_parts.push(content.as_str()),
                Message::User { content, .. } => {
                    chat_messages.push(ChatMessage::user(content.clone()));
                }
                Message::Assistant {
                    content,
                    reasoning,
                    thought_signatures,
                    tool_calls,
                    ..
                } => {
                    if tool_calls.is_empty() && reasoning.is_none() && thought_signatures.is_empty()
                    {
                        chat_messages.push(ChatMessage::assistant(content.clone()));
                    } else {
                        let mut parts = Vec::new();
                        if let Some(rc) = reasoning {
                            parts.push(ContentPart::ReasoningContent(rc.clone()));
                        }
                        for sig in thought_signatures {
                            parts.push(ContentPart::ThoughtSignature(sig.clone()));
                        }
                        if !content.is_empty() {
                            parts.push(ContentPart::Text(content.clone()));
                        }
                        for tc in tool_calls {
                            parts.push(ContentPart::ToolCall(GenAiToolCall {
                                call_id: tc.id.clone(),
                                fn_name: tc.name.clone(),
                                fn_arguments: tc.arguments.clone(),
                                thought_signatures: tc.thought_signatures.clone(),
                            }));
                        }
                        chat_messages
                            .push(ChatMessage::assistant(MessageContent::from_parts(parts)));
                    }
                }
                Message::Tool {
                    call_id,
                    tool_name,
                    result,
                    ..
                } => {
                    let tr = ToolResponse::new(call_id.clone(), result.format_for_llm())
                        .with_fn_name(tool_name.clone());
                    chat_messages.push(ChatMessage::from(tr));
                }
            }
        }

        if use_cache {
            if let Some(last) = chat_messages.pop() {
                chat_messages.push(last.with_options(CacheControl::Ephemeral));
            }
            if !system_parts.is_empty() {
                chat_messages.insert(
                    0,
                    ChatMessage::system(system_parts.join("\n\n"))
                        .with_options(CacheControl::Ephemeral),
                );
            }
        }

        let mut request = ChatRequest::new(chat_messages);
        if !use_cache && !system_parts.is_empty() {
            request = request.with_system(system_parts.join("\n\n"));
        }

        if !tools.is_empty() {
            let last_idx = tools.len() - 1;
            let genai_tools: Vec<Tool> = tools
                .iter()
                .enumerate()
                .map(|(idx, t)| {
                    let mut tool = Tool::new(t.name.clone())
                        .with_description(t.description.clone())
                        .with_schema(t.parameters.clone());
                    if use_cache && idx == last_idx {
                        tool = tool.with_cache_control(CacheControl::Ephemeral);
                    }
                    tool
                })
                .collect();
            request = request.with_tools(genai_tools);
        }

        request
    }

    async fn exec_streaming_attempt(
        &self,
        model: ModelIden,
        chat_req: ChatRequest,
        delta_tx: &UnboundedSender<ModelDelta>,
        cancel: &CancellationToken,
    ) -> StreamAttemptOutcome {
        let stream_opts = self
            .options
            .clone()
            .with_capture_usage(true)
            .with_capture_content(true)
            .with_capture_reasoning_content(true)
            .with_capture_tool_calls(true);

        let stream_resp = tokio::select! {
            res = self.client.exec_chat_stream(model, chat_req, Some(&stream_opts)) => {
                match res {
                    Ok(resp) => resp,
                    Err(err) => return StreamAttemptOutcome::Error { err, emitted_any: false },
                }
            }
            () = cancel.cancelled() => return StreamAttemptOutcome::Cancelled,
        };

        let mut stream = stream_resp.stream;
        let mut emitted_any = false;
        let mut streamed_text = String::new();
        let mut streamed_reasoning = String::new();
        let mut streamed_sigs = Vec::new();
        let mut streamed_tool_calls = Vec::new();

        loop {
            let next_ev = tokio::select! {
                ev = stream.next() => ev,
                () = cancel.cancelled() => return StreamAttemptOutcome::Cancelled,
            };

            match next_ev {
                Some(Ok(ChatStreamEvent::Chunk(chunk))) => {
                    if !chunk.content.is_empty() {
                        emitted_any = true;
                        streamed_text.push_str(&chunk.content);
                        let _ = delta_tx.send(ModelDelta::Text(chunk.content));
                    }
                }
                Some(Ok(ChatStreamEvent::ReasoningChunk(chunk))) => {
                    if !chunk.content.is_empty() {
                        emitted_any = true;
                        streamed_reasoning.push_str(&chunk.content);
                        let _ = delta_tx.send(ModelDelta::Reasoning(chunk.content));
                    }
                }
                Some(Ok(ChatStreamEvent::ThoughtSignatureChunk(chunk))) => {
                    if !chunk.content.is_empty() {
                        streamed_sigs.push(chunk.content);
                    }
                }
                Some(Ok(ChatStreamEvent::ToolCallChunk(tc_chunk))) => {
                    streamed_tool_calls.push(ToolCall {
                        id: tc_chunk.tool_call.call_id,
                        name: tc_chunk.tool_call.fn_name,
                        arguments: tc_chunk.tool_call.fn_arguments,
                        thought_signatures: tc_chunk.tool_call.thought_signatures,
                    });
                }
                Some(Ok(ChatStreamEvent::End(end))) => {
                    return StreamAttemptOutcome::Done(finalize_stream_end(
                        end,
                        streamed_text,
                        streamed_reasoning,
                        streamed_sigs,
                        streamed_tool_calls,
                    ));
                }
                Some(Ok(ChatStreamEvent::Start | ChatStreamEvent::Heartbeat)) => {}
                Some(Err(err)) => {
                    return StreamAttemptOutcome::Error { err, emitted_any };
                }
                None => {
                    return StreamAttemptOutcome::Done(ModelResponse {
                        content: streamed_text,
                        reasoning: (!streamed_reasoning.is_empty()).then_some(streamed_reasoning),
                        thought_signatures: streamed_sigs,
                        tool_calls: streamed_tool_calls,
                        usage: TokenUsage::default(),
                    });
                }
            }
        }
    }
}

enum StreamAttemptOutcome {
    Done(ModelResponse),
    Cancelled,
    Error {
        err: genai::Error,
        emitted_any: bool,
    },
}

#[async_trait]
impl Model for GenAiModel {
    fn descriptor(&self) -> &ModelDescriptor {
        &self.descriptor
    }

    async fn generate(
        &self,
        request: &ModelRequest<'_>,
        delta_tx: Option<&UnboundedSender<ModelDelta>>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        let chat_req = self.build_request(request.messages, request.tools);
        let model = ModelIden::new(self.adapter_kind, self.config.model_name.clone());
        let attempts = self.config.max_retries.max(1);

        for attempt in 0..attempts {
            if cancel.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            emit(
                delta_tx,
                ModelDelta::RequestStarted {
                    attempt: attempt + 1,
                },
            );

            let err = if let Some(tx) = delta_tx.filter(|_| self.config.streaming) {
                match self
                    .exec_streaming_attempt(model.clone(), chat_req.clone(), tx, &cancel)
                    .await
                {
                    StreamAttemptOutcome::Done(resp) => return Ok(resp),
                    StreamAttemptOutcome::Cancelled => return Err(ModelError::Cancelled),
                    StreamAttemptOutcome::Error { err, emitted_any } => {
                        if emitted_any {
                            return Err(ModelError::Request(err.to_string()));
                        }
                        err
                    }
                }
            } else {
                let res = tokio::select! {
                    res = self.client.exec_chat(model.clone(), chat_req.clone(), Some(&self.options)) => res,
                    () = cancel.cancelled() => return Err(ModelError::Cancelled),
                };
                match res {
                    Ok(resp) => {
                        let usage = extract_usage(&resp.usage);
                        let (content, reasoning, thought_signatures, tool_calls) =
                            extract_response_parts(
                                resp.content.into_parts(),
                                resp.reasoning_content,
                            );
                        return Ok(ModelResponse {
                            content,
                            reasoning,
                            thought_signatures,
                            tool_calls,
                            usage,
                        });
                    }
                    Err(err) => err,
                }
            };

            let retryable = is_retryable_error(&err);
            if retryable && attempt + 1 < attempts {
                let delay_ms = retry_delay_ms(attempt);
                emit(
                    delta_tx,
                    ModelDelta::Retrying {
                        attempt: attempt + 1,
                        delay_ms,
                        reason: err.to_string(),
                    },
                );
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    () = cancel.cancelled() => return Err(ModelError::Cancelled),
                }
                continue;
            }
            return Err(ModelError::Request(err.to_string()));
        }

        Err(ModelError::Request("model request failed".to_string()))
    }
}

fn nonnegative_u64(value: i32) -> u64 {
    u64::try_from(value.max(0)).unwrap_or(0)
}
