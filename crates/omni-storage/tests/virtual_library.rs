//! 虚拟媒体库生命周期（0013）存储层测试：
//! - `mixed` 根目录 CRUD 与 `root_dev`；
//! - `library_subtitles` CRUD、默认字幕互斥与条目级联删除；
//! - `(root_id, source_dev, source_ino)` 查找与同盘挪动路径更新；
//! - `metadata_locked` 写入口与扫描 upsert 保护。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use omni_storage::{
    Database, LibraryIdentityUpdate, LibraryItemType, LibraryRepo, LibraryRootKind,
    LibrarySubtitlePatch, LibrarySubtitleRepo, NewLibraryItem, NewLibraryRoot, NewLibrarySubtitle,
    StorageError, virtual_season_path, virtual_series_path,
};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-storage-virtual-{}-{label}-{id}",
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

async fn setup(label: &str) -> (Database, TempDir, LibraryRepo) {
    let dir = TempDir::new(label);
    let database = Database::init(
        &format!("sqlite://{}", dir.path.join("virtual.sqlite").display()),
        1,
    )
    .await
    .expect("database initializes");
    let library = LibraryRepo::new(database.pool().clone());
    (database, dir, library)
}

#[tokio::test]
async fn mixed_root_crud_root_dev_and_virtual_paths() {
    let (_database, dir, library) = setup("mixed-root").await;
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Mixed".to_owned(),
            kind: LibraryRootKind::Mixed,
            path: dir.path.join("mixed").to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("mixed root creates");
    assert_eq!(root.kind, LibraryRootKind::Mixed);
    assert_eq!(root.kind.as_str(), "mixed");
    assert_eq!(
        LibraryRootKind::parse("mixed"),
        Some(LibraryRootKind::Mixed)
    );
    assert!(root.root_dev.is_none());
    let json = serde_json::to_value(&root).expect("root serializes");
    assert_eq!(json["kind"], "mixed");

    assert!(
        library
            .set_root_dev(root.id, Some(42))
            .await
            .expect("set dev")
    );
    let reloaded = library
        .get_root(root.id)
        .await
        .expect("get root")
        .expect("root exists");
    assert_eq!(reloaded.root_dev, Some(42));
    let roots = library.list_roots().await.expect("list roots");
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].kind, LibraryRootKind::Mixed);

    assert_eq!(virtual_series_path("1396"), "virtual://series/tmdb/1396");
    assert_eq!(
        virtual_season_path("1396", 2),
        "virtual://season/tmdb/1396/2"
    );
}

#[tokio::test]
async fn library_subtitles_crud_default_exclusivity_and_cascade() {
    let (database, _dir, library) = setup("subtitles").await;
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Movies".to_owned(),
            kind: LibraryRootKind::Movies,
            path: "/library/movies".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root creates");
    let item = library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Movie",
            "/library/movies/movie.mkv",
        ))
        .await
        .expect("item creates");

    let repo = LibrarySubtitleRepo::new(database.pool().clone());
    assert!(repo.list_subtitles(item.id).await.expect("list").is_empty());

    let first = repo
        .create_subtitle(&NewLibrarySubtitle {
            item_id: item.id,
            stored_name: "first.srt".to_owned(),
            format: "srt".to_owned(),
            language: Some("zh".to_owned()),
            title: Some("简体".to_owned()),
            is_default: true,
            is_forced: false,
            file_size: 100,
        })
        .await
        .expect("first subtitle creates");
    assert!(first.is_default);
    assert_eq!(first.file_size, 100);

    let second = repo
        .create_subtitle(&NewLibrarySubtitle {
            item_id: item.id,
            stored_name: "second.ass".to_owned(),
            format: "ass".to_owned(),
            language: Some("en".to_owned()),
            title: None,
            is_default: true,
            is_forced: true,
            file_size: 200,
        })
        .await
        .expect("second subtitle creates");
    assert!(second.is_default);
    let list = repo.list_subtitles(item.id).await.expect("list after");
    assert_eq!(list.len(), 2);
    let first_after = repo
        .get_subtitle(first.id)
        .await
        .expect("get")
        .expect("exists");
    assert!(
        !first_after.is_default,
        "default must be exclusive per item"
    );

    let updated = repo
        .update_subtitle(
            first.id,
            &LibrarySubtitlePatch {
                language: Some(Some("ja".to_owned())),
                title: Some(None),
                is_default: Some(true),
                is_forced: Some(true),
            },
        )
        .await
        .expect("update")
        .expect("exists");
    assert_eq!(updated.language.as_deref(), Some("ja"));
    assert!(updated.title.is_none());
    assert!(updated.is_default);
    assert!(updated.is_forced);
    let second_after = repo
        .get_subtitle(second.id)
        .await
        .expect("get")
        .expect("exists");
    assert!(!second_after.is_default);

    let deleted = repo
        .delete_subtitle(second.id)
        .await
        .expect("delete")
        .expect("deleted row returned");
    assert_eq!(deleted.stored_name, "second.ass");
    assert!(repo.get_subtitle(second.id).await.expect("get").is_none());
    assert!(
        repo.delete_subtitle(second.id)
            .await
            .expect("delete again")
            .is_none()
    );

    // 条目级联删除字幕记录。
    library.delete_item(item.id).await.expect("delete item");
    assert!(repo.list_subtitles(item.id).await.expect("list").is_empty());
}

