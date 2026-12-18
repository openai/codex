//! Installs and verifies plugin bundles and manages the installed plugin cache.

pub mod command_migration;
pub mod error_subtype;
pub mod http_client_selector;
pub mod manifest;
pub mod plugin_bundle_archive;
pub mod reconcile;
pub mod remote;
pub mod remote_bundle;
pub mod store;
