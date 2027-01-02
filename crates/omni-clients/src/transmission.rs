//! Transmission JSON-RPC 原生驱动（`/transmission/rpc`）。
//!
//! 使用 HTTP Basic Auth，自动处理 `409 Conflict` 返回的
//! `X-Transmission-Session-Id` 并缓存在有界会话中（TTL 30 分钟），最多自动
//! 重试一次。password、Basic 认证头与 Session-Id 永不进入
//! `Debug`、错误文本或 API 响应。

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use omni_core::SpeedLimit;
use omni_storage::{DownloadStatus, DownloaderKind, DownloaderRecord};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use url::Url;

use crate::downloader::{
    AddTorrentRequest, DirectionSnapshot, DownloaderAddOutcome, DownloaderControlState,
    DownloaderTaskUpdate, DownloaderTorrent, MAX_TORRENT_FILE_ENTRIES, SnapshotBudget,
    TorrentDetail, TorrentFileEntry, TorrentSource, TransferSnapshot, endpoint_url, is_success,
    normalize_hash, sanitize_excerpt, sanitize_torrent_relative_path, status_error, status_message,
};
use crate::error::ClientError;
use crate::http::{DownloaderHttpRequest, HttpClient, HttpMethod};
use crate::redact::redact_exact_secrets;

/// Transmission 文件列表分批拉取的最大批次数（含二分重试），防止异常响应导致无界增长。
const MAX_FILE_BATCH_CALLS: usize = 2_000;
/// 大库列表/详情基础查询允许的最大响应体（32 MiB）。
///
/// 仅 `list_torrents`、`list_torrent_details` 的基础 `torrent-get` 与
/// `get_torrent_detail` 使用该上限；单任务控制、会话查询与文件分批查询沿用
/// 共享客户端默认的 4 MiB 上限，错误响应体仍限制在 64 KiB。
pub const MAX_TORRENT_LIST_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Transmission JSON-RPC 客户端。
pub struct TransmissionClient {
    http: HttpClient,
    downloader_id: i64,
    rpc_url: Url,
    password: Option<String>,
    authorization: Option<String>,
    timeout: Duration,
    state: std::sync::Arc<DownloaderControlState>,
    bypass_breaker: bool,
}

impl fmt::Debug for TransmissionClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransmissionClient")
            .field("downloader_id", &self.downloader_id)
            .field("kind", &"transmission")
            .field("password_configured", &self.password.is_some())
            .field("basic_auth_configured", &self.authorization.is_some())
            .finish()
    }
}

