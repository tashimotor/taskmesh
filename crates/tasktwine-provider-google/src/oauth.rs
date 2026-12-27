//! Google OAuth 2.0 PKCE (`S256`) flow, credential resolution, loopback callback server,
//! and thread-safe token refresh manager.

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tasktwine_core::auth::{OAuthClientCredentials, OAuthToken, TokenStore};
use tasktwine_core::config::{
    DEFAULT_GOOGLE_ACCOUNT, EffectiveGoogleAccount, validate_account_name,
};
use tasktwine_core::error::{Result, TaskTwineError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, warn};
use url::Url;

pub const DEFAULT_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/tasks";
pub const TOKEN_REFRESH_MARGIN_SECS: i64 = 60;

const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Authorization and token endpoint URLs for Google OAuth 2.0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthEndpoints {
    pub auth_url: String,
    pub token_url: String,
}

impl OAuthEndpoints {
    pub fn new(auth_url: impl Into<String>, token_url: impl Into<String>) -> Self {
        Self {
            auth_url: auth_url.into(),
            token_url: token_url.into(),
        }
    }

    fn from_credentials(creds: &OAuthClientCredentials) -> Self {
        let auth_url = creds
            .auth_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_AUTH_URL)
            .to_string();
        let token_url = creds
            .token_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_TOKEN_URL)
            .to_string();
        Self {
            auth_url,
            token_url,
        }
    }
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            auth_url: DEFAULT_AUTH_URL.to_string(),
            token_url: DEFAULT_TOKEN_URL.to_string(),
        }
    }
}

/// PKCE `S256` verifier and challenge pair with redacted [`fmt::Debug`] output.
#[derive(Clone, PartialEq, Eq)]
pub struct PkceChallenge {
    pub verifier: String,
    pub challenge: String,
    pub method: &'static str,
}

impl fmt::Debug for PkceChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkceChallenge")
            .field("verifier", &"[REDACTED]")
            .field("challenge", &"[REDACTED]")
            .field("method", &self.method)
            .finish()
    }
}

impl PkceChallenge {
    /// Generates a fresh 32-byte random PKCE verifier and its `S256` challenge.
    pub fn generate() -> Self {
        let mut raw = [0u8; 32];
        rand::rng().fill_bytes(&mut raw);
        let verifier = URL_SAFE_NO_PAD.encode(raw);
        Self::from_verifier(&verifier)
    }

    /// Computes the `S256` PKCE challenge for an existing verifier string.
    pub fn from_verifier(verifier: &str) -> Self {
        let digest = Sha256::digest(verifier.as_bytes());
        Self {
            verifier: verifier.to_string(),
            challenge: URL_SAFE_NO_PAD.encode(digest),
            method: "S256",
        }
    }
}

/// Generates a random CSRF `state` token encoded as base64url without padding.
pub fn generate_state() -> String {
    let mut raw = [0u8; 24];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

/// Builds a Google OAuth 2.0 authorization URL configured for offline PKCE `S256` access.
pub fn build_authorization_url(
    endpoints: &OAuthEndpoints,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    pkce: &PkceChallenge,
    state: &str,
) -> Result<Url> {
    let mut url = Url::parse(&endpoints.auth_url)
        .map_err(|err| TaskTwineError::Auth(format!("invalid OAuth authorization URL: {err}")))?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", scope)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", pkce.method)
        .append_pair("state", state)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "select_account consent");
    Ok(url)
}

#[derive(Deserialize)]
struct ClientSecretFile {
    installed: Option<RawClientEntry>,
    web: Option<RawClientEntry>,
}

#[derive(Deserialize)]
struct RawClientEntry {
    client_id: String,
    client_secret: String,
    #[serde(default)]
    auth_uri: Option<String>,
    #[serde(default)]
    token_uri: Option<String>,
    #[serde(default)]
    redirect_uris: Vec<String>,
}

