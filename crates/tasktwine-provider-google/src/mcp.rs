//! Streamable HTTP JSON-RPC 2.0 client for the Google Tasks MCP server.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use serde_json::{Value, json};
use tasktwine_core::error::{Result, TaskTwineError};
use tokio::sync::Mutex;
use tracing::{debug, warn};
use url::Url;

use crate::oauth::TokenManager;

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
pub const DEFAULT_MAX_RETRIES: usize = 3;
pub const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_millis(200);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const HEADER_MCP_SESSION_ID: &str = "Mcp-Session-Id";
const HEADER_MCP_PROTOCOL_VERSION: &str = "MCP-Protocol-Version";
const ACCEPT_HEADER_VALUE: &str = "application/json, text/event-stream";
const MAX_RETRY_AFTER_SECS: u64 = 30;
const PROVIDER_LABEL: &str = "google";

/// Builder for [`McpClient`].
pub struct McpClientBuilder {
    endpoint: String,
    token_manager: Arc<TokenManager>,
    http: Option<reqwest::Client>,
    max_retries: usize,
    retry_base_delay: Duration,
    timeout: Duration,
    client_name: String,
    client_version: String,
}

impl McpClientBuilder {
    pub fn new(endpoint: impl Into<String>, token_manager: Arc<TokenManager>) -> Self {
        Self {
            endpoint: endpoint.into(),
            token_manager,
            http: None,
            max_retries: DEFAULT_MAX_RETRIES,
            retry_base_delay: DEFAULT_RETRY_BASE_DELAY,
            timeout: DEFAULT_REQUEST_TIMEOUT,
            client_name: "tasktwine".to_string(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http = Some(client);
        self
    }

    pub fn max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn build(self) -> Result<McpClient> {
        let endpoint = self.endpoint.trim().to_string();
        let parsed = Url::parse(&endpoint).map_err(|err| {
            TaskTwineError::Config(format!("invalid Google Tasks MCP endpoint URL: {err}"))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(TaskTwineError::Config(
                "Google Tasks MCP endpoint must use http or https".to_string(),
            ));
        }

        let http = match self.http {
            Some(client) => client,
            None => reqwest::Client::builder()
                .timeout(self.timeout)
                .build()
                .map_err(|err| TaskTwineError::Http {
                    status: None,
                    message: format!("failed to construct HTTP client: {err}"),
                })?,
        };

        Ok(McpClient {
            endpoint,
            token_manager: self.token_manager,
            http,
            max_retries: self.max_retries,
            retry_base_delay: self.retry_base_delay,
            client_name: self.client_name,
            client_version: self.client_version,
            next_request_id: AtomicU64::new(1),
            session: Mutex::new(SessionState::default()),
        })
    }
}

#[derive(Default)]
struct SessionState {
    initialized: bool,
    session_id: Option<String>,
    protocol_version: Option<String>,
    generation: u64,
}

#[derive(Clone)]
struct SessionSnapshot {
    session_id: Option<String>,
    protocol_version: Option<String>,
    generation: u64,
}

enum RawRpcOutcome {
    Message {
        body: Value,
        session_id: Option<String>,
    },
    Accepted {
        session_id: Option<String>,
    },
    SessionNotFound,
}

/// Streamable HTTP MCP client supporting JSON and SSE responses, session lifecycle management,
/// OAuth `401` refresh retries, `404` re-initialization, and exponential backoff.
pub struct McpClient {
    endpoint: String,
    token_manager: Arc<TokenManager>,
    http: reqwest::Client,
    max_retries: usize,
    retry_base_delay: Duration,
    client_name: String,
    client_version: String,
    next_request_id: AtomicU64,
    session: Mutex<SessionState>,
}

impl fmt::Debug for McpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpClient")
            .field("endpoint", &self.endpoint)
            .field("account", &self.token_manager.account())
            .field("max_retries", &self.max_retries)
            .finish()
    }
}

impl McpClient {
    /// Returns the configured MCP endpoint URL.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns the backing token manager.
    pub fn token_manager(&self) -> &Arc<TokenManager> {
        &self.token_manager
    }

    /// Performs the MCP `initialize` and `notifications/initialized` handshake when needed.
    pub async fn initialize(&self) -> Result<()> {
        let _ = self.ensure_session().await?;
        Ok(())
    }

