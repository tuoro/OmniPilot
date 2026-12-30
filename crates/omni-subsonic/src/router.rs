//! Subsonic HTTP 路由：参数解析 → 输出格式 → 认证 → 端点分发。
//!
//! 所有端点挂载在 `/rest/{endpoint}` 与 `/rest/{endpoint}.view`，同时接受 GET 与
//! POST（`application/x-www-form-urlencoded` body，上限 64 KiB）。协议错误统一为
//! HTTP 200 + `status:"failed"` 信封；登录限流与信号量繁忙返回 HTTP 429 + 相同信封
//! 与 `Retry-After`。

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, Extension, Request, State};
use axum::http::header::{self, HeaderName};
use axum::http::{HeaderMap, HeaderValue, Method};
use axum::response::Response;
use axum::routing::get;
use omni_core::TrustedProxies;
use omni_emby::{EmbyError, LocalMediaFile, build_stream_response, open_contained_file};
use omni_storage::{LibraryItem, LibraryItemFilter, LibraryItemType, LibraryRootKind, LibrarySort};

use crate::SubsonicState;
use crate::auth::authenticate;
use crate::cover::cover_response;
use crate::dto::{
    MusicView, album_summary, artist_groups, artist_name, artist_summary_node, compare_album_title,
    compare_songs, index_compare, index_letter, resolve_album, resolve_track, song_node,
};
use crate::error::ApiError;
use crate::params::{MAX_FORM_BODY_BYTES, Params, parse_pairs, resolve_format};
use crate::response::{Node, OutputFormat, Scalar, failed_envelope, ok_envelope};
use crate::util::{non_empty, sanitize_download_filename, shuffle};

/// 缺少 `ConnectInfo` 时使用的固定匿名限流键（绝不伪造 127.0.0.1，也不读取 XFF）。
const ANONYMOUS_CLIENT_IP: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
/// `getAlbumList2` 默认分页大小。
const DEFAULT_ALBUM_LIST_SIZE: u64 = 10;
/// `getAlbumList2` 最大分页大小。
const MAX_ALBUM_LIST_SIZE: u64 = 500;
/// `search3` 默认计数。
const DEFAULT_SEARCH_COUNT: u64 = 20;
/// `search3` 最大计数。
const MAX_SEARCH_COUNT: u64 = 100;
/// `getAlbumList2` 的 `genre` 筛选值最大字符数；超限返回错误码 10。
const MAX_GENRE_CHARS: usize = 256;

/// 端点处理结果：信封载荷或已完成的原始响应（流/封面）。
enum DispatchOutcome {
    /// 成功载荷（由外层拼装信封）。
    Payload(Node),
    /// 原始二进制/流响应。
    Raw(Response),
}

/// 构建 OpenSubsonic 路由器：所有端点位于 `/rest/{endpoint}` 与 `/rest/{endpoint}.view`。
pub fn build_subsonic_router(state: SubsonicState) -> Router {
    Router::new()
        .route("/rest/{*path}", get(handle_request).post(handle_request))
        .with_state(state)
}

