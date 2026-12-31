//! 下载器实时种子联动、PT 级安全删除与孤儿巡检/显式清理服务。
//!
//! 所有删除入口共享同一套护栏：挂载健康校验、下载器实时在线校验、多文件/季包
//! 爆炸半径确认、PT H&R 实时检查与 `force` 显式确认；Unix 本地单文件删除使用
//! `rustix` fd-relative `openat(O_DIRECTORY|O_NOFOLLOW)` + 单文件 `unlinkat`，
//! 绝不递归删除目录、绝不跟随符号链接。对外响应只返回相对路径，不泄露宿主机
//! 绝对路径或下载器凭据。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use omni_clients::{ClientError, DownloaderDriver, HttpClient, TorrentDetail, TorrentFileEntry};
use omni_emby::{
    DownloaderScanState, EmbyError, ScanStats, TorrentScanEntry, TorrentScanFile, artwork_path,
};
use omni_storage::{
    DownloaderRecord, DownloaderRepo, LibraryItem, LibraryItemFilter, LibraryItemType, LibraryRepo,
    LibraryRoot, LibrarySubtitleRepo, StorageError,
};
use serde::{Deserialize, Serialize};

const PT_MIN_RATIO: f64 = 1.0;
const PT_MIN_SEEDING_SECS: u64 = 72 * 3600;
/// 单次清理请求允许的失联条目数量上限。
pub const MAX_CLEAN_MISSING_ITEMS: usize = 500;
/// 单次清理请求允许的孤立种子数量上限。
pub const MAX_CLEAN_UNLINKED_TORRENTS: usize = 100;

/// 删除模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteMode {
    /// 仅删除媒体库记录与托管目录，不触碰源文件与下载器。
    LibraryOnly,
    /// 删除媒体库记录并安全删除源文件（下载器种子或本地单文件）。
    WithSource,
}

/// `POST /api/v1/library/items/{id}/delete` 请求体。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteItemRequest {
    /// 删除模式。
    pub mode: DeleteMode,
    /// 仅演练影响面，不执行任何删除。
    #[serde(default)]
    pub dry_run: bool,
    /// 显式确认删除整个多文件/季包种子及其全部受影响条目。
    #[serde(default)]
    pub confirm_entire_torrent: bool,
    /// 显式绕过 PT H&R 与离线无法确认的护栏（不绕过挂载/在线绑定/活跃条目保护）。
    #[serde(default)]
    pub force: bool,
}

/// 受影响媒体条目摘要（仅相对路径，绝不返回宿主机绝对路径）。
#[derive(Debug, Clone, Serialize)]
pub struct AffectedItem {
    /// 条目 ID。
    pub id: i64,
    /// 标题。
    pub title: String,
    /// 条目类型字符串。
    pub item_type: String,
    /// 季号。
    pub season_number: Option<i64>,
    /// 集号。
    pub episode_number: Option<i64>,
    /// 相对媒体库根目录的路径。
    pub relative_path: String,
}

/// 删除接口返回的种子摘要（不含保存目录/凭据）。
#[derive(Debug, Clone, Serialize)]
pub struct TorrentInfo {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 下载器名称。
    pub downloader_name: String,
    /// 统一小写十六进制 info hash。
    pub torrent_hash: String,
    /// 种子名称。
    pub name: String,
    /// 归一化状态。
    pub state: String,
    /// 总大小（字节）。
    pub total_size_bytes: u64,
    /// 分享率。
    pub ratio: f64,
    /// 已做种秒数。
    pub seeding_time_secs: u64,
    /// 是否多文件/多条目（爆炸半径 > 1）。
    pub is_multi_file: bool,
    /// 种子文件数量。
    pub file_count: usize,
}

/// `POST /api/v1/library/items/{id}/delete` 响应体。
#[derive(Debug, Clone, Serialize)]
pub struct DeleteItemResponse {
    /// 目标条目 ID。
    pub item_id: i64,
    /// 删除模式。
    pub mode: DeleteMode,
    /// 是否 dry-run。
    pub dry_run: bool,
    /// 是否实际执行了删除。
    pub executed: bool,
    /// 被护栏拦截时的稳定原因码。
    pub blocked_reason: Option<String>,
    /// 是否需要显式确认整个种子/季包。
    pub requires_confirm_entire_torrent: bool,
    /// 是否需要显式 `force`。
    pub requires_force: bool,
    /// 受影响条目。
    pub affected_items: Vec<AffectedItem>,
    /// 实时种子摘要。
    pub torrent_info: Option<TorrentInfo>,
    /// 中文 PT H&R / 离线风险告警。
    pub hr_warnings: Vec<String>,
    /// 已删除条目 ID。
    pub deleted_item_ids: Vec<i64>,
    /// 是否已删除下载器种子。
    pub deleted_torrent: bool,
    /// 已删除本地文件数量。
    pub deleted_local_files: usize,
}

/// 失联条目巡检结果。
#[derive(Debug, Clone, Serialize)]
pub struct OrphanMissingItem {
    /// 条目 ID。
    pub id: i64,
    /// 根目录 ID。
    pub root_id: i64,
    /// 根目录名称。
    pub root_name: String,
    /// 条目类型字符串。
    pub item_type: String,
    /// 标题。
    pub title: String,
    /// 季号。
    pub season_number: Option<i64>,
    /// 集号。
    pub episode_number: Option<i64>,
    /// 相对根目录路径。
    pub relative_path: String,
    /// 失联起始 Unix 秒。
    pub missing_since: Option<i64>,
    /// 是否存在托管封面/背景图。
    pub has_managed_artwork: bool,
    /// 托管字幕数量。
    pub managed_subtitle_count: usize,
}

/// 未关联活跃媒体条目的孤立种子。
#[derive(Debug, Clone, Serialize)]
pub struct OrphanUnlinkedTorrent {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 下载器名称。
    pub downloader_name: String,
    /// 统一小写十六进制 info hash。
    pub torrent_hash: String,
    /// 种子名称。
    pub name: String,
    /// 归一化状态。
    pub state: String,
    /// 大小（字节）。
    pub size_bytes: u64,
    /// 分享率。
    pub ratio: f64,
    /// 已做种秒数。
    pub seeding_time_secs: u64,
    /// 是否多文件。
    pub is_multi_file: bool,
    /// 文件数量。
    pub file_count: usize,
    /// PT H&R 告警。
    pub hr_warnings: Vec<String>,
}

/// `GET /api/v1/library/health/orphans` 响应体。
#[derive(Debug, Clone, Serialize)]
pub struct OrphansResponse {
    /// 失联媒体条目。
    pub missing_items: Vec<OrphanMissingItem>,
    /// 未关联活跃条目的已完成/做种种子。
    pub unlinked_torrents: Vec<OrphanUnlinkedTorrent>,
    /// 离线下载器脱敏告警。
    pub downloader_warnings: Vec<String>,
}

