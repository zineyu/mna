use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct CostRates {
    #[serde(default)]
    pub input_per_million: f64,
    #[serde(default)]
    pub cached_input_per_million: Option<f64>,
    #[serde(default)]
    pub output_per_million: f64,
}

impl CostRates {
    // Token counts fit exactly in f64 up to 2^53.
    #[allow(clippy::cast_precision_loss)]
    pub fn compute(&self, usage: TokenUsage) -> f64 {
        let cached_rate = self
            .cached_input_per_million
            .unwrap_or(self.input_per_million);
        let billed_cached = usage.cached_tokens.min(usage.prompt_tokens);
        let uncached = usage.prompt_tokens.saturating_sub(billed_cached);
        (uncached as f64 * self.input_per_million
            + billed_cached as f64 * cached_rate
            + usage.completion_tokens as f64 * self.output_per_million)
            / 1_000_000.0
    }

    pub fn is_zero(&self) -> bool {
        self.input_per_million == 0.0 && self.output_per_million == 0.0
    }
}

pub fn default_cost_rates(model_name: &str) -> Option<CostRates> {
    let lower = model_name.to_ascii_lowercase();
    if lower.starts_with("gpt-4o-mini") || lower.contains("/gpt-4o-mini") {
        Some(CostRates {
            input_per_million: 0.15,
            cached_input_per_million: Some(0.075),
            output_per_million: 0.60,
        })
    } else if lower.starts_with("gpt-4o") || lower.contains("/gpt-4o") {
        Some(CostRates {
            input_per_million: 2.50,
            cached_input_per_million: Some(1.25),
            output_per_million: 10.0,
        })
    } else if lower.starts_with("claude-sonnet-4")
        || lower.contains("/claude-sonnet-4")
        || lower.starts_with("claude-3-5-sonnet")
        || lower.contains("/claude-3-5-sonnet")
    {
        Some(CostRates {
            input_per_million: 3.0,
            cached_input_per_million: Some(0.30),
            output_per_million: 15.0,
        })
    } else if lower.starts_with("claude-opus-4") || lower.contains("/claude-opus-4") {
        Some(CostRates {
            input_per_million: 15.0,
            cached_input_per_million: Some(1.50),
            output_per_million: 75.0,
        })
    } else if lower.starts_with("gemini-2.5-pro") || lower.contains("/gemini-2.5-pro") {
        Some(CostRates {
            input_per_million: 1.25,
            cached_input_per_million: Some(0.31),
            output_per_million: 10.0,
        })
    } else if lower.starts_with("gemini-2.5-flash") || lower.contains("/gemini-2.5-flash") {
        Some(CostRates {
            input_per_million: 0.15,
            cached_input_per_million: Some(0.0375),
            output_per_million: 0.60,
        })
    } else if lower.starts_with("deepseek-chat") || lower.contains("/deepseek-chat") {
        Some(CostRates {
            input_per_million: 0.27,
            cached_input_per_million: Some(0.07),
            output_per_million: 1.10,
        })
    } else if lower.starts_with("deepseek-reasoner") || lower.contains("/deepseek-reasoner") {
        Some(CostRates {
            input_per_million: 0.55,
            cached_input_per_million: Some(0.14),
            output_per_million: 2.19,
        })
    } else {
        None
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionMetrics {
    pub provider: String,
    pub model_name: String,
    pub n_calls: usize,
    pub prompt_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    pub completion_tokens: u64,
    pub cost_usd: f64,
}

impl SessionMetrics {
    pub fn record_call(&mut self, usage: TokenUsage, rates: &CostRates) -> f64 {
        let call_cost = rates.compute(usage);
        self.n_calls += 1;
        self.prompt_tokens = self.prompt_tokens.saturating_add(usage.prompt_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(usage.cached_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(usage.completion_tokens);
        self.cost_usd += call_cost;
        call_cost
    }
}