impl TransmissionClient {
    /// 由已解密下载器记录构造客户端。
    pub fn new(http: HttpClient, record: &DownloaderRecord) -> Result<Self, ClientError> {
        if record.kind != DownloaderKind::Transmission {
            return Err(ClientError::Config(
                "record is not a transmission downloader".to_owned(),
            ));
        }
        let base_url = record.base_url.trim().trim_end_matches('/');
        let parsed = Url::parse(base_url)
            .map_err(|_| ClientError::Config("invalid transmission base_url".to_owned()))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(ClientError::Config(
                "invalid transmission base_url".to_owned(),
            ));
        }
        let rpc_url = if parsed
            .path()
            .trim_end_matches('/')
            .ends_with("/transmission/rpc")
        {
            parsed
        } else {
            endpoint_url(base_url, "transmission/rpc")?
        };
        let username = record.username.clone().unwrap_or_default();
        let password = record.password.clone();
        let authorization = if record.username.is_some() || password.is_some() {
            let credentials = format!("{username}:{}", password.as_deref().unwrap_or_default());
            Some(format!("Basic {}", STANDARD.encode(credentials.as_bytes())))
        } else {
            None
        };
        let state = http.downloader_controls().state(record);
        Ok(Self {
            http,
            downloader_id: record.id,
            rpc_url,
            password,
            authorization,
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
        if let Some(authorization) = self.authorization.as_deref() {
            secrets.push(authorization.to_owned());
            if let Some(encoded) = authorization.strip_prefix("Basic ") {
                secrets.push(encoded.to_owned());
            }
        }
        if let Some(session_id) = self.state.tr_session_id() {
            secrets.push(session_id);
        }
        for value in extra {
            if !value.trim().is_empty() {
                secrets.push((*value).to_owned());
            }
        }
        secrets
    }

    async fn rpc(&self, method: &str, arguments: Value) -> Result<Value, ClientError> {
        self.rpc_with_limit(method, arguments, None).await
    }

    async fn rpc_with_limit(
        &self,
        method: &str,
        arguments: Value,
        max_response_bytes: Option<usize>,
    ) -> Result<Value, ClientError> {
        Ok(self
            .rpc_envelope::<Value>(
                method,
                arguments,
                max_response_bytes,
                "Transmission returned invalid json",
            )
            .await?
            .unwrap_or(Value::Null))
    }

    async fn rpc_typed<T: DeserializeOwned>(
        &self,
        method: &str,
        arguments: Value,
        max_response_bytes: Option<usize>,
        invalid_label: &str,
    ) -> Result<T, ClientError> {
        self.rpc_envelope::<T>(method, arguments, max_response_bytes, invalid_label)
            .await?
            .ok_or_else(|| {
                ClientError::InvalidResponse(format!("{invalid_label}: missing arguments"))
            })
    }

    async fn rpc_envelope<T: DeserializeOwned>(
        &self,
        method: &str,
        arguments: Value,
        max_response_bytes: Option<usize>,
        invalid_label: &str,
    ) -> Result<Option<T>, ClientError> {
        let payload = serde_json::to_vec(&json!({
            "method": method,
            "arguments": arguments,
        }))
        .map_err(|error| ClientError::Serialization(error.to_string()))?;
        let mut attempts = 0_u8;
        loop {
            if self.state.credentials_rejected() {
                return Err(ClientError::AuthRejected(
                    "Transmission authentication rejected".to_owned(),
                ));
            }
            let session_id = self.state.tr_session_id();
            let mut headers: Vec<(&str, &str)> = Vec::new();
            headers.push(("Content-Type", "application/json"));
            if let Some(authorization) = self.authorization.as_deref() {
                headers.push(("Authorization", authorization));
            }
            if let Some(session_id) = session_id.as_deref() {
                headers.push(("X-Transmission-Session-Id", session_id));
            }
            let secrets_owned = self.secret_strings(&[]);
            let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
            let response = self
                .http
                .downloader_request(DownloaderHttpRequest {
                    downloader_id: self.downloader_id,
                    control: self.state.as_ref(),
                    method: HttpMethod::Post,
                    url: &self.rpc_url,
                    headers: &headers,
                    body: Some(&payload),
                    timeout: self.timeout,
                    secrets: &secrets,
                    bypass_breaker: self.bypass_breaker,
                    max_response_bytes,
                })
                .await
                .map_err(|error| error.redact_secrets(&secrets))?;
            if response.status == 401 || response.status == 403 {
                self.state.mark_credentials_rejected();
                return Err(ClientError::AuthRejected(status_message(
                    response.status,
                    &response.body,
                    &secrets,
                    "Transmission authentication",
                )));
            }
            if response.status == 409 {
                let raw_sessions = response.header_values("x-transmission-session-id");
                let next_session = raw_sessions
                    .iter()
                    .map(|value| value.trim())
                    .find(|value| {
                        !value.is_empty()
                            && value.len() <= 4096
                            && !value.chars().any(char::is_control)
                    })
                    .map(str::to_owned);
                if attempts == 0 {
                    if let Some(next_session) = next_session {
                        attempts = attempts.saturating_add(1);
                        self.state.set_tr_session_id(next_session);
                        continue;
                    }
                }
                // 无论响应头里的 Session-Id 是否合法、是否已在重试后仍失败，都把全部
                // `X-Transmission-Session-Id` 响应头加入本次脱敏词表，防止 409 响应体回显的新 token 泄露。
                let mut redact_owned = self.secret_strings(&[]);
                for raw_session in raw_sessions {
                    if !raw_session.is_empty() {
                        redact_owned.push(raw_session.to_owned());
                    }
                    let trimmed = raw_session.trim();
                    if !trimmed.is_empty() && trimmed != raw_session {
                        redact_owned.push(trimmed.to_owned());
                    }
                }
                let redact: Vec<&str> = redact_owned.iter().map(String::as_str).collect();
                return Err(status_error(
                    response.status,
                    &response.body,
                    &redact,
                    "Transmission session handshake",
                ));
            }
            if !is_success(&response) {
                return Err(status_error(
                    response.status,
                    &response.body,
                    &secrets,
                    &format!("Transmission {method}"),
                ));
            }
            let parsed: TrRpcResponse<T> =
                serde_json::from_slice(&response.body).map_err(|error| {
                    ClientError::InvalidResponse(format!("{invalid_label}: {error}"))
                })?;
            let result = parsed.result.as_deref().unwrap_or("unknown");
            if result != "success" {
                let safe_result = sanitize_excerpt(result.as_bytes(), &secrets);
                return Err(ClientError::InvalidResponse(format!(
                    "Transmission {method} failed: {safe_result}"
                )));
            }
            self.state.clear_credentials_rejected();
            return Ok(parsed.arguments);
        }
    }

    /// `session-get`：返回 Transmission 版本号。
    pub async fn test_connection(&self) -> Result<String, ClientError> {
        let arguments = self.rpc("session-get", json!({})).await?;
        let version = arguments
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown");
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        Ok(redact_exact_secrets(version, &secrets))
    }

    /// `torrent-add`：磁力链使用 `filename`，`.torrent` 使用 base64 `metainfo`。
    ///
    /// `labels` / `seedRatioLimit` / `seedRatioMode` 不再随 `torrent-add` 发送
    /// （Transmission 3.00 忽略全部，4.1.5 忽略分享率）；标签、分享率与限速统一在
    /// `torrent-added` 后合并为一次 `torrent-set` 写入，`torrent-duplicate` 绝不覆盖
    /// 既有配置。
    pub async fn add_torrent(
        &self,
        request: &AddTorrentRequest,
    ) -> Result<DownloaderAddOutcome, ClientError> {
        let Some(source) = request.source.as_ref() else {
            return Err(ClientError::Config("torrent source is required".to_owned()));
        };
        if request.seeding_time_limit.is_some() {
            return Err(ClientError::Config(
                "Transmission does not support seeding_time_limit".to_owned(),
            ));
        }
        validate_ratio_limit(request.ratio_limit)?;
        let labels = validate_labels(&request.tags)?;
        let mut arguments = Map::new();
        match source {
            TorrentSource::Link(link) => {
                arguments.insert("filename".to_owned(), Value::String(link.clone()));
            }
            TorrentSource::Torrent { bytes, .. } => {
                arguments.insert("metainfo".to_owned(), Value::String(STANDARD.encode(bytes)));
            }
        }
        if let Some(save_path) = request
            .save_path
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            arguments.insert(
                "download-dir".to_owned(),
                Value::String(save_path.to_owned()),
            );
        }
        arguments.insert("paused".to_owned(), Value::Bool(request.paused));
        let result = self.rpc("torrent-add", Value::Object(arguments)).await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let (entry, duplicate) = if let Some(added) = result.get("torrent-added") {
            (added, false)
        } else if let Some(duplicate) = result.get("torrent-duplicate") {
            (duplicate, true)
        } else {
            return Err(ClientError::InvalidResponse(
                "Transmission torrent-add returned no torrent".to_owned(),
            ));
        };
        let raw_hash = entry
            .get("hashString")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ClientError::InvalidResponse("Transmission torrent-add returned no hash".to_owned())
            })?;
        let info_hash = normalize_hash(raw_hash).ok_or_else(|| {
            ClientError::InvalidResponse(
                "Transmission torrent-add returned an invalid hash".to_owned(),
            )
        })?;
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(|value| sanitize_output(value, &secrets, 512));
        let remote_id = entry.get("id").and_then(Value::as_i64).filter(|id| *id > 0);
        if !duplicate
            && (!labels.is_empty()
                || request.ratio_limit.is_some()
                || request.download_limit.is_some()
                || request.upload_limit.is_some())
        {
            // 优先使用 torrent-add 返回的合法正整数 id；缺失时退回规范化 info_hash，
            // 绝不静默跳过标签/分享率/限速写入。
            let target = match remote_id {
                Some(id) => json!(id),
                None => Value::String(info_hash.clone()),
            };
            let mut set_args = Map::new();
            set_args.insert("ids".to_owned(), json!([target.clone()]));
            if !labels.is_empty() {
                set_args.insert("labels".to_owned(), json!(labels));
            }
            if let Some(ratio) = request.ratio_limit {
                set_args.insert("seedRatioLimit".to_owned(), json!(ratio));
                set_args.insert("seedRatioMode".to_owned(), json!(1));
            }
            apply_limit_args(&mut set_args, request.download_limit, request.upload_limit);
            self.set_added_torrent(&target, &info_hash, Value::Object(set_args))
                .await?;
        }
        Ok(DownloaderAddOutcome {
            info_hash: Some(info_hash),
            duplicate,
            name,
            info_hash_v1: None,
            info_hash_v2: None,
            has_metadata: false,
        })
    }

    /// 对刚由 `torrent-add` 创建的种子写入标签/分享率/限速。
    ///
    /// 失败时按契约处理：可重试错误当场重试一次；重试成功后用定向 `torrent-get`
    /// 确认种子仍存在（防首次失败期间种子被外部删除导致重试变成 no-op success）；
    /// 仍失败时（认证拒绝/熔断除外）best-effort 回滚删除未配置的种子
    /// （`delete-local-data: false`），并保留原始错误类型与消息。
    async fn set_added_torrent(
        &self,
        target: &Value,
        info_hash: &str,
        arguments: Value,
    ) -> Result<(), ClientError> {
        let first_error = match self.rpc("torrent-set", arguments.clone()).await {
            Ok(_) => return Ok(()),
            Err(error) => error,
        };
        if !is_retryable_set_error(&first_error) {
            return Err(self.handle_set_failure(target, first_error).await);
        }
        match self.rpc("torrent-set", arguments).await {
            Ok(_) => match self.verify_torrent_exists(target, info_hash).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(ClientError::NotFound(
                    "Transmission torrent not found after torrent-set retry".to_owned(),
                )),
                Err(error) => Err(self.handle_set_failure(target, error).await),
            },
            Err(error) => Err(self.handle_set_failure(target, error).await),
        }
    }

    async fn verify_torrent_exists(
        &self,
        target: &Value,
        info_hash: &str,
    ) -> Result<bool, ClientError> {
        let response: TrTorrentsResponse<TrIdRaw> = self
            .rpc_typed(
                "torrent-get",
                json!({ "ids": [target.clone()], "fields": ["id", "hashString"] }),
                None,
                "Transmission returned invalid torrent ids",
            )
            .await?;
        let raw = torrents_from_response(response)?;
        let expected_id = target.as_i64();
        Ok(raw.iter().any(|item| {
            expected_id.is_none_or(|id| item.id == id)
                && normalize_hash(&item.hash_string).is_some_and(|hash| hash == info_hash)
        }))
    }

    async fn handle_set_failure(&self, target: &Value, error: ClientError) -> ClientError {
        if matches!(
            error,
            ClientError::AuthRejected(_) | ClientError::CircuitOpen(_)
        ) {
            warn_remote_unconfigured_torrent(self.downloader_id, "skipped_rollback");
            return append_error_hint(error, REMOTE_RESIDUE_HINT);
        }
        match self
            .rpc(
                "torrent-remove",
                json!({ "ids": [target.clone()], "delete-local-data": false }),
            )
            .await
        {
            Ok(_) => error,
            Err(_rollback_error) => {
                warn_remote_unconfigured_torrent(self.downloader_id, "rollback_failed");
                append_error_hint(error, REMOTE_RESIDUE_HINT)
            }
        }
    }

    /// `torrent-get`：归一化列表。
    pub async fn list_torrents(&self) -> Result<Vec<DownloaderTorrent>, ClientError> {
        let fields = [
            "id",
            "hashString",
            "name",
            "status",
            "percentDone",
            "rateDownload",
            "rateUpload",
            "eta",
            "totalSize",
            "downloadDir",
            "labels",
            "uploadRatio",
            "error",
            "errorString",
            "addedDate",
            "doneDate",
            "downloadLimit",
            "uploadLimit",
            "downloadLimited",
            "uploadLimited",
            "peersSendingToUs",
            "peersGettingFromUs",
            "isFinished",
        ];
        let response: TrTorrentsResponse<TrTorrentRaw> = self
            .rpc_typed(
                "torrent-get",
                json!({ "fields": fields }),
                Some(MAX_TORRENT_LIST_RESPONSE_BYTES),
                "Transmission returned invalid torrent list",
            )
            .await?;
        let raw = torrents_from_response(response)?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let mut torrents = Vec::with_capacity(raw.len());
        for item in raw {
            let Some(info_hash) = normalize_hash(&item.hash_string) else {
                continue;
            };
            let progress = if item.percent_done.is_finite() {
                item.percent_done.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let status = map_status(item.status, progress, item.error);
            let size_bytes = item.total_size;
            let downloaded_bytes = ((size_bytes as f64) * progress).round() as u64;
            let name = sanitize_output(&item.name, &secrets, 512);
            let save_path = sanitize_output(&item.download_dir, &secrets, 1024);
            let tags = item
                .labels
                .iter()
                .take(64)
                .map(|tag| sanitize_output(tag, &secrets, 128))
                .filter(|tag| !tag.is_empty())
                .collect();
            let error = if item.error != 0 {
                Some(sanitize_output(
                    if item.error_string.is_empty() {
                        "Transmission reported an error"
                    } else {
                        item.error_string.as_str()
                    },
                    &secrets,
                    256,
                ))
            } else {
                None
            };
            let (download_limit, download_limit_blocked) =
                tr_torrent_limit(item.download_limited, item.download_limit);
            let (upload_limit, upload_limit_blocked) =
                tr_torrent_limit(item.upload_limited, item.upload_limit);
            torrents.push(DownloaderTorrent {
                info_hash,
                info_hash_v1: None,
                info_hash_v2: None,
                has_metadata: true,
                name,
                status,
                progress,
                download_speed: item.rate_download.max(0) as u64,
                upload_speed: item.rate_upload.max(0) as u64,
                eta: if item.eta < 0 {
                    None
                } else {
                    Some(item.eta as u64)
                },
                size_bytes,
                downloaded_bytes,
                save_path,
                category: None,
                tags,
                ratio: tr_ratio(item.upload_ratio).0,
                ratio_infinite: tr_ratio(item.upload_ratio).1,
                seeds: item.peers_sending_to_us.map(|value| value.max(0) as u32),
                peers: item.peers_getting_from_us.map(|value| value.max(0) as u32),
                added_on: item.added_date.filter(|value| *value > 0),
                completion_on: item.done_date.filter(|value| *value > 0),
                error,
                download_limit,
                upload_limit,
                download_limit_blocked,
                upload_limit_blocked,
            });
        }
        Ok(torrents)
    }

    const DETAIL_FIELDS: [&'static str; 12] = [
        "id",
        "hashString",
        "name",
        "status",
        "percentDone",
        "totalSize",
        "uploadRatio",
        "secondsSeeding",
        "downloadDir",
        "files",
        "fileStats",
        "error",
    ];

    /// 轻量基础字段：不含 `files` / `fileStats`，避免大库单次响应超过 4 MiB。
    const BASE_FIELDS: [&'static str; 10] = [
        "id",
        "hashString",
        "name",
        "status",
        "percentDone",
        "totalSize",
        "uploadRatio",
        "secondsSeeding",
        "downloadDir",
        "error",
    ];

    /// 文件列表分批拉取字段。
    const FILE_FIELDS: [&'static str; 3] = ["id", "files", "fileStats"];

    /// 每批拉取文件列表的种子 ID 数量。
    const FILE_BATCH_SIZE: usize = 100;

    fn detail_from_raw(raw: TrDetailRaw, secrets: &[&str]) -> Option<TorrentDetail> {
        let hash = normalize_hash(&raw.hash_string)?;
        let progress = if raw.percent_done.is_finite() {
            raw.percent_done.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let is_downloading = matches!(raw.status, 1 | 2 | 3 | 4 | 7);
        let is_complete = progress >= 1.0;
        let state = match raw.status {
            0 if is_complete => "completed",
            0 => "paused",
            1 | 2 => "checking",
            3 => "queued",
            4 => "downloading",
            5 | 6 => "seeding",
            7 => "isolated",
            _ if is_complete => "completed",
            _ => "queued",
        };
        let state = if raw.error != 0 { "failed" } else { state }.to_owned();
        // status 0 表示已暂停（即使 percentDone 已到 1.0），不能视为正在做种。
        let is_seeding = is_complete && !is_downloading && raw.status != 0 && raw.error == 0;
        let file_stats = raw.file_stats;
        let raw_file_count = raw.files.len();
        let mut files = Vec::with_capacity(raw_file_count);
        for (index, file) in raw.files.into_iter().enumerate() {
            let Some(relative_path) = sanitize_torrent_relative_path(&file.name) else {
                continue;
            };
            let completed = file_stats.get(index).map_or(file.bytes_completed, |stat| {
                if file.bytes_completed > 0 {
                    file.bytes_completed
                } else {
                    stat.bytes_completed
                }
            });
            let file_progress = if file.length == 0 {
                if completed >= file.length { 1.0 } else { 0.0 }
            } else {
                (completed as f64 / file.length as f64).clamp(0.0, 1.0)
            };
            files.push(TorrentFileEntry {
                relative_path,
                size_bytes: file.length,
                progress: file_progress,
                is_complete: file_progress >= 1.0,
            });
        }
        Some(TorrentDetail {
            hash,
            name: sanitize_output(&raw.name, secrets, 512),
            state,
            progress,
            total_size_bytes: raw.total_size,
            ratio: tr_ratio(raw.upload_ratio).0,
            ratio_infinite: tr_ratio(raw.upload_ratio).1,
            seeding_time_secs: raw.seconds_seeding.max(0).unsigned_abs(),
            save_path: sanitize_output(&raw.download_dir, secrets, 1024),
            is_downloading,
            is_seeding,
            is_complete,
            files,
            raw_file_count,
        })
    }

    fn parse_details(
        response: TrTorrentsResponse<TrDetailRaw>,
        secrets: &[&str],
    ) -> Result<Vec<TorrentDetail>, ClientError> {
        let raw = torrents_from_response(response)?;
        if raw
            .iter()
            .any(|item| item.files.len() > MAX_TORRENT_FILE_ENTRIES)
        {
            return Err(ClientError::SnapshotLimit {
                limit: "torrent file count",
            });
        }
        let mut budget = SnapshotBudget::new();
        let mut details = Vec::with_capacity(raw.len());
        for item in raw {
            if let Some(detail) = Self::detail_from_raw(item, secrets) {
                budget.try_add_detail(&detail)?;
                details.push(detail);
            }
        }
        Ok(details)
    }

    async fn fetch_files_batches(
        &self,
        ids: &[i64],
        files_by_id: &mut HashMap<i64, TrFilesRaw>,
        budget: &mut SnapshotBudget,
    ) -> Result<(), ClientError> {
        let mut stack: Vec<Vec<i64>> = ids
            .chunks(Self::FILE_BATCH_SIZE)
            .map(<[i64]>::to_vec)
            .collect();
        stack.reverse();
        let mut batch_calls = 0_usize;
        while let Some(batch) = stack.pop() {
            // 二分重试也计入批次上限，防止异常响应导致批次数量无界增长。
            if batch_calls >= MAX_FILE_BATCH_CALLS {
                return Err(ClientError::SnapshotLimit {
                    limit: "file batch count",
                });
            }
            batch_calls = batch_calls.saturating_add(1);
            let result = match self
                .rpc_typed::<TrTorrentsResponse<TrFilesRaw>>(
                    "torrent-get",
                    json!({ "ids": batch, "fields": Self::FILE_FIELDS }),
                    None,
                    "Transmission returned invalid torrent files",
                )
                .await
            {
                Ok(result) => result,
                Err(ClientError::ResponseTooLarge { .. }) if batch.len() > 1 => {
                    // 单批仍超过 4 MiB：二分重试，直到单个种子；单种子超限仍失败。
                    let middle = batch.len() / 2;
                    stack.push(batch[middle..].to_vec());
                    stack.push(batch[..middle].to_vec());
                    continue;
                }
                Err(error) => return Err(error),
            };
            let raw = torrents_from_response(result)?;
            // 写入 files_by_id 之前先完成整批校验：任何一条超限都立即失败，
            // 不插入该批、不拉取后续批次，避免大文件列表在内存中累积。
            for item in &raw {
                if item.files.len() > MAX_TORRENT_FILE_ENTRIES {
                    return Err(ClientError::SnapshotLimit {
                        limit: "torrent file count",
                    });
                }
                budget.try_add_files(item.files.len().max(item.file_stats.len()))?;
                let path_bytes = item
                    .files
                    .iter()
                    .map(|file| file.name.len())
                    .fold(0_usize, usize::saturating_add);
                budget.try_add_path_bytes(path_bytes)?;
            }
            for item in raw {
                files_by_id.insert(item.id, item);
            }
        }
        Ok(())
    }

    /// `torrent-get`：先拉轻量基础字段，再按 100 个 ID 分批拉取文件列表，
    /// 每批响应仍受 4 MiB 上限约束（超限自动二分重试），并在流式接收每批文件时
    /// 立即执行快照聚合预算（文件条目数/路径字节数），超限立即中止、不插入该批。
    pub async fn list_torrent_details(&self) -> Result<Vec<TorrentDetail>, ClientError> {
        let response: TrTorrentsResponse<TrDetailRaw> = self
            .rpc_typed(
                "torrent-get",
                json!({ "fields": Self::BASE_FIELDS }),
                Some(MAX_TORRENT_LIST_RESPONSE_BYTES),
                "Transmission returned invalid torrent details",
            )
            .await?;
        let base = torrents_from_response(response)?;
        let ids: Vec<i64> = base
            .iter()
            .map(|item| item.id)
            .filter(|id| *id > 0)
            .collect();
        let mut files_by_id: HashMap<i64, TrFilesRaw> = HashMap::new();
        // 文件条目数/路径字节数已在流式接收每批文件时计入 budget，合并阶段不再重复累计。
        let mut budget = SnapshotBudget::new();
        self.fetch_files_batches(&ids, &mut files_by_id, &mut budget)
            .await?;
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let mut details = Vec::with_capacity(base.len());
        for mut item in base {
            if item.id > 0 {
                let Some(files) = files_by_id.remove(&item.id) else {
                    return Err(ClientError::InvalidResponse(format!(
                        "Transmission snapshot incomplete: missing files batch for torrent {}",
                        item.id
                    )));
                };
                item.files = files.files;
                item.file_stats = files.file_stats;
            }
            if item.files.len() > MAX_TORRENT_FILE_ENTRIES {
                return Err(ClientError::SnapshotLimit {
                    limit: "torrent file count",
                });
            }
            if let Some(detail) = Self::detail_from_raw(item, &secrets) {
                details.push(detail);
            }
        }
        Ok(details)
    }

    /// 查询单个种子实时详情；直接定向 `torrent-get`，空结果返回 `None`，
    /// 响应非法时直接上抛，绝不回退全量列表扫描。
    pub async fn get_torrent_detail(
        &self,
        info_hash: &str,
    ) -> Result<Option<TorrentDetail>, ClientError> {
        let Some(normalized) = normalize_hash(info_hash) else {
            return Ok(None);
        };
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let response: TrTorrentsResponse<TrDetailRaw> = self
            .rpc_typed(
                "torrent-get",
                json!({ "ids": [normalized], "fields": Self::DETAIL_FIELDS }),
                Some(MAX_TORRENT_LIST_RESPONSE_BYTES),
                "Transmission returned invalid torrent details",
            )
            .await?;
        let details = Self::parse_details(response, &secrets)?;
        Ok(details.into_iter().find(|detail| detail.hash == normalized))
    }

    async fn resolve_id(&self, info_hash: &str) -> Result<i64, ClientError> {
        let normalized = normalize_hash(info_hash)
            .ok_or_else(|| ClientError::Config("invalid transmission torrent hash".to_owned()))?;
        let response: TrTorrentsResponse<TrIdRaw> = self
            .rpc_typed(
                "torrent-get",
                json!({ "ids": [normalized], "fields": ["id", "hashString"] }),
                None,
                "Transmission returned invalid torrent ids",
            )
            .await?;
        let raw = torrents_from_response(response)?;
        let entry = raw
            .into_iter()
            .find(|item| normalize_hash(&item.hash_string).is_some_and(|hash| hash == normalized))
            .ok_or_else(|| ClientError::NotFound("transmission torrent not found".to_owned()))?;
        if entry.id <= 0 {
            return Err(ClientError::InvalidResponse(
                "Transmission torrent-get returned an invalid id".to_owned(),
            ));
        }
        Ok(entry.id)
    }

    /// `torrent-stop`。
    pub async fn pause(&self, info_hash: &str) -> Result<(), ClientError> {
        let id = self.resolve_id(info_hash).await?;
        self.rpc("torrent-stop", json!({ "ids": [id] })).await?;
        Ok(())
    }

    /// `torrent-start`。
    pub async fn resume(&self, info_hash: &str) -> Result<(), ClientError> {
        let id = self.resolve_id(info_hash).await?;
        self.rpc("torrent-start", json!({ "ids": [id] })).await?;
        Ok(())
    }

    async fn session_get(&self) -> Result<TrSessionRaw, ClientError> {
        let arguments = self.rpc("session-get", json!({})).await?;
        serde_json::from_value(arguments).map_err(|error| {
            ClientError::InvalidResponse(format!(
                "Transmission returned invalid session settings: {error}"
            ))
        })
    }

    /// 将期望限速量化为 Transmission 实际可设置的有效字节/秒。
    #[must_use]
    pub fn quantize_limit(bytes: u64) -> u64 {
        bytes_to_kilobytes(bytes).saturating_mul(1000)
    }

    /// 一次读取传输快照：先读 `session-stats`（速度），最后读 `session-get`（常规/备用
    /// 限速、风险开关）。限速是随后写入决策的依据，读得越晚越不容易用旧值覆盖用户刚改的限速。
    pub async fn transfer_snapshot(&self) -> Result<TransferSnapshot, ClientError> {
        let stats_value = self.rpc("session-stats", json!({})).await?;
        let raw = self.session_get().await?;
        let stats: TrSessionStatsRaw = serde_json::from_value(stats_value).map_err(|error| {
            ClientError::InvalidResponse(format!(
                "Transmission returned invalid session stats: {error}"
            ))
        })?;
        let regular = tr_session_limits(&raw);
        Ok(TransferSnapshot {
            upload: DirectionSnapshot {
                regular: regular.0,
                alt: tr_alt_limit(raw.alt_speed_up),
                speed_bps: stats.upload_speed as u64,
            },
            download: DirectionSnapshot {
                regular: regular.1,
                alt: tr_alt_limit(raw.alt_speed_down),
                speed_bps: stats.download_speed as u64,
            },
            bypass_risks: Vec::new(),
            utp_rate_limited: None,
            tcp_overhead_limited: None,
            alt_speed_enabled: raw.alt_speed_enabled == Some(true),
        })
    }

    /// `session-set`：一次写入四通道限速（kB/s，非零按 1 kB/s 向下取整，至少 1）。
    ///
    /// 常规方向同时写启用标志；备用方向没有启用开关，0 表示完全停止。
    /// 绝不发送 `alt-speed-enabled`，也不触碰替代限速模式。
    pub async fn set_global_transfer_limits(
        &self,
        writes: [Option<SpeedLimit>; 4],
    ) -> Result<(), ClientError> {
        let mut arguments = Map::new();
        for (key, update) in [
            "speed-limit-up",
            "speed-limit-down",
            "alt-speed-up",
            "alt-speed-down",
        ]
        .into_iter()
        .zip(writes)
        {
            let Some(update) = update else {
                continue;
            };
            if key.starts_with("speed-limit-") {
                arguments.insert(format!("{key}-enabled"), Value::Bool(update.enabled));
            }
            arguments.insert(key.to_owned(), json!(bytes_to_kilobytes(update.bytes)));
        }
        if arguments.is_empty() {
            return Ok(());
        }
        self.rpc("session-set", Value::Object(arguments)).await?;
        Ok(())
    }

    /// `torrent-remove`（`delete-local-data`）。
    pub async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), ClientError> {
        let id = self.resolve_id(info_hash).await?;
        self.rpc(
            "torrent-remove",
            json!({ "ids": [id], "delete-local-data": delete_files }),
        )
        .await?;
        Ok(())
    }

    /// `torrent-set`（限速/标签/分享率）与 `torrent-set-location`（保存路径）。
    pub async fn update(
        &self,
        info_hash: &str,
        update: &DownloaderTaskUpdate,
    ) -> Result<(), ClientError> {
        if update.seeding_time_limit.is_some() {
            return Err(ClientError::Config(
                "Transmission does not support seeding_time_limit".to_owned(),
            ));
        }
        validate_ratio_limit(update.ratio_limit)?;
        let labels = match update.tags.as_ref() {
            Some(tags) => Some(validate_labels(tags)?),
            None => None,
        };
        let id = self.resolve_id(info_hash).await?;
        let mut arguments = Map::new();
        arguments.insert("ids".to_owned(), json!([id]));
        apply_limit_args(&mut arguments, update.download_limit, update.upload_limit);
        if let Some(tags) = labels {
            arguments.insert("labels".to_owned(), json!(tags));
        }
        if let Some(ratio) = update.ratio_limit {
            arguments.insert("seedRatioLimit".to_owned(), json!(ratio));
            arguments.insert("seedRatioMode".to_owned(), json!(1));
        }
        if arguments.len() > 1 {
            self.rpc("torrent-set", Value::Object(arguments)).await?;
        }
        if let Some(location) = update
            .save_path
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            self.rpc(
                "torrent-set-location",
                json!({ "ids": [id], "location": location, "move": true }),
            )
            .await?;
        }
        Ok(())
    }
}