/// 清理请求中的孤立种子项。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnlinkedTorrentCleanRequest {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 种子 hash（40/64 位十六进制，统一小写处理）。
    pub torrent_hash: String,
    /// 是否同时删除下载器本地文件。
    pub delete_files: bool,
}

/// `POST /api/v1/library/health/orphans/clean` 请求体。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanOrphansRequest {
    /// 仅演练，不执行删除。
    #[serde(default)]
    pub dry_run: bool,
    /// 显式绕过 PT H&R 护栏。
    #[serde(default)]
    pub force: bool,
    /// 失联条目 ID 列表。
    #[serde(default)]
    pub missing_item_ids: Vec<i64>,
    /// 孤立种子清理列表。
    #[serde(default)]
    pub unlinked_torrents: Vec<UnlinkedTorrentCleanRequest>,
}

/// 清理计划中的孤立种子。
#[derive(Debug, Clone, Serialize)]
pub struct CleanTorrentPlan {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 种子 hash。
    pub torrent_hash: String,
    /// 种子名称。
    pub name: String,
    /// 是否同时删除本地文件。
    pub delete_files: bool,
    /// 文件数量。
    pub file_count: usize,
    /// PT H&R 告警。
    pub hr_warnings: Vec<String>,
}

/// 已移除的种子记录。
#[derive(Debug, Clone, Serialize)]
pub struct RemovedTorrent {
    /// 下载器 ID。
    pub downloader_id: i64,
    /// 种子 hash。
    pub torrent_hash: String,
    /// 是否同时删除本地文件。
    pub delete_files: bool,
}

/// `POST /api/v1/library/health/orphans/clean` 响应体。
#[derive(Debug, Clone, Serialize)]
pub struct CleanOrphansResponse {
    /// 是否 dry-run。
    pub dry_run: bool,
    /// 是否实际执行了删除。
    pub executed: bool,
    /// 被护栏拦截时的稳定原因码。
    pub blocked_reason: Option<String>,
    /// 是否需要显式 `force`。
    pub requires_force: bool,
    /// 汇总的 PT H&R 告警。
    pub hr_warnings: Vec<String>,
    /// 将被/已清理的失联条目。
    pub missing_items: Vec<AffectedItem>,
    /// 将被/已清理的孤立种子计划。
    pub unlinked_torrents: Vec<CleanTorrentPlan>,
    /// 已删除的失联条目 ID。
    pub deleted_item_ids: Vec<i64>,
    /// 已移除的种子。
    pub removed_torrents: Vec<RemovedTorrent>,
    /// 已删除本地文件数量。
    pub deleted_local_files: usize,
}

/// 安全删除/孤儿服务错误（对外映射为稳定错误码，不携带宿主机路径/凭据）。
#[derive(Debug)]
pub enum LibrarySafetyError {
    /// 存储错误。
    Storage(StorageError),
    /// 目标不存在。
    NotFound(String),
    /// 请求参数不合法（422）。
    InvalidInput {
        /// 字段名。
        field: &'static str,
        /// 安全说明。
        message: String,
    },
    /// 状态冲突（409）。
    Conflict {
        /// 稳定错误码。
        code: &'static str,
        /// 安全说明。
        message: String,
    },
    /// 服务不可用（503）。
    Unavailable {
        /// 稳定错误码。
        code: &'static str,
        /// 安全说明。
        message: String,
    },
    /// 内部错误。
    Internal(String),
}

impl fmt::Display for LibrarySafetyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => write!(formatter, "storage error: {error}"),
            Self::NotFound(message)
            | Self::InvalidInput { message, .. }
            | Self::Conflict { message, .. }
            | Self::Unavailable { message, .. }
            | Self::Internal(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for LibrarySafetyError {}

impl From<StorageError> for LibrarySafetyError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

/// 收集全部已启用下载器的实时种子/文件快照；单个下载器失败仅告警并继续（Fail-Open）。
pub async fn collect_downloader_scan_state(
    http: &HttpClient,
    downloaders: &DownloaderRepo,
) -> DownloaderScanState {
    let mut state = DownloaderScanState::default();
    let records = match downloaders.list_active().await {
        Ok(records) => records,
        Err(_) => {
            tracing::warn!("读取已启用下载器失败，扫描继续 Fail-Open");
            return state;
        }
    };
    for record in records {
        let driver = match DownloaderDriver::from_record(http.clone(), &record) {
            Ok(driver) => driver,
            Err(_) => {
                tracing::warn!(
                    downloader_id = record.id,
                    downloader_name = %safe_display_name(&record.name),
                    "下载器驱动不可用，扫描继续 Fail-Open"
                );
                continue;
            }
        };
        let timeout = downloader_timeout(&record);
        match tokio::time::timeout(timeout, driver.list_torrent_details()).await {
            Ok(Ok(details)) => {
                state.online_downloader_ids.push(record.id);
                for detail in details {
                    let files = detail
                        .files
                        .into_iter()
                        .map(|file| TorrentScanFile {
                            relative_path: file.relative_path,
                            is_complete: file.is_complete,
                        })
                        .collect();
                    state.torrents.push(TorrentScanEntry {
                        downloader_id: record.id,
                        torrent_hash: detail.hash.to_ascii_lowercase(),
                        is_complete: detail.is_complete,
                        save_path: detail.save_path,
                        files,
                        raw_file_count: detail.raw_file_count,
                    });
                }
            }
            Ok(Err(_)) => {
                tracing::warn!(
                    downloader_id = record.id,
                    downloader_name = %safe_display_name(&record.name),
                    "下载器实时查询失败，扫描继续 Fail-Open 并保留既有绑定"
                );
            }
            Err(_) => {
                tracing::warn!(
                    downloader_id = record.id,
                    downloader_name = %safe_display_name(&record.name),
                    "下载器实时查询失败，扫描继续 Fail-Open 并保留既有绑定"
                );
            }
        }
    }
    state
}

/// 扫描入口：实时收集全部已启用下载器并联动扫描器。
pub async fn scan_library_root_with_downloaders(
    http: &HttpClient,
    downloaders: &DownloaderRepo,
    library: &LibraryRepo,
    root: &LibraryRoot,
    managed_media_dir: Option<&Path>,
) -> Result<ScanStats, EmbyError> {
    let state = collect_downloader_scan_state(http, downloaders).await;
    omni_emby::scan_library_root_with_downloader_state(library, root, managed_media_dir, &state)
        .await
}

/// 安全删除/孤儿巡检服务。
#[derive(Clone)]
pub struct LibrarySafetyService {
    http: HttpClient,
    downloaders: DownloaderRepo,
    library: LibraryRepo,
    managed_media_dir: PathBuf,
}

impl fmt::Debug for LibrarySafetyService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LibrarySafetyService")
            .field("managed_media_dir_configured", &true)
            .finish_non_exhaustive()
    }
}