#[tokio::test]
async fn inode_lookup_path_inheritance_and_metadata_lock() {
    let (database, _dir, library) = setup("inode").await;
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Movies".to_owned(),
            kind: LibraryRootKind::Movies,
            path: "/library/movies".to_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root creates");
    let mut draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::Movie,
        "Old Name",
        "/library/movies/old.mkv",
    );
    draft.source_dev = Some(7);
    draft.source_ino = Some(99);
    let item = library.upsert_item(&draft).await.expect("item creates");
    assert_eq!(item.source_dev, Some(7));
    assert_eq!(item.source_ino, Some(99));
    assert!(!item.metadata_locked);

    let found = library
        .find_item_by_inode(root.id, 7, 99)
        .await
        .expect("find")
        .expect("found");
    assert_eq!(found.id, item.id);
    assert!(
        library
            .find_item_by_inode(root.id, 7, 100)
            .await
            .expect("find miss")
            .is_none()
    );

    // 锁定元数据后，普通扫描 upsert 不得覆盖元数据列，也不得降锁。
    let locked = library
        .update_identity_locked(
            item.id,
            &LibraryIdentityUpdate {
                parent_id: None,
                item_type: LibraryItemType::Movie,
                title: "锁定标题".to_owned(),
                sort_title: "锁定标题".to_owned(),
                original_title: Some("Original".to_owned()),
                overview: Some("锁定简介".to_owned()),
                year: Some(2020),
                premiere_date: Some("2020-01-01".to_owned()),
                season_number: None,
                episode_number: None,
                tmdb_id: Some("550".to_owned()),
                imdb_id: Some("tt0137523".to_owned()),
                poster_path: Some("/managed/artwork/1/poster.jpg".to_owned()),
                backdrop_path: Some("/managed/artwork/1/fanart.jpg".to_owned()),
                poster_url: None,
                backdrop_url: None,
                metadata_locked: true,
            },
        )
        .await
        .expect("lock update")
        .expect("exists");
    assert!(locked.metadata_locked);
    assert_eq!(locked.title, "锁定标题");

    let mut scanner_draft = NewLibraryItem::new(
        root.id,
        LibraryItemType::Movie,
        "Scanner Title",
        "/library/movies/old.mkv",
    );
    scanner_draft.overview = Some("scanner overview".to_owned());
    scanner_draft.poster_path = None;
    let after_scan = library
        .upsert_item(&scanner_draft)
        .await
        .expect("scanner upsert");
    assert_eq!(after_scan.id, item.id);
    assert!(after_scan.metadata_locked);
    assert_eq!(after_scan.title, "锁定标题");
    assert_eq!(after_scan.overview.as_deref(), Some("锁定简介"));
    assert_eq!(after_scan.tmdb_id.as_deref(), Some("550"));
    assert_eq!(
        after_scan.poster_path.as_deref(),
        Some("/managed/artwork/1/poster.jpg")
    );

    // 同盘挪动：原地更新 path，保留 ID 与锁定标记。
    let moved = library
        .update_item_path_for_inode(root.id, 7, 99, "/library/movies/new.mkv")
        .await
        .expect("move")
        .expect("exists");
    assert_eq!(moved.id, item.id);
    assert_eq!(moved.path, "/library/movies/new.mkv");
    assert!(moved.metadata_locked);
    assert_eq!(moved.title, "锁定标题");
    assert!(
        library
            .find_item_by_path(root.id, "/library/movies/old.mkv")
            .await
            .expect("old path lookup")
            .is_none()
    );
    let found_new = library
        .find_item_by_path(root.id, "/library/movies/new.mkv")
        .await
        .expect("new path lookup")
        .expect("exists");
    assert_eq!(found_new.id, item.id);

    // 新路径已被占用时返回冲突，绝不覆盖。
    library
        .upsert_item(&NewLibraryItem::new(
            root.id,
            LibraryItemType::Movie,
            "Occupied",
            "/library/movies/occupied.mkv",
        ))
        .await
        .expect("occupied item");
    let conflict = library
        .update_item_path_for_inode(root.id, 7, 99, "/library/movies/occupied.mkv")
        .await;
    assert!(matches!(conflict, Err(StorageError::Conflict(_))));

    // 解除锁定：update_identity_locked 是唯一允许降锁的入口。
    let mut unlock = LibraryIdentityUpdate {
        parent_id: None,
        item_type: LibraryItemType::Movie,
        title: "解锁标题".to_owned(),
        sort_title: "解锁标题".to_owned(),
        original_title: None,
        overview: None,
        year: None,
        premiere_date: None,
        season_number: None,
        episode_number: None,
        tmdb_id: None,
        imdb_id: None,
        poster_path: None,
        backdrop_path: None,
        poster_url: None,
        backdrop_url: None,
        metadata_locked: false,
    };
    let unlocked = library
        .update_identity_locked(item.id, &unlock)
        .await
        .expect("unlock")
        .expect("exists");
    assert!(!unlocked.metadata_locked);
    unlock.metadata_locked = true;
    let _ = unlock;
    let _ = database;
}
