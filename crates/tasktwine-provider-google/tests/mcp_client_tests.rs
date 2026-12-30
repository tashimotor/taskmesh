//! Integration tests for `McpClient`, `TokenManager`, and `GoogleTasksMcpProvider`
//! using an in-process mock HTTP server.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde_json::{Value, json};
use tasktwine_core::auth::{MemoryTokenStore, OAuthClientCredentials, OAuthToken, TokenStore};
use tasktwine_core::config::EffectiveGoogleAccount;
use tasktwine_core::error::TaskTwineError;
use tasktwine_core::model::{
    CanonicalTask, DailySchedule, DayOfWeek, MonthlyDayOfWeek, MonthlySchedule, RecurrenceRule,
    TaskSchedule, WeeklySchedule, YearlySchedule,
};
use tasktwine_core::provider::{FetchScope, ProviderKind, TaskProvider};
use tasktwine_provider_google::mcp::{MCP_PROTOCOL_VERSION, McpClient, McpClientBuilder};
use tasktwine_provider_google::oauth::{
    DEFAULT_OAUTH_SCOPE, OAuthCallbackServer, OAuthEndpoints, TokenManager,
    resolve_client_credentials,
};
use tasktwine_provider_google::provider::{
    GoogleTasksMcpProvider, recurrence_from_mcp, recurrence_to_mcp,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn json_body(&self) -> Value {
        serde_json::from_str(&self.body).expect("request body must be valid JSON")
    }
}

#[derive(Debug, Clone)]
struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.to_string(),
        }
    }

    fn sse(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "text/event-stream".to_string())],
            body: body.into(),
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: vec![],
            body: String::new(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

struct MockServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockServer {
    fn spawn<F>(handler: F) -> Self
    where
        F: Fn(RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let std_listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock server port");
        std_listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = std_listener.local_addr().expect("local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let req_store = Arc::clone(&requests);
        let handler = Arc::new(handler);

        let handle = tokio::spawn(async move {
            let listener = TcpListener::from_std(std_listener).expect("tokio listener");
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let req_store = Arc::clone(&req_store);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Some(req) = read_http_request(&mut stream).await {
                        req_store.lock().unwrap().push(req.clone());
                        let resp = handler(req);
                        write_http_response(&mut stream, resp).await;
                    }
                });
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            requests,
            handle,
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let value = val.trim().to_string();
            if key == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.insert(key, value);
        }
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[body_start..body_start + content_length]).to_string();

    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn write_http_response(stream: &mut TcpStream, resp: MockResponse) {
    let reason = match resp.status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut out = format!("HTTP/1.1 {} {reason}\r\n", resp.status);
    for (name, value) in &resp.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if resp.status != 204 {
        out.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    }
    out.push_str("Connection: close\r\n\r\n");
    out.push_str(&resp.body);
    let _ = stream.write_all(out.as_bytes()).await;
    let _ = stream.flush().await;
}

fn sample_creds(tag: &str) -> OAuthClientCredentials {
    OAuthClientCredentials {
        client_id: format!("client-{tag}"),
        client_secret: format!("secret-{tag}"),
        auth_uri: None,
        token_uri: None,
        redirect_uris: vec![],
    }
}

fn sample_token(access: &str, refresh: Option<&str>, expires_in_secs: i64) -> OAuthToken {
    OAuthToken {
        access_token: access.to_string(),
        refresh_token: refresh.map(str::to_string),
        token_type: Some("Bearer".to_string()),
        scope: Some(DEFAULT_OAUTH_SCOPE.to_string()),
        expires_at: Some(Utc::now() + chrono::Duration::seconds(expires_in_secs)),
    }
}

fn make_token_manager(
    account: &str,
    store: Arc<dyn TokenStore>,
    token_url: String,
    creds: OAuthClientCredentials,
) -> Arc<TokenManager> {
    Arc::new(TokenManager::with_endpoints(
        account,
        store,
        creds,
        reqwest::Client::new(),
        OAuthEndpoints::new("http://127.0.0.1/unused-auth", token_url),
    ))
}

fn make_mcp_client(endpoint: String, token_manager: Arc<TokenManager>) -> McpClient {
    McpClientBuilder::new(endpoint, token_manager)
        .max_retries(3)
        .retry_base_delay(Duration::from_millis(5))
        .build()
        .expect("build McpClient")
}

fn init_response(id: Value, session_id: &str, protocol_version: &str) -> MockResponse {
    MockResponse::json(
        200,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": protocol_version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mock-google-tasks", "version": "1.0" }
            }
        }),
    )
    .with_header("mCp-SeSsIoN-iD", session_id)
}

fn sample_canonical(title: &str) -> CanonicalTask {
    CanonicalTask {
        id: "canon-1".to_string(),
        group_id: "default".to_string(),
        title: title.to_string(),
        notes: Some("Buy milk and bread".to_string()),
        completed: false,
        completed_at: None,
        schedule: TaskSchedule::Timed {
            date: NaiveDate::from_ymd_opt(2026, 12, 26).unwrap(),
            time: NaiveTime::from_hms_opt(14, 30, 0).unwrap(),
            timezone: "America/New_York".to_string(),
        },
        deadline_date: NaiveDate::from_ymd_opt(2026, 12, 30),
        recurrence: None,
        starred: true,
        priority: None,
        parent_id: Some("parent-local-should-not-be-sent".to_string()),
        position: None,
        modified_at: None,
        deleted_at: None,
    }
}