impl LibrarySafetyService {
    /// 构造服务。
    #[must_use]
    pub fn new(
        http: HttpClient,
        downloaders: DownloaderRepo,
        library: LibraryRepo,
        managed_media_dir: PathBuf,
    ) -> Self {
        Self {
            http,
            downloaders,
            library,
            managed_media_dir,
        }
    }

    async fn load_leaf(
        &self,
        item_id: i64,
    ) -> Result<(LibraryItem, LibraryRoot), LibrarySafetyError> {
        let item = self
            .library
            .get_item(item_id)
            .await?
            .ok_or_else(|| LibrarySafetyError::NotFound("媒体库条目不存在".to_owned()))?;
        if !matches!(
            item.item_type,
            LibraryItemType::Movie | LibraryItemType::Episode
        ) {
            return Err(LibrarySafetyError::InvalidInput {
                field: "item_id",
                message: "仅支持对 Movie/Episode 叶子媒体条目执行安全删除，请先选择具体条目"
                    .to_owned(),
            });
        }
        let root = self
            .library
            .get_root(item.root_id)
            .await?
            .ok_or_else(|| LibrarySafetyError::NotFound("媒体库根目录不存在".to_owned()))?;
        Ok((item, root))
    }

    fn affected_item(item: &LibraryItem, root: &LibraryRoot) -> AffectedItem {
        AffectedItem {
            id: item.id,
            title: item.title.clone(),
            item_type: item.item_type.as_str().to_owned(),
            season_number: item.season_number,
            episode_number: item.episode_number,
            relative_path: relative_display_path(&item.path, root),
        }
    }

    async fn cleanup_deleted_items(&self, items: &[LibraryItem]) {
        if items.is_empty() {
            return;
        }
        let managed = self.managed_media_dir.clone();
        let ids: Vec<i64> = items.iter().map(|item| item.id).collect();
        let cleanup = tokio::task::spawn_blocking(move || {
            for id in ids {
                if let Err(error) = omni_emby::remove_managed_item_dirs(&managed, id) {
                    tracing::warn!(item_id = id, %error, "清理托管封面/字幕目录失败");
                }
            }
        })
        .await;
        if cleanup.is_err() {
            tracing::warn!("托管目录清理任务失败");
        }
        let mut parents: HashSet<i64> = HashSet::new();
        for item in items {
            if let Some(parent_id) = item.parent_id {
                if parents.insert(parent_id) {
                    if let Err(error) = crate::managed::cleanup_empty_parents(
                        &self.library,
                        Some(&self.managed_media_dir),
                        Some(parent_id),
                    )
                    .await
                    {
                        tracing::warn!(%error, "回收空壳虚拟父节点失败");
                    }
                }
            }
        }
    }

