#![allow(missing_docs)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use common::{Auth, TestApp, spawn_router};
use omni_core::{Event, OmniEvent};
use omni_plugin::sign_payload;
use omni_storage::{
    MediaServerKind, NewMediaServer, NewNotificationChannel, NewWebhook, NotificationKind,
    UserPatch,
};
use serde_json::{Value, json};

const ALICE_PASSWORD: &str = "alice-password-123";
const BOB_PASSWORD: &str = "bob-password-123";

async fn create_user(app: &TestApp, admin_token: &str, name: &str, password: &str) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(admin_token),
            Some(&json!({"name": name, "password": password})),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("user id")
}

#[derive(Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Capture {
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl Capture {
    fn new() -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

async fn capture_handler(
    State(capture): State<Capture>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    capture
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(CapturedRequest {
            method: method.to_string(),
            path: uri.path().to_owned(),
            headers,
            body: body.to_vec(),
        });
    StatusCode::OK
}

async fn spawn_capture() -> (String, Capture) {
    let capture = Capture::new();
    let router = Router::new()
        .fallback(capture_handler)
        .with_state(capture.clone());
    let addr = spawn_router(router).await;
    (format!("http://{addr}"), capture)
}

#[derive(Clone)]
struct JsonMock {
    paths: Arc<Mutex<Vec<String>>>,
    response: Value,
}

async fn json_mock_handler(State(mock): State<JsonMock>, uri: Uri) -> axum::Json<Value> {
    mock.paths
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(uri.path().to_owned());
    axum::Json(mock.response.clone())
}

async fn spawn_json_mock(response: Value) -> (String, Arc<Mutex<Vec<String>>>) {
    let paths = Arc::new(Mutex::new(Vec::new()));
    let mock = JsonMock {
        paths: Arc::clone(&paths),
        response,
    };
    let router = Router::new().fallback(json_mock_handler).with_state(mock);
    let addr = spawn_router(router).await;
    (format!("http://{addr}"), paths)
}

async fn mcp_request(app: &TestApp, auth: Auth<'_>, body: Value) -> common::HttpResponse {
    app.request(Method::POST, "/api/v1/mcp", auth, Some(&body))
        .await
}

fn write_wav(path: &Path) {
    let sample_rate: u32 = 8_000;
    let samples: u32 = 800;
    let data_len = samples * 2;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2_u16.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    bytes.resize(44 + data_len as usize, 0);
    std::fs::write(path, bytes).expect("write wav");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_protocol_keys_permissions_audit_and_body_limit() {
    let app = TestApp::new("p6-mcp").await;
    let (admin, _api_key) = app.bootstrap_admin("p6mcp").await;
    let alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;

    let created = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "admin-ro"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created_json = created.json();
    let raw_key = created_json["raw_key"]
        .as_str()
        .expect("raw key returned once")
        .to_owned();
    assert!(raw_key.starts_with("omcp_"));
    assert!(created_json.get("key_hash").is_none());
    assert_eq!(created_json["scopes"].as_array().expect("scopes").len(), 6);
    let admin_key_id = created_json["id"].as_i64().expect("key id");

    let listed = app
        .request(
            Method::GET,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    let listed_text = listed.text();
    assert!(!listed_text.contains(&raw_key));
    assert!(!listed_text.contains("raw_key"));
    assert!(!listed_text.contains("key_hash"));
    let listed_json = listed.json();
    assert_eq!(listed_json.as_array().expect("keys array").len(), 1);

    let mut mcp_requests = 0_u64;

    let missing = mcp_request(
        &app,
        Auth::None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(missing.status, StatusCode::UNAUTHORIZED);
    assert_eq!(missing.json()["error"]["code"], -32001);

    let wrong_scheme = app
        .request(
            Method::POST,
            "/api/v1/mcp",
            Auth::ApiKey(&raw_key),
            Some(&json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})),
        )
        .await;
    mcp_requests += 1;
    assert_eq!(wrong_scheme.status, StatusCode::UNAUTHORIZED);

    let query_key = app
        .request(
            Method::POST,
            &format!("/api/v1/mcp?key={raw_key}"),
            Auth::Bearer(&raw_key),
            Some(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"})),
        )
        .await;
    mcp_requests += 1;
    assert_eq!(query_key.status, StatusCode::UNAUTHORIZED);
    assert!(
        query_key
            .text()
            .contains("query string authentication is not allowed")
    );

    let mut invalid_json_request =
        app.build_request(Method::POST, "/api/v1/mcp", Auth::Bearer(&raw_key), None);
    *invalid_json_request.body_mut() = Body::from("{not-json");
    let invalid_json = app.execute(invalid_json_request).await;
    mcp_requests += 1;
    assert_eq!(invalid_json.status, StatusCode::OK);
    assert_eq!(invalid_json.json()["error"]["code"], -32700);

    let initialized = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test-client", "version": "1.0"}
            }
        }),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(initialized.status, StatusCode::OK);
    let init_json = initialized.json();
    assert_eq!(init_json["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init_json["result"]["serverInfo"]["name"], "OmniPilot");
    assert_eq!(
        init_json["result"]["capabilities"]["tools"]["listChanged"],
        false
    );

    let notification_initialized = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(notification_initialized.status, StatusCode::ACCEPTED);
    assert!(notification_initialized.bytes.is_empty());

    let ping = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(ping.status, StatusCode::OK);
    assert_eq!(ping.json()["result"], json!({}));

    let tools = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list"}),
    )
    .await;
    mcp_requests += 1;
    let tools_json = tools.json();
    let tools_array = tools_json["result"]["tools"]
        .as_array()
        .expect("tools array");
    let tool_names: Vec<&str> = tools_array
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"list_transfers"));
    assert!(tool_names.contains(&"list_downloads"));
    assert!(tool_names.contains(&"search_music"));
    assert!(!tool_names.contains(&"submit_download"));
    assert!(!tool_names.contains(&"create_subscription"));
    assert_eq!(tool_names.len(), 7);
    let transfers_schema = tools_array
        .iter()
        .find(|tool| tool["name"] == "list_transfers")
        .expect("list_transfers schema");
    let status_enum: Vec<&str> = transfers_schema["inputSchema"]["properties"]["status"]["enum"]
        .as_array()
        .expect("status enum")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(status_enum.contains(&"skipped"));
    assert!(!status_enum.contains(&"running"));

    let downloads = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {"name": "list_downloads", "arguments": null}
        }),
    )
    .await;
    mcp_requests += 1;
    let downloads_json = downloads.json();
    assert_eq!(downloads_json["result"]["isError"], false);
    let downloads_text = downloads_json["result"]["content"][0]["text"]
        .as_str()
        .expect("tool text");
    let downloads_payload: Value = serde_json::from_str(downloads_text).expect("tool payload");
    assert_eq!(downloads_payload["total"], 0);

    let transfers = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "list_transfers", "arguments": {}}
        }),
    )
    .await;
    mcp_requests += 1;
    let transfers_json = transfers.json();
    assert_eq!(transfers_json["result"]["isError"], false);
    let transfers_text = transfers_json["result"]["content"][0]["text"]
        .as_str()
        .expect("transfer tool text");
    let transfers_payload: Value = serde_json::from_str(transfers_text).expect("transfer payload");
    assert_eq!(transfers_payload["total"], 0);

    let bad_status = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {"name": "list_transfers", "arguments": {"status": "running"}}
        }),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(bad_status.json()["error"]["code"], -32602);

    let unknown_tool = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {"name": "no_such_tool", "arguments": {}}
        }),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(unknown_tool.json()["error"]["code"], -32601);

    let forbidden = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {"name": "submit_download", "arguments": {}}
        }),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(forbidden.status, StatusCode::OK);
    assert_eq!(forbidden.json()["error"]["code"], -32003);

    let unknown_method = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({"jsonrpc": "2.0", "id": 11, "method": "resources/list"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(unknown_method.json()["error"]["code"], -32601);

    let unknown_notification = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({"jsonrpc": "2.0", "method": "notifications/unknown"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(unknown_notification.status, StatusCode::ACCEPTED);

    let big_body = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":12,\"method\":\"ping\",\"params\":{{\"padding\":\"{}\"}}}}",
        "a".repeat(300_000)
    );
    let mut big_request =
        app.build_request(Method::POST, "/api/v1/mcp", Auth::Bearer(&raw_key), None);
    *big_request.body_mut() = Body::from(big_body);
    let too_large = app.execute(big_request).await;
    assert_eq!(too_large.status, StatusCode::PAYLOAD_TOO_LARGE);
    mcp_requests += 1;

    // 非超管：即使授予 transfers:read 也不能列出/调用转移工具。
    let alice_key_response = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&alice.access_token),
            Some(&json!({
                "name": "alice-key",
                "scopes": ["downloads:read", "transfers:read"]
            })),
        )
        .await;
    assert_eq!(alice_key_response.status, StatusCode::CREATED);
    let alice_key = alice_key_response.json()["raw_key"]
        .as_str()
        .expect("alice raw key")
        .to_owned();
    let alice_key_id = alice_key_response.json()["id"]
        .as_i64()
        .expect("alice key id");
    let alice_keys = app
        .request(
            Method::GET,
            "/api/v1/mcp/keys",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(alice_keys.json().as_array().expect("keys").len(), 1);
    let all_keys = app
        .request(
            Method::GET,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(all_keys.json().as_array().expect("keys").len(), 2);

    let alice_tools = mcp_request(
        &app,
        Auth::Bearer(&alice_key),
        json!({"jsonrpc": "2.0", "id": 20, "method": "tools/list"}),
    )
    .await;
    mcp_requests += 1;
    let alice_tools_json = alice_tools.json();
    let alice_tool_names: Vec<&str> = alice_tools_json["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(alice_tool_names, vec!["list_downloads"]);

    let alice_transfers = mcp_request(
        &app,
        Auth::Bearer(&alice_key),
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {"name": "list_transfers", "arguments": {}}
        }),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(alice_transfers.json()["error"]["code"], -32003);

    let alice_downloads = mcp_request(
        &app,
        Auth::Bearer(&alice_key),
        json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {"name": "list_downloads", "arguments": {}}
        }),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(alice_downloads.json()["result"]["isError"], false);

    let alice_audit = app
        .request(
            Method::GET,
            "/api/v1/mcp/audit?page=1&page_size=100",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(alice_audit.status, StatusCode::OK);
    let alice_audit_json = alice_audit.json();
    assert_eq!(alice_audit_json["total"], 3);
    assert!(
        alice_audit_json["items"]
            .as_array()
            .expect("audit items")
            .iter()
            .all(|item| item["user_id"] == alice_id)
    );

    let delete_admin_key = app
        .request(
            Method::DELETE,
            &format!("/api/v1/mcp/keys/{admin_key_id}"),
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(delete_admin_key.status, StatusCode::NOT_FOUND);
    let admin_key_still = app
        .request(
            Method::GET,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(admin_key_still.json().as_array().expect("keys").len(), 2);

    // 所属用户实时停用 -> Key 立即失效。
    app.state
        .users
        .update(
            alice_id,
            &UserPatch {
                is_active: Some(false),
                ..UserPatch::default()
            },
        )
        .await
        .expect("deactivate alice");
    let inactive_owner = mcp_request(
        &app,
        Auth::Bearer(&alice_key),
        json!({"jsonrpc": "2.0", "id": 23, "method": "ping"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(inactive_owner.status, StatusCode::UNAUTHORIZED);
    assert!(inactive_owner.text().contains("key owner is inactive"));

    // 过期 Key -> 401。
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0) as i64;
    let expiring = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "expiring", "expires_at": now + 1})),
        )
        .await;
    assert_eq!(expiring.status, StatusCode::CREATED, "{}", expiring.text());
    let expiring_key = expiring.json()["raw_key"]
        .as_str()
        .expect("expiring raw key")
        .to_owned();
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let expired = mcp_request(
        &app,
        Auth::Bearer(&expiring_key),
        json!({"jsonrpc": "2.0", "id": 24, "method": "ping"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(expired.status, StatusCode::UNAUTHORIZED);
    assert!(expired.text().contains("expired"));

    // 禁用 Key -> 401。
    let inactive_key_response = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "inactive-key"})),
        )
        .await;
    assert_eq!(inactive_key_response.status, StatusCode::CREATED);
    let inactive_key = inactive_key_response.json()["raw_key"]
        .as_str()
        .expect("inactive raw key")
        .to_owned();
    let inactive_key_id = inactive_key_response.json()["id"]
        .as_i64()
        .expect("inactive key id");
    sqlx::query("UPDATE mcp_api_keys SET is_active = 0 WHERE id = ?")
        .bind(inactive_key_id)
        .execute(app.state.db.pool())
        .await
        .expect("disable key");
    let disabled = mcp_request(
        &app,
        Auth::Bearer(&inactive_key),
        json!({"jsonrpc": "2.0", "id": 25, "method": "ping"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(disabled.status, StatusCode::UNAUTHORIZED);
    assert!(disabled.text().contains("inactive"));

    // 参数校验。
    let empty_scopes = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "empty", "scopes": []})),
        )
        .await;
    assert_eq!(empty_scopes.status, StatusCode::UNPROCESSABLE_ENTITY);
    let bad_scope = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "bad", "scopes": ["root:all"]})),
        )
        .await;
    assert_eq!(bad_scope.status, StatusCode::UNPROCESSABLE_ENTITY);
    let bad_days = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "bad-days", "expires_in_days": 0})),
        )
        .await;
    assert_eq!(bad_days.status, StatusCode::UNPROCESSABLE_ENTITY);
    let both_expiry = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "both",
                "expires_in_days": 1,
                "expires_at": now + 1000
            })),
        )
        .await;
    assert_eq!(both_expiry.status, StatusCode::UNPROCESSABLE_ENTITY);

    let audit = app
        .request(
            Method::GET,
            "/api/v1/mcp/audit?page=1&page_size=200",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(audit.status, StatusCode::OK);
    let audit_text = audit.text();
    assert!(!audit_text.contains(&raw_key));
    assert!(!audit_text.contains(&alice_key));
    assert!(!audit_text.contains(&expiring_key));
    assert!(!audit_text.contains("arguments"));
    let audit_json: Value = serde_json::from_str(&audit_text).expect("audit json");
    assert_eq!(audit_json["total"], mcp_requests);
    let items = audit_json["items"].as_array().expect("audit items");
    assert!(items.iter().any(|item| item["status"] == "ok"));
    assert!(items.iter().any(|item| item["status"] == "denied"));
    assert!(items.iter().any(|item| item["status"] == "error"));
    assert!(
        items
            .iter()
            .any(|item| item["error_code"] == "query_not_allowed")
    );
    assert!(items
        .iter()
        .any(|item| item["error_code"] == "forbidden"
            && item["tool_name"] == "submit_download"));
    assert!(items.iter().any(|item| item["error_code"] == "parse_error"));
    assert!(
        items
            .iter()
            .any(|item| item["error_code"] == "invalid_params")
    );

    let keys_after = app
        .request(
            Method::GET,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    let keys_json = keys_after.json();
    let admin_record = keys_json
        .as_array()
        .expect("keys")
        .iter()
        .find(|key| key["id"] == admin_key_id)
        .expect("admin key");
    assert!(admin_record["last_used_at"].is_i64());

    // 删除 Key 后立即失效。
    let delete_own = app
        .request(
            Method::DELETE,
            &format!("/api/v1/mcp/keys/{alice_key_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete_own.status, StatusCode::NO_CONTENT);
    let deleted_key_ping = mcp_request(
        &app,
        Auth::Bearer(&alice_key),
        json!({"jsonrpc": "2.0", "id": 26, "method": "ping"}),
    )
    .await;
    mcp_requests += 1;
    assert_eq!(deleted_key_ping.status, StatusCode::UNAUTHORIZED);

    let final_audit = app
        .request(
            Method::GET,
            "/api/v1/mcp/audit?page=1&page_size=200",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(final_audit.json()["total"], mcp_requests);
    assert!(
        final_audit.json()["items"]
            .as_array()
            .expect("audit items")
            .iter()
            .any(|item| item["error_code"] == "payload_too_large"),
        "413 must be audited"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn modules_notifications_webhooks_api_redaction_and_ssrf() {
    let app = TestApp::new("p6-modules").await;
    let (admin, _api_key) = app.bootstrap_admin("p6mod").await;
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;
    let (mock_base, capture) = spawn_capture().await;

    let modules = app
        .request(
            Method::GET,
            "/api/v1/modules?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(modules.status, StatusCode::OK);
    let modules_json = modules.json();
    assert_eq!(modules_json["total"], 5);
    let module_items = modules_json["items"].as_array().expect("modules");
    assert!(module_items.iter().all(|module| module["enabled"] == false));
    assert!(module_items.iter().all(|module| module["config"].is_null()));

    let patch = app
        .request(
            Method::PATCH,
            "/api/v1/modules/site_checkin",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "config": {"path": "/checkin", "method": "POST", "body": "secret-body"},
                "interval_secs": 1
            })),
        )
        .await;
    assert_eq!(patch.status, StatusCode::OK, "{}", patch.text());
    let patch_text = patch.text();
    assert!(!patch_text.contains("secret-body"));
    let patch_json: Value = serde_json::from_str(&patch_text).expect("module view");
    assert_eq!(patch_json["config"]["body"], "[REDACTED]");
    assert_eq!(patch_json["has_secret"], true);
    assert_eq!(patch_json["interval_secs"], 300);
    assert!(
        patch_json["config_keys"]
            .as_array()
            .expect("config keys")
            .iter()
            .any(|key| key == "body")
    );

    let get_module = app
        .request(
            Method::GET,
            "/api/v1/modules/site_checkin",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(get_module.status, StatusCode::OK);
    assert!(!get_module.text().contains("secret-body"));

    let run_module = app
        .request(
            Method::POST,
            "/api/v1/modules/notifications/run",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(run_module.status, StatusCode::OK, "{}", run_module.text());
    let run_json = run_module.json();
    assert_eq!(run_json["status"], "ok");
    assert_eq!(run_json["module"]["last_status"], "ok");
    assert!(run_json["module"]["last_run_at"].is_i64());

    for (method, path, body) in [
        (Method::GET, "/api/v1/modules", None),
        (
            Method::PATCH,
            "/api/v1/modules/site_checkin",
            Some(json!({"enabled": true})),
        ),
        (Method::POST, "/api/v1/modules/notifications/run", None),
    ] {
        let denied = app
            .request(
                method,
                path,
                Auth::Bearer(&alice.access_token),
                body.as_ref(),
            )
            .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{path}");
    }
    let unknown_get = app
        .request(
            Method::GET,
            "/api/v1/modules/not_a_module",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(unknown_get.status, StatusCode::NOT_FOUND);
    let unknown_run = app
        .request(
            Method::POST,
            "/api/v1/modules/not_a_module/run",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(unknown_run.status, StatusCode::NOT_FOUND);

    // 通知渠道 API：配置加密落盘、输出脱敏、SSRF 校验。
    let loopback_notification = app
        .request(
            Method::POST,
            "/api/v1/notifications",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "loopback",
                "kind": "telegram",
                "config": {
                    "bot_token": "local-secret",
                    "chat_id": "42",
                    "base_url": mock_base
                }
            })),
        )
        .await;
    assert_eq!(
        loopback_notification.status,
        StatusCode::CREATED,
        "{}",
        loopback_notification.text()
    );
    let loopback_notification_text = loopback_notification.text();
    assert!(!loopback_notification_text.contains("local-secret"));
    let loopback_notification_id = loopback_notification.json()["id"]
        .as_i64()
        .expect("loopback notification id");
    let loopback_notification_test = app
        .request(
            Method::POST,
            &format!("/api/v1/notifications/{loopback_notification_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(loopback_notification_test.status, StatusCode::OK);
    assert_eq!(loopback_notification_test.json()["ok"], false);
    assert!(!loopback_notification_test.text().contains("local-secret"));
    assert!(
        !capture
            .requests()
            .iter()
            .any(|request| request.path.contains("local-secret"))
    );
    let delete_loopback_notification = app
        .request(
            Method::DELETE,
            &format!("/api/v1/notifications/{loopback_notification_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete_loopback_notification.status, StatusCode::NO_CONTENT);

    let invalid_url_notification = app
        .request(
            Method::POST,
            "/api/v1/notifications",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "invalid-url",
                "kind": "telegram",
                "config": {
                    "bot_token": "invalid-url-secret",
                    "chat_id": "42",
                    "base_url": "ftp://example.com"
                }
            })),
        )
        .await;
    assert_eq!(
        invalid_url_notification.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let created_notification = app
        .request(
            Method::POST,
            "/api/v1/notifications",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "telegram",
                "kind": "telegram",
                "config": {"bot_token": "tg-secret", "chat_id": "42"},
                "events": ["transfer_completed"]
            })),
        )
        .await;
    assert_eq!(
        created_notification.status,
        StatusCode::CREATED,
        "{}",
        created_notification.text()
    );
    let created_text = created_notification.text();
    assert!(!created_text.contains("tg-secret"));
    let created_json: Value = serde_json::from_str(&created_text).expect("notification view");
    assert_eq!(created_json["config"]["bot_token"], "[REDACTED]");
    assert_eq!(created_json["has_secret"], true);
    assert_eq!(created_json["events"][0], "transfer_completed");
    let notification_id = created_json["id"].as_i64().expect("notification id");

    let listed_notifications = app
        .request(
            Method::GET,
            "/api/v1/notifications?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(listed_notifications.status, StatusCode::OK);
    assert_eq!(listed_notifications.json()["total"], 1);
    assert!(!listed_notifications.text().contains("tg-secret"));

    let patched_notification = app
        .request(
            Method::PATCH,
            &format!("/api/v1/notifications/{notification_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "telegram-2", "enabled": false})),
        )
        .await;
    assert_eq!(patched_notification.status, StatusCode::OK);
    assert_eq!(patched_notification.json()["name"], "telegram-2");
    assert_eq!(patched_notification.json()["enabled"], false);
    assert_eq!(
        patched_notification.json()["config"]["bot_token"],
        "[REDACTED]"
    );

    let invalid_notification = app
        .request(
            Method::PATCH,
            &format!("/api/v1/notifications/{notification_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"config": {"bot_token": "", "chat_id": "42"}})),
        )
        .await;
    assert_eq!(
        invalid_notification.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let deleted_notification = app
        .request(
            Method::DELETE,
            &format!("/api/v1/notifications/{notification_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted_notification.status, StatusCode::NO_CONTENT);
    let missing_notification = app
        .request(
            Method::GET,
            &format!("/api/v1/notifications/{notification_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing_notification.status, StatusCode::NOT_FOUND);

    // 直接写入本地环回通知渠道（绕过 API 的 SSRF 校验），测试通知出口。
    let local_notification = app
        .state
        .notifications
        .create(&NewNotificationChannel {
            name: "local-telegram".to_owned(),
            kind: NotificationKind::Telegram,
            config: json!({
                "bot_token": "local-secret",
                "chat_id": "42",
                "base_url": mock_base
            }),
            events: Vec::new(),
            enabled: true,
        })
        .await
        .expect("create local notification");
    app.state
        .plugin_context
        .set_allow_private_network_for_tests(true);
    let test_notification = app
        .request(
            Method::POST,
            &format!("/api/v1/notifications/{}/test", local_notification.id),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(test_notification.status, StatusCode::OK);
    let test_text = test_notification.text();
    assert!(!test_text.contains("local-secret"));
    assert_eq!(test_notification.json()["ok"], true);
    let captured = capture.requests();
    assert!(
        captured
            .iter()
            .any(|request| request.path == "/botlocal-secret/sendMessage")
    );
    app.state
        .plugin_context
        .set_allow_private_network_for_tests(false);

    // Webhook API：SSRF 校验、URL/密钥脱敏、secret 显式清空。
    let loopback_webhook = app
        .request(
            Method::POST,
            "/api/v1/webhooks",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "loopback", "url": format!("{mock_base}/hook")})),
        )
        .await;
    assert_eq!(
        loopback_webhook.status,
        StatusCode::CREATED,
        "{}",
        loopback_webhook.text()
    );
    let loopback_webhook_id = loopback_webhook.json()["id"]
        .as_i64()
        .expect("loopback webhook id");
    let loopback_webhook_test = app
        .request(
            Method::POST,
            &format!("/api/v1/webhooks/{loopback_webhook_id}/test"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(loopback_webhook_test.status, StatusCode::OK);
    let loopback_webhook_test_json = loopback_webhook_test.json();
    assert_eq!(loopback_webhook_test_json["ok"], false);
    assert_eq!(loopback_webhook_test_json["attempts"], 3);
    assert!(
        !capture
            .requests()
            .iter()
            .any(|request| request.path == "/hook")
    );
    let delete_loopback_webhook = app
        .request(
            Method::DELETE,
            &format!("/api/v1/webhooks/{loopback_webhook_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(delete_loopback_webhook.status, StatusCode::NO_CONTENT);

    let created_webhook = app
        .request(
            Method::POST,
            "/api/v1/webhooks",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "example",
                "url": "https://example.com/hook?token=url-secret",
                "secret": "wh-secret",
                "events": ["transfer_completed"],
                "enabled": false
            })),
        )
        .await;
    assert_eq!(
        created_webhook.status,
        StatusCode::CREATED,
        "{}",
        created_webhook.text()
    );
    let webhook_text = created_webhook.text();
    assert!(!webhook_text.contains("url-secret"));
    assert!(!webhook_text.contains("wh-secret"));
    let webhook_json: Value = serde_json::from_str(&webhook_text).expect("webhook view");
    assert_eq!(webhook_json["has_secret"], true);
    assert!(
        webhook_json["url"]
            .as_str()
            .expect("url")
            .contains("token=")
    );
    let webhook_id = webhook_json["id"].as_i64().expect("webhook id");

    let listed_webhooks = app
        .request(
            Method::GET,
            "/api/v1/webhooks?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(listed_webhooks.status, StatusCode::OK);
    assert_eq!(listed_webhooks.json()["total"], 1);
    assert!(!listed_webhooks.text().contains("url-secret"));
    assert!(!listed_webhooks.text().contains("wh-secret"));

    let clear_secret = app
        .request(
            Method::PATCH,
            &format!("/api/v1/webhooks/{webhook_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"secret": null})),
        )
        .await;
    assert_eq!(clear_secret.status, StatusCode::OK);
    assert_eq!(clear_secret.json()["has_secret"], false);

    let set_secret = app
        .request(
            Method::PATCH,
            &format!("/api/v1/webhooks/{webhook_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"secret": "new-secret"})),
        )
        .await;
    assert_eq!(set_secret.status, StatusCode::OK);
    assert_eq!(set_secret.json()["has_secret"], true);
    assert!(!set_secret.text().contains("new-secret"));

    let patch_loopback = app
        .request(
            Method::PATCH,
            &format!("/api/v1/webhooks/{webhook_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"url": format!("{mock_base}/hook#frag")})),
        )
        .await;
    assert_eq!(patch_loopback.status, StatusCode::UNPROCESSABLE_ENTITY);

    let deleted_webhook = app
        .request(
            Method::DELETE,
            &format!("/api/v1/webhooks/{webhook_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted_webhook.status, StatusCode::NO_CONTENT);

    app.state
        .plugin_context
        .set_allow_private_network_for_tests(true);
    let local_webhook = app
        .state
        .webhooks
        .create(&NewWebhook {
            name: "local-webhook".to_owned(),
            url: format!("{mock_base}/hook"),
            secret: Some("local-wh-secret".to_owned()),
            events: vec!["transfer_completed".to_owned()],
            enabled: false,
            timeout_secs: 5,
        })
        .await
        .expect("create local webhook");
    let test_webhook = app
        .request(
            Method::POST,
            &format!("/api/v1/webhooks/{}/test", local_webhook.id),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(
        test_webhook.status,
        StatusCode::OK,
        "{}",
        test_webhook.text()
    );
    assert_eq!(test_webhook.json()["ok"], true);
    assert_eq!(test_webhook.json()["attempts"], 1);
    assert!(!test_webhook.text().contains("local-wh-secret"));
    let hook_request = capture
        .requests()
        .into_iter()
        .find(|request| request.path == "/hook")
        .expect("webhook request");
    assert_eq!(hook_request.method, "POST");
    let signature = hook_request
        .headers
        .get("x-omnipilot-signature")
        .and_then(|value| value.to_str().ok())
        .expect("signature header");
    assert_eq!(
        signature,
        sign_payload("local-wh-secret", &hook_request.body)
    );
    assert_eq!(
        hook_request
            .headers
            .get("x-omnipilot-event")
            .and_then(|value| value.to_str().ok()),
        Some("test")
    );

    for path in ["/api/v1/notifications", "/api/v1/webhooks"] {
        let denied = app
            .request(Method::GET, path, Auth::Bearer(&alice.access_token), None)
            .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{path}");
    }

    app.state.module_runtime.shutdown().await;
    assert_eq!(app.state.module_runtime.active_task_count().await, 0);
    assert!(app.state.module_runtime.is_shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn music_api_scan_tag_organize_busy_and_validation() {
    let app = TestApp::new("p6-music").await;
    let (admin, _api_key) = app.bootstrap_admin("p6music").await;
    let _alice_id = create_user(&app, &admin.access_token, "alice", ALICE_PASSWORD).await;
    let alice = app.login("alice", ALICE_PASSWORD).await;

    let music_dir = app._dir.path.join("music");
    let target_dir = app._dir.path.join("organized");
    std::fs::create_dir_all(&music_dir).expect("music dir");
    std::fs::create_dir_all(&target_dir).expect("target dir");
    let wav = music_dir.join("sample.wav");
    write_wav(&wav);
    let notes = music_dir.join("notes.txt");
    std::fs::write(&notes, "not audio").expect("notes");

    let denied_scan = app
        .request(
            Method::POST,
            "/api/v1/music/scan",
            Auth::Bearer(&alice.access_token),
            Some(&json!({"path": music_dir.to_string_lossy()})),
        )
        .await;
    assert_eq!(denied_scan.status, StatusCode::FORBIDDEN);

    let scan = app
        .request(
            Method::POST,
            "/api/v1/music/scan",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": music_dir.to_string_lossy()})),
        )
        .await;
    assert_eq!(scan.status, StatusCode::OK, "{}", scan.text());
    let scan_json = scan.json();
    assert_eq!(scan_json["total_files"], 1);
    assert_eq!(scan_json["truncated"], false);
    let canonical_wav = std::fs::canonicalize(&wav).expect("canonical wav");
    assert_eq!(
        scan_json["files"][0]["path"],
        canonical_wav.to_string_lossy().as_ref()
    );

    let bad_max = app
        .request(
            Method::POST,
            "/api/v1/music/scan",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": music_dir.to_string_lossy(), "max_files": 0})),
        )
        .await;
    assert_eq!(bad_max.status, StatusCode::UNPROCESSABLE_ENTITY);

    let traversal = app
        .request(
            Method::POST,
            "/api/v1/music/scan",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": music_dir.join("..").to_string_lossy()})),
        )
        .await;
    assert_eq!(traversal.status, StatusCode::UNPROCESSABLE_ENTITY);

    let tag = app
        .request(
            Method::POST,
            "/api/v1/music/tag",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "path": wav.to_string_lossy(),
                "title": "晴天",
                "artist": "周杰伦",
                "album": "叶惠美",
                "year": 2003
            })),
        )
        .await;
    assert_eq!(tag.status, StatusCode::OK, "{}", tag.text());
    let tag_json = tag.json();
    assert_eq!(tag_json["title"], "晴天");
    assert_eq!(tag_json["artist"], "周杰伦");
    assert_eq!(tag_json["year"], 2003);

    let bad_tag = app
        .request(
            Method::POST,
            "/api/v1/music/tag",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": notes.to_string_lossy(), "title": "x"})),
        )
        .await;
    assert_eq!(bad_tag.status, StatusCode::UNPROCESSABLE_ENTITY);

    let organize = app
        .request(
            Method::POST,
            "/api/v1/music/organize",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "source": wav.to_string_lossy(),
                "target_dir": target_dir.to_string_lossy(),
                "mode": "copy",
                "filename": "晴天.wav"
            })),
        )
        .await;
    assert_eq!(organize.status, StatusCode::OK, "{}", organize.text());
    let target = organize.json()["target"]
        .as_str()
        .expect("target")
        .to_owned();
    assert!(Path::new(&target).exists());
    assert!(wav.exists());

    let overlap = app
        .request(
            Method::POST,
            "/api/v1/music/organize",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "source": wav.to_string_lossy(),
                "target_dir": music_dir.to_string_lossy(),
                "mode": "copy"
            })),
        )
        .await;
    assert_eq!(overlap.status, StatusCode::CONFLICT);

    let bad_extension = app
        .request(
            Method::POST,
            "/api/v1/music/organize",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "source": wav.to_string_lossy(),
                "target_dir": target_dir.to_string_lossy(),
                "mode": "copy",
                "filename": "evil.sh"
            })),
        )
        .await;
    assert_eq!(bad_extension.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 文件 I/O 信号量满载 -> 429 + Retry-After。
    let semaphore = app.state.music.file_io_semaphore();
    let permit_one = semaphore.clone().acquire_owned().await.expect("permit 1");
    let permit_two = semaphore.clone().acquire_owned().await.expect("permit 2");
    let busy = app
        .request(
            Method::POST,
            "/api/v1/music/scan",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": music_dir.to_string_lossy()})),
        )
        .await;
    assert_eq!(
        busy.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        busy.text()
    );
    assert_eq!(
        busy.headers
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    drop(permit_one);
    drop(permit_two);
    let after_busy = app
        .request(
            Method::POST,
            "/api/v1/music/scan",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"path": music_dir.to_string_lossy()})),
        )
        .await;
    assert_eq!(after_busy.status, StatusCode::OK);

    let empty_query = app
        .request(
            Method::GET,
            "/api/v1/music/search?q=",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(empty_query.status, StatusCode::UNPROCESSABLE_ENTITY);
    let bad_kind = app
        .request(
            Method::GET,
            "/api/v1/music/search?q=test&kind=bogus",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(bad_kind.status, StatusCode::UNPROCESSABLE_ENTITY);
    let bad_mbid = app
        .request(
            Method::GET,
            "/api/v1/music/releases/not-a-uuid",
            Auth::Bearer(&alice.access_token),
            None,
        )
        .await;
    assert_eq!(bad_mbid.status, StatusCode::UNPROCESSABLE_ENTITY);

    let missing_auth = app
        .request(Method::GET, "/api/v1/music/search?q=test", Auth::None, None)
        .await;
    assert_eq!(missing_auth.status, StatusCode::UNAUTHORIZED);

    // 保持 bob 用户密码常量被使用，验证多用户测试夹具初始化正常。
    let _bob_id = create_user(&app, &admin.access_token, "bob", BOB_PASSWORD).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_rate_limit_and_expiry_upper_bound_are_enforced() {
    let app = TestApp::new("p6-mcp-limit").await;
    let (admin, _api_key) = app.bootstrap_admin("p6limit").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "limit-key"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let raw_key = created.json()["raw_key"]
        .as_str()
        .expect("raw key")
        .to_owned();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0) as i64;
    let too_far = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "too-far", "expires_at": now + 3_651 * 86_400})),
        )
        .await;
    assert_eq!(too_far.status, StatusCode::UNPROCESSABLE_ENTITY);

    let control_method = mcp_request(
        &app,
        Auth::Bearer(&raw_key),
        json!({"jsonrpc": "2.0", "id": 1, "method": "bad\u{0000}\nname"}),
    )
    .await;
    assert_eq!(control_method.status, StatusCode::OK);
    let audit = app
        .request(
            Method::GET,
            "/api/v1/mcp/audit?page=1&page_size=50",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    let audit_json = audit.json();
    let items = audit_json["items"].as_array().expect("audit items");
    assert!(items.iter().any(|item| {
        item["method"]
            .as_str()
            .is_some_and(|method| !method.is_empty() && !method.chars().any(char::is_control))
    }));

    let mut rate_limited = false;
    for index in 0..140 {
        let response = mcp_request(
            &app,
            Auth::Bearer(&raw_key),
            json!({"jsonrpc": "2.0", "id": 100 + index, "method": "ping"}),
        )
        .await;
        if response.status == StatusCode::TOO_MANY_REQUESTS {
            rate_limited = true;
            let text = response.text();
            assert!(
                text.contains("rate limit")
                    || text.contains("rate_limited")
                    || text.contains("频繁"),
                "{text}"
            );
            break;
        }
    }
    assert!(rate_limited, "flood must be rejected with 429");
    let audit = app
        .request(
            Method::GET,
            "/api/v1/mcp/audit?page=1&page_size=200",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert!(
        audit.json()["items"]
            .as_array()
            .expect("audit items")
            .iter()
            .any(|item| item["error_code"] == "rate_limited"),
        "rate limit rejection must be audited"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn music_base_url_validation_and_hot_refresh_take_effect_without_restart() {
    let app = TestApp::new("p6-music-hot").await;
    let (admin, _api_key) = app.bootstrap_admin("p6musichot").await;
    let (mb_one, paths_one) = spawn_json_mock(json!({"count": 0, "recordings": []})).await;
    let private_url = format!("{mb_one}/ws/2");
    let rejected = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/music.musicbrainz_base_url",
            Auth::Bearer(&admin.access_token),
            Some(&json!(private_url)),
        )
        .await;
    assert_eq!(rejected.status, StatusCode::UNPROCESSABLE_ENTITY);

    app.state.music.set_allow_private_network_for_tests(true);
    let accepted = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/music.musicbrainz_base_url",
            Auth::Bearer(&admin.access_token),
            Some(&json!(private_url)),
        )
        .await;
    assert_eq!(
        accepted.status,
        StatusCode::NO_CONTENT,
        "{}",
        accepted.text()
    );
    let searched = app
        .request(
            Method::GET,
            "/api/v1/music/search?q=hot-reload",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(searched.status, StatusCode::OK, "{}", searched.text());
    assert!(!paths_one.lock().expect("paths").is_empty());

    let (mb_two, paths_two) = spawn_json_mock(json!({"count": 0, "recordings": []})).await;
    let second_url = format!("{mb_two}/ws/2");
    let accepted = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/music.musicbrainz_base_url",
            Auth::Bearer(&admin.access_token),
            Some(&json!(second_url)),
        )
        .await;
    assert_eq!(
        accepted.status,
        StatusCode::NO_CONTENT,
        "{}",
        accepted.text()
    );
    let searched = app
        .request(
            Method::GET,
            "/api/v1/music/search?q=hot-reload-two",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(searched.status, StatusCode::OK, "{}", searched.text());
    assert!(!paths_two.lock().expect("paths").is_empty());
    let one_count = paths_one.lock().expect("paths").len();

    let invalid = app
        .request(
            Method::PUT,
            "/api/v1/system/settings/music.musicbrainz_base_url",
            Auth::Bearer(&admin.access_token),
            Some(&json!("file:///etc/passwd")),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    let searched = app
        .request(
            Method::GET,
            "/api/v1/music/search?q=hot-reload-three",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(searched.status, StatusCode::OK, "{}", searched.text());
    assert_eq!(paths_one.lock().expect("paths").len(), one_count);
    assert_eq!(paths_two.lock().expect("paths").len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notification_and_webhook_crud_do_not_cancel_pending_media_refresh() {
    let app = TestApp::new("p6-precise-reload").await;
    let (admin, _api_key) = app.bootstrap_admin("p6precise").await;
    let (mock_base, capture) = spawn_capture().await;
    let server = app
        .state
        .media_servers
        .create(&NewMediaServer {
            name: "Debounce Emby".to_owned(),
            kind: MediaServerKind::Emby,
            base_url: mock_base.clone(),
            api_key: Some("ms-secret".to_owned()),
            is_active: true,
            timeout_secs: 5,
        })
        .await
        .expect("media server");
    let enabled = app
        .request(
            Method::PATCH,
            "/api/v1/modules/media_refresh",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "enabled": true,
                "config": {"debounce_ms": 400, "server_ids": [server.id]},
                "interval_secs": 3600
            })),
        )
        .await;
    assert_eq!(enabled.status, StatusCode::OK, "{}", enabled.text());
    tokio::time::sleep(Duration::from_millis(80)).await;

    app.state.events.publish(Event::new(
        OmniEvent::TransferCompleted,
        json!({"transfer_id": 901}),
    ));
    let notification = app
        .request(
            Method::POST,
            "/api/v1/notifications",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "preserve-debounce",
                "kind": "webhook",
                "config": {"url": "https://example.com/hook"}
            })),
        )
        .await;
    assert_eq!(
        notification.status,
        StatusCode::CREATED,
        "{}",
        notification.text()
    );
    assert!(
        wait_until_path(&capture, "/Library/Refresh", 1).await,
        "notification CRUD must not cancel pending media_refresh debounce"
    );

    app.state.events.publish(Event::new(
        OmniEvent::TransferCompleted,
        json!({"transfer_id": 902}),
    ));
    let webhook = app
        .request(
            Method::POST,
            "/api/v1/webhooks",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "preserve-debounce", "url": "https://example.com/hook"})),
        )
        .await;
    assert_eq!(webhook.status, StatusCode::CREATED, "{}", webhook.text());
    assert!(
        wait_until_path(&capture, "/Library/Refresh", 2).await,
        "webhook 0->1 sync must not cancel pending media_refresh debounce"
    );
}

async fn wait_until_path(capture: &Capture, path: &str, count: usize) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let matched = capture
            .requests()
            .iter()
            .filter(|request| request.path == path)
            .count();
        if matched >= count {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}