/// Parses a Google OAuth `client_secret.json` document in either `installed` or `web` format.
pub fn parse_client_secret_json(raw: &str) -> Result<OAuthClientCredentials> {
    let parsed: ClientSecretFile = serde_json::from_str(raw).map_err(|err| {
        TaskTwineError::Auth(format!(
            "failed to parse Google client_secret.json at line {}, column {}",
            err.line(),
            err.column()
        ))
    })?;
    let entry = parsed.installed.or(parsed.web).ok_or_else(|| {
        TaskTwineError::Auth(
            "Google client_secret.json must contain an 'installed' or 'web' object".to_string(),
        )
    })?;

    let client_id = entry.client_id.trim().to_string();
    let client_secret = entry.client_secret.trim().to_string();
    if client_id.is_empty() {
        return Err(TaskTwineError::Auth(
            "Google client_secret.json contains an empty client_id".to_string(),
        ));
    }
    if client_secret.is_empty() {
        return Err(TaskTwineError::Auth(
            "Google client_secret.json contains an empty client_secret".to_string(),
        ));
    }

    Ok(OAuthClientCredentials {
        client_id,
        client_secret,
        auth_uri: entry
            .auth_uri
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        token_uri: entry
            .token_uri
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        redirect_uris: entry.redirect_uris,
    })
}

/// Reads and parses a Google OAuth `client_secret.json` file from disk.
pub fn load_client_secret_file(path: &Path) -> Result<OAuthClientCredentials> {
    let raw = fs::read_to_string(path).map_err(|err| {
        TaskTwineError::Auth(format!(
            "failed to read Google client secret file '{}': {err}",
            path.display()
        ))
    })?;
    parse_client_secret_json(&raw)
}

/// Resolves Google OAuth client credentials for `account` using this lookup order:
/// 1. `token_store.load_client_credentials(account)`
/// 2. `token_store.load_client_credentials("default")` when `account != "default"`
/// 3. `effective.client_secret_path` when set and non-empty
/// 4. `TASKTWINE_GOOGLE_CLIENT_ID` (and optional `TASKTWINE_GOOGLE_CLIENT_SECRET`) via `env_get`
/// 5. Compile-time `option_env!("TASKTWINE_GOOGLE_CLIENT_ID")` (and optional secret)
pub fn resolve_client_credentials<F>(
    account: &str,
    token_store: &dyn TokenStore,
    effective: &EffectiveGoogleAccount,
    env_get: F,
) -> Result<OAuthClientCredentials>
where
    F: Fn(&str) -> Option<String>,
{
    resolve_client_credentials_with_compiled(
        account,
        token_store,
        effective,
        env_get,
        option_env!("TASKTWINE_GOOGLE_CLIENT_ID"),
        option_env!("TASKTWINE_GOOGLE_CLIENT_SECRET"),
    )
}

fn resolve_client_credentials_with_compiled<F>(
    account: &str,
    token_store: &dyn TokenStore,
    effective: &EffectiveGoogleAccount,
    env_get: F,
    compiled_id: Option<&str>,
    compiled_secret: Option<&str>,
) -> Result<OAuthClientCredentials>
where
    F: Fn(&str) -> Option<String>,
{
    validate_account_name(account)?;

    if let Some(creds) = token_store.load_client_credentials(account)? {
        return Ok(creds);
    }

    if account != DEFAULT_GOOGLE_ACCOUNT
        && let Some(creds) = token_store.load_client_credentials(DEFAULT_GOOGLE_ACCOUNT)?
    {
        return Ok(creds);
    }

    if let Some(path) = effective
        .client_secret_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return load_client_secret_file(Path::new(path));
    }

    if let Some(client_id) = env_get("TASKTWINE_GOOGLE_CLIENT_ID")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        let client_secret = env_get("TASKTWINE_GOOGLE_CLIENT_SECRET")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        return Ok(OAuthClientCredentials {
            client_id,
            client_secret,
            auth_uri: None,
            token_uri: None,
            redirect_uris: Vec::new(),
        });
    }

    if let Some(client_id) = compiled_id.map(str::trim).filter(|s| !s.is_empty()) {
        let client_secret = compiled_secret.map(str::trim).unwrap_or_default();
        return Ok(OAuthClientCredentials {
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
            auth_uri: None,
            token_uri: None,
            redirect_uris: Vec::new(),
        });
    }

    Err(TaskTwineError::Auth(format!(
        "no Google OAuth client credentials found for account '{account}'"
    )))
}

/// Loopback HTTP server receiving a single OAuth 2.0 authorization callback on `127.0.0.1`.
pub struct OAuthCallbackServer {
    listener: TcpListener,
    redirect_uri: String,
}

