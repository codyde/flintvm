//! flintd: the flint daemon.
//!
//! One process per host. Owns VM lifecycle, SQLite state, the image store and the
//! HTTP API on `~/.flint/flintd.sock`.

pub mod agent;
pub mod api;
pub mod backend;
pub mod config;
pub mod control;
pub mod error;
pub mod fsutil;
pub mod host;
pub mod images;
pub mod manager;
pub mod names;
pub mod server;
pub mod store;

pub use config::Config;
pub use error::DaemonError;
pub use manager::Daemon;

/// 0.1.0
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
