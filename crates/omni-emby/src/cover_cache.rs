//! 有界的封面字节 + 强 ETag 内存 LRU 缓存。
//!
//! 缓存键只由数据库元数据派生（条目 `updated_at`、变体、路径/子条目指纹），不做任何
//! 磁盘 stat；真正的磁盘新鲜度由 [`CoverSourceStamp`] 与候选链在缓存命中后复核（经
//! 根目录 containment 的拒绝 symlink 打开 + 长度 + mtime）。元数据变更走新的缓存键，
//! 文件内容被替换或更高优先级候选出现/变化时命中路径识别为过期并重新读取。
//!
//! 缓存本身不访问磁盘，也不持有文件读取许可：调用方负责在读取/复核期间持有
//! `file_read_semaphore` 许可——包括 `If-None-Match` 的 304 路径（必须先复核新鲜度，
//! 绝不返回陈旧 304）。
//!
//! 所有写入缓存的来源快照都必须通过 [`read_contained_image_candidate`] /
//! [`read_embedded_cover_candidate`] 在同一打开文件句柄上做读取前后两次 `fstat`
//! （`(len, mtime)`），杜绝「按路径 stat 与读取句柄不是同一文件」的 TOCTOU。

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use axum::body::{Body, Bytes};
use sha2::{Digest as _, Sha256};
use tokio::sync::OwnedSemaphorePermit;

use crate::stream::STREAM_BUFFER_BYTES;
use crate::{EmbyError, open_contained_handle};

/// 封面缓存总字节上限（16 MiB）。
pub const COVER_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 单条封面缓存条目字节上限（2 MiB）；超限条目直接绕过缓存且不驱逐其它条目。
pub const COVER_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
/// 封面缓存条目数上限。
pub const COVER_CACHE_MAX_ENTRIES: usize = 512;
/// 单条缓存条目允许携带的更高优先级跳过候选数上限；超过则绕过缓存。
pub const MAX_CACHED_SKIPPED_CANDIDATES: usize = 64;

/// 封面缓存键：完全由数据库元数据派生，不做磁盘 stat。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoverCacheKey {
    /// 条目 ID 的十进制字符串。
    pub item_id: String,
    /// 条目 `updated_at`（元数据更新即换键）。
    pub updated_at: i64,
    /// 图片变体稳定标签（`primary` / `backdrop` / `audiobook` 等）。
    pub variant: &'static str,
    /// 数据库派生的来源指纹（路径或子条目指纹）。
    pub source: String,
    /// 数据库派生的文件 mtime（Unix 秒，若适用）。
    pub mtime: Option<i64>,
}

impl CoverCacheKey {
    /// 构造缓存键。
    #[must_use]
    pub fn new(
        item_id: impl Into<String>,
        updated_at: i64,
        variant: &'static str,
        source: impl Into<String>,
        mtime: Option<i64>,
    ) -> Self {
        Self {
            item_id: item_id.into(),
            updated_at,
            variant,
            source: source.into(),
            mtime,
        }
    }
}

/// 已读取来源文件的可复核快照（根目录 + 路径 + 长度 + mtime 纳秒）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverSourceStamp {
    /// 包含该文件的媒体库根目录。
    pub root: String,
    /// 产生封面字节的文件路径。
    pub path: String,
    /// 捕获时的文件字节数。
    pub len: u64,
    /// 捕获时的 mtime（Unix 纳秒）。
    pub modified_ns: i64,
}

impl CoverSourceStamp {
    /// 从**已经打开的受约束文件句柄**捕获 `(len, mtime)`（`fstat`）。
    ///
    /// 读取字节的路径必须在读取前与读取后都对同一个句柄调用本函数，确认两次快照
    /// 一致后才允许把字节与快照一起写入缓存；绝不能关闭句柄后再按路径 stat。
    #[must_use]
    pub fn from_file(root: &Path, path: &Path, file: &std::fs::File) -> Option<Self> {
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            root: root.to_string_lossy().into_owned(),
            path: stamped_path(root, path).to_string_lossy().into_owned(),
            len: metadata.len(),
            modified_ns: modified_ns(&metadata)?,
        })
    }

    /// 通过根目录 containment 打开句柄后捕获快照（仅用于独立测试/非字节读取路径；
    /// 读取封面字节必须使用 [`read_contained_image_candidate`] 等带前后 `fstat` 的助手）。
    #[must_use]
    pub fn capture(root: &Path, path: &Path) -> Option<Self> {
        let file = open_contained_handle(root, path).ok()?;
        Self::from_file(root, path, &file)
    }

    /// 复核来源文件：通过根目录 containment 的拒绝 symlink 打开、仍为普通文件且
    /// 长度与 mtime 均未变化。任何错误都返回 `false`（fail-closed，调用方重新读取）。
    #[must_use]
    pub fn is_fresh(&self) -> bool {
        let Ok(file) = open_contained_handle(Path::new(&self.root), Path::new(&self.path)) else {
            return false;
        };
        let Ok(metadata) = file.metadata() else {
            return false;
        };
        metadata.is_file()
            && metadata.len() == self.len
            && modified_ns(&metadata) == Some(self.modified_ns)
    }
}