impl OAuthCallbackServer {
    /// Binds an ephemeral loopback port and constructs `http://127.0.0.1:<port>/callback`.
    pub async fn bind() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{}/callback", addr.port()),
        })
    }

    /// Returns the redirect URI bound by this server.
    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    /// Waits for `GET /callback`, validates `state`, replies with an HTML status page,
    /// and returns the authorization code.
    pub async fn wait_for_code(self, expected_state: &str, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let (mut stream, _) = tokio::time::timeout_at(deadline, self.listener.accept())
                .await
                .map_err(|_| TaskTwineError::Auth("OAuth callback timed out".to_string()))??;

            let Some(target) = read_callback_target(&mut stream, deadline).await? else {
                continue;
            };

            let parsed = match Url::parse(&format!("http://127.0.0.1{target}")) {
                Ok(url) => url,
                Err(_) => {
                    write_html_response(&mut stream, 400, "Bad Request", "Malformed callback URL.")
                        .await;
                    continue;
                }
            };

            if parsed.path() != "/callback" {
                write_html_response(&mut stream, 404, "Not Found", "Not found.").await;
                continue;
            }

            let mut code = None;
            let mut state = None;
            let mut oauth_error = None;
            for (k, v) in parsed.query_pairs() {
                match k.as_ref() {
                    "code" => code = Some(v.into_owned()),
                    "state" => state = Some(v.into_owned()),
                    "error" => oauth_error = Some(v.into_owned()),
                    _ => {}
                }
            }

            let state_ok = state.as_deref().is_some_and(|received| {
                constant_time_eq(received.as_bytes(), expected_state.as_bytes())
            });
            if !state_ok {
                write_html_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "Authorization state mismatch. Please restart login.",
                )
                .await;
                return Err(TaskTwineError::Auth(
                    "OAuth callback state mismatch".to_string(),
                ));
            }

            if let Some(err_code) = oauth_error {
                let sanitized = sanitize_oauth_error_code(&err_code);
                write_html_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "Authorization was not granted. You may close this tab.",
                )
                .await;
                return Err(TaskTwineError::Auth(format!(
                    "OAuth authorization failed: {sanitized}"
                )));
            }

            let Some(auth_code) = code.filter(|c| !c.trim().is_empty()) else {
                write_html_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    "Missing authorization code.",
                )
                .await;
                return Err(TaskTwineError::Auth(
                    "OAuth callback missing authorization code".to_string(),
                ));
            };

            write_html_response(
                &mut stream,
                200,
                "OK",
                "Authorization complete. You may close this browser tab.",
            )
            .await;
            return Ok(auth_code);
        }
    }
}

async fn read_callback_target(stream: &mut TcpStream, deadline: Instant) -> Result<Option<String>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read_res = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .map_err(|_| TaskTwineError::Auth("OAuth callback timed out".to_string()))?;
        let n = read_res?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_CALLBACK_REQUEST_BYTES {
            break;
        }
    }
    let header_text = String::from_utf8_lossy(&buf);
    let Some(first_line) = header_text.lines().next() else {
        return Ok(None);
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next();
    let target = parts.next();
    if method != Some("GET") {
        write_html_response(stream, 405, "Method Not Allowed", "Only GET is supported.").await;
        return Ok(None);
    }
    Ok(target.map(str::to_string))
}

async fn write_html_response(stream: &mut TcpStream, status: u16, reason: &str, message: &str) {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>TaskTwine</title></head>\
         <body><p>{message}</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.flush().await;
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn sanitize_oauth_error_code(code: &str) -> String {
    let cleaned: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "unknown_error".to_string()
    } else {
        cleaned
    }
}

/// Thread-safe per-account OAuth token manager that serializes refreshes and rotates tokens
/// proactively before expiration.
pub struct TokenManager {
    account: String,
    token_store: Arc<dyn TokenStore>,
    client_credentials: OAuthClientCredentials,
    http: reqwest::Client,
    endpoints: OAuthEndpoints,
    refresh_lock: Mutex<()>,
    refresh_margin: chrono::Duration,
}

impl fmt::Debug for TokenManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenManager")
            .field("account", &self.account)
            .field("auth_url", &self.endpoints.auth_url)
            .field("token_url", &self.endpoints.token_url)
            .field("refresh_margin_secs", &self.refresh_margin.num_seconds())
            .finish()
    }
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

