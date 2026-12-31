//! 媒体协议性能优化的存储层测试：
//! - 0012 复合索引的 `EXPLAIN QUERY PLAN`（无 `USE TEMP B-TREE FOR ORDER BY`）；
//! - `upsert_items_batch` 的 250/事务分块、输入顺序、幂等性与 `markers_locked` 保护。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use omni_storage::{
    Database, LIBRARY_UPSERT_BATCH_SIZE, LibraryItemType, LibraryRepo, LibraryRootKind, Markers,
    NewLibraryItem, NewLibraryRoot,
};
use sqlx::Row as _;

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "omnipilot-storage-perf-{}-{label}-{id}",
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

async fn setup(label: &str, kind: LibraryRootKind) -> (Database, TempDir, LibraryRepo, i64) {
    let dir = TempDir::new(label);
    let database = Database::init(
        &format!("sqlite://{}", dir.path.join("perf.sqlite").display()),
        1,
    )
    .await
    .expect("database initializes");
    let library = LibraryRepo::new(database.pool().clone());
    let root = library
        .create_root(&NewLibraryRoot {
            name: "Perf".to_owned(),
            kind,
            path: dir.path.join("media").to_string_lossy().into_owned(),
            strm_enabled: false,
            strm_allowed_hosts: Vec::new(),
            enabled: true,
        })
        .await
        .expect("root");
    (database, dir, library, root.id)
}

async fn explain(database: &Database, sql: &str, binds: &[i64]) -> Vec<String> {
    let statement = format!("EXPLAIN QUERY PLAN {sql}");
    let mut query = sqlx::query(&statement);
    for bind in binds {
        query = query.bind(*bind);
    }
    query
        .fetch_all(database.pool())
        .await
        .expect("explain query plan")
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect()
}

#[tokio::test]
async fn explain_query_plan_uses_composite_indexes_without_temp_btree_sort() {
    let (database, _dir, library, root_id) = setup("explain", LibraryRootKind::Movies).await;
    let mut drafts = Vec::new();
    for index in 0..40_i64 {
        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Movie,
            format!("Movie {index:03}"),
            format!("/media/movie-{index:03}.mkv"),
        );
        draft.file_size = Some(index);
        draft.file_mtime = Some(1_700_000_000 + index);
        drafts.push(draft);
    }
    library
        .upsert_items_batch(&drafts)
        .await
        .expect("seed items");

    let updated = explain(
        &database,
        "SELECT id FROM library_items WHERE root_id = ? AND item_type = ? \
         ORDER BY updated_at DESC, id ASC",
        &[root_id, 1],
    )
    .await;
    let updated_plan = updated.join(" | ");
    assert!(
        updated_plan.contains("ix_library_items_root_type_updated"),
        "updated plan must use composite index: {updated_plan}"
    );
    assert!(
        !updated_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
        "updated plan must not sort in a temp B-tree: {updated_plan}"
    );

    // 与 `LibraryRepo::list_items` / `LibrarySort::SortName` 生成的 SQL 完全一致：
    // `ORDER BY sort_title COLLATE NOCASE ASC, id ASC`。
    let sorted = explain(
        &database,
        "SELECT id FROM library_items WHERE root_id = ? AND item_type = ? \
         ORDER BY sort_title COLLATE NOCASE ASC, id ASC",
        &[root_id, 1],
    )
    .await;
    let sorted_plan = sorted.join(" | ");
    assert!(
        sorted_plan.contains("ix_library_items_root_type_sort"),
        "sort plan must use COLLATE NOCASE composite index: {sorted_plan}"
    );
    assert!(
        !sorted_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
        "sort plan must not sort in a temp B-tree: {sorted_plan}"
    );

    // artist_id 等值过滤 + 同序排序必须命中新的 artist_id 复合索引且无临时排序。
    let artist_id_plan: Vec<String> = sqlx::query(
        "EXPLAIN QUERY PLAN SELECT id FROM library_items \
         WHERE root_id = ? AND item_type = ? AND artist_id = ? \
         ORDER BY sort_title COLLATE NOCASE ASC, id ASC",
    )
    .bind(root_id)
    .bind(3_i64)
    .bind("ar-0123456789abcdef")
    .fetch_all(database.pool())
    .await
    .expect("explain artist_id query plan")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect();
    let artist_id_plan = artist_id_plan.join(" | ");
    assert!(
        artist_id_plan.contains("ix_library_items_root_type_artist_id"),
        "artist_id plan must use composite artist_id index: {artist_id_plan}"
    );
    assert!(
        !artist_id_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
        "artist_id plan must not sort in a temp B-tree: {artist_id_plan}"
    );

    let artist_display_plan: Vec<String> = sqlx::query(
        "EXPLAIN QUERY PLAN SELECT id FROM library_items \
         WHERE root_id = ? AND item_type = ? AND artist_display = ?",
    )
    .bind(root_id)
    .bind(3_i64)
    .bind("Artist")
    .fetch_all(database.pool())
    .await
    .expect("explain artist_display query plan")
    .iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect();
    let artist_display_plan = artist_display_plan.join(" | ");
    assert!(
        artist_display_plan.contains("ix_library_items_root_type_artist_display"),
        "artist_display plan must use composite display index: {artist_display_plan}"
    );

    let ordered = explain(
        &database,
        "SELECT id FROM library_items WHERE parent_id = ? AND item_type = ? \
         ORDER BY season_number ASC, episode_number ASC, id ASC",
        &[1, 2],
    )
    .await;
    let ordered_plan = ordered.join(" | ");
    assert!(
        ordered_plan.contains("ix_library_items_parent_type_order"),
        "child order plan must use composite index: {ordered_plan}"
    );
    assert!(
        !ordered_plan.contains("USE TEMP B-TREE FOR ORDER BY"),
        "child order plan must not sort in a temp B-tree: {ordered_plan}"
    );

    let artist = explain(
        &database,
        "SELECT album_artist, artist FROM library_items WHERE root_id = ? AND item_type = ? \
         GROUP BY album_artist, artist",
        &[root_id, 3],
    )
    .await;
    let artist_plan = artist.join(" | ");
    assert!(
        artist_plan.contains("ix_library_items_root_type_artist"),
        "artist aggregation plan must use composite index: {artist_plan}"
    );
}

