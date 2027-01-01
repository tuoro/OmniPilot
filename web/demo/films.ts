/** 演示用的影片、专辑和资料。片名、人名和图片都是为 OmniPilot 自制的，不对应任何真实作品。 */
import type {
  MediaInfo,
  MusicRelease,
  MusicSearchItem,
  ScannedAudioFile,
  SeasonInfo,
} from '../src/api/types'

const ART = import.meta.glob<string>('./art/*.webp', { eager: true, query: '?url', import: 'default' })

export function art(name: string): string {
  return new URL(ART[`./art/${name}.webp`] ?? '', location.href).href
}

export const DAY = 86_400
/** 今天零点（Unix 秒）。所有日期都从今天往前后推，演示站放多久都不会过时。 */
const TODAY = Math.floor(new Date().setHours(0, 0, 0, 0) / 1000)

export function dateText(days: number): string {
  const date = new Date((TODAY + days * DAY) * 1000)
  const pad = (value: number): string => String(value).padStart(2, '0')
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`
}

export interface Film {
  id: number
  art: string
  cn: string
  en: string
  year: number
  genres: string[]
  minutes: number
  line: string
  text: string
  season?: number
  /** 剧集每集的名字。 */
  episodes?: string[]
  /** 第一集在多少天前播出；之后每周一集。 */
  started?: number
}

const FILMS: Film[] = [
  { id: 1001, art: 'beacon', cn: '深空信标', en: 'The Last Beacon', year: 2026, genres: ['科幻'], minutes: 148, line: '一座停在黑洞边缘的灯塔，收到了来自四十年后的求救信号。', text: '守塔人独自驻守在事件视界外的信标站。某天，她收到一段用自己声音发出的求救信号，时间戳是四十年后。要确认它是真是假，只能让信标站再靠近一点。' },
  { id: 1002, art: 'polar', cn: '极夜来信', en: 'Letters from Polar Night', year: 2026, genres: ['剧情', '悬疑'], minutes: 48, line: '极夜第四十天，废弃邮局的灯又亮了。', text: '北纬七十度的小镇进入极夜，一间停用多年的邮局开始投递寄件人早已离世的信。第二季从最后一封没有地址的信开始。', season: 2, started: 50, episodes: ['没有地址的信', '第四十天', '邮差', '冰面', '回邮', '灯', '旧邮戳', '冰下的电报', '极昼之前', '收件人'] },
  { id: 1003, art: 'sand', cn: '沙海回声', en: 'Echoes of Sand', year: 2025, genres: ['冒险'], minutes: 131, line: '风停的时候，沙丘会重复你说过的话。', text: '测绘员独自穿越一片会记录声音的沙漠，寻找十年前失踪的考察队。每走一天，他听见的回声就早一天。' },
  { id: 1004, art: 'neon', cn: '霓虹雨季', en: 'Neon Monsoon', year: 2026, genres: ['犯罪', '都市'], minutes: 45, line: '雨下了九十天，城里只剩招牌还醒着。', text: '一场下了九十天的雨让整座城市停摆。失眠的夜班修灯人发现，每一块熄灭的招牌都对应一个失踪的人。', season: 1, started: 21, episodes: ['第九十天', '灯管', '潮湿', '停电的街', '招牌', '夜班', '短路', '倒影', '屋檐', '积水', '天台', '放晴'] },
  { id: 1005, art: 'abyss', cn: '深蓝之下', en: 'Beneath the Blue', year: 2026, genres: ['纪录片'], minutes: 52, line: '跟着一头鲸，下潜到光到不了的地方。', text: '摄制组用三年时间跟随同一头鲸迁徙一万两千公里，从阳光照得到的海面一直拍到完全黑暗的海沟。', season: 1, started: 19, episodes: ['日光层', '中层', '午夜层', '深渊层', '海沟', '回到海面'] },
  { id: 1006, art: 'castling', cn: '王车易位', en: 'Castling', year: 2026, genres: ['悬疑'], minutes: 118, line: '最后一盘棋，赌注是对面那个人的名字。', text: '退役棋手受邀与匿名对手下完一盘中断二十年的残局。每走一步，就有一段被改写的往事浮出水面。' },
  { id: 1007, art: 'ink', cn: '孤舟远山', en: 'A Boat, a Mountain', year: 2026, genres: ['动画'], minutes: 96, line: '一笔画完的江面上，只有一条船不肯靠岸。', text: '一位老画师临终前把自己画进未完成的长卷。小孙女撑着纸船进去找他，才发现每座山都是他没说出口的话。' },
  { id: 1008, art: 'floor9', cn: '第九层', en: 'Floor Nine', year: 2025, genres: ['科幻', '惊悚'], minutes: 50, line: '电梯里没有第九层的按钮，但它停在了那里。', text: '一栋没有第九层的办公楼，每晚有一部电梯会停在八楼和十楼之间。新来的保洁员是唯一走出去过的人。', season: 1, started: 90, episodes: ['八楼', '按钮', '夜班', '清单', '回廊', '缺席', '楼梯间', '第九层'] },
  { id: 1009, art: 'summer', cn: '夏天的末班车', en: 'The Last Train of Summer', year: 2025, genres: ['动画'], minutes: 106, line: '海水漫过铁轨的那天，末班车还是准点来了。', text: '海边小站即将停运，最后一个夏天只剩一班列车。三个孩子决定坐到没有人去过的终点站。' },
  { id: 1010, art: 'curtain', cn: '红幕之后', en: 'Behind the Curtain', year: 2024, genres: ['剧情', '音乐'], minutes: 137, line: '演出开始前七分钟，首席的椅子空了。', text: '百年剧院的告别演出当晚，首席小提琴手失踪，只留下椅子上的琴。乐团必须决定，幕布还要不要拉开。' },
  { id: 1011, art: 'helmet', cn: '寄居星群', en: 'Tenants of the Stars', year: 2026, genres: ['科幻'], minutes: 44, line: '租约到期之前，他们得先学会呼吸。', text: '一批普通租客搬进轨道上的老旧空间站，房租便宜，代价是每个人都要轮流出舱维修自己的房间。', season: 1, started: 33, episodes: ['签约', '押金', '气闸', '邻居', '漏气', '续租', '对接', '停电', '轨道', '退租'] },
  // 同名影片，用来演示「是哪一部」
  { id: 2001, art: 'curtain', cn: '王车易位', en: 'The Exchange', year: 2006, genres: ['剧情'], minutes: 101, line: '', text: '2006 年的同名电影：两个互换身份的推销员，在同一列火车上第二次相遇。' },
  { id: 2003, art: 'floor9', cn: '王车易位', en: 'Castle Short', year: 2021, genres: ['悬疑'], minutes: 45, line: '', text: '2021 年的同名剧集：国际象棋队的领队在决赛前夜收到一份弃权书。', season: 1, started: 1900, episodes: ['开局', '弃兵', '长考', '易位', '残局', '和棋'] },
  { id: 2004, art: 'sand', cn: '夜航', en: 'Night Flight', year: 2019, genres: ['冒险'], minutes: 101, line: '', text: '一架邮政飞机在沙暴里失去航向，飞行员只能跟着地面上的灯火往回飞。' },
]

export const findFilm = (id: string | number): Film | undefined =>
  FILMS.find((film) => film.id === Number(id))

const normalize = (text: string): string => text.toLowerCase().replace(/[^\p{L}\p{N}]+/gu, '')

/** 按片名找影片：完全同名的排前面，其次是互相包含的。 */
export function filmsByName(name: string): Film[] {
  const key = normalize(name)
  if (key.length < 2) return []
  const names = (film: Film): string[] => [normalize(film.cn), normalize(film.en)]
  const same = FILMS.filter((film) => names(film).includes(key))
  const near = FILMS.filter(
    (film) => !same.includes(film) && names(film).some((item) => item.includes(key) || key.includes(item)),
  )
  return [...same, ...near]
}

export function mediaInfo(film: Film): MediaInfo {
  return {
    type: film.episodes ? 'tv' : 'movie',
    title: film.cn,
    original_title: film.en,
    year: String(film.year),
    tmdb_id: film.id,
    douban_id: null,
    imdb_id: null,
    overview: film.text,
    poster_path: art(`p-${film.art}`),
    backdrop_path: art(`b-${film.art}`),
    vote_average: 7 + (film.id % 17) / 10,
    number_of_seasons: film.season ?? null,
    number_of_episodes: film.episodes?.length ?? null,
    seasons: Array.from({ length: film.season ?? 0 }, (_, index) => ({
      ...seasonInfo(film, index + 1),
      episodes: [],
    })),
    source: 'tmdb',
    genres: film.genres,
    runtime: film.minutes,
    status: film.episodes ? 'Returning Series' : 'Released',
    tagline: film.line || null,
  }
}

export function seasonInfo(film: Film, season: number): SeasonInfo {
  // 往季按每年一季往前推。
  const shift = ((film.season ?? 1) - season) * 364 + (film.started ?? 0)
  const episodes = (film.episodes ?? []).map((name, index) => ({
    id: film.id * 1000 + season * 100 + index,
    air_date: dateText(index * 7 - shift),
    episode_number: index + 1,
    episode_type: 'standard',
    name: season === film.season ? name : `第 ${index + 1} 集`,
    overview: null,
    runtime: film.minutes,
    season_number: season,
    still_path: null,
    vote_average: null,
  }))
  return {
    id: film.id * 10 + season,
    air_date: episodes[0]?.air_date ?? null,
    episode_count: episodes.length,
    name: `第 ${season} 季`,
    overview: null,
    poster_path: art(`p-${film.art}`),
    season_number: season,
    vote_average: null,
    episodes,
  }
}

/** 已经播出到第几集；往季都播完了。 */
export function airedEpisodes(film: Film, season = film.season ?? null): number {
  const total = film.episodes?.length ?? 0
  return season === film.season ? Math.min(total, Math.floor((film.started ?? 0) / 7) + 1) : total
}

/* ---------- 音乐 ---------- */

interface Album {
  art: string
  title: string
  artist: string
  year: number | null
  genre: string | null
  bits: number
  rate: number
  tracks: [string, number][]
}

const ALBUMS: Album[] = [
  { art: 'a1', title: 'Event Horizon', artist: '零度回声', year: 2025, genre: 'Ambient', bits: 24, rate: 96_000, tracks: [['Approach', 372], ['Photon Ring', 288], ['Tidal Lock', 333], ['Redshift', 422], ['Silence, Forty Years', 199], ['Ergosphere', 357], ['Signal', 266], ['Return', 521]] },
  { art: 'a2', title: '北纬七十度', artist: '岑夏', year: 2026, genre: '民谣', bits: 24, rate: 96_000, tracks: [['极夜', 261], ['木屋', 228], ['冰湖', 310], ['寄出的信', 242], ['灯塔', 216], ['绿色的风', 378], ['日出之前', 295]] },
  { art: 'a3', title: '墨', artist: '远山', year: 2024, genre: '古琴', bits: 24, rate: 192_000, tracks: [['起笔', 460], ['留白', 552], ['皴', 363], ['孤舟', 507], ['落款', 315]] },
  { art: 'a5', title: 'Salt', artist: 'Mira Voss', year: 2025, genre: 'Neo-classical', bits: 24, rate: 96_000, tracks: [['Surface', 192], ['Thermocline', 344], ['Whale Fall', 441], ['Salt', 249], ['Pressure', 398], ['Ascent', 302]] },
  { art: 'a6', title: 'Dune Studies', artist: 'Ilyas Karim', year: 2023, genre: 'World', bits: 24, rate: 88_200, tracks: [['Study I', 301], ['Study II', 277], ['Study III', 374], ['Mirage', 232], ['Study IV', 428], ['Well', 260]] },
  { art: 'a7', title: 'Velvet', artist: '白露生室内乐团', year: 2024, genre: '古典', bits: 24, rate: 192_000, tracks: [['I. Adagio', 686], ['II. Scherzo', 408], ['III. Largo', 573], ['IV. Finale', 727]] },
  { art: 'a8', title: 'Concrete Hymns', artist: 'Brutal Choir', year: 2022, genre: 'Choral', bits: 16, rate: 44_100, tracks: [['Atrium', 284], ['Stairwell', 321], ['Ninth Floor', 549], ['Skylight', 230], ['Exit', 392]] },
  // 标签没写好的一张，用来演示「搜信息、改标签」
  { art: 'a4', title: '', artist: '', year: null, genre: null, bits: 24, rate: 48_000, tracks: [['Track 01', 238], ['Track 02', 252], ['Track 03', 221], ['Track 04', 306], ['Track 05', 269], ['Track 06', 213]] },
]

export const MUSIC_ROOT = '/media/音乐'

export const coverForPath = (path: string): string =>
  art(ALBUMS.find((album) => path.includes(`/${album.art}/`))?.art ?? 'a1')

export const MUSIC_FILES: ScannedAudioFile[] = ALBUMS.flatMap((album) =>
  album.tracks.map(([title, seconds], index) => {
    const kbps = Math.round((album.bits * album.rate * 2 * 0.58) / 1000)
    const relative = `${album.artist || '未整理'}/${album.art}/${String(index + 1).padStart(2, '0')} ${title}.flac`
    return {
      path: `${MUSIC_ROOT}/${relative}`,
      relative_path: relative,
      size_bytes: seconds * kbps * 125,
      tags: {
        title,
        artist: album.artist || null,
        album: album.title || null,
        album_artist: album.artist || null,
        track: index + 1,
        disc: null,
        year: album.year,
        genre: album.genre,
        duration_secs: seconds,
        bitrate_kbps: kbps,
        sample_rate_hz: album.rate,
        has_cover: true,
      },
      tag_read_error: null,
    }
  }),
)

const release = (
  mbid: string,
  title: string,
  artist: string,
  year: number,
  country: string,
  label: string,
  tracks: [string, number][],
): MusicRelease => ({
  mbid,
  title,
  artist,
  date: `${year}-05-20`,
  status: 'Official',
  country,
  labels: [label],
  tracks: tracks.map(([name, seconds], index) => ({
    id: `${mbid}-${index + 1}`,
    title: name,
    artist,
    number: String(index + 1),
    position: String(index + 1),
    duration_secs: seconds,
  })),
})

const NIGHT: [string, number][] = [['末班', 238], ['雨夜环线', 252], ['霓虹', 221], ['高架', 306], ['空站台', 269], ['首班', 213]]

export const RELEASES: MusicRelease[] = [
  release('night-loop', 'Night Loop Line', '夜行电车', 2026, 'JP', 'Loop Records', NIGHT),
  release('night-loop-inst', 'Night Loop Line (Instrumental)', '夜行电车', 2026, 'JP', 'Loop Records', NIGHT.map(([name, seconds]) => [`${name} (Inst.)`, seconds])),
  ...ALBUMS.filter((album) => album.title).map((album) =>
    release(album.art, album.title, album.artist, album.year ?? 2025, 'XW', '自主发行', album.tracks),
  ),
]

/** 找不到对应名字时也给出示例专辑，方便走完「搜信息 → 改标签」。 */
export function searchReleases(query: string, kind: string): MusicSearchItem[] {
  const key = normalize(query)
  const hits = RELEASES.filter((item) => normalize(`${item.title}${item.artist ?? ''}`).includes(key))
  return (hits.length > 0 ? hits : RELEASES.slice(0, 2)).map((item, index) => ({
    mbid: item.mbid,
    title: item.title,
    artist: item.artist,
    album: item.title,
    year: Number(item.date?.slice(0, 4)) || null,
    duration_secs: item.tracks.reduce((sum, track) => sum + (track.duration_secs ?? 0), 0),
    score: 98 - index * 24,
    kind,
  }))
}