async fn handle_request(
    State(state): State<SubsonicState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let method = parts.method.clone();
    let mut params = Params::from_pairs(parse_pairs(
        parts.uri.query().unwrap_or_default().as_bytes(),
    ));
    let mut body_error: Option<ApiError> = None;
    if method == Method::POST {
        let parse_form = match parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
        {
            None => true,
            Some(value) => value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded"),
        };
        match to_bytes(body, MAX_FORM_BODY_BYTES).await {
            Ok(bytes) => {
                if parse_form && !bytes.is_empty() {
                    params.extend(parse_pairs(&bytes));
                }
            }
            Err(_) => body_error = Some(ApiError::invalid("Request body too large")),
        }
    }

    let format = match resolve_format(&params) {
        Ok(format) => format,
        Err(error) => return error_response(&state, OutputFormat::Xml, &error),
    };
    if let Some(error) = body_error {
        return error_response(&state, format, &error);
    }
    // 总数上限先于重复参数/端点/认证检查：超限请求不进入认证，也不消耗登录限流名额。
    if let Err(error) = params.check_param_count() {
        return error_response(&state, format, &error);
    }
    if let Some(name) = params.duplicate_non_auth() {
        return error_response(
            &state,
            format,
            &ApiError::invalid(format!("Duplicate parameter: {name}")),
        );
    }
    let endpoint = match endpoint_from_path(parts.uri.path()) {
        Some(endpoint) if is_known_endpoint(endpoint) => endpoint,
        _ => return error_response(&state, format, &ApiError::not_found()),
    };

    let ip = resolve_client_ip(peer, &parts.headers, &state.trusted_proxies);
    let user = match authenticate(&state, ip, &params).await {
        Ok(user) => user,
        Err(error) => return error_response(&state, format, &error),
    };

    let head_only = method == Method::HEAD;
    match dispatch(
        &state,
        user.id,
        endpoint,
        &params,
        &parts.headers,
        head_only,
    )
    .await
    {
        Ok(DispatchOutcome::Payload(payload)) => ok_response(&state, format, payload),
        Ok(DispatchOutcome::Raw(response)) => response,
        Err(error) => error_response(&state, format, &error),
    }
}

/// 从 URI 路径提取端点名（去掉 `/rest/` 前缀与可选的 `.view` 后缀）。
fn endpoint_from_path(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/rest/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest.strip_suffix(".view").unwrap_or(rest))
}

fn is_known_endpoint(endpoint: &str) -> bool {
    matches!(
        endpoint,
        "ping"
            | "getOpenSubsonicExtensions"
            | "getLicense"
            | "getMusicFolders"
            | "getArtists"
            | "getArtist"
            | "getAlbum"
            | "getSong"
            | "getAlbumList2"
            | "search3"
            | "getCoverArt"
            | "stream"
            | "download"
            | "scrobble"
            | "star"
            | "unstar"
            | "getStarred2"
    )
}

fn resolve_client_ip(
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
    trusted: &TrustedProxies,
) -> IpAddr {
    // 缺少 ConnectInfo 时使用固定匿名哨兵，绝不伪造 127.0.0.1，也不读取 XFF。
    let Some(Extension(ConnectInfo(address))) = peer else {
        return ANONYMOUS_CLIENT_IP;
    };
    let forwarded: Vec<&[u8]> = headers
        .get_all("x-forwarded-for")
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    trusted.resolve_client_ip_bytes(address.ip(), &forwarded)
}

async fn dispatch(
    state: &SubsonicState,
    user_id: i64,
    endpoint: &str,
    params: &Params,
    headers: &HeaderMap,
    head_only: bool,
) -> Result<DispatchOutcome, ApiError> {
    let outcome = match endpoint {
        "ping" => DispatchOutcome::Payload(Node::payload()),
        "getOpenSubsonicExtensions" => DispatchOutcome::Payload(open_subsonic_extensions()),
        "getLicense" => DispatchOutcome::Payload(get_license()),
        "getMusicFolders" => DispatchOutcome::Payload(get_music_folders(state).await?),
        "getArtists" => DispatchOutcome::Payload(get_artists(state).await?),
        "getArtist" => DispatchOutcome::Payload(get_artist(state, user_id, params).await?),
        "getAlbum" => DispatchOutcome::Payload(get_album(state, user_id, params).await?),
        "getSong" => DispatchOutcome::Payload(get_song(state, user_id, params).await?),
        "getAlbumList2" => DispatchOutcome::Payload(get_album_list2(state, user_id, params).await?),
        "search3" => DispatchOutcome::Payload(search3(state, user_id, params).await?),
        "getCoverArt" => DispatchOutcome::Raw(cover_response(state, params, headers).await?),
        "stream" => {
            DispatchOutcome::Raw(stream_response(state, params, headers, false, head_only).await?)
        }
        "download" => {
            DispatchOutcome::Raw(stream_response(state, params, headers, true, head_only).await?)
        }
        "scrobble" => DispatchOutcome::Payload(scrobble(state, user_id, params).await?),
        "star" => DispatchOutcome::Payload(set_star(state, user_id, params, true).await?),
        "unstar" => DispatchOutcome::Payload(set_star(state, user_id, params, false).await?),
        "getStarred2" => DispatchOutcome::Payload(get_starred2(state, user_id).await?),
        _ => return Err(ApiError::not_found()),
    };
    Ok(outcome)
}

