//! 归一化列（Unicode trim/to_lowercase + Subsonic artist_id）与 0011→0012 升级回填测试。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use omni_storage::{
    Database, LibraryItemType, LibraryRepo, LibraryRootKind, MusicAlbumListKind,
    MusicAlbumListQuery, NewLibraryItem, NewLibraryRoot,
};
use sha2::{Digest as _, Sha256};
use sqlx::Row as _;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-storage-normalization-{}-{label}-{id}",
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

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    output
}

fn expected_artist_id(name: &str) -> String {
    let digest = hex_lower(&Sha256::digest(name.as_bytes()));
    format!("ar-{}", &digest[..16])
}

async fn setup(label: &str) -> (Database, TempDir, LibraryRepo, i64) {
    let dir = TempDir::new(label);
    let database = Database::init(
        &format!("sqlite://{}", dir.path.join("library.sqlite").display()),
        1,
    )
    .await
    .expect("database initializes");
    let library = LibraryRepo::new(database.pool().clone());
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Music".to_owned(),
            kind: LibraryRootKind::Music,
            path: dir.path.join("media").to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root");
    (database, dir, library, root.id)
}

#[tokio::test]
async fn normalized_columns_use_unicode_and_tab_only_album_artist_falls_back() {
    let (database, _dir, library, root_id) = setup("columns").await;
    let mut draft = NewLibraryItem::new(
        root_id,
        LibraryItemType::MusicAlbum,
        "  ÉTÉ  ",
        "/media/ete",
    );
    draft.album_artist = Some("\t".to_owned());
    draft.artist = Some("Real".to_owned());
    draft.genre = Some("  Électro  ".to_owned());
    let item = library.upsert_item(&draft).await.expect("upsert album");

    let row = sqlx::query(
        "SELECT artist_display, artist_id, title_lower, artist_lower, genres_lower \
         FROM library_items WHERE id = ?",
    )
    .bind(item.id)
    .fetch_one(database.pool())
    .await
    .expect("read normalized columns");
    assert_eq!(row.get::<String, _>("artist_display"), "Real");
    assert_eq!(
        row.get::<String, _>("artist_id"),
        expected_artist_id("Real")
    );
    assert_eq!(row.get::<String, _>("title_lower"), "été");
    assert_eq!(row.get::<String, _>("artist_lower"), "real");
    assert_eq!(row.get::<String, _>("genres_lower"), "électro");
}

#[tokio::test]
async fn batch_upsert_writes_the_same_normalized_columns() {
    let (database, _dir, library, root_id) = setup("batch-columns").await;
    let mut first = NewLibraryItem::new(root_id, LibraryItemType::MusicAlbum, "ÉTÉ", "/media/ete");
    first.album_artist = Some("\t".to_owned());
    first.artist = Some("Real".to_owned());
    first.genre = Some("Électro".to_owned());
    let mut second = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        "Été Song",
        "/media/ete/01.flac",
    );
    second.artist = Some("Élise".to_owned());
    second.genre = Some("Électro".to_owned());

    let items = library
        .upsert_items_batch(&[first, second])
        .await
        .expect("batch upsert");
    let row = sqlx::query(
        "SELECT artist_display, artist_id, title_lower, artist_lower, genres_lower \
         FROM library_items WHERE id = ?",
    )
    .bind(items[0].id)
    .fetch_one(database.pool())
    .await
    .expect("album row");
    assert_eq!(row.get::<String, _>("artist_display"), "Real");
    assert_eq!(
        row.get::<String, _>("artist_id"),
        expected_artist_id("Real")
    );
    assert_eq!(row.get::<String, _>("title_lower"), "été");
    assert_eq!(row.get::<String, _>("artist_lower"), "real");
    assert_eq!(row.get::<String, _>("genres_lower"), "électro");

    let row = sqlx::query(
        "SELECT artist_display, artist_id, title_lower, artist_lower, genres_lower \
         FROM library_items WHERE id = ?",
    )
    .bind(items[1].id)
    .fetch_one(database.pool())
    .await
    .expect("audio row");
    assert_eq!(row.get::<String, _>("artist_display"), "Élise");
    assert_eq!(
        row.get::<String, _>("artist_id"),
        expected_artist_id("Élise")
    );
    assert_eq!(row.get::<String, _>("title_lower"), "été song");
    assert_eq!(row.get::<String, _>("artist_lower"), "élise");
    assert_eq!(row.get::<String, _>("genres_lower"), "électro");
}

