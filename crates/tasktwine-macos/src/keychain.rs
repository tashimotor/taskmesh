//! macOS Keychain-backed [`TokenStore`] implementation.

use std::fmt;

use tasktwine_core::auth::{OAuthClientCredentials, OAuthToken, TokenStore};
use tasktwine_core::config::validate_account_name;
use tasktwine_core::error::{Result, TaskTwineError};

/// Default Keychain generic-password service name used by TaskTwine.
pub const KEYCHAIN_SERVICE: &str = "io.github.tashimotor.tasktwine";

#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

/// Returns the Keychain account key storing the OAuth token for `account`.
pub fn token_account_key(account: &str) -> Result<String> {
    validate_account_name(account)?;
    Ok(format!("google_oauth_token:{account}"))
}

/// Returns the Keychain account key storing the OAuth client credentials for `account`.
pub fn client_account_key(account: &str) -> Result<String> {
    validate_account_name(account)?;
    Ok(format!("google_oauth_client:{account}"))
}

/// Stores per-account OAuth tokens and client credentials as generic passwords in macOS Keychain.
pub struct KeychainTokenStore {
    service: String,
}

impl KeychainTokenStore {
    pub fn new() -> Self {
        Self::with_service(KEYCHAIN_SERVICE)
    }

    pub fn with_service(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    pub fn service(&self) -> &str {
        &self.service
    }

    #[cfg(target_os = "macos")]
    fn load_secret<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
        kind: &str,
        account: &str,
    ) -> Result<Option<T>> {
        match security_framework::passwords::get_generic_password(&self.service, key) {
            Ok(bytes) => parse_secret_json(&bytes, kind, account).map(Some),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(err) => Err(TaskTwineError::Auth(format!(
                "failed to read {kind} from Keychain for account '{account}' (OSStatus {})",
                err.code()
            ))),
        }
    }

    #[cfg(target_os = "macos")]
    fn save_secret<T: serde::Serialize>(
        &self,
        key: &str,
        value: &T,
        kind: &str,
        account: &str,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(value).map_err(|_| {
            TaskTwineError::Auth(format!(
                "failed to serialize {kind} payload for account '{account}'"
            ))
        })?;
        security_framework::passwords::set_generic_password(&self.service, key, &bytes).map_err(
            |err| {
                TaskTwineError::Auth(format!(
                    "failed to store {kind} in Keychain for account '{account}' (OSStatus {})",
                    err.code()
                ))
            },
        )
    }

    #[cfg(target_os = "macos")]
    fn delete_secret(&self, key: &str, kind: &str, account: &str) -> Result<()> {
        match security_framework::passwords::delete_generic_password(&self.service, key) {
            Ok(()) => Ok(()),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(err) => Err(TaskTwineError::Auth(format!(
                "failed to delete {kind} from Keychain for account '{account}' (OSStatus {})",
                err.code()
            ))),
        }
    }
}

impl Default for KeychainTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for KeychainTokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeychainTokenStore")
            .field("service", &self.service)
            .finish()
    }
}

#[cfg(target_os = "macos")]
fn parse_secret_json<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    kind: &str,
    account: &str,
) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|err| {
        TaskTwineError::Auth(format!(
            "failed to parse {kind} payload for account '{account}' at line {}, column {}",
            err.line(),
            err.column()
        ))
    })
}

#[cfg(target_os = "macos")]
impl TokenStore for KeychainTokenStore {
    fn load_token(&self, account: &str) -> Result<Option<OAuthToken>> {
        let key = token_account_key(account)?;
        self.load_secret(&key, "token", account)
    }

    fn save_token(&self, account: &str, token: &OAuthToken) -> Result<()> {
        let key = token_account_key(account)?;
        self.save_secret(&key, token, "token", account)
    }

    fn delete_token(&self, account: &str) -> Result<()> {
        let key = token_account_key(account)?;
        self.delete_secret(&key, "token", account)
    }

    fn load_client_credentials(&self, account: &str) -> Result<Option<OAuthClientCredentials>> {
        let key = client_account_key(account)?;
        self.load_secret(&key, "client credentials", account)
    }

    fn save_client_credentials(&self, account: &str, creds: &OAuthClientCredentials) -> Result<()> {
        let key = client_account_key(account)?;
        self.save_secret(&key, creds, "client credentials", account)
    }

    fn delete_client_credentials(&self, account: &str) -> Result<()> {
        let key = client_account_key(account)?;
        self.delete_secret(&key, "client credentials", account)
    }
}

