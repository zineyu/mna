use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest};
use genai::resolver::{AuthData, Endpoint};
use genai::{Client, ModelIden, WebConfig};
use serde_json::{json, Map, Value};

use crate::{
    compute_cost, is_retryable_status, Message, Model, ModelConfig, ModelResponse, ModelStats,
};

pub struct GenAiModel {
    pub config: ModelConfig,
    adapter_kind: AdapterKind,
    client: Client,
    options: ChatOptions,
    pub n_calls: usize,
    pub prompt_tokens: u64,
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

        Ok(Self {
            config,
            adapter_kind,
            client,
            options,
            n_calls: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            cost: 0.0,
        })
    }

    fn build_request(&self, messages: &[Message]) -> Result<ChatRequest> {
        let mut system_parts = Vec::new();
        let mut chat_messages = Vec::new();
        for message in messages {
            match message.role.as_str() {
                "system" => system_parts.push(message.content.as_str()),
                "user" => chat_messages.push(ChatMessage::user(message.content.clone())),
                "assistant" => chat_messages.push(ChatMessage::assistant(message.content.clone())),
                "tool" => chat_messages.push(ChatMessage::tool(message.content.clone())),
                other => return Err(anyhow!("unsupported message role: {other}")),
            }
        }
        let mut request = ChatRequest::new(chat_messages);
        if !system_parts.is_empty() {
            request = request.with_system(system_parts.join("\n\n"));
        }
        Ok(request)
    }
}

#[async_trait]
impl Model for GenAiModel {
    async fn query(&mut self, messages: &[Message]) -> Result<ModelResponse> {
        let request = self.build_request(messages)?;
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
        let completion_tokens = response.usage.completion_tokens.unwrap_or(0).max(0) as u64;
        let content = response.into_texts().join("\n");
        let call_cost = compute_cost(
            prompt_tokens,
            completion_tokens,
            self.config.input_cost_per_million,
            self.config.output_cost_per_million,
        );

        self.n_calls += 1;
        self.prompt_tokens += prompt_tokens;
        self.completion_tokens += completion_tokens;
        self.cost += call_cost;

        let mut extra = Map::new();
        extra.insert(
            "usage".into(),
            json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
            }),
        );
        extra.insert("cost".into(), json!(call_cost));
        extra.insert(
            "model".into(),
            Value::String(self.config.model_name.clone()),
        );

        Ok(ModelResponse { content, extra })
    }

    fn stats(&self) -> ModelStats {
        ModelStats {
            provider: self.config.provider.clone(),
            model_name: self.config.model_name.clone(),
            n_calls: self.n_calls,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            cost: self.cost,
        }
    }
}
