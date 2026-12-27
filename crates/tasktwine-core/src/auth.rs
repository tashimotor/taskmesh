//! OAuth credential models and per-account token storage backends.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::validate_account_name;
use crate::error::{Result, TaskTwineError};

/// OAuth token payload with redacted [`fmt::Debug`] formatting.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

impl fmt::Debug for OAuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthToken")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// OAuth client credentials with redacted [`fmt::Debug`] formatting for `client_secret`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthClientCredentials {
    pub client_id: String,
    pub client_secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redirect_uris: Vec<String>,
}

impl fmt::Debug for OAuthClientCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthClientCredentials")
            .field("client_id", &self.client_id)
            .field("client_secret", &"[REDACTED]")
            .field("auth_uri", &self.auth_uri)
            .field("token_uri", &self.token_uri)
            .field("redirect_uris", &self.redirect_uris)
            .finish()
    }
}

/// Storage backend for per-account OAuth tokens and client credentials.
pub trait TokenStore: Send + Sync {
    fn load_token(&self, account: &str) -> Result<Option<OAuthToken>>;
    fn save_token(&self, account: &str, token: &OAuthToken) -> Result<()>;
    fn delete_token(&self, account: &str) -> Result<()>;
    fn load_client_credentials(&self, account: &str) -> Result<Option<OAuthClientCredentials>>;
    fn save_client_credentials(&self, account: &str, creds: &OAuthClientCredentials) -> Result<()>;
    fn delete_client_credentials(&self, account: &str) -> Result<()>;
}

/// Filesystem-backed token store isolating accounts into `token-{account}.json` and `client-{account}.json`.
#[derive(Debug, Clone)]
pub struct FileTokenStore {
    dir: PathBuf,
}

impl FileTokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn token_path(&self, account: &str) -> Result<PathBuf> {
        validate_account_name(account)?;
        Ok(self.dir.join(format!("token-{account}.json")))
    }

    fn client_path(&self, account: &str) -> Result<PathBuf> {
        validate_account_name(account)?;
        Ok(self.dir.join(format!("client-{account}.json")))
    }

    fn load_json<T: DeserializeOwned>(
        &self,
        path: &Path,
        kind: &str,
        account: &str,
    ) -> Result<Option<T>> {
        let raw = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        serde_json::from_str(&raw).map(Some).map_err(|err| {
            TaskTwineError::Auth(format!(
                "failed to parse {kind} file for account '{account}' at line {}, column {}",
                err.line(),
                err.column()
            ))
        })
    }

    fn save_json<T: Serialize>(
        &self,
        path: &Path,
        value: &T,
        kind: &str,
        account: &str,
    ) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(value).map_err(|_| {
            TaskTwineError::Auth(format!(
                "failed to serialize {kind} payload for account '{account}'"
            ))
        })?;
        write_file_atomic(path, &bytes, true)
    }
    fn delete_file(path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

impl TokenStore for FileTokenStore {
    fn load_token(&self, account: &str) -> Result<Option<OAuthToken>> {
        let path = self.token_path(account)?;
        self.load_json(&path, "token", account)
    }

    fn save_token(&self, account: &str, token: &OAuthToken) -> Result<()> {
        let path = self.token_path(account)?;
        self.save_json(&path, token, "token", account)
    }

    fn delete_token(&self, account: &str) -> Result<()> {
        let path = self.token_path(account)?;
        Self::delete_file(&path)
    }

    fn load_client_credentials(&self, account: &str) -> Result<Option<OAuthClientCredentials>> {
        let path = self.client_path(account)?;
        self.load_json(&path, "client credentials", account)
    }

    fn save_client_credentials(&self, account: &str, creds: &OAuthClientCredentials) -> Result<()> {
        let path = self.client_path(account)?;
        self.save_json(&path, creds, "client credentials", account)
    }

    fn delete_client_credentials(&self, account: &str) -> Result<()> {
        let path = self.client_path(account)?;
        Self::delete_file(&path)
    }
}

/// In-memory token store keyed by account name for tests and ephemeral sessions.
#[derive(Debug, Default)]
pub struct MemoryTokenStore {
    tokens: Mutex<HashMap<String, OAuthToken>>,
    clients: Mutex<HashMap<String, OAuthClientCredentials>>,
}

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
        mutex
            .lock()
            .map_err(|_| TaskTwineError::Internal("memory token store lock poisoned".to_string()))
    }
}