    /// Invokes an MCP tool via `tools/call` and extracts `structuredContent` or parsed text JSON.
    pub async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<Value> {
        let mut session = self.ensure_session().await?;
        let mut reinitialized = false;

        loop {
            let id = self.next_id();
            let payload = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": tool_name,
                    "arguments": arguments,
                }
            });

            match self
                .send_raw_with_retry(&payload, Some(id), Some(&session))
                .await?
            {
                RawRpcOutcome::SessionNotFound if !reinitialized => {
                    debug!(
                        account = %self.token_manager.account(),
                        tool = %tool_name,
                        "MCP session returned 404; reinitializing session once"
                    );
                    session = self.reinitialize_after_404(session.generation).await?;
                    reinitialized = true;
                }
                RawRpcOutcome::SessionNotFound => {
                    return Err(TaskTwineError::Http {
                        status: Some(404),
                        message: format!(
                            "MCP tool '{tool_name}' returned HTTP 404 after session reinitialization"
                        ),
                    });
                }
                RawRpcOutcome::Accepted { .. } => {
                    return Err(TaskTwineError::Provider {
                        provider: PROVIDER_LABEL.to_string(),
                        message: format!(
                            "MCP tool '{tool_name}' returned an empty accepted response"
                        ),
                    });
                }
                RawRpcOutcome::Message { body, .. } => {
                    let result = extract_rpc_result(&body)?;
                    return extract_tool_payload(tool_name, result);
                }
            }
        }
    }

    fn next_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    async fn ensure_session(&self) -> Result<SessionSnapshot> {
        let mut state = self.session.lock().await;
        if state.initialized {
            return Ok(snapshot(&state));
        }
        self.initialize_locked(&mut state).await
    }

    async fn reinitialize_after_404(&self, seen_generation: u64) -> Result<SessionSnapshot> {
        let mut state = self.session.lock().await;
        if state.initialized && state.generation != seen_generation {
            return Ok(snapshot(&state));
        }
        state.initialized = false;
        state.session_id = None;
        state.protocol_version = None;
        self.initialize_locked(&mut state).await
    }

    async fn initialize_locked(&self, state: &mut SessionState) -> Result<SessionSnapshot> {
        let id = self.next_id();
        let init_payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": self.client_name,
                    "version": self.client_version,
                }
            }
        });

        let (session_id, protocol_version) = match self
            .send_raw_with_retry(&init_payload, Some(id), None)
            .await?
        {
            RawRpcOutcome::Message { body, session_id } => {
                let result = extract_rpc_result(&body)?;
                let negotiated = result
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(MCP_PROTOCOL_VERSION)
                    .to_string();
                (session_id, negotiated)
            }
            RawRpcOutcome::SessionNotFound => {
                return Err(TaskTwineError::Http {
                    status: Some(404),
                    message: "MCP initialize returned HTTP 404".to_string(),
                });
            }
            RawRpcOutcome::Accepted { .. } => {
                return Err(TaskTwineError::Provider {
                    provider: PROVIDER_LABEL.to_string(),
                    message: "MCP initialize returned an empty response body".to_string(),
                });
            }
        };

        let next_generation = state.generation.wrapping_add(1);
        let snap = SessionSnapshot {
            session_id: session_id.clone(),
            protocol_version: Some(protocol_version.clone()),
            generation: next_generation,
        };

        let notif_payload = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        match self
            .send_raw_with_retry(&notif_payload, None, Some(&snap))
            .await?
        {
            RawRpcOutcome::Accepted {
                session_id: updated_sid,
            }
            | RawRpcOutcome::Message {
                session_id: updated_sid,
                ..
            } => {
                state.initialized = true;
                state.session_id = updated_sid.or(session_id);
                state.protocol_version = Some(protocol_version);
                state.generation = next_generation;
                debug!(
                    account = %self.token_manager.account(),
                    protocol_version = ?state.protocol_version,
                    "initialized Google Tasks MCP session"
                );
                Ok(snapshot(state))
            }
            RawRpcOutcome::SessionNotFound => Err(TaskTwineError::Http {
                status: Some(404),
                message: "MCP notifications/initialized returned HTTP 404".to_string(),
            }),
        }
    }

    async fn send_raw_with_retry(
        &self,
        payload: &Value,
        expected_id: Option<u64>,
        session: Option<&SessionSnapshot>,
    ) -> Result<RawRpcOutcome> {
        let mut access_token = self.token_manager.access_token().await?;
        let mut auth_retried = false;
        let mut attempt = 0usize;

        loop {
            let mut req = self
                .http
                .post(&self.endpoint)
                .header(ACCEPT, ACCEPT_HEADER_VALUE)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, format!("Bearer {access_token}"));

            if let Some(snap) = session {
                if let Some(sid) = snap.session_id.as_deref() {
                    req = req.header(HEADER_MCP_SESSION_ID, sid);
                }
                if let Some(ver) = snap.protocol_version.as_deref() {
                    req = req.header(HEADER_MCP_PROTOCOL_VERSION, ver);
                }
            }

            let resp = match req.json(payload).send().await {
                Ok(resp) => resp,
                Err(err) => {
                    if attempt < self.max_retries {
                        let delay = self.backoff_delay(attempt, None);
                        warn!(
                            account = %self.token_manager.account(),
                            attempt,
                            delay_ms = delay.as_millis() as u64,
                            error = %err.without_url(),
                            "transient MCP transport error; retrying"
                        );
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(TaskTwineError::Http {
                        status: err.status().map(|s| s.as_u16()),
                        message: format!("MCP request failed: {}", err.without_url()),
                    });
                }
            };

            let status = resp.status().as_u16();
            let headers = resp.headers().clone();

            if status == 401 {
                if !auth_retried {
                    debug!(
                        account = %self.token_manager.account(),
                        "MCP endpoint returned 401; forcing single OAuth token refresh"
                    );
                    access_token = self
                        .token_manager
                        .force_refresh(Some(&access_token))
                        .await?;
                    auth_retried = true;
                    continue;
                }
                return Err(TaskTwineError::Auth(
                    "Google Tasks MCP returned HTTP 401 after token refresh".to_string(),
                ));
            }

            if status == 404 {
                return Ok(RawRpcOutcome::SessionNotFound);
            }

            if status == 429 || (500..=599).contains(&status) {
                if status == 429 {
                    let body_text = resp.text().await.unwrap_or_default();
                    let detail = extract_http_error_detail(&body_text, &access_token);
                    let is_daily_quota = detail.as_deref().is_some_and(is_daily_quota_error);
                    if !is_daily_quota && attempt < self.max_retries {
                        let delay = self.backoff_delay(attempt, Some(&headers));
                        warn!(
                            account = %self.token_manager.account(),
                            status,
                            attempt,
                            delay_ms = delay.as_millis() as u64,
                            "retryable MCP HTTP status; backing off"
                        );
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                        continue;
                    }
                    let message = match detail {
                        Some(text) => format!("MCP request failed with HTTP {status}: {text}"),
                        None => format!("MCP request failed with HTTP {status}"),
                    };
                    return Err(TaskTwineError::Http {
                        status: Some(status),
                        message,
                    });
                }

                if attempt < self.max_retries {
                    let delay = self.backoff_delay(attempt, Some(&headers));
                    warn!(
                        account = %self.token_manager.account(),
                        status,
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        "retryable MCP HTTP status; backing off"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                    continue;
                }
                let body_text = resp.text().await.unwrap_or_default();
                let message = match extract_http_error_detail(&body_text, &access_token) {
                    Some(detail) => format!("MCP request failed with HTTP {status}: {detail}"),
                    None => format!("MCP request failed with HTTP {status}"),
                };
                return Err(TaskTwineError::Http {
                    status: Some(status),
                    message,
                });
            }

            let session_id = extract_session_id(&headers);
            let content_type = headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let body_text = resp.text().await.map_err(|err| TaskTwineError::Http {
                status: Some(status),
                message: format!("failed to read MCP response body: {}", err.without_url()),
            })?;

            if !(200..=299).contains(&status) {
                if is_elicitation_text(&body_text) {
                    return Err(TaskTwineError::ElicitationRequired(
                        body_text.trim().to_string(),
                    ));
                }
                return Err(TaskTwineError::Http {
                    status: Some(status),
                    message: format!("MCP request returned HTTP {status}"),
                });
            }

            if let Some(id) = expected_id {
                if body_text.trim().is_empty() {
                    return Ok(RawRpcOutcome::Accepted { session_id });
                }
                let parsed = if content_type.contains("text/event-stream") {
                    parse_sse_response(&body_text, id)?
                } else {
                    serde_json::from_str::<Value>(&body_text)?
                };
                return Ok(RawRpcOutcome::Message {
                    body: parsed,
                    session_id,
                });
            }

            // Notification path (HTTP 200/202/204, empty body allowed).
            if !body_text.trim().is_empty() {
                if content_type.contains("text/event-stream") {
                    inspect_sse_for_elicitation(&body_text)?;
                } else if let Ok(val) = serde_json::from_str::<Value>(&body_text) {
                    check_elicitation_request(&val)?;
                }
            }
            return Ok(RawRpcOutcome::Accepted { session_id });
        }
    }

    fn backoff_delay(&self, attempt: usize, headers: Option<&HeaderMap>) -> Duration {
        if let Some(raw) = headers
            .and_then(|h| h.get(RETRY_AFTER))
            .and_then(|v| v.to_str().ok())
            && let Ok(secs) = raw.trim().parse::<u64>()
        {
            return Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS));
        }
        let multiplier = 1u32 << attempt.min(10);
        self.retry_base_delay.saturating_mul(multiplier)
    }
}