#[tokio::test]
async fn handshake_forwards_mixed_case_session_id_and_protocol_version() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let server = MockServer::spawn(|req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                assert_eq!(body["params"]["protocolVersion"], MCP_PROTOCOL_VERSION);
                assert_eq!(body["params"]["clientInfo"]["name"], "tasktwine");
                assert_eq!(
                    req.header("accept"),
                    Some("application/json, text/event-stream")
                );
                assert_eq!(req.header("authorization"), Some("Bearer tok-1"));
                init_response(body["id"].clone(), "sess-mixed-42", "2025-03-26")
            }
            Some("notifications/initialized") => {
                assert!(body.get("id").is_none());
                assert_eq!(req.header("mcp-session-id"), Some("sess-mixed-42"));
                assert_eq!(req.header("mcp-protocol-version"), Some("2025-03-26"));
                MockResponse::empty(202)
            }
            Some("tools/call") => {
                assert_eq!(req.header("mcp-session-id"), Some("sess-mixed-42"));
                assert_eq!(req.header("mcp-protocol-version"), Some("2025-03-26"));
                MockResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {
                            "structuredContent": {
                                "taskLists": [
                                    { "id": "~default", "title": "My Tasks", "lastModified": "2026-12-25T10:00:00Z" }
                                ],
                                "hasMoreItems": false
                            }
                        }
                    }),
                )
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let client = make_mcp_client(server.url("/mcp/v1"), tm);
    let provider = GoogleTasksMcpProvider::new("default", client).unwrap();

    let lists = provider.list_containers().await.unwrap();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].id, "~default");
    assert!(lists[0].is_default);
    assert_eq!(lists[0].title, "My Tasks");
    let recorded = server.requests();
    assert_eq!(recorded.len(), 3);
    assert!(recorded.iter().all(|r| r.method == "POST"));
}

#[tokio::test]
async fn sse_response_handles_comments_multiline_data_and_non_matching_ids() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-sse", Some("ref-1"), 3600))
        .unwrap();

    let server = MockServer::spawn(|req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                let id = body["id"].clone();
                let sse_init = format!(
                    ": keepalive\n\nevent: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\ndata: \"result\":{{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{{}}}}}}\n\n"
                );
                MockResponse::sse(200, sse_init).with_header("Mcp-Session-Id", "sess-sse-1")
            }
            Some("notifications/initialized") => MockResponse::empty(204),
            Some("tools/call") => {
                let id = body["id"].clone();
                let tool_json = json!({
                    "taskLists": [
                        { "id": "list-a", "title": "Inbox" }
                    ],
                    "hasMoreItems": false
                })
                .to_string();
                let escaped = serde_json::to_string(&tool_json).unwrap();
                let sse_body = format!(
                    ": ping\n\n\
                     data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"progress\":1}}}}\n\n\
                     data: {{\"jsonrpc\":\"2.0\",\"id\":9999,\"result\":{{\"ignored\":true}}}}\n\n\
                     event: message\n\
                     data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\n\
                     data:   \"content\":[{{\"type\":\"text\",\"text\":{escaped}}}]\n\
                     data: }}}}\n\n"
                );
                MockResponse::sse(200, sse_body)
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let provider =
        GoogleTasksMcpProvider::new("default", make_mcp_client(server.url("/mcp/v1"), tm)).unwrap();
    let lists = provider.list_containers().await.unwrap();
    assert_eq!(lists.len(), 1);
    assert_eq!(lists[0].id, "list-a");
    assert!(!lists[0].is_default);
}

#[tokio::test]
async fn http_401_triggers_single_token_refresh_preserving_refresh_token() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token(
            "default",
            &sample_token("expired-access", Some("keep-my-refresh"), 3600),
        )
        .unwrap();

    let calls = Arc::new(Mutex::new(0usize));
    let calls_ref = Arc::clone(&calls);

    let server = MockServer::spawn(move |req| {
        if req.path == "/token" {
            assert!(req.body.contains("grant_type=refresh_token"));
            assert!(req.body.contains("refresh_token=keep-my-refresh"));
            // Omit refresh_token in response to verify preservation.
            return MockResponse::json(
                200,
                json!({
                    "access_token": "fresh-access",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                }),
            );
        }

        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-401", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                let mut count = calls_ref.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    assert_eq!(req.header("authorization"), Some("Bearer expired-access"));
                    MockResponse::empty(401)
                } else {
                    assert_eq!(req.header("authorization"), Some("Bearer fresh-access"));
                    MockResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "structuredContent": { "taskLists": [], "hasMoreItems": false }
                            }
                        }),
                    )
                }
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        Arc::clone(&store) as Arc<dyn TokenStore>,
        server.url("/token"),
        sample_creds("default"),
    );
    let client = make_mcp_client(server.url("/mcp/v1"), tm);
    let result = client
        .call_tool("list_task_lists", json!({ "pageSize": 100 }))
        .await
        .unwrap();
    assert_eq!(result["taskLists"], json!([]));

    let saved = store.load_token("default").unwrap().unwrap();
    assert_eq!(saved.access_token, "fresh-access");
    assert_eq!(saved.refresh_token.as_deref(), Some("keep-my-refresh"));
    let token_hits = server
        .requests()
        .iter()
        .filter(|r| r.path == "/token")
        .count();
    assert_eq!(token_hits, 1);
}