#[cfg(not(target_os = "macos"))]
impl TokenStore for KeychainTokenStore {
    fn load_token(&self, account: &str) -> Result<Option<OAuthToken>> {
        let _ = token_account_key(account)?;
        Err(TaskTwineError::Auth(
            "macOS Keychain is unavailable on this platform".to_string(),
        ))
    }

    fn save_token(&self, account: &str, _token: &OAuthToken) -> Result<()> {
        let _ = token_account_key(account)?;
        Err(TaskTwineError::Auth(
            "macOS Keychain is unavailable on this platform".to_string(),
        ))
    }

    fn delete_token(&self, account: &str) -> Result<()> {
        let _ = token_account_key(account)?;
        Err(TaskTwineError::Auth(
            "macOS Keychain is unavailable on this platform".to_string(),
        ))
    }

    fn load_client_credentials(&self, account: &str) -> Result<Option<OAuthClientCredentials>> {
        let _ = client_account_key(account)?;
        Err(TaskTwineError::Auth(
            "macOS Keychain is unavailable on this platform".to_string(),
        ))
    }

    fn save_client_credentials(
        &self,
        account: &str,
        _creds: &OAuthClientCredentials,
    ) -> Result<()> {
        let _ = client_account_key(account)?;
        Err(TaskTwineError::Auth(
            "macOS Keychain is unavailable on this platform".to_string(),
        ))
    }

    fn delete_client_credentials(&self, account: &str) -> Result<()> {
        let _ = client_account_key(account)?;
        Err(TaskTwineError::Auth(
            "macOS Keychain is unavailable on this platform".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_keys_use_expected_prefixes() {
        assert_eq!(
            token_account_key("default").unwrap(),
            "google_oauth_token:default"
        );
        assert_eq!(
            token_account_key("work_01-acct").unwrap(),
            "google_oauth_token:work_01-acct"
        );
        assert_eq!(
            client_account_key("personal").unwrap(),
            "google_oauth_client:personal"
        );
    }

    #[test]
    fn account_keys_reject_invalid_account_names() {
        for bad in [
            "",
            "Work",
            "../escape",
            "a/b",
            "has space",
            "a.b",
            &"x".repeat(65),
        ] {
            assert!(
                matches!(token_account_key(bad), Err(TaskTwineError::Config(_))),
                "expected config error for token key '{bad}'"
            );
            assert!(
                matches!(client_account_key(bad), Err(TaskTwineError::Config(_))),
                "expected config error for client key '{bad}'"
            );
        }
    }

    #[test]
    fn debug_impl_only_exposes_service_name() {
        let store = KeychainTokenStore::with_service("io.example.test");
        let debug = format!("{store:?}");
        assert!(debug.contains("KeychainTokenStore"));
        assert!(debug.contains("io.example.test"));
    }

    #[test]
    fn token_store_methods_reject_invalid_account_names_before_keychain_access() {
        let store = KeychainTokenStore::with_service("io.example.test");
        let token = OAuthToken {
            access_token: "secret-access".to_string(),
            refresh_token: Some("secret-refresh".to_string()),
            token_type: Some("Bearer".to_string()),
            scope: None,
            expires_at: None,
        };
        let creds = OAuthClientCredentials {
            client_id: "id".to_string(),
            client_secret: "secret-client".to_string(),
            auth_uri: None,
            token_uri: None,
            redirect_uris: Vec::new(),
        };

        for bad in ["", "../escape", "a/b"] {
            let err = store.load_token(bad).unwrap_err();
            assert!(matches!(err, TaskTwineError::Config(_)));
            let err = store.save_token(bad, &token).unwrap_err();
            assert!(matches!(err, TaskTwineError::Config(_)));
            let err = store.delete_token(bad).unwrap_err();
            assert!(matches!(err, TaskTwineError::Config(_)));
            let err = store.load_client_credentials(bad).unwrap_err();
            assert!(matches!(err, TaskTwineError::Config(_)));
            let err = store.save_client_credentials(bad, &creds).unwrap_err();
            assert!(matches!(err, TaskTwineError::Config(_)));
            let err = store.delete_client_credentials(bad).unwrap_err();
            assert!(matches!(err, TaskTwineError::Config(_)));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parse_secret_json_redacts_payload_on_error() {
        let raw = br#"{"access_token":"top-secret-token-value","expires_at":"invalid"}"#;
        let err = parse_secret_json::<OAuthToken>(raw, "token", "personal")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("top-secret-token-value"));
        assert!(err.contains("personal"));
        assert!(err.contains("line"));
        assert!(err.contains("column"));
    }
}
