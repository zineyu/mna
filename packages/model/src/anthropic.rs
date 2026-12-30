use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use reqwest::blocking::Client;
use serde_json::{json, Map, Value};

use crate::{
    compute_cost, is_retryable_status, Message, Model, ModelConfig, ModelResponse, ModelStats,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;

pub struct AnthropicModel {
    pub config: ModelConfig,
    client: Client,
    pub n_calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost: f64,
}

impl AnthropicModel {
    pub fn new(config: ModelConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(config.timeout.max(1)))
            .build()
            .context("failed to build HTTP client for Anthropic model")?;
        Ok(Self {
            config,
            client,
            n_calls: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            cost: 0.0,
        })
    }

    fn resolve_base_url(&self) -> String {
        let raw = self
            .config
            .base_url
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("ANTHROPIC_BASE_URL").ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://api.anthropic.com".to_string());
        raw.trim_end_matches('/').to_string()
    }

    fn resolve_api_key(&self) -> Option<String> {
        if let Some(key) = self.config.api_key.as_deref().filter(|s| !s.is_empty()) {
            return Some(key.to_string());
        }
        let env_name = self
            .config
            .api_key_env
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("ANTHROPIC_API_KEY");
        std::env::var(env_name).ok().filter(|s| !s.is_empty())
    }

    fn build_payload(&self, messages: &[Message]) -> Value {
        let mut system_parts = Vec::new();
        let mut idx = 0;
        while idx < messages.len() && messages[idx].role == "system" {
            system_parts.push(messages[idx].content.as_str());
            idx += 1;
        }
        let convo: Vec<Value> = messages[idx..]
            .iter()
            .map(|m| json!({ "role": m.role, "content": m.content }))
            .collect();

        let mut payload = Map::new();
        payload.insert(
            "model".into(),
            Value::String(self.config.model_name.clone()),
        );
        payload.insert(
            "max_tokens".into(),
            json!(self.config.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)),
        );
        payload.insert("temperature".into(), json!(self.config.temperature));
        payload.insert("messages".into(), Value::Array(convo));
        if !system_parts.is_empty() {
            payload.insert("system".into(), Value::String(system_parts.join("\n\n")));
        }
        for (k, v) in &self.config.model_kwargs {
            payload.insert(k.clone(), v.clone());
        }
        Value::Object(payload)
    }
}

impl Model for AnthropicModel {
    fn query(&mut self, messages: &[Message]) -> Result<ModelResponse> {
        let url = format!("{}/v1/messages", self.resolve_base_url());
        let api_key = self.resolve_api_key();
        let payload = self.build_payload(messages);
        let attempts = self.config.max_retries.max(1);

        let mut last_error: Option<anyhow::Error> = None;
        let mut parsed: Option<Value> = None;

        for attempt in 0..attempts {
            let mut req = self
                .client
                .post(&url)
                .header("anthropic-version", ANTHROPIC_VERSION)
                .json(&payload);
            if let Some(ref key) = api_key {
                req = req.header("x-api-key", key);
            }
            match req.send() {
                Ok(resp) => {
                    let status = resp.status();
                    if is_retryable_status(status) && attempt + 1 < attempts {
                        let backoff = (1u64 << attempt.min(3)).min(8);
                        std::thread::sleep(Duration::from_secs(backoff));
                        last_error = Some(anyhow!("HTTP {status} from {url}"));
                        continue;
                    }
                    if !status.is_success() {
                        let body = resp.text().unwrap_or_default();
                        return Err(anyhow!("Anthropic request failed ({status}): {body}"));
                    }
                    let data: Value = resp
                        .json()
                        .context("failed to parse Anthropic JSON response")?;
                    parsed = Some(data);
                    break;
                }
                Err(err) => {
                    last_error = Some(err.into());
                    if attempt + 1 < attempts {
                        let backoff = (1u64 << attempt.min(3)).min(8);
                        std::thread::sleep(Duration::from_secs(backoff));
                        continue;
                    }
                }
            }
        }

        let data = parsed
            .ok_or_else(|| last_error.unwrap_or_else(|| anyhow!("Anthropic request failed")))?;
        let content = data
            .get("content")
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();

        let prompt_tokens = data
            .pointer("/usage/input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion_tokens = data
            .pointer("/usage/output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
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
