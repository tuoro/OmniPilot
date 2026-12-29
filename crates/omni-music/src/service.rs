//! 音乐库门面：统一调度有界文件 I/O（Semaphore(2) + spawn_blocking）与刮削客户端。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use omni_clients::HttpClient;
use omni_storage::MetadataCacheRepo;
use tokio::sync::Semaphore;

use crate::FILE_IO_CONCURRENCY;
use crate::error::MusicError;
use crate::organize::{OrganizeRequest, OrganizeResult, organize_sync};
use crate::scan::{ScanResult, scan_directory_sync};
use crate::scrape::{
    AudioDbAlbum, AudioDbArtist, MusicBrainzClient, MusicRelease, MusicSearchKind,
    MusicSearchResponse, TheAudioDbClient, validate_music_base_url,
};
use crate::tag::{MusicTag, MusicTagPatch, read_tags_sync, write_tags_sync};

fn global_file_io() -> Arc<Semaphore> {
    static GLOBAL: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(Semaphore::new(FILE_IO_CONCURRENCY))))
}

async fn run_blocking<T, F>(semaphore: Arc<Semaphore>, work: F) -> Result<T, MusicError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, MusicError> + Send + 'static,
{
    let permit = semaphore
        .try_acquire_owned()
        .map_err(|_| MusicError::Busy)?;
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(MusicError::Io(format!("blocking task failed: {error}"))),
    }
}

/// 音乐库服务（克隆共享文件 I/O 信号量、缓存与刮削客户端）。
#[derive(Clone)]
pub struct MusicService {
    file_io: Arc<Semaphore>,
    musicbrainz: Arc<RwLock<Arc<MusicBrainzClient>>>,
    theaudiodb: Arc<RwLock<Arc<TheAudioDbClient>>>,
    allow_private_network: Arc<AtomicBool>,
}

impl MusicService {
    /// 创建服务。
    ///
    /// - `musicbrainz_base` 默认 `https://musicbrainz.org/ws/2`
    /// - `theaudiodb_base` 默认 `https://www.theaudiodb.com/api/v1/json`
    /// - `theaudiodb_api_key` 为空时回退免费 Key `"2"`
    #[must_use]
    pub fn new(
        http: HttpClient,
        musicbrainz_base: String,
        theaudiodb_base: String,
        theaudiodb_api_key: Option<String>,
        cache_l2: MetadataCacheRepo,
    ) -> Self {
        let allow_private_network = Arc::new(AtomicBool::new(false));
        let musicbrainz = MusicBrainzClient::new_with_policy(
            http.clone(),
            musicbrainz_base,
            cache_l2.clone(),
            Arc::clone(&allow_private_network),
        );
        let theaudiodb = TheAudioDbClient::new_with_policy(
            http,
            theaudiodb_base,
            theaudiodb_api_key,
            cache_l2,
            Arc::clone(&allow_private_network),
        );
        Self {
            file_io: global_file_io(),
            musicbrainz: Arc::new(RwLock::new(Arc::new(musicbrainz))),
            theaudiodb: Arc::new(RwLock::new(Arc::new(theaudiodb))),
            allow_private_network,
        }
    }

    /// 仅测试夹具使用：允许刮削 base URL 指向本地环回 mock（共享克隆立即生效）。
    #[doc(hidden)]
    #[must_use]
    pub fn with_allow_private_network_for_tests(self, allow: bool) -> Self {
        self.set_allow_private_network_for_tests(allow);
        self
    }

    /// 仅测试夹具使用：动态切换私网放行开关。
    #[doc(hidden)]
    pub fn set_allow_private_network_for_tests(&self, allow: bool) {
        self.allow_private_network.store(allow, Ordering::Relaxed);
    }

    /// 当前是否放行私网（生产恒为 `false`）。
    #[must_use]
    pub fn allow_private_network(&self) -> bool {
        self.allow_private_network.load(Ordering::Relaxed)
    }

    /// 原子替换 MusicBrainz/TheAudioDB 客户端（设置热刷新）。
    ///
    /// 先校验两个 base URL；任一项非法时保持旧配置不变并返回错误。
    pub fn reconfigure(
        &self,
        http: HttpClient,
        musicbrainz_base: String,
        theaudiodb_base: String,
        theaudiodb_api_key: Option<String>,
        cache_l2: MetadataCacheRepo,
    ) -> Result<(), MusicError> {
        let allow = self.allow_private_network.load(Ordering::Relaxed);
        validate_music_base_url(&musicbrainz_base, allow)?;
        validate_music_base_url(&theaudiodb_base, allow)?;
        let musicbrainz = MusicBrainzClient::new_with_policy(
            http.clone(),
            musicbrainz_base,
            cache_l2.clone(),
            Arc::clone(&self.allow_private_network),
        );
        let theaudiodb = TheAudioDbClient::new_with_policy(
            http,
            theaudiodb_base,
            theaudiodb_api_key,
            cache_l2,
            Arc::clone(&self.allow_private_network),
        );
        *self
            .musicbrainz
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(musicbrainz);
        *self
            .theaudiodb
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(theaudiodb);
        Ok(())
    }