#[tokio::test]
async fn unicode_search_genre_filter_and_indexed_artist_lookup() {
    let (_database, _dir, library, root_id) = setup("search").await;
    let mut ete = NewLibraryItem::new(root_id, LibraryItemType::MusicAlbum, "ÉTÉ", "/media/ete");
    ete.album_artist = Some("Élise".to_owned());
    ete.artist = Some("Élise".to_owned());
    ete.genre = Some("  Électro  ".to_owned());
    let ete = library.upsert_item(&ete).await.expect("ete album");

    let mut other = NewLibraryItem::new(
        root_id,
        LibraryItemType::MusicAlbum,
        "Winter",
        "/media/winter",
    );
    other.album_artist = Some("Other".to_owned());
    other.artist = Some("Other".to_owned());
    other.genre = Some("Rock".to_owned());
    library.upsert_item(&other).await.expect("other album");

    let mut song = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        "Été Song",
        "/media/ete/01.flac",
    );
    song.parent_id = Some(ete.id);
    song.artist = Some("Élise".to_owned());
    song.genre = Some("Électro".to_owned());
    library.upsert_item(&song).await.expect("song");

    // 100% Unicode case-folding：SQLite 的 LOWER() 只处理 ASCII，无法命中 ÉTÉ。
    let albums = library
        .search_music_albums(&[root_id], "été", 10, 0)
        .await
        .expect("search albums");
    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].album.title, "ÉTÉ");

    let artists = library
        .search_music_artists(&[root_id], "élise", 10, 0)
        .await
        .expect("search artists");
    assert_eq!(artists.len(), 1);
    assert_eq!(artists[0].name, "Élise");

    let songs = library
        .search_music_songs(&[root_id], "été", 10, 0)
        .await
        .expect("search songs");
    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].song.title, "Été Song");

    // byGenre：Rust trim + Unicode lowercase 的 genres_lower 精确匹配。
    let genre_albums = library
        .list_music_album_list(&MusicAlbumListQuery {
            root_ids: &[root_id],
            kind: MusicAlbumListKind::AlphabeticalByName,
            from_year: None,
            to_year: None,
            genre_lowercase: Some("électro"),
            limit: 10,
            offset: 0,
        })
        .await
        .expect("genre filter");
    assert_eq!(genre_albums.len(), 1);
    assert_eq!(genre_albums[0].album.title, "ÉTÉ");

    let by_id = library
        .music_artist_albums_by_id(&[root_id], &expected_artist_id("Élise"))
        .await
        .expect("artist albums by id");
    assert_eq!(by_id.len(), 1);
    assert_eq!(by_id[0].id, ete.id);
}

#[tokio::test]
async fn upgrade_from_0011_backfills_normalized_columns_idempotently() {
    let dir = TempDir::new("upgrade-0011");
    let db_path = dir.path.join("omnipilot.db");
    let legacy_migrations = TempDir::new("upgrade-0011-migrations");
    let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for entry in std::fs::read_dir(&source_dir).expect("read migrations") {
        let entry = entry.expect("migration entry");
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text.ends_with(".sql") && name_text.as_ref() < "0012" {
            std::fs::copy(entry.path(), legacy_migrations.path.join(&name))
                .expect("copy legacy migration");
        }
    }
    let options = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("legacy pool connects");
    sqlx::migrate::Migrator::new(legacy_migrations.path.clone())
        .await
        .expect("legacy migrator loads")
        .run(&pool)
        .await
        .expect("legacy migrations apply");

    sqlx::query(
        "INSERT INTO library_roots (id, name, kind, path, created_at, updated_at) \
         VALUES (7, 'Legacy Music', 'music', '/library/legacy', 100, 100)",
    )
    .execute(&pool)
    .await
    .expect("legacy root");
    sqlx::query(
        "INSERT INTO library_items \
         (id, root_id, parent_id, item_type, title, sort_title, path, created_at, updated_at, \
          artist, album_artist, genre) \
         VALUES (11, 7, NULL, 'MusicAlbum', '  ÉTÉ  ', 'été', '/library/legacy/album', 100, 100, \
                 'Real', '\t', '  Électro  ')",
    )
    .execute(&pool)
    .await
    .expect("legacy album");
    sqlx::query(
        "INSERT INTO library_items \
         (id, root_id, parent_id, item_type, title, sort_title, path, created_at, updated_at, \
          artist, album_artist, genre) \
         VALUES (12, 7, 11, 'Audio', 'Été Song', 'été song', '/library/legacy/album/track.flac', \
                 100, 100, 'Élise', NULL, 'Électro')",
    )
    .execute(&pool)
    .await
    .expect("legacy track");
    pool.close().await;

    let database = Database::init(&format!("sqlite://{}", db_path.display()), 2)
        .await
        .expect("upgrade database initializes");
    let row = sqlx::query(
        "SELECT artist_display, artist_id, title_lower, artist_lower, genres_lower \
         FROM library_items WHERE id = 11",
    )
    .fetch_one(database.pool())
    .await
    .expect("backfilled album");
    assert_eq!(row.get::<String, _>("artist_display"), "Real");
    assert_eq!(
        row.get::<String, _>("artist_id"),
        expected_artist_id("Real")
    );
    assert_eq!(row.get::<String, _>("title_lower"), "été");
    assert_eq!(row.get::<String, _>("artist_lower"), "real");
    assert_eq!(row.get::<String, _>("genres_lower"), "électro");
    let row = sqlx::query(
        "SELECT artist_display, artist_id, title_lower, artist_lower, genres_lower \
         FROM library_items WHERE id = 12",
    )
    .fetch_one(database.pool())
    .await
    .expect("backfilled track");
    assert_eq!(row.get::<String, _>("artist_display"), "Élise");
    assert_eq!(
        row.get::<String, _>("artist_id"),
        expected_artist_id("Élise")
    );
    assert_eq!(row.get::<String, _>("title_lower"), "été song");
    assert_eq!(row.get::<String, _>("artist_lower"), "élise");
    assert_eq!(row.get::<String, _>("genres_lower"), "électro");
    database.close().await;

    // 再次启动：回填必须幂等且无写入（updated_at 保持 100）。
    let restarted = Database::init(&format!("sqlite://{}", db_path.display()), 2)
        .await
        .expect("restart database");
    let updated_at: i64 = sqlx::query_scalar("SELECT updated_at FROM library_items WHERE id = 11")
        .fetch_one(restarted.pool())
        .await
        .expect("updated_at unchanged");
    assert_eq!(updated_at, 100);
    restarted.close().await;
}
