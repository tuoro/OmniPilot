//! qBittorrent WebUI API v2 原生驱动。
//!
//! 认证使用 `POST /api/v2/auth/login` 获取会话 Cookie（旧版 `SID=…`，5.2+
//! `QBT_SID_<端口>=…`）并缓存在有界会话中（TTL 30 分钟）；收到 401/403 时清除
//! 会话、重新登录并**最多重试一次**。
//! 所有错误文本与 `Debug` 均不输出 password、Cookie 或会话 ID。

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt as _;
use omni_core::SpeedLimit;
use omni_storage::{DownloadStatus, DownloaderKind, DownloaderRecord};
use serde::Deserialize;
use serde::Deserializer as _;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use serde_json::json;
use url::Url;

use crate::bencode::{parse_magnet_infohashes_checked, parse_torrent};
use crate::downloader::{
    AddTorrentRequest, DirectionSnapshot, DownloaderAddOutcome, DownloaderControlState,
    DownloaderTaskUpdate, DownloaderTorrent, MAX_SNAPSHOT_TIMEOUT_SECS, MAX_TORRENT_FILE_ENTRIES,
    QB_TCP_OVERHEAD_NOT_LIMITED, QB_UTP_RATE_NOT_LIMITED, SnapshotBudget, TorrentDetail,
    TorrentFileEntry, TorrentRef, TorrentSource, TransferSnapshot, endpoint_url, is_success,
    normalize_hash, sanitize_filename, sanitize_torrent_relative_path, status_error,
    status_message,
};
use crate::error::ClientError;
use crate::http::{DownloaderHttpRequest, DownloaderHttpResponse, HttpClient, HttpMethod};
use crate::redact::redact_exact_secrets;

static BOUNDARY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 仅 `GET /api/v2/torrents/info` 放宽到的响应体上限（160 MiB）。
pub const MAX_TORRENT_INFO_RESPONSE_BYTES: usize = 160 * 1024 * 1024;
/// `list_torrents` 请求 qB 的条数上限（引擎 `MAX_LIVE_ITEMS + 1`，用于判断是否截断）。
const LIST_TORRENTS_LIMIT: usize = 10_001;
/// qB 4.6 不支持 `includeFiles` 时逐种子回退 `/torrents/files` 的最大请求数预算。
const MAX_FALLBACK_FILE_REQUESTS: usize = 2_000;
/// 登录 Cookie 合并上限。
const MAX_LOGIN_COOKIE_PAIRS: usize = 16;
/// 登录 Cookie 合并后的总字节上限。
const MAX_LOGIN_COOKIE_BYTES: usize = 8_192;
/// 单个登录 Cookie 键值对的字节上限。
const MAX_LOGIN_COOKIE_PAIR_BYTES: usize = 4_096;

/// qBittorrent WebUI API v2 客户端。
pub struct QBittorrentClient {
    http: HttpClient,
    downloader_id: i64,
    base_url: String,
    username: String,
    password: Option<String>,
    timeout: Duration,
    state: std::sync::Arc<DownloaderControlState>,
    bypass_breaker: bool,
}

impl fmt::Debug for QBittorrentClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QBittorrentClient")
            .field("downloader_id", &self.downloader_id)
            .field("kind", &"qbittorrent")
            .field("username_configured", &!self.username.is_empty())
            .field("password_configured", &self.password.is_some())
            .finish()
    }
}

struct MultipartBody {
    content_type: String,
    bytes: Vec<u8>,
}