#[tokio::test]
async fn batch_upsert_600_items_spans_chunks_preserves_order_and_is_idempotent() {
    assert_eq!(LIBRARY_UPSERT_BATCH_SIZE, 250);
    let (_database, _dir, library, root_id) = setup("batch-600", LibraryRootKind::Movies).await;
    let mut drafts = Vec::with_capacity(600);
    for index in 0..600_i64 {
        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Movie,
            format!("Movie {index:03}"),
            format!("/media/movie-{index:03}.mkv"),
        );
        draft.file_size = Some(index * 3 + 1);
        draft.file_mtime = Some(1_700_000_000 + index);
        draft.year = Some(2000 + index % 25);
        drafts.push(draft);
    }

    let first = library
        .upsert_items_batch(&drafts)
        .await
        .expect("batch upsert 600");
    assert_eq!(first.len(), 600);
    for (draft, item) in drafts.iter().zip(&first) {
        assert_eq!(item.path, draft.path);
        assert_eq!(item.title, draft.title);
        assert_eq!(item.root_id, root_id);
        assert_eq!(item.item_type, LibraryItemType::Movie);
        assert_eq!(item.file_size, draft.file_size);
    }
    assert!(
        first.windows(2).all(|pair| pair[0].id < pair[1].id),
        "ids must follow input order across chunks"
    );
    let count = library
        .count_items(&omni_storage::LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            ..omni_storage::LibraryItemFilter::default()
        })
        .await
        .expect("count");
    assert_eq!(count, 600);

    // 相同草稿重扫：完全幂等（同一 ID、同一 updated_at、零新增）。
    let second = library
        .upsert_items_batch(&drafts)
        .await
        .expect("idempotent rescan");
    assert_eq!(
        second, first,
        "rescan with unchanged drafts must be a no-op"
    );

    // 跨分块边界修改若干条目：只推进被修改条目的 updated_at。
    let mut changed_indices = vec![0_usize, 1, 249, 250, 499, 500, 599];
    for index in &changed_indices {
        drafts[*index].title = format!("Renamed {index:03}");
        drafts[*index].sort_title = drafts[*index].title.trim().to_lowercase();
    }
    let third = library
        .upsert_items_batch(&drafts)
        .await
        .expect("update across chunks");
    assert_eq!(third.len(), 600);
    for (index, (old, new)) in first.iter().zip(&third).enumerate() {
        assert_eq!(old.id, new.id, "ids stable at {index}");
        if changed_indices.contains(&index) {
            assert_eq!(new.title, drafts[index].title);
            assert!(
                new.updated_at > old.updated_at,
                "changed item {index} must bump updated_at"
            );
        } else {
            assert_eq!(old, new, "unchanged item {index} must be untouched");
        }
    }
    changed_indices.clear();
    let count = library
        .count_items(&omni_storage::LibraryItemFilter {
            root_ids: Some(vec![root_id]),
            ..omni_storage::LibraryItemFilter::default()
        })
        .await
        .expect("count after update");
    assert_eq!(count, 600, "updates must not create duplicate rows");

    assert!(
        library
            .upsert_items_batch(&[])
            .await
            .expect("empty batch")
            .is_empty()
    );
}