    /// 显式安全删除单个媒体条目。
    pub async fn delete_item(
        &self,
        item_id: i64,
        request: &DeleteItemRequest,
    ) -> Result<DeleteItemResponse, LibrarySafetyError> {
        let (item, root) = self.load_leaf(item_id).await?;
        let target_affected = Self::affected_item(&item, &root);
        let mut response = DeleteItemResponse {
            item_id,
            mode: request.mode,
            dry_run: request.dry_run,
            executed: false,
            blocked_reason: None,
            requires_confirm_entire_torrent: false,
            requires_force: false,
            affected_items: vec![target_affected],
            torrent_info: None,
            hr_warnings: Vec::new(),
            deleted_item_ids: Vec::new(),
            deleted_torrent: false,
            deleted_local_files: 0,
        };
        if request.mode == DeleteMode::LibraryOnly {
            if request.dry_run {
                return Ok(response);
            }
            let deleted = self.library.delete_item(item.id).await?;
            if !deleted {
                return Err(LibrarySafetyError::NotFound("媒体库条目不存在".to_owned()));
            }
            self.cleanup_deleted_items(std::slice::from_ref(&item))
                .await;
            response.executed = true;
            response.deleted_item_ids = vec![item.id];
            return Ok(response);
        }

        // 护栏二：挂载健康熔断。
        let Some(canonical_root) = mount_healthy_root(&root) else {
            response.blocked_reason = Some("mount_mismatch".to_owned());
            return Ok(response);
        };
        if relative_under_root(&canonical_root, &item.path).is_none() {
            response.blocked_reason = Some("path_outside_root".to_owned());
            return Ok(response);
        }

        // 护栏三：下载器在线熔断 + 未绑定种子的自动识别。
        let mut effective: Option<(DownloaderRecord, TorrentDetail)> = None;
        let mut offline_force_warning: Option<String> = None;
        if let (Some(downloader_id), Some(hash)) =
            (item.downloader_id, item.torrent_hash.as_deref())
        {
            match self.fetch_bound_detail(downloader_id, hash).await {
                BoundLookup::Online(record, detail) => effective = Some((*record, *detail)),
                BoundLookup::NotFound => {
                    response.blocked_reason = Some("torrent_not_found".to_owned());
                    return Ok(response);
                }
                BoundLookup::Unavailable => {
                    response.blocked_reason = Some("downloader_unreachable".to_owned());
                    return Ok(response);
                }
            }
        } else {
            let live = self.collect_live_downloaders().await?;
            let mut matches: Vec<(DownloaderRecord, TorrentDetail)> = Vec::new();
            for (record, details) in &live.online {
                for detail in details {
                    if torrent_owns_item_path(detail, &canonical_root, &item.path) {
                        matches.push((record.clone(), detail.clone()));
                    }
                }
            }
            if matches.len() > 1 {
                response.blocked_reason = Some("ambiguous_torrent".to_owned());
                return Ok(response);
            }
            if let Some(found) = matches.pop() {
                effective = Some(found);
            } else if !live.offline.is_empty() {
                if !request.force {
                    response.blocked_reason = Some("downloader_unreachable".to_owned());
                    response.requires_force = true;
                    response.hr_warnings.push(
                        "存在离线下载器，无法确认该文件是否正在做种；如已确认安全，请显式传入 force=true"
                            .to_owned(),
                    );
                    return Ok(response);
                }
                offline_force_warning = Some(
                    "存在离线下载器，已按 force=true 跳过离线做种确认，仅执行本地单文件删除"
                        .to_owned(),
                );
            }
        }

        if let Some(warning) = offline_force_warning {
            response.hr_warnings.push(warning);
            response.requires_force = true;
        }

        if let Some((record, detail)) = effective {
            let affected_items = self
                .affected_items_for_torrent(&item, &root, &canonical_root, &record, &detail)
                .await?;
            let affected_views: Vec<AffectedItem> = affected_items
                .iter()
                .map(|(entry, entry_root)| Self::affected_item(entry, entry_root))
                .collect();
            let files_mismatch = detail.raw_file_count != detail.files.len();
            let is_multi_file = detail.raw_file_count > 1
                || detail.files.len() > 1
                || affected_views.len() > 1
                || files_mismatch;
            let torrent_info = TorrentInfo {
                downloader_id: record.id,
                downloader_name: safe_display_name(&record.name),
                torrent_hash: detail.hash.to_ascii_lowercase(),
                name: safe_display_name(&detail.name),
                state: safe_display_name(&detail.state),
                total_size_bytes: detail.total_size_bytes,
                ratio: detail.ratio,
                seeding_time_secs: detail.seeding_time_secs,
                is_multi_file,
                file_count: detail.raw_file_count.max(detail.files.len()),
            };
            let hr_warnings = hr_warnings_for_detail(&detail);
            let has_hr_warnings = !hr_warnings.is_empty();
            response.affected_items = affected_views;
            response.torrent_info = Some(torrent_info);
            response.requires_confirm_entire_torrent = is_multi_file;
            response.hr_warnings.extend(hr_warnings);
            response.requires_force = !response.hr_warnings.is_empty();
            if request.dry_run {
                return Ok(response);
            }
            // 护栏四：多文件/季包爆炸半径确认。
            if is_multi_file && !request.confirm_entire_torrent {
                response.blocked_reason =
                    Some("multi_file_torrent_confirmation_required".to_owned());
                return Ok(response);
            }
            // 护栏五：PT H&R 实时护栏。
            if has_hr_warnings && !request.force {
                response.blocked_reason = Some("pt_hr_guard_blocked".to_owned());
                return Ok(response);
            }
            let driver = match DownloaderDriver::from_record(self.http.clone(), &record) {
                Ok(driver) => driver,
                Err(_) => {
                    response.blocked_reason = Some("downloader_unreachable".to_owned());
                    return Ok(response);
                }
            };
            let timeout = downloader_timeout(&record);
            let delete_result =
                tokio::time::timeout(timeout, driver.delete(&detail.hash, true)).await;
            match delete_result {
                Ok(Ok(())) => {}
                Ok(Err(ClientError::Timeout(_))) | Err(_) => {
                    response.blocked_reason = Some("downloader_unreachable".to_owned());
                    return Ok(response);
                }
                Ok(Err(_)) => {
                    response.blocked_reason = Some("downloader_delete_failed".to_owned());
                    return Ok(response);
                }
            }
            let ids: Vec<i64> = affected_items.iter().map(|(entry, _)| entry.id).collect();
            let deleted = self.library.delete_items(&ids).await?;
            let deleted_set: HashSet<i64> = deleted.iter().copied().collect();
            let deleted_items: Vec<LibraryItem> = affected_items
                .into_iter()
                .filter(|(entry, _)| deleted_set.contains(&entry.id))
                .map(|(entry, _)| entry)
                .collect();
            self.cleanup_deleted_items(&deleted_items).await;
            response.executed = true;
            response.deleted_torrent = true;
            response.deleted_item_ids = deleted;
            response.deleted_local_files = if detail.raw_file_count > 0 {
                detail.raw_file_count
            } else {
                response.deleted_item_ids.len()
            };
            return Ok(response);
        }

        // 纯本地单文件删除。
        if request.dry_run {
            return Ok(response);
        }
        let removed = match unlink_local_media_file(&canonical_root, &item.path) {
            Ok(removed) => removed,
            Err(_) => {
                response.blocked_reason = Some("local_delete_failed".to_owned());
                return Ok(response);
            }
        };
        let deleted = self.library.delete_items(&[item.id]).await?;
        let deleted_items: Vec<LibraryItem> = if deleted.contains(&item.id) {
            vec![item.clone()]
        } else {
            Vec::new()
        };
        self.cleanup_deleted_items(&deleted_items).await;
        response.executed = !deleted.is_empty();
        response.deleted_item_ids = deleted;
        response.deleted_local_files = usize::from(removed);
        Ok(response)
    }

    /// 只读孤儿巡检。
    pub async fn inspect_orphans(&self) -> Result<OrphansResponse, LibrarySafetyError> {
        let roots = self.library.list_roots().await?;
        let roots_by_id: HashMap<i64, LibraryRoot> =
            roots.into_iter().map(|root| (root.id, root)).collect();
        let missing = self.library.list_missing_items().await?;
        let subtitle_repo = LibrarySubtitleRepo::new(self.library.pools());
        let mut missing_items = Vec::with_capacity(missing.len());
        for item in missing {
            let root = roots_by_id.get(&item.root_id);
            let root_name = root.map_or_else(String::new, |root| safe_display_name(&root.name));
            let relative_path =
                root.map_or_else(String::new, |root| relative_display_path(&item.path, root));
            let has_managed_artwork = artwork_path(&self.managed_media_dir, item.id, false)
                .is_file()
                || artwork_path(&self.managed_media_dir, item.id, true).is_file();
            let managed_subtitle_count = subtitle_repo.list_subtitles(item.id).await?.len();
            missing_items.push(OrphanMissingItem {
                id: item.id,
                root_id: item.root_id,
                root_name,
                item_type: item.item_type.as_str().to_owned(),
                title: item.title,
                season_number: item.season_number,
                episode_number: item.episode_number,
                relative_path,
                missing_since: item.missing_since,
                has_managed_artwork,
                managed_subtitle_count,
            });
        }

        let active_items = self
            .library
            .list_items(&LibraryItemFilter {
                limit: None,
                ..LibraryItemFilter::default()
            })
            .await?;
        let active_bindings: HashSet<(i64, String)> = active_items
            .iter()
            .filter_map(|item| {
                Some((
                    item.downloader_id?,
                    item.torrent_hash.as_deref().map(str::to_ascii_lowercase)?,
                ))
            })
            .collect();
        let live = self.collect_live_downloaders().await?;
        let mut downloader_warnings = Vec::new();
        let mut unlinked_torrents = Vec::new();
        for (record, _) in &live.offline {
            downloader_warnings.push(format!(
                "下载器「{}」暂时不可用，已跳过实时巡检",
                safe_display_name(&record.name)
            ));
        }
        for (record, details) in &live.online {
            for detail in details {
                let hash = detail.hash.to_ascii_lowercase();
                if !(detail.is_complete || detail.is_seeding) {
                    continue;
                }
                if active_bindings.contains(&(record.id, hash.clone()))
                    || torrent_owns_active_item(detail, &roots_by_id, &active_items)
                {
                    continue;
                }
                let hr_warnings = hr_warnings_for_detail(detail);
                unlinked_torrents.push(OrphanUnlinkedTorrent {
                    downloader_id: record.id,
                    downloader_name: safe_display_name(&record.name),
                    torrent_hash: hash,
                    name: safe_display_name(&detail.name),
                    state: safe_display_name(&detail.state),
                    size_bytes: detail.total_size_bytes,
                    ratio: detail.ratio,
                    seeding_time_secs: detail.seeding_time_secs,
                    is_multi_file: detail.raw_file_count > 1
                        || detail.files.len() > 1
                        || detail.raw_file_count != detail.files.len(),
                    file_count: detail.raw_file_count.max(detail.files.len()),
                    hr_warnings,
                });
            }
        }
        unlinked_torrents.sort_by(|left, right| {
            (left.downloader_id, &left.torrent_hash)
                .cmp(&(right.downloader_id, &right.torrent_hash))
        });
        Ok(OrphansResponse {
            missing_items,
            unlinked_torrents,
            downloader_warnings,
        })
    }

