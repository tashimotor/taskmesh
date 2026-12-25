//! macOS platform integrations: Keychain token storage, notification watcher, permissions, and launchd manager.

pub mod keychain;
pub mod launchd;
pub mod permissions;
pub mod watcher;

pub use keychain::{KEYCHAIN_SERVICE, KeychainTokenStore, client_account_key, token_account_key};
pub use launchd::{LAUNCH_AGENT_LABEL, LaunchAgentConfig, LaunchAgentStatus};
pub use watcher::{DaemonTrigger, MacEventWatcher};
