//! Google Tasks MCP provider and OAuth 2.0 PKCE client for TaskTwine.

pub mod mcp;
pub mod oauth;
pub mod provider;

pub use mcp::{
    DEFAULT_MAX_RETRIES, DEFAULT_REQUEST_TIMEOUT, DEFAULT_RETRY_BASE_DELAY, MCP_PROTOCOL_VERSION,
    McpClient, McpClientBuilder,
};
pub use oauth::{
    DEFAULT_AUTH_URL, DEFAULT_OAUTH_SCOPE, DEFAULT_TOKEN_URL, OAuthCallbackServer, OAuthEndpoints,
    PkceChallenge, TOKEN_REFRESH_MARGIN_SECS, TokenManager, build_authorization_url,
    generate_state, load_client_secret_file, parse_client_secret_json, resolve_client_credentials,
};
pub use provider::{
    GoogleTasksMcpProvider, is_v1self_endpoint, recurrence_from_mcp, recurrence_to_mcp,
};