/// API 契约单位为 bytes/s，Transmission RPC 的 `speed-limit-*` 单位为 kB/s
///（1 kB/s = 1000 bytes/s，见 Transmission `libtransmission/values.h` 的
/// `Kilo = 1000U`）；非零值向下取整到 kB/s 并至少保留 1 kB/s，避免超过请求 cap。
/// 注意：非零且小于 1000 bytes/s 的请求会向上保留最小 1 kB/s，实际限速可能高于
/// 亚 kB 请求；除法结果再饱和到 `i32::MAX` kB/s，防止直接调用客户端时溢出
/// Transmission 的整型字段。
fn bytes_to_kilobytes(bytes: u64) -> u64 {
    if bytes == 0 {
        0
    } else {
        (bytes / 1000).max(1).min(i32::MAX as u64)
    }
}

/// 读取方向限速：`limited == false` 为不限速；`limited == true && limit > 0`
/// 换算为 bytes/s；`limited == true && limit == 0` 表示该方向禁止传输（已停传），
/// 映射为 `blocked = true` 且 `limit = None`；异常负值按未限速处理。
fn tr_torrent_limit(limited: bool, kilobytes: i64) -> (Option<u64>, bool) {
    if !limited {
        return (None, false);
    }
    if kilobytes > 0 {
        (Some((kilobytes as u64).saturating_mul(1000)), false)
    } else if kilobytes == 0 {
        (None, true)
    } else {
        (None, false)
    }
}