#[derive(Deserialize)]
struct TokenEndpointError {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

impl TokenManager {
    /// Creates a token manager using Google OAuth endpoints (honoring URI overrides inside
    /// `client_credentials` when present).
    pub fn new(
        account: impl Into<String>,
        token_store: Arc<dyn TokenStore>,
        client_credentials: OAuthClientCredentials,
    ) -> Result<Self> {
        let account = account.into();
        validate_account_name(&account)?;
        let endpoints = OAuthEndpoints::from_credentials(&client_credentials);
        let http = reqwest::Client::builder()
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()
            .map_err(|err| TaskTwineError::Auth(format!("failed to build HTTP client: {err}")))?;
        Ok(Self {
            account,
            token_store,
            client_credentials,
            http,
            endpoints,
            refresh_lock: Mutex::new(()),
            refresh_margin: chrono::Duration::seconds(TOKEN_REFRESH_MARGIN_SECS),
        })
    }

    /// Creates a token manager with explicit HTTP client and OAuth endpoint URLs.
    pub fn with_endpoints(
        account: impl Into<String>,
        token_store: Arc<dyn TokenStore>,
        client_credentials: OAuthClientCredentials,
        http: reqwest::Client,
        endpoints: OAuthEndpoints,
    ) -> Self {
        Self {
            account: account.into(),
            token_store,
            client_credentials,
            http,
            endpoints,
            refresh_lock: Mutex::new(()),
            refresh_margin: chrono::Duration::seconds(TOKEN_REFRESH_MARGIN_SECS),
        }
    }

    /// Returns the isolated account profile name managed by this instance.
    pub fn account(&self) -> &str {
        &self.account
    }

    /// Returns a valid access token, proactively refreshing when expiration is within 60 seconds.
    pub async fn access_token(&self) -> Result<String> {
        let token = self.load_required_token()?;
        if !self.is_expiring_soon(&token, Utc::now()) {
            return Ok(token.access_token);
        }

        let _guard = self.refresh_lock.lock().await;
        let current = self.load_required_token()?;
        if !self.is_expiring_soon(&current, Utc::now()) {
            return Ok(current.access_token);
        }
        let refreshed = self.refresh_locked(&current).await?;
        Ok(refreshed.access_token)
    }

    /// Forces a single token refresh unless another caller already replaced `failed_access_token`
    /// with a fresh token while waiting for the refresh lock.
    pub async fn force_refresh(&self, failed_access_token: Option<&str>) -> Result<String> {
        let _guard = self.refresh_lock.lock().await;
        let current = self.load_required_token()?;
        if let Some(failed) = failed_access_token
            && current.access_token != failed
            && !self.is_expiring_soon(&current, Utc::now())
        {
            return Ok(current.access_token);
        }
        let refreshed = self.refresh_locked(&current).await?;
        Ok(refreshed.access_token)
    }

    /// Exchanges an OAuth authorization code and PKCE verifier for tokens and persists them.
    pub async fn exchange_code(
        &self,
        code: &str,
        redirect_uri: &str,
        pkce_verifier: &str,
    ) -> Result<OAuthToken> {
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", pkce_verifier),
            ("client_id", self.client_credentials.client_id.as_str()),
        ];
        if !self.client_credentials.client_secret.is_empty() {
            form.push((
                "client_secret",
                self.client_credentials.client_secret.as_str(),
            ));
        }

        let secrets = [
            code,
            pkce_verifier,
            self.client_credentials.client_secret.as_str(),
        ];
        let parsed = self.post_token_form(&form, &secrets).await?;
        let token = OAuthToken {
            access_token: parsed.access_token,
            refresh_token: parsed.refresh_token.filter(|s| !s.is_empty()),
            token_type: parsed.token_type,
            scope: parsed.scope,
            expires_at: parsed
                .expires_in
                .map(|secs| Utc::now() + chrono::Duration::seconds(secs)),
        };
        self.token_store.save_token(&self.account, &token)?;
        debug!(account = %self.account, "stored new OAuth token after code exchange");
        Ok(token)
    }