impl QBittorrentClient {
    /// 由已解密下载器记录构造客户端。
    pub fn new(http: HttpClient, record: &DownloaderRecord) -> Result<Self, ClientError> {
        if record.kind != DownloaderKind::Qbittorrent {
            return Err(ClientError::Config(
                "record is not a qbittorrent downloader".to_owned(),
            ));
        }
        let base_url = record.base_url.trim().trim_end_matches('/').to_owned();
        let parsed = Url::parse(&base_url)
            .map_err(|_| ClientError::Config("invalid qbittorrent base_url".to_owned()))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(ClientError::Config(
                "invalid qbittorrent base_url".to_owned(),
            ));
        }
        let state = http.downloader_controls().state(record);
        Ok(Self {
            http,
            downloader_id: record.id,
            base_url,
            username: record.username.clone().unwrap_or_default(),
            password: record.password.clone(),
            timeout: Duration::from_secs(record.timeout_secs.clamp(1, 300).unsigned_abs()),
            state,
            bypass_breaker: false,
        })
    }

    pub(crate) fn set_bypass_breaker(&mut self, value: bool) {
        self.bypass_breaker = value;
    }

    fn secret_strings(&self, extra: &[&str]) -> Vec<String> {
        let mut secrets: Vec<String> = Vec::new();
        if let Some(password) = self.password.as_deref().filter(|value| !value.is_empty()) {
            secrets.push(password.to_owned());
        }
        if let Some(cookie) = self.state.qb_cookie() {
            for segment in cookie.split("; ") {
                if !segment.trim().is_empty() {
                    secrets.push(segment.to_owned());
                }
            }
            secrets.push(cookie);
        }
        for value in extra {
            if !value.trim().is_empty() {
                secrets.push((*value).to_owned());
            }
        }
        secrets
    }

    fn endpoint(&self, path: &str) -> Result<Url, ClientError> {
        endpoint_url(&self.base_url, path)
    }

    async fn login_locked(&self) -> Result<(), ClientError> {
        let url = self.endpoint("/api/v2/auth/login")?;
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("username", &self.username)
            .append_pair("password", self.password.as_deref().unwrap_or(""))
            .finish();
        let content_type = "application/x-www-form-urlencoded";
        let headers = [("Content-Type", content_type)];
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let response = self
            .http
            .downloader_request(DownloaderHttpRequest {
                downloader_id: self.downloader_id,
                control: self.state.as_ref(),
                method: HttpMethod::Post,
                url: &url,
                headers: &headers,
                body: Some(form.as_bytes()),
                timeout: self.timeout,
                secrets: &secrets,
                bypass_breaker: self.bypass_breaker,
                max_response_bytes: None,
            })
            .await
            .map_err(|error| error.redact_secrets(&secrets))?;
        if matches!(response.status, 401 | 403) {
            self.state.mark_credentials_rejected();
            return Err(ClientError::AuthRejected(status_message(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent login",
            )));
        }
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent login",
            ));
        }
        let body = String::from_utf8_lossy(&response.body);
        let trimmed = body.trim();
        if trimmed.eq_ignore_ascii_case("Fails.") || trimmed.starts_with("Fails") {
            self.state.mark_credentials_rejected();
            return Err(ClientError::AuthRejected(
                "qBittorrent login rejected: invalid credentials".to_owned(),
            ));
        }
        let Some(cookie) = parse_login_cookies(&response.header_values("set-cookie")) else {
            return Err(ClientError::InvalidResponse(
                "qBittorrent login succeeded without a session cookie".to_owned(),
            ));
        };
        self.state.set_qb_cookie(cookie);
        Ok(())
    }

    async fn ensure_login(&self, failed_cookie: Option<&str>) -> Result<(), ClientError> {
        let _guard = self.state.lock_qb_login().await;
        if self.state.credentials_rejected() {
            return Err(ClientError::AuthRejected(
                "qBittorrent login rejected".to_owned(),
            ));
        }
        let current = self.state.qb_cookie();
        match failed_cookie {
            Some(failed) => {
                if current.as_deref().is_some_and(|cookie| cookie != failed) {
                    return Ok(());
                }
                self.state.clear_qb_cookie();
                self.login_locked().await
            }
            None => {
                if current.is_some() {
                    Ok(())
                } else {
                    self.login_locked().await
                }
            }
        }
    }

    async fn send(
        &self,
        method: HttpMethod,
        path: &str,
        form: Option<&[(&str, &str)]>,
        multipart: Option<&MultipartBody>,
        extra_secrets: &[&str],
    ) -> Result<DownloaderHttpResponse, ClientError> {
        self.send_with_limit(method, path, form, multipart, extra_secrets, None)
            .await
    }

    async fn send_with_limit(
        &self,
        method: HttpMethod,
        path: &str,
        form: Option<&[(&str, &str)]>,
        multipart: Option<&MultipartBody>,
        extra_secrets: &[&str],
        max_response_bytes: Option<usize>,
    ) -> Result<DownloaderHttpResponse, ClientError> {
        let url = self.endpoint(path)?;
        let mut relogin_attempts = 0_u8;
        loop {
            if self.state.qb_cookie().is_none() {
                self.ensure_login(None).await?;
            }
            let cookie = self.state.qb_cookie().ok_or_else(|| {
                ClientError::InvalidResponse("qBittorrent session is unavailable".to_owned())
            })?;
            let (content_type, body): (Option<String>, Option<Vec<u8>>) =
                if let Some(multipart) = multipart {
                    (
                        Some(multipart.content_type.clone()),
                        Some(multipart.bytes.clone()),
                    )
                } else if let Some(form) = form {
                    let encoded = url::form_urlencoded::Serializer::new(String::new())
                        .extend_pairs(form.iter().copied())
                        .finish();
                    (
                        Some("application/x-www-form-urlencoded".to_owned()),
                        Some(encoded.into_bytes()),
                    )
                } else {
                    (None, None)
                };
            let mut headers: Vec<(&str, &str)> = Vec::new();
            if let Some(content_type) = content_type.as_deref() {
                headers.push(("Content-Type", content_type));
            }
            headers.push(("Cookie", cookie.as_str()));
            let mut secrets_owned = self.secret_strings(extra_secrets);
            secrets_owned.push(cookie.clone());
            let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
            let response = self
                .http
                .downloader_request(DownloaderHttpRequest {
                    downloader_id: self.downloader_id,
                    control: self.state.as_ref(),
                    method,
                    url: &url,
                    headers: &headers,
                    body: body.as_deref(),
                    timeout: self.timeout,
                    secrets: &secrets,
                    bypass_breaker: self.bypass_breaker,
                    max_response_bytes,
                })
                .await
                .map_err(|error| error.redact_secrets(&secrets))?;
            if matches!(response.status, 401 | 403) && relogin_attempts == 0 {
                relogin_attempts = relogin_attempts.saturating_add(1);
                self.ensure_login(Some(&cookie)).await?;
                continue;
            }
            return Ok(response);
        }
    }

    /// `GET /api/v2/app/version`：返回版本号。
    pub async fn test_connection(&self) -> Result<String, ClientError> {
        let response = self
            .send(HttpMethod::Get, "/api/v2/app/version", None, None, &[])
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent version",
            ));
        }
        let version = String::from_utf8_lossy(&response.body).trim().to_owned();
        if version.is_empty() || version.chars().count() > 128 {
            return Err(ClientError::InvalidResponse(
                "qBittorrent returned an invalid version".to_owned(),
            ));
        }
        Ok(redact_exact_secrets(&version, &secrets))
    }

    fn add_fields(request: &AddTorrentRequest) -> Vec<(String, String)> {
        let mut fields: Vec<(String, String)> = Vec::new();
        if let Some(save_path) = request.save_path.as_deref().filter(|v| !v.is_empty()) {
            fields.push(("savepath".to_owned(), save_path.to_owned()));
        }
        if let Some(category) = request.category.as_deref().filter(|v| !v.is_empty()) {
            fields.push(("category".to_owned(), category.to_owned()));
        }
        if !request.tags.is_empty() {
            fields.push(("tags".to_owned(), request.tags.join(",")));
        }
        fields.push(("paused".to_owned(), request.paused.to_string()));
        fields.push(("stopped".to_owned(), request.paused.to_string()));
        if let Some(ratio) = request.ratio_limit {
            fields.push(("ratioLimit".to_owned(), format!("{ratio}")));
        }
        if let Some(minutes) = request.seeding_time_limit {
            fields.push(("seedingTimeLimit".to_owned(), minutes.to_string()));
        }
        if let Some(limit) = request.download_limit {
            fields.push(("dlLimit".to_owned(), qb_limit(limit)));
        }
        if let Some(limit) = request.upload_limit {
            fields.push(("upLimit".to_owned(), qb_limit(limit)));
        }
        fields
    }

    /// `POST /api/v2/torrents/add`：磁力链使用表单，`.torrent` 使用 multipart。
    pub async fn add_torrent(
        &self,
        request: &AddTorrentRequest,
    ) -> Result<DownloaderAddOutcome, ClientError> {
        let Some(source) = request.source.as_ref() else {
            return Err(ClientError::Config("torrent source is required".to_owned()));
        };
        let mut fields = Self::add_fields(request);
        let expected_hashes: Vec<String> = match source {
            TorrentSource::Link(link) => {
                fields.push(("urls".to_owned(), link.clone()));
                parse_magnet_infohashes_checked(link).map_err(ClientError::Config)?
            }
            TorrentSource::Torrent { bytes, .. } => parse_torrent(bytes)
                .ok()
                .map(|meta| {
                    let mut hashes = vec![meta.info_hash];
                    if let Some(v2) = meta.info_hash_v2 {
                        if !hashes.contains(&v2) {
                            hashes.push(v2);
                        }
                    }
                    hashes
                })
                .unwrap_or_default(),
        };
        let expected_hash = expected_hashes.first().cloned();
        if !expected_hashes.is_empty() {
            let preflight = match self.find_torrent_by_hashes(&expected_hashes).await? {
                Some(existing) => Some(existing),
                // 真实 qB 5.x 的 `hashes` 过滤只匹配 TorrentID：含 40 位 v1 的提交在过滤未命中时，
                // POST 前兜底一次 160 MiB 上限的未过滤预查，防止已迁移 hybrid 重复提交触发 merge_trackers。
                None if expected_hashes.iter().any(|hash| hash.len() == 40) => {
                    self.find_torrent_unfiltered(&expected_hashes).await?
                }
                None => None,
            };
            if let Some(existing) = preflight {
                return Ok(DownloaderAddOutcome {
                    info_hash: Some(existing.info_hash),
                    duplicate: true,
                    name: Some(existing.name),
                    info_hash_v1: existing.info_hash_v1,
                    info_hash_v2: existing.info_hash_v2,
                    has_metadata: existing.has_metadata,
                });
            }
        }
        let response = match source {
            TorrentSource::Link(_) => {
                let form_refs: Vec<(&str, &str)> = fields
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str()))
                    .collect();
                self.send(
                    HttpMethod::Post,
                    "/api/v2/torrents/add",
                    Some(&form_refs),
                    None,
                    &[],
                )
                .await?
            }
            TorrentSource::Torrent { bytes, filename } => {
                let safe_name = sanitize_filename(filename);
                let multipart =
                    build_multipart(&fields, Some(("torrents", &safe_name, bytes.as_slice())));
                self.send(
                    HttpMethod::Post,
                    "/api/v2/torrents/add",
                    None,
                    Some(&multipart),
                    &[],
                )
                .await?
            }
        };
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let body_text = String::from_utf8_lossy(&response.body);
        let trimmed = body_text.trim();
        let accepted = is_success(&response) && !trimmed.eq_ignore_ascii_case("Fails.");
        if accepted {
            if !expected_hashes.is_empty() {
                let added = match self.find_torrent_by_hashes(&expected_hashes).await? {
                    Some(found) => Some(found),
                    // 新建 btih-only hybrid 若在回查前就加载完元数据并迁到截断 v2，
                    // 未过滤回查拿回 canonical TorrentID，duplicate 固定为 false。
                    None if expected_hashes.iter().any(|hash| hash.len() == 40) => {
                        self.find_torrent_unfiltered(&expected_hashes).await?
                    }
                    None => None,
                };
                if let Some(added) = added {
                    return Ok(DownloaderAddOutcome {
                        info_hash: Some(added.info_hash),
                        duplicate: false,
                        name: Some(added.name),
                        info_hash_v1: added.info_hash_v1,
                        info_hash_v2: added.info_hash_v2,
                        has_metadata: added.has_metadata,
                    });
                }
            }
            return Ok(DownloaderAddOutcome {
                info_hash: expected_hash,
                duplicate: false,
                name: None,
                info_hash_v1: None,
                info_hash_v2: None,
                has_metadata: false,
            });
        }
        if matches!(response.status, 401 | 403) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent add",
            ));
        }
        if (is_success(&response) || response.status == 409) && !expected_hashes.is_empty() {
            if let Some(existing) = self.find_torrent_by_hashes(&expected_hashes).await? {
                return Ok(DownloaderAddOutcome {
                    info_hash: Some(existing.info_hash),
                    duplicate: true,
                    name: Some(existing.name),
                    info_hash_v1: existing.info_hash_v1,
                    info_hash_v2: existing.info_hash_v2,
                    has_metadata: existing.has_metadata,
                });
            }
            if expected_hashes.iter().any(|hash| hash.len() == 40) {
                if let Some(existing) = self.find_torrent_unfiltered(&expected_hashes).await? {
                    return Ok(DownloaderAddOutcome {
                        info_hash: Some(existing.info_hash),
                        duplicate: true,
                        name: Some(existing.name),
                        info_hash_v1: existing.info_hash_v1,
                        info_hash_v2: existing.info_hash_v2,
                        has_metadata: existing.has_metadata,
                    });
                }
            }
        }
        if is_success(&response) {
            Err(ClientError::InvalidResponse(
                "qBittorrent rejected the torrent".to_owned(),
            ))
        } else {
            Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent add",
            ))
        }
    }

    /// 按 info hash 精确预查（`GET /api/v2/torrents/info?hashes=<id1>|<id2>`）。
    ///
    /// 真实 qBittorrent 对已存在种子的 `POST /torrents/add` 响应可能为 `200 Ok.`（不暴露
    /// duplicate 信号）或 `Fails.`，因此必须在提交前预查，命中即返回 duplicate，避免绕过认领防护或修改既有任务。
    async fn find_torrent_by_hashes(
        &self,
        info_hashes: &[String],
    ) -> Result<Option<QbTorrentIdentity>, ClientError> {
        let normalized = normalize_known_hashes(info_hashes)?;
        if normalized.is_empty() {
            return Ok(None);
        }
        let ids = torrent_ids(&normalized);
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("hashes", &ids.join("|"))
            .finish();
        let path = format!("/api/v2/torrents/info?{query}");
        let Some(raw) = self.scan_torrent_at(&path, &normalized).await? else {
            return Ok(None);
        };
        Ok(self.identity_from_raw(&raw))
    }

    /// 仅在 `add_torrent` 纯 v1 磁力链回查未命中时使用，识别远端已迁移到截断 v2 的重复 hybrid。
    async fn find_torrent_unfiltered(
        &self,
        info_hashes: &[String],
    ) -> Result<Option<QbTorrentIdentity>, ClientError> {
        let normalized = normalize_known_hashes(info_hashes)?;
        if normalized.is_empty() {
            return Ok(None);
        }
        let Some(raw) = self
            .scan_torrent_at("/api/v2/torrents/info", &normalized)
            .await?
        else {
            return Ok(None);
        };
        Ok(self.identity_from_raw(&raw))
    }

    fn identity_from_raw(&self, raw: &QbTorrentRaw) -> Option<QbTorrentIdentity> {
        let info_hash = normalize_hash(&raw.hash)
            .or_else(|| normalize_hash(&raw.infohash_v1))
            .or_else(|| normalize_hash(&raw.infohash_v2))?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        Some(QbTorrentIdentity {
            info_hash,
            info_hash_v1: normalize_hash(&raw.infohash_v1),
            info_hash_v2: normalize_hash(&raw.infohash_v2),
            name: sanitize_output(&raw.name, &secrets, 512),
            has_metadata: raw_has_metadata(raw),
        })
    }

    /// 解析远端当前 TorrentID；查不到返回 [`ClientError::NotFound`]，绝不静默返回原 hash。
    pub async fn resolve_torrent_id(&self, torrent: &TorrentRef) -> Result<String, ClientError> {
        let hashes = torrent.known_hashes();
        match self.find_torrent_by_hashes(&hashes).await? {
            Some(existing) => Ok(existing.info_hash),
            None => Err(ClientError::NotFound(
                "qBittorrent torrent not found".to_owned(),
            )),
        }
    }

    /// 按 160 MiB 上限读取列表响应，反序列化阶段只保留唯一匹配项，其余元素以 `IgnoredAny` 跳过。
    async fn scan_torrent_at(
        &self,
        path: &str,
        hashes: &[String],
    ) -> Result<Option<QbTorrentRaw>, ClientError> {
        let response = self
            .send_with_limit(
                HttpMethod::Get,
                path,
                None,
                None,
                &[],
                Some(MAX_TORRENT_INFO_RESPONSE_BYTES),
            )
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent list",
            ));
        }
        let mut deserializer = serde_json::Deserializer::from_slice(&response.body);
        let matched = deserializer
            .deserialize_seq(QbTorrentRawScan { hashes })
            .map_err(|error| {
                ClientError::InvalidResponse(format!("qBittorrent returned invalid json: {error}"))
            })?;
        deserializer.end().map_err(|error| {
            ClientError::InvalidResponse(format!("qBittorrent returned invalid json: {error}"))
        })?;
        Ok(matched)
    }

    async fn fetch_torrent_info_raw(&self, path: &str) -> Result<Vec<QbTorrentRaw>, ClientError> {
        let response = self
            .send_with_limit(
                HttpMethod::Get,
                path,
                None,
                None,
                &[],
                Some(MAX_TORRENT_INFO_RESPONSE_BYTES),
            )
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent list",
            ));
        }
        serde_json::from_slice(&response.body).map_err(|error| {
            ClientError::InvalidResponse(format!("qBittorrent returned invalid json: {error}"))
        })
    }

    async fn fetch_torrent_files(
        &self,
        torrent_id: &str,
    ) -> Result<(Vec<TorrentFileEntry>, usize), ClientError> {
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("hash", torrent_id)
            .finish();
        let path = format!("/api/v2/torrents/files?{encoded}");
        let response = self.send(HttpMethod::Get, &path, None, None, &[]).await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent files",
            ));
        }
        let raw: Vec<QbFileRaw> = serde_json::from_slice(&response.body).map_err(|error| {
            ClientError::InvalidResponse(format!("qBittorrent returned invalid file list: {error}"))
        })?;
        files_from_raw(raw)
    }

    fn detail_from_raw(
        item: QbTorrentRaw,
        hash: String,
        files: Vec<TorrentFileEntry>,
        raw_file_count: usize,
        secrets: &[&str],
    ) -> TorrentDetail {
        let progress = if item.progress.is_finite() {
            item.progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let state = sanitize_output(&item.state, secrets, 64);
        let state = if state.is_empty() {
            if progress >= 1.0 {
                "completed".to_owned()
            } else {
                "downloading".to_owned()
            }
        } else {
            state
        };
        let is_downloading = matches!(
            state.as_str(),
            "downloading"
                | "metaDL"
                | "forcedMetaDL"
                | "queuedDL"
                | "stalledDL"
                | "checkingDL"
                | "forcedDL"
                | "pausedDL"
                | "stoppedDL"
                | "allocating"
                | "checkingResumeData"
                | "moving"
                | "checkingUP"
        );
        let is_complete = progress >= 1.0;
        // pausedUP/stoppedUP 已完成但处于暂停，不属于正在做种；也不计入 is_downloading。
        let is_seeding = is_complete
            && !is_downloading
            && !matches!(state.as_str(), "pausedUP" | "stoppedUP")
            && state != "error"
            && state != "missingFiles";
        TorrentDetail {
            hash,
            name: sanitize_output(&item.name, secrets, 512),
            state,
            progress,
            total_size_bytes: qb_total_size(item.total_size, item.size),
            ratio: qb_ratio(item.ratio).0,
            ratio_infinite: qb_ratio(item.ratio).1,
            seeding_time_secs: item.seeding_time.max(0).unsigned_abs(),
            save_path: sanitize_output(&item.save_path, secrets, 1024),
            is_downloading,
            is_seeding,
            is_complete,
            files,
            raw_file_count,
        }
    }

    /// `GET /api/v2/torrents/info?includeFiles=true`：全部种子详情。
    ///
    /// qB 5.2+/5.3+ 在 info 响应内联 `files`（`Some`，含空数组）；4.6 不返回该字段（`None`），
    /// 自动回退 4 路并发 `/api/v2/torrents/files`。两条路径共用同一 `SnapshotBudget` 与
    /// 单种子文件数上限，超限 fail-closed。
    pub async fn list_torrent_details(&self) -> Result<Vec<TorrentDetail>, ClientError> {
        let raw = self
            .fetch_torrent_info_raw("/api/v2/torrents/info?includeFiles=true")
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let mut budget = SnapshotBudget::new();
        let mut details = Vec::new();
        let mut fallback: Vec<(String, String, QbTorrentRaw)> = Vec::new();
        for mut item in raw {
            let Some(hash) = normalize_hash(&item.hash) else {
                continue;
            };
            if let Some(files_raw) = item.files.take() {
                let (files, raw_file_count) = files_from_raw(files_raw)?;
                let detail = Self::detail_from_raw(item, hash, files, raw_file_count, &secrets);
                budget.try_add_detail(&detail)?;
                details.push(detail);
            } else if item.has_metadata == Some(false)
                || matches!(item.state.as_str(), "metaDL" | "forcedMetaDL")
            {
                // 尚未加载元数据的磁力链没有文件列表，直接记空并跳过无意义的 `/torrents/files` 回退。
                let detail = Self::detail_from_raw(item, hash, Vec::new(), 0, &secrets);
                budget.try_add_detail(&detail)?;
                details.push(detail);
            } else {
                let torrent_id = item.hash.clone();
                fallback.push((torrent_id, hash, item));
            }
        }
        if fallback.is_empty() {
            return Ok(details);
        }
        if fallback.len() > MAX_FALLBACK_FILE_REQUESTS {
            return Err(ClientError::SnapshotLimit {
                limit: "fallback file requests",
            });
        }
        // 按种子数量放宽总预算（每轮 4 路并发 × 单请求超时），并受硬上界约束。
        let rounds = fallback.len().div_ceil(4).saturating_add(1);
        let timeout = self
            .timeout
            .saturating_mul(u32::try_from(rounds).unwrap_or(u32::MAX))
            .min(Duration::from_secs(MAX_SNAPSHOT_TIMEOUT_SECS));
        let this = self;
        let snapshot = tokio::time::timeout(timeout, async {
            let mut stream = futures_util::stream::iter(fallback.into_iter().map(
                |(torrent_id, hash, item)| async move {
                    let (files, raw_file_count) = this.fetch_torrent_files(&torrent_id).await?;
                    Ok::<_, ClientError>((item, hash, files, raw_file_count))
                },
            ))
            .buffer_unordered(4);
            while let Some(result) = stream.next().await {
                let (item, hash, files, raw_file_count) = result?;
                let detail = Self::detail_from_raw(item, hash, files, raw_file_count, &secrets);
                budget.try_add_detail(&detail)?;
                details.push(detail);
            }
            Ok::<(), ClientError>(())
        })
        .await;
        match snapshot {
            Ok(result) => {
                result?;
                Ok(details)
            }
            Err(_) => Err(ClientError::Timeout(
                "qBittorrent file snapshot budget exhausted".to_owned(),
            )),
        }
    }

    /// 按全部已知 hash 过滤读取唯一匹配的原始种子（单次 `hashes=id1|id2` 查询，无未过滤回退）。
    async fn fetch_torrent_raw(
        &self,
        torrent: &TorrentRef,
    ) -> Result<Option<QbTorrentRaw>, ClientError> {
        let known = torrent.known_hashes();
        let normalized = normalize_known_hashes(&known)?;
        if normalized.is_empty() {
            return Ok(None);
        }
        let ids = torrent_ids(&normalized);
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("hashes", &ids.join("|"))
            .finish();
        self.scan_torrent_at(&format!("/api/v2/torrents/info?{query}"), &normalized)
            .await
    }

    /// 查询单个种子实时详情；按 hashes 过滤，找不到返回 `Ok(None)`。
    pub async fn get_torrent_detail(
        &self,
        info_hash: &str,
    ) -> Result<Option<TorrentDetail>, ClientError> {
        let Some(item) = self
            .fetch_torrent_raw(&TorrentRef::new(info_hash, None))
            .await?
        else {
            return Ok(None);
        };
        let Some(hash) = normalize_hash(&item.hash) else {
            return Ok(None);
        };
        let torrent_id = item.hash.clone();
        let (files, raw_file_count) = self.fetch_torrent_files(&torrent_id).await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        Ok(Some(Self::detail_from_raw(
            item,
            hash,
            files,
            raw_file_count,
            &secrets,
        )))
    }

    /// `GET /api/v2/torrents/info`：归一化列表（最多请求 `MAX_LIVE_ITEMS + 1` 条用于判断截断）。
    pub async fn list_torrents(&self) -> Result<Vec<DownloaderTorrent>, ClientError> {
        self.list_torrents_at(&format!(
            "/api/v2/torrents/info?limit={LIST_TORRENTS_LIMIT}"
        ))
        .await
    }

    async fn list_torrents_at(&self, path: &str) -> Result<Vec<DownloaderTorrent>, ClientError> {
        let response = self
            .send_with_limit(
                HttpMethod::Get,
                path,
                None,
                None,
                &[],
                Some(MAX_TORRENT_INFO_RESPONSE_BYTES),
            )
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent list",
            ));
        }
        let raw: Vec<QbTorrentRaw> = serde_json::from_slice(&response.body).map_err(|error| {
            ClientError::InvalidResponse(format!("qBittorrent returned invalid json: {error}"))
        })?;
        let mut torrents = Vec::with_capacity(raw.len());
        for item in raw.into_iter() {
            let Some(info_hash) = normalize_hash(&item.hash) else {
                continue;
            };
            let progress = if item.progress.is_finite() {
                item.progress.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let status = map_state(&item.state, progress);
            let size_bytes = qb_total_size(item.total_size, item.size);
            let downloaded_bytes = ((size_bytes as f64) * progress).round() as u64;
            let name = sanitize_output(&item.name, &secrets, 512);
            let save_path = sanitize_output(&item.save_path, &secrets, 1024);
            let category = if item.category.is_empty() {
                None
            } else {
                Some(sanitize_output(&item.category, &secrets, 128))
            };
            let tags = item
                .tags
                .split(',')
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .take(64)
                .map(|tag| sanitize_output(tag, &secrets, 128))
                .collect();
            let error = if status == DownloadStatus::Failed {
                Some(format!(
                    "qBittorrent state: {}",
                    sanitize_output(&item.state, &secrets, 64)
                ))
            } else {
                None
            };
            let has_metadata = raw_has_metadata(&item);
            torrents.push(DownloaderTorrent {
                info_hash,
                info_hash_v1: normalize_hash(&item.infohash_v1),
                info_hash_v2: normalize_hash(&item.infohash_v2),
                has_metadata,
                name,
                status,
                progress,
                download_speed: item.dlspeed,
                upload_speed: item.upspeed,
                eta: if item.eta < 0 || item.eta >= 8_640_000 {
                    None
                } else {
                    Some(item.eta.unsigned_abs())
                },
                size_bytes,
                downloaded_bytes,
                save_path,
                category,
                tags,
                ratio: qb_ratio(item.ratio).0,
                ratio_infinite: qb_ratio(item.ratio).1,
                seeds: item.num_seeds,
                peers: item.num_leechs,
                added_on: item.added_on.filter(|value| *value > 0),
                completion_on: item.completion_on.filter(|value| *value > 0),
                error,
                download_limit: item.dl_limit.filter(|value| *value > 0).map(|v| v as u64),
                upload_limit: item.up_limit.filter(|value| *value > 0).map(|v| v as u64),
                download_limit_blocked: false,
                upload_limit_blocked: false,
            });
        }
        Ok(torrents)
    }

    async fn action_with_fallback(
        &self,
        primary: &str,
        fallback: &str,
        info_hash: &str,
    ) -> Result<(), ClientError> {
        let form = [("hashes", info_hash)];
        let response = self
            .send(HttpMethod::Post, primary, Some(&form), None, &[])
            .await?;
        let response = if response.status == 404 {
            self.send(HttpMethod::Post, fallback, Some(&form), None, &[])
                .await?
        } else {
            response
        };
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if is_success(&response) {
            Ok(())
        } else {
            Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent action",
            ))
        }
    }

    async fn fetch_preferences(&self) -> Result<QbPreferencesRaw, ClientError> {
        let response = self
            .send(HttpMethod::Get, "/api/v2/app/preferences", None, None, &[])
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent preferences",
            ));
        }
        serde_json::from_slice(&response.body).map_err(|error| {
            ClientError::InvalidResponse(format!(
                "qBittorrent returned invalid preferences: {error}"
            ))
        })
    }

    /// 暂停种子（先按 `hashes=id1|id2` 确认存在，优先 `/pause`，404 时回退 `/stop`）。
    /// 返回远端当前 TorrentID，供调用方同步本地任务键。
    pub async fn pause(&self, torrent: &TorrentRef) -> Result<String, ClientError> {
        let current = self
            .fetch_torrent_raw(torrent)
            .await?
            .ok_or_else(|| ClientError::NotFound("qBittorrent torrent not found".to_owned()))?;
        let current_hash = raw_info_hash(&current)?;
        let hashes = action_hashes(torrent, &current)?;
        self.action_with_fallback("/api/v2/torrents/pause", "/api/v2/torrents/stop", &hashes)
            .await?;
        Ok(current_hash)
    }

    /// 恢复种子（先按 `hashes=id1|id2` 确认存在，优先 `/resume`，404 时回退 `/start`）。
    /// 返回远端当前 TorrentID，供调用方同步本地任务键。
    pub async fn resume(&self, torrent: &TorrentRef) -> Result<String, ClientError> {
        let current = self
            .fetch_torrent_raw(torrent)
            .await?
            .ok_or_else(|| ClientError::NotFound("qBittorrent torrent not found".to_owned()))?;
        let current_hash = raw_info_hash(&current)?;
        let hashes = action_hashes(torrent, &current)?;
        self.action_with_fallback("/api/v2/torrents/resume", "/api/v2/torrents/start", &hashes)
            .await?;
        Ok(current_hash)
    }

    async fn fetch_speed_limits_mode(&self) -> Result<bool, ClientError> {
        let response = self
            .send(
                HttpMethod::Get,
                "/api/v2/transfer/speedLimitsMode",
                None,
                None,
                &[],
            )
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent speed limits mode",
            ));
        }
        match std::str::from_utf8(&response.body).map(str::trim) {
            Ok("1") => Ok(true),
            Ok("0") => Ok(false),
            _ => Err(ClientError::InvalidResponse(
                "qBittorrent returned invalid speed limits mode".to_owned(),
            )),
        }
    }

    async fn fetch_transfer_info(&self) -> Result<QbTransferInfoRaw, ClientError> {
        let response = self
            .send(HttpMethod::Get, "/api/v2/transfer/info", None, None, &[])
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if !is_success(&response) {
            return Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent transfer info",
            ));
        }
        serde_json::from_slice(&response.body).map_err(|error| {
            ClientError::InvalidResponse(format!(
                "qBittorrent returned invalid transfer info: {error}"
            ))
        })
    }

    /// 将期望限速量化为 qBittorrent 实际可设置的有效字节/秒。
    ///
    /// `app/preferences` 的 `up_limit`/`dl_limit` 是字节/秒，但内部以 1 KiB（1024 字节）
    /// 存储并向下取整（非零至少 1 KiB）；上限受 API `toInt()` 约束。
    #[must_use]
    pub fn quantize_limit(bytes: u64) -> u64 {
        const MAX: u64 = (i32::MAX as u64 / 1024) * 1024;
        if bytes == 0 {
            0
        } else {
            ((bytes / 1024).max(1) * 1024).min(MAX)
        }
    }

    /// 一次读取传输快照：先读 transfer/info 的实时速度，最后读 preferences 的常规/备用
    /// 限速与风险开关。限速是随后写入决策的依据，读得越晚越不容易用旧值覆盖用户刚改的限速。
    pub async fn transfer_snapshot(&self) -> Result<TransferSnapshot, ClientError> {
        let info = self.fetch_transfer_info().await?;
        let prefs = self.fetch_preferences().await?;
        let alt_speed_enabled = self.fetch_speed_limits_mode().await?;
        let mut bypass_risks = Vec::new();
        if prefs.limit_utp_rate == Some(false) {
            bypass_risks.push(QB_UTP_RATE_NOT_LIMITED.to_owned());
        }
        if prefs.limit_tcp_overhead == Some(false) {
            bypass_risks.push(QB_TCP_OVERHEAD_NOT_LIMITED.to_owned());
        }
        Ok(TransferSnapshot {
            upload: DirectionSnapshot {
                regular: qb_preference_limit(prefs.up_limit),
                alt: qb_preference_limit(prefs.alt_up_limit),
                speed_bps: qb_non_negative(info.up_info_speed),
            },
            download: DirectionSnapshot {
                regular: qb_preference_limit(prefs.dl_limit),
                alt: qb_preference_limit(prefs.alt_dl_limit),
                speed_bps: qb_non_negative(info.dl_info_speed),
            },
            bypass_risks,
            utp_rate_limited: prefs.limit_utp_rate,
            tcp_overhead_limited: prefs.limit_tcp_overhead,
            alt_speed_enabled,
        })
    }

    /// 通过一次 `app/setPreferences` 写入四通道限速（字节/秒，0 为不限速）。
    pub async fn set_global_transfer_limits(
        &self,
        writes: [Option<SpeedLimit>; 4],
    ) -> Result<(), ClientError> {
        let mut preferences = serde_json::Map::new();
        for (key, update) in ["up_limit", "dl_limit", "alt_up_limit", "alt_dl_limit"]
            .into_iter()
            .zip(writes)
        {
            if let Some(update) = update {
                preferences.insert(
                    key.to_owned(),
                    json!(Self::quantize_limit(update.limit_cap().unwrap_or(0))),
                );
            }
        }
        if preferences.is_empty() {
            return Ok(());
        }
        let payload = serde_json::Value::Object(preferences).to_string();
        let form = [("json", payload.as_str())];
        self.post_form_labeled(
            "/api/v2/app/setPreferences",
            &form,
            "qBittorrent preferences",
        )
        .await
    }

    /// 删除种子。
    ///
    /// 已知双编号时直接携带全部 40 位 ID；
    /// 若只有单个 64 位 v2 且无别名，先按过滤查询校验远端 `infohash_v2` 完整一致，防止前缀误删无关种子；
    /// 若只有单个 40 位 v1 且未记录别名，先查过滤结果，未命中时回退一次 160 MiB 扫描识别已迁移 hybrid。
    /// 确认远端不存在时保持幂等返回 `Ok(())`。
    pub async fn delete(
        &self,
        torrent: &TorrentRef,
        delete_files: bool,
    ) -> Result<(), ClientError> {
        let hashes = if torrent.alternate_hash.is_none() && torrent.info_hash.len() == 64 {
            let Some(current) = self.fetch_torrent_raw(torrent).await? else {
                return Ok(());
            };
            action_hashes(torrent, &current)?
        } else if torrent.alternate_hash.is_none() && torrent.info_hash.len() == 40 {
            if let Some(current) = self.fetch_torrent_raw(torrent).await? {
                action_hashes(torrent, &current)?
            } else {
                let normalized = normalize_known_hashes(&torrent.known_hashes())?;
                if let Some(current) = self
                    .scan_torrent_at("/api/v2/torrents/info", &normalized)
                    .await?
                {
                    action_hashes(torrent, &current)?
                } else {
                    // 确认远端确实不存在（含未命中任何已迁移 hybrid），保持删除幂等成功。
                    return Ok(());
                }
            }
        } else {
            torrent_hashes_param(torrent)?
        };
        let delete_value = if delete_files { "true" } else { "false" };
        let form = [("hashes", hashes.as_str()), ("deleteFiles", delete_value)];
        let response = self
            .send(
                HttpMethod::Post,
                "/api/v2/torrents/delete",
                Some(&form),
                None,
                &[],
            )
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if is_success(&response)
            && !String::from_utf8_lossy(&response.body)
                .trim()
                .to_ascii_lowercase()
                .starts_with("fails")
        {
            Ok(())
        } else {
            Err(status_error(
                response.status,
                &response.body,
                &secrets,
                "qBittorrent delete",
            ))
        }
    }

    async fn post_form(&self, path: &str, form: &[(&str, &str)]) -> Result<(), ClientError> {
        self.post_form_labeled(path, form, "qBittorrent update")
            .await
    }

    async fn post_form_labeled(
        &self,
        path: &str,
        form: &[(&str, &str)],
        label: &str,
    ) -> Result<(), ClientError> {
        let response = self
            .send(HttpMethod::Post, path, Some(form), None, &[])
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        if is_success(&response) {
            Ok(())
        } else {
            Err(status_error(
                response.status,
                &response.body,
                &secrets,
                label,
            ))
        }
    }

    /// 更新限速/分类/标签/分享率/保存路径。
    ///
    /// 前置只发一次 `GET /api/v2/torrents/info?hashes=id1|id2`：同时完成存在性校验、
    /// 远端别名补齐、读取当前标签计算差集、读取当前分享率字段保真；随后所有动作
    /// POST 都直接携带全部已知 40 位 ID（含远端 `infohash_v1`/`infohash_v2`）。
    pub async fn update(
        &self,
        torrent: &TorrentRef,
        update: &DownloaderTaskUpdate,
    ) -> Result<String, ClientError> {
        let current = self
            .fetch_torrent_raw(torrent)
            .await?
            .ok_or_else(|| ClientError::NotFound("qBittorrent torrent not found".to_owned()))?;
        let current_hash = raw_info_hash(&current)?;
        let hashes = action_hashes(torrent, &current)?;
        let hashes_ref = hashes.as_str();
        // 先写分类（真实 qB 对不存在的分类返回 409，自动创建分类后重试一次），
        // 避免分类名非法时已经先写完限速造成远端部分更新。
        if let Some(category) = update.category.as_deref() {
            let form = [("hashes", hashes_ref), ("category", category)];
            match self.post_form("/api/v2/torrents/setCategory", &form).await {
                Ok(()) => {}
                Err(ClientError::Status { status: 409, .. }) if !category.is_empty() => {
                    let create_form = [("category", category), ("savePath", "")];
                    match self
                        .post_form("/api/v2/torrents/createCategory", &create_form)
                        .await
                    {
                        Ok(()) | Err(ClientError::Status { status: 409, .. }) => {}
                        Err(err) => return Err(err),
                    }
                    self.post_form("/api/v2/torrents/setCategory", &form)
                        .await?;
                }
                Err(err) => return Err(err),
            }
        }
        if let Some(limit) = update.download_limit {
            let value = qb_limit(limit);
            let form = [("hashes", hashes_ref), ("limit", value.as_str())];
            self.post_form("/api/v2/torrents/setDownloadLimit", &form)
                .await?;
        }
        if let Some(limit) = update.upload_limit {
            let value = qb_limit(limit);
            let form = [("hashes", hashes_ref), ("limit", value.as_str())];
            self.post_form("/api/v2/torrents/setUploadLimit", &form)
                .await?;
        }
        if let Some(raw_tags) = update.tags.as_ref() {
            let mut tags: Vec<&str> = Vec::with_capacity(raw_tags.len());
            for tag in raw_tags {
                let trimmed = tag.trim();
                if !trimmed.is_empty() && !tags.contains(&trimmed) {
                    tags.push(trimmed);
                }
            }
            let current_tags = parse_tag_list(&current.tags);
            let to_add: Vec<&str> = tags
                .iter()
                .copied()
                .filter(|tag| !current_tags.iter().any(|existing| existing == tag))
                .collect();
            let to_remove: Vec<&str> = current_tags
                .iter()
                .map(String::as_str)
                .filter(|tag| !tags.contains(tag))
                .collect();
            if has_untrimmed_legacy_tag(&current.tags) {
                // 旧版含逗号/前导空格的 qB 4.6 标签无法被按名 `removeTags` 删掉；
                // 清空全部标签（空 tags 触发 qB `removeAllTags`）再写回目标集合。
                // 若后续 `addTags` 失败，尽力恢复原有清洗后标签，避免标签全空。
                let form = [("hashes", hashes_ref), ("tags", "")];
                self.post_form("/api/v2/torrents/removeTags", &form).await?;
                if !tags.is_empty() {
                    let joined = tags.join(",");
                    let form = [("hashes", hashes_ref), ("tags", joined.as_str())];
                    if let Err(err) = self.post_form("/api/v2/torrents/addTags", &form).await {
                        if !current_tags.is_empty() {
                            let restore = current_tags.join(",");
                            let restore_form = [("hashes", hashes_ref), ("tags", restore.as_str())];
                            let _ = self
                                .post_form("/api/v2/torrents/addTags", &restore_form)
                                .await;
                        }
                        return Err(err);
                    }
                }
            } else {
                if !to_add.is_empty() {
                    let joined = to_add.join(",");
                    let form = [("hashes", hashes_ref), ("tags", joined.as_str())];
                    self.post_form("/api/v2/torrents/addTags", &form).await?;
                }
                if !to_remove.is_empty() {
                    let joined = to_remove.join(",");
                    let form = [("hashes", hashes_ref), ("tags", joined.as_str())];
                    self.post_form("/api/v2/torrents/removeTags", &form).await?;
                }
            }
        }
        if update.ratio_limit.is_some() || update.seeding_time_limit.is_some() {
            let ratio = update
                .ratio_limit
                .or(current.ratio_limit)
                .unwrap_or(-2.0)
                .to_string();
            let seeding = update
                .seeding_time_limit
                .map(|value| i64::try_from(value).unwrap_or(i64::MAX))
                .or(current.seeding_time_limit)
                .unwrap_or(-2)
                .to_string();
            let inactive = current
                .inactive_seeding_time_limit
                .unwrap_or(-2)
                .to_string();
            let action = current
                .share_limit_action
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Default".to_owned());
            let mode = current
                .share_limits_mode
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Default".to_owned());
            let form = [
                ("hashes", hashes_ref),
                ("ratioLimit", ratio.as_str()),
                ("seedingTimeLimit", seeding.as_str()),
                ("inactiveSeedingTimeLimit", inactive.as_str()),
                ("shareLimitAction", action.as_str()),
                ("shareLimitsMode", mode.as_str()),
            ];
            self.post_form("/api/v2/torrents/setShareLimits", &form)
                .await?;
        }
        if let Some(location) = update
            .save_path
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let form = [("hashes", hashes_ref), ("location", location)];
            self.post_form("/api/v2/torrents/setLocation", &form)
                .await?;
        }
        Ok(current_hash)
    }
}