/// 由 `session-get` 的常规限速字段换算全局限速。
///
/// 数值与启用标志原样保留：即使 `enabled == false`，`speed-limit-up/down`
/// 的非零预设值也绝不清零（恢复时需精确写回）。
fn tr_session_limits(raw: &TrSessionRaw) -> (SpeedLimit, SpeedLimit) {
    (
        SpeedLimit {
            bytes: tr_limit_bytes(raw.speed_limit_up),
            enabled: raw.speed_limit_up_enabled == Some(true),
        },
        SpeedLimit {
            bytes: tr_limit_bytes(raw.speed_limit_down),
            enabled: raw.speed_limit_down_enabled == Some(true),
        },
    )
}

fn tr_limit_bytes(kilobytes: Option<i64>) -> u64 {
    kilobytes
        .unwrap_or(0)
        .max(0)
        .unsigned_abs()
        .saturating_mul(1000)
}

/// Transmission 备用限速没有启用开关：0 是“完全停止”，按硬上限 0 表示。带宽层看似不限速，
/// 但种子层的 `is_piece_transfer_allowed` 会禁止传输（3.00 与 4.1.5 相同，真机验证过）。
fn tr_alt_limit(kilobytes: Option<i64>) -> SpeedLimit {
    SpeedLimit {
        bytes: tr_limit_bytes(kilobytes),
        enabled: true,
    }
}