fn snapshot(state: &SessionState) -> SessionSnapshot {
    SessionSnapshot {
        session_id: state.session_id.clone(),
        protocol_version: state.protocol_version.clone(),
        generation: state.generation,
    }
}

fn extract_session_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_sse_events(body: &str) -> Vec<String> {
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut events = Vec::new();
    let mut data_lines = Vec::new();

    for line in normalized.split('\n') {
        if line.is_empty() {
            if !data_lines.is_empty() {
                events.push(data_lines.join("\n"));
                data_lines.clear();
            }
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(value.to_string());
        }
    }

    if !data_lines.is_empty() {
        events.push(data_lines.join("\n"));
    }

    events
}

fn parse_sse_response(body: &str, expected_id: u64) -> Result<Value> {
    for event_data in parse_sse_events(body) {
        let trimmed = event_data.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = serde_json::from_str(trimmed)?;
        check_elicitation_request(&msg)?;
        if rpc_id_matches(&msg, expected_id) {
            return Ok(msg);
        }
    }

    Err(TaskTwineError::Provider {
        provider: PROVIDER_LABEL.to_string(),
        message: format!("SSE stream ended without response for JSON-RPC id {expected_id}"),
    })
}

fn inspect_sse_for_elicitation(body: &str) -> Result<()> {
    for event_data in parse_sse_events(body) {
        if let Ok(msg) = serde_json::from_str::<Value>(event_data.trim()) {
            check_elicitation_request(&msg)?;
        }
    }
    Ok(())
}

