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
use omni_storage::{DownloadStatus, DownloaderKind, DownloaderRecord};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::downloader::{
    AddTorrentRequest, DirectionLimitUpdate, DownloaderAddOutcome, DownloaderControlRegistry,
    DownloaderTaskUpdate, DownloaderTorrent, GlobalTransferLimits, GlobalTransferStatus,
    MAX_DOWNLOADER_TORRENTS, MAX_TORRENT_FILE_ENTRIES, SnapshotBudget, TR_ALT_SPEED_ENABLED,
    ThrottlePreflight, TorrentDetail, TorrentFileEntry, TorrentSource, endpoint_url, is_success,
    normalize_hash, sanitize_excerpt, sanitize_torrent_relative_path, status_error,
};
use crate::error::ClientError;
use crate::http::{DownloaderHttpRequest, HttpClient, HttpMethod};
use crate::redact::redact_exact_secrets;

/// Transmission JSON-RPC 客户端。
pub struct TransmissionClient {
    http: HttpClient,
    downloader_id: i64,
    rpc_url: Url,
    password: Option<String>,
    authorization: Option<String>,
    timeout: Duration,
    controls: std::sync::Arc<DownloaderControlRegistry>,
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
        let controls = http.downloader_controls();
        Ok(Self {
            http,
            downloader_id: record.id,
            rpc_url,
            password,
            authorization,
            timeout: Duration::from_secs(record.timeout_secs.clamp(1, 300).unsigned_abs()),
            controls,
        })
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
        if let Some(session_id) = self.controls.state(self.downloader_id).tr_session_id() {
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
        let payload = serde_json::to_vec(&json!({
            "method": method,
            "arguments": arguments,
        }))
        .map_err(|error| ClientError::Serialization(error.to_string()))?;
        let mut attempts = 0_u8;
        loop {
            let session_id = self.controls.state(self.downloader_id).tr_session_id();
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
                    method: HttpMethod::Post,
                    url: &self.rpc_url,
                    headers: &headers,
                    body: Some(&payload),
                    timeout: self.timeout,
                    secrets: &secrets,
                })
                .await
                .map_err(|error| error.redact_secrets(&secrets))?;
            if response.status == 409 {
                let next_session = response
                    .header("x-transmission-session-id")
                    .map(str::trim)
                    .filter(|value| {
                        !value.is_empty()
                            && value.len() <= 4096
                            && !value.chars().any(char::is_control)
                    })
                    .map(str::to_owned);
                if attempts == 0 {
                    if let Some(next_session) = next_session {
                        attempts = attempts.saturating_add(1);
                        self.controls
                            .state(self.downloader_id)
                            .set_tr_session_id(next_session);
                        continue;
                    }
                }
                return Err(status_error(
                    response.status,
                    &response.body,
                    &secrets,
                    "Transmission session handshake",
                ));
            }
            if response.status == 401 || response.status == 403 {
                return Err(ClientError::Status {
                    status: response.status,
                    message: "Transmission authentication failed".to_owned(),
                });
            }
            if !is_success(&response) {
                return Err(status_error(
                    response.status,
                    &response.body,
                    &secrets,
                    &format!("Transmission {method}"),
                ));
            }
            let parsed: Value = serde_json::from_slice(&response.body).map_err(|error| {
                ClientError::InvalidResponse(format!("Transmission returned invalid json: {error}"))
            })?;
            let result = parsed
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if result != "success" {
                let safe_result = sanitize_excerpt(result.as_bytes(), &secrets);
                return Err(ClientError::InvalidResponse(format!(
                    "Transmission {method} failed: {safe_result}"
                )));
            }
            return Ok(parsed.get("arguments").cloned().unwrap_or(Value::Null));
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
    pub async fn add_torrent(
        &self,
        request: &AddTorrentRequest,
    ) -> Result<DownloaderAddOutcome, ClientError> {
        let Some(source) = request.source.as_ref() else {
            return Err(ClientError::Config("torrent source is required".to_owned()));
        };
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
        if !request.tags.is_empty() {
            arguments.insert("labels".to_owned(), json!(request.tags));
        }
        if let Some(ratio) = request.ratio_limit {
            arguments.insert("seedRatioLimit".to_owned(), json!(ratio));
            arguments.insert("seedRatioMode".to_owned(), json!(1));
        }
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
        let remote_id = entry.get("id").and_then(Value::as_i64);
        if !duplicate && (request.download_limit.is_some() || request.upload_limit.is_some()) {
            if let Some(id) = remote_id {
                let mut set_args = Map::new();
                set_args.insert("ids".to_owned(), json!([id]));
                apply_limit_args(&mut set_args, request.download_limit, request.upload_limit);
                self.rpc("torrent-set", Value::Object(set_args)).await?;
            }
        }
        Ok(DownloaderAddOutcome {
            info_hash: Some(info_hash),
            duplicate,
            name,
            info_hash_v1: None,
            info_hash_v2: None,
        })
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
        let result = self.rpc("torrent-get", json!({ "fields": fields })).await?;
        let raw: Vec<TrTorrentRaw> = result
            .get("torrents")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                ClientError::InvalidResponse(format!(
                    "Transmission returned invalid torrent list: {error}"
                ))
            })?
            .unwrap_or_default();
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let mut torrents = Vec::with_capacity(raw.len().min(MAX_DOWNLOADER_TORRENTS));
        for item in raw.into_iter().take(MAX_DOWNLOADER_TORRENTS) {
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
            torrents.push(DownloaderTorrent {
                info_hash,
                info_hash_v1: None,
                info_hash_v2: None,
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
                ratio: if item.upload_ratio.is_finite() {
                    item.upload_ratio.max(0.0)
                } else {
                    0.0
                },
                seeds: item.peers_sending_to_us.map(|value| value.max(0) as u32),
                peers: item.peers_getting_from_us.map(|value| value.max(0) as u32),
                added_on: item.added_date.filter(|value| *value > 0),
                completion_on: item.done_date.filter(|value| *value > 0),
                error,
                download_limit: if item.download_limited && item.download_limit > 0 {
                    Some((item.download_limit as u64).saturating_mul(1024))
                } else {
                    None
                },
                upload_limit: if item.upload_limited && item.upload_limit > 0 {
                    Some((item.upload_limit as u64).saturating_mul(1024))
                } else {
                    None
                },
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
            ratio: if raw.upload_ratio.is_finite() {
                raw.upload_ratio.max(0.0)
            } else {
                0.0
            },
            seeding_time_secs: raw.seconds_seeding.max(0).unsigned_abs(),
            save_path: sanitize_output(&raw.download_dir, secrets, 1024),
            is_downloading,
            is_seeding,
            is_complete,
            files,
            raw_file_count,
        })
    }

    fn parse_details(result: &Value, secrets: &[&str]) -> Result<Vec<TorrentDetail>, ClientError> {
        let torrents_value = result.get("torrents").ok_or_else(|| {
            ClientError::InvalidResponse(
                "Transmission torrent-get response missing torrents field".to_owned(),
            )
        })?;
        let raw: Vec<TrDetailRaw> =
            serde_json::from_value(torrents_value.clone()).map_err(|error| {
                ClientError::InvalidResponse(format!(
                    "Transmission returned invalid torrent details: {error}"
                ))
            })?;
        if raw.len() > MAX_DOWNLOADER_TORRENTS {
            return Err(ClientError::SnapshotLimit {
                limit: "torrent count",
            });
        }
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
            if batch_calls >= MAX_DOWNLOADER_TORRENTS {
                return Err(ClientError::SnapshotLimit {
                    limit: "file batch count",
                });
            }
            batch_calls = batch_calls.saturating_add(1);
            let result = match self
                .rpc(
                    "torrent-get",
                    json!({ "ids": batch, "fields": Self::FILE_FIELDS }),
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
            let torrents_value = result.get("torrents").ok_or_else(|| {
                ClientError::InvalidResponse(
                    "Transmission torrent-get response missing torrents field".to_owned(),
                )
            })?;
            let raw: Vec<TrFilesRaw> =
                serde_json::from_value(torrents_value.clone()).map_err(|error| {
                    ClientError::InvalidResponse(format!(
                        "Transmission returned invalid torrent files: {error}"
                    ))
                })?;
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
        let result = self
            .rpc("torrent-get", json!({ "fields": Self::BASE_FIELDS }))
            .await?;
        let torrents_value = result.get("torrents").ok_or_else(|| {
            ClientError::InvalidResponse(
                "Transmission torrent-get response missing torrents field".to_owned(),
            )
        })?;
        let base: Vec<TrDetailRaw> =
            serde_json::from_value(torrents_value.clone()).map_err(|error| {
                ClientError::InvalidResponse(format!(
                    "Transmission returned invalid torrent details: {error}"
                ))
            })?;
        if base.len() > MAX_DOWNLOADER_TORRENTS {
            return Err(ClientError::SnapshotLimit {
                limit: "torrent count",
            });
        }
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

    /// 查询单个种子实时详情；先按 hash 过滤，空结果时回退全量列表匹配。
    pub async fn get_torrent_detail(
        &self,
        info_hash: &str,
    ) -> Result<Option<TorrentDetail>, ClientError> {
        let Some(normalized) = normalize_hash(info_hash) else {
            return Ok(None);
        };
        let secrets_owned = self.secret_strings(&[]);
        let secrets: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();
        let mut details = match self
            .rpc(
                "torrent-get",
                json!({ "ids": [normalized], "fields": Self::DETAIL_FIELDS }),
            )
            .await
        {
            Ok(result) => Self::parse_details(&result, &secrets)?,
            // 部分 Transmission 版本不接受 hashString 作为 ids；协议层拒绝时回退全量匹配。
            Err(ClientError::InvalidResponse(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        if details.is_empty() {
            details = self.list_torrent_details().await?;
        }
        Ok(details.into_iter().find(|detail| detail.hash == normalized))
    }

    async fn fetch_torrent_ids(&self) -> Result<Vec<TrIdRaw>, ClientError> {
        let result = self
            .rpc("torrent-get", json!({ "fields": ["id", "hashString"] }))
            .await?;
        result
            .get("torrents")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                ClientError::InvalidResponse(format!(
                    "Transmission returned invalid torrent ids: {error}"
                ))
            })
            .map(Option::unwrap_or_default)
    }

    async fn resolve_id(&self, info_hash: &str) -> Result<i64, ClientError> {
        self.fetch_torrent_ids()
            .await?
            .into_iter()
            .find(|item| normalize_hash(&item.hash_string).is_some_and(|hash| hash == info_hash))
            .map(|item| item.id)
            .ok_or_else(|| ClientError::NotFound("transmission torrent not found".to_owned()))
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

    async fn batch_action(&self, method: &str, hashes: &[String]) -> Result<(), ClientError> {
        if hashes.is_empty() {
            return Ok(());
        }
        let mut by_hash: HashMap<String, i64> = HashMap::new();
        for item in self.fetch_torrent_ids().await? {
            if let Some(hash) = normalize_hash(&item.hash_string) {
                by_hash.entry(hash).or_insert(item.id);
            }
        }
        let mut ids: Vec<i64> = Vec::new();
        for raw in hashes {
            let Some(hash) = normalize_hash(raw) else {
                continue;
            };
            if let Some(id) = by_hash.get(&hash) {
                if !ids.contains(id) {
                    ids.push(*id);
                }
            }
        }
        if ids.is_empty() {
            return Ok(());
        }
        self.rpc(method, json!({ "ids": ids })).await?;
        Ok(())
    }

    /// 批量暂停种子（best effort：远端缺失的 hash 跳过，不整体失败）。
    pub async fn pause_torrents(&self, hashes: &[String]) -> Result<(), ClientError> {
        self.batch_action("torrent-stop", hashes).await
    }

    /// 批量恢复种子（best effort：远端缺失的 hash 跳过，不整体失败）。
    pub async fn resume_torrents(&self, hashes: &[String]) -> Result<(), ClientError> {
        self.batch_action("torrent-start", hashes).await
    }

    async fn session_get(&self) -> Result<TrSessionRaw, ClientError> {
        let arguments = self.rpc("session-get", json!({})).await?;
        serde_json::from_value(arguments).map_err(|error| {
            ClientError::InvalidResponse(format!(
                "Transmission returned invalid session settings: {error}"
            ))
        })
    }

    /// 只读检查全局限速前置条件（`session-get`），绝不修改 session 设置。
    pub async fn preflight_throttle(&self) -> Result<ThrottlePreflight, ClientError> {
        let raw = self.session_get().await?;
        let limits = tr_session_limits(&raw);
        let mut bypass_risks = Vec::new();
        if raw.alt_speed_enabled == Some(true) {
            bypass_risks.push(TR_ALT_SPEED_ENABLED.to_owned());
        }
        Ok(ThrottlePreflight {
            bypass_risks,
            download_limit_bytes: limits.download_limit_bytes,
            download_limit_enabled: raw.speed_limit_down_enabled == Some(true),
            upload_limit_bytes: limits.upload_limit_bytes,
            upload_limit_enabled: raw.speed_limit_up_enabled == Some(true),
            // Transmission 没有独立的 uTP 限速开关：启用 uTP 时会话常规限速同样作用于 uTP。
            utp_rate_limited: raw.utp_enabled,
            tcp_overhead_limited: None,
            alt_speed_enabled: raw.alt_speed_enabled,
        })
    }

    /// `session-get`：读取当前常规限速（原始数值按 KiB/s × 1024 保留，禁用态非零预设不清零）。
    pub async fn get_global_transfer_limits(&self) -> Result<GlobalTransferLimits, ClientError> {
        let raw = self.session_get().await?;
        Ok(tr_session_limits(&raw))
    }

    /// `session-set`：按方向可选写入当前常规限速（KB/s，非零按 1 KiB/s 向上取整）。
    ///
    /// 仅写入 `Some` 的方向；恢复禁用态预设时仍写回原始 KiB 数值并置 `enabled=false`。
    /// 绝不发送 `alt-speed-enabled`，也不触碰替代限速模式。
    pub async fn set_global_transfer_limits(
        &self,
        upload: Option<DirectionLimitUpdate>,
        download: Option<DirectionLimitUpdate>,
    ) -> Result<(), ClientError> {
        let mut arguments = Map::new();
        if let Some(update) = upload {
            arguments.insert(
                "speed-limit-up-enabled".to_owned(),
                Value::Bool(update.enabled),
            );
            arguments.insert(
                "speed-limit-up".to_owned(),
                json!(tr_update_kib(update.limit_bytes)),
            );
        }
        if let Some(update) = download {
            arguments.insert(
                "speed-limit-down-enabled".to_owned(),
                Value::Bool(update.enabled),
            );
            arguments.insert(
                "speed-limit-down".to_owned(),
                json!(tr_update_kib(update.limit_bytes)),
            );
        }
        if arguments.is_empty() {
            return Ok(());
        }
        self.rpc("session-set", Value::Object(arguments)).await?;
        Ok(())
    }

    /// `session-stats`（实时速度，B/s）+ `session-get`（当前常规限速，B/s）。
    pub async fn get_global_transfer_status(&self) -> Result<GlobalTransferStatus, ClientError> {
        let stats_value = self.rpc("session-stats", json!({})).await?;
        let stats: TrSessionStatsRaw = serde_json::from_value(stats_value).map_err(|error| {
            ClientError::InvalidResponse(format!(
                "Transmission returned invalid session stats: {error}"
            ))
        })?;
        let raw = self.session_get().await?;
        let limits = tr_session_limits(&raw);
        Ok(GlobalTransferStatus {
            upload_speed_bps: stats.upload_speed.max(0).unsigned_abs(),
            download_speed_bps: stats.download_speed.max(0).unsigned_abs(),
            upload_limit_bytes: limits.upload_limit_bytes,
            download_limit_bytes: limits.download_limit_bytes,
        })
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
        let id = self.resolve_id(info_hash).await?;
        let mut arguments = Map::new();
        arguments.insert("ids".to_owned(), json!([id]));
        apply_limit_args(&mut arguments, update.download_limit, update.upload_limit);
        if let Some(tags) = update.tags.as_ref() {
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

/// API 契约单位为 bytes/s，Transmission RPC 单位为 KiB/s，最小粒度为 1 KiB/s（1024 bytes/s）；
/// 非零亚 KiB 值按 `div_ceil(1024)` 向上取整，至少 1 KiB/s。
fn bytes_to_kilobytes(bytes: u64) -> u64 {
    bytes.div_ceil(1024).max(1)
}

/// 由 `session-get` 的常规限速字段换算全局限速。
///
/// 数值与启用标志原样保留：即使 `enabled == false`，`speed-limit-up/down`
/// 的非零预设值也绝不清零（恢复时需精确写回）。
fn tr_session_limits(raw: &TrSessionRaw) -> GlobalTransferLimits {
    GlobalTransferLimits {
        upload_limit_bytes: tr_limit_bytes_raw(raw.speed_limit_up),
        upload_limit_enabled: raw.speed_limit_up_enabled == Some(true),
        download_limit_bytes: tr_limit_bytes_raw(raw.speed_limit_down),
        download_limit_enabled: raw.speed_limit_down_enabled == Some(true),
    }
}

fn tr_limit_bytes_raw(value_kib: Option<i64>) -> u64 {
    value_kib
        .unwrap_or(0)
        .max(0)
        .unsigned_abs()
        .saturating_mul(1024)
}

/// 更新方向限速时换算 KiB/s：保留禁用态非零预设值（仅 0 保持 0）。
fn tr_update_kib(bytes: u64) -> u64 {
    if bytes == 0 {
        0
    } else {
        bytes_to_kilobytes(bytes)
    }
}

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
        1..=4 => DownloadStatus::Downloading,
        5 | 6 => DownloadStatus::Seeding,
        _ => DownloadStatus::Queued,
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
    #[serde(rename = "utp-enabled")]
    utp_enabled: Option<bool>,
    #[serde(rename = "alt-speed-enabled")]
    alt_speed_enabled: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct TrSessionStatsRaw {
    #[serde(rename = "uploadSpeed")]
    upload_speed: i64,
    #[serde(rename = "downloadSpeed")]
    download_speed: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_details_rejects_missing_torrents_field() {
        let error = TransmissionClient::parse_details(&json!({}), &[])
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
        assert_eq!(map_status(4, 0.5, 2), DownloadStatus::Failed);
        let mut args = Map::new();
        apply_limit_args(&mut args, Some(0), Some(1024));
        assert_eq!(args.get("downloadLimited"), Some(&Value::Bool(false)));
        assert_eq!(args.get("uploadLimited"), Some(&Value::Bool(true)));
        assert_eq!(args.get("uploadLimit"), Some(&json!(1)));
        let mut args = Map::new();
        apply_limit_args(&mut args, Some(1_048_576), Some(1));
        assert_eq!(args.get("downloadLimited"), Some(&Value::Bool(true)));
        assert_eq!(args.get("downloadLimit"), Some(&json!(1024)));
        assert_eq!(args.get("uploadLimit"), Some(&json!(1)));
        assert_eq!(bytes_to_kilobytes(1_048_576), 1024);
    }
}