/// 写入方向限速：0 关闭并保留预设值，非零按 kB/s 取整。
fn apply_limit_args(
    arguments: &mut Map<String, Value>,
    download_limit: Option<u64>,
    upload_limit: Option<u64>,
) {
    match download_limit {
        Some(0) => {
            arguments.insert("downloadLimited".to_owned(), Value::Bool(false));
        }
        Some(limit) => {
            arguments.insert("downloadLimited".to_owned(), Value::Bool(true));
            arguments.insert("downloadLimit".to_owned(), json!(bytes_to_kilobytes(limit)));
        }
        None => {}
    }
    match upload_limit {
        Some(0) => {
            arguments.insert("uploadLimited".to_owned(), Value::Bool(false));
        }
        Some(limit) => {
            arguments.insert("uploadLimited".to_owned(), Value::Bool(true));
            arguments.insert("uploadLimit".to_owned(), json!(bytes_to_kilobytes(limit)));
        }
        None => {}
    }
}

/// 统一标签校验/清洗：去首尾空白、拒绝空字符串/控制字符/逗号，保持顺序去重。
fn validate_labels(raw: &[String]) -> Result<Vec<String>, ClientError> {
    let mut labels = Vec::with_capacity(raw.len());
    for label in raw {
        let trimmed = label.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.contains(',') {
            return Err(ClientError::Config(
                "Transmission labels must be non-empty and must not contain control characters or commas"
                    .to_owned(),
            ));
        }
        if !labels.iter().any(|existing| existing == trimmed) {
            labels.push(trimmed.to_owned());
        }
    }
    Ok(labels)
}