    /// Executes the PKCE `S256` authorization flow using `open_browser` to present the login URL.
    pub async fn authorize_interactive<F>(
        &self,
        open_browser: F,
        scope: &str,
        timeout: Duration,
    ) -> Result<OAuthToken>
    where
        F: FnOnce(&str) -> Result<()>,
    {
        let callback = OAuthCallbackServer::bind().await?;
        let redirect_uri = callback.redirect_uri().to_string();
        let pkce = PkceChallenge::generate();
        let state = generate_state();
        let auth_url = build_authorization_url(
            &self.endpoints,
            &self.client_credentials.client_id,
            &redirect_uri,
            scope,
            &pkce,
            &state,
        )?;

        open_browser(auth_url.as_str())?;
        let code = callback.wait_for_code(&state, timeout).await?;
        self.exchange_code(&code, &redirect_uri, &pkce.verifier)
            .await
    }

    /// Executes the PKCE `S256` authorization flow by opening the system browser.
    pub async fn authorize_with_system_browser(
        &self,
        scope: &str,
        timeout: Duration,
    ) -> Result<OAuthToken> {
        self.authorize_interactive(
            |url| {
                open::that(url).map_err(|err| {
                    TaskTwineError::Auth(format!("failed to open system browser for OAuth: {err}"))
                })
            },
            scope,
            timeout,
        )
        .await
    }

    fn load_required_token(&self) -> Result<OAuthToken> {
        self.token_store.load_token(&self.account)?.ok_or_else(|| {
            TaskTwineError::Auth(format!(
                "no stored OAuth token for Google account '{}'",
                self.account
            ))
        })
    }

    fn is_expiring_soon(&self, token: &OAuthToken, now: DateTime<Utc>) -> bool {
        token
            .expires_at
            .is_some_and(|exp| exp <= now + self.refresh_margin)
    }

    async fn refresh_locked(&self, current: &OAuthToken) -> Result<OAuthToken> {
        let refresh_token = current
            .refresh_token
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                TaskTwineError::Auth(format!(
                    "missing refresh token for Google account '{}'",
                    self.account
                ))
            })?;

        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", self.client_credentials.client_id.as_str()),
        ];
        if !self.client_credentials.client_secret.is_empty() {
            form.push((
                "client_secret",
                self.client_credentials.client_secret.as_str(),
            ));
        }

        let secrets = [
            refresh_token,
            current.access_token.as_str(),
            self.client_credentials.client_secret.as_str(),
        ];
        let parsed = self.post_token_form(&form, &secrets).await?;

        let updated = OAuthToken {
            access_token: parsed.access_token,
            refresh_token: parsed
                .refresh_token
                .filter(|s| !s.is_empty())
                .or_else(|| current.refresh_token.clone()),
            token_type: parsed.token_type.or_else(|| current.token_type.clone()),
            scope: parsed.scope.or_else(|| current.scope.clone()),
            expires_at: parsed
                .expires_in
                .map(|secs| Utc::now() + chrono::Duration::seconds(secs)),
        };
        self.token_store.save_token(&self.account, &updated)?;
        debug!(account = %self.account, "refreshed Google OAuth access token");
        Ok(updated)
    }

    async fn post_token_form(
        &self,
        form: &[(&str, &str)],
        secrets: &[&str],
    ) -> Result<TokenEndpointResponse> {
        let resp = self
            .http
            .post(&self.endpoints.token_url)
            .form(form)
            .send()
            .await
            .map_err(|err| TaskTwineError::Http {
                status: None,
                message: format!(
                    "OAuth token request failed for account '{}': {}",
                    self.account,
                    err.without_url()
                ),
            })?;

        let status = resp.status();
        let body = resp.text().await.map_err(|err| TaskTwineError::Http {
            status: None,
            message: format!(
                "failed to read OAuth token response for account '{}': {}",
                self.account,
                err.without_url()
            ),
        })?;

        if !status.is_success() {
            let code = status.as_u16();
            let detail = format_token_error(&body, secrets);
            warn!(
                account = %self.account,
                status = code,
                error = %detail,
                "Google OAuth token endpoint returned an error"
            );
            let message = format!("OAuth token endpoint returned HTTP {code}: {detail}");
            if matches!(code, 408 | 429 | 500..=599) {
                return Err(TaskTwineError::Http {
                    status: Some(code),
                    message,
                });
            }
            return Err(TaskTwineError::Auth(message));
        }

        let parsed: TokenEndpointResponse = serde_json::from_str(&body).map_err(|err| {
            TaskTwineError::Auth(format!(
                "failed to parse OAuth token response for account '{}' at line {}, column {}",
                self.account,
                err.line(),
                err.column()
            ))
        })?;

        if parsed.access_token.trim().is_empty() {
            return Err(TaskTwineError::Auth(format!(
                "OAuth token endpoint returned an empty access token for account '{}'",
                self.account
            )));
        }

        Ok(parsed)
    }
}