fn open_subsonic_extensions() -> Node {
    let extension = Node::new("openSubsonicExtensions")
        .attr("name", "apiKeyAuthentication")
        .scalar_list("versions", vec![Scalar::Int(1)]);
    Node::payload().list("openSubsonicExtensions", vec![extension])
}

fn get_license() -> Node {
    Node::payload().child(Node::new("license").attr("valid", true))
}

async fn get_music_folders(state: &SubsonicState) -> Result<Node, ApiError> {
    let roots = state
        .library
        .list_roots()
        .await
        .map_err(|_| ApiError::internal())?;
    let folders: Vec<Node> = roots
        .into_iter()
        .filter(|root| root.enabled && root.kind == LibraryRootKind::Music)
        .map(|root| {
            Node::new("musicFolder")
                .attr("id", root.id)
                .attr("name", root.name)
        })
        .collect();
    Ok(Node::payload().child(Node::new("musicFolders").list("musicFolder", folders)))
}

async fn get_artists(state: &SubsonicState) -> Result<Node, ApiError> {
    let view = MusicView::load(state).await?;
    let groups = artist_groups(&view);
    let mut by_index: BTreeMap<String, Vec<Node>> = BTreeMap::new();
    for group in &groups {
        by_index
            .entry(index_letter(&group.name))
            .or_default()
            .push(artist_summary_node(group));
    }
    let mut names: Vec<String> = by_index.keys().cloned().collect();
    names.sort_by(|left, right| index_compare(left, right));
    let mut index_nodes: Vec<Node> = Vec::with_capacity(names.len());
    for name in names {
        let artists = by_index.remove(&name).unwrap_or_default();
        index_nodes.push(
            Node::new("index")
                .attr("name", name)
                .list("artist", artists),
        );
    }
    Ok(Node::payload().child(Node::new("artists").list("index", index_nodes)))
}

async fn get_artist(
    state: &SubsonicState,
    user_id: i64,
    params: &Params,
) -> Result<Node, ApiError> {
    let raw_id = params.required("id")?;
    if !raw_id.starts_with("ar-") {
        return Err(ApiError::not_found());
    }
    let view = MusicView::load(state).await?;
    let groups = artist_groups(&view);
    let Some(group) = groups.iter().find(|group| group.id == raw_id) else {
        return Err(ApiError::not_found());
    };
    let starred = starred_set(state, user_id).await?;
    let album_nodes: Vec<Node> = group
        .albums
        .iter()
        .map(|album| album_summary(album, &view.songs_of(album.id), starred.contains(&album.id)))
        .collect();
    let artist = artist_summary_node(group).list("album", album_nodes);
    Ok(Node::payload().child(artist))
}

async fn get_album(state: &SubsonicState, user_id: i64, params: &Params) -> Result<Node, ApiError> {
    let raw_id = params.required("id")?;
    let (album, root) = resolve_album(state, raw_id).await?;
    let mut songs = state
        .library
        .list_items(&LibraryItemFilter {
            root_ids: Some(vec![root.id]),
            parent_id: Some(album.id),
            item_types: vec![LibraryItemType::Audio],
            sort_by: LibrarySort::IndexNumber,
            ..LibraryItemFilter::default()
        })
        .await
        .map_err(|_| ApiError::internal())?;
    songs.sort_by(compare_songs);
    let starred = starred_set(state, user_id).await?;
    let song_refs: Vec<&LibraryItem> = songs.iter().collect();
    let song_nodes: Vec<Node> = song_refs
        .iter()
        .map(|song| song_node(song, Some(&album), &root, starred.contains(&song.id)))
        .collect();
    let node =
        album_summary(&album, &song_refs, starred.contains(&album.id)).list("song", song_nodes);
    Ok(Node::payload().child(node))
}

