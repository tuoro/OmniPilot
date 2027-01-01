//! Phase 5 引擎集成测试公共夹具：临时 SQLite、本地 mock HTTP 与仓储装配。
#![allow(dead_code, unreachable_pub)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use omni_clients::{HttpClient, MediaScraper, ScraperConfig};
use omni_core::EventBus;
use omni_engine::{
    DirectoryWatcher, DownloadService, SearchEngine, SubscriptionService, TransferService,
};
use omni_storage::{
    CredentialVault, Database, DownloadTaskRepo, DownloaderRepo, MediaServerRepo,
    MetadataCacheRepo, NewUser, NewWatchDirectory, OverwriteMode, PriorityProfileRepo, SiteRepo,
    SiteStatisticRepo, SubscriptionRepo, TransferMode, TransferRecordRepo, User, UserRepo,
    WatchDirectoryRecord, WatchDirectoryRepo,
};
use tokio::net::TcpListener;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

pub struct TempDir {
    pub path: PathBuf,
}

impl TempDir {
    pub fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-engine-p5-{}-{label}-{id}",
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

pub struct Harness {
    pub dir: TempDir,
    pub db: Database,
    pub vault: CredentialVault,
    pub users: UserRepo,
    pub watch: WatchDirectoryRepo,
    pub records: TransferRecordRepo,
    pub servers: MediaServerRepo,
    pub subscriptions: SubscriptionRepo,
    pub priority_profiles: PriorityProfileRepo,
    pub downloaders: DownloaderRepo,
    pub tasks: DownloadTaskRepo,
    pub sites: SiteRepo,
    pub site_stats: SiteStatisticRepo,
    pub metadata_cache: MetadataCacheRepo,
    pub scraper: MediaScraper,
    pub http: HttpClient,
    pub search: SearchEngine,
    pub downloads: DownloadService,
    pub events: EventBus,
    pub transfers: TransferService,
    pub subscription_service: SubscriptionService,
}

impl Harness {
    pub async fn new(label: &str, scraper_config: ScraperConfig) -> Self {
        let dir = TempDir::new(label);
        let db_path = dir.path.join("omnipilot.db");
        let db = Database::init(&format!("sqlite://{}", db_path.display()), 2)
            .await
            .expect("database initializes");
        let vault = CredentialVault::generate().expect("vault generates");
        db.migrate_credentials(&vault)
            .await
            .expect("credentials migrate");
        let pool = db.pool().clone();
        let users = UserRepo::new(pool.clone(), vault.clone());
        let sites = SiteRepo::new(pool.clone(), vault.clone());
        let site_stats = SiteStatisticRepo::new(pool.clone());
        let downloaders = DownloaderRepo::new(pool.clone(), vault.clone());
        let tasks = DownloadTaskRepo::new(pool.clone());
        let metadata_cache = MetadataCacheRepo::new(pool.clone());
        let servers = MediaServerRepo::new(pool.clone(), vault.clone());
        let watch = WatchDirectoryRepo::new(pool.clone());
        let records = TransferRecordRepo::new(pool.clone());
        let subscriptions = SubscriptionRepo::new(pool.clone());
        let priority_profiles = PriorityProfileRepo::new(pool.clone());
        let events = EventBus::default();
        let scraper =
            MediaScraper::new(scraper_config, metadata_cache.clone()).expect("scraper initializes");
        let http = scraper.http_client();
        let search = SearchEngine::new(
            http.clone(),
            sites.clone(),
            site_stats.clone(),
            scraper.clone(),
        );
        let downloads = DownloadService::new(
            http.clone(),
            downloaders.clone(),
            tasks.clone(),
            sites.clone(),
            search.torrent_cache().clone(),
            events.clone(),
        );
        let transfers = TransferService::new(
            watch.clone(),
            records.clone(),
            servers.clone(),
            scraper.clone(),
            http.clone(),
            events.clone(),
        )
        .with_private_artwork_for_tests();
        let subscription_service = SubscriptionService::new(
            subscriptions.clone(),
            users.clone(),
            downloaders.clone(),
            servers.clone(),
            search.clone(),
            downloads.clone(),
            tasks.clone(),
            http.clone(),
            events.clone(),
            priority_profiles.clone(),
        );
        Self {
            dir,
            db,
            vault,
            users,
            watch,
            records,
            servers,
            subscriptions,
            priority_profiles,
            downloaders,
            tasks,
            sites,
            site_stats,
            metadata_cache,
            scraper,
            http,
            search,
            downloads,
            events,
            transfers,
            subscription_service,
        }
    }

    pub fn root(&self) -> PathBuf {
        self.dir.path.clone()
    }

    pub async fn admin(&self) -> User {
        self.users
            .create(&NewUser {
                name: "admin".to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: true,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("admin creates")
    }

    pub async fn user(&self, name: &str) -> User {
        self.users
            .create(&NewUser {
                name: name.to_owned(),
                email: None,
                hashed_password: None,
                is_active: true,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user creates")
    }

    pub async fn inactive_user(&self, name: &str) -> User {
        self.users
            .create(&NewUser {
                name: name.to_owned(),
                email: None,
                hashed_password: None,
                is_active: false,
                is_superuser: false,
                avatar: None,
                is_otp: false,
                otp_secret: None,
            })
            .await
            .expect("user creates")
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add_watch(
        &self,
        name: &str,
        source: &Path,
        target: &Path,
        mode: TransferMode,
        overwrite: OverwriteMode,
        template: Option<&str>,
        scrape_nfo: bool,
        download_artwork: bool,
        auto_refresh: bool,
    ) -> WatchDirectoryRecord {
        self.watch
            .create(&NewWatchDirectory {
                name: name.to_owned(),
                source_dir: source.to_string_lossy().into_owned(),
                target_dir: target.to_string_lossy().into_owned(),
                transfer_mode: mode,
                media_type: None,
                rename_template: template.map(str::to_owned),
                overwrite_mode: overwrite,
                scrape_nfo,
                download_artwork,
                auto_refresh_media_servers: auto_refresh,
                is_active: true,
            })
            .await
            .expect("watch dir creates")
    }

    pub fn watcher(&self, debounce_ms: u64) -> DirectoryWatcher {
        DirectoryWatcher::new(
            self.watch.clone(),
            self.transfers.clone(),
            std::time::Duration::from_millis(debounce_ms),
        )
    }

    pub fn watcher_with_shutdown_timeout(
        &self,
        debounce_ms: u64,
        shutdown_timeout_ms: u64,
    ) -> DirectoryWatcher {
        DirectoryWatcher::new_with_shutdown_timeout(
            self.watch.clone(),
            self.transfers.clone(),
            std::time::Duration::from_millis(debounce_ms),
            std::time::Duration::from_millis(shutdown_timeout_ms),
        )
    }
}

pub async fn spawn_router(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("mock listener binds");
    let addr = listener.local_addr().expect("mock local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}

pub fn magnet(hash: &str, name: &str) -> String {
    format!("magnet:?xt=urn:btih:{hash}&dn={name}")
}