    /// 显式清理失联条目与孤立种子（零后台自动删除）。
    pub async fn clean_orphans(
        &self,
        request: &CleanOrphansRequest,
    ) -> Result<CleanOrphansResponse, LibrarySafetyError> {
        if request.missing_item_ids.len() > MAX_CLEAN_MISSING_ITEMS {
            return Err(LibrarySafetyError::InvalidInput {
                field: "missing_item_ids",
                message: format!("单次最多清理 {MAX_CLEAN_MISSING_ITEMS} 个失联条目"),
            });
        }
        if request.unlinked_torrents.len() > MAX_CLEAN_UNLINKED_TORRENTS {
            return Err(LibrarySafetyError::InvalidInput {
                field: "unlinked_torrents",
                message: format!("单次最多清理 {MAX_CLEAN_UNLINKED_TORRENTS} 个孤立种子"),
            });
        }
        let mut missing_ids: Vec<i64> = Vec::with_capacity(request.missing_item_ids.len());
        let mut seen_ids: HashSet<i64> = HashSet::new();
        for id in &request.missing_item_ids {
            if *id <= 0 {
                return Err(LibrarySafetyError::InvalidInput {
                    field: "missing_item_ids",
                    message: "missing_item_ids 必须为正整数".to_owned(),
                });
            }
            if !seen_ids.insert(*id) {
                return Err(LibrarySafetyError::InvalidInput {
                    field: "missing_item_ids",
                    message: "missing_item_ids 不允许重复".to_owned(),
                });
            }
            missing_ids.push(*id);
        }
        let mut torrent_requests: Vec<(i64, String, bool)> =
            Vec::with_capacity(request.unlinked_torrents.len());
        let mut seen_torrents: HashSet<(i64, String)> = HashSet::new();
        for entry in &request.unlinked_torrents {
            if entry.downloader_id <= 0 {
                return Err(LibrarySafetyError::InvalidInput {
                    field: "unlinked_torrents",
                    message: "downloader_id 必须为正整数".to_owned(),
                });
            }
            let Some(hash) = normalize_torrent_hash(&entry.torrent_hash) else {
                return Err(LibrarySafetyError::InvalidInput {
                    field: "unlinked_torrents",
                    message: "torrent_hash 必须为 40 或 64 位十六进制字符串".to_owned(),
                });
            };
            if !seen_torrents.insert((entry.downloader_id, hash.clone())) {
                return Err(LibrarySafetyError::InvalidInput {
                    field: "unlinked_torrents",
                    message: "unlinked_torrents 不允许重复".to_owned(),
                });
            }
            torrent_requests.push((entry.downloader_id, hash, entry.delete_files));
        }

        let roots = self.library.list_roots().await?;
        let roots_by_id: HashMap<i64, LibraryRoot> =
            roots.into_iter().map(|root| (root.id, root)).collect();
        let mut missing_entries: Vec<LibraryItem> = Vec::with_capacity(missing_ids.len());
        for id in &missing_ids {
            let item = self
                .library
                .get_item(*id)
                .await?
                .ok_or_else(|| LibrarySafetyError::NotFound("媒体库条目不存在".to_owned()))?;
            if item.missing_since.is_none() {
                return Err(LibrarySafetyError::Conflict {
                    code: "missing_item_not_missing",
                    message: "仅允许清理 missing_since 非空的失联条目，拒绝删除活跃条目".to_owned(),
                });
            }
            missing_entries.push(item);
        }
        let missing_views: Vec<AffectedItem> = missing_entries
            .iter()
            .filter_map(|item| {
                roots_by_id
                    .get(&item.root_id)
                    .map(|root| Self::affected_item(item, root))
            })
            .collect();

        let live = self.collect_live_downloaders().await?;
        let mut online_details: HashMap<i64, (DownloaderRecord, Vec<TorrentDetail>)> = live
            .online
            .into_iter()
            .map(|(record, details)| (record.id, (record, details)))
            .collect();
        let offline_ids: HashSet<i64> = live.offline.iter().map(|(record, _)| record.id).collect();
        let active_items = self
            .library
            .list_items(&LibraryItemFilter {
                limit: None,
                ..LibraryItemFilter::default()
            })
            .await?;
        let active_bindings: HashSet<(i64, String)> = active_items
            .iter()
            .filter_map(|item| {
                Some((
                    item.downloader_id?,
                    item.torrent_hash.as_deref().map(str::to_ascii_lowercase)?,
                ))
            })
            .collect();

        let mut torrent_plans: Vec<CleanTorrentPlan> = Vec::new();
        let mut selected: Vec<(i64, TorrentDetail, bool)> = Vec::new();
        let mut all_hr_warnings = Vec::new();
        for (downloader_id, hash, delete_files) in torrent_requests {
            if active_bindings.contains(&(downloader_id, hash.clone())) {
                return Err(LibrarySafetyError::Conflict {
                    code: "torrent_linked_to_active_item",
                    message: "该种子仍关联活跃媒体条目，拒绝按孤立种子清理".to_owned(),
                });
            }
            if offline_ids.contains(&downloader_id) {
                return Err(LibrarySafetyError::Unavailable {
                    code: "downloader_unreachable",
                    message: "下载器暂时不可用，无法确认种子实时状态".to_owned(),
                });
            }
            let Some((record, details)) = online_details.get_mut(&downloader_id) else {
                return Err(LibrarySafetyError::Unavailable {
                    code: "downloader_unreachable",
                    message: "下载器未启用或暂时不可用，无法确认种子实时状态".to_owned(),
                });
            };
            let Some(detail) = details
                .iter()
                .find(|detail| detail.hash.eq_ignore_ascii_case(&hash))
                .cloned()
            else {
                return Err(LibrarySafetyError::Conflict {
                    code: "torrent_not_found",
                    message: "下载器在线但未找到指定种子".to_owned(),
                });
            };
            if !(detail.is_complete || detail.is_seeding) {
                return Err(LibrarySafetyError::Conflict {
                    code: "torrent_not_unlinked_eligible",
                    message: "仅允许清理已完成/做种中的孤立种子".to_owned(),
                });
            }
            if torrent_owns_active_item(&detail, &roots_by_id, &active_items) {
                return Err(LibrarySafetyError::Conflict {
                    code: "torrent_linked_to_active_item",
                    message: "该种子文件仍关联活跃媒体条目，拒绝按孤立种子清理".to_owned(),
                });
            }
            let hr_warnings = hr_warnings_for_detail(&detail);
            all_hr_warnings.extend(hr_warnings.iter().cloned());
            torrent_plans.push(CleanTorrentPlan {
                downloader_id: record.id,
                torrent_hash: hash.clone(),
                name: safe_display_name(&detail.name),
                delete_files,
                file_count: detail.raw_file_count.max(detail.files.len()),
                hr_warnings,
            });
            selected.push((downloader_id, detail, delete_files));
        }
        let requires_force = !all_hr_warnings.is_empty();
        let mut response = CleanOrphansResponse {
            dry_run: request.dry_run,
            executed: false,
            blocked_reason: None,
            requires_force,
            hr_warnings: all_hr_warnings,
            missing_items: missing_views,
            unlinked_torrents: torrent_plans,
            deleted_item_ids: Vec::new(),
            removed_torrents: Vec::new(),
            deleted_local_files: 0,
        };
        if request.dry_run {
            return Ok(response);
        }
        if requires_force && !request.force {
            response.blocked_reason = Some("pt_hr_guard_blocked".to_owned());
            return Ok(response);
        }

        if !missing_ids.is_empty() {
            let deleted = self.library.delete_missing_items(&missing_ids).await?;
            if !deleted {
                return Err(LibrarySafetyError::Conflict {
                    code: "missing_item_not_missing",
                    message: "失联条目状态已变化，已中止清理且未删除任何失联条目".to_owned(),
                });
            }
            response.deleted_item_ids = missing_ids.clone();
            self.cleanup_deleted_items(&missing_entries).await;
        }

        for (downloader_id, detail, delete_files) in selected {
            let Some((record, _)) = online_details.get(&downloader_id) else {
                return Err(LibrarySafetyError::Unavailable {
                    code: "downloader_unreachable",
                    message: "下载器暂时不可用，无法执行种子删除".to_owned(),
                });
            };
            let active_again = self
                .library
                .list_items(&LibraryItemFilter {
                    limit: None,
                    ..LibraryItemFilter::default()
                })
                .await?;
            let roots_again = self.library.list_roots().await?;
            let roots_again: HashMap<i64, LibraryRoot> = roots_again
                .into_iter()
                .map(|root| (root.id, root))
                .collect();
            if active_again.iter().any(|item| {
                item.downloader_id == Some(downloader_id)
                    && item
                        .torrent_hash
                        .as_deref()
                        .is_some_and(|hash| hash.eq_ignore_ascii_case(&detail.hash))
            }) || torrent_owns_active_item(&detail, &roots_again, &active_again)
            {
                return Err(LibrarySafetyError::Conflict {
                    code: "torrent_linked_to_active_item",
                    message: "该种子在清理前已关联活跃媒体条目，已中止".to_owned(),
                });
            }
            let driver =
                DownloaderDriver::from_record(self.http.clone(), record).map_err(|_| {
                    LibrarySafetyError::Unavailable {
                        code: "downloader_unreachable",
                        message: "下载器暂时不可用，无法执行种子删除".to_owned(),
                    }
                })?;
            let timeout = downloader_timeout(record);
            match tokio::time::timeout(timeout, driver.delete(&detail.hash, delete_files)).await {
                Ok(Ok(())) => {}
                Ok(Err(ClientError::Timeout(_))) | Err(_) => {
                    return Err(LibrarySafetyError::Unavailable {
                        code: "downloader_unreachable",
                        message: "下载器请求超时，无法确认种子删除结果".to_owned(),
                    });
                }
                Ok(Err(_)) => {
                    return Err(LibrarySafetyError::Unavailable {
                        code: "downloader_delete_failed",
                        message: "下载器拒绝删除种子".to_owned(),
                    });
                }
            }
            if delete_files {
                response.deleted_local_files =
                    response
                        .deleted_local_files
                        .saturating_add(if detail.raw_file_count > 0 {
                            detail.raw_file_count
                        } else {
                            detail.files.len()
                        });
            }
            response.removed_torrents.push(RemovedTorrent {
                downloader_id,
                torrent_hash: detail.hash.to_ascii_lowercase(),
                delete_files,
            });
        }
        response.executed =
            !response.deleted_item_ids.is_empty() || !response.removed_torrents.is_empty();
        Ok(response)
    }