fn format_token_error(body: &str, secrets: &[&str]) -> String {
    let Ok(parsed) = serde_json::from_str::<TokenEndpointError>(body) else {
        return "unexpected error response".to_string();
    };
    let mut parts = Vec::new();
    if let Some(code) = parsed.error.filter(|s| !s.trim().is_empty()) {
        parts.push(redact_secrets(code.trim(), secrets));
    }
    if let Some(desc) = parsed.error_description.filter(|s| !s.trim().is_empty()) {
        parts.push(redact_secrets(desc.trim(), secrets));
    }
    if parts.is_empty() {
        "unexpected error response".to_string()
    } else {
        parts.join(": ")
    }
}

fn redact_secrets(input: &str, secrets: &[&str]) -> String {
    let mut output = input.to_string();
    for secret in secrets {
        if !secret.is_empty() && output.contains(secret) {
            output = output.replace(secret, "[REDACTED]");
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tasktwine_core::auth::MemoryTokenStore;
    use test_support::TempFile;

    mod test_support {
        use std::fs;
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);

        pub struct TempFile {
            pub path: PathBuf,
        }

        impl TempFile {
            pub fn write(contents: &str) -> Self {
                let id = COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "tasktwine-google-oauth-{}-{id}.json",
                    std::process::id()
                ));
                fs::write(&path, contents).expect("write temp client secret");
                Self { path }
            }
        }

        impl Drop for TempFile {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn make_creds(tag: &str) -> OAuthClientCredentials {
        OAuthClientCredentials {
            client_id: format!("id-{tag}"),
            client_secret: format!("sec-{tag}"),
            auth_uri: None,
            token_uri: None,
            redirect_uris: Vec::new(),
        }
    }

    #[test]
    fn pkce_matches_rfc7636_s256_vector_and_redacts_debug() {
        let pkce = PkceChallenge::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(pkce.method, "S256");
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );

        let dbg = format!("{pkce:?}");
        assert!(!dbg.contains(&pkce.verifier));
        assert!(!dbg.contains(&pkce.challenge));
        assert!(dbg.contains("[REDACTED]"));

        let random = PkceChallenge::generate();
        assert_eq!(random.verifier.len(), 43);
        assert_eq!(random.challenge.len(), 43);
    }

    #[test]
    fn authorization_url_contains_expected_pkce_parameters() {
        let pkce = PkceChallenge::from_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        let url = build_authorization_url(
            &OAuthEndpoints::default(),
            "my-client-id",
            "http://127.0.0.1:4321/callback",
            DEFAULT_OAUTH_SCOPE,
            &pkce,
            "state-abc",
        )
        .unwrap();
        let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("my-client-id")
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some("http://127.0.0.1:4321/callback")
        );
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some(DEFAULT_OAUTH_SCOPE)
        );
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(params.get("state").map(String::as_str), Some("state-abc"));
        assert_eq!(
            params.get("access_type").map(String::as_str),
            Some("offline")
        );
        assert_eq!(
            params.get("prompt").map(String::as_str),
            Some("select_account consent")
        );
    }

    #[test]
    fn parses_installed_and_web_client_secret_formats() {
        let installed = r#"{
            "installed": {
                "client_id": "inst-id.apps.googleusercontent.com",
                "client_secret": "inst-secret",
                "auth_uri": "https://accounts.google.com/o/oauth2/auth",
                "token_uri": "https://oauth2.googleapis.com/token",
                "redirect_uris": ["http://localhost"]
            }
        }"#;
        let creds = parse_client_secret_json(installed).unwrap();
        assert_eq!(creds.client_id, "inst-id.apps.googleusercontent.com");
        assert_eq!(creds.client_secret, "inst-secret");
        assert_eq!(creds.redirect_uris, vec!["http://localhost"]);

        let web = r#"{
            "web": {
                "client_id": "web-id.apps.googleusercontent.com",
                "client_secret": "web-secret"
            }
        }"#;
        let creds = parse_client_secret_json(web).unwrap();
        assert_eq!(creds.client_id, "web-id.apps.googleusercontent.com");
        assert_eq!(creds.client_secret, "web-secret");

        let broken = r#"{"installed": {"client_id": "x", "client_secret": "leaky-secret", "redirect_uris": "bad"}}"#;
        let err = parse_client_secret_json(broken).unwrap_err().to_string();
        assert!(!err.contains("leaky-secret"));
    }

    #[test]
    fn credential_resolution_follows_exact_fallback_order() {
        let store = MemoryTokenStore::new();
        let file =
            TempFile::write(r#"{"installed":{"client_id":"id-file","client_secret":"sec-file"}}"#);
        let file_path = file.path.to_string_lossy().to_string();
        let effective_with_file = EffectiveGoogleAccount {
            account: "work".to_string(),
            endpoint: "https://tasksmcp.googleapis.com/mcp/v1".to_string(),
            client_secret_path: Some(file_path.clone()),
        };
        let effective_empty = EffectiveGoogleAccount {
            account: "work".to_string(),
            endpoint: "https://tasksmcp.googleapis.com/mcp/v1".to_string(),
            client_secret_path: None,
        };

        // 5. Compiled fallback.
        let c5 = resolve_client_credentials_with_compiled(
            "work",
            &store,
            &effective_empty,
            |_| None,
            Some("id-compiled"),
            Some("sec-compiled"),
        )
        .unwrap();
        assert_eq!(c5.client_id, "id-compiled");
        assert_eq!(c5.client_secret, "sec-compiled");

        // 4. Env closure beats compiled fallback.
        let c4 = resolve_client_credentials_with_compiled(
            "work",
            &store,
            &effective_empty,
            |key| match key {
                "TASKTWINE_GOOGLE_CLIENT_ID" => Some("id-env".to_string()),
                "TASKTWINE_GOOGLE_CLIENT_SECRET" => Some("sec-env".to_string()),
                _ => None,
            },
            Some("id-compiled"),
            Some("sec-compiled"),
        )
        .unwrap();
        assert_eq!(c4.client_id, "id-env");
        assert_eq!(c4.client_secret, "sec-env");

        // 3. client_secret_path beats env vars.
        let c3 = resolve_client_credentials_with_compiled(
            "work",
            &store,
            &effective_with_file,
            |key| (key == "TASKTWINE_GOOGLE_CLIENT_ID").then(|| "id-env".to_string()),
            Some("id-compiled"),
            None,
        )
        .unwrap();
        assert_eq!(c3.client_id, "id-file");

        // 2. "default" token store entry beats client_secret_path when account != "default".
        store
            .save_client_credentials("default", &make_creds("default-store"))
            .unwrap();
        let c2 = resolve_client_credentials_with_compiled(
            "work",
            &store,
            &effective_with_file,
            |_| None,
            Some("id-compiled"),
            None,
        )
        .unwrap();
        assert_eq!(c2.client_id, "id-default-store");

        // 1. Account-specific token store entry wins over all fallbacks.
        store
            .save_client_credentials("work", &make_creds("work-store"))
            .unwrap();
        let c1 = resolve_client_credentials_with_compiled(
            "work",
            &store,
            &effective_with_file,
            |_| None,
            Some("id-compiled"),
            None,
        )
        .unwrap();
        assert_eq!(c1.client_id, "id-work-store");
    }

    #[tokio::test]
    async fn token_manager_proactively_refreshes_once_across_concurrent_callers() {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let addr = std_listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let server = tokio::spawn(async move {
            let listener = TcpListener::from_std(std_listener).unwrap();
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_clone = Arc::clone(&hits_clone);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let body = r#"{"access_token":"new-tok","expires_in":3600}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let store = Arc::new(MemoryTokenStore::new());
        // Expires in 30 seconds, inside the 60-second refresh margin.
        store
            .save_token(
                "work",
                &OAuthToken {
                    access_token: "old-tok".to_string(),
                    refresh_token: Some("keep-ref".to_string()),
                    token_type: Some("Bearer".to_string()),
                    scope: Some(DEFAULT_OAUTH_SCOPE.to_string()),
                    expires_at: Some(Utc::now() + chrono::Duration::seconds(30)),
                },
            )
            .unwrap();

        let tm = Arc::new(TokenManager::with_endpoints(
            "work",
            Arc::clone(&store) as Arc<dyn TokenStore>,
            make_creds("secret-never-logged"),
            reqwest::Client::new(),
            OAuthEndpoints::new("http://127.0.0.1/auth", format!("http://{addr}/token")),
        ));

        let dbg = format!("{tm:?}");
        assert!(!dbg.contains("secret-never-logged"));

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let tm_ref = Arc::clone(&tm);
            tasks.push(tokio::spawn(
                async move { tm_ref.access_token().await.unwrap() },
            ));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), "new-tok");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let persisted = store.load_token("work").unwrap().unwrap();
        assert_eq!(persisted.refresh_token.as_deref(), Some("keep-ref"));
        server.abort();
    }

    #[test]
    fn token_error_redacts_echoed_secrets() {
        let body = r#"{"error":"invalid_grant","error_description":"bad secret-val and ref-val"}"#;
        let msg = format_token_error(body, &["secret-val", "ref-val"]);
        assert!(msg.contains("invalid_grant"));
        assert!(!msg.contains("secret-val"));
        assert!(!msg.contains("ref-val"));
        assert!(msg.contains("[REDACTED]"));
    }

    async fn spawn_single_response_server(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std_listener.set_nonblocking(true).unwrap();
        let addr = std_listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let listener = TcpListener::from_std(std_listener).unwrap();
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });
        (format!("http://{addr}/token"), handle)
    }

    #[tokio::test]
    async fn post_token_form_classifies_transient_and_permanent_errors() {
        let store = Arc::new(MemoryTokenStore::new());
        let secret = "client-secret-should-redact";

        let (url_503, s503) = spawn_single_response_server(
            "503 Service Unavailable",
            r#"{"error":"temporarily_unavailable","error_description":"echo client-secret-should-redact"}"#,
        )
        .await;
        let tm_503 = TokenManager::with_endpoints(
            "work",
            Arc::clone(&store) as Arc<dyn TokenStore>,
            make_creds(secret),
            reqwest::Client::new(),
            OAuthEndpoints::new("http://127.0.0.1/auth", url_503),
        );
        let err_503 = tm_503
            .post_token_form(&[("grant_type", "refresh_token")], &[secret])
            .await
            .err()
            .expect("expected 503 error");
        s503.await.unwrap();
        match err_503 {
            TaskTwineError::Http {
                status: Some(503),
                message,
            } => {
                assert!(message.contains("temporarily_unavailable"));
                assert!(!message.contains(secret));
                assert!(message.contains("[REDACTED]"));
            }
            other => panic!("expected Http(Some(503)), got {other:?}"),
        }

        let (url_400, s400) = spawn_single_response_server(
            "400 Bad Request",
            r#"{"error":"invalid_grant","error_description":"bad client-secret-should-redact"}"#,
        )
        .await;
        let tm_400 = TokenManager::with_endpoints(
            "work",
            Arc::clone(&store) as Arc<dyn TokenStore>,
            make_creds(secret),
            reqwest::Client::new(),
            OAuthEndpoints::new("http://127.0.0.1/auth", url_400),
        );
        let err_400 = tm_400
            .post_token_form(&[("grant_type", "refresh_token")], &[secret])
            .await
            .err()
            .expect("expected 400 error");
        s400.await.unwrap();
        match err_400 {
            TaskTwineError::Auth(message) => {
                assert!(message.contains("invalid_grant"));
                assert!(!message.contains(secret));
                assert!(message.contains("[REDACTED]"));
            }
            other => panic!("expected Auth error on 400 invalid_grant, got {other:?}"),
        }

        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let tm_net = TokenManager::with_endpoints(
            "work",
            store as Arc<dyn TokenStore>,
            make_creds(secret),
            reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap(),
            OAuthEndpoints::new(
                "http://127.0.0.1/auth",
                format!("http://{closed_addr}/token"),
            ),
        );
        let err_net = tm_net
            .post_token_form(&[("grant_type", "refresh_token")], &[secret])
            .await
            .err()
            .expect("expected transport error");
        assert!(
            matches!(err_net, TaskTwineError::Http { status: None, .. }),
            "expected Http(None) on transport error, got {err_net:?}"
        );
    }
}
