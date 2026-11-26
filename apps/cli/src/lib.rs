//! The community client: a loopback OpenAI-compatible proxy over the shared
//! routing kernel and the WASM adapter plugins.
//!
//! Layering, from the socket inward:
//!
//! - [`server`] — the async facade. axum frames HTTP; nothing below it awaits.
//! - [`gateway`] — the synchronous data plane: agent plugin → router →
//!   provider plugin → upstream, with the exfiltration gate
//!   (`ProviderConfig::authorize`) between "the plugin built a request" and
//!   "the host resolved a credential".
//! - [`config`] / [`secrets`] — one JSON file; credential *locations*, never
//!   values.
//! - [`manage`] / [`stats`] — the CLI management surface: pure edits of the
//!   config file, and read-only aggregation of the metrics store.
//!
//! A library crate so the integration tests can stand the whole server up
//! in-process against a mock upstream; `main.rs` is a thin argument parser.

mod accounting;
pub mod admin;
pub mod admission;
pub mod agent_verification;
pub mod backup;
pub mod bodylog;
pub mod budget;
pub mod cancel;
pub mod chatgpt_accounts;
pub mod codex_accounts;
pub mod config;
pub mod filelog;
pub mod gateway;
pub mod jev;
pub mod local_subscriptions;
pub mod manage;
pub mod native_search;
pub mod plugins;
pub mod pricing;
mod private_fs;
pub mod quota_fetch;
pub mod quota_headers;
pub mod quota_lease;
pub mod quota_ledger;
pub mod quota_tracker;
pub mod request_context;
pub mod search;
pub mod search_quality;
pub mod secrets;
pub mod semantic;
pub mod server;
pub mod south_component;
pub(crate) mod south_provider_call;
mod sse;
pub mod stats;
pub mod store;
pub mod upgrade;
pub mod virtual_key;

#[cfg(test)]
mod south_provider_call_tests;

/// The example configuration shipped with the binary, kept loadable by tests.
pub const EXAMPLE_CONFIG: &str = include_str!("../example-config.json");