/// qBittorrent 无限分享率：5.0+ 返回负有限值（`-1`），4.6 返回精确哨兵 `MAX_RATIO = 9999`。
fn qb_ratio(raw: f64) -> (f64, bool) {
    if raw.is_finite() && (raw < 0.0 || raw == 9999.0) {
        (0.0, true)
    } else if raw.is_finite() {
        (raw, false)
    } else {
        (0.0, false)
    }
}

/// qB 5.3.2 将 `i32::MAX`（2_147_483_647）视为不限速（存成 0），底层防御上限取 `i32::MAX - 1`。
fn qb_limit(limit: u64) -> String {
    let limit = limit.min(i32::MAX as u64 - 1);
    if limit == 0 {
        "-1".to_owned()
    } else {
        limit.to_string()
    }
}

/// 负值/0 视为不限速（enabled=false, bytes=0）。
fn qb_preference_limit(raw: Option<i64>) -> SpeedLimit {
    match raw {
        Some(value) if value > 0 => SpeedLimit {
            bytes: value.unsigned_abs(),
            enabled: true,
        },
        _ => SpeedLimit::default(),
    }
}

fn qb_non_negative(value: i64) -> u64 {
    value.max(0).unsigned_abs()
}

fn qb_total_size(total_size: i64, size: u64) -> u64 {
    match qb_non_negative(total_size) {
        0 => size,
        total => total,
    }
}