/// 校验分享率上限为有限非负数，避免直接调用客户端时把 NaN/Infinity 序列化为 `null`。
fn validate_ratio_limit(ratio: Option<f64>) -> Result<(), ClientError> {
    if let Some(ratio) = ratio {
        if !ratio.is_finite() || ratio < 0.0 {
            return Err(ClientError::Config(
                "Transmission ratio_limit must be a finite non-negative number".to_owned(),
            ));
        }
    }
    Ok(())
}

/// 取出 `torrent-get` 响应中的 `torrents` 字段；缺失一律视为非法响应，禁止静默变空。
fn torrents_from_response<T>(response: TrTorrentsResponse<T>) -> Result<Vec<T>, ClientError> {
    response.torrents.ok_or_else(|| {
        ClientError::InvalidResponse(
            "Transmission torrent-get response missing torrents field".to_owned(),
        )
    })
}

/// `torrent-set` 失败是否应当当场重试一次：排除认证拒绝、本地配置、熔断与不可重试 4xx（仅 408/429 可重试）。
fn is_retryable_set_error(error: &ClientError) -> bool {
    !matches!(
        error,
        ClientError::AuthRejected(_)
            | ClientError::Config(_)
            | ClientError::CircuitOpen(_)
            | ClientError::Status {
                status: 400..=499,
                ..
            } if !matches!(
                error,
                ClientError::Status {
                    status: 408 | 429,
                    ..
                }
            )
    )
}