async fn get_song(state: &SubsonicState, user_id: i64, params: &Params) -> Result<Node, ApiError> {
    let raw_id = params.required("id")?;
    let (song, root) = resolve_track(state, raw_id).await?;
    let album = match song.parent_id {
        Some(parent_id) => match state
            .library
            .get_item(parent_id)
            .await
            .map_err(|_| ApiError::internal())?
        {
            Some(parent)
                if parent.item_type == LibraryItemType::MusicAlbum && parent.root_id == root.id =>
            {
                Some(parent)
            }
            _ => None,
        },
        None => None,
    };
    let starred = state
        .stars
        .is_starred(user_id, song.id)
        .await
        .map_err(|_| ApiError::internal())?;
    Ok(Node::payload().child(song_node(&song, album.as_ref(), &root, starred)))
}

/// 专辑筛选条件（`fromYear` / `toYear` / `genre`）。
struct AlbumFilters {
    from_year: Option<i64>,
    to_year: Option<i64>,
    genre: Option<String>,
}

impl AlbumFilters {
    fn parse(params: &Params) -> Result<Self, ApiError> {
        let from_year = parse_year(params, "fromYear")?;
        let to_year = parse_year(params, "toYear")?;
        // `genre` 在解析阶段一次性小写化并做长度上限校验；匹配时不再重复小写化查询值。
        let genre = match params
            .get("genre")
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            None => None,
            Some(value) => {
                if value.chars().count() > MAX_GENRE_CHARS {
                    return Err(ApiError::invalid("Invalid parameter: genre"));
                }
                Some(value.to_lowercase())
            }
        };
        Ok(Self {
            from_year,
            to_year,
            genre,
        })
    }

    fn matches(&self, album: &LibraryItem) -> bool {
        if let Some(from) = self.from_year {
            if album.year.is_none_or(|year| year < from) {
                return false;
            }
        }
        if let Some(to) = self.to_year {
            if album.year.is_none_or(|year| year > to) {
                return false;
            }
        }
        if let Some(genre) = &self.genre {
            if !genre_matches(album.genre.as_deref(), genre) {
                return false;
            }
        }
        true
    }
}

/// 专辑 `genre` 与已小写化的筛选值做大小写无关比较（两侧都 trim）。
fn genre_matches(album_genre: Option<&str>, wanted_lowercase: &str) -> bool {
    album_genre
        .map(str::trim)
        .is_some_and(|value| value.to_lowercase() == wanted_lowercase)
}

fn parse_year(params: &Params, name: &str) -> Result<Option<i64>, ApiError> {
    match params.parse_u64(name)? {
        None => Ok(None),
        Some(value) => i64::try_from(value)
            .map(Some)
            .map_err(|_| ApiError::invalid(format!("Invalid parameter: {name}"))),
    }
}

fn filtered_albums<'a>(view: &'a MusicView, filters: &AlbumFilters) -> Vec<&'a LibraryItem> {
    view.albums
        .iter()
        .filter(|album| filters.matches(album))
        .collect()
}

fn sort_newest(albums: &mut [&LibraryItem]) {
    albums.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
}

async fn recent_albums<'a>(
    state: &SubsonicState,
    user_id: i64,
    view: &'a MusicView,
    filters: &AlbumFilters,
) -> Result<Vec<&'a LibraryItem>, ApiError> {
    let play_states = state
        .play_states
        .list_recent(user_id, 1000)
        .await
        .map_err(|_| ApiError::internal())?;
    let mut seen: HashSet<i64> = HashSet::new();
    let mut result: Vec<&LibraryItem> = Vec::new();
    for play_state in play_states {
        let album = view
            .album_of_song_id(play_state.item_id)
            .or_else(|| view.album(play_state.item_id));
        if let Some(album) = album {
            if filters.matches(album) && seen.insert(album.id) {
                result.push(album);
            }
        }
    }
    // `recent` 严格对应用户自己的播放历史：没有历史时返回空列表，不伪装成 newest。
    Ok(result)
}

