//! Cloud-hosted configuration data for Codex.
//!
//! This crate owns transport, caching, and refresh behavior for cloud-delivered
//! config data. Parsing and composition remain in `codex-config`.

mod backend;
mod bundle_loader;
mod cache;
mod chatgpt;
mod config_server;
mod config_source;
mod discovery;
mod metrics;
mod service;
mod validation;

pub use backend::account_check_base_url;
pub use backend::configured_discovery_url;
pub use bundle_loader::ConfigServerLoginMethod;
pub use bundle_loader::chatgpt_config_bundle_loader;
pub use bundle_loader::chatgpt_config_bundle_loader_for_storage;
pub use bundle_loader::chatgpt_config_bundle_loader_for_storage_without_cache;
pub use bundle_loader::config_server_device_code_message;
pub use bundle_loader::config_server_sign_in_message;
pub use bundle_loader::login_to_config_server_if_missing;
pub use bundle_loader::managed_config_auth_manager;
pub use bundle_loader::managed_config_bundle_loader;
pub use bundle_loader::managed_config_bundle_loader_for_auth;
pub use bundle_loader::managed_config_bundle_loader_for_storage;
pub use bundle_loader::saved_account_config_bundle_loader;
pub use config_server::anonymous_config_server_bundle_loader;
pub use config_server::config_server_auth_manager;
pub use config_server::config_server_bundle_loader;
pub use config_server::ensure_config_server_login;
pub use config_server::login_to_config_server;