const REMOTE_RESIDUE_HINT: &str =
    "; remote may retain an unconfigured torrent (远端可能残留未配置种子)";

fn warn_remote_unconfigured_torrent(downloader_id: i64, reason: &'static str) {
    tracing::warn!(
        downloader_id,
        reason,
        "Transmission torrent-set failed after torrent-add; remote may retain an unconfigured torrent (远端可能残留未配置种子)"
    );
}

/// 保留原始错误类型与消息，仅在文本末尾追加远端残留提示；无文本字段的变体转为
/// `InvalidResponse`，避免吞掉原始失败语义。
fn append_error_hint(error: ClientError, hint: &str) -> ClientError {
    match error {
        ClientError::Http(message) => ClientError::Http(format!("{message}{hint}")),
        ClientError::Timeout(message) => ClientError::Timeout(format!("{message}{hint}")),
        ClientError::Config(message) => ClientError::Config(format!("{message}{hint}")),
        ClientError::InvalidResponse(message) => {
            ClientError::InvalidResponse(format!("{message}{hint}"))
        }
        ClientError::Status { status, message } => ClientError::Status {
            status,
            message: format!("{message}{hint}"),
        },
        ClientError::AuthRejected(message) => ClientError::AuthRejected(format!("{message}{hint}")),
        ClientError::NotFound(message) => ClientError::NotFound(format!("{message}{hint}")),
        ClientError::CircuitOpen(message) => ClientError::CircuitOpen(format!("{message}{hint}")),
        ClientError::Busy(message) => ClientError::Busy(format!("{message}{hint}")),
        ClientError::ProvidersFailed(message) => {
            ClientError::ProvidersFailed(format!("{message}{hint}"))
        }
        ClientError::Recognition(message) => ClientError::Recognition(format!("{message}{hint}")),
        ClientError::Serialization(message) => {
            ClientError::Serialization(format!("{message}{hint}"))
        }
        ClientError::Cache(message) => ClientError::Cache(format!("{message}{hint}")),
        ClientError::ResponseTooLarge { limit } => ClientError::InvalidResponse(format!(
            "response body exceeds the {limit} byte limit{hint}"
        )),
        ClientError::SnapshotLimit { limit } => ClientError::InvalidResponse(format!(
            "downloader snapshot exceeds safety limit: {limit}{hint}"
        )),
        ClientError::RateLimited { retry_after_ms } => ClientError::RateLimited { retry_after_ms },
        ClientError::NoProvider => ClientError::NoProvider,
    }
}

fn map_status(status: i64, progress: f64, error: i64) -> DownloadStatus {
    if error != 0 {
        return DownloadStatus::Failed;
    }
    match status {
        0 => {
            if progress >= 1.0 {
                DownloadStatus::Completed
            } else {
                DownloadStatus::Paused
            }
        }
        // status 7（TR_STATUS_ISOLATED）与 detail_from_raw 的 is_downloading 保持一致，归为下载中。
        1..=4 | 7 => DownloadStatus::Downloading,
        5 | 6 => DownloadStatus::Seeding,
        _ => DownloadStatus::Queued,
    }
}

/// Transmission `uploadRatio`：`-2` (`TR_RATIO_INF`) 为无限，`-1` (`TR_RATIO_NA`) 为无数据。
fn tr_ratio(raw: f64) -> (f64, bool) {
    if raw == -2.0 {
        (0.0, true)
    } else if raw.is_finite() && raw >= 0.0 {
        (raw, false)
    } else {
        (0.0, false)
    }
}

