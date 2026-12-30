use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::agent::{AgentConfig, ContextConfig, SessionBudget, TurnBudget};
use crate::cli::{CommonRunArgs, NixShellArgs};
use crate::core::CostRates;
use crate::env::{
    default_agent_dir, detect_project_root, NixEnvironmentConfig, AGENT_FLAKE_DIR_NAME,
};
use crate::model::ModelConfig;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialModelConfig {
    pub provider: Option<String>,
    pub model_name: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub max_retries: Option<usize>,
    pub prompt_caching: Option<bool>,
    pub streaming: Option<bool>,
    pub input_cost_per_million: Option<f64>,
    pub cached_input_cost_per_million: Option<f64>,
    pub output_cost_per_million: Option<f64>,
}

impl PartialModelConfig {
    fn merge_from(&mut self, other: Self) {
        if other.provider.is_some() {
            self.provider = other.provider;
        }
        if other.model_name.is_some() {
            self.model_name = other.model_name;
        }
        if other.base_url.is_some() {
            self.base_url = other.base_url;
        }
        if other.api_key_env.is_some() {
            self.api_key_env = other.api_key_env;
        }
        if other.temperature.is_some() {
            self.temperature = other.temperature;
        }
        if other.top_p.is_some() {
            self.top_p = other.top_p;
        }
        if other.max_tokens.is_some() {
            self.max_tokens = other.max_tokens;
        }
        if other.timeout_secs.is_some() {
            self.timeout_secs = other.timeout_secs;
        }
        if other.max_retries.is_some() {
            self.max_retries = other.max_retries;
        }
        if other.prompt_caching.is_some() {
            self.prompt_caching = other.prompt_caching;
        }
        if other.streaming.is_some() {
            self.streaming = other.streaming;
        }
        if other.input_cost_per_million.is_some() {
            self.input_cost_per_million = other.input_cost_per_million;
        }
        if other.cached_input_cost_per_million.is_some() {
            self.cached_input_cost_per_million = other.cached_input_cost_per_million;
        }
        if other.output_cost_per_million.is_some() {
            self.output_cost_per_million = other.output_cost_per_million;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialAgentConfig {
    pub step_limit: Option<usize>,
    pub cost_limit: Option<f64>,
    pub wall_time_limit_secs: Option<u64>,
    pub max_output_chars: Option<usize>,
    pub max_context_tokens: Option<u64>,
    pub keep_recent_tool_results: Option<usize>,
}

impl PartialAgentConfig {
    fn merge_from(&mut self, other: &Self) {
        if other.step_limit.is_some() {
            self.step_limit = other.step_limit;
        }
        if other.cost_limit.is_some() {
            self.cost_limit = other.cost_limit;
        }
        if other.wall_time_limit_secs.is_some() {
            self.wall_time_limit_secs = other.wall_time_limit_secs;
        }
        if other.max_output_chars.is_some() {
            self.max_output_chars = other.max_output_chars;
        }
        if other.max_context_tokens.is_some() {
            self.max_context_tokens = other.max_context_tokens;
        }
        if other.keep_recent_tool_results.is_some() {
            self.keep_recent_tool_results = other.keep_recent_tool_results;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PartialNixConfig {
    pub agent_flake: Option<PathBuf>,
    pub flake: Option<String>,
    pub devshell: Option<String>,
    pub disable_flake: Option<bool>,
    pub pure: Option<bool>,
    pub keep_env: Option<Vec<String>>,
    pub scrub_env_patterns: Option<Vec<String>>,
    pub extra_nix_flags: Option<Vec<String>>,
    pub watch_files: Option<Vec<String>>,
    pub shell_binary: Option<String>,
    pub nix_bin: Option<String>,
    pub timeout: Option<u64>,
    pub env_build_timeout: Option<u64>,
    pub cache_max_entries: Option<usize>,
}

impl PartialNixConfig {
    fn merge_from(&mut self, other: Self) {
        if other.agent_flake.is_some() {
            self.agent_flake = other.agent_flake;
        }
        if other.flake.is_some() {
            self.flake = other.flake;
        }
        if other.devshell.is_some() {
            self.devshell = other.devshell;
        }
        if other.disable_flake.is_some() {
            self.disable_flake = other.disable_flake;
        }
        if other.pure.is_some() {
            self.pure = other.pure;
        }
        if other.keep_env.is_some() {
            self.keep_env = other.keep_env;
        }
        if other.scrub_env_patterns.is_some() {
            self.scrub_env_patterns = other.scrub_env_patterns;
        }
        if other.extra_nix_flags.is_some() {
            self.extra_nix_flags = other.extra_nix_flags;
        }
        if other.watch_files.is_some() {
            self.watch_files = other.watch_files;
        }
        if other.shell_binary.is_some() {
            self.shell_binary = other.shell_binary;
        }
        if other.nix_bin.is_some() {
            self.nix_bin = other.nix_bin;
        }
        if other.timeout.is_some() {
            self.timeout = other.timeout;
        }
        if other.env_build_timeout.is_some() {
            self.env_build_timeout = other.env_build_timeout;
        }
        if other.cache_max_entries.is_some() {
            self.cache_max_entries = other.cache_max_entries;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FileConfig {
    #[serde(default)]
    pub model: PartialModelConfig,
    #[serde(default)]
    pub agent: PartialAgentConfig,
    #[serde(default)]
    pub nix: PartialNixConfig,
}

impl FileConfig {
    pub fn merge_from(&mut self, overlay: Self) {
        self.model.merge_from(overlay.model);
        self.agent.merge_from(&overlay.agent);
        self.nix.merge_from(overlay.nix);
    }
}

pub fn load_config_file(path: &Path) -> Result<Option<FileConfig>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config file: {}", path.display()))?;
    let parsed: FileConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML config: {}", path.display()))?;
    Ok(Some(parsed))
}

pub fn load_layered_config(agent_dir: &Path, project_root: &Path) -> Result<FileConfig> {
    let mut cfg = FileConfig::default();
    let global_path = agent_dir.join("config.toml");
    if let Some(global) = load_config_file(&global_path)? {
        cfg.merge_from(global);
    }
    let project_path = project_root.join(AGENT_FLAKE_DIR_NAME).join("config.toml");
    if let Some(project) = load_config_file(&project_path)? {
        cfg.merge_from(project);
    }
    Ok(cfg)
}

pub fn load_config_for_nix_args(nix: &NixShellArgs) -> Result<FileConfig> {
    let agent_dir = nix.agent_dir.clone().unwrap_or_else(default_agent_dir);
    let cwd = match nix.cwd.as_deref().filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    let (project_root, _) = detect_project_root(&cwd);
    load_layered_config(&agent_dir, &project_root)
}

#[derive(Debug, Clone)]
pub struct ResolvedRunConfig {
    pub model: ModelConfig,
    pub agent: AgentConfig,
    pub nix: NixEnvironmentConfig,
}

pub fn resolve_nix_config(file_cfg: &FileConfig, cli: &NixShellArgs) -> NixEnvironmentConfig {
    let mut cfg = NixEnvironmentConfig::default();
    let nf = &file_cfg.nix;

    if let Some(p) = &nf.agent_flake {
        cfg.agent_flake_file = Some(p.clone());
    }
    if let Some(f) = &nf.flake {
        cfg.flake = Some(f.clone());
    }
    if let Some(ds) = &nf.devshell {
        cfg.devshell = Some(ds.clone());
    }
    if let Some(disable) = nf.disable_flake {
        cfg.disable_flake = disable;
    }
    if let Some(pure) = nf.pure {
        cfg.pure = pure;
    }
    if let Some(keep) = &nf.keep_env {
        cfg.keep_env.clone_from(keep);
    }
    if let Some(scrub) = &nf.scrub_env_patterns {
        cfg.scrub_env_patterns.clone_from(scrub);
    }
    if let Some(flags) = &nf.extra_nix_flags {
        cfg.extra_nix_flags.clone_from(flags);
    }
    if let Some(watch) = &nf.watch_files {
        cfg.watch_files.clone_from(watch);
    }
    if let Some(sh) = &nf.shell_binary {
        cfg.shell_binary.clone_from(sh);
    }
    if let Some(nix_bin) = &nf.nix_bin {
        cfg.nix_bin.clone_from(nix_bin);
    }
    if let Some(t) = nf.timeout {
        cfg.timeout = t;
    }
    if let Some(t) = nf.env_build_timeout {
        cfg.env_build_timeout = t;
    }
    if let Some(max) = nf.cache_max_entries {
        cfg.cache_max_entries = max;
    }

    // CLI overrides
    if let Some(cwd) = &cli.cwd {
        cfg.cwd.clone_from(cwd);
    }
    if let Some(agent_dir) = &cli.agent_dir {
        cfg.agent_dir = Some(agent_dir.clone());
    }
    if let Some(agent_flake) = &cli.agent_flake {
        cfg.agent_flake_file = Some(agent_flake.clone());
    }
    if let Some(flake) = &cli.flake {
        cfg.flake = Some(flake.clone());
    }
    if let Some(devshell) = &cli.devshell {
        cfg.devshell = Some(devshell.clone());
    }
    if cli.no_flake {
        cfg.disable_flake = true;
    }
    if cli.pure {
        cfg.pure = true;
    } else if cli.no_pure {
        cfg.pure = false;
    }
    if let Some(t) = cli.timeout {
        cfg.timeout = t;
    }
    if let Some(t) = cli.env_build_timeout {
        cfg.env_build_timeout = t;
    }

    cfg
}

pub fn resolve_run_config(file_cfg: &FileConfig, common: &CommonRunArgs) -> ResolvedRunConfig {
    let mf = &file_cfg.model;
    let af = &file_cfg.agent;

    let input_cost = common.input_cost_per_million.or(mf.input_cost_per_million);
    let cached_cost = common
        .cached_input_cost_per_million
        .or(mf.cached_input_cost_per_million);
    let output_cost = common
        .output_cost_per_million
        .or(mf.output_cost_per_million);

    let cost_rates = if input_cost.is_some() || output_cost.is_some() {
        Some(CostRates {
            input_per_million: input_cost.unwrap_or(0.0),
            cached_input_per_million: cached_cost,
            output_per_million: output_cost.unwrap_or(0.0),
        })
    } else {
        None
    };

    let mut model = ModelConfig::default();
    if let Some(provider) = common.provider.as_ref().or(mf.provider.as_ref()) {
        model.provider.clone_from(provider);
    }
    if let Some(model_name) = common.model.as_ref().or(mf.model_name.as_ref()) {
        model.model_name.clone_from(model_name);
    }
    model.base_url = common.base_url.clone().or_else(|| mf.base_url.clone());
    model.api_key_env = common
        .api_key_env
        .clone()
        .or_else(|| mf.api_key_env.clone());
    model.temperature = mf.temperature;
    model.top_p = mf.top_p;
    model.max_tokens = mf.max_tokens;
    if let Some(timeout) = mf.timeout_secs {
        model.timeout_secs = timeout;
    }
    if let Some(retries) = mf.max_retries {
        model.max_retries = retries;
    }
    model.cost_rates = cost_rates;
    model.prompt_caching = if common.no_prompt_cache {
        false
    } else {
        mf.prompt_caching.unwrap_or(true)
    };
    model.streaming = if common.no_stream {
        false
    } else {
        mf.streaming.unwrap_or(true)
    };

    let default_turn = TurnBudget::default();
    let default_session = SessionBudget::default();
    let default_ctx = ContextConfig::default();

    let max_cost_usd = match common.cost_limit.or(af.cost_limit) {
        Some(limit) if limit > 0.0 => Some(limit),
        Some(_) => None,
        None => default_session.max_cost_usd,
    };

    let agent = AgentConfig {
        turn_budget: TurnBudget {
            max_steps: common
                .step_limit
                .or(af.step_limit)
                .unwrap_or(default_turn.max_steps),
            wall_time_limit_secs: common.wall_time_limit.or(af.wall_time_limit_secs),
        },
        session_budget: SessionBudget { max_cost_usd },
        context: ContextConfig {
            max_output_chars: af.max_output_chars.unwrap_or(default_ctx.max_output_chars),
            max_context_tokens: af.max_context_tokens,
            keep_recent_tool_results: af
                .keep_recent_tool_results
                .unwrap_or(default_ctx.keep_recent_tool_results),
        },
        cost_rates,
    };

    let nix = resolve_nix_config(file_cfg, &common.nix);
    ResolvedRunConfig { model, agent, nix }
}