#[tokio::test]
async fn batch_upsert_preserves_parent_links_and_locked_markers() {
    let (_database, _dir, library, root_id) = setup("batch-markers", LibraryRootKind::Music).await;
    let album = library
        .upsert_item(&NewLibraryItem::new(
            root_id,
            LibraryItemType::MusicAlbum,
            "Album",
            "/media/album",
        ))
        .await
        .expect("album parent");
    let mut drafts = Vec::new();
    for index in 0..260_i64 {
        let mut draft = NewLibraryItem::new(
            root_id,
            LibraryItemType::Audio,
            format!("Track {index:03}"),
            format!("/media/album/{index:03}.flac"),
        );
        draft.parent_id = Some(album.id);
        draft.episode_number = Some(index + 1);
        draft.duration_ticks = Some((index + 1) * 10_000_000);
        drafts.push(draft);
    }
    let items = library
        .upsert_items_batch(&drafts)
        .await
        .expect("batch children");
    assert_eq!(items.len(), 260);
    assert!(items.iter().all(|item| item.parent_id == Some(album.id)));

    let markers = Markers {
        intro_start_ms: Some(1_000),
        intro_end_ms: Some(5_000),
        credits_start_ms: Some(9_000),
    };
    let locked = library
        .update_markers(items[0].id, &markers)
        .await
        .expect("lock markers")
        .expect("updated");
    assert!(locked.markers_locked);
    assert_eq!(locked.markers, markers);

    // 扫描器草稿试图覆盖已锁定标记：必须保留管理员标记，但其它字段正常更新。
    let mut rewrite = drafts.clone();
    rewrite[0].markers = Markers::default();
    rewrite[0].title = "Track 000 renamed".to_owned();
    rewrite[0].sort_title = "track 000 renamed".to_owned();
    let rewritten = library
        .upsert_items_batch(&rewrite)
        .await
        .expect("batch rewrite");
    assert_eq!(rewritten[0].title, "Track 000 renamed");
    assert_eq!(rewritten[0].markers, markers, "locked markers preserved");
    assert!(rewritten[0].markers_locked);
    for (old, new) in items.iter().zip(&rewritten).skip(1) {
        assert_eq!(old, new, "untouched children stay identical");
    }
}