impl TokenStore for MemoryTokenStore {
    fn load_token(&self, account: &str) -> Result<Option<OAuthToken>> {
        validate_account_name(account)?;
        Ok(Self::lock(&self.tokens)?.get(account).cloned())
    }

    fn save_token(&self, account: &str, token: &OAuthToken) -> Result<()> {
        validate_account_name(account)?;
        Self::lock(&self.tokens)?.insert(account.to_string(), token.clone());
        Ok(())
    }

    fn delete_token(&self, account: &str) -> Result<()> {
        validate_account_name(account)?;
        Self::lock(&self.tokens)?.remove(account);
        Ok(())
    }

    fn load_client_credentials(&self, account: &str) -> Result<Option<OAuthClientCredentials>> {
        validate_account_name(account)?;
        Ok(Self::lock(&self.clients)?.get(account).cloned())
    }

    fn save_client_credentials(&self, account: &str, creds: &OAuthClientCredentials) -> Result<()> {
        validate_account_name(account)?;
        Self::lock(&self.clients)?.insert(account.to_string(), creds.clone());
        Ok(())
    }

    fn delete_client_credentials(&self, account: &str) -> Result<()> {
        validate_account_name(account)?;
        Self::lock(&self.clients)?.remove(account);
        Ok(())
    }
}