fn map_state(state: &str, progress: f64) -> DownloadStatus {
    match state {
        "error" | "missingFiles" => DownloadStatus::Failed,
        "pausedDL" | "pausedUP" | "stoppedDL" | "stoppedUP" => DownloadStatus::Paused,
        "uploading" | "stalledUP" | "queuedUP" | "forcedUP" => DownloadStatus::Seeding,
        "downloading" | "metaDL" | "forcedMetaDL" | "queuedDL" | "stalledDL" | "checkingDL"
        | "forcedDL" | "allocating" | "checkingResumeData" | "moving" | "checkingUP" => {
            DownloadStatus::Downloading
        }
        _ => {
            if progress >= 1.0 {
                DownloadStatus::Completed
            } else {
                DownloadStatus::Queued
            }
        }
    }
}

fn sanitize_output(raw: &str, secrets: &[&str], max_chars: usize) -> String {
    let redacted = redact_exact_secrets(raw, secrets);
    let cleaned: String = redacted
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(max_chars)
        .collect();
    cleaned.trim().to_owned()
}

fn build_multipart(
    fields: &[(String, String)],
    file: Option<(&str, &str, &[u8])>,
) -> MultipartBody {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    loop {
        let counter = BOUNDARY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let boundary = format!("----OmniPilotBoundary{nanos:x}{counter:x}");
        let boundary_bytes = boundary.as_bytes();
        let collision = fields.iter().any(|(_, value)| {
            value
                .as_bytes()
                .windows(boundary_bytes.len())
                .any(|window| window == boundary_bytes)
        }) || file.is_some_and(|(_, _, bytes)| {
            bytes
                .windows(boundary_bytes.len())
                .any(|window| window == boundary_bytes)
        });
        if collision {
            continue;
        }
        let mut bytes = Vec::new();
        for (name, value) in fields {
            bytes.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                    .as_bytes(),
            );
            bytes.extend_from_slice(value.as_bytes());
            bytes.extend_from_slice(b"\r\n");
        }
        if let Some((name, filename, data)) = file {
            bytes.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/x-bittorrent\r\n\r\n"
                )
                .as_bytes(),
            );
            bytes.extend_from_slice(data);
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        return MultipartBody {
            content_type: format!("multipart/form-data; boundary={boundary}"),
            bytes,
        };
    }
}

