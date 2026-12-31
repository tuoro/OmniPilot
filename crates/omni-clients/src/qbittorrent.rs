//! qBittorrent WebUI API v2 原生驱动。
//!
//! 认证使用 `POST /api/v2/auth/login` 获取 `SID` Cookie 并缓存在有界会话中
//! （TTL 30 分钟）；收到 401/403 时清除会话、重新登录并**最多重试一次**。
//! 所有错误文本与 `Debug` 均不输出 password、Cookie 或会话 ID。

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt as _;
use omni_storage::{DownloadStatus, DownloaderKind, DownloaderRecord};
use serde::Deserialize;
use serde::Deserializer as _;
use serde::de::{IgnoredAny, SeqAccess, Visitor};
use url::Url;

use crate::bencode::{parse_magnet_infohashes_checked, parse_torrent};
use crate::downloader::{
    AddTorrentRequest, DirectionLimitUpdate, DownloaderAddOutcome, DownloaderControlRegistry,
    DownloaderTaskUpdate, DownloaderTorrent, GlobalTransferLimits, GlobalTransferStatus,
    MAX_DOWNLOADER_TORRENTS, MAX_SNAPSHOT_TIMEOUT_SECS, MAX_TORRENT_FILE_ENTRIES,
    QB_ALT_SPEED_ENABLED, QB_TCP_OVERHEAD_NOT_LIMITED, QB_UTP_RATE_NOT_LIMITED, SnapshotBudget,
    ThrottlePreflight, TorrentDetail, TorrentFileEntry, TorrentSource, endpoint_url, is_success,
    normalize_hash, sanitize_filename, sanitize_torrent_relative_path, status_error,
};
use crate::error::ClientError;
use crate::http::{DownloaderHttpRequest, DownloaderHttpResponse, HttpClient, HttpMethod};
use crate::redact::redact_exact_secrets;

