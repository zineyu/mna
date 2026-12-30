pub mod cli;
pub mod commands;
pub mod events;
pub mod tui;

pub use mini_nix_agent_agent as agent;
pub use mini_nix_agent_core as core;
pub use mini_nix_agent_env as env;
pub use mini_nix_agent_model as model;
pub use mini_nix_agent_store as store;
pub use mini_nix_agent_trajectory as trajectory;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