#[tokio::test]
async fn http_404_reinitializes_session_once_and_retries() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let init_count = Arc::new(Mutex::new(0usize));
    let init_ref = Arc::clone(&init_count);

    let server = MockServer::spawn(move |req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => {
                let mut n = init_ref.lock().unwrap();
                *n += 1;
                let sid = format!("sess-gen-{}", *n);
                init_response(body["id"].clone(), &sid, "2025-03-26")
            }
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                if req.header("mcp-session-id") == Some("sess-gen-1") {
                    MockResponse::empty(404)
                } else {
                    assert_eq!(req.header("mcp-session-id"), Some("sess-gen-2"));
                    MockResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "structuredContent": { "taskLists": [], "hasMoreItems": false }
                            }
                        }),
                    )
                }
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let client = make_mcp_client(server.url("/mcp/v1"), tm);
    let res = client
        .call_tool("list_task_lists", json!({ "pageSize": 100 }))
        .await
        .unwrap();
    assert_eq!(res["taskLists"], json!([]));
    assert_eq!(*init_count.lock().unwrap(), 2);
}

#[tokio::test]
async fn retries_with_backoff_on_429_and_5xx() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let statuses = Arc::new(Mutex::new(VecDeque::from([429u16, 503u16, 500u16, 200u16])));
    let statuses_ref = Arc::clone(&statuses);

    let server = MockServer::spawn(move |req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-retry", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                let status = statuses_ref.lock().unwrap().pop_front().unwrap_or(200);
                match status {
                    429 => MockResponse::empty(429).with_header("Retry-After", "0"),
                    500 | 503 => MockResponse::empty(status),
                    _ => MockResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "structuredContent": { "taskLists": [], "hasMoreItems": false }
                            }
                        }),
                    ),
                }
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let client = make_mcp_client(server.url("/mcp/v1"), tm);
    let res = client
        .call_tool("list_task_lists", json!({ "pageSize": 100 }))
        .await
        .unwrap();
    assert_eq!(res["taskLists"], json!([]));

    let tool_hits = server
        .requests()
        .iter()
        .filter(|r| r.json_body().get("method").and_then(Value::as_str) == Some("tools/call"))
        .count();
    assert_eq!(tool_hits, 4);
}

#[tokio::test]
async fn list_tasks_paginates_full_and_incremental_with_dedup_and_time_filter() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let server = MockServer::spawn(|req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-page", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                assert_eq!(body["params"]["name"], "list_tasks");
                let args = &body["params"]["arguments"];
                assert_eq!(args["pageSize"], 100);
                let filter = &args["filter"];
                let state = filter["state"].as_str().unwrap();
                let page_token = args.get("pageToken").and_then(Value::as_str);

                let payload = match (state, page_token) {
                    ("ALL", None) => {
                        assert_eq!(filter["taskListId"], "~default");
                        assert_eq!(filter["includeDeleted"], false);
                        json!({
                            "tasks": [
                                { "id": "t1", "taskListId": "~default", "title": "One", "state": "UNCOMPLETED" }
                            ],
                            "nextPageToken": "p2"
                        })
                    }
                    ("ALL", Some("p2")) => json!({
                        "tasks": [
                            { "id": "t2", "taskListId": "~default", "title": "Two", "state": "COMPLETED", "completedTime": "2026-12-24T12:00:00Z" }
                        ]
                    }),
                    ("UNCOMPLETED", None) => json!({
                        "tasks": [
                            { "id": "t1", "taskListId": "~default", "title": "Open", "state": "UNCOMPLETED" }
                        ],
                        "nextPageToken": "u2"
                    }),
                    ("UNCOMPLETED", Some("u2")) => json!({
                        "tasks": [
                            { "id": "dup", "taskListId": "~default", "title": "Shared", "state": "UNCOMPLETED" }
                        ]
                    }),
                    ("COMPLETED", None) => {
                        let tf = &filter["timeFilter"];
                        assert_eq!(tf["property"], "COMPLETED_TIME");
                        assert_eq!(tf["startDate"], "2026-12-19");
                        assert_eq!(tf["timeZone"], "UTC");
                        let end_date = tf["endDate"].as_str().unwrap();
                        let expected_end = (Utc::now().date_naive() + chrono::Duration::days(1))
                            .format("%Y-%m-%d")
                            .to_string();
                        assert_eq!(end_date, expected_end);
                        json!({
                            "tasks": [
                                { "id": "dup", "taskListId": "~default", "title": "Shared completed", "state": "COMPLETED" },
                                { "id": "c1", "taskListId": "~default", "title": "Done", "state": "COMPLETED" }
                            ]
                        })
                    }
                    other => panic!("unexpected list_tasks call: {other:?}"),
                };

                MockResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": { "structuredContent": payload }
                    }),
                )
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let provider =
        GoogleTasksMcpProvider::new("default", make_mcp_client(server.url("/mcp/v1"), tm)).unwrap();

    let full = provider
        .fetch_tasks("~default", FetchScope::Full)
        .await
        .unwrap();
    let full_ids: Vec<_> = full.iter().map(|t| t.remote_id.as_str()).collect();
    assert_eq!(full_ids, vec!["t1", "t2"]);
    assert!(full[1].completed);

    let completed_since = DateTime::parse_from_rfc3339("2026-12-20T08:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let inc = provider
        .fetch_tasks("~default", FetchScope::Incremental { completed_since })
        .await
        .unwrap();
    let inc_ids: Vec<_> = inc.iter().map(|t| t.remote_id.as_str()).collect();
    assert_eq!(inc_ids, vec!["t1", "dup", "c1"]);
    // Duplicate overwritten by later COMPLETED result.
    assert!(inc[1].completed);
    assert_eq!(inc[1].title, "Shared completed");
}