fn starred_albums<'a>(
    view: &'a MusicView,
    starred_order: &[i64],
    filters: &AlbumFilters,
) -> Vec<&'a LibraryItem> {
    let mut seen: HashSet<i64> = HashSet::new();
    let mut result: Vec<&LibraryItem> = Vec::new();
    for item_id in starred_order {
        let album = view
            .album(*item_id)
            .or_else(|| view.album_of_song_id(*item_id));
        if let Some(album) = album {
            if filters.matches(album) && seen.insert(album.id) {
                result.push(album);
            }
        }
    }
    result
}

async fn get_album_list2(
    state: &SubsonicState,
    user_id: i64,
    params: &Params,
) -> Result<Node, ApiError> {
    let list_type = params.required("type")?;
    let size = params
        .parse_u64("size")?
        .unwrap_or(DEFAULT_ALBUM_LIST_SIZE)
        .min(MAX_ALBUM_LIST_SIZE);
    let offset = params.parse_u64("offset")?.unwrap_or(0);
    let filters = AlbumFilters::parse(params)?;
    let view = MusicView::load(state).await?;
    let starred_order = state
        .stars
        .list_for_user(user_id)
        .await
        .map_err(|_| ApiError::internal())?;
    let starred: HashSet<i64> = starred_order.iter().copied().collect();

    let albums: Vec<&LibraryItem> = match list_type {
        "newest" => {
            let mut all = filtered_albums(&view, &filters);
            sort_newest(&mut all);
            all
        }
        "alphabeticalByName" => {
            let mut all = filtered_albums(&view, &filters);
            all.sort_by(|left, right| compare_album_title(left, right));
            all
        }
        "alphabeticalByArtist" => {
            let mut all = filtered_albums(&view, &filters);
            all.sort_by(|left, right| {
                artist_name(left)
                    .to_lowercase()
                    .cmp(&artist_name(right).to_lowercase())
                    .then_with(|| compare_album_title(left, right))
            });
            all
        }
        "recent" => recent_albums(state, user_id, &view, &filters).await?,
        "random" => {
            let mut all = filtered_albums(&view, &filters);
            shuffle(&mut all).map_err(|_| ApiError::internal())?;
            all
        }
        "starred" => starred_albums(&view, &starred_order, &filters),
        _ => return Err(ApiError::invalid("Invalid parameter: type")),
    };

    let page = page_slice(&albums, offset, size);
    let nodes: Vec<Node> = page
        .iter()
        .map(|album| album_summary(album, &view.songs_of(album.id), starred.contains(&album.id)))
        .collect();
    Ok(Node::payload().child(Node::new("albumList2").list("album", nodes)))
}

fn page_slice<T>(items: &[T], offset: u64, size: u64) -> &[T] {
    let length = items.len() as u64;
    let start = offset.min(length);
    let end = start.saturating_add(size).min(length);
    let start = usize::try_from(start).unwrap_or(items.len());
    let end = usize::try_from(end).unwrap_or(items.len());
    items.get(start..end).unwrap_or(&[])
}