    /// 使用独立文件 I/O 信号量构造服务（仅测试隔离并发使用）。
    #[doc(hidden)]
    #[must_use]
    pub fn with_file_io_semaphore_for_tests(mut self, semaphore: Arc<Semaphore>) -> Self {
        self.file_io = semaphore;
        self
    }

    /// 使用默认官方端点构造服务（测试可通过 env 覆盖 base URL）。
    #[must_use]
    pub fn with_defaults(http: HttpClient, cache_l2: MetadataCacheRepo) -> Self {
        let musicbrainz_base = std::env::var("OMNIPILOT_MUSICBRAINZ_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "https://musicbrainz.org/ws/2".to_owned());
        let theaudiodb_base = std::env::var("OMNIPILOT_THEAUDIODB_BASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "https://www.theaudiodb.com/api/v1/json".to_owned());
        let theaudiodb_api_key = std::env::var("OMNIPILOT_THEAUDIODB_API_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty());
        Self::new(
            http,
            musicbrainz_base,
            theaudiodb_base,
            theaudiodb_api_key,
            cache_l2,
        )
    }

    /// 返回文件 I/O 信号量（仅测试用于验证满载 429 行为）。
    #[doc(hidden)]
    #[must_use]
    pub fn file_io_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.file_io)
    }

    /// MusicBrainz 客户端快照。
    #[must_use]
    pub fn musicbrainz(&self) -> Arc<MusicBrainzClient> {
        Arc::clone(
            &self
                .musicbrainz
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// TheAudioDB 客户端快照。
    #[must_use]
    pub fn theaudiodb(&self) -> Arc<TheAudioDbClient> {
        Arc::clone(
            &self
                .theaudiodb
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// 扫描目录（单次最多 2000 个音频文件）。
    pub async fn scan(&self, root: &Path, max_files: usize) -> Result<ScanResult, MusicError> {
        let root = root.to_path_buf();
        run_blocking(Arc::clone(&self.file_io), move || {
            scan_directory_sync(&root, max_files)
        })
        .await
    }

    /// 读取标签。
    pub async fn read_tags(&self, path: &Path) -> Result<MusicTag, MusicError> {
        let path = path.to_path_buf();
        run_blocking(Arc::clone(&self.file_io), move || read_tags_sync(&path)).await
    }

    /// 安全写回标签。
    pub async fn write_tags(
        &self,
        path: &Path,
        patch: &MusicTagPatch,
    ) -> Result<MusicTag, MusicError> {
        let path = path.to_path_buf();
        let patch = patch.clone();
        run_blocking(Arc::clone(&self.file_io), move || {
            write_tags_sync(&path, &patch)
        })
        .await
    }

    /// 整理音频文件。
    pub async fn organize(&self, request: &OrganizeRequest) -> Result<OrganizeResult, MusicError> {
        let request = request.clone();
        run_blocking(Arc::clone(&self.file_io), move || organize_sync(&request)).await
    }

    /// MusicBrainz 搜索。
    pub async fn search_musicbrainz(
        &self,
        query: &str,
        kind: MusicSearchKind,
        limit: u32,
    ) -> Result<MusicSearchResponse, MusicError> {
        self.musicbrainz().search(query, kind, limit).await
    }

    /// MusicBrainz 发行版详情。
    pub async fn musicbrainz_release(&self, mbid: &str) -> Result<MusicRelease, MusicError> {
        self.musicbrainz().release(mbid).await
    }

    /// TheAudioDB 艺术家搜索。
    pub async fn search_audiodb_artist(
        &self,
        query: &str,
    ) -> Result<Vec<AudioDbArtist>, MusicError> {
        self.theaudiodb().search_artist(query).await
    }

    /// TheAudioDB 专辑搜索。
    pub async fn search_audiodb_album(&self, query: &str) -> Result<Vec<AudioDbAlbum>, MusicError> {
        self.theaudiodb().search_album(query).await
    }
}

/// 使用进程级 `Semaphore(2)` 的扫描快捷入口。
pub async fn scan_directory(root: &Path, max_files: usize) -> Result<ScanResult, MusicError> {
    let root = root.to_path_buf();
    run_blocking(global_file_io(), move || {
        scan_directory_sync(&root, max_files)
    })
    .await
}

/// 使用进程级 `Semaphore(2)` 的标签读取快捷入口。
pub async fn read_tags(path: &Path) -> Result<MusicTag, MusicError> {
    let path = path.to_path_buf();
    run_blocking(global_file_io(), move || read_tags_sync(&path)).await
}

/// 使用进程级 `Semaphore(2)` 的标签写回快捷入口。
pub async fn write_tags(path: &Path, patch: &MusicTagPatch) -> Result<MusicTag, MusicError> {
    let path = path.to_path_buf();
    let patch = patch.clone();
    run_blocking(global_file_io(), move || write_tags_sync(&path, &patch)).await
}

/// 使用进程级 `Semaphore(2)` 的整理快捷入口。
pub async fn organize(request: &OrganizeRequest) -> Result<OrganizeResult, MusicError> {
    let request = request.clone();
    run_blocking(global_file_io(), move || organize_sync(&request)).await
}