#[tokio::test]
async fn create_update_complete_uncomplete_delete_payload_contracts() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let recorded_calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let calls_ref = Arc::clone(&recorded_calls);

    let server = MockServer::spawn(move |req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-crud", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                let name = body["params"]["name"].as_str().unwrap().to_string();
                let args = body["params"]["arguments"].clone();
                calls_ref.lock().unwrap().push((name.clone(), args.clone()));

                let result_payload = match name.as_str() {
                    "create_task" => {
                        assert!(args.get("parentTaskId").is_none());
                        assert!(args.get("deadlineDate").is_none());
                        json!({
                            "id": "created-1",
                            "taskListId": "~default",
                            "title": args["title"],
                            "state": "UNCOMPLETED",
                            "starred": true
                        })
                    }
                    "update_task" => {
                        assert_eq!(args["updateSeries"], false);
                        assert!(args.get("deadlineDate").is_none());
                        json!({
                            "id": args["taskId"],
                            "taskListId": "~default",
                            "title": args["title"],
                            "state": "UNCOMPLETED"
                        })
                    }
                    "complete_task" => {
                        assert_eq!(args, json!({ "taskId": "created-1" }));
                        json!({
                            "id": "created-1",
                            "taskListId": "~default",
                            "title": "Updated",
                            "state": "COMPLETED"
                        })
                    }
                    "uncomplete_task" => {
                        assert_eq!(args, json!({ "taskId": "created-1" }));
                        json!({
                            "id": "created-1",
                            "taskListId": "~default",
                            "title": "Updated",
                            "state": "UNCOMPLETED"
                        })
                    }
                    "delete_task" => {
                        assert_eq!(
                            args,
                            json!({ "taskId": "created-1", "deleteSeries": false })
                        );
                        json!({ "deleted": true })
                    }
                    other => panic!("unexpected tool: {other}"),
                };

                MockResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": { "structuredContent": result_payload }
                    }),
                )
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let provider =
        GoogleTasksMcpProvider::new("default", make_mcp_client(server.url("/mcp/v1"), tm)).unwrap();

    let caps = provider.capabilities();
    assert!(caps.due_time);
    assert!(caps.recurrence_read);
    assert!(caps.recurrence_write);
    assert!(caps.subtasks_read);
    assert!(!caps.subtasks_write);
    assert!(caps.delete);
    assert!(caps.reopen);
    assert!(caps.starred);
    assert!(!caps.priority);
    assert!(caps.completed_history);
    assert!(!caps.change_events);

    let mut task = sample_canonical("Recurring task");
    task.recurrence = Some(RecurrenceRule {
        interval: Some(2),
        weekly_schedule: Some(WeeklySchedule {
            days_of_week: vec![DayOfWeek::Monday, DayOfWeek::Friday],
        }),
        ..Default::default()
    });

    let created = provider
        .create_task("~default", &task, Some("ignored-parent"), false)
        .await
        .unwrap();
    assert_eq!(created.remote_id, "created-1");

    task.title = "Updated".to_string();
    let updated = provider
        .update_task("~default", "created-1", &task, None, false)
        .await
        .unwrap();
    assert_eq!(updated.title, "Updated");

    let completed = provider
        .set_completed("~default", "created-1", true)
        .await
        .unwrap();
    assert!(completed.completed);

    let reopened = provider
        .set_completed("~default", "created-1", false)
        .await
        .unwrap();
    assert!(!reopened.completed);

    provider.delete_task("~default", "created-1").await.unwrap();

    let recorded = recorded_calls.lock().unwrap();
    assert_eq!(recorded.len(), 5);
    assert_eq!(recorded[0].1["scheduledDate"], "2026-12-26");
    assert_eq!(recorded[0].1["scheduledTime"], "14:30:00");
    assert_eq!(recorded[0].1["timeZone"], "America/New_York");
    assert_eq!(
        recorded[0].1["recurrenceRule"],
        json!({ "interval": 2, "weeklySchedule": { "daysOfWeek": ["MONDAY", "FRIDAY"] } })
    );
    assert_eq!(recorded[1].1["updateSeries"], false);
}

#[tokio::test]
async fn v1self_endpoint_disables_delete_capability() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();
    let tm = make_token_manager(
        "default",
        store,
        "http://127.0.0.1/token".to_string(),
        sample_creds("default"),
    );
    let provider = GoogleTasksMcpProvider::new(
        "default",
        make_mcp_client("http://127.0.0.1/mcp/v1self".to_string(), tm),
    )
    .unwrap();

    assert!(!provider.capabilities().delete);
    let err = provider.delete_task("~default", "t1").await.unwrap_err();
    assert!(matches!(err, TaskTwineError::Provider { .. }));
}

