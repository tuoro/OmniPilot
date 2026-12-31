//! 音乐库门面：统一调度有界文件 I/O（Semaphore(2) + spawn_blocking）与刮削客户端。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use omni_clients::HttpClient;
use omni_storage::MetadataCacheRepo;
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::FILE_IO_CONCURRENCY;
use crate::error::MusicError;
use crate::organize::{OrganizeRequest, OrganizeResult, organize_sync};
use crate::scan::{ScanResult, scan_directory_sync};
use crate::scrape::{
    AudioDbAlbum, AudioDbArtist, MusicBrainzClient, MusicRelease, MusicSearchKind,
    MusicSearchResponse, TheAudioDbClient, validate_music_base_url,
};
use crate::tag::{
    MusicCover, MusicTag, MusicTagPatch, read_cover_sync, read_tags_sync, write_tags_sync,
};

/// 专辑墙会同时请求许多封面，排队读取；超过这个时间才返回 [`MusicError::Busy`]。
const COVER_QUEUE_TIMEOUT: Duration = Duration::from_secs(20);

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
    run_with_permit(permit, work).await
}

async fn run_with_permit<T, F>(permit: OwnedSemaphorePermit, work: F) -> Result<T, MusicError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, MusicError> + Send + 'static,
{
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

/// 同一代际的音乐刮削客户端快照（MusicBrainz + TheAudioDB 成对替换）。
#[derive(Clone)]
pub struct MusicClients {
    musicbrainz: Arc<MusicBrainzClient>,
    theaudiodb: Arc<TheAudioDbClient>,
    /// 有效配置（规范化 base URL + 生效 API Key）的 SHA-256 指纹，不含明文凭据。
    fingerprint: String,
}

impl std::fmt::Debug for MusicClients {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MusicClients")
            .finish_non_exhaustive()
    }
}

impl MusicClients {
    /// 当前快照的有效配置指纹（SHA-256 十六进制，不泄露 API Key）。
    #[must_use]
    pub fn config_fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

fn effective_config_fingerprint(
    musicbrainz_base: &str,
    theaudiodb_base: &str,
    theaudiodb_api_key: Option<&str>,
) -> String {
    let musicbrainz_base = musicbrainz_base.trim().trim_end_matches('/');
    let theaudiodb_base = theaudiodb_base.trim().trim_end_matches('/');
    let effective_key = theaudiodb_api_key
        .filter(|key| !key.trim().is_empty())
        .unwrap_or("2");
    let mut hasher = Sha256::new();
    hasher.update(b"omnipilot:music-clients:v1\0");
    for part in [musicbrainz_base, theaudiodb_base, effective_key] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut output = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// 音乐库服务（克隆共享文件 I/O 信号量、缓存与刮削客户端）。
#[derive(Clone)]
pub struct MusicService {
    file_io: Arc<Semaphore>,
    /// 单把锁持有成对客户端：读写竞争下永远看不到混合代际快照。
    clients: Arc<RwLock<Arc<MusicClients>>>,
    http: HttpClient,
    cache_l2: MetadataCacheRepo,
    allow_private_network: Arc<AtomicBool>,
}

impl MusicService {
    fn build_clients(
        http: HttpClient,
        cache_l2: MetadataCacheRepo,
        musicbrainz_base: String,
        theaudiodb_base: String,
        theaudiodb_api_key: Option<String>,
        allow_private_network: &Arc<AtomicBool>,
    ) -> MusicClients {
        let fingerprint = effective_config_fingerprint(
            &musicbrainz_base,
            &theaudiodb_base,
            theaudiodb_api_key.as_deref(),
        );
        let musicbrainz = MusicBrainzClient::new_with_policy(
            http.clone(),
            musicbrainz_base,
            cache_l2.clone(),
            Arc::clone(allow_private_network),
        );
        let theaudiodb = TheAudioDbClient::new_with_policy(
            http,
            theaudiodb_base,
            theaudiodb_api_key,
            cache_l2,
            Arc::clone(allow_private_network),
        );
        MusicClients {
            musicbrainz: Arc::new(musicbrainz),
            theaudiodb: Arc::new(theaudiodb),
            fingerprint,
        }
    }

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
        let clients = Self::build_clients(
            http.clone(),
            cache_l2.clone(),
            musicbrainz_base,
            theaudiodb_base,
            theaudiodb_api_key,
            &allow_private_network,
        );
        Self {
            file_io: global_file_io(),
            clients: Arc::new(RwLock::new(Arc::new(clients))),
            http,
            cache_l2,
            allow_private_network,
        }
    }

    /// 第一阶段：仅做本地 URL 安全策略校验并预构建候选客户端，不触网。
    ///
    /// 任一 base URL 非法/指向私网时返回错误，当前运行态保持不变。
    pub fn prepare_clients(
        &self,
        musicbrainz_base: String,
        theaudiodb_base: String,
        theaudiodb_api_key: Option<String>,
    ) -> Result<MusicClients, MusicError> {
        let allow = self.allow_private_network.load(Ordering::Relaxed);
        validate_music_base_url(&musicbrainz_base, allow)?;
        validate_music_base_url(&theaudiodb_base, allow)?;
        Ok(Self::build_clients(
            self.http.clone(),
            self.cache_l2.clone(),
            musicbrainz_base,
            theaudiodb_base,
            theaudiodb_api_key,
            &self.allow_private_network,
        ))
    }

    /// 第二阶段：不可失败地原子替换成对客户端（设置热刷新）。
    ///
    /// 候选快照的有效配置与当前运行快照完全一致时直接 no-op，保留现有
    /// MusicBrainz L1 缓存、SingleFlight 与 1 req/s 节流器状态。
    pub fn install_clients(&self, clients: MusicClients) {
        let mut guard = self
            .clients
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.config_fingerprint() == clients.config_fingerprint() {
            return;
        }
        *guard = Arc::new(clients);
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
    /// 先校验两个 base URL；任一项非法时保持旧配置不变并返回错误。成功时经
    /// [`MusicService::install_clients`] 在单把写锁内成对替换客户端。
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
        let clients = Self::build_clients(
            http,
            cache_l2,
            musicbrainz_base,
            theaudiodb_base,
            theaudiodb_api_key,
            &self.allow_private_network,
        );
        self.install_clients(clients);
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

    fn clients_snapshot(&self) -> Arc<MusicClients> {
        Arc::clone(
            &self
                .clients
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// MusicBrainz 客户端快照。
    #[must_use]
    pub fn musicbrainz(&self) -> Arc<MusicBrainzClient> {
        Arc::clone(&self.clients_snapshot().musicbrainz)
    }

    /// TheAudioDB 客户端快照。
    #[must_use]
    pub fn theaudiodb(&self) -> Arc<TheAudioDbClient> {
        Arc::clone(&self.clients_snapshot().theaudiodb)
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

    /// 按需读取内嵌专辑封面（不缓存图片字节）。
    pub async fn read_cover(&self, path: &Path) -> Result<MusicCover, MusicError> {
        let path = path.to_path_buf();
        let queued = Arc::clone(&self.file_io).acquire_owned();
        let permit = tokio::time::timeout(COVER_QUEUE_TIMEOUT, queued)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(MusicError::Busy)?;
        run_with_permit(permit, move || read_cover_sync(&path)).await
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

/// 使用进程级 `Semaphore(2)` 的封面读取快捷入口。
pub async fn read_cover(path: &Path) -> Result<MusicCover, MusicError> {
    let path = path.to_path_buf();
    run_blocking(global_file_io(), move || read_cover_sync(&path)).await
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