/// 把相对路径按根目录展开后保存，保证快照复核使用与读取时一致的路径。
fn stamped_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

/// 候选文件在被跳过时的存在状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoverCandidateState {
    /// 无法作为受约束普通文件打开（缺失 / symlink / 目录 / 越界）。
    Absent,
    /// 打开过；记录 `(len, mtime ns)`。
    Present {
        /// 文件字节数。
        len: u64,
        /// 文件 mtime（Unix 纳秒）。
        modified_ns: i64,
    },
}

/// 缓存条目记录的一个更高优先级候选：路径 + 读取时观察到的状态。
///
/// 缓存命中复核时，`Absent` 必须仍然无法打开，`Present` 必须仍保持相同的
/// `(len, mtime)`；否则说明更高优先级候选出现或变化，缓存必须重新加载。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverCandidateStamp {
    /// 包含该候选的媒体库根目录。
    pub root: String,
    /// 候选文件路径。
    pub path: String,
    /// 读取缓存条目时观察到的状态。
    pub state: CoverCandidateState,
}

impl CoverCandidateStamp {
    /// 记录一个当时无法打开或无法确认稳定状态的候选（缺失 / symlink / 越界 /
    /// 读取期间变化）。复核时只要该路径可打开就视为状态变化（fail-closed）。
    #[must_use]
    pub fn absent(root: &Path, path: &Path) -> Self {
        Self {
            root: root.to_string_lossy().into_owned(),
            path: stamped_path(root, path).to_string_lossy().into_owned(),
            state: CoverCandidateState::Absent,
        }
    }

    /// 记录一个当时存在但未产生封面的候选。
    #[must_use]
    pub fn present(root: &Path, path: &Path, stamp: &CoverSourceStamp) -> Self {
        Self {
            root: root.to_string_lossy().into_owned(),
            path: stamped_path(root, path).to_string_lossy().into_owned(),
            state: CoverCandidateState::Present {
                len: stamp.len,
                modified_ns: stamp.modified_ns,
            },
        }
    }

    /// 候选是否仍保持读取缓存时的状态（fail-closed：任何打开/stat 失败都视为变化）。
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        let root = Path::new(&self.root);
        let path = Path::new(&self.path);
        match &self.state {
            CoverCandidateState::Absent => open_contained_handle(root, path).is_err(),
            CoverCandidateState::Present {
                len,
                modified_ns: expected,
            } => {
                let Ok(file) = open_contained_handle(root, path) else {
                    return false;
                };
                let Ok(metadata) = file.metadata() else {
                    return false;
                };
                metadata.is_file()
                    && metadata.len() == *len
                    && modified_ns(&metadata) == Some(*expected)
            }
        }
    }
}

/// 图片候选读取结果。
pub enum CoverImageRead {
    /// 打开失败（缺失 / symlink / 越界 / 非普通文件等）；保留原始错误。
    OpenFailed(EmbyError),
    /// 文件已打开但读取失败 / 超限 / 不稳定；`stamp` 仅在读取前后 `fstat`
    /// 一致时为 `Some`，否则为 `None`（调用方按 absent 记录，fail-closed）。
    Unusable {
        /// 读取失败原因。
        error: EmbyError,
        /// 稳定时与读取前一致的文件快照（无法确认稳定时为 `None`）。
        stamp: Option<CoverSourceStamp>,
    },
    /// 读取成功；`stamp` 为 `None` 表示前后 `fstat` 不一致且重试后仍不稳定
    /// （调用方可以返回字节，但**禁止**写入缓存）。
    Loaded {
        /// 读取到的字节。
        bytes: Vec<u8>,
        /// 稳定快照；`None` 表示禁止缓存。
        stamp: Option<CoverSourceStamp>,
    },
}

/// 在受约束句柄上做读取前后两次 `fstat` 的有界读取。
///
/// 若读取期间 `(len, mtime)` 变化，最多重试一次；第二次仍不稳定时返回字节但
/// `stamp: None`，确保不匹配的「字节 + 快照」永远不会进入缓存。
pub fn read_contained_image_candidate(root: &Path, path: &Path, max_bytes: u64) -> CoverImageRead {
    read_contained_image_candidate_with(root, path, max_bytes, |_| {})
}

