//! Phase 6：资源优先级方案 + 搜索统一筛选/排序 + 缓存不变量 + MCP 集成测试。

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::routing::get;
use common::{Auth, TestApp, spawn_router};
use futures_util::StreamExt as _;
use omni_storage::NewPriorityProfile;
use serde_json::{Value, json};
use tower::ServiceExt as _;

const VIEWER_PASSWORD: &str = "ViewerPass123!";

#[derive(Clone, Default)]
struct SiteState {
    hits: Arc<AtomicUsize>,
}

#[allow(clippy::too_many_arguments)]
fn torrent(
    id: u64,
    title: &str,
    description: &str,
    size: u64,
    seeders: u32,
    download_factor: f64,
    upload_factor: f64,
    hit_and_run: bool,
    created_at: &str,
) -> Value {
    json!({
        "attributes": {
            "name": title,
            "description": description,
            "download_link": format!("/dl/{id}.torrent"),
            "details_link": format!("/details/{id}"),
            "size": size,
            "seeders": seeders,
            "leechers": 1,
            "completed": 3,
            "created_at": created_at,
            "downloadvolumefactor": download_factor,
            "uploadvolumefactor": upload_factor,
            "hit_and_run": hit_and_run,
            "category": "movie",
        }
    })
}

const GIB: u64 = 1024 * 1024 * 1024;

fn items() -> Vec<Value> {
    vec![
        // 1: 2160p Remux DV FRDS，免费 2x，8 GiB，50 seeders
        torrent(
            1,
            "Fight Club 1999 2160p Remux DV FRDS",
            "中字",
            8 * GIB,
            50,
            0.0,
            2.0,
            false,
            "2024-05-01 12:00:00",
        ),
        // 2: 1080p WEB-DL HDR FRDS，H&R，4 GiB，20 seeders
        torrent(
            2,
            "Fight Club 1999 1080p WEB-DL HDR FRDS",
            "中字",
            4 * GIB,
            20,
            1.0,
            1.0,
            true,
            "2024-06-01 12:00:00",
        ),
        // 3: 720p HDTV SDR，免费，1 GiB，5 seeders
        torrent(
            3,
            "Fight Club 1999 720p HDTV SDR",
            "英语",
            GIB,
            5,
            0.0,
            1.0,
            false,
            "2024-04-01 12:00:00",
        ),
        // 4: 1080p BluRay HDR10+ FRDS，12 GiB，10 seeders
        torrent(
            4,
            "Fight Club 1999 1080p BluRay HDR10+ FRDS",
            "中字 国语",
            12 * GIB,
            10,
            1.0,
            1.0,
            false,
            "2024-07-01 12:00:00",
        ),
    ]
}

async fn mock_torrents(State(state): State<SiteState>) -> Json<Value> {
    state.hits.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "data": items() }))
}

fn site_router(state: SiteState) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { "<html><body>priority mock</body></html>" }),
        )
        .route("/api/torrents", get(mock_torrents))
        .with_state(state)
}

async fn create_site(
    app: &TestApp,
    session: &common::Session,
    addr: std::net::SocketAddr,
    name: &str,
    domain: &str,
) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/sites",
            Auth::Bearer(&session.access_token),
            Some(&json!({
                "name": name,
                "domain": domain,
                "url": format!("http://{addr}/"),
                "timeout": 5,
                "note": {"schema": "json", "search_path": "/api/torrents?search={keyword}&page={page}"},
            })),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("site id")
}

async fn setup(label: &str) -> (TestApp, common::Session, i64, Arc<AtomicUsize>) {
    let state = SiteState::default();
    let hits = Arc::clone(&state.hits);
    let addr = spawn_router(site_router(state)).await;
    let app = TestApp::new(label).await;
    let (admin, _) = app.bootstrap_admin(label).await;
    let site_id = create_site(&app, &admin, addr, "PrioritySite", "priority.example").await;
    (app, admin, site_id, hits)
}

async fn get_json(app: &TestApp, token: &str, path: &str) -> (StatusCode, Value) {
    let response = app
        .request(Method::GET, path, Auth::Bearer(token), None)
        .await;
    (response.status, response.json())
}

fn titles(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| {
            item["torrent_info"]["title"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

fn parse_sse(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty())
        .map(|data| serde_json::from_str(data).expect("valid SSE JSON"))
        .collect()
}

async fn collect_sse(body: Body) -> Vec<Value> {
    let mut stream = body.into_data_stream();
    let mut text = String::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
            Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            Ok(Some(Err(error))) => panic!("SSE body error: {error}"),
            Ok(None) => break,
            Err(_) => panic!("SSE body timed out; partial={text}"),
        }
    }
    parse_sse(&text)
}

async fn create_profile(app: &TestApp, token: &str, body: Value) -> i64 {
    let response = app
        .request(
            Method::POST,
            "/api/v1/priority-profiles",
            Auth::Bearer(token),
            Some(&body),
        )
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    response.json()["id"].as_i64().expect("profile id")
}

