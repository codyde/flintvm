//! flintvm plugins: the manifest contract, signed resolution, install plans
//! and (milestone 2) the local lifecycle: install, launch, login, upgrade and
//! removal of per-user LaunchAgents with Keychain-brokered credentials.
//!
//! A plugin is a publisher-hosted, minisign-signed TOML manifest (schema 1)
//! that pins every host program and guest image by URL, SHA-256 and target,
//! and declares every job, file, network destination, VM grant and Keychain
//! item it needs. This crate verifies such a manifest, validates it strictly
//! and compiles it into a plan a person can review; the lifecycle then
//! installs exactly that plan. See `docs/design/plugins.md` and `docs/plugins.md`.
//!
//! flintvm has no knowledge of any particular plugin or publisher: a short
//! name is only a lookup in a signed index.

pub mod auth;
pub mod broker;
pub mod daemon;
pub mod error;
pub mod fdpass;
pub mod fetch;
pub mod frame;
pub mod fsx;
pub mod hooks;
pub mod index;
pub mod index_key;
pub mod interp;
pub mod keychain;
pub mod launchd;
pub mod launcher;
pub mod lifecycle;
pub mod logs;
pub mod manifest;
pub mod pending;
pub mod plan;
pub mod render;
pub mod resolve;
pub mod signing;
pub mod stage;
pub mod state;
pub mod text;
pub mod trust;
pub mod url;

#[cfg(feature = "fixtures")]
pub mod fixtures;

pub use error::{Error, Result};
pub use manifest::Manifest;
pub use plan::Plan;
pub use resolve::{IndexSource, Outcome, Request, resolve};
pub use trust::PublicKey;
