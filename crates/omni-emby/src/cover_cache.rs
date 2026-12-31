//! 有界的封面字节 + 强 ETag 内存 LRU 缓存。
//!
//! 缓存键只由数据库元数据派生（条目 `updated_at`、变体、路径/子条目指纹），不做任何
//! 磁盘 stat；真正的磁盘新鲜度由 [`CoverSourceStamp`] 在缓存命中后复核（经根目录
//! containment 的拒绝 symlink 打开 + 长度 + mtime）。元数据变更走新的缓存键，文件内容
//! 被替换时命中路径识别为过期并重新读取。缓存本身不访问磁盘，也不持有文件读取许可：
//! 调用方负责在读取/复核期间持有 `file_read_semaphore` 许可，并在 304 路径上完全不
//! 获取许可。

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use axum::body::{Body, Bytes};
use sha2::{Digest as _, Sha256};
use tokio::sync::OwnedSemaphorePermit;

use crate::stream::STREAM_BUFFER_BYTES;

/// 封面缓存总字节上限（16 MiB）。
pub const COVER_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// 单条封面缓存条目字节上限（2 MiB）；超限条目直接绕过缓存且不驱逐其它条目。
pub const COVER_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
/// 封面缓存条目数上限。
pub const COVER_CACHE_MAX_ENTRIES: usize = 512;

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
    /// 在安全读取之后捕获来源文件元数据。
    ///
    /// 使用 `symlink_metadata`（不跟随符号链接），非普通文件或无法 stat 时返回 `None`。
    #[must_use]
    pub fn capture(root: &Path, path: &Path) -> Option<Self> {
        let stat_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
        let metadata = std::fs::symlink_metadata(&stat_path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            root: root.to_string_lossy().into_owned(),
            path: stat_path.to_string_lossy().into_owned(),
            len: metadata.len(),
            modified_ns: modified_ns(&metadata)?,
        })
    }

    /// 复核来源文件：通过根目录 containment 的拒绝 symlink 打开、仍为普通文件且
    /// 长度与 mtime 均未变化。任何错误都返回 `false`（fail-closed，调用方重新读取）。
    #[must_use]
    pub fn is_fresh(&self) -> bool {
        let Ok(file) = crate::open_contained_handle(Path::new(&self.root), Path::new(&self.path))
        else {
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
    /// 来源文件快照；`None` 时缓存命中总视为过期（重新读取）。
    pub source: Option<CoverSourceStamp>,
}

impl CoverCacheEntry {
    /// 构造缓存条目。
    #[must_use]
    pub fn new(
        etag: String,
        mime: &'static str,
        bytes: Bytes,
        source: Option<CoverSourceStamp>,
    ) -> Self {
        Self {
            etag,
            mime,
            bytes,
            source,
        }
    }

    /// 来源是否仍新鲜；无来源快照时返回 `false`（调用方随后重新读取）。
    #[must_use]
    pub fn is_source_fresh(&self) -> bool {
        self.source.as_ref().is_some_and(CoverSourceStamp::is_fresh)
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

    /// 插入条目：超限条目绕过缓存并移除同键旧条目（不驱逐其它条目）；否则先移除同键
    /// 旧条目（避免重复计费），再按 LRU 驱逐直到总字节数与条目数都满足上限。
    pub fn insert(&self, key: CoverCacheKey, entry: CoverCacheEntry) {
        let bytes = entry.bytes.len();
        let mut inner = self.lock();
        inner.remove(&key);
        // 单条超限、总上限装不下或条目数上限为 0：绕过缓存（不驱逐其它条目）。
        if bytes > self.max_entry_bytes || bytes > self.max_bytes || self.max_entries == 0 {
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