    async fn affected_items_for_torrent(
        &self,
        target: &LibraryItem,
        target_root: &LibraryRoot,
        canonical_root: &Path,
        record: &DownloaderRecord,
        detail: &TorrentDetail,
    ) -> Result<Vec<(LibraryItem, LibraryRoot)>, LibrarySafetyError> {
        let roots = self.library.list_roots().await?;
        let roots_by_id: HashMap<i64, LibraryRoot> =
            roots.into_iter().map(|root| (root.id, root)).collect();
        let items = self
            .library
            .list_items(&LibraryItemFilter {
                limit: None,
                include_missing: true,
                ..LibraryItemFilter::default()
            })
            .await?;
        let hash = detail.hash.to_ascii_lowercase();
        let mut affected: Vec<(LibraryItem, LibraryRoot)> = Vec::new();
        for item in items {
            let Some(root) = roots_by_id.get(&item.root_id) else {
                continue;
            };
            let binding_match = item.downloader_id == Some(record.id)
                && item
                    .torrent_hash
                    .as_deref()
                    .is_some_and(|bound| bound.eq_ignore_ascii_case(&hash));
            let path_match = item.root_id == target_root.id
                && matches!(
                    item.item_type,
                    LibraryItemType::Movie | LibraryItemType::Episode
                )
                && torrent_owns_item_path(detail, canonical_root, &item.path);
            if item.id == target.id || binding_match || path_match {
                affected.push((item, root.clone()));
            }
        }
        affected.sort_by_key(|(item, _)| item.id);
        affected.dedup_by_key(|(item, _)| item.id);
        Ok(affected)
    }

