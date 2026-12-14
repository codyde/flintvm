//! flintd: the flint daemon.
//!
//! One process per host. Owns VM lifecycle, SQLite state, the image store and the
//! HTTP API on `~/.flint/flintd.sock`.

pub mod api;
pub mod backend;
pub mod build;
pub mod config;
pub mod control;
pub mod error;
pub mod fsutil;
pub mod host;
pub mod images;
pub mod manager;
pub mod names;
pub mod server;
pub mod shell;
pub mod store;
pub mod workspace;

pub use config::Config;
pub use error::DaemonError;
pub use manager::Daemon;

/// The daemon version, from the workspace package version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
