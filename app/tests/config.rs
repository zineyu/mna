use clap::Parser;
use mini_nix_agent::cli::{Cli, Commands};
use mini_nix_agent::config::{load_layered_config, resolve_run_config};
use mini_nix_agent::env::AGENT_FLAKE_DIR_NAME;
use tempfile::TempDir;

#[test]
fn layered_toml_config_merges_global_project_and_cli() {
    let agent_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let project_cfg_dir = repo_tmp.path().join(AGENT_FLAKE_DIR_NAME);
    std::fs::create_dir_all(&project_cfg_dir).unwrap();

    std::fs::write(
        agent_tmp.path().join("config.toml"),
        r#"
[model]
provider = "openai"
model_name = "gpt-4o-mini"
temperature = 0.2
streaming = false
input_cost_per_million = 0.15
output_cost_per_million = 0.60

[agent]
step_limit = 50
cost_limit = 5.0
wall_time_limit_secs = 600
max_context_tokens = 128000

[nix]
pure = true
keep_env = ["HOME", "LANG"]
watch_files = ["global.lock"]
cache_max_entries = 12
"#,
    )
    .unwrap();

    std::fs::write(
        project_cfg_dir.join("config.toml"),
        r#"
[model]
model_name = "gpt-4o"
prompt_caching = false

[agent]
step_limit = 15

[nix]
watch_files = ["rust-toolchain.toml"]
"#,
    )
    .unwrap();

    let file_cfg = load_layered_config(agent_tmp.path(), repo_tmp.path()).unwrap();
    let parsed = Cli::try_parse_from([
        "mini-nix-agent",
        "run",
        "fix tests",
        "--model",
        "claude-sonnet-4",
        "--step-limit",
        "10",
        "--no-pure",
    ])
    .unwrap();
    let Some(Commands::Run(run_args)) = parsed.command else {
        panic!("expected Run command");
    };

    let resolved = resolve_run_config(&file_cfg, &run_args.common);
    // CLI wins over project and global.
    assert_eq!(resolved.model.model_name, "claude-sonnet-4");
    assert_eq!(resolved.agent.turn_budget.max_steps, 10);
    assert!(!resolved.nix.pure);

    // Project wins over global when CLI omits.
    assert!(!resolved.model.prompt_caching);
    assert_eq!(resolved.nix.watch_files, vec!["rust-toolchain.toml"]);

    // Global preserved when project and CLI omit.
    assert_eq!(resolved.model.provider, "openai");
    assert_eq!(resolved.model.temperature, Some(0.2));
    assert!(!resolved.model.streaming);
    assert_eq!(resolved.agent.session_budget.max_cost_usd, Some(5.0));
    assert_eq!(resolved.agent.turn_budget.wall_time_limit_secs, Some(600));
    assert_eq!(resolved.agent.context.max_context_tokens, Some(128_000));
    let rates = resolved.agent.cost_rates.expect("cost rates set");
    assert!((rates.input_per_million - 0.15).abs() < 1e-9);
    assert!((rates.output_per_million - 0.60).abs() < 1e-9);
    assert_eq!(resolved.nix.keep_env, vec!["HOME", "LANG"]);
    assert_eq!(resolved.nix.cache_max_entries, 12);
}