async fn search3(state: &SubsonicState, user_id: i64, params: &Params) -> Result<Node, ApiError> {
    let query = params.required("query")?;
    let artist_count = params
        .parse_u64("artistCount")?
        .unwrap_or(DEFAULT_SEARCH_COUNT)
        .min(MAX_SEARCH_COUNT);
    let album_count = params
        .parse_u64("albumCount")?
        .unwrap_or(DEFAULT_SEARCH_COUNT)
        .min(MAX_SEARCH_COUNT);
    let song_count = params
        .parse_u64("songCount")?
        .unwrap_or(DEFAULT_SEARCH_COUNT)
        .min(MAX_SEARCH_COUNT);
    let artist_offset = params.parse_u64("artistOffset")?.unwrap_or(0);
    let album_offset = params.parse_u64("albumOffset")?.unwrap_or(0);
    let song_offset = params.parse_u64("songOffset")?.unwrap_or(0);

    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Node::payload().child(
            Node::new("searchResult3")
                .list("artist", Vec::new())
                .list("album", Vec::new())
                .list("song", Vec::new()),
        ));
    }

    let view = MusicView::load(state).await?;
    let starred = starred_set(state, user_id).await?;
    let groups = artist_groups(&view);
    let artists: Vec<&crate::dto::ArtistGroup<'_>> = groups
        .iter()
        .filter(|group| group.name.to_lowercase().contains(&needle))
        .collect();
    let artist_nodes: Vec<Node> = page_slice(&artists, artist_offset, artist_count)
        .iter()
        .map(|group| artist_summary_node(group))
        .collect();

    let mut albums: Vec<&LibraryItem> = view
        .albums
        .iter()
        .filter(|album| album_matches(album, &needle))
        .collect();
    albums.sort_by(|left, right| compare_album_title(left, right));
    let album_nodes: Vec<Node> = page_slice(&albums, album_offset, album_count)
        .iter()
        .map(|album| album_summary(album, &view.songs_of(album.id), starred.contains(&album.id)))
        .collect();

    let mut songs: Vec<&LibraryItem> = view
        .songs
        .iter()
        .filter(|song| song_matches(song, &view, &needle))
        .collect();
    songs.sort_by(|left, right| {
        left.title
            .to_lowercase()
            .cmp(&right.title.to_lowercase())
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.id.cmp(&right.id))
    });
    let song_nodes: Vec<Node> = page_slice(&songs, song_offset, song_count)
        .iter()
        .filter_map(|song| {
            let root = view.root(song.root_id)?;
            let album = view.album_of(song);
            Some(song_node(song, album, root, starred.contains(&song.id)))
        })
        .collect();

    Ok(Node::payload().child(
        Node::new("searchResult3")
            .list("artist", artist_nodes)
            .list("album", album_nodes)
            .list("song", song_nodes),
    ))
}

fn album_matches(album: &LibraryItem, needle: &str) -> bool {
    album.title.to_lowercase().contains(needle)
        || artist_name(album).to_lowercase().contains(needle)
        || non_empty(&album.artist).is_some_and(|artist| artist.to_lowercase().contains(needle))
}

fn song_matches(song: &LibraryItem, view: &MusicView, needle: &str) -> bool {
    if song.title.to_lowercase().contains(needle) {
        return true;
    }
    let album = view.album_of(song);
    if album.is_some_and(|album| album.title.to_lowercase().contains(needle)) {
        return true;
    }
    let artist = non_empty(&song.artist)
        .map(str::to_owned)
        .or_else(|| album.map(artist_name))
        .unwrap_or_default();
    if artist.to_lowercase().contains(needle) {
        return true;
    }
    album.is_some_and(|album| artist_name(album).to_lowercase().contains(needle))
}

async fn starred_set(state: &SubsonicState, user_id: i64) -> Result<HashSet<i64>, ApiError> {
    let ids = state
        .stars
        .list_for_user(user_id)
        .await
        .map_err(|_| ApiError::internal())?;
    Ok(ids.into_iter().collect())
}

async fn set_star(
    state: &SubsonicState,
    user_id: i64,
    params: &Params,
    star: bool,
) -> Result<Node, ApiError> {
    let raw_id = params.required("id")?;
    let (track, _root) = resolve_track(state, raw_id).await?;
    let album = match params.get("albumId") {
        Some(raw_album_id) => Some(resolve_album(state, raw_album_id).await?.0),
        None => None,
    };
    if star {
        state
            .stars
            .star(user_id, track.id)
            .await
            .map_err(|_| ApiError::internal())?;
        if let Some(album) = album {
            state
                .stars
                .star(user_id, album.id)
                .await
                .map_err(|_| ApiError::internal())?;
        }
    } else {
        state
            .stars
            .unstar(user_id, track.id)
            .await
            .map_err(|_| ApiError::internal())?;
        if let Some(album) = album {
            state
                .stars
                .unstar(user_id, album.id)
                .await
                .map_err(|_| ApiError::internal())?;
        }
    }
    Ok(Node::payload())
}

