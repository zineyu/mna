pub mod cli;
pub mod commands;
pub mod config;
pub mod events;
pub mod tui;

pub use mna_agent as agent;
pub use mna_core as core;
pub use mna_env as env;
pub use mna_model as model;
pub use mna_store as store;
pub use mna_tools as tools;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