#[tokio::test]
async fn first_music_songs_for_albums_selects_deterministic_first_track_and_chunks_ids() {
    let (_database, _dir, library, root_id) = setup("first-songs", LibraryRootKind::Music).await;
    let mut album_drafts = Vec::new();
    for index in 0..401_i64 {
        let mut album = NewLibraryItem::new(
            root_id,
            LibraryItemType::MusicAlbum,
            format!("Album {index:03}"),
            format!("/media/album-{index:03}"),
        );
        album.sort_title = format!("album {index:03}");
        album_drafts.push(album);
    }
    let albums = library
        .upsert_items_batch(&album_drafts)
        .await
        .expect("albums insert");
    assert_eq!(albums.len(), 401);

    let mut track_drafts = Vec::new();
    for (index, album) in albums.iter().enumerate() {
        let mut track = NewLibraryItem::new(
            root_id,
            LibraryItemType::Audio,
            format!("Track {index:03}"),
            format!("/media/album-{index:03}/01.flac"),
        );
        track.parent_id = Some(album.id);
        track.season_number = Some(1);
        track.episode_number = Some(1);
        track.sort_title = "track".to_owned();
        track_drafts.push(track);
    }

    // 专辑 0：season/episode 更早优先；同为 (1,1) 时按 sort_title NOCASE、再按 id 决出唯一首曲。
    let album0 = albums[0].id;
    let mut late_season = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        "late-season",
        "/media/album-000/late-season.flac",
    );
    late_season.parent_id = Some(album0);
    late_season.season_number = Some(2);
    late_season.episode_number = Some(1);
    late_season.sort_title = "aaa".to_owned();
    track_drafts.push(late_season);

    let mut late_episode = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        "late-episode",
        "/media/album-000/late-episode.flac",
    );
    late_episode.parent_id = Some(album0);
    late_episode.season_number = Some(1);
    late_episode.episode_number = Some(2);
    late_episode.sort_title = "aaa".to_owned();
    track_drafts.push(late_episode);

    let mut alpha_one = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        "alpha-one",
        "/media/album-000/alpha-one.flac",
    );
    alpha_one.parent_id = Some(album0);
    alpha_one.season_number = Some(1);
    alpha_one.episode_number = Some(1);
    alpha_one.sort_title = "alpha".to_owned();
    track_drafts.push(alpha_one);

    let mut alpha_two = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        "alpha-two",
        "/media/album-000/alpha-two.flac",
    );
    alpha_two.parent_id = Some(album0);
    alpha_two.season_number = Some(1);
    alpha_two.episode_number = Some(1);
    alpha_two.sort_title = "alpha".to_owned();
    track_drafts.push(alpha_two);

    // 专辑 1：NULL season/episode 经 COALESCE 视为 0，优先于 season=1。
    let mut unordered = NewLibraryItem::new(
        root_id,
        LibraryItemType::Audio,
        "early-unordered",
        "/media/album-001/early-unordered.flac",
    );
    unordered.parent_id = Some(albums[1].id);
    unordered.season_number = None;
    unordered.episode_number = None;
    unordered.sort_title = "zzz".to_owned();
    track_drafts.push(unordered);

    library
        .upsert_items_batch(&track_drafts)
        .await
        .expect("tracks insert");

    let album_ids: Vec<i64> = albums.iter().map(|album| album.id).collect();
    let songs = library
        .first_music_songs_for_albums(&[root_id], &album_ids)
        .await
        .expect("batched first songs");
    assert_eq!(songs.len(), 401, "every album has exactly one first song");
    assert_eq!(
        songs.get(&album0).map(|song| song.title.as_str()),
        Some("alpha-one"),
        "season, episode, sort_title COLLATE NOCASE then id decide the first track"
    );
    assert_eq!(
        songs.get(&albums[1].id).map(|song| song.title.as_str()),
        Some("early-unordered"),
        "NULL season/episode sort as 0"
    );
    assert_eq!(
        songs.get(&albums[400].id).map(|song| song.title.as_str()),
        Some("Track 400"),
        "albums beyond the 400-ID chunk boundary are still included"
    );
    assert!(
        library
            .first_music_songs_for_albums(&[root_id], &[])
            .await
            .expect("empty ids")
            .is_empty()
    );
}

#[tokio::test]
async fn batch_upsert_duplicate_root_path_returns_final_committed_row() {
    let (database, _dir, library, root_id) =
        setup("batch-duplicate", LibraryRootKind::Movies).await;
    let mut first =
        NewLibraryItem::new(root_id, LibraryItemType::Movie, "A", "/media/duplicate.mkv");
    first.sort_title = "a".to_owned();
    let mut second =
        NewLibraryItem::new(root_id, LibraryItemType::Movie, "B", "/media/duplicate.mkv");
    second.sort_title = "b".to_owned();

    let upserted = library
        .upsert_items_batch(&[first, second])
        .await
        .expect("duplicate (root_id, path) entries in one chunk must not fail post-commit");
    assert_eq!(upserted.len(), 2);
    assert_eq!(upserted[0].title, "B");
    assert_eq!(upserted[1].title, "B");
    assert_eq!(upserted[0].id, upserted[1].id);

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM library_items WHERE root_id = ? AND path = ?")
            .bind(root_id)
            .bind("/media/duplicate.mkv")
            .fetch_one(database.pool())
            .await
            .expect("count duplicate rows");
    assert_eq!(count, 1);
    let title: String =
        sqlx::query_scalar("SELECT title FROM library_items WHERE root_id = ? AND path = ?")
            .bind(root_id)
            .bind("/media/duplicate.mkv")
            .fetch_one(database.pool())
            .await
            .expect("read final title");
    assert_eq!(title, "B");
}