async fn scrobble(state: &SubsonicState, user_id: i64, params: &Params) -> Result<Node, ApiError> {
    let raw_id = params.required("id")?;
    let (track, _root) = resolve_track(state, raw_id).await?;
    if let Some(raw_time) = params.get("time") {
        raw_time
            .parse::<u64>()
            .map_err(|_| ApiError::invalid("Invalid parameter: time"))?;
    }
    if params.get("submission") != Some("false") {
        state
            .play_states
            .set_played(user_id, track.id, true)
            .await
            .map_err(|_| ApiError::internal())?;
    }
    Ok(Node::payload())
}

async fn get_starred2(state: &SubsonicState, user_id: i64) -> Result<Node, ApiError> {
    let view = MusicView::load(state).await?;
    let starred = state
        .stars
        .list_for_user(user_id)
        .await
        .map_err(|_| ApiError::internal())?;
    let mut albums: Vec<Node> = Vec::new();
    let mut songs: Vec<Node> = Vec::new();
    for item_id in starred {
        if let Some(album) = view.album(item_id) {
            albums.push(album_summary(album, &view.songs_of(album.id), true));
        } else if let Some(song) = view.song(item_id) {
            if let Some(root) = view.root(song.root_id) {
                let album = view.album_of(song);
                songs.push(song_node(song, album, root, true));
            }
        }
    }
    let starred2 = Node::new("starred2")
        .list("artist", Vec::new())
        .list("album", albums)
        .list("song", songs);
    Ok(Node::payload().child(starred2))
}

async fn stream_response(
    state: &SubsonicState,
    params: &Params,
    headers: &HeaderMap,
    download: bool,
    head_only: bool,
) -> Result<Response, ApiError> {
    let raw_id = params.required("id")?;
    let (track, root) = resolve_track(state, raw_id).await?;
    let permit = state
        .stream_semaphore
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy())?;
    let root_path = PathBuf::from(&root.path);
    let item_path = PathBuf::from(&track.path);
    let joined = tokio::task::spawn_blocking(move || {
        let opened = open_contained_file(&root_path, &item_path);
        (opened, permit)
    })
    .await;
    let (opened, permit) = joined.map_err(|_| ApiError::internal())?;
    let LocalMediaFile {
        file,
        len,
        content_type,
    } = opened.map_err(map_emby_error)?;
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let mut response = build_stream_response(
        file,
        len,
        content_type,
        range_header,
        head_only,
        Some(permit),
    );
    if download {
        let filename = sanitize_download_filename(&track.path);
        if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
            response
                .headers_mut()
                .insert(header::CONTENT_DISPOSITION, value);
        }
    }
    Ok(response)
}

fn map_emby_error(error: EmbyError) -> ApiError {
    match error {
        EmbyError::NotFound | EmbyError::Forbidden | EmbyError::BadRequest => ApiError::not_found(),
        EmbyError::Busy => ApiError::busy(),
        EmbyError::RateLimited(seconds) => ApiError::rate_limited(seconds.max(1)),
        _ => ApiError::internal(),
    }
}