fn read_contained_image_candidate_with<F>(
    root: &Path,
    path: &Path,
    max_bytes: u64,
    mut after_read: F,
) -> CoverImageRead
where
    F: FnMut(&Path),
{
    for attempt in 0..2 {
        let file = match open_contained_handle(root, path) {
            Ok(file) => file,
            Err(error) => return CoverImageRead::OpenFailed(error),
        };
        let Some(pre) = CoverSourceStamp::from_file(root, path, &file) else {
            return CoverImageRead::OpenFailed(EmbyError::Forbidden);
        };
        if pre.len > max_bytes {
            let post = CoverSourceStamp::from_file(root, path, &file);
            if post.as_ref() == Some(&pre) {
                return CoverImageRead::Unusable {
                    error: EmbyError::BadRequest,
                    stamp: post,
                };
            }
            if attempt == 1 {
                return CoverImageRead::Unusable {
                    error: EmbyError::BadRequest,
                    stamp: None,
                };
            }
            continue;
        }
        let mut bytes = Vec::new();
        let read_result = (&file)
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes);
        after_read(path);
        if let Err(error) = read_result {
            let post = CoverSourceStamp::from_file(root, path, &file);
            if post.as_ref() == Some(&pre) {
                return CoverImageRead::Unusable {
                    error: EmbyError::Io(error),
                    stamp: post,
                };
            }
            if attempt == 1 {
                return CoverImageRead::Unusable {
                    error: EmbyError::Io(error),
                    stamp: None,
                };
            }
            continue;
        }
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
            let post = CoverSourceStamp::from_file(root, path, &file);
            if post.as_ref() == Some(&pre) {
                return CoverImageRead::Unusable {
                    error: EmbyError::BadRequest,
                    stamp: post,
                };
            }
            if attempt == 1 {
                return CoverImageRead::Unusable {
                    error: EmbyError::BadRequest,
                    stamp: None,
                };
            }
            continue;
        }
        let Some(post) = CoverSourceStamp::from_file(root, path, &file) else {
            if attempt == 1 {
                return CoverImageRead::Unusable {
                    error: EmbyError::Forbidden,
                    stamp: None,
                };
            }
            continue;
        };
        if post == pre && post.len == u64::try_from(bytes.len()).unwrap_or(u64::MAX) {
            return CoverImageRead::Loaded {
                bytes,
                stamp: Some(post),
            };
        }
        if attempt == 1 {
            return CoverImageRead::Loaded { bytes, stamp: None };
        }
        // 第一次不一致：重新打开并重读一次。
    }
    CoverImageRead::Unusable {
        error: EmbyError::Io(std::io::Error::other("cover source changed during read")),
        stamp: None,
    }
}

/// 内嵌封面候选读取结果。
pub enum CoverEmbeddedRead {
    /// 打开失败（缺失 / symlink / 越界 / 非普通文件等）。
    OpenFailed(EmbyError),
    /// 文件已打开但没有可用内嵌封面；`stamp` 仅在读取前后 `fstat` 一致时为
    /// `Some`，否则为 `None`（调用方按 absent 记录，fail-closed）。
    Skipped(Option<CoverSourceStamp>),
    /// 读取成功；`stamp` 为 `None` 表示禁止缓存。
    Loaded {
        /// 封面字节。
        bytes: Vec<u8>,
        /// 嗅探得到的图片 MIME。
        mime: &'static str,
        /// 稳定快照；`None` 表示禁止缓存。
        stamp: Option<CoverSourceStamp>,
    },
}

/// 在受约束句柄上读取内嵌封面，并在读取前后对同一句柄做 `fstat` 一致性校验。
///
/// 读取期间文件变化时最多重试一次；第二次仍变化则返回字节但 `stamp: None`（禁止缓存）。
pub fn read_embedded_cover_candidate(root: &Path, path: &Path) -> CoverEmbeddedRead {
    read_embedded_cover_candidate_with(root, path, |_| {})
}

fn read_embedded_cover_candidate_with<F>(
    root: &Path,
    path: &Path,
    mut after_read: F,
) -> CoverEmbeddedRead
where
    F: FnMut(&Path),
{
    for attempt in 0..2 {
        let file = match open_contained_handle(root, path) {
            Ok(file) => file,
            Err(error) => return CoverEmbeddedRead::OpenFailed(error),
        };
        let Some(pre) = CoverSourceStamp::from_file(root, path, &file) else {
            return CoverEmbeddedRead::OpenFailed(EmbyError::Forbidden);
        };
        let probe = match file.try_clone() {
            Ok(probe) => probe,
            Err(error) => return CoverEmbeddedRead::OpenFailed(EmbyError::Io(error)),
        };
        let cover = match omni_music::read_cover_from_file(file, path) {
            Ok(cover) if !cover.bytes.is_empty() => Some(cover),
            _ => None,
        };
        after_read(path);
        let post = CoverSourceStamp::from_file(root, path, &probe);
        let stable = post.as_ref() == Some(&pre);
        match cover {
            Some(cover) if stable => {
                return CoverEmbeddedRead::Loaded {
                    bytes: cover.bytes,
                    mime: cover.mime,
                    stamp: post,
                };
            }
            None if stable => return CoverEmbeddedRead::Skipped(post),
            Some(cover) => {
                if attempt == 1 {
                    return CoverEmbeddedRead::Loaded {
                        bytes: cover.bytes,
                        mime: cover.mime,
                        stamp: None,
                    };
                }
            }
            None => {
                if attempt == 1 {
                    return CoverEmbeddedRead::Skipped(None);
                }
            }
        }
    }
    CoverEmbeddedRead::Skipped(None)
}