    async fn fetch_bound_detail(&self, downloader_id: i64, hash: &str) -> BoundLookup {
        let Ok(Some(record)) = self.downloaders.get_by_id(downloader_id).await else {
            return BoundLookup::Unavailable;
        };
        if !record.is_active {
            return BoundLookup::Unavailable;
        }
        let Ok(driver) = DownloaderDriver::from_record(self.http.clone(), &record) else {
            return BoundLookup::Unavailable;
        };
        let timeout = downloader_timeout(&record);
        match tokio::time::timeout(timeout, driver.get_torrent_detail(hash)).await {
            Ok(Ok(Some(detail))) => BoundLookup::Online(Box::new(record), Box::new(detail)),
            Ok(Ok(None)) => BoundLookup::NotFound,
            Ok(Err(_)) | Err(_) => BoundLookup::Unavailable,
        }
    }

    async fn collect_live_downloaders(&self) -> Result<LiveDownloaders, LibrarySafetyError> {
        let mut online = Vec::new();
        let mut offline = Vec::new();
        let records = self.downloaders.list_active().await?;
        for record in records {
            let driver = match DownloaderDriver::from_record(self.http.clone(), &record) {
                Ok(driver) => driver,
                Err(_) => {
                    offline.push((record, "driver_unavailable"));
                    continue;
                }
            };
            let timeout = downloader_timeout(&record);
            match tokio::time::timeout(timeout, driver.list_torrent_details()).await {
                Ok(Ok(details)) => online.push((record, details)),
                Ok(Err(_)) | Err(_) => offline.push((record, "unreachable")),
            }
        }
        Ok(LiveDownloaders { online, offline })
    }
}

enum BoundLookup {
    Online(Box<DownloaderRecord>, Box<TorrentDetail>),
    NotFound,
    Unavailable,
}

struct LiveDownloaders {
    online: Vec<(DownloaderRecord, Vec<TorrentDetail>)>,
    offline: Vec<(DownloaderRecord, &'static str)>,
}

fn downloader_timeout(record: &DownloaderRecord) -> Duration {
    Duration::from_secs(
        u64::try_from(record.timeout_secs.clamp(1, 300))
            .unwrap_or(30)
            .saturating_add(2),
    )
}

fn safe_display_name(raw: &str) -> String {
    let cleaned = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(256)
        .collect::<String>();
    let trimmed = cleaned.trim();
    // 下载器名称/种子名可能被用户或对端构造成绝对路径；响应中只保留最后一段，
    // 避免任何宿主机绝对路径泄露。
    if trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.as_bytes().get(1) == Some(&b':')
    {
        trimmed
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .trim()
            .to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn normalize_torrent_hash(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !matches!(trimmed.len(), 40 | 64) || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn torrent_owns_active_item(
    detail: &TorrentDetail,
    roots_by_id: &HashMap<i64, LibraryRoot>,
    active_items: &[LibraryItem],
) -> bool {
    let mut canonical_roots: HashMap<i64, Option<PathBuf>> = HashMap::new();
    for item in active_items {
        if !matches!(
            item.item_type,
            LibraryItemType::Movie | LibraryItemType::Episode
        ) {
            continue;
        }
        let canonical_root = canonical_roots
            .entry(item.root_id)
            .or_insert_with(|| {
                roots_by_id
                    .get(&item.root_id)
                    .and_then(|root| std::fs::canonicalize(&root.path).ok())
            })
            .as_deref();
        let Some(canonical_root) = canonical_root else {
            continue;
        };
        if torrent_owns_item_path(detail, canonical_root, &item.path) {
            return true;
        }
    }
    false
}

fn hr_warnings_for_detail(detail: &TorrentDetail) -> Vec<String> {
    let mut warnings = Vec::new();
    if detail.is_downloading {
        warnings.push(format!(
            "种子当前正在下载/校验中（状态：{}），删除会中断任务并可能影响 PT 考核",
            safe_display_name(&detail.state)
        ));
    }
    if detail.ratio < PT_MIN_RATIO && detail.seeding_time_secs < PT_MIN_SEEDING_SECS {
        warnings.push(format!(
            "种子分享率 {:.2} 未达 1.0 且已做种约 {} 小时（不足 72 小时），删除可能触发 PT H&R 规则",
            detail.ratio,
            detail.seeding_time_secs / 3600
        ));
    }
    warnings
}

fn mount_healthy_root(root: &LibraryRoot) -> Option<PathBuf> {
    let metadata = std::fs::metadata(&root.path).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let Some(expected) = root.root_dev {
            if i64::try_from(metadata.dev()).ok() != Some(expected) {
                return None;
            }
        }
    }
    std::fs::canonicalize(&root.path).ok()
}

fn relative_under_root(canonical_root: &Path, path: &str) -> Option<PathBuf> {
    let raw = Path::new(path);
    if let Ok(relative) = raw.strip_prefix(canonical_root) {
        if relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Some(relative.to_path_buf());
        }
    }
    let normalized = normalize_lexical_path(raw);
    if let Ok(relative) = normalized.strip_prefix(canonical_root) {
        if relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        {
            return Some(relative.to_path_buf());
        }
    }
    // 仅 canonicalize 父目录，不跟随末级符号链接：若末级是 symlink，保留其在
    // canonical_root 内的相对名，由 fd-relative 删除器以 O_NOFOLLOW 拒绝。
    if let (Some(parent), Some(name)) = (raw.parent(), raw.file_name()) {
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            let candidate = canonical_parent.join(name);
            if let Ok(relative) = candidate.strip_prefix(canonical_root) {
                if relative
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)))
                {
                    return Some(relative.to_path_buf());
                }
            }
        }
    }
    None
}