struct QbTorrentIdentity {
    info_hash: String,
    info_hash_v1: Option<String>,
    info_hash_v2: Option<String>,
    name: String,
    has_metadata: bool,
}

struct QbTorrentRawScan<'a> {
    hashes: &'a [String],
}

impl<'de> Visitor<'de> for QbTorrentRawScan<'_> {
    type Value = Option<QbTorrentRaw>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON array of qBittorrent torrent objects")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut matched = None;
        while let Some(item) = seq.next_element::<QbTorrentRaw>()? {
            if matched.is_none() && raw_matches_hashes(&item, self.hashes) {
                matched = Some(item);
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                break;
            }
        }
        Ok(matched)
    }
}

fn raw_matches_hashes(item: &QbTorrentRaw, hashes: &[String]) -> bool {
    let hash = normalize_hash(&item.hash);
    let v1 = normalize_hash(&item.infohash_v1);
    let v2 = normalize_hash(&item.infohash_v2);
    hashes.iter().any(|candidate| {
        hash.as_deref() == Some(candidate.as_str())
            || v1.as_deref() == Some(candidate.as_str())
            || v2.as_deref() == Some(candidate.as_str())
            || (candidate.len() == 40
                && v2.as_deref().is_some_and(|value| {
                    value.len() == 64 && value.starts_with(candidate.as_str())
                }))
    })
}