fn set_response_header(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

fn render_envelope(root: &Node, format: OutputFormat) -> Response {
    let body = format.render(root);
    let mut response = Response::new(Body::from(body));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(format.content_type()),
    );
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn ok_response(state: &SubsonicState, format: OutputFormat, payload: Node) -> Response {
    render_envelope(&ok_envelope(&state.server_version, payload), format)
}

fn error_response(state: &SubsonicState, format: OutputFormat, error: &ApiError) -> Response {
    let root = failed_envelope(&state.server_version, error.code, &error.message);
    let mut response = render_envelope(&root, format);
    *response.status_mut() = error.status;
    if let Some(retry_after) = error.retry_after {
        set_response_header(
            response.headers_mut(),
            header::RETRY_AFTER,
            &retry_after.to_string(),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::{AlbumFilters, endpoint_from_path, genre_matches, is_known_endpoint, page_slice};
    use crate::params::Params;

    fn params(pairs: &[(&str, &str)]) -> Params {
        Params::from_pairs(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn genre_filter_rejects_257_chars_and_accepts_256() {
        let at_limit = "g".repeat(256);
        assert!(
            AlbumFilters::parse(&params(&[("genre", at_limit.as_str())])).is_ok(),
            "256 chars must be accepted"
        );
        let over_limit = "g".repeat(257);
        let error = AlbumFilters::parse(&params(&[("genre", over_limit.as_str())]))
            .err()
            .expect("oversized genre");
        assert_eq!(error.code, 10);
        assert_eq!(error.message, "Invalid parameter: genre");

        // 上限按字符数而非字节数计算：256 个多字节字符仍被接受。
        let multibyte = "é".repeat(256);
        assert!(multibyte.len() > 256);
        assert!(AlbumFilters::parse(&params(&[("genre", multibyte.as_str())])).is_ok());
    }

    #[test]
    fn genre_filter_lowercases_once_and_matches_case_insensitively() {
        let filters =
            AlbumFilters::parse(&params(&[("genre", "  Sci-Fi  ")])).expect("valid filters");
        assert_eq!(filters.genre.as_deref(), Some("sci-fi"));
        let genre = filters.genre.as_deref().expect("genre");
        assert!(genre_matches(Some("SCI-FI"), genre));
        assert!(genre_matches(Some("sci-fi"), genre));
        assert!(genre_matches(Some("  Sci-Fi "), genre));
        assert!(!genre_matches(Some("rock"), genre));
        assert!(!genre_matches(None, genre));
    }

    #[test]
    fn endpoint_paths_strip_rest_and_optional_view_suffix() {
        assert_eq!(endpoint_from_path("/rest/ping"), Some("ping"));
        assert_eq!(endpoint_from_path("/rest/ping.view"), Some("ping"));
        assert_eq!(
            endpoint_from_path("/rest/getAlbumList2.view"),
            Some("getAlbumList2")
        );
        assert_eq!(
            endpoint_from_path("/rest/ping.view.view"),
            Some("ping.view")
        );
        assert_eq!(endpoint_from_path("/rest/"), None);
        assert_eq!(endpoint_from_path("/rest/ping/extra"), None);
        assert_eq!(endpoint_from_path("/other/ping"), None);
        assert_eq!(endpoint_from_path("/rest"), None);
    }

    #[test]
    fn known_endpoints_include_all_required_names() {
        for endpoint in [
            "ping",
            "getOpenSubsonicExtensions",
            "getLicense",
            "getMusicFolders",
            "getArtists",
            "getArtist",
            "getAlbum",
            "getSong",
            "getAlbumList2",
            "search3",
            "getCoverArt",
            "stream",
            "download",
            "scrobble",
            "star",
            "unstar",
            "getStarred2",
        ] {
            assert!(is_known_endpoint(endpoint), "endpoint={endpoint}");
        }
        assert!(!is_known_endpoint("getAlbumList"));
        assert!(!is_known_endpoint("ping.view"));
        assert!(!is_known_endpoint(""));
    }

    #[test]
    fn page_slice_bounds_offset_and_size() {
        let items = [1_u8, 2, 3, 4, 5];
        assert_eq!(page_slice(&items, 0, 2), &[1, 2]);
        assert_eq!(page_slice(&items, 2, 2), &[3, 4]);
        assert_eq!(page_slice(&items, 4, 10), &[5]);
        assert_eq!(page_slice(&items, 5, 10), &[] as &[u8]);
        assert_eq!(page_slice(&items, u64::MAX, 10), &[] as &[u8]);
        assert_eq!(page_slice(&items, 1, u64::MAX), &[2, 3, 4, 5]);
        assert_eq!(page_slice(&items, 0, 0), &[] as &[u8]);
    }
}