fn rpc_id_matches(msg: &Value, expected_id: u64) -> bool {
    match msg.get("id") {
        Some(Value::Number(n)) => n.as_u64() == Some(expected_id),
        Some(Value::String(s)) => s == &expected_id.to_string(),
        _ => false,
    }
}

fn check_elicitation_request(msg: &Value) -> Result<()> {
    if msg.get("method").and_then(Value::as_str) == Some("elicitation/create") {
        let message = msg
            .get("params")
            .and_then(|p| p.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("server requested interactive form elicitation");
        return Err(TaskTwineError::ElicitationRequired(message.to_string()));
    }
    Ok(())
}

fn extract_rpc_result(msg: &Value) -> Result<&Value> {
    check_elicitation_request(msg)?;

    if let Some(err_obj) = msg.get("error") {
        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error");
        let data = err_obj.get("data");

        if is_elicitation_text(message) || data.is_some_and(value_has_elicitation_hint) {
            return Err(TaskTwineError::ElicitationRequired(format!(
                "{message} (code {code})"
            )));
        }

        return Err(TaskTwineError::Provider {
            provider: PROVIDER_LABEL.to_string(),
            message: format!("JSON-RPC error {code}: {message}"),
        });
    }

    msg.get("result").ok_or_else(|| TaskTwineError::Provider {
        provider: PROVIDER_LABEL.to_string(),
        message: "JSON-RPC response missing 'result' and 'error'".to_string(),
    })
}

fn extract_tool_payload(tool_name: &str, result: &Value) -> Result<Value> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let text = collect_content_text(result);
        let structured_elicitation = result
            .get("structuredContent")
            .is_some_and(value_has_elicitation_hint);
        if is_elicitation_text(&text) || structured_elicitation {
            let msg = if text.is_empty() {
                format!("MCP tool '{tool_name}' requires interactive confirmation")
            } else {
                text
            };
            return Err(TaskTwineError::ElicitationRequired(msg));
        }
        return Err(TaskTwineError::Provider {
            provider: PROVIDER_LABEL.to_string(),
            message: format!("MCP tool '{tool_name}' failed: {text}"),
        });
    }

    if let Some(structured) = result.get("structuredContent")
        && !structured.is_null()
    {
        return Ok(structured.clone());
    }

    let Some(items) = result.get("content").and_then(Value::as_array) else {
        return Ok(Value::Null);
    };

    let text = items
        .iter()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("text"))
        .or_else(|| items.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str);

    let Some(text) = text else {
        return Ok(Value::Null);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Value::Null);
    }

    match serde_json::from_str::<Value>(trimmed) {
        Ok(parsed) => Ok(parsed),
        Err(_) => Ok(Value::String(trimmed.to_string())),
    }
}