#[tokio::test]
async fn maps_elicitation_errors_and_sse_requests_to_elicitation_required() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let mode = Arc::new(Mutex::new(0usize));
    let mode_ref = Arc::clone(&mode);

    let server = MockServer::spawn(move |req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-elicit", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                let mut m = mode_ref.lock().unwrap();
                *m += 1;
                match *m {
                    // Tool isError with elicitation text.
                    1 => MockResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "isError": true,
                                "content": [{ "type": "text", "text": "Task deletion requires user confirmation via elicitation form" }]
                            }
                        }),
                    ),
                    // JSON-RPC error object with elicitation data.
                    2 => MockResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "error": {
                                "code": -32001,
                                "message": "Additional input required",
                                "data": { "type": "elicitation" }
                            }
                        }),
                    ),
                    // SSE elicitation/create request.
                    _ => MockResponse::sse(
                        200,
                        "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"elicitation/create\",\"params\":{\"message\":\"Please confirm delete\"}}\n\n",
                    ),
                }
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let client = make_mcp_client(server.url("/mcp/v1"), tm);

    for _ in 0..3 {
        let err = client
            .call_tool(
                "delete_task",
                json!({ "taskId": "x", "deleteSeries": false }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, TaskTwineError::ElicitationRequired(_)),
            "expected ElicitationRequired, got {err:?}"
        );
    }
}

#[tokio::test]
async fn multi_account_provider_uses_account_token_and_falls_back_to_default_credentials() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_client_credentials("default", &sample_creds("shared-default"))
        .unwrap();
    store
        .save_token(
            "default",
            &sample_token("personal-tok", Some("p-ref"), 3600),
        )
        .unwrap();
    store
        .save_token("work", &sample_token("work-tok", Some("w-ref"), 3600))
        .unwrap();

    let effective = EffectiveGoogleAccount {
        account: "work".to_string(),
        endpoint: "http://127.0.0.1/mcp/v1".to_string(),
        client_secret_path: None,
    };
    let resolved =
        resolve_client_credentials("work", store.as_ref(), &effective, |_| None).unwrap();
    assert_eq!(resolved.client_id, "client-shared-default");

    let server = MockServer::spawn(|req| {
        assert_eq!(req.header("authorization"), Some("Bearer work-tok"));
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-work", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => MockResponse::json(
                200,
                json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": {
                        "structuredContent": { "taskLists": [], "hasMoreItems": false }
                    }
                }),
            ),
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "work",
        Arc::clone(&store) as Arc<dyn TokenStore>,
        server.url("/token"),
        resolved,
    );
    let provider =
        GoogleTasksMcpProvider::new("work", make_mcp_client(server.url("/mcp/v1"), tm)).unwrap();
    assert_eq!(provider.id(), "google:work");
    assert_eq!(provider.kind(), ProviderKind::Google);
    assert!(provider.list_containers().await.unwrap().is_empty());
}

#[tokio::test]
async fn get_task_handles_not_found_and_deleted_flag() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let server = MockServer::spawn(|req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-get", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                let task_id = body["params"]["arguments"]["taskId"].as_str().unwrap();
                match task_id {
                    "missing" => MockResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "isError": true,
                                "content": [{ "type": "text", "text": "Task not found" }]
                            }
                        }),
                    ),
                    "deleted-one" => MockResponse::json(
                        200,
                        json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "structuredContent": {
                                    "id": "deleted-one",
                                    "taskListId": "~default",
                                    "title": "Removed",
                                    "deleted": true,
                                    "lastModified": "2026-12-25T12:00:00Z"
                                }
                            }
                        }),
                    ),
                    other => panic!("unexpected taskId: {other}"),
                }
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let provider =
        GoogleTasksMcpProvider::new("default", make_mcp_client(server.url("/mcp/v1"), tm)).unwrap();

    assert!(
        provider
            .get_task("~default", "missing")
            .await
            .unwrap()
            .is_none()
    );
    let deleted = provider
        .get_task("~default", "deleted-one")
        .await
        .unwrap()
        .expect("deleted task returned");
    assert!(deleted.deleted);
    assert!(deleted.modified_at.is_some());
}

#[tokio::test]
async fn callback_server_validates_state_and_returns_code() {
    let server = OAuthCallbackServer::bind().await.unwrap();
    let redirect = url::Url::parse(server.redirect_uri()).unwrap();
    let port = redirect.port().unwrap();

    let wait_handle = tokio::spawn(async move {
        server
            .wait_for_code("expected-state-123", Duration::from_secs(5))
            .await
    });

    let mut favicon = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    favicon
        .write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await
        .unwrap();
    let mut fav_buf = [0u8; 256];
    let _ = favicon.read(&mut fav_buf).await.unwrap();

    let mut cb = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    cb.write_all(
        b"GET /callback?code=auth-code-xyz&state=expected-state-123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await
    .unwrap();
    let mut cb_buf = [0u8; 1024];
    let n = cb.read(&mut cb_buf).await.unwrap();
    let resp = String::from_utf8_lossy(&cb_buf[..n]);
    assert!(resp.starts_with("HTTP/1.1 200"));

    let code = wait_handle.await.unwrap().unwrap();
    assert_eq!(code, "auth-code-xyz");

    // Mismatched state is rejected.
    let server_bad = OAuthCallbackServer::bind().await.unwrap();
    let port_bad = url::Url::parse(server_bad.redirect_uri())
        .unwrap()
        .port()
        .unwrap();
    let wait_bad = tokio::spawn(async move {
        server_bad
            .wait_for_code("expected-state-123", Duration::from_secs(5))
            .await
    });
    let mut bad = TcpStream::connect(("127.0.0.1", port_bad)).await.unwrap();
    bad.write_all(
        b"GET /callback?code=secret-code&state=wrong-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await
    .unwrap();
    let err = wait_bad.await.unwrap().unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains("secret-code"));
    assert!(!msg.contains("wrong-state"));
}

#[test]
fn recurrence_rule_maps_all_variants_to_and_from_mcp() {
    let cases = [
        RecurrenceRule {
            daily_schedule: Some(DailySchedule {}),
            count_limit: Some(5),
            ..Default::default()
        },
        RecurrenceRule {
            interval: Some(2),
            end_date: NaiveDate::from_ymd_opt(2027, 3, 15),
            weekly_schedule: Some(WeeklySchedule {
                days_of_week: vec![DayOfWeek::Tuesday, DayOfWeek::Thursday],
            }),
            ..Default::default()
        },
        RecurrenceRule {
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: Some(15),
                monthly_day_of_week: None,
            }),
            ..Default::default()
        },
        RecurrenceRule {
            monthly_schedule: Some(MonthlySchedule {
                day_of_month: None,
                monthly_day_of_week: Some(MonthlyDayOfWeek {
                    week_of_month: -1,
                    day_of_week: DayOfWeek::Friday,
                }),
            }),
            ..Default::default()
        },
        RecurrenceRule {
            interval: Some(1),
            yearly_schedule: Some(YearlySchedule {}),
            ..Default::default()
        },
    ];

    for rule in cases {
        let encoded = recurrence_to_mcp(&rule).unwrap();
        let decoded = recurrence_from_mcp(&encoded).unwrap();
        assert_eq!(decoded, rule);
    }
}