static BOUNDARY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// qBittorrent WebUI API v2 客户端。
pub struct QBittorrentClient {
    http: HttpClient,
    downloader_id: i64,
    base_url: String,
    username: String,
    password: Option<String>,
    timeout: Duration,
    controls: std::sync::Arc<DownloaderControlRegistry>,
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
        let controls = http.downloader_controls();
        Ok(Self {
            http,
            downloader_id: record.id,
            base_url,
            username: record.username.clone().unwrap_or_default(),
            password: record.password.clone(),
            timeout: Duration::from_secs(record.timeout_secs.clamp(1, 300).unsigned_abs()),
            controls,
        })
    }

    fn secret_strings(&self, extra: &[&str]) -> Vec<String> {
        let mut secrets: Vec<String> = Vec::new();
        if let Some(password) = self.password.as_deref().filter(|value| !value.is_empty()) {
            secrets.push(password.to_owned());
        }
        if let Some(cookie) = self.controls.state(self.downloader_id).qb_cookie() {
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
                method: HttpMethod::Post,
                url: &url,
                headers: &headers,
                body: Some(form.as_bytes()),
                timeout: self.timeout,
                secrets: &secrets,
            })
            .await
            .map_err(|error| error.redact_secrets(&secrets))?;
        if response.status != 200 {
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
            return Err(ClientError::InvalidResponse(
                "qBittorrent login failed".to_owned(),
            ));
        }
        let mut sid: Option<String> = None;
        let mut fallback: Option<String> = None;
        for header in response.header_values("set-cookie") {
            let pair = header.split(';').next().unwrap_or("").trim();
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            if value.is_empty() || pair.chars().any(char::is_control) || pair.len() > 4096 {
                continue;
            }
            if name.eq_ignore_ascii_case("SID") {
                sid = Some(pair.to_owned());
                break;
            }
            if name.to_ascii_uppercase().starts_with("QBT_SID") {
                fallback = Some(pair.to_owned());
            }
        }
        let Some(cookie) = sid.or(fallback) else {
            return Err(ClientError::InvalidResponse(
                "qBittorrent login succeeded without a session cookie".to_owned(),
            ));
        };
        self.controls
            .state(self.downloader_id)
            .set_qb_cookie(cookie);
        Ok(())
    }

    async fn ensure_login(&self, failed_cookie: Option<&str>) -> Result<(), ClientError> {
        let state = self.controls.state(self.downloader_id);
        let _guard = state.lock_qb_login().await;
        let current = state.qb_cookie();
        match failed_cookie {
            Some(failed) => {
                if current.as_deref().is_some_and(|cookie| cookie != failed) {
                    return Ok(());
                }
                state.clear_qb_cookie();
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
        let url = self.endpoint(path)?;
        let mut relogin_attempts = 0_u8;
        loop {
            if self
                .controls
                .state(self.downloader_id)
                .qb_cookie()
                .is_none()
            {
                self.ensure_login(None).await?;
            }
            let cookie = self
                .controls
                .state(self.downloader_id)
                .qb_cookie()
                .ok_or_else(|| {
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
            secrets_owned.push(format!("SID={cookie}"));
            let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
            let response = self
                .http
                .downloader_request(DownloaderHttpRequest {
                    downloader_id: self.downloader_id,
                    method,
                    url: &url,
                    headers: &headers,
                    body: body.as_deref(),
                    timeout: self.timeout,
                    secrets: &secrets,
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
            if let Some(existing) = self.find_torrent_by_hashes(&expected_hashes).await? {
                return Ok(DownloaderAddOutcome {
                    info_hash: Some(existing.info_hash),
                    duplicate: true,
                    name: Some(existing.name),
                    info_hash_v1: existing.info_hash_v1,
                    info_hash_v2: existing.info_hash_v2,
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
                if let Some(added) = self.find_torrent_unfiltered(&expected_hashes).await? {
                    return Ok(DownloaderAddOutcome {
                        info_hash: Some(added.info_hash),
                        duplicate: false,
                        name: Some(added.name),
                        info_hash_v1: added.info_hash_v1,
                        info_hash_v2: added.info_hash_v2,
                    });
                }
            }
            return Ok(DownloaderAddOutcome {
                info_hash: expected_hash,
                duplicate: false,
                name: None,
                info_hash_v1: None,
                info_hash_v2: None,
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
        if is_success(&response) && !expected_hashes.is_empty() {
            if let Some(existing) = self.find_torrent_unfiltered(&expected_hashes).await? {
                return Ok(DownloaderAddOutcome {
                    info_hash: Some(existing.info_hash),
                    duplicate: true,
                    name: Some(existing.name),
                    info_hash_v1: existing.info_hash_v1,
                    info_hash_v2: existing.info_hash_v2,
                });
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

    /// 按 info hash 精确预查（`GET /api/v2/torrents/info?hashes=<hash>`）。
    ///
    /// 真实 qBittorrent 对已存在种子的 `POST /torrents/add` 响应可能为 `200 Ok.`（不暴露
    /// duplicate 信号）或 `Fails.`，因此必须在提交前预查，命中即返回 duplicate，避免绕过认领防护或修改既有任务。
    async fn find_torrent_by_hashes(
        &self,
        info_hashes: &[String],
    ) -> Result<Option<QbTorrentIdentity>, ClientError> {
        let mut normalized: Vec<String> = Vec::new();
        for raw in info_hashes {
            let Some(hash) = normalize_hash(raw) else {
                return Err(ClientError::Config(
                    "invalid info hash for qBittorrent lookup".to_owned(),
                ));
            };
            if !normalized.contains(&hash) {
                normalized.push(hash);
            }
        }
        let Some(first) = normalized.first() else {
            return Ok(None);
        };
        if let Some(existing) = self
            .query_torrents_by_hashes(std::slice::from_ref(first), &normalized)
            .await?
        {
            return Ok(Some(existing));
        }
        // 真实 qBittorrent 5.x 对 v2-only 种子可能只接受/返回截断 40 位 hash；
        // 同时检查其余 xt 候选，覆盖 hybrid 链接中 btih 与 btmh 混用的场景。
        let mut extra: Vec<String> = Vec::new();
        for hash in normalized.iter().skip(1) {
            if !extra.contains(hash) {
                extra.push(hash.clone());
            }
        }
        for hash in &normalized {
            if hash.len() == 64 {
                let prefix = hash[..40].to_owned();
                if first != &prefix && !extra.contains(&prefix) {
                    extra.push(prefix);
                }
            }
        }
        if !extra.is_empty() {
            if let Some(existing) = self.query_torrents_by_hashes(&extra, &normalized).await? {
                return Ok(Some(existing));
            }
        }
        // qB 5.x hybrid 的 TorrentID 是截断 v2；无论候选是纯 btih 还是混合 btih+btmh，
        // 过滤/extra 未命中后都必须以同一字段感知谓词扫描未过滤列表，保证与 accepted 后扫描对称。
        self.find_torrent_unfiltered(&normalized).await
    }

    async fn find_torrent_unfiltered(
        &self,
        hashes: &[String],
    ) -> Result<Option<QbTorrentIdentity>, ClientError> {
        self.scan_torrents_at("/api/v2/torrents/info", hashes).await
    }

    async fn query_torrents_by_hashes(
        &self,
        query_hashes: &[String],
        match_hashes: &[String],
    ) -> Result<Option<QbTorrentIdentity>, ClientError> {
        let joined = query_hashes.join("|");
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("hashes", &joined)
            .finish();
        let path = format!("/api/v2/torrents/info?{query}");
        self.scan_torrents_at(&path, match_hashes).await
    }

    /// 解析远端当前 TorrentID。
    ///
    /// qBittorrent 5.x 对 hybrid 种子在 metadata 到达后可能把 TorrentID 从 v1 迁移为
    /// 截断 40 位 v2；先按传入 hash 过滤查询，未命中时无论候选长度均用流式未过滤扫描定位。
    pub async fn resolve_torrent_id(&self, info_hash: &str) -> Result<String, ClientError> {
        let Some(hash) = normalize_hash(info_hash) else {
            return Err(ClientError::Config(
                "invalid info hash for qBittorrent lookup".to_owned(),
            ));
        };
        match self
            .find_torrent_by_hashes(std::slice::from_ref(&hash))
            .await?
        {
            Some(existing) => Ok(existing.info_hash),
            None => Ok(hash),
        }
    }

    /// 流式扫描完整列表响应，逐元素仅保留匹配所需的 4 个轻量字段；
    /// 命中后仅保留唯一匹配项，其余元素以 `IgnoredAny` 跳过，内存 O(1) 于种子数量。
    async fn scan_torrents_at(
        &self,
        path: &str,
        hashes: &[String],
    ) -> Result<Option<QbTorrentIdentity>, ClientError> {
        let response = self.send(HttpMethod::Get, path, None, None, &[]).await?;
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
            .deserialize_seq(QbTorrentScan { hashes })
            .map_err(|error| {
                ClientError::InvalidResponse(format!("qBittorrent returned invalid json: {error}"))
            })?;
        deserializer.end().map_err(|error| {
            ClientError::InvalidResponse(format!("qBittorrent returned invalid json: {error}"))
        })?;
        let Some(probe) = matched else {
            return Ok(None);
        };
        let Some(info_hash) = normalize_hash(&probe.hash)
            .or_else(|| normalize_hash(&probe.infohash_v1))
            .or_else(|| normalize_hash(&probe.infohash_v2))
        else {
            return Ok(None);
        };
        Ok(Some(QbTorrentIdentity {
            info_hash,
            info_hash_v1: normalize_hash(&probe.infohash_v1),
            info_hash_v2: normalize_hash(&probe.infohash_v2),
            name: sanitize_output(&probe.name, &secrets, 512),
        }))
    }

    async fn fetch_torrent_info_raw(&self, path: &str) -> Result<Vec<QbTorrentRaw>, ClientError> {
        let response = self.send(HttpMethod::Get, path, None, None, &[]).await?;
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
            total_size_bytes: if item.total_size > 0 {
                item.total_size
            } else {
                item.size
            },
            ratio: if item.ratio.is_finite() {
                item.ratio.max(0.0)
            } else {
                0.0
            },
            seeding_time_secs: item.seeding_time.max(0).unsigned_abs(),
            save_path: sanitize_output(&item.save_path, secrets, 1024),
            is_downloading,
            is_seeding,
            is_complete,
            files,
            raw_file_count,
        }
    }

    /// `GET /api/v2/torrents/info` + 逐个 `/api/v2/torrents/files`：全部种子详情。
    ///
    /// 文件列表请求以 4 路并发上限执行；每个请求仍受 HttpClient 单下载器信号量、
    /// 超时与 4 MiB 响应体上限约束。
    pub async fn list_torrent_details(&self) -> Result<Vec<TorrentDetail>, ClientError> {
        let raw = self.fetch_torrent_info_raw("/api/v2/torrents/info").await?;
        if raw.len() > MAX_DOWNLOADER_TORRENTS {
            return Err(ClientError::SnapshotLimit {
                limit: "torrent count",
            });
        }
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let items: Vec<(String, String, QbTorrentRaw)> = raw
            .into_iter()
            .take(MAX_DOWNLOADER_TORRENTS)
            .filter_map(|item| {
                let hash = normalize_hash(&item.hash)?;
                let torrent_id = item.hash.clone();
                Some((torrent_id, hash, item))
            })
            .collect();
        // 按种子数量放宽总预算（每轮 4 路并发 × 单请求超时），并受硬上界约束。
        let rounds = items.len().div_ceil(4).saturating_add(1);
        let budget = self
            .timeout
            .saturating_mul(u32::try_from(rounds).unwrap_or(u32::MAX))
            .min(Duration::from_secs(MAX_SNAPSHOT_TIMEOUT_SECS));
        let snapshot = tokio::time::timeout(budget, async {
            let mut stream = futures_util::stream::iter(items.into_iter().map(
                |(torrent_id, hash, item)| async move {
                    let (files, raw_file_count) = self.fetch_torrent_files(&torrent_id).await?;
                    Ok::<_, ClientError>((item, hash, files, raw_file_count))
                },
            ))
            .buffer_unordered(4);
            let mut budget = SnapshotBudget::new();
            let mut details = Vec::new();
            while let Some(result) = stream.next().await {
                let (item, hash, files, raw_file_count) = result?;
                let detail = Self::detail_from_raw(item, hash, files, raw_file_count, &secrets);
                budget.try_add_detail(&detail)?;
                details.push(detail);
            }
            Ok::<_, ClientError>(details)
        })
        .await;
        match snapshot {
            Ok(result) => result,
            Err(_) => Err(ClientError::Timeout(
                "qBittorrent file snapshot budget exhausted".to_owned(),
            )),
        }
    }

    /// 查询单个种子实时详情；先按 hashes 过滤，空结果时回退全量列表按 v1/v2 别名匹配。
    pub async fn get_torrent_detail(
        &self,
        info_hash: &str,
    ) -> Result<Option<TorrentDetail>, ClientError> {
        let Some(normalized) = normalize_hash(info_hash) else {
            return Ok(None);
        };
        let encoded = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("hashes", &normalized)
            .finish();
        let mut raw = self
            .fetch_torrent_info_raw(&format!("/api/v2/torrents/info?{encoded}"))
            .await?;
        if raw.len() > MAX_DOWNLOADER_TORRENTS {
            return Err(ClientError::InvalidResponse(
                "qBittorrent torrent list exceeds safety limit".to_owned(),
            ));
        }
        let mut found = raw
            .drain(..)
            .find(|item| raw_matches_hashes(item, std::slice::from_ref(&normalized)));
        if found.is_none() {
            let all = self.fetch_torrent_info_raw("/api/v2/torrents/info").await?;
            if all.len() > MAX_DOWNLOADER_TORRENTS {
                return Err(ClientError::InvalidResponse(
                    "qBittorrent torrent list exceeds safety limit".to_owned(),
                ));
            }
            found = all
                .into_iter()
                .find(|item| raw_matches_hashes(item, std::slice::from_ref(&normalized)));
        }
        let Some(item) = found else {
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

    /// `GET /api/v2/torrents/info`：归一化列表。
    pub async fn list_torrents(&self) -> Result<Vec<DownloaderTorrent>, ClientError> {
        self.list_torrents_at("/api/v2/torrents/info").await
    }

    async fn list_torrents_at(&self, path: &str) -> Result<Vec<DownloaderTorrent>, ClientError> {
        let response = self.send(HttpMethod::Get, path, None, None, &[]).await?;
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
        let mut torrents = Vec::with_capacity(raw.len().min(MAX_DOWNLOADER_TORRENTS));
        for item in raw.into_iter().take(MAX_DOWNLOADER_TORRENTS) {
            let Some(info_hash) = normalize_hash(&item.hash) else {
                continue;
            };
            let progress = if item.progress.is_finite() {
                item.progress.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let status = map_state(&item.state, progress);
            let size_bytes = if item.total_size > 0 {
                item.total_size
            } else {
                item.size
            };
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
            torrents.push(DownloaderTorrent {
                info_hash,
                info_hash_v1: normalize_hash(&item.infohash_v1),
                info_hash_v2: normalize_hash(&item.infohash_v2),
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
                ratio: if item.ratio.is_finite() {
                    item.ratio.max(0.0)
                } else {
                    0.0
                },
                seeds: item.num_seeds,
                peers: item.num_leechs,
                added_on: item.added_on.filter(|value| *value > 0),
                completion_on: item.completion_on.filter(|value| *value > 0),
                error,
                download_limit: item.dl_limit.filter(|value| *value > 0).map(|v| v as u64),
                upload_limit: item.up_limit.filter(|value| *value > 0).map(|v| v as u64),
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
        let hashes = [info_hash.to_owned()];
        self.batch_action_with_fallback(primary, fallback, &hashes)
            .await
    }

    async fn batch_action_with_fallback(
        &self,
        primary: &str,
        fallback: &str,
        hashes: &[String],
    ) -> Result<(), ClientError> {
        let normalized = normalize_batch_hashes(hashes)?;
        self.batch_action_normalized(primary, fallback, &normalized)
            .await
    }

    async fn batch_action_normalized(
        &self,
        primary: &str,
        fallback: &str,
        normalized: &[String],
    ) -> Result<(), ClientError> {
        if normalized.is_empty() {
            return Ok(());
        }
        let joined = normalized.join("|");
        let form = [("hashes", joined.as_str())];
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

    /// 暂停种子（优先 `/pause`，404 时回退 v5 `/stop`）。
    pub async fn pause(&self, info_hash: &str) -> Result<(), ClientError> {
        self.action_with_fallback("/api/v2/torrents/pause", "/api/v2/torrents/stop", info_hash)
            .await
    }

    /// 恢复种子（优先 `/resume`，404 时回退 `/start`）。
    pub async fn resume(&self, info_hash: &str) -> Result<(), ClientError> {
        self.action_with_fallback(
            "/api/v2/torrents/resume",
            "/api/v2/torrents/start",
            info_hash,
        )
        .await
    }

    /// 批量暂停种子：校验/去重后以 `hashes=h1|h2|...` 单次提交（404 回退 v5 `/stop`）。
    pub async fn pause_torrents(&self, hashes: &[String]) -> Result<(), ClientError> {
        self.batch_action_with_fallback("/api/v2/torrents/pause", "/api/v2/torrents/stop", hashes)
            .await
    }

    /// 批量恢复种子：过滤非法 hash 并去重后单次提交（404 回退 v5 `/start`）。
    ///
    /// 整批请求被拒绝时回退逐 hash 恢复，并忽略已删除/不存在的单个种子
    /// （仅当下载器本身不可达或返回 5xx 时才视为失败），避免单个已删种子
    /// 让 `active` 永远卡在 1。
    pub async fn resume_torrents(&self, hashes: &[String]) -> Result<(), ClientError> {
        let normalized = filter_batch_hashes(hashes)?;
        if normalized.is_empty() {
            return Ok(());
        }
        match self
            .batch_action_normalized(
                "/api/v2/torrents/resume",
                "/api/v2/torrents/start",
                &normalized,
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(ClientError::Status { .. }) => {
                self.resume_each_tolerating_missing(&normalized).await
            }
            Err(error) => Err(error),
        }
    }

    async fn resume_each_tolerating_missing(&self, hashes: &[String]) -> Result<(), ClientError> {
        let mut first_error: Option<ClientError> = None;
        for hash in hashes {
            match self.resume(hash).await {
                Ok(()) => {}
                Err(error) if error.is_not_found() => {}
                Err(error) => match &error {
                    ClientError::Status {
                        status: 400 | 404, ..
                    } => {}
                    _ => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                },
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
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

    /// 只读检查全局限速前置条件（`GET /api/v2/app/preferences`），绝不修改偏好。
    pub async fn preflight_throttle(&self) -> Result<ThrottlePreflight, ClientError> {
        let prefs = self.fetch_preferences().await?;
        let mut bypass_risks = Vec::new();
        if prefs.limit_utp_rate == Some(false) {
            bypass_risks.push(QB_UTP_RATE_NOT_LIMITED.to_owned());
        }
        if prefs.limit_tcp_overhead == Some(false) {
            bypass_risks.push(QB_TCP_OVERHEAD_NOT_LIMITED.to_owned());
        }
        if prefs.alternative_speed_limits == Some(true) {
            bypass_risks.push(QB_ALT_SPEED_ENABLED.to_owned());
        }
        let (download_limit_bytes, download_limit_enabled) = qb_preference_limit(prefs.dl_limit);
        let (upload_limit_bytes, upload_limit_enabled) = qb_preference_limit(prefs.up_limit);
        Ok(ThrottlePreflight {
            bypass_risks,
            download_limit_bytes,
            download_limit_enabled,
            upload_limit_bytes,
            upload_limit_enabled,
            utp_rate_limited: prefs.limit_utp_rate,
            tcp_overhead_limited: prefs.limit_tcp_overhead,
            alt_speed_enabled: prefs.alternative_speed_limits,
        })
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

    /// `GET /api/v2/transfer/info`：读取当前全局常规限速（字节/秒，0 表示不限速）。
    pub async fn get_global_transfer_limits(&self) -> Result<GlobalTransferLimits, ClientError> {
        let info = self.fetch_transfer_info().await?;
        let upload = qb_non_negative(info.up_rate_limit);
        let download = qb_non_negative(info.dl_rate_limit);
        Ok(GlobalTransferLimits {
            upload_limit_bytes: upload,
            upload_limit_enabled: upload > 0,
            download_limit_bytes: download,
            download_limit_enabled: download > 0,
        })
    }

    /// 按方向可选写入 `setUploadLimit` / `setDownloadLimit`（表单 `limit=<B/s>`）。
    ///
    /// 仅写入 `Some` 的方向；`enabled=false` 写 0（qBittorrent 语义为不限速）。
    /// 绝不调用 `toggleSpeedLimitsMode`，也不修改任何用户偏好。
    pub async fn set_global_transfer_limits(
        &self,
        upload: Option<DirectionLimitUpdate>,
        download: Option<DirectionLimitUpdate>,
    ) -> Result<(), ClientError> {
        if let Some(update) = upload {
            let limit = if update.enabled {
                update.limit_bytes
            } else {
                0
            };
            let upload = limit.to_string();
            let upload_form = [("limit", upload.as_str())];
            self.post_form_labeled(
                "/api/v2/transfer/setUploadLimit",
                &upload_form,
                "qBittorrent transfer limit",
            )
            .await?;
        }
        if let Some(update) = download {
            let limit = if update.enabled {
                update.limit_bytes
            } else {
                0
            };
            let download = limit.to_string();
            let download_form = [("limit", download.as_str())];
            self.post_form_labeled(
                "/api/v2/transfer/setDownloadLimit",
                &download_form,
                "qBittorrent transfer limit",
            )
            .await?;
        }
        Ok(())
    }

    /// `GET /api/v2/transfer/info`：实时速度 + 当前常规限速（字节/秒）。
    pub async fn get_global_transfer_status(&self) -> Result<GlobalTransferStatus, ClientError> {
        let info = self.fetch_transfer_info().await?;
        Ok(GlobalTransferStatus {
            upload_speed_bps: qb_non_negative(info.up_info_speed),
            download_speed_bps: qb_non_negative(info.dl_info_speed),
            upload_limit_bytes: qb_non_negative(info.up_rate_limit),
            download_limit_bytes: qb_non_negative(info.dl_rate_limit),
        })
    }

    /// 删除种子。
    pub async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), ClientError> {
        let delete_value = if delete_files { "true" } else { "false" };
        let form = [("hashes", info_hash), ("deleteFiles", delete_value)];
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
    pub async fn update(
        &self,
        info_hash: &str,
        update: &DownloaderTaskUpdate,
    ) -> Result<(), ClientError> {
        if let Some(limit) = update.download_limit {
            let value = qb_limit(limit);
            let form = [("hashes", info_hash), ("limit", value.as_str())];
            self.post_form("/api/v2/torrents/setDownloadLimit", &form)
                .await?;
        }
        if let Some(limit) = update.upload_limit {
            let value = qb_limit(limit);
            let form = [("hashes", info_hash), ("limit", value.as_str())];
            self.post_form("/api/v2/torrents/setUploadLimit", &form)
                .await?;
        }
        if let Some(category) = update.category.as_deref() {
            let form = [("hashes", info_hash), ("category", category)];
            self.post_form("/api/v2/torrents/setCategory", &form)
                .await?;
        }
        if let Some(tags) = update.tags.as_ref() {
            let joined = tags.join(",");
            if !joined.is_empty() {
                let form = [("hashes", info_hash), ("tags", joined.as_str())];
                self.post_form("/api/v2/torrents/addTags", &form).await?;
            }
        }
        if update.ratio_limit.is_some() || update.seeding_time_limit.is_some() {
            let ratio = update
                .ratio_limit
                .map_or_else(|| "-2".to_owned(), |value| format!("{value}"));
            let seeding = update
                .seeding_time_limit
                .map_or_else(|| "-2".to_owned(), |value| value.to_string());
            let form = [
                ("hashes", info_hash),
                ("ratioLimit", ratio.as_str()),
                ("seedingTimeLimit", seeding.as_str()),
            ];
            self.post_form("/api/v2/torrents/setShareLimits", &form)
                .await?;
        }
        if let Some(location) = update
            .save_path
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let form = [("hashes", info_hash), ("location", location)];
            self.post_form("/api/v2/torrents/setLocation", &form)
                .await?;
        }
        Ok(())
    }
}

fn qb_limit(limit: u64) -> String {
    if limit == 0 {
        "-1".to_owned()
    } else {
        limit.to_string()
    }
}

/// 批量动作允许的最大 hash 数量（单次表单 `hashes=h1|h2|...`）。
const MAX_BATCH_ACTION_HASHES: usize = 2_000;

/// 校验并归一化批量 hash：非法值返回 [`ClientError::Config`]，去重并保持输入顺序。
fn normalize_batch_hashes(hashes: &[String]) -> Result<Vec<String>, ClientError> {
    let mut normalized: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in hashes {
        let Some(hash) = normalize_hash(raw) else {
            return Err(ClientError::Config(
                "invalid info hash for qBittorrent batch action".to_owned(),
            ));
        };
        if seen.insert(hash.clone()) {
            normalized.push(hash);
        }
    }
    if normalized.len() > MAX_BATCH_ACTION_HASHES {
        return Err(ClientError::Config(format!(
            "too many info hashes for qBittorrent batch action (max {MAX_BATCH_ACTION_HASHES})"
        )));
    }
    Ok(normalized)
}

/// 过滤非法 hash 并去重（用于恢复路径：绝不因单个非法值阻断整批恢复）。
fn filter_batch_hashes(hashes: &[String]) -> Result<Vec<String>, ClientError> {
    let mut normalized: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in hashes {
        let Some(hash) = normalize_hash(raw) else {
            continue;
        };
        if seen.insert(hash.clone()) {
            normalized.push(hash);
        }
    }
    if normalized.len() > MAX_BATCH_ACTION_HASHES {
        return Err(ClientError::Config(format!(
            "too many info hashes for qBittorrent batch action (max {MAX_BATCH_ACTION_HASHES})"
        )));
    }
    Ok(normalized)
}

/// 负值/0 视为不限速（enabled=false, bytes=0）。
fn qb_preference_limit(raw: Option<i64>) -> (u64, bool) {
    match raw {
        Some(value) if value > 0 => (value.unsigned_abs(), true),
        _ => (0, false),
    }
}

fn qb_non_negative(value: i64) -> u64 {
    value.max(0).unsigned_abs()
}

fn map_state(state: &str, progress: f64) -> DownloadStatus {
    match state {
        "error" | "missingFiles" => DownloadStatus::Failed,
        "pausedDL" | "pausedUP" => DownloadStatus::Paused,
        "uploading" | "stalledUP" | "queuedUP" | "checkingUP" | "forcedUP" => {
            DownloadStatus::Seeding
        }
        "downloading" | "metaDL" | "queuedDL" | "stalledDL" | "checkingDL" | "forcedDL"
        | "allocating" | "checkingResumeData" | "moving" => DownloadStatus::Downloading,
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
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct QbTorrentProbe {
    hash: String,
    infohash_v1: String,
    infohash_v2: String,
    name: String,
}

struct QbTorrentScan<'a> {
    hashes: &'a [String],
}

impl<'de> Visitor<'de> for QbTorrentScan<'_> {
    type Value = Option<QbTorrentProbe>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON array of qBittorrent torrent objects")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut matched = None;
        while let Some(probe) = seq.next_element::<QbTorrentProbe>()? {
            if matched.is_none() && probe_matches_hashes(&probe, self.hashes) {
                matched = Some(probe);
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                break;
            }
        }
        Ok(matched)
    }
}

fn raw_matches_hashes(item: &QbTorrentRaw, hashes: &[String]) -> bool {
    let probe = QbTorrentProbe {
        hash: item.hash.clone(),
        infohash_v1: item.infohash_v1.clone(),
        infohash_v2: item.infohash_v2.clone(),
        name: String::new(),
    };
    probe_matches_hashes(&probe, hashes)
}

fn probe_matches_hashes(probe: &QbTorrentProbe, hashes: &[String]) -> bool {
    let hash = normalize_hash(&probe.hash);
    let v1 = normalize_hash(&probe.infohash_v1);
    let v2 = normalize_hash(&probe.infohash_v2);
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
    total_size: u64,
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
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct QbPreferencesRaw {
    limit_utp_rate: Option<bool>,
    limit_tcp_overhead: Option<bool>,
    alternative_speed_limits: Option<bool>,
    dl_limit: Option<i64>,
    up_limit: Option<i64>,
    /// 替代限速模式的限速值（仅读取，不参与常规限速展示，也不写入）。
    #[allow(dead_code)]
    alt_dl_limit: Option<i64>,
    /// 替代限速模式的限速值（仅读取，不参与常规限速展示，也不写入）。
    #[allow(dead_code)]
    alt_up_limit: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct QbTransferInfoRaw {
    up_info_speed: i64,
    dl_info_speed: i64,
    up_rate_limit: i64,
    dl_rate_limit: i64,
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
    fn probe_matches_exact_fields_and_only_v2_prefix() {
        let v1 = "0123456789abcdef0123456789abcdef01234567";
        let v2 = format!("{v1}abcdef0123456789abcdef01");
        assert_eq!(v2.len(), 64);
        let crafted = format!("{v1}{}", "b".repeat(24));
        let probe = QbTorrentProbe {
            hash: v1.to_ascii_uppercase(),
            infohash_v1: v1.to_ascii_uppercase(),
            infohash_v2: String::new(),
            name: String::new(),
        };
        assert!(probe_matches_hashes(&probe, &[v1.to_owned()]));
        assert!(!probe_matches_hashes(
            &probe,
            std::slice::from_ref(&crafted)
        ));
        assert!(!probe_matches_hashes(
            &probe,
            &["fedcba9876543210fedcba9876543210fedcba98".to_owned()]
        ));
        let v2_probe = QbTorrentProbe {
            hash: v1.to_owned(),
            infohash_v1: v1.to_owned(),
            infohash_v2: v2.clone(),
            name: String::new(),
        };
        assert!(probe_matches_hashes(&v2_probe, std::slice::from_ref(&v2)));
        assert!(probe_matches_hashes(&v2_probe, &[v1.to_owned()]));
        assert!(!probe_matches_hashes(&v2_probe, &[crafted]));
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
        assert_eq!(map_state("uploading", 1.0), DownloadStatus::Seeding);
        assert_eq!(map_state("error", 0.0), DownloadStatus::Failed);
        assert_eq!(map_state("downloading", 0.3), DownloadStatus::Downloading);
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
    fn qb_limit_maps_zero_to_unlimited() {
        assert_eq!(qb_limit(0), "-1");
        assert_eq!(qb_limit(1024), "1024");
    }
}