#[tokio::test]
async fn priority_profile_crud_permissions_validation_and_default_switching() {
    let app = TestApp::new("p6-profile-crud").await;
    let (admin, _) = app.bootstrap_admin("p6profiles").await;

    // 未登录 401。
    let anonymous = app
        .request(Method::GET, "/api/v1/priority-profiles", Auth::None, None)
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

    // 内置 3 套默认方案。
    let (status, body) = get_json(&app, &admin.access_token, "/api/v1/priority-profiles").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    assert_eq!(body["page"], 1);
    let names: Vec<&str> = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, vec!["Balanced 4K", "Freeleech First", "1080p Light"]);
    assert_eq!(body["items"][0]["is_default"], true);
    assert_eq!(body["items"][0]["rules"]["weights"]["resolution_2160"], 400);
    assert_eq!(body["items"][0]["rules"]["weights"]["promotion_free"], 400);
    assert_eq!(
        body["items"][0]["rules"]["weights"]["health_zero_seeders"],
        -300
    );
    assert_eq!(body["items"][1]["is_default"], false);
    assert_eq!(body["items"][2]["is_default"], false);
    let balanced = body["items"][0]["id"].as_i64().expect("id");
    assert_eq!(body["items"][1]["rules"]["filter"]["exclude_hr"], true);
    assert_eq!(body["items"][1]["rules"]["weights"]["promotion_free"], 900);
    assert_eq!(
        body["items"][1]["rules"]["weights"]["promotion_2x_free"],
        1000
    );
    assert_eq!(
        body["items"][2]["rules"]["filter"]["resolutions"],
        json!(["1080p"])
    );
    assert_eq!(body["items"][2]["rules"]["filter"]["max_size_gb"], 20.0);
    assert_eq!(body["items"][2]["rules"]["filter"]["exclude_hr"], true);
    assert!(body["items"][0]["rules_json"].is_string());

    // 普通用户只读；写操作 403。
    let created_user = app
        .request(
            Method::POST,
            "/api/v1/users",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "viewer", "password": VIEWER_PASSWORD})),
        )
        .await;
    assert_eq!(created_user.status, StatusCode::CREATED);
    let viewer = app.login("viewer", VIEWER_PASSWORD).await;
    let (status, body) = get_json(&app, &viewer.access_token, "/api/v1/priority-profiles").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    let denied = app
        .request(
            Method::POST,
            "/api/v1/priority-profiles",
            Auth::Bearer(&viewer.access_token),
            Some(&json!({"name": "denied"})),
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    let denied_get = app
        .request(
            Method::GET,
            &format!("/api/v1/priority-profiles/{balanced}"),
            Auth::Bearer(&viewer.access_token),
            None,
        )
        .await;
    assert_eq!(denied_get.status, StatusCode::OK);

    // 严格校验：未知字段、非法枚举、超长/越界一律 422。
    for bad in [
        json!({"name": "bad", "unexpected": true}),
        json!({"name": "bad", "rules": {"filter": {"resolutions": ["4k"]}}}),
        json!({"name": "bad", "rules": {"filter": {"video_sources": ["web-dl"]}}}),
        json!({"name": "bad", "rules": {"filter": {"hdr_formats": ["hdr10"]}}}),
        json!({"name": "bad", "rules": {"filter": {"min_size_gb": 20.0, "max_size_gb": 10.0}}}),
        json!({"name": "bad", "rules": {"filter": {"max_size_gb": 10001.0}}}),
        json!({"name": "bad", "rules": {"custom_rules": [{"label": "x", "pattern": "x", "delta": 1, "bogus": 1}]}}),
        json!({"name": "bad", "rules": {"weights": {"bogus": 1}}}),
        json!({"name": "bad", "rules": {"filter": {"resolutions": ["1080p", "1080p", "1080p", "1080p", "1080p", "1080p", "1080p", "1080p", "1080p"]}}}),
        json!({"name": "   "}),
        json!({"name": "bad", "rules": {}, "rules_json": "{}"}),
        json!({"name": "bad", "rules_json": "not json"}),
    ] {
        let response = app
            .request(
                Method::POST,
                "/api/v1/priority-profiles",
                Auth::Bearer(&admin.access_token),
                Some(&bad),
            )
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{} -> {}",
            bad,
            response.text()
        );
        let body = response.json();
        assert_eq!(body["code"], "validation_error");
        assert!(body["details"].is_array());
    }

    // rules_json 原始字节超 16 KiB：精确返回 rules 字段 422。
    let oversized_rules = app
        .request(
            Method::POST,
            "/api/v1/priority-profiles",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "name": "oversized-rules",
                "rules_json": format!("{{\"filter\":{{}}}}{}", " ".repeat(17_000))
            })),
        )
        .await;
    assert_eq!(
        oversized_rules.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        oversized_rules.text()
    );
    let oversized_body = oversized_rules.json();
    assert_eq!(oversized_body["code"], "validation_error");
    assert_eq!(
        oversized_body["details"][0]["location"],
        json!(["body", "rules"])
    );

    // 创建（强类型 rules），权重/自定义规则/硬过滤完整回显。
    let id = create_profile(
        &app,
        &admin.access_token,
        json!({
            "name": "  FRDS Boost  ",
            "description": " 自定义方案 ",
            "is_default": false,
            "rules": {
                "filter": {"free_only": true, "exclude_hr": true, "max_size_gb": 50.0},
                "weights": {"promotion_free": 900, "promotion_2x_free": 1000, "resolution_2160": 99999},
                "custom_rules": [{"label": "FRDS", "pattern": "FRDS", "delta": 200}]
            }
        }),
    )
    .await;
    let (status, detail) = get_json(
        &app,
        &admin.access_token,
        &format!("/api/v1/priority-profiles/{id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["name"], "FRDS Boost");
    assert_eq!(detail["description"], "自定义方案");
    assert_eq!(detail["rules"]["weights"]["promotion_free"], 900);
    assert_eq!(detail["rules"]["weights"]["resolution_2160"], 5000);
    assert_eq!(detail["rules"]["custom_rules"][0]["pattern"], "frds");
    assert_eq!(detail["rules"]["filter"]["free_only"], true);

    // 名称不区分大小写唯一。
    let duplicate = app
        .request(
            Method::POST,
            "/api/v1/priority-profiles",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "balanced 4k"})),
        )
        .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT);

    // 创建 is_default = true 原子切换旧默认。
    let second = create_profile(
        &app,
        &admin.access_token,
        json!({"name": "New Default", "is_default": true}),
    )
    .await;
    let (_, list) = get_json(&app, &admin.access_token, "/api/v1/priority-profiles").await;
    let defaults: Vec<i64> = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter(|item| item["is_default"] == true)
        .map(|item| item["id"].as_i64().expect("id"))
        .collect();
    assert_eq!(defaults, vec![second]);
    let (_, old_default) = get_json(
        &app,
        &admin.access_token,
        &format!("/api/v1/priority-profiles/{balanced}"),
    )
    .await;
    assert_eq!(old_default["is_default"], false);

    // PATCH 切换默认 + 修改规则。
    let patched = app
        .request(
            Method::PATCH,
            &format!("/api/v1/priority-profiles/{id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "is_default": true,
                "description": "updated",
                "rules": {"custom_rules": [{"label": "中字", "pattern": "中字", "delta": 50}]}
            })),
        )
        .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.text());
    assert_eq!(patched.json()["is_default"], true);
    assert_eq!(patched.json()["description"], "updated");
    assert_eq!(patched.json()["rules"]["custom_rules"][0]["delta"], 50);
    let (_, previous) = get_json(
        &app,
        &admin.access_token,
        &format!("/api/v1/priority-profiles/{second}"),
    )
    .await;
    assert_eq!(previous["is_default"], false);
    let patched_bad = app
        .request(
            Method::PATCH,
            &format!("/api/v1/priority-profiles/{id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"bogus": 1})),
        )
        .await;
    assert_eq!(patched_bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    let patched_missing = app
        .request(
            Method::PATCH,
            "/api/v1/priority-profiles/999999",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "missing"})),
        )
        .await;
    assert_eq!(patched_missing.status, StatusCode::NOT_FOUND);
    let get_unknown_query = app
        .request(
            Method::GET,
            &format!("/api/v1/priority-profiles/{id}?bogus=1"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(get_unknown_query.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 分页（1-based）。
    let (status, page2) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/priority-profiles?page=2&page_size=2",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["page"], 2);
    assert_eq!(page2["page_size"], 2);
    assert_eq!(page2["total"], 5);
    assert_eq!(page2["items"].as_array().expect("items").len(), 2);

    // 删除 204 + 不存在 404。
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/priority-profiles/{second}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let deleted_again = app
        .request(
            Method::DELETE,
            &format!("/api/v1/priority-profiles/{second}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted_again.status, StatusCode::NOT_FOUND);

    // 64 套硬上限。
    let current = app.state.priority_profiles.count().await.expect("count") as usize;
    for index in current..64 {
        app.state
            .priority_profiles
            .create(&NewPriorityProfile {
                name: format!("filler-{index}"),
                description: String::new(),
                is_default: false,
                rules_json: r#"{"filter":{},"weights":{},"custom_rules":[]}"#.to_owned(),
            })
            .await
            .expect("seed filler");
    }
    let overflow = app
        .request(
            Method::POST,
            "/api/v1/priority-profiles",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "overflow"})),
        )
        .await;
    assert_eq!(overflow.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(overflow.json()["code"], "validation_error");
}

#[tokio::test]
async fn search_filters_cache_invariant_and_zero_refetch() {
    let (app, admin, site_id, hits) = setup("p6-search-filters").await;

    // 用 free_only 搜索：响应只含免费种子，但缓存保留完整 4 条候选集。
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/title?keyword=Fight%20Club&page=1&page_size=10&free_only=true&sort_by=seeders&sort_order=desc",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let list = titles(&body);
    assert_eq!(list.len(), 2);
    assert!(list[0].contains("2160p"), "{list:?}");
    assert!(list[1].contains("720p"), "{list:?}");
    for item in body["items"].as_array().expect("items") {
        assert_eq!(item["torrent_info"]["download_factor"], 0.0);
    }
    // 引擎缓存中仍是完整候选集（未被 ad-hoc 过滤裁剪）。
    let cached = app
        .state
        .search
        .result_cache()
        .get(admin.user["id"].as_i64().expect("user id"))
        .expect("cached");
    assert_eq!(cached.results.len(), 4);

    // 在缓存上切换 free_only=false 并按体积升序重排：0 次上游请求。
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?free_only=false&sort_by=size&sort_order=asc&page=1&page_size=10",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "search/last must not refetch"
    );
    assert_eq!(body["total"], 4);
    let list = titles(&body);
    assert!(list[0].contains("720p"), "{list:?}");
    assert!(list[1].contains("1080p WEB-DL"), "{list:?}");
    assert!(list[2].contains("2160p"), "{list:?}");
    assert!(list[3].contains("BluRay"), "{list:?}");

    // 1-based 分页在缓存视图上正确切分。
    let (status, page2) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?free_only=false&sort_by=size&sort_order=asc&page=2&page_size=2",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page2["total"], 4);
    let page2_list = titles(&page2);
    assert_eq!(page2_list.len(), 2);
    assert!(page2_list[0].contains("2160p"));
    assert!(page2_list[1].contains("BluRay"));

    // 分辨率 + H&R 过滤。
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?resolution=1080p&exclude_hr=true",
    )
    .await;
    assert_eq!(body["total"], 1);
    assert!(titles(&body)[0].contains("BluRay"));

    // exclude_resolution / exclude_hdr / hdr 过滤。
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?exclude_resolution=720p&exclude_hdr=dv",
    )
    .await;
    assert_eq!(body["total"], 2);
    assert_eq!(titles(&body).len(), 2);
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?hdr=hdr10%2B",
    )
    .await;
    assert_eq!(body["total"], 1);
    assert!(titles(&body)[0].contains("HDR10+"));
    let (_, body) = get_json(&app, &admin.access_token, "/api/v1/search/last?hdr=dv").await;
    assert_eq!(body["total"], 1);
    assert!(titles(&body)[0].contains("DV"));
    let (_, body) = get_json(&app, &admin.access_token, "/api/v1/search/last?hdr=sdr").await;
    assert_eq!(body["total"], 1);
    assert!(titles(&body)[0].contains("SDR"));

    // source / exclude_source 过滤。
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?source=remux,web_dl",
    )
    .await;
    assert_eq!(body["total"], 2);
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?exclude_source=bluray,hdtv",
    )
    .await;
    assert_eq!(body["total"], 2);

    // include / exclude 关键词（大小写不敏感字面量子串）。
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?include=frds&exclude=%E5%9B%BD%E8%AF%AD",
    )
    .await;
    assert_eq!(body["total"], 2);
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?exclude=FRDS",
    )
    .await;
    assert_eq!(body["total"], 1);
    assert!(titles(&body)[0].contains("720p"));
    // 正则元字符按字面量处理（无 ReDoS、无误匹配）。
    let (_, body) = get_json(&app, &admin.access_token, "/api/v1/search/last?include=.*").await;
    assert_eq!(body["total"], 0);

    // min_seeders / min_size_gb / max_size_gb / sites。
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?min_seeders=20",
    )
    .await;
    assert_eq!(body["total"], 2);
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?min_size_gb=4&max_size_gb=8",
    )
    .await;
    assert_eq!(body["total"], 2);
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        &format!("/api/v1/search/last?sites={site_id}"),
    )
    .await;
    assert_eq!(body["total"], 4);
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?sites=999999",
    )
    .await;
    assert_eq!(body["total"], 0);

    // pubdate 排序。
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?sort_by=pubdate&sort_order=desc",
    )
    .await;
    let list = titles(&body);
    assert!(list[0].contains("BluRay"), "{list:?}");
    assert!(list[1].contains("1080p WEB-DL"), "{list:?}");
    assert!(list[2].contains("2160p"), "{list:?}");
    assert!(list[3].contains("720p"), "{list:?}");

    // 非法参数一律 422 ValidationIssue，且不触发上游请求。
    let before = hits.load(Ordering::SeqCst);
    for path in [
        "/api/v1/search/last?resolution=4k",
        "/api/v1/search/last?source=web-dl",
        "/api/v1/search/last?hdr=hdr10",
        "/api/v1/search/last?sort_by=rating",
        "/api/v1/search/last?sort_order=up",
        "/api/v1/search/last?free_only=maybe",
        "/api/v1/search/last?min_seeders=-1",
        "/api/v1/search/last?min_seeders=4294967296",
        "/api/v1/search/last?min_size_gb=-1",
        "/api/v1/search/last?min_size_gb=NaN",
        "/api/v1/search/last?max_size_gb=20000",
        "/api/v1/search/last?min_size_gb=10&max_size_gb=1",
        "/api/v1/search/last?sites=abc",
        "/api/v1/search/last?bogus=1",
        "/api/v1/search/title?keyword=Fight&sort_by=rating",
        "/api/v1/search/title?keyword=Fight&resolution=4k",
        "/api/v1/search/title?keyword=Fight&include=abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklmn",
        "/api/v1/search/last?profile_id=0",
        "/api/v1/search/last?profile_id=abc",
    ] {
        let response = app
            .request(Method::GET, path, Auth::Bearer(&admin.access_token), None)
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} -> {}",
            response.text()
        );
        let body = response.json();
        assert_eq!(body["code"], "validation_error", "{path}");
        assert!(body["details"].is_array(), "{path}");
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before,
        "invalid query must not hit upstream"
    );

    // 空串 / 全空 token / 超长 CSV / 超多逗号 / 空 bool：422 且绝不触发上游请求。
    let ten_thousand_commas = ",".repeat(10_000);
    let csv_invalid = vec![
        "/api/v1/search/last?include=".to_owned(),
        "/api/v1/search/last?include=,,,".to_owned(),
        "/api/v1/search/last?exclude=".to_owned(),
        "/api/v1/search/last?resolution=".to_owned(),
        "/api/v1/search/last?resolution=,,,".to_owned(),
        "/api/v1/search/last?exclude_resolution=".to_owned(),
        "/api/v1/search/last?source=".to_owned(),
        "/api/v1/search/last?source=,,,".to_owned(),
        "/api/v1/search/last?exclude_source=".to_owned(),
        "/api/v1/search/last?hdr=".to_owned(),
        "/api/v1/search/last?hdr=,,,".to_owned(),
        "/api/v1/search/last?exclude_hdr=".to_owned(),
        "/api/v1/search/last?free_only=".to_owned(),
        "/api/v1/search/last?exclude_hr=".to_owned(),
        "/api/v1/search/title?keyword=Fight&include=".to_owned(),
        "/api/v1/search/title?keyword=Fight&include=,,,".to_owned(),
        "/api/v1/search/title?keyword=Fight&free_only=".to_owned(),
        "/api/v1/search/title?keyword=Fight&exclude_hr=".to_owned(),
        format!("/api/v1/search/last?include={ten_thousand_commas}"),
        format!("/api/v1/search/last?resolution={ten_thousand_commas}"),
        format!("/api/v1/search/title?keyword=Fight&include={ten_thousand_commas}"),
        format!(
            "/api/v1/search/last?include={}",
            (0..=65).map(|_| "a").collect::<Vec<_>>().join(",")
        ),
        format!("/api/v1/search/last?include={}", "a".repeat(2_049)),
    ];
    for path in csv_invalid {
        let response = app
            .request(Method::GET, &path, Auth::Bearer(&admin.access_token), None)
            .await;
        assert_eq!(
            response.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path} -> {}",
            response.text()
        );
        let body = response.json();
        assert_eq!(body["code"], "validation_error", "{path}");
        assert!(body["details"].is_array(), "{path}");
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before,
        "invalid CSV/bool query must not hit upstream"
    );

    // 不存在的方案 404。
    let missing = app
        .request(
            Method::GET,
            "/api/v1/search/last?profile_id=999999",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let missing_title = app
        .request(
            Method::GET,
            "/api/v1/search/title?keyword=Fight&profile_id=999999",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(missing_title.status, StatusCode::NOT_FOUND);
    // 404 校验同样不应触发上游请求。
    assert_eq!(hits.load(Ordering::SeqCst), before);

    // search/last/context 的原始缓存未被过滤/重评分 mutate。
    let context = app
        .request(
            Method::GET,
            "/api/v1/search/last/context",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(context.status, StatusCode::OK);
    let context = context.json();
    assert_eq!(context["results"].as_array().expect("results").len(), 4);
    for item in context["results"].as_array().expect("results") {
        assert_eq!(item["score_breakdown"]["custom"], 0);
    }
}

#[tokio::test]
async fn search_profile_scoring_and_default_profiles() {
    let (app, admin, _site_id, hits) = setup("p6-profile-scoring").await;

    let (_, list) = get_json(&app, &admin.access_token, "/api/v1/priority-profiles").await;
    let freeleech_id = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["name"] == "Freeleech First")
        .and_then(|item| item["id"].as_i64())
        .expect("freeleech id");

    // 内置 Freeleech First：exclude_hr 过滤 + 免费/2xFree 权重。
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        &format!(
            "/api/v1/search/title?keyword=Fight%20Club&profile_id={freeleech_id}&page_size=10"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let items = body["items"].as_array().expect("items");
    let first = &items[0];
    assert!(
        first["torrent_info"]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("2160p")
    );
    assert_eq!(first["score_breakdown"]["promotion"], 1000);
    let free_720 = items
        .iter()
        .find(|item| {
            item["torrent_info"]["title"]
                .as_str()
                .unwrap_or_default()
                .contains("720p")
        })
        .expect("720p item");
    assert_eq!(free_720["score_breakdown"]["promotion"], 900);
    let normal = items
        .iter()
        .find(|item| {
            item["torrent_info"]["title"]
                .as_str()
                .unwrap_or_default()
                .contains("BluRay")
        })
        .expect("bluray item");
    assert_eq!(normal["score_breakdown"]["promotion"], 0);

    // 自定义方案：硬过滤 + 自定义加减分。
    let custom_id = create_profile(
        &app,
        &admin.access_token,
        json!({
            "name": "FRDS Boost",
            "rules": {
                "filter": {},
                "weights": {},
                "custom_rules": [{"label": "FRDS", "pattern": "FRDS", "delta": 2000}]
            }
        }),
    )
    .await;
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        &format!("/api/v1/search/title?keyword=Fight%20Club&profile_id={custom_id}&page_size=10"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 4);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let items = body["items"].as_array().expect("items");
    let frds_count = items
        .iter()
        .filter(|item| {
            item["torrent_info"]["title"]
                .as_str()
                .unwrap_or_default()
                .contains("FRDS")
        })
        .count();
    assert_eq!(frds_count, 3);
    for item in items {
        let title = item["torrent_info"]["title"].as_str().unwrap_or_default();
        if title.contains("FRDS") {
            assert_eq!(item["score_breakdown"]["custom"], 2000, "{title}");
            let reasons = item["score_breakdown"]["reasons"]
                .as_array()
                .expect("reasons");
            assert!(
                reasons.iter().any(|reason| reason == "custom:FRDS=+2000"),
                "{title} -> {reasons:?}"
            );
        } else {
            assert_eq!(item["score_breakdown"]["custom"], 0);
            assert!(title.contains("720p"), "only 720p lacks FRDS: {title}");
        }
    }
    // 最高分一定是带 +2000 的 FRDS 条目。
    assert_eq!(items[0]["score_breakdown"]["custom"], 2000);
    assert!(
        items[3]["torrent_info"]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("720p")
    );

    // 缓存完整候选集；按方案重算的 search/last 与 title 响应一致且 0 上游请求。
    let (status, last) = get_json(
        &app,
        &admin.access_token,
        &format!("/api/v1/search/last?profile_id={custom_id}&sort_by=score&sort_order=desc"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(last["total"], 4);
    assert_eq!(titles(&last), titles(&body));

    // 方案硬过滤 + 自定义规则叠加：仅 720p 免费无 H&R 的 1 GiB 条目。
    let strict_id = create_profile(
        &app,
        &admin.access_token,
        json!({
            "name": "Strict 720",
            "rules": {
                "filter": {
                    "free_only": true,
                    "exclude_hr": true,
                    "exclude_hdr_formats": ["dv"],
                    "max_size_gb": 5.0
                },
                "weights": {},
                "custom_rules": [{"label": "FRDS", "pattern": "FRDS", "delta": 2000}]
            }
        }),
    )
    .await;
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        &format!("/api/v1/search/title?keyword=Fight%20Club&profile_id={strict_id}&page_size=10"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    assert!(titles(&body)[0].contains("720p"), "{:?}", titles(&body));
    assert_eq!(body["items"][0]["score_breakdown"]["custom"], 0);

    // 切换全局默认方案：不传 profile_id 时使用 is_default=1 的方案。
    let default_update = app
        .request(
            Method::PATCH,
            &format!("/api/v1/priority-profiles/{strict_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_default": true})),
        )
        .await;
    assert_eq!(default_update.status, StatusCode::OK);
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/title?keyword=Fight%20Club&page_size=10",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    assert!(titles(&body)[0].contains("720p"));

    // 清空默认后回退内置默认权重：完整 4 条、无自定义加分。
    let clear_default = app
        .request(
            Method::PATCH,
            &format!("/api/v1/priority-profiles/{strict_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"is_default": false})),
        )
        .await;
    assert_eq!(clear_default.status, StatusCode::OK);
    let (_, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?free_only=false&sort_by=score",
    )
    .await;
    // 完整 4 条从缓存重算（缓存由 strict 方案搜索时写入完整候选集）。
    assert_eq!(body["total"], 4);
    assert_eq!(body["items"][0]["score_breakdown"]["custom"], 0);
}

#[tokio::test]
async fn sse_filters_and_cache_invariant() {
    let state = SiteState::default();
    let hits = Arc::clone(&state.hits);
    let addr = spawn_router(site_router(state)).await;
    let app = TestApp::new("p6-sse-filters").await;
    let (admin, _) = app.bootstrap_admin("p6sse").await;
    create_site(&app, &admin, addr, "PrioritySse", "priority-sse.example").await;

    let path = "/api/v1/search/title/stream?keyword=Fight%20Club&free_only=true&sort_by=size&sort_order=asc";
    let response = app
        .app
        .clone()
        .oneshot(app.build_request(Method::GET, path, Auth::Cookie(&admin.cookie), None))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let events = collect_sse(response.into_body()).await;
    let types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    assert_eq!(types, vec!["start", "site", "result", "done"]);
    assert_eq!(events[2]["results"].as_array().expect("result").len(), 2);
    let done = events[3]["results"].as_array().expect("done");
    assert_eq!(done.len(), 2);
    assert!(
        done[0]["torrent_info"]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("720p")
    );
    assert!(
        done[1]["torrent_info"]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("2160p")
    );
    // 视图过滤后诊断计数自洽：retained == 过滤后结果数，淘汰条目计入 priority_filter。
    for event_index in [2usize, 3usize] {
        let diagnostics = &events[event_index]["diagnostics"];
        assert_eq!(
            diagnostics["stage_counts"]["retained"], 2,
            "event {event_index} diagnostics: {diagnostics}"
        );
        let rejections = diagnostics["rejection_reasons"]
            .as_array()
            .expect("rejection reasons");
        let priority_filter = rejections
            .iter()
            .find(|entry| entry["code"] == "priority_filter")
            .unwrap_or_else(|| panic!("missing priority_filter rejection: {rejections:?}"));
        assert_eq!(priority_filter["count"], 2);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 缓存仍是完整 4 条。
    let user_id = admin.user["id"].as_i64().expect("user id");
    let cached = app
        .state
        .search
        .result_cache()
        .get(user_id)
        .expect("cached");
    assert_eq!(cached.results.len(), 4);

    // 之后 search/last 切换过滤/排序：0 次上游请求。
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?free_only=false&sort_by=size&sort_order=asc",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 4);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // SSE 非法参数在校验阶段 422，不触发上游请求。
    let bad = app
        .request(
            Method::GET,
            "/api/v1/search/title/stream?keyword=Fight&sort_by=rating",
            Auth::Cookie(&admin.cookie),
            None,
        )
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

async fn mcp_call(app: &TestApp, key: &str, arguments: Value) -> common::HttpResponse {
    app.request(
        Method::POST,
        "/api/v1/mcp",
        Auth::Bearer(key),
        Some(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "search_torrents", "arguments": arguments}
        })),
    )
    .await
}

#[tokio::test]
async fn mcp_search_torrents_filters_and_validation() {
    let (app, admin, _site_id, hits) = setup("p6-mcp-filters").await;
    let created = app
        .request(
            Method::POST,
            "/api/v1/mcp/keys",
            Auth::Bearer(&admin.access_token),
            Some(&json!({"name": "search-tester"})),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let raw_key = created.json()["raw_key"]
        .as_str()
        .expect("raw key")
        .to_owned();

    let response = mcp_call(
        &app,
        &raw_key,
        json!({
            "keyword": "Fight Club",
            "free_only": true,
            "sort_by": "seeders",
            "sort_order": "desc",
            "page_size": 10
        }),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let body = response.json();
    assert_eq!(body["result"]["isError"], false, "{body}");
    let payload: Value =
        serde_json::from_str(body["result"]["content"][0]["text"].as_str().expect("text"))
            .expect("payload");
    assert_eq!(payload["total_results"], 2);
    let items = payload["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert!(
        items[0]["torrent_info"]["title"]
            .as_str()
            .unwrap_or_default()
            .contains("2160p")
    );
    assert_eq!(items[0]["torrent_info"]["download_factor"], 0.0);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 方案过滤 + 权重评分。
    let (_, list) = get_json(&app, &admin.access_token, "/api/v1/priority-profiles").await;
    let freeleech_id = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["name"] == "Freeleech First")
        .and_then(|item| item["id"].as_i64())
        .expect("freeleech id");
    let response = mcp_call(
        &app,
        &raw_key,
        json!({"keyword": "Fight Club", "profile_id": freeleech_id, "page_size": 10}),
    )
    .await;
    let body = response.json();
    assert_eq!(body["result"]["isError"], false, "{body}");
    let payload: Value =
        serde_json::from_str(body["result"]["content"][0]["text"].as_str().expect("text"))
            .expect("payload");
    assert_eq!(payload["total_results"], 3);
    assert_eq!(payload["items"][0]["score_breakdown"]["promotion"], 1000);
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 非法输入 -32602，且不触发上游请求。
    let before = hits.load(Ordering::SeqCst);
    for arguments in [
        json!({"keyword": "Fight Club", "resolution": "4k"}),
        json!({"keyword": "Fight Club", "source": "web-dl"}),
        json!({"keyword": "Fight Club", "hdr": "hdr10"}),
        json!({"keyword": "Fight Club", "sort_by": "rating"}),
        json!({"keyword": "Fight Club", "sort_order": "up"}),
        json!({"keyword": "Fight Club", "min_seeders": -1}),
        json!({"keyword": "Fight Club", "min_size_gb": 10.0, "max_size_gb": 1.0}),
        json!({"keyword": "Fight Club", "profile_id": 999999}),
        json!({"keyword": "Fight Club", "profile_id": 0}),
        json!({"keyword": "Fight Club", "bogus": true}),
        json!({"keyword": "Fight Club", "include": ""}),
        json!({"keyword": "Fight Club", "include": ",,,"}),
        json!({"keyword": "Fight Club", "resolution": ",,,"}),
        json!({"keyword": "Fight Club", "source": ""}),
        json!({"keyword": "Fight Club", "hdr": ",,,"}),
        json!({"keyword": "Fight Club", "include": ",".repeat(10_000)}),
        json!({"keyword": "Fight Club", "include": "a".repeat(2_049)}),
        json!({"keyword": "Fight Club", "free_only": ""}),
        json!({"keyword": "Fight Club", "exclude_hr": ""}),
    ] {
        let response = mcp_call(&app, &raw_key, arguments.clone()).await;
        assert_eq!(response.status, StatusCode::OK);
        let body = response.json();
        assert_eq!(body["error"]["code"], -32602, "{arguments} -> {body}");
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        before,
        "invalid MCP args must not hit upstream"
    );

    // 工具 schema 已暴露新参数。
    let tools = app
        .request(
            Method::POST,
            "/api/v1/mcp",
            Auth::Bearer(&raw_key),
            Some(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})),
        )
        .await;
    let tools = tools.json();
    let schema = tools["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|tool| tool["name"] == "search_torrents")
        .expect("search_torrents")["inputSchema"]["properties"]
        .clone();
    for key in [
        "profile_id",
        "resolution",
        "source",
        "hdr",
        "free_only",
        "exclude_hr",
        "min_seeders",
        "sort_by",
        "sort_order",
    ] {
        assert!(schema.get(key).is_some(), "schema missing {key}");
    }
}

#[tokio::test]
async fn subscription_priority_profile_binding_http() {
    let app = TestApp::new("p6-sub-binding").await;
    let (admin, _) = app.bootstrap_admin("p6subbind").await;

    let profile_id = create_profile(
        &app,
        &admin.access_token,
        json!({"name": "Sub Profile", "rules": {"filter": {"resolutions": ["1080p"]}}}),
    )
    .await;

    let created = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Bound Show",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "1",
                "season": 1,
                "priority_profile_id": profile_id
            })),
        )
        .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let sub = created.json();
    assert_eq!(sub["priority_profile_id"], profile_id);
    let sub_id = sub["id"].as_i64().expect("id");

    // 显式 null 解绑（双 Option 语义）。
    let unbound = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"priority_profile_id": null})),
        )
        .await;
    assert_eq!(unbound.status, StatusCode::OK, "{}", unbound.text());
    assert_eq!(unbound.json()["priority_profile_id"], Value::Null);

    // 省略不改。
    let rebound = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"priority_profile_id": profile_id})),
        )
        .await;
    assert_eq!(rebound.status, StatusCode::OK);
    assert_eq!(rebound.json()["priority_profile_id"], profile_id);
    let renamed = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"title": "Bound Show Renamed"})),
        )
        .await;
    assert_eq!(renamed.status, StatusCode::OK);
    assert_eq!(renamed.json()["priority_profile_id"], profile_id);

    // 不存在/非法方案：422（不是 500 FK 错误）。
    let bad_patch = app
        .request(
            Method::PATCH,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            Some(&json!({"priority_profile_id": 999999})),
        )
        .await;
    assert_eq!(bad_patch.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad_patch.json()["code"], "validation_error");
    let bad_create = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Bad Show",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "2",
                "season": 1,
                "priority_profile_id": 999999
            })),
        )
        .await;
    assert_eq!(bad_create.status, StatusCode::UNPROCESSABLE_ENTITY);
    let zero_create = app
        .request(
            Method::POST,
            "/api/v1/subscriptions",
            Auth::Bearer(&admin.access_token),
            Some(&json!({
                "title": "Zero Show",
                "media_type": "tv",
                "media_source": "tmdb",
                "media_id": "3",
                "season": 1,
                "priority_profile_id": 0
            })),
        )
        .await;
    assert_eq!(zero_create.status, StatusCode::UNPROCESSABLE_ENTITY);

    // 删除方案后订阅绑定自动置 NULL。
    let deleted = app
        .request(
            Method::DELETE,
            &format!("/api/v1/priority-profiles/{profile_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let fetched = app
        .request(
            Method::GET,
            &format!("/api/v1/subscriptions/{sub_id}"),
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(fetched.status, StatusCode::OK, "{}", fetched.text());
    assert_eq!(fetched.json()["priority_profile_id"], Value::Null);

    // 列表响应同步包含 priority_profile_id 字段。
    let listed = app
        .request(
            Method::GET,
            "/api/v1/subscriptions?page=1&page_size=20",
            Auth::Bearer(&admin.access_token),
            None,
        )
        .await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(
        listed.json()["items"][0]["priority_profile_id"],
        Value::Null
    );
}

#[tokio::test]
async fn search_size_zero_is_rejected_by_size_filter() {
    async fn zero_size(State(state): State<SiteState>) -> Json<Value> {
        state.hits.fetch_add(1, Ordering::SeqCst);
        Json(json!({
            "data": [torrent(
                1,
                "Fight Club 1999 1080p WEB-DL",
                "",
                0,
                10,
                0.0,
                1.0,
                false,
                "2024-01-01 00:00:00"
            )]
        }))
    }
    let state = SiteState::default();
    let hits = Arc::clone(&state.hits);
    let addr = spawn_router(
        Router::new()
            .route("/", get(|| async { "<html></html>" }))
            .route("/api/torrents", get(zero_size))
            .with_state(state),
    )
    .await;
    let app = TestApp::new("p6-size-zero").await;
    let (admin, _) = app.bootstrap_admin("p6sizezero").await;
    create_site(&app, &admin, addr, "ZeroSize", "zero-size.example").await;

    // 未配置体积过滤：size=0 正常返回（缓存写入完整 1 条）。
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/title?keyword=Fight%20Club&page_size=10",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);

    // 配置 max_size_gb 或 min_size_gb 后 size=0 一律 fail-closed 拒绝。
    for path in [
        "/api/v1/search/last?max_size_gb=20",
        "/api/v1/search/last?min_size_gb=0",
        "/api/v1/search/last?min_size_gb=0&max_size_gb=10000",
        "/api/v1/search/title?keyword=Fight%20Club&max_size_gb=20",
    ] {
        let (status, body) = get_json(&app, &admin.access_token, path).await;
        assert_eq!(status, StatusCode::OK, "{path} -> {body}");
        assert_eq!(body["total"], 0, "{path} -> {body}");
    }
    // 只有 title 搜索新增 1 次上游请求，search/last 全部走缓存。
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn search_non_ascii_pubdates_do_not_panic_and_sort_last() {
    async fn mixed_pubdates(State(state): State<SiteState>) -> Json<Value> {
        state.hits.fetch_add(1, Ordering::SeqCst);
        let items = vec![
            torrent(
                1,
                "Fight Club 1999 1080p WEB-DL good",
                "",
                4 * GIB,
                10,
                0.0,
                1.0,
                false,
                "2024-01-01 00:00:00",
            ),
            torrent(
                2,
                "Fight Club 1999 720p WEB-DL bad-one",
                "",
                2 * GIB,
                10,
                0.0,
                1.0,
                false,
                "2024-01-31T00:00:00éé",
            ),
            torrent(
                3,
                "Fight Club 1999 720p WEB-DL bad-two",
                "",
                2 * GIB,
                10,
                0.0,
                1.0,
                false,
                "2024-01-01 00:00:00中文",
            ),
            torrent(
                4,
                "Fight Club 1999 720p WEB-DL bad-three",
                "",
                2 * GIB,
                10,
                0.0,
                1.0,
                false,
                "2024-01-01T00:00:00+€a",
            ),
            torrent(
                5,
                "Fight Club 1999 720p WEB-DL bad-four",
                "",
                2 * GIB,
                10,
                0.0,
                1.0,
                false,
                "Wed, 31 Jan 2024 00:00:00 +€a",
            ),
        ];
        Json(json!({ "data": items }))
    }
    let state = SiteState::default();
    let hits = Arc::clone(&state.hits);
    let addr = spawn_router(
        Router::new()
            .route("/", get(|| async { "<html></html>" }))
            .route("/api/torrents", get(mixed_pubdates))
            .with_state(state),
    )
    .await;
    let app = TestApp::new("p6-pubdate-utf8").await;
    let (admin, _) = app.bootstrap_admin("p6pubdate").await;
    create_site(&app, &admin, addr, "PubdateSite", "pubdate.example").await;

    // desc：合法时间排第一，4 个非 ASCII 时间均按缺失处理排末尾，进程不 panic。
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/title?keyword=Fight%20Club&page_size=10&sort_by=pubdate&sort_order=desc",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 5);
    let list = titles(&body);
    assert!(list[0].contains("good"), "{list:?}");
    assert!(
        list[1..].iter().all(|title| title.contains("bad-")),
        "non-ASCII pubdates must sort last: {list:?}"
    );

    // asc：同样从缓存重排（0 次上游请求），非 ASCII 时间仍恒排末尾。
    let (status, body) = get_json(
        &app,
        &admin.access_token,
        "/api/v1/search/last?sort_by=pubdate&sort_order=asc&page_size=10",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 5);
    let list = titles(&body);
    assert!(list[0].contains("good"), "{list:?}");
    assert!(
        list[1..].iter().all(|title| title.contains("bad-")),
        "non-ASCII pubdates must sort last: {list:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sse_multi_site_diagnostics_are_globally_consistent() {
    let state_a = SiteState::default();
    let hits_a = Arc::clone(&state_a.hits);
    let addr_a = spawn_router(site_router(state_a)).await;
    let state_b = SiteState::default();
    let hits_b = Arc::clone(&state_b.hits);
    let addr_b = spawn_router(site_router(state_b)).await;
    let app = TestApp::new("p6-sse-multi-site").await;
    let (admin, _) = app.bootstrap_admin("p6ssemulti").await;
    create_site(&app, &admin, addr_a, "PriorityA", "priority-a.example").await;
    create_site(&app, &admin, addr_b, "PriorityB", "priority-b.example").await;

    let path = "/api/v1/search/title/stream?keyword=Fight%20Club&free_only=true&sort_by=size&sort_order=asc";
    let response = app
        .app
        .clone()
        .oneshot(app.build_request(Method::GET, path, Auth::Cookie(&admin.cookie), None))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let events = collect_sse(response.into_body()).await;
    let result_events: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "result")
        .collect();
    assert_eq!(
        result_events.len(),
        2,
        "two sites must emit two result events"
    );

    // 每个站点 4 条候选、过滤后保留 2 条；candidates 为引擎跨站累计值（4 → 8），
    // retained 与 priority_filter 必须是同一累计口径（2/2 → 4/4）。
    let mut candidates_seen: Vec<u64> = result_events
        .iter()
        .map(|event| {
            event["diagnostics"]["stage_counts"]["candidates"]
                .as_u64()
                .expect("candidates")
        })
        .collect();
    candidates_seen.sort_unstable();
    assert_eq!(candidates_seen, vec![4, 8]);
    for event in &result_events {
        assert_eq!(
            event["results"].as_array().expect("results").len(),
            2,
            "per-site view keeps two free items"
        );
        let diagnostics = &event["diagnostics"];
        let candidates = diagnostics["stage_counts"]["candidates"]
            .as_u64()
            .expect("candidates");
        let expected_retained = candidates / 2;
        assert_eq!(
            diagnostics["stage_counts"]["retained"], expected_retained,
            "retained must be cumulative across sites: {diagnostics}"
        );
        let rejections = diagnostics["rejection_reasons"]
            .as_array()
            .expect("rejection reasons");
        let priority_filter = rejections
            .iter()
            .find(|entry| entry["code"] == "priority_filter")
            .unwrap_or_else(|| panic!("missing priority_filter: {rejections:?}"));
        assert_eq!(
            priority_filter["count"], expected_retained,
            "priority_filter must be cumulative across sites: {diagnostics}"
        );
    }

    let done = events
        .iter()
        .find(|event| event["type"] == "done")
        .expect("done event");
    assert_eq!(done["results"].as_array().expect("done results").len(), 4);
    let diagnostics = &done["diagnostics"];
    assert_eq!(diagnostics["stage_counts"]["candidates"], 8);
    assert_eq!(diagnostics["stage_counts"]["retained"], 4);
    let rejections = diagnostics["rejection_reasons"]
        .as_array()
        .expect("rejection reasons");
    let priority_filter = rejections
        .iter()
        .find(|entry| entry["code"] == "priority_filter")
        .unwrap_or_else(|| panic!("missing priority_filter: {rejections:?}"));
    assert_eq!(priority_filter["count"], 4);
    assert_eq!(hits_a.load(Ordering::SeqCst), 1);
    assert_eq!(hits_b.load(Ordering::SeqCst), 1);
}
