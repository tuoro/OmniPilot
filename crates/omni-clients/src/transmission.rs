//! Transmission JSON-RPC 原生驱动（`/transmission/rpc`）。
//!
//! 使用 HTTP Basic Auth，自动处理 `409 Conflict` 返回的
//! `X-Transmission-Session-Id` 并缓存在有界会话中（TTL 30 分钟），最多自动
//! 重试一次。password、Basic 认证头与 Session-Id 永不进入
//! `Debug`、错误文本或 API 响应。

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use omni_storage::{DownloadStatus, DownloaderKind, DownloaderRecord};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::downloader::{
    AddTorrentRequest, DownloaderAddOutcome, DownloaderControlRegistry, DownloaderTaskUpdate,
    DownloaderTorrent, MAX_DOWNLOADER_TORRENTS, TorrentSource, endpoint_url, is_success,
    normalize_hash, sanitize_excerpt, status_error,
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

    async fn resolve_id(&self, info_hash: &str) -> Result<i64, ClientError> {
        let result = self
            .rpc("torrent-get", json!({ "fields": ["id", "hashString"] }))
            .await?;
        let raw: Vec<TrIdRaw> = result
            .get("torrents")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                ClientError::InvalidResponse(format!(
                    "Transmission returned invalid torrent ids: {error}"
                ))
            })?
            .unwrap_or_default();
        raw.into_iter()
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
#[serde(default)]
struct TrIdRaw {
    id: i64,
    #[serde(rename = "hashString")]
    hash_string: String,
}

#[cfg(test)]
mod tests {
    use super::*;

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