/// 文件的 mtime（Unix 纳秒）；时间戳无法表示为 `i64` 时返回 `None`。
fn modified_ns(metadata: &std::fs::Metadata) -> Option<i64> {
    let modified = metadata.modified().ok()?;
    match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_nanos()).ok(),
        Err(error) => i64::try_from(error.duration().as_nanos())
            .ok()
            .map(|nanos| -nanos),
    }
}

/// 一条已缓存的封面：强 ETag、MIME、共享字节与可选来源快照。
#[derive(Debug, Clone)]
pub struct CoverCacheEntry {
    /// 带引号的强 ETag（`"<sha256 hex>"`）。
    pub etag: String,
    /// 嗅探得到的图片 MIME。
    pub mime: &'static str,
    /// 共享的图片字节（克隆为 O(1) 引用计数递增）。
    pub bytes: Bytes,
    /// 产生缓存字节的来源文件快照；`None` 时缓存命中总视为过期（重新读取）。
    pub source: Option<CoverSourceStamp>,
    /// 产生缓存字节之前被跳过/缺席的更高优先级候选（按优先级顺序）。
    pub skipped: Vec<CoverCandidateStamp>,
}

impl CoverCacheEntry {
    /// 构造缓存条目（无更高优先级候选链）。
    #[must_use]
    pub fn new(
        etag: String,
        mime: &'static str,
        bytes: Bytes,
        source: Option<CoverSourceStamp>,
    ) -> Self {
        Self::with_candidates(etag, mime, bytes, source, Vec::new())
    }

    /// 构造带更高优先级候选链的缓存条目。
    #[must_use]
    pub fn with_candidates(
        etag: String,
        mime: &'static str,
        bytes: Bytes,
        source: Option<CoverSourceStamp>,
        skipped: Vec<CoverCandidateStamp>,
    ) -> Self {
        Self {
            etag,
            mime,
            bytes,
            source,
            skipped,
        }
    }

    /// 赢家来源是否仍新鲜；无来源快照时返回 `false`（调用方随后重新读取）。
    #[must_use]
    pub fn is_source_fresh(&self) -> bool {
        self.source.as_ref().is_some_and(CoverSourceStamp::is_fresh)
    }

    /// 完整新鲜度：赢家来源仍新鲜，且所有更高优先级候选保持读取时的状态
    /// （缺席的仍然缺席，存在且被跳过的保持相同 `(len, mtime)`）。
    #[must_use]
    pub fn is_fresh(&self) -> bool {
        self.is_source_fresh() && self.skipped.iter().all(CoverCandidateStamp::is_unchanged)
    }
}

/// 缓存内部状态：条目表 + LRU 顺序（`front` 最旧，`back` 最新）+ 总字节数。
#[derive(Debug)]
struct CoverCacheInner {
    entries: HashMap<CoverCacheKey, CoverCacheEntry>,
    recency: VecDeque<CoverCacheKey>,
    total_bytes: usize,
}

impl CoverCacheInner {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            recency: VecDeque::new(),
            total_bytes: 0,
        }
    }

    /// 把 `key` 移到最近使用位置（不存在时追加到队尾）。
    fn touch(&mut self, key: &CoverCacheKey) {
        if let Some(index) = self.recency.iter().position(|candidate| candidate == key) {
            let _ = self.recency.remove(index);
        }
        self.recency.push_back(key.clone());
    }

    /// 移除 `key` 的条目并同步总字节数与 LRU 队列。
    fn remove(&mut self, key: &CoverCacheKey) {
        if let Some(entry) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes.len());
        }
        if let Some(index) = self.recency.iter().position(|candidate| candidate == key) {
            let _ = self.recency.remove(index);
        }
    }

    /// 弹出最久未使用的条目（同步总字节数）。
    fn evict_oldest(&mut self) -> bool {
        let Some(oldest) = self.recency.pop_front() else {
            return false;
        };
        if let Some(entry) = self.entries.remove(&oldest) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes.len());
        }
        true
    }
}