fn sanitize_output(raw: &str, secrets: &[&str], max_chars: usize) -> String {
    let redacted = redact_exact_secrets(raw, secrets);
    redacted
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[derive(Debug, Deserialize)]
struct TrRpcResponse<T> {
    result: Option<String>,
    arguments: Option<T>,
}

#[derive(Debug, Deserialize)]
struct TrTorrentsResponse<T> {
    torrents: Option<Vec<T>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TrTorrentRaw {
    #[serde(rename = "hashString")]
    hash_string: String,
    name: String,
    status: i64,
    #[serde(rename = "percentDone")]
    percent_done: f64,
    #[serde(rename = "rateDownload")]
    rate_download: i64,
    #[serde(rename = "rateUpload")]
    rate_upload: i64,
    eta: i64,
    #[serde(rename = "totalSize")]
    total_size: u64,
    #[serde(rename = "downloadDir")]
    download_dir: String,
    labels: Vec<String>,
    #[serde(rename = "uploadRatio")]
    upload_ratio: f64,
    error: i64,
    #[serde(rename = "errorString")]
    error_string: String,
    #[serde(rename = "addedDate")]
    added_date: Option<i64>,
    #[serde(rename = "doneDate")]
    done_date: Option<i64>,
    #[serde(rename = "downloadLimit")]
    download_limit: i64,
    #[serde(rename = "uploadLimit")]
    upload_limit: i64,
    #[serde(rename = "downloadLimited")]
    download_limited: bool,
    #[serde(rename = "uploadLimited")]
    upload_limited: bool,
    #[serde(rename = "peersSendingToUs")]
    peers_sending_to_us: Option<i64>,
    #[serde(rename = "peersGettingFromUs")]
    peers_getting_from_us: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TrDetailRaw {
    id: i64,
    #[serde(rename = "hashString")]
    hash_string: String,
    name: String,
    status: i64,
    #[serde(rename = "percentDone")]
    percent_done: f64,
    #[serde(rename = "totalSize")]
    total_size: u64,
    #[serde(rename = "uploadRatio")]
    upload_ratio: f64,
    #[serde(rename = "secondsSeeding")]
    seconds_seeding: i64,
    #[serde(rename = "downloadDir")]
    download_dir: String,
    files: Vec<TrFileRaw>,
    #[serde(rename = "fileStats")]
    file_stats: Vec<TrFileStatRaw>,
    error: i64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TrFilesRaw {
    id: i64,
    files: Vec<TrFileRaw>,
    #[serde(rename = "fileStats")]
    file_stats: Vec<TrFileStatRaw>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TrFileRaw {
    name: String,
    length: u64,
    #[serde(rename = "bytesCompleted")]
    bytes_completed: u64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct TrFileStatRaw {
    #[serde(rename = "bytesCompleted")]
    bytes_completed: u64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct TrIdRaw {
    id: i64,
    #[serde(rename = "hashString")]
    hash_string: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct TrSessionRaw {
    #[serde(rename = "speed-limit-up")]
    speed_limit_up: Option<i64>,
    #[serde(rename = "speed-limit-up-enabled")]
    speed_limit_up_enabled: Option<bool>,
    #[serde(rename = "speed-limit-down")]
    speed_limit_down: Option<i64>,
    #[serde(rename = "speed-limit-down-enabled")]
    speed_limit_down_enabled: Option<bool>,
    #[serde(rename = "alt-speed-up")]
    alt_speed_up: Option<i64>,
    #[serde(rename = "alt-speed-down")]
    alt_speed_down: Option<i64>,
    #[serde(rename = "alt-speed-enabled")]
    alt_speed_enabled: Option<bool>,
}

/// 3.00 的速度是小数（`12345.0000`），4.x 是整数，统一用 `f64` 接。
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct TrSessionStatsRaw {
    #[serde(rename = "uploadSpeed")]
    upload_speed: f64,
    #[serde(rename = "downloadSpeed")]
    download_speed: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_details_rejects_missing_torrents_field() {
        let error = TransmissionClient::parse_details(
            TrTorrentsResponse::<TrDetailRaw> { torrents: None },
            &[],
        )
        .expect_err("missing torrents field must be malformed");
        assert!(matches!(error, ClientError::InvalidResponse(_)));
    }

    #[test]
    fn completed_paused_torrent_is_complete_but_not_seeding() {
        let raw = TrDetailRaw {
            hash_string: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            status: 0,
            percent_done: 1.0,
            ..TrDetailRaw::default()
        };
        let detail = TransmissionClient::detail_from_raw(raw, &[]).expect("detail");
        assert!(detail.is_complete);
        assert!(!detail.is_downloading);
        assert!(
            !detail.is_seeding,
            "status 0 complete torrent must not seed"
        );
        assert_eq!(detail.state, "completed");

        for status in [5, 6] {
            let raw = TrDetailRaw {
                hash_string: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                status,
                percent_done: 1.0,
                ..TrDetailRaw::default()
            };
            let detail = TransmissionClient::detail_from_raw(raw, &[]).expect("detail");
            assert!(detail.is_complete);
            assert!(detail.is_seeding, "status {status} must still seed");
        }
    }

    #[test]
    fn status_mapping_and_limit_args() {
        assert_eq!(map_status(0, 0.4, 0), DownloadStatus::Paused);
        assert_eq!(map_status(0, 1.0, 0), DownloadStatus::Completed);
        assert_eq!(map_status(4, 0.5, 0), DownloadStatus::Downloading);
        assert_eq!(map_status(6, 1.0, 0), DownloadStatus::Seeding);
        assert_eq!(map_status(7, 0.5, 0), DownloadStatus::Downloading);
        assert_eq!(map_status(4, 0.5, 2), DownloadStatus::Failed);
        let mut args = Map::new();
        apply_limit_args(&mut args, Some(0), Some(1024));
        assert_eq!(args.get("downloadLimited"), Some(&Value::Bool(false)));
        assert_eq!(args.get("uploadLimited"), Some(&Value::Bool(true)));
        assert_eq!(args.get("uploadLimit"), Some(&json!(1)));
        let mut args = Map::new();
        apply_limit_args(&mut args, Some(1_048_576), Some(1));
        assert_eq!(args.get("downloadLimited"), Some(&Value::Bool(true)));
        assert_eq!(args.get("downloadLimit"), Some(&json!(1048)));
        assert_eq!(args.get("uploadLimit"), Some(&json!(1)));
        assert_eq!(bytes_to_kilobytes(1_048_576), 1048);
        assert_eq!(bytes_to_kilobytes(999), 1);
        assert_eq!(bytes_to_kilobytes(1), 1);
        assert_eq!(bytes_to_kilobytes(0), 0);
        assert_eq!(bytes_to_kilobytes(u64::MAX), i32::MAX as u64);
    }

    #[test]
    fn torrent_limit_blocks_zero_limit_and_ignores_negative_values() {
        assert_eq!(tr_torrent_limit(false, 0), (None, false));
        assert_eq!(tr_torrent_limit(false, 1024), (None, false));
        assert_eq!(tr_torrent_limit(true, 0), (None, true));
        assert_eq!(tr_torrent_limit(true, 1024), (Some(1_024_000), false));
        assert_eq!(tr_torrent_limit(true, -5), (None, false));
    }

    #[test]
    fn labels_are_trimmed_rejected_and_deduplicated_in_order() {
        assert_eq!(
            validate_labels(&[" hd ".to_owned(), "hd".to_owned(), "pt".to_owned()])
                .expect("valid labels"),
            vec!["hd".to_owned(), "pt".to_owned()]
        );
        for invalid in ["", "  ", "a,b", "bad\u{0007}"] {
            assert!(
                matches!(
                    validate_labels(&[invalid.to_owned()]),
                    Err(ClientError::Config(_))
                ),
                "{invalid:?} must be rejected"
            );
        }
    }

    #[test]
    fn ratio_limit_and_retryable_set_errors_are_validated() {
        assert!(validate_ratio_limit(None).is_ok());
        assert!(validate_ratio_limit(Some(0.0)).is_ok());
        assert!(validate_ratio_limit(Some(2.5)).is_ok());
        for bad in [-0.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                validate_ratio_limit(Some(bad)),
                Err(ClientError::Config(_))
            ));
        }
        assert!(is_retryable_set_error(&ClientError::Status {
            status: 408,
            message: String::new(),
        }));
        assert!(is_retryable_set_error(&ClientError::Status {
            status: 429,
            message: String::new(),
        }));
        assert!(is_retryable_set_error(&ClientError::Status {
            status: 503,
            message: String::new(),
        }));
        for non_retryable in [400, 404, 409, 413, 422] {
            assert!(
                !is_retryable_set_error(&ClientError::Status {
                    status: non_retryable,
                    message: String::new(),
                }),
                "HTTP {non_retryable} must not be retried"
            );
        }
    }
}