fn relative_display_path(item_path: &str, root: &LibraryRoot) -> String {
    if item_path.starts_with("virtual://") {
        return String::new();
    }
    let path = Path::new(item_path);
    let mut bases = vec![PathBuf::from(&root.path)];
    if let Ok(canonical) = std::fs::canonicalize(&root.path) {
        if !bases.contains(&canonical) {
            bases.push(canonical);
        }
    }
    if let Ok(canonical_item) = std::fs::canonicalize(path) {
        for base in &bases {
            if let Ok(relative) = canonical_item.strip_prefix(base) {
                let text = relative.to_string_lossy().replace('\\', "/");
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }
    for base in &bases {
        if let Ok(relative) = path.strip_prefix(base) {
            let text = relative.to_string_lossy().replace('\\', "/");
            if !text.is_empty() {
                return text;
            }
        }
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn sanitize_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        if part.chars().any(char::is_control) {
            return None;
        }
        if part.as_bytes().get(1) == Some(&b':') || (cfg!(windows) && part.contains(':')) {
            return None;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn relative_path_matches_suffix(relative_file: &str, wanted: &str) -> bool {
    let file_parts: Vec<&str> = relative_file.split('/').collect();
    let wanted_parts: Vec<&str> = wanted.split('/').collect();
    file_parts.len() >= wanted_parts.len()
        && file_parts[file_parts.len() - wanted_parts.len()..] == wanted_parts[..]
}

fn torrent_owns_item_path(detail: &TorrentDetail, canonical_root: &Path, item_path: &str) -> bool {
    let Some(item_relative) = relative_under_root(canonical_root, item_path) else {
        return false;
    };
    let item_relative = item_relative.to_string_lossy().replace('\\', "/");
    let item_canonical = std::fs::canonicalize(item_path)
        .unwrap_or_else(|_| normalize_lexical_path(Path::new(item_path)));
    let item_canonical_string = item_canonical.to_string_lossy().into_owned();
    for file in &detail.files {
        if !file_matches_item(
            detail,
            file,
            canonical_root,
            &item_relative,
            &item_canonical_string,
        ) {
            continue;
        }
        return true;
    }
    false
}

fn file_matches_item(
    detail: &TorrentDetail,
    file: &TorrentFileEntry,
    canonical_root: &Path,
    item_relative: &str,
    item_canonical_string: &str,
) -> bool {
    let Some(relative) = sanitize_relative_path(&file.relative_path) else {
        return false;
    };
    let direct = normalize_lexical_path(&Path::new(&detail.save_path).join(&relative));
    let direct = std::fs::canonicalize(&direct).unwrap_or(direct);
    if direct.starts_with(canonical_root) {
        return direct.to_string_lossy() == item_canonical_string;
    }
    relative_path_matches_suffix(item_relative, &relative)
}

/// 仅删除 canonical_root 下的单个普通文件。
///
/// Unix 使用逐段 `openat(O_DIRECTORY|O_NOFOLLOW)` + `statat(SYMLINK_NOFOLLOW)` 确认
/// 普通文件 + 单文件 `unlinkat(AtFlags::empty())`；绝不使用 `AT_REMOVEDIR` 递归，
/// 绝不跟随符号链接。返回 `Ok(true)` 表示已删除，`Ok(false)` 表示文件已不存在。
pub fn unlink_local_media_file(
    canonical_root: &Path,
    item_path: &str,
) -> Result<bool, &'static str> {
    let relative = relative_under_root(canonical_root, item_path).ok_or("path_outside_root")?;
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return Err("invalid_relative_path"),
        }
    }
    let (file_name, directories) = parts.split_last().ok_or("invalid_relative_path")?;

    #[cfg(unix)]
    {
        use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat, unlinkat};
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::io::OwnedFd;

        fn c_name(bytes: &[u8]) -> Result<CString, &'static str> {
            CString::new(bytes).map_err(|_| "invalid_path")
        }
        let root_c = c_name(canonical_root.as_os_str().as_bytes())?;
        let mut dir_fd: OwnedFd = match openat(
            rustix::fs::CWD,
            root_c.as_c_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(false),
            Err(_) => return Err("open_root_failed"),
        };
        for directory in directories {
            let name = c_name(directory.as_bytes())?;
            let next = match openat(
                &dir_fd,
                name.as_c_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::NOENT) => return Ok(false),
                Err(_) => return Err("open_parent_failed"),
            };
            dir_fd = next;
        }
        let file_c = c_name(file_name.as_bytes())?;
        match statat(&dir_fd, file_c.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => {
                let file_type = FileType::from_raw_mode(stat.st_mode);
                if !file_type.is_file() {
                    return Err("refusing_non_regular_file");
                }
            }
            Err(rustix::io::Errno::NOENT) => return Ok(false),
            Err(_) => return Err("stat_failed"),
        }
        match unlinkat(&dir_fd, file_c.as_c_str(), AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(_) => Err("unlink_failed"),
        }
    }
    #[cfg(not(unix))]
    {
        let path = canonical_root.join(&relative);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err("refusing_non_regular_file");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err("stat_failed"),
        }
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err("unlink_failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail(
        state: &str,
        ratio: f64,
        seeding_time_secs: u64,
        is_downloading: bool,
    ) -> TorrentDetail {
        TorrentDetail {
            hash: "a".repeat(40),
            name: "test".to_owned(),
            state: state.to_owned(),
            progress: 1.0,
            total_size_bytes: 100,
            ratio,
            seeding_time_secs,
            save_path: "/downloads".to_owned(),
            is_downloading,
            is_seeding: !is_downloading,
            is_complete: true,
            files: vec![TorrentFileEntry {
                relative_path: "movie.mkv".to_owned(),
                size_bytes: 100,
                progress: 1.0,
                is_complete: true,
            }],
            raw_file_count: 1,
        }
    }

    #[test]
    fn hr_warnings_cover_downloading_and_ratio_time_thresholds() {
        let downloading = detail("checkingUP", 2.0, 80 * 3600, true);
        let warnings = hr_warnings_for_detail(&downloading);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("下载/校验中"));

        let low_ratio = detail("uploading", 0.99, 71 * 3600, false);
        let warnings = hr_warnings_for_detail(&low_ratio);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("分享率"));

        assert!(hr_warnings_for_detail(&detail("uploading", 0.5, 72 * 3600, false)).is_empty());
        assert!(hr_warnings_for_detail(&detail("uploading", 1.0, 0, false)).is_empty());
    }

    #[test]
    fn hash_and_relative_path_sanitizers_reject_escape_forms() {
        assert_eq!(
            normalize_torrent_hash(&"AB".repeat(20)).as_deref(),
            Some("ab".repeat(20).as_str())
        );
        assert!(normalize_torrent_hash("abcd").is_none());
        assert!(normalize_torrent_hash(&"g".repeat(40)).is_none());
        assert_eq!(
            sanitize_relative_path("Show/Season 1/ep.mkv").as_deref(),
            Some("Show/Season 1/ep.mkv")
        );
        assert!(sanitize_relative_path("../escape.mkv").is_none());
        assert!(sanitize_relative_path("/abs/path.mkv").is_none());
        assert!(sanitize_relative_path("a/./b.mkv").is_none());
        assert!(sanitize_relative_path("a//b.mkv").is_none());
        assert!(sanitize_relative_path("C:\\evil.mkv").is_none());
        assert_eq!(
            sanitize_relative_path("Show: S01E02.mkv").as_deref(),
            Some("Show: S01E02.mkv")
        );
        assert!(relative_path_matches_suffix(
            "Show/Season 1/ep.mkv",
            "Season 1/ep.mkv"
        ));
        assert!(!relative_path_matches_suffix(
            "Show/Season 10/ep.mkv",
            "Season 1/ep.mkv"
        ));
    }
}