/// 有界封面 LRU 缓存（`Mutex` 内部可变 + 原子命中/未命中计数）。
#[derive(Debug)]
pub struct CoverCache {
    inner: Mutex<CoverCacheInner>,
    max_bytes: usize,
    max_entry_bytes: usize,
    max_entries: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for CoverCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CoverCache {
    /// 使用硬上限（16 MiB / 单条 2 MiB / 512 条）构造空缓存。
    #[must_use]
    pub fn new() -> Self {
        Self::bounded(
            COVER_CACHE_MAX_BYTES,
            COVER_CACHE_MAX_ENTRY_BYTES,
            COVER_CACHE_MAX_ENTRIES,
        )
    }

    fn bounded(max_bytes: usize, max_entry_bytes: usize, max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(CoverCacheInner::new()),
            max_bytes,
            max_entry_bytes,
            max_entries,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// 使用自定义上限构造空缓存（仅测试）。
    #[cfg(test)]
    pub(crate) fn with_limits(
        max_bytes: usize,
        max_entry_bytes: usize,
        max_entries: usize,
    ) -> Self {
        Self::bounded(max_bytes, max_entry_bytes, max_entries)
    }

    fn lock(&self) -> MutexGuard<'_, CoverCacheInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 查询缓存并更新 LRU 最近使用位置与命中/未命中计数。
    #[must_use]
    pub fn get(&self, key: &CoverCacheKey) -> Option<CoverCacheEntry> {
        let mut inner = self.lock();
        let found = inner.entries.get(key).cloned();
        match found {
            Some(entry) => {
                inner.touch(key);
                self.hits.fetch_add(1, Ordering::Relaxed);
                Some(entry)
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// 插入条目：超限条目（字节/条目数/跳过候选数）绕过缓存并移除同键旧条目
    /// （不驱逐其它条目）；否则先移除同键旧条目（避免重复计费），再按 LRU 驱逐
    /// 直到总字节数与条目数都满足上限。
    pub fn insert(&self, key: CoverCacheKey, entry: CoverCacheEntry) {
        let bytes = entry.bytes.len();
        let mut inner = self.lock();
        inner.remove(&key);
        // 单条超限、总上限装不下、跳过候选元数据超限或条目数上限为 0：
        // 绕过缓存（不驱逐其它条目）。
        if bytes > self.max_entry_bytes
            || bytes > self.max_bytes
            || entry.skipped.len() > MAX_CACHED_SKIPPED_CANDIDATES
            || self.max_entries == 0
        {
            return;
        }
        while !inner.entries.is_empty()
            && (inner.total_bytes.saturating_add(bytes) > self.max_bytes
                || inner.entries.len() >= self.max_entries)
        {
            if !inner.evict_oldest() {
                break;
            }
        }
        inner.total_bytes = inner.total_bytes.saturating_add(bytes);
        inner.entries.insert(key.clone(), entry);
        inner.recency.push_back(key);
    }

    /// 移除指定键的条目。
    pub fn remove(&self, key: &CoverCacheKey) {
        self.lock().remove(key);
    }

    /// 当前缓存的条目数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// 缓存是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().entries.is_empty()
    }

    /// 当前缓存条目占用的总字节数。
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.lock().total_bytes
    }

    /// 累计命中次数。
    #[must_use]
    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// 累计未命中次数。
    #[must_use]
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
}

/// 强 ETag：`"<sha256 hex>"`（带引号，共 66 字节）。
#[must_use]
pub fn cover_etag(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut etag = String::with_capacity(66);
    etag.push('"');
    for byte in digest {
        etag.push(HEX[usize::from(byte >> 4)] as char);
        etag.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    etag.push('"');
    etag
}

/// 从共享 `Bytes` 惰性生成响应体：按 [`STREAM_BUFFER_BYTES`] 逐块 `split_to`（零拷贝），
/// 并把 `permit` 绑定到流状态，直到响应体被完整消费或丢弃才释放。
pub fn cached_bytes_body(bytes: Bytes, permit: OwnedSemaphorePermit) -> Body {
    let stream =
        futures_util::stream::unfold((bytes, permit), |(mut remaining, permit)| async move {
            if remaining.is_empty() {
                return None;
            }
            let chunk = remaining.split_to(remaining.len().min(STREAM_BUFFER_BYTES));
            Some((Ok::<Bytes, std::io::Error>(chunk), (remaining, permit)))
        });
    Body::from_stream(stream)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use futures_util::StreamExt as _;
    use tokio::sync::Semaphore;

    use super::*;

    fn key(item: &str, updated_at: i64) -> CoverCacheKey {
        CoverCacheKey::new(
            item,
            updated_at,
            "primary",
            format!("/media/{item}.jpg"),
            Some(updated_at),
        )
    }

    fn entry_with_len(len: usize) -> CoverCacheEntry {
        CoverCacheEntry::new(
            cover_etag(&vec![7_u8; len]),
            "image/jpeg",
            Bytes::from(vec![7_u8; len]),
            None,
        )
    }

    fn entry_from(bytes: &[u8]) -> CoverCacheEntry {
        CoverCacheEntry::new(
            cover_etag(bytes),
            "image/jpeg",
            Bytes::from(bytes.to_vec()),
            None,
        )
    }

    /// 独立临时目录（测试结束由 `Drop` 清理）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "omni-emby-cover-cache-{}-{label}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("temp dir creates");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn lru_evicts_least_recently_used_under_byte_cap() {
        let cache = CoverCache::with_limits(100, 100, 10);
        cache.insert(key("a", 1), entry_with_len(40));
        cache.insert(key("b", 1), entry_with_len(40));
        assert_eq!(cache.total_bytes(), 80);
        assert_eq!(cache.len(), 2);

        // 命中 A，使其成为最近使用；随后插入 C 必须驱逐 B。
        assert!(cache.get(&key("a", 1)).is_some());
        cache.insert(key("c", 1), entry_with_len(40));

        assert!(cache.get(&key("b", 1)).is_none());
        assert!(cache.get(&key("a", 1)).is_some());
        assert!(cache.get(&key("c", 1)).is_some());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 80);
    }

    #[test]
    fn entry_count_cap_evicts_least_recently_used() {
        let cache = CoverCache::with_limits(1_000, 100, 2);
        cache.insert(key("a", 1), entry_with_len(10));
        cache.insert(key("b", 1), entry_with_len(10));
        assert!(cache.get(&key("a", 1)).is_some());

        cache.insert(key("c", 1), entry_with_len(10));

        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 20);
        assert!(cache.get(&key("b", 1)).is_none());
        assert!(cache.get(&key("a", 1)).is_some());
        assert!(cache.get(&key("c", 1)).is_some());
    }

    #[test]
    fn oversized_entry_bypasses_and_does_not_evict_existing_entries() {
        let cache = CoverCache::with_limits(1_000, 10, 10);
        cache.insert(key("small", 1), entry_with_len(5));

        cache.insert(key("big", 1), entry_with_len(11));

        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 5);
        assert!(cache.get(&key("big", 1)).is_none());
        assert!(cache.get(&key("small", 1)).is_some());

        // 同键已存在时，超限插入会移除旧条目但不驱逐其它条目。
        cache.insert(key("small", 1), entry_with_len(11));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.total_bytes(), 0);
    }

    #[test]
    fn real_hard_entry_limit_bypasses_without_storing() {
        let cache = CoverCache::new();
        cache.insert(key("a", 1), entry_with_len(16));
        cache.insert(
            key("huge", 1),
            entry_with_len(COVER_CACHE_MAX_ENTRY_BYTES + 1),
        );
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 16);
        assert!(cache.get(&key("huge", 1)).is_none());
    }

    #[test]
    fn updated_at_change_is_a_miss_and_keeps_old_entry() {
        let cache = CoverCache::with_limits(1_000, 100, 10);
        cache.insert(key("a", 1), entry_with_len(30));
        let before = cache.hits();

        assert!(cache.get(&key("a", 2)).is_none());
        assert_eq!(cache.hits(), before);
        assert_eq!(cache.misses(), 1);
        assert!(cache.get(&key("a", 1)).is_some());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 30);
    }

    #[test]
    fn replacing_same_key_does_not_double_count_bytes() {
        let cache = CoverCache::with_limits(1_000, 100, 10);
        cache.insert(key("a", 1), entry_with_len(30));
        cache.insert(key("a", 1), entry_with_len(50));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 50);

        cache.insert(key("a", 1), entry_with_len(10));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.total_bytes(), 10);

        cache.remove(&key("a", 1));
        assert!(cache.is_empty());
        assert_eq!(cache.total_bytes(), 0);
    }

    #[tokio::test]
    async fn cached_bytes_body_streams_lazily_and_holds_permit_until_consumed() {
        let payload: Vec<u8> = (0..700_000_u32).map(|value| (value % 251) as u8).collect();
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore
            .clone()
            .try_acquire_owned()
            .expect("permit available");
        let body = cached_bytes_body(Bytes::from(payload.clone()), permit);
        assert_eq!(semaphore.available_permits(), 0, "permit held by body");

        let mut stream = body.into_data_stream();
        let first = stream
            .next()
            .await
            .expect("first frame")
            .expect("first frame ok");
        assert!(!first.is_empty());
        assert!(first.len() <= STREAM_BUFFER_BYTES);
        assert_eq!(
            semaphore.available_permits(),
            0,
            "permit still held after first frame"
        );

        let mut assembled = first.to_vec();
        let mut chunk_count = 1_usize;
        while let Some(frame) = stream.next().await {
            let frame = frame.expect("frame ok");
            assert!(!frame.is_empty());
            assert!(frame.len() <= STREAM_BUFFER_BYTES);
            chunk_count += 1;
            assembled.extend_from_slice(&frame);
        }
        assert!(chunk_count > 1, "payload must span multiple frames");
        assert_eq!(assembled, payload, "exact reassembly");
        assert_eq!(
            semaphore.available_permits(),
            1,
            "permit released after full consumption"
        );
    }

    #[tokio::test]
    async fn cached_bytes_body_drop_mid_stream_releases_permit() {
        let payload = Bytes::from(vec![9_u8; STREAM_BUFFER_BYTES + 10]);
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = semaphore
            .clone()
            .try_acquire_owned()
            .expect("permit available");
        let mut stream = cached_bytes_body(payload, permit).into_data_stream();
        let first = stream.next().await.expect("first frame").expect("ok");
        assert_eq!(first.len(), STREAM_BUFFER_BYTES);
        assert_eq!(semaphore.available_permits(), 0);
        drop(stream);
        assert_eq!(
            semaphore.available_permits(),
            1,
            "dropping the body releases the permit"
        );
    }

    #[test]
    fn cover_etag_is_quoted_stable_sha256_hex() {
        let etag = cover_etag(b"hello");
        assert_eq!(
            etag,
            "\"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824\""
        );
        assert_eq!(etag.len(), 66);
        assert!(etag.starts_with('"') && etag.ends_with('"'));
        assert_eq!(etag, cover_etag(b"hello"));
        assert_ne!(etag, cover_etag(b"hello!"));
        assert!(
            etag[1..65]
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
        );
    }

    #[test]
    fn source_stamp_is_fresh_until_file_changes_or_disappears() {
        let dir = TempDir::new("stamp");
        let file = dir.path.join("cover.jpg");
        std::fs::write(&file, b"first-cover-bytes").expect("write file");

        let stamp = CoverSourceStamp::capture(&dir.path, &file).expect("stamp captured");
        assert!(stamp.is_fresh());

        // 长度变化 → 过期。
        std::fs::write(&file, b"second-cover-bytes-with-different-length").expect("rewrite file");
        assert!(!stamp.is_fresh());

        // 重新捕获后删除 → 过期。
        let refreshed = CoverSourceStamp::capture(&dir.path, &file).expect("stamp recaptured");
        assert!(refreshed.is_fresh());
        std::fs::remove_file(&file).expect("remove file");
        assert!(!refreshed.is_fresh());
    }

    #[cfg(unix)]
    #[test]
    fn source_stamp_rejects_symlink_replacement() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("stamp-symlink");
        let file = dir.path.join("cover.jpg");
        let target = dir.path.join("other.jpg");
        std::fs::write(&file, b"real-cover").expect("write file");
        std::fs::write(&target, b"real-cover").expect("write target");
        let stamp = CoverSourceStamp::capture(&dir.path, &file).expect("stamp captured");
        assert!(stamp.is_fresh());

        std::fs::remove_file(&file).expect("remove real file");
        symlink(&target, &file).expect("symlink replacement");
        assert!(!stamp.is_fresh());
    }

    #[test]
    fn candidate_chain_invalidates_on_absent_appearing_or_present_changing() {
        let dir = TempDir::new("chain");
        let winner = dir.path.join("cover.jpg");
        let missing = dir.path.join("poster.jpg");
        let present = dir.path.join("01.mp3");
        std::fs::write(&winner, b"winner-bytes").expect("winner writes");
        std::fs::write(&present, b"audio-without-cover").expect("present writes");

        let winner_stamp = CoverSourceStamp::capture(&dir.path, &winner).expect("winner stamp");
        let present_stamp = CoverSourceStamp::capture(&dir.path, &present).expect("present stamp");
        let entry = CoverCacheEntry::with_candidates(
            cover_etag(b"winner-bytes"),
            "image/jpeg",
            Bytes::from_static(b"winner-bytes"),
            Some(winner_stamp.clone()),
            vec![
                CoverCandidateStamp::absent(&dir.path, &missing),
                CoverCandidateStamp::present(&dir.path, &present, &present_stamp),
            ],
        );
        assert!(entry.is_fresh());

        // 更高优先级候选从缺席变为存在 → 立即过期。
        std::fs::write(&missing, b"new-poster").expect("poster created");
        assert!(!entry.is_fresh());
        std::fs::remove_file(&missing).expect("poster removed");
        assert!(entry.is_fresh());

        // 已存在但被跳过的候选内容变化 → 立即过期。
        std::fs::write(&present, b"audio-without-cover-changed-length").expect("present changed");
        assert!(!entry.is_fresh());
        let refreshed_present = CoverSourceStamp::capture(&dir.path, &present).expect("new stamp");
        let refreshed_entry = CoverCacheEntry::with_candidates(
            cover_etag(b"winner-bytes"),
            "image/jpeg",
            Bytes::from_static(b"winner-bytes"),
            Some(winner_stamp.clone()),
            vec![CoverCandidateStamp::present(
                &dir.path,
                &present,
                &refreshed_present,
            )],
        );
        assert!(refreshed_entry.is_fresh());

        // 赢家被替换为 symlink → 过期。
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alternate = dir.path.join("alternate.jpg");
            std::fs::write(&alternate, b"winner-bytes").expect("alternate writes");
            std::fs::remove_file(&winner).expect("winner removed");
            symlink(&alternate, &winner).expect("winner symlink");
            assert!(!refreshed_entry.is_fresh());
            assert!(!winner_stamp.is_fresh());
        }
    }

    #[test]
    fn stamped_read_retries_and_returns_consistent_new_bytes_and_stamp() {
        let dir = TempDir::new("toctou-retry");
        let file = dir.path.join("cover.jpg");
        std::fs::write(&file, b"old").expect("old writes");
        let mut rewrites = 0_usize;
        let read =
            read_contained_image_candidate_with(&dir.path, &file, 16 * 1024 * 1024, |path| {
                if rewrites == 0 {
                    std::fs::write(path, b"new-longer-bytes").expect("rewrite in hook");
                }
                rewrites += 1;
            });
        match read {
            CoverImageRead::Loaded {
                bytes,
                stamp: Some(stamp),
            } => {
                assert_eq!(bytes, b"new-longer-bytes");
                assert!(
                    stamp.is_fresh(),
                    "stamp must describe the bytes actually returned"
                );
                assert_eq!(stamp.len, bytes.len() as u64);
            }
            _ => panic!("expected loaded bytes with stable stamp after one retry"),
        }
        assert_eq!(
            rewrites, 2,
            "one unstable attempt followed by one stable retry"
        );
    }

    #[test]
    fn stamped_read_never_returns_mismatched_bytes_and_stamp() {
        let dir = TempDir::new("toctou-unstable");
        let file = dir.path.join("cover.jpg");
        std::fs::write(&file, b"v0").expect("initial writes");
        let mut rewrites = 0_usize;
        let read =
            read_contained_image_candidate_with(&dir.path, &file, 16 * 1024 * 1024, |path| {
                std::fs::write(path, format!("v{}", rewrites + 1)).expect("rewrite in hook");
                rewrites += 1;
            });
        match read {
            CoverImageRead::Loaded { stamp: None, .. } => {}
            _ => panic!("continuously changing source must be uncacheable (stamp None)"),
        }
        assert_eq!(rewrites, 2, "at most one retry");
    }

    #[test]
    fn stamped_read_rejects_symlink_candidate() {
        let dir = TempDir::new("toctou-symlink");
        let target = dir.path.join("target.jpg");
        let link = dir.path.join("cover.jpg");
        std::fs::write(&target, b"cover").expect("target writes");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &link).expect("symlink");
            assert!(matches!(
                read_contained_image_candidate(&dir.path, &link, 16 * 1024 * 1024),
                CoverImageRead::OpenFailed(_)
            ));
        }
    }

    #[test]
    fn embedded_skipped_candidate_never_returns_unstable_stamp() {
        let dir = TempDir::new("embedded-unstable-skip");
        let file = dir.path.join("track.mp3");
        std::fs::write(&file, b"v0").expect("initial writes");
        let mut rewrites = 0_usize;
        let read = read_embedded_cover_candidate_with(&dir.path, &file, |path| {
            std::fs::write(path, format!("v{}-longer", rewrites + 1)).expect("rewrite in hook");
            rewrites += 1;
        });
        match read {
            CoverEmbeddedRead::Skipped(None) => {}
            _ => panic!("continuously changing skipped source must return stamp None"),
        }
        assert_eq!(rewrites, 2, "at most one retry");

        // 稳定跳过时仍返回与读取前一致的快照。
        let stable_file = dir.path.join("stable.mp3");
        std::fs::write(&stable_file, b"stable").expect("stable writes");
        match read_embedded_cover_candidate(&dir.path, &stable_file) {
            CoverEmbeddedRead::Skipped(Some(stamp)) => assert!(stamp.is_fresh()),
            _ => panic!("stable skipped source must return its stable stamp"),
        }
    }

    #[test]
    fn skipped_candidate_cap_bypasses_cache_without_evicting() {
        let dir = TempDir::new("skipped-cap");
        let stamps = |count: usize| -> Vec<CoverCandidateStamp> {
            (0..count)
                .map(|index| {
                    CoverCandidateStamp::absent(&dir.path, &dir.path.join(format!("{index}.mp3")))
                })
                .collect()
        };
        let cache = CoverCache::with_limits(100_000, 10_000, 10);
        cache.insert(key("kept", 1), entry_from(b"kept"));
        cache.insert(key("replace", 1), entry_from(b"replace"));

        let too_many = CoverCacheEntry::with_candidates(
            cover_etag(b"cover"),
            "image/jpeg",
            Bytes::from_static(b"cover"),
            None,
            stamps(MAX_CACHED_SKIPPED_CANDIDATES + 1),
        );
        cache.insert(key("too-many", 1), too_many);
        assert!(cache.get(&key("too-many", 1)).is_none());
        assert_eq!(cache.len(), 2, "excess skipped metadata never enters cache");

        // 同键超限插入移除旧条目但不驱逐其它条目。
        let replacing = CoverCacheEntry::with_candidates(
            cover_etag(b"cover"),
            "image/jpeg",
            Bytes::from_static(b"cover"),
            None,
            stamps(MAX_CACHED_SKIPPED_CANDIDATES + 1),
        );
        cache.insert(key("replace", 1), replacing);
        assert!(cache.get(&key("replace", 1)).is_none());
        assert!(cache.get(&key("kept", 1)).is_some());
        assert_eq!(cache.len(), 1);

        // 恰好 64 个跳过候选仍允许缓存。
        let at_cap = CoverCacheEntry::with_candidates(
            cover_etag(b"cover"),
            "image/jpeg",
            Bytes::from_static(b"cover"),
            None,
            stamps(MAX_CACHED_SKIPPED_CANDIDATES),
        );
        cache.insert(key("at-cap", 1), at_cap);
        assert!(cache.get(&key("at-cap", 1)).is_some());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 4 + 5);
    }

    #[test]
    fn entry_without_source_stamp_is_never_fresh() {
        let entry = entry_from(b"cover");
        assert!(!entry.is_source_fresh());
    }

    #[test]
    fn cache_counts_hits_and_misses() {
        let cache = CoverCache::new();
        assert_eq!(cache.hits(), 0);
        assert_eq!(cache.misses(), 0);
        cache.insert(key("a", 1), entry_from(b"cover"));
        assert!(cache.get(&key("a", 1)).is_some());
        assert!(cache.get(&key("missing", 1)).is_none());
        assert_eq!(cache.hits(), 1);
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.len(), 1);
        assert!(!cache.is_empty());
        assert_eq!(cache.total_bytes(), 5);
    }
}