#[tokio::test]
async fn authorize_interactive_completes_pkce_exchange_and_persists_token() {
    let store = Arc::new(MemoryTokenStore::new());
    let server = MockServer::spawn(|req| {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/token");
        let params: HashMap<String, String> = url::form_urlencoded::parse(req.body.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(
            params.get("grant_type").map(String::as_str),
            Some("authorization_code")
        );
        assert_eq!(params.get("code").map(String::as_str), Some("pkce-code-77"));
        let verifier = params.get("code_verifier").expect("code_verifier present");
        let expected = tasktwine_provider_google::oauth::PkceChallenge::from_verifier(verifier);
        assert_eq!(expected.verifier.len(), 43);

        MockResponse::json(
            200,
            json!({
                "access_token": "issued-access",
                "refresh_token": "issued-refresh",
                "token_type": "Bearer",
                "scope": DEFAULT_OAUTH_SCOPE,
                "expires_in": 3600
            }),
        )
    });

    let tm = make_token_manager(
        "work",
        Arc::clone(&store) as Arc<dyn TokenStore>,
        server.url("/token"),
        sample_creds("work"),
    );

    let token = tm
        .authorize_interactive(
            |auth_url| {
                let parsed = url::Url::parse(auth_url).expect("valid auth URL");
                let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
                assert_eq!(
                    params.get("code_challenge_method").map(String::as_str),
                    Some("S256")
                );
                let redirect = url::Url::parse(params.get("redirect_uri").unwrap()).unwrap();
                let port = redirect.port().unwrap();
                let state = params.get("state").unwrap().clone();
                tokio::spawn(async move {
                    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                    let req = format!(
                        "GET /callback?code=pkce-code-77&state={state} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
                    );
                    stream.write_all(req.as_bytes()).await.unwrap();
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                });
                Ok(())
            },
            DEFAULT_OAUTH_SCOPE,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(token.access_token, "issued-access");
    assert_eq!(token.refresh_token.as_deref(), Some("issued-refresh"));
    let saved = store.load_token("work").unwrap().unwrap();
    assert_eq!(saved.access_token, "issued-access");
}

#[tokio::test]
async fn http_429_surfaces_sanitized_json_error_detail_and_redacts_token() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token(
            "default",
            &sample_token("secret-tok-xyz", Some("ref-1"), 3600),
        )
        .unwrap();

    let server = MockServer::spawn(move |_req| {
        MockResponse::json(
            429,
            json!({
                "error": {
                    "code": 429,
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "Quota exceeded for quota metric 'Requests' (token secret-tok-xyz)"
                }
            }),
        )
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let client = McpClientBuilder::new(server.url("/mcp/v1"), tm)
        .max_retries(0)
        .retry_base_delay(Duration::from_millis(1))
        .build()
        .unwrap();

    let err = client.initialize().await.unwrap_err();
    match err {
        TaskTwineError::Http { status, message } => {
            assert_eq!(status, Some(429));
            assert!(
                message.contains("Quota exceeded"),
                "missing error detail in: {message}"
            );
            assert!(
                message.contains("RESOURCE_EXHAUSTED"),
                "missing error status in: {message}"
            );
            assert!(
                !message.contains("secret-tok-xyz"),
                "access token leaked in: {message}"
            );
        }
        other => panic!("expected Http 429 error, got {other:?}"),
    }
}

#[tokio::test]
async fn http_429_daily_quota_jsonrpc_fails_fast_without_retrying_and_extracts_clean_text() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let hits = Arc::new(Mutex::new(0usize));
    let hits_ref = Arc::clone(&hits);
    let server = MockServer::spawn(move |_req| {
        *hits_ref.lock().unwrap() += 1;
        MockResponse::json(
            429,
            json!({
                "id": 2,
                "jsonrpc": "2.0",
                "result": {
                    "content": [{
                        "text": "Quota exceeded for quota metric 'Daily Free Requests' and limit 'Requests per day' of service 'tasksmcp.googleapis.com' for consumer 'project_number:123'.",
                        "type": "text"
                    }],
                    "isError": true
                }
            }),
        )
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let client = McpClientBuilder::new(server.url("/mcp/v1"), tm)
        .max_retries(3)
        .retry_base_delay(Duration::from_millis(1))
        .build()
        .unwrap();

    let err = client.initialize().await.unwrap_err();
    assert_eq!(*hits.lock().unwrap(), 1, "daily quota 429 must not retry");
    match err {
        TaskTwineError::Http { status, message } => {
            assert_eq!(status, Some(429));
            assert!(
                message.contains("Quota exceeded for quota metric 'Daily Free Requests'"),
                "missing clean detail in: {message}"
            );
            assert!(
                !message.contains("jsonrpc"),
                "raw JSON-RPC wrapper leaked into: {message}"
            );
        }
        other => panic!("expected Http 429 error, got {other:?}"),
    }
}

#[tokio::test]
async fn ensure_container_skips_list_call_for_default_and_caches_named_lists() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let list_calls = Arc::new(Mutex::new(0usize));
    let list_calls_ref = Arc::clone(&list_calls);
    let server = MockServer::spawn(move |req| {
        let body = req.json_body();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-cache", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                assert_eq!(body["params"]["name"], "list_task_lists");
                *list_calls_ref.lock().unwrap() += 1;
                MockResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": {
                            "structuredContent": {
                                "taskLists": [
                                    { "id": "list-work", "title": "Work" }
                                ],
                                "hasMoreItems": false
                            }
                        }
                    }),
                )
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let provider =
        GoogleTasksMcpProvider::new("default", make_mcp_client(server.url("/mcp/v1"), tm)).unwrap();

    let def = provider.ensure_container("~default").await.unwrap();
    assert_eq!(def.id, "~default");
    assert!(def.is_default);
    assert_eq!(*list_calls.lock().unwrap(), 0);

    let first = provider.ensure_container("Work").await.unwrap();
    assert_eq!(first.id, "list-work");
    assert_eq!(*list_calls.lock().unwrap(), 1);

    let second = provider.ensure_container("Work").await.unwrap();
    assert_eq!(second.id, "list-work");
    assert_eq!(*list_calls.lock().unwrap(), 1);

    let missing = provider.ensure_container("Missing").await.unwrap_err();
    assert!(matches!(missing, TaskTwineError::NotFound(_)));
    assert_eq!(*list_calls.lock().unwrap(), 2);
}

#[tokio::test]
async fn update_task_with_prev_recurrence_handles_all_transitions_and_create_guards() {
    let store = Arc::new(MemoryTokenStore::new());
    store
        .save_token("default", &sample_token("tok-1", Some("ref-1"), 3600))
        .unwrap();

    let recorded_calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let calls_ref = Arc::clone(&recorded_calls);
    let next_created = Arc::new(Mutex::new(1u32));
    let next_ref = Arc::clone(&next_created);

    let server = MockServer::spawn(move |req| {
        let body: Value = serde_json::from_str(&req.body).unwrap();
        match body.get("method").and_then(Value::as_str) {
            Some("initialize") => init_response(body["id"].clone(), "sess-rec", "2025-03-26"),
            Some("notifications/initialized") => MockResponse::empty(202),
            Some("tools/call") => {
                let name = body["params"]["name"].as_str().unwrap().to_string();
                let args = body["params"]["arguments"].clone();
                calls_ref.lock().unwrap().push((name.clone(), args.clone()));

                let result_payload = match name.as_str() {
                    "create_task" => {
                        let mut n = next_ref.lock().unwrap();
                        let id = format!("created-{n}");
                        *n += 1;
                        json!({
                            "id": id,
                            "taskListId": "~default",
                            "title": args["title"],
                            "state": "UNCOMPLETED",
                            "recurrenceRule": args.get("recurrenceRule").cloned().unwrap_or(Value::Null),
                        })
                    }
                    "update_task" => {
                        json!({
                            "id": args["taskId"],
                            "taskListId": "~default",
                            "title": args["title"],
                            "state": "UNCOMPLETED",
                            "recurrenceRule": args.get("recurrenceRule").cloned().unwrap_or(Value::Null),
                        })
                    }
                    "delete_task" => json!({ "deleted": true }),
                    other => panic!("unexpected tool: {other}"),
                };

                MockResponse::json(
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "result": { "structuredContent": result_payload }
                    }),
                )
            }
            other => panic!("unexpected method: {other:?}"),
        }
    });

    let tm = make_token_manager(
        "default",
        store.clone(),
        server.url("/token"),
        sample_creds("default"),
    );
    let provider =
        GoogleTasksMcpProvider::new("default", make_mcp_client(server.url("/mcp/v1"), tm)).unwrap();

    let daily = RecurrenceRule {
        interval: Some(1),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };
    let daily_end = RecurrenceRule {
        interval: Some(1),
        end_date: NaiveDate::from_ymd_opt(2027, 1, 11),
        daily_schedule: Some(DailySchedule {}),
        ..Default::default()
    };

    // 1. None -> None preserves deadlineDate and sets updateSeries: false.
    let mut plain = sample_canonical("Plain");
    plain.deadline_date = NaiveDate::from_ymd_opt(2027, 1, 5);
    let r1 = provider
        .update_task_with_prev_recurrence("~default", "t-plain", &plain, None, None, false)
        .await
        .unwrap();
    assert_eq!(r1.remote_id, "t-plain");

    // 2. Some(R1) -> Some(R1) updates single occurrence without recurrenceRule or deadlineDate.
    let mut same = sample_canonical("Same series");
    same.recurrence = Some(daily.clone());
    same.deadline_date = NaiveDate::from_ymd_opt(2027, 1, 5);
    let r2 = provider
        .update_task_with_prev_recurrence(
            "~default",
            "t-same",
            &same,
            Some(&RecurrenceRule {
                interval: None,
                daily_schedule: Some(DailySchedule {}),
                ..Default::default()
            }),
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r2.remote_id, "t-same");

    // 3. Some(R1) -> Some(R2) updates series with updateSeries: true and new recurrenceRule.
    let mut changed = sample_canonical("Changed series");
    changed.recurrence = Some(daily_end.clone());
    changed.deadline_date = NaiveDate::from_ymd_opt(2027, 1, 5);
    let r3 = provider
        .update_task_with_prev_recurrence(
            "~default",
            "t-changed",
            &changed,
            Some(&daily),
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r3.remote_id, "t-changed");

    // 4. None -> Some(R) creates recurring task and deletes old single task (deleteSeries: false).
    let r4 = provider
        .update_task_with_prev_recurrence("~default", "t-old-plain", &changed, None, None, false)
        .await
        .unwrap();
    assert_eq!(r4.remote_id, "created-1");

    // 5. Some(R) -> None creates plain task and deletes old series (deleteSeries: true).
    let r5 = provider
        .update_task_with_prev_recurrence(
            "~default",
            "t-old-rec",
            &plain,
            Some(&daily_end),
            None,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r5.remote_id, "created-2");

    // 6. create_task omits recurrenceRule for completed or unscheduled tasks.
    let mut completed_rec = changed.clone();
    completed_rec.completed = true;
    provider
        .create_task("~default", &completed_rec, None, true)
        .await
        .unwrap();

    let mut unsched_rec = changed.clone();
    unsched_rec.schedule = TaskSchedule::Unscheduled;
    provider
        .create_task("~default", &unsched_rec, None, false)
        .await
        .unwrap();

    {
        let recorded = recorded_calls.lock().unwrap();
        assert_eq!(recorded.len(), 9);

        assert_eq!(recorded[0].0, "update_task");
        assert_eq!(recorded[0].1["updateSeries"], false);
        assert_eq!(recorded[0].1["deadlineDate"], "2027-01-05");
        assert!(recorded[0].1.get("recurrenceRule").is_none());

        assert_eq!(recorded[1].0, "update_task");
        assert_eq!(recorded[1].1["updateSeries"], false);
        assert!(recorded[1].1.get("recurrenceRule").is_none());
        assert!(recorded[1].1.get("deadlineDate").is_none());

        assert_eq!(recorded[2].0, "update_task");
        assert_eq!(recorded[2].1["updateSeries"], true);
        assert_eq!(
            recorded[2].1["recurrenceRule"],
            json!({ "interval": 1, "endDate": "2027-01-11", "dailySchedule": {} })
        );
        assert!(recorded[2].1.get("deadlineDate").is_none());

        assert_eq!(recorded[3].0, "create_task");
        assert_eq!(
            recorded[3].1["recurrenceRule"],
            json!({ "interval": 1, "endDate": "2027-01-11", "dailySchedule": {} })
        );
        assert_eq!(recorded[4].0, "delete_task");
        assert_eq!(
            recorded[4].1,
            json!({ "taskId": "t-old-plain", "deleteSeries": false })
        );

        assert_eq!(recorded[5].0, "create_task");
        assert!(recorded[5].1.get("recurrenceRule").is_none());
        assert_eq!(recorded[5].1["deadlineDate"], "2027-01-05");
        assert_eq!(recorded[6].0, "delete_task");
        assert_eq!(
            recorded[6].1,
            json!({ "taskId": "t-old-rec", "deleteSeries": true })
        );

        assert_eq!(recorded[7].0, "create_task");
        assert!(recorded[7].1.get("recurrenceRule").is_none());
        assert!(recorded[7].1.get("deadlineDate").is_none());

        assert_eq!(recorded[8].0, "create_task");
        assert!(recorded[8].1.get("recurrenceRule").is_none());
        assert!(recorded[8].1.get("deadlineDate").is_none());
    }

    // 7. /mcp/v1self rejects mode conversions without issuing create_task.
    let v1self_tm = make_token_manager(
        "default",
        store,
        server.url("/token"),
        sample_creds("default"),
    );
    let v1self = GoogleTasksMcpProvider::new(
        "default",
        make_mcp_client(server.url("/mcp/v1self"), v1self_tm),
    )
    .unwrap();
    let err_to_rec = v1self
        .update_task_with_prev_recurrence("~default", "t-1", &changed, None, None, false)
        .await
        .unwrap_err();
    assert!(matches!(err_to_rec, TaskTwineError::Provider { .. }));
    let err_to_plain = v1self
        .update_task_with_prev_recurrence("~default", "t-2", &plain, Some(&daily_end), None, false)
        .await
        .unwrap_err();
    assert!(matches!(err_to_plain, TaskTwineError::Provider { .. }));
    assert_eq!(recorded_calls.lock().unwrap().len(), 9);
}