/// Writes `bytes` to `path` via a same-directory temp file, `sync_all`, and atomic rename.
///
/// When `owner_only` is `true`, newly created directories receive mode `0o700` and files receive
/// mode `0o600` on Unix before any bytes are written.
pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8], owner_only: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_parent_dir(parent, owner_only)?;

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));

    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if owner_only {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        #[cfg(unix)]
        if owner_only {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

fn ensure_parent_dir(parent: &Path, owner_only: bool) -> Result<()> {
    if parent.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    if owner_only {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        return Ok(());
    }
    let _ = owner_only;
    fs::create_dir_all(parent)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("tasktwine-auth-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_token(tag: &str) -> OAuthToken {
        OAuthToken {
            access_token: format!("access-secret-{tag}"),
            refresh_token: Some(format!("refresh-secret-{tag}")),
            token_type: Some("Bearer".to_string()),
            scope: Some("https://www.googleapis.com/auth/tasks".to_string()),
            expires_at: Some(DateTime::from_timestamp(1_800_000_000, 0).unwrap()),
        }
    }

    fn sample_creds(tag: &str) -> OAuthClientCredentials {
        OAuthClientCredentials {
            client_id: format!("client-id-{tag}"),
            client_secret: format!("client-secret-{tag}"),
            auth_uri: Some("https://accounts.google.com/o/oauth2/auth".to_string()),
            token_uri: Some("https://oauth2.googleapis.com/token".to_string()),
            redirect_uris: vec!["http://127.0.0.1".to_string()],
        }
    }

    #[test]
    fn debug_output_redacts_secrets() {
        let token = sample_token("topsecret");
        let debug = format!("{token:?}");
        assert!(!debug.contains("access-secret-topsecret"));
        assert!(!debug.contains("refresh-secret-topsecret"));
        assert!(debug.contains("[REDACTED]"));

        let creds = sample_creds("topsecret");
        let creds_debug = format!("{creds:?}");
        assert!(!creds_debug.contains("client-secret-topsecret"));
        assert!(creds_debug.contains("[REDACTED]"));
        assert!(creds_debug.contains("client-id-topsecret"));
    }

    #[test]
    fn file_token_store_isolates_accounts_and_sets_0600_mode() {
        let dir = TempDir::new();
        let store_dir = dir.0.join("tokens");
        let store = FileTokenStore::new(&store_dir);

        assert!(store.load_token("personal").unwrap().is_none());
        assert!(store.load_client_credentials("personal").unwrap().is_none());

        let personal_token = sample_token("personal");
        let work_token = sample_token("work");
        let personal_creds = sample_creds("personal");
        let work_creds = sample_creds("work");

        store.save_token("personal", &personal_token).unwrap();
        store.save_token("work", &work_token).unwrap();
        store
            .save_client_credentials("personal", &personal_creds)
            .unwrap();
        store.save_client_credentials("work", &work_creds).unwrap();

        assert_eq!(store.load_token("personal").unwrap(), Some(personal_token));
        assert_eq!(store.load_token("work").unwrap(), Some(work_token));
        assert_eq!(
            store.load_client_credentials("personal").unwrap(),
            Some(personal_creds)
        );
        assert_eq!(
            store.load_client_credentials("work").unwrap(),
            Some(work_creds)
        );

        let token_path = store_dir.join("token-personal.json");
        let client_path = store_dir.join("client-work.json");
        assert!(token_path.exists());
        assert!(client_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&store_dir).unwrap().permissions().mode() & 0o777;
            let token_mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            let client_mode = fs::metadata(&client_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(token_mode, 0o600);
            assert_eq!(client_mode, 0o600);
        }

        // Overwrite leaves no stray temp files.
        let updated = sample_token("personal-v2");
        store.save_token("personal", &updated).unwrap();
        assert_eq!(store.load_token("personal").unwrap(), Some(updated));
        let entries: Vec<_> = fs::read_dir(&store_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 4);

        store.delete_token("personal").unwrap();
        assert!(store.load_token("personal").unwrap().is_none());
        // Deleting missing token succeeds silently.
        store.delete_token("personal").unwrap();
        assert!(store.load_token("work").unwrap().is_some());

        store.delete_client_credentials("personal").unwrap();
        assert!(store.load_client_credentials("personal").unwrap().is_none());
        // Deleting missing client credentials succeeds silently and leaves siblings untouched.
        store.delete_client_credentials("personal").unwrap();
        assert!(store.load_client_credentials("work").unwrap().is_some());
    }

    #[test]
    fn token_stores_reject_invalid_account_names() {
        let dir = TempDir::new();
        let file_store = FileTokenStore::new(&dir.0);
        let mem_store = MemoryTokenStore::new();
        let token = sample_token("x");
        let creds = sample_creds("x");

        for store in [
            &file_store as &dyn TokenStore,
            &mem_store as &dyn TokenStore,
        ] {
            for bad in ["", "Work", "../escape", "a/b", "has space"] {
                assert!(store.load_token(bad).is_err());
                assert!(store.save_token(bad, &token).is_err());
                assert!(store.delete_token(bad).is_err());
                assert!(store.load_client_credentials(bad).is_err());
                assert!(store.save_client_credentials(bad, &creds).is_err());
                assert!(store.delete_client_credentials(bad).is_err());
            }
        }
    }

    #[test]
    fn memory_token_store_isolates_accounts() {
        let store = MemoryTokenStore::new();
        let t1 = sample_token("a");
        let t2 = sample_token("b");
        let c1 = sample_creds("a");

        store.save_token("alpha", &t1).unwrap();
        store.save_token("beta", &t2).unwrap();
        store.save_client_credentials("alpha", &c1).unwrap();

        assert_eq!(store.load_token("alpha").unwrap(), Some(t1));
        assert_eq!(store.load_token("beta").unwrap(), Some(t2));
        assert_eq!(store.load_client_credentials("alpha").unwrap(), Some(c1));
        assert!(store.load_client_credentials("beta").unwrap().is_none());

        store.delete_token("alpha").unwrap();
        assert!(store.load_token("alpha").unwrap().is_none());
        assert!(store.load_token("beta").unwrap().is_some());

        store
            .save_client_credentials("beta", &sample_creds("b"))
            .unwrap();
        store.delete_client_credentials("alpha").unwrap();
        assert!(store.load_client_credentials("alpha").unwrap().is_none());
        store.delete_client_credentials("alpha").unwrap();
        assert!(store.load_client_credentials("beta").unwrap().is_some());
    }

    #[test]
    fn file_token_store_sanitizes_json_parse_errors() {
        let dir = TempDir::new();
        let store = FileTokenStore::new(&dir.0);
        fs::write(
            dir.0.join("token-broken.json"),
            r#"{"access_token": "super-secret-value", "expires_at": "not-a-timestamp"}"#,
        )
        .unwrap();
        let err = store.load_token("broken").unwrap_err().to_string();
        assert!(!err.contains("super-secret-value"));
    }
}