fn collect_content_text(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                parts.push(text.trim().to_string());
            }
        }
    }
    if parts.is_empty()
        && let Some(structured) = result.get("structuredContent")
        && !structured.is_null()
    {
        parts.push(structured.to_string());
    }
    parts.join("\n")
}

const MAX_HTTP_ERROR_DETAIL_CHARS: usize = 300;

fn is_daily_quota_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "daily free requests",
        "requests per day",
        "daily limit",
        "daily quota",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn extract_http_error_detail(body: &str, access_token: &str) -> Option<String> {
    let raw = if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(err) = val.get("error") {
            let status = err
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (status, message) {
                (Some(st), Some(msg)) => format!("{st}: {msg}"),
                (None, Some(msg)) => msg.to_string(),
                (Some(st), None) => st.to_string(),
                (None, None) => return None,
            }
        } else if let Some(items) = val
            .get("result")
            .and_then(|r| r.get("content"))
            .and_then(Value::as_array)
        {
            let parts: Vec<&str> = items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                body.split_whitespace().collect::<Vec<_>>().join(" ")
            } else {
                parts.join("; ")
            }
        } else {
            body.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    } else {
        body.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let redacted = if access_token.is_empty() {
        raw
    } else {
        raw.replace(access_token, "[REDACTED]")
    };
    let trimmed = redacted.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = normalized
        .chars()
        .take(MAX_HTTP_ERROR_DETAIL_CHARS)
        .collect();
    Some(truncated)
}

fn is_elicitation_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "elicitation",
        "elicit",
        "user confirmation",
        "form confirmation",
        "form input",
        "interactive form",
        "submit a form",
        "requires confirmation",
        "requires user input",
        "requestedschema",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn value_has_elicitation_hint(value: &Value) -> bool {
    match value {
        Value::String(s) => is_elicitation_text(s),
        Value::Object(map) => {
            if map.contains_key("requestedSchema") {
                return true;
            }
            for key in ["type", "kind", "reason", "action", "method"] {
                if let Some(Value::String(s)) = map.get(key) {
                    let lower = s.to_ascii_lowercase();
                    if lower == "form" || lower.contains("elicitation") {
                        return true;
                    }
                }
            }
            map.values().any(value_has_elicitation_hint)
        }
        Value::Array(items) => items.iter().any(value_has_elicitation_hint),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elicitation_detection_avoids_format_false_positives() {
        assert!(!is_elicitation_text("invalid date format"));
        assert!(!is_elicitation_text("malformed JSON argument"));
        assert!(is_elicitation_text(
            "Requires user confirmation before delete"
        ));
        assert!(is_elicitation_text("elicitation/create requested"));
        assert!(is_elicitation_text("Please submit a form to continue"));
        assert!(value_has_elicitation_hint(&json!({ "type": "form" })));
        assert!(value_has_elicitation_hint(
            &json!({ "requestedSchema": {} })
        ));
        assert!(!value_has_elicitation_hint(
            &json!({ "type": "invalid_argument" })
        ));
    }
}