/// 规范化全部已知 hash（跳过空值；非法非空值返回配置错误）。
fn normalize_known_hashes(hashes: &[String]) -> Result<Vec<String>, ClientError> {
    let mut normalized = Vec::new();
    for raw in hashes {
        if raw.trim().is_empty() {
            continue;
        }
        let Some(hash) = normalize_hash(raw) else {
            return Err(ClientError::Config(
                "invalid info hash for qBittorrent lookup".to_owned(),
            ));
        };
        if !normalized.contains(&hash) {
            normalized.push(hash);
        }
    }
    Ok(normalized)
}

/// 将已知 hash 归一化为 qB 的 40 位 TorrentID（64 位 v2 取前 40 位），小写去重。
fn torrent_ids(hashes: &[String]) -> Vec<String> {
    let mut ids = Vec::new();
    for hash in hashes {
        let id = if hash.len() == 64 {
            hash[..40].to_owned()
        } else {
            hash.clone()
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

fn torrent_hashes_param(torrent: &TorrentRef) -> Result<String, ClientError> {
    let normalized = normalize_known_hashes(&torrent.known_hashes())?;
    let ids = torrent_ids(&normalized);
    if ids.is_empty() {
        return Err(ClientError::Config(
            "invalid info hash for qBittorrent lookup".to_owned(),
        ));
    }
    Ok(ids.join("|"))
}

fn raw_has_metadata(raw: &QbTorrentRaw) -> bool {
    raw.has_metadata.unwrap_or_else(|| {
        qb_total_size(raw.total_size, raw.size) > 0
            && !matches!(raw.state.as_str(), "metaDL" | "forcedMetaDL")
    })
}

fn action_hashes(torrent: &TorrentRef, current: &QbTorrentRaw) -> Result<String, ClientError> {
    let mut known = torrent.known_hashes();
    known.push(current.hash.clone());
    // 仅当远端已加载真实元数据时才并入远端 `infohash_v1`/`infohash_v2`，
    // 防止未校验元数据的伪造 hybrid 磁力链把他人 TorrentID 注入动作 `hashes=` 参数。
    if raw_has_metadata(current) {
        known.push(current.infohash_v1.clone());
        known.push(current.infohash_v2.clone());
    }
    let normalized = normalize_known_hashes(&known)?;
    let ids = torrent_ids(&normalized);
    if ids.is_empty() {
        return Err(ClientError::Config(
            "invalid info hash for qBittorrent lookup".to_owned(),
        ));
    }
    Ok(ids.join("|"))
}

fn raw_info_hash(raw: &QbTorrentRaw) -> Result<String, ClientError> {
    normalize_hash(&raw.hash)
        .or_else(|| normalize_hash(&raw.infohash_v1))
        .or_else(|| normalize_hash(&raw.infohash_v2))
        .ok_or_else(|| {
            ClientError::InvalidResponse("qBittorrent returned an invalid info hash".to_owned())
        })
}

fn parse_tag_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

/// 检测 qB 返回的标签串是否含前导/尾随空白的旧版脏标签（例如 qB 4.6 存成 `"hd,  zh"` 或 `" zh"`）。
/// qB 序列化标签时使用 `", "` 拼接，因此按 `", "` 切分后若任意非空段仍带首尾空白即为旧版脏标签。
fn has_untrimmed_legacy_tag(raw: &str) -> bool {
    raw.split(", ")
        .filter(|part| !part.trim().is_empty())
        .any(|part| part != part.trim())
}

/// 解析登录响应的全部 `Set-Cookie`。
///
/// 若存在 `QBT_SID_*`（不区分大小写）前缀则只用官方 Cookie（防反代 `SID` 干扰）；
/// 否则保留首个合法 `SID`（防反代后置追加 `SID` 覆盖，并豁免截断淘汰），
/// 同时合并其余自定义 Cookie（同名后者覆盖并移至末尾），按条数与总长度上限用 `"; "` 拼接。
fn parse_login_cookies(headers: &[&str]) -> Option<String> {
    let mut official: Vec<(String, String)> = Vec::new();
    let mut legacy_sid: Option<String> = None;
    let mut others: Vec<(String, String)> = Vec::new();
    for header in headers {
        let pair = header.split(';').next().unwrap_or("").trim();
        let Some((raw_name, raw_value)) = pair.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let value = raw_value.trim();
        if name.is_empty()
            || value.is_empty()
            || name.chars().any(char::is_whitespace)
            || pair.chars().any(char::is_control)
            || pair.len() > MAX_LOGIN_COOKIE_PAIR_BYTES
        {
            continue;
        }
        let pair = pair.to_owned();
        if name
            .get(.."QBT_SID_".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("QBT_SID_"))
        {
            push_cookie_pair(&mut official, name, pair);
        } else if name.eq_ignore_ascii_case("SID") {
            if legacy_sid.is_none() {
                legacy_sid = Some(pair);
            }
        } else {
            push_cookie_pair(&mut others, name, pair);
        }
    }
    if !official.is_empty() {
        return join_cookie_pairs(None, official);
    }
    // 无官方 `QBT_SID_*` 且无 `SID` 时（qB 4.6 自定义会话名），固定首个合法 Cookie，
    // 避免反代在后面追加超过 15 个 Cookie 时把位于前面的自定义会话 Cookie 淘汰。
    let pinned = if legacy_sid.is_some() {
        legacy_sid
    } else if !others.is_empty() {
        Some(others.remove(0).1)
    } else {
        None
    };
    join_cookie_pairs(pinned, others)
}

fn push_cookie_pair(list: &mut Vec<(String, String)>, name: &str, pair: String) {
    // 同名后者覆盖前者，并移到末尾，确保截断保留尾部上游 Cookie 时不会丢掉后覆盖的会话 Cookie。
    list.retain(|(key, _)| key != name);
    list.push((name.to_owned(), pair));
}

fn join_cookie_pairs(pinned: Option<String>, others: Vec<(String, String)>) -> Option<String> {
    let max_others = MAX_LOGIN_COOKIE_PAIRS.saturating_sub(usize::from(pinned.is_some()));
    let reserved_bytes = pinned
        .as_ref()
        .map_or(0, |cookie| cookie.len().saturating_add(2));
    let budget_bytes = MAX_LOGIN_COOKIE_BYTES.saturating_sub(reserved_bytes);
    let start = others.len().saturating_sub(max_others);
    let mut kept: Vec<&str> = Vec::new();
    let mut total_bytes = 0usize;
    for (_, pair) in others[start..].iter().rev() {
        let separator = usize::from(!kept.is_empty()) * 2;
        if total_bytes + separator + pair.len() > budget_bytes {
            break;
        }
        total_bytes += separator + pair.len();
        kept.push(pair.as_str());
    }
    kept.reverse();
    let mut out: Vec<&str> = Vec::with_capacity(kept.len() + usize::from(pinned.is_some()));
    if let Some(pinned) = pinned.as_deref() {
        out.push(pinned);
    }
    out.extend(kept);
    (!out.is_empty()).then(|| out.join("; "))
}

/// 将 qB 文件条目转换为受控相对路径条目；单种子原始条目超限 fail-closed。
fn files_from_raw(raw: Vec<QbFileRaw>) -> Result<(Vec<TorrentFileEntry>, usize), ClientError> {
    let raw_file_count = raw.len();
    if raw_file_count > MAX_TORRENT_FILE_ENTRIES {
        return Err(ClientError::SnapshotLimit {
            limit: "torrent file count",
        });
    }
    let mut files = Vec::with_capacity(raw_file_count);
    for item in raw {
        let Some(relative_path) = sanitize_torrent_relative_path(&item.name) else {
            continue;
        };
        let mut progress = if item.progress.is_finite() {
            item.progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if progress <= 0.0 {
            if let Some(completed) = item.bytes_completed {
                if item.size > 0 && completed >= item.size {
                    progress = 1.0;
                } else if item.size > 0 {
                    progress = (completed as f64 / item.size as f64).clamp(0.0, 1.0);
                }
            }
        }
        files.push(TorrentFileEntry {
            relative_path,
            size_bytes: item.size,
            progress,
            is_complete: progress >= 1.0,
        });
    }
    Ok((files, raw_file_count))
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct QbTorrentRaw {
    hash: String,
    infohash_v1: String,
    infohash_v2: String,
    name: String,
    state: String,
    progress: f64,
    dlspeed: u64,
    upspeed: u64,
    eta: i64,
    size: u64,
    total_size: i64,
    save_path: String,
    category: String,
    tags: String,
    ratio: f64,
    seeding_time: i64,
    num_seeds: Option<u32>,
    num_leechs: Option<u32>,
    added_on: Option<i64>,
    completion_on: Option<i64>,
    dl_limit: Option<i64>,
    up_limit: Option<i64>,
    ratio_limit: Option<f64>,
    seeding_time_limit: Option<i64>,
    inactive_seeding_time_limit: Option<i64>,
    share_limit_action: Option<String>,
    share_limits_mode: Option<String>,
    has_metadata: Option<bool>,
    files: Option<Vec<QbFileRaw>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct QbPreferencesRaw {
    limit_utp_rate: Option<bool>,
    limit_tcp_overhead: Option<bool>,
    dl_limit: Option<i64>,
    up_limit: Option<i64>,
    alt_dl_limit: Option<i64>,
    alt_up_limit: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct QbTransferInfoRaw {
    up_info_speed: i64,
    dl_info_speed: i64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct QbFileRaw {
    name: String,
    size: u64,
    progress: f64,
    #[serde(rename = "bytesCompleted")]
    bytes_completed: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torrent_size_falls_back_when_total_is_not_positive() {
        assert_eq!(qb_total_size(1024, 4096), 1024);
        assert_eq!(qb_total_size(0, 4096), 4096);
        assert_eq!(qb_total_size(-1, 4096), 4096);
    }

    #[test]
    fn raw_matching_accepts_both_hash_sides_and_rejects_crafted_prefixes() {
        let v1 = "0123456789abcdef0123456789abcdef01234567";
        let v2 = format!("{v1}abcdef0123456789abcdef01");
        assert_eq!(v2.len(), 64);
        let crafted = format!("{v1}{}", "b".repeat(24));
        let raw = QbTorrentRaw {
            hash: v1.to_ascii_uppercase(),
            infohash_v1: v1.to_ascii_uppercase(),
            infohash_v2: String::new(),
            ..QbTorrentRaw::default()
        };
        assert!(raw_matches_hashes(&raw, &[v1.to_owned()]));
        assert!(!raw_matches_hashes(&raw, std::slice::from_ref(&crafted)));
        assert!(!raw_matches_hashes(
            &raw,
            &["fedcba9876543210fedcba9876543210fedcba98".to_owned()]
        ));
        let v2_raw = QbTorrentRaw {
            hash: v1.to_owned(),
            infohash_v1: v1.to_owned(),
            infohash_v2: v2.clone(),
            ..QbTorrentRaw::default()
        };
        assert!(raw_matches_hashes(&v2_raw, std::slice::from_ref(&v2)));
        assert!(raw_matches_hashes(
            &v2_raw,
            std::slice::from_ref(&v2[..40].to_owned())
        ));
        assert!(raw_matches_hashes(&v2_raw, &[v1.to_owned()]));
        assert!(!raw_matches_hashes(&v2_raw, &[crafted]));
        let truncated_raw = QbTorrentRaw {
            hash: v2[..40].to_owned(),
            infohash_v1: v1.to_owned(),
            infohash_v2: v2.clone(),
            ..QbTorrentRaw::default()
        };
        assert!(raw_matches_hashes(
            &truncated_raw,
            std::slice::from_ref(&v2)
        ));
        assert!(raw_matches_hashes(&truncated_raw, &[v1.to_owned()]));
    }

    #[test]
    fn multipart_body_contains_raw_torrent_bytes_and_safe_boundary() {
        let fields = vec![
            ("savepath".to_owned(), "/downloads".to_owned()),
            ("paused".to_owned(), "false".to_owned()),
        ];
        let data = b"d4:infod4:name4:testee";
        let body = build_multipart(&fields, Some(("torrents", "test.torrent", data)));
        assert!(
            body.content_type
                .starts_with("multipart/form-data; boundary=")
        );
        let text = String::from_utf8_lossy(&body.bytes);
        assert!(text.contains("name=\"savepath\""));
        assert!(text.contains("name=\"torrents\"; filename=\"test.torrent\""));
        assert!(body.bytes.windows(data.len()).any(|window| window == data));
    }

    #[test]
    fn state_mapping_and_filename_sanitization() {
        assert_eq!(map_state("pausedDL", 0.2), DownloadStatus::Paused);
        assert_eq!(map_state("pausedUP", 0.2), DownloadStatus::Paused);
        assert_eq!(map_state("stoppedDL", 0.2), DownloadStatus::Paused);
        assert_eq!(map_state("stoppedUP", 0.2), DownloadStatus::Paused);
        assert_eq!(map_state("stoppedUP", 1.0), DownloadStatus::Paused);
        assert_eq!(map_state("uploading", 1.0), DownloadStatus::Seeding);
        assert_eq!(map_state("stalledUP", 1.0), DownloadStatus::Seeding);
        assert_eq!(map_state("queuedUP", 1.0), DownloadStatus::Seeding);
        assert_eq!(map_state("checkingUP", 1.0), DownloadStatus::Downloading);
        assert_eq!(map_state("forcedUP", 1.0), DownloadStatus::Seeding);
        assert_eq!(map_state("error", 0.0), DownloadStatus::Failed);
        assert_eq!(map_state("missingFiles", 0.0), DownloadStatus::Failed);
        assert_eq!(map_state("downloading", 0.3), DownloadStatus::Downloading);
        assert_eq!(map_state("metaDL", 0.3), DownloadStatus::Downloading);
        assert_eq!(map_state("forcedMetaDL", 0.3), DownloadStatus::Downloading);
        assert_eq!(map_state("queuedDL", 0.3), DownloadStatus::Downloading);
        assert_eq!(map_state("stalledDL", 0.3), DownloadStatus::Downloading);
        assert_eq!(map_state("checkingDL", 0.3), DownloadStatus::Downloading);
        assert_eq!(map_state("forcedDL", 0.3), DownloadStatus::Downloading);
        assert_eq!(
            map_state("checkingResumeData", 0.3),
            DownloadStatus::Downloading
        );
        assert_eq!(map_state("moving", 0.3), DownloadStatus::Downloading);
        assert_eq!(map_state("unknown", 0.3), DownloadStatus::Queued);
        assert_eq!(map_state("unknown", 1.0), DownloadStatus::Completed);
        assert_eq!(
            sanitize_filename("../../evil name.torrent"),
            "evilname.torrent"
        );
        assert_eq!(sanitize_filename("bad"), "upload.torrent");
    }

    #[test]
    fn completed_paused_torrents_are_complete_but_not_seeding() {
        let hash = "0123456789abcdef0123456789abcdef01234567".to_owned();
        for state in ["pausedUP", "stoppedUP"] {
            let raw = QbTorrentRaw {
                state: state.to_owned(),
                progress: 1.0,
                ..QbTorrentRaw::default()
            };
            let detail = QBittorrentClient::detail_from_raw(raw, hash.clone(), Vec::new(), 0, &[]);
            assert!(detail.is_complete, "{state} must stay complete");
            assert!(
                !detail.is_downloading,
                "{state} must not count as downloading"
            );
            assert!(!detail.is_seeding, "{state} must not count as seeding");
        }
        let raw = QbTorrentRaw {
            state: "uploading".to_owned(),
            progress: 1.0,
            ..QbTorrentRaw::default()
        };
        let detail = QBittorrentClient::detail_from_raw(raw, hash, Vec::new(), 0, &[]);
        assert!(detail.is_complete);
        assert!(detail.is_seeding, "uploading must still count as seeding");
    }

    #[test]
    fn qb_limit_maps_zero_to_unlimited_and_caps_below_i32_max() {
        assert_eq!(qb_limit(0), "-1");
        assert_eq!(qb_limit(1024), "1024");
        assert_eq!(qb_limit(i32::MAX as u64 - 1), (i32::MAX - 1).to_string());
        assert_eq!(qb_limit(i32::MAX as u64), (i32::MAX - 1).to_string());
        assert_eq!(qb_limit(u64::MAX), (i32::MAX - 1).to_string());
    }

    #[test]
    fn login_cookies_prefer_official_prefix_and_merge_custom_pairs() {
        let official = parse_login_cookies(&["SID=proxy; Path=/", "QBT_SID_8080=abc; HttpOnly"])
            .expect("official cookie");
        assert_eq!(official, "QBT_SID_8080=abc");

        let custom = parse_login_cookies(&[
            "SID=qb-first; Path=/",
            "theme=dark",
            "SID=proxy-second",
            "QBT_CUSTOM=v1",
            "QBT_CUSTOM=v2",
            "empty=",
            "bad=va\u{0007}lue",
            "noequals",
        ])
        .expect("custom cookies");
        assert_eq!(custom, "SID=qb-first; theme=dark; QBT_CUSTOM=v2");
        assert!(parse_login_cookies(&["SID=", "bad", "empty=; Path=/"]).is_none());

        // qB 4.6 的 SID 在前、后面被反代追加 20 个 Cookie 时，SID 必须固定保留不被淘汰；
        // 自定义 Cookie 被同名覆盖后移到末尾，也不被截断丢弃。
        let mut headers = vec!["SID=qb-real".to_owned(), "QBT_CUSTOM=old".to_owned()];
        for index in 0..20 {
            headers.push(format!("p{index}=v{index}"));
        }
        headers.push("QBT_CUSTOM=real".to_owned());
        let refs: Vec<&str> = headers.iter().map(String::as_str).collect();
        let merged = parse_login_cookies(&refs).expect("pinned sid and trailing custom kept");
        assert!(
            merged.contains("SID=qb-real"),
            "legacy SID must be pinned against proxy tail flood: {merged}"
        );
        assert!(
            merged.contains("QBT_CUSTOM=real"),
            "trailing override must survive truncation: {merged}"
        );

        // 无 SID 时（qB 4.6 自定义会话名 `QBT_CUSTOM` 在前、反代追加 20 个 Cookie 在后），
        // 首个自定义 Cookie 也必须固定保留，不被尾部截断淘汰。
        let mut custom_first = vec!["QBT_CUSTOM=real-session".to_owned()];
        for index in 0..20 {
            custom_first.push(format!("x{index}=v{index}"));
        }
        let refs: Vec<&str> = custom_first.iter().map(String::as_str).collect();
        let merged = parse_login_cookies(&refs).expect("pinned custom cookie kept");
        assert!(
            merged.contains("QBT_CUSTOM=real-session"),
            "leading custom session cookie must be pinned against proxy tail flood: {merged}"
        );
    }

    #[test]
    fn login_cookies_respect_count_and_total_byte_limits() {
        let headers: Vec<String> = (0..20).map(|index| format!("c{index}=v{index}")).collect();
        let refs: Vec<&str> = headers.iter().map(String::as_str).collect();
        let merged = parse_login_cookies(&refs).expect("bounded cookies");
        assert_eq!(merged.split("; ").count(), MAX_LOGIN_COOKIE_PAIRS);
        assert!(merged.contains("c19=v19"), "must keep trailing cookies");

        let big = "x".repeat(3_000);
        let mut headers = Vec::new();
        for index in 0..4 {
            headers.push(format!("c{index}={big}"));
        }
        let refs: Vec<&str> = headers.iter().map(String::as_str).collect();
        let merged = parse_login_cookies(&refs).expect("bounded total");
        assert!(merged.len() <= MAX_LOGIN_COOKIE_BYTES);
        assert!(merged.contains("c0="), "must keep pinned leading cookie");
        assert!(merged.contains("c3="), "must keep trailing upstream cookie");
    }

    #[test]
    fn qb_ratio_maps_negative_finite_and_legacy_max_ratio_to_infinite() {
        assert_eq!(qb_ratio(-1.0), (0.0, true));
        assert_eq!(qb_ratio(9999.0), (0.0, true));
        assert_eq!(qb_ratio(12_000.0), (12_000.0, false));
        assert_eq!(qb_ratio(0.75), (0.75, false));
        assert_eq!(qb_ratio(0.0), (0.0, false));
        assert_eq!(qb_ratio(f64::INFINITY), (0.0, false));
        assert_eq!(qb_ratio(f64::NAN), (0.0, false));
    }

    #[test]
    fn checking_up_is_downloading_in_details() {
        let raw = QbTorrentRaw {
            hash: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            state: "checkingUP".to_owned(),
            progress: 1.0,
            ..QbTorrentRaw::default()
        };
        let detail = QBittorrentClient::detail_from_raw(raw, "hash".to_owned(), Vec::new(), 0, &[]);
        assert!(detail.is_downloading);
        assert!(!detail.is_seeding);
    }
}
