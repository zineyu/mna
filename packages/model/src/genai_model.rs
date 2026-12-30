use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use genai::adapter::AdapterKind;
use genai::chat::{
    CacheControl, ChatMessage, ChatOptions, ChatRequest, ContentPart, MessageContent, Tool,
    ToolCall as GenAiToolCall, ToolResponse,
};
use genai::resolver::{AuthData, Endpoint};
use genai::{Client, ModelIden, WebConfig};
use serde_json::{json, Map, Value};

use crate::{
    compute_cost, is_retryable_status, Message, Model, ModelConfig, ModelResponse, ModelStats,
    ToolCall, ToolDefinition,
};

pub struct GenAiModel {
    pub config: ModelConfig,
    adapter_kind: AdapterKind,
    client: Client,
    options: ChatOptions,
    pub n_calls: usize,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub cost: f64,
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

impl GenAiModel {
    pub fn new(config: ModelConfig, adapter_kind: AdapterKind) -> Result<Self> {
        let base_url = resolve_base_url(&config, adapter_kind);
        let auth = resolve_auth(&config, adapter_kind);
        let web_config =
            WebConfig::default().with_timeout(Duration::from_secs(config.timeout.max(1)));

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
        if config.prompt_caching {
            options = options.with_cache_control(CacheControl::Ephemeral);
        }

        Ok(Self {
            config,
            adapter_kind,
            client,
            options,
            n_calls: 0,
            prompt_tokens: 0,
            cached_tokens: 0,
            completion_tokens: 0,
            cost: 0.0,
        })
    }

    fn build_request(&self, messages: &[Message], tools: &[ToolDefinition]) -> Result<ChatRequest> {
        let mut system_parts = Vec::new();
        let mut chat_messages = Vec::new();
        for message in messages {
            match message.role.as_str() {
                "system" => system_parts.push(message.content.as_str()),
                "user" => chat_messages.push(ChatMessage::user(message.content.clone())),
                "assistant" => {
                    if message.tool_calls.is_empty() {
                        chat_messages.push(ChatMessage::assistant(message.content.clone()));
                    } else {
                        let mut parts = Vec::new();
                        if !message.content.is_empty() {
                            parts.push(ContentPart::Text(message.content.clone()));
                        }
                        for tc in &message.tool_calls {
                            parts.push(ContentPart::ToolCall(GenAiToolCall {
                                call_id: tc.id.clone(),
                                fn_name: tc.name.clone(),
                                fn_arguments: tc.arguments.clone(),
                                thought_signatures: None,
                            }));
                        }
                        chat_messages
                            .push(ChatMessage::assistant(MessageContent::from_parts(parts)));
                    }
                }
                "tool" => {
                    if let Some(call_id) = &message.tool_call_id {
                        let mut tr = ToolResponse::new(call_id.clone(), message.content.clone());
                        if let Some(name) = &message.tool_name {
                            tr = tr.with_fn_name(name.clone());
                        }
                        chat_messages.push(ChatMessage::from(tr));
                    } else {
                        chat_messages.push(ChatMessage::tool(message.content.clone()));
                    }
                }
                other => return Err(anyhow!("unsupported message role: {other}")),
            }
        }

        if self.config.prompt_caching {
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
        if !self.config.prompt_caching && !system_parts.is_empty() {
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
                    if self.config.prompt_caching && idx == last_idx {
                        tool = tool.with_cache_control(CacheControl::Ephemeral);
                    }
                    tool
                })
                .collect();
            request = request.with_tools(genai_tools);
        }

        Ok(request)
    }
}

#[async_trait]
impl Model for GenAiModel {
    async fn query(
        &mut self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ModelResponse> {
        let request = self.build_request(messages, tools)?;
        let model = ModelIden::new(self.adapter_kind, self.config.model_name.clone());
        let attempts = self.config.max_retries.max(1);

        let mut response = None;
        let mut last_error = None;
        for attempt in 0..attempts {
            match self
                .client
                .exec_chat(model.clone(), request.clone(), Some(&self.options))
                .await
            {
                Ok(resp) => {
                    response = Some(resp);
                    break;
                }
                Err(err) => {
                    let retryable = is_retryable_error(&err);
                    last_error = Some(err);
                    if retryable && attempt + 1 < attempts {
                        let backoff = (1u64 << attempt.min(3)).min(8);
                        tokio::time::sleep(Duration::from_secs(backoff)).await;
                        continue;
                    }
                    break;
                }
            }
        }

        let response = match (response, last_error) {
            (Some(resp), _) => resp,
            (None, Some(err)) => return Err(anyhow!("model request failed: {err}")),
            (None, None) => return Err(anyhow!("model request failed")),
        };

        let prompt_tokens = response.usage.prompt_tokens.unwrap_or(0).max(0) as u64;
        let cached_tokens = response
            .usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .unwrap_or(0)
            .max(0) as u64;
        let completion_tokens = response.usage.completion_tokens.unwrap_or(0).max(0) as u64;
        let tool_calls: Vec<ToolCall> = response
            .tool_calls()
            .into_iter()
            .map(|tc| ToolCall {
                id: tc.call_id.clone(),
                name: tc.fn_name.clone(),
                arguments: tc.fn_arguments.clone(),
            })
            .collect();
        let content = response.into_texts().join("\n");
        let call_cost = compute_cost(
            prompt_tokens,
            completion_tokens,
            self.config.input_cost_per_million,
            self.config.output_cost_per_million,
        );

        self.n_calls += 1;
        self.prompt_tokens += prompt_tokens;
        self.cached_tokens += cached_tokens;
        self.completion_tokens += completion_tokens;
        self.cost += call_cost;

        let mut extra = Map::new();
        extra.insert(
            "usage".into(),
            json!({
                "prompt_tokens": prompt_tokens,
                "cached_tokens": cached_tokens,
                "completion_tokens": completion_tokens,
            }),
        );
        extra.insert("cost".into(), json!(call_cost));
        extra.insert(
            "model".into(),
            Value::String(self.config.model_name.clone()),
        );

        Ok(ModelResponse {
            content,
            tool_calls,
            extra,
        })
    }

    fn stats(&self) -> ModelStats {
        ModelStats {
            provider: self.config.provider.clone(),
            model_name: self.config.model_name.clone(),
            n_calls: self.n_calls,
            prompt_tokens: self.prompt_tokens,
            cached_tokens: self.cached_tokens,
            completion_tokens: self.completion_tokens,
            cost: self.cost,
        }
    }

    fn restore_stats(&mut self, stats: &ModelStats) {
        self.n_calls = stats.n_calls;
        self.prompt_tokens = stats.prompt_tokens;
        self.cached_tokens = stats.cached_tokens;
        self.completion_tokens = stats.completion_tokens;
        self.cost = stats.cost;
    }
}
