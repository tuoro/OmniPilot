// 从后端 Rust 源码生成（提交 e39bb8e，2026年12月30日）。字段名和可空性以这里为准，不要手改。
// 时间都是 Unix 秒，体积和限速都是字节，请求体里多传一个不认识的字段会返回 422。

// ---- 响应：账号与系统 ----

/** 对外公开的用户记录。  序列化时自动省略 hashed_password 与 otp_secret，避免凭据经 API 泄漏。 */
export interface User {
  id: number // 数据库自增主键
  name: string // 唯一用户名
  email: string | null // 邮箱，可空
  is_active: boolean // 是否激活
  is_superuser: boolean // 是否超级管理员
  avatar: string | null // 头像地址或数据，可空
  is_otp: boolean // 是否启用 OTP
}

export interface InitializationStatus {
  initialized: boolean
}

// ---- 响应：影片资料 ----

/** 统一的媒体信息模型（TMDB / 豆瓣等数据源归一化后的结果）。 */
export interface MediaInfo {
  type: MediaType // 强类型媒体类型（序列化为 JSON 字段 "type"，英文 snake_case）
  title: string // 标题（数据源本地化标题）
  original_title: string | null // 原始/外文标题
  year: string | null // 年份（4 位数字字符串）
  tmdb_id: number | null // TMDB ID
  douban_id: string | null // 豆瓣 ID
  imdb_id: string | null // IMDb ID
  overview: string | null // 剧情简介
  poster_path: string | null // 海报路径或 URL
  backdrop_path: string | null // 背景图路径或 URL
  vote_average: number | null // 评分
  number_of_seasons: number | null // 总季数
  number_of_episodes: number | null // 总集数
  seasons: SeasonInfo[] // 季列表（详情接口可携带分集）
  source: string // 数据源标识（tmdb / douban）
  genres: string[] // 类型列表
  runtime: number | null // 片长（分钟）
  status: string | null // 上映/播出状态
  tagline: string | null // 宣传语
}

/** 媒体条目的业务类型。  线上契约只使用英文 snake_case；中文别名仅在外部输入与 PT 标题识别边界 通过 MediaType::parse_input 归一，不进入持久化或 JSON 契约。 */
export type MediaType = 'movie' | 'tv' | 'music' | 'collection' | 'unknown'

/** 剧集的一季信息（列表与详情共用同一模型）。 */
export interface SeasonInfo {
  air_date: string | null // 播出日期
  episode_count: number | null // 该季集数
  name: string // 季名称
  overview: string | null // 简介
  poster_path: string | null // 海报路径或 URL
  season_number: number // 季序号
  vote_average: number | null // 评分
  id: number | null // 数据源内的季 ID
  episodes: EpisodeInfo[] // 分集列表（列表接口为空，详情接口填充）
}

/** 剧集的一集信息。 */
export interface EpisodeInfo {
  id: number | null // 数据源内的集 ID
  air_date: string | null // 播出日期
  episode_number: number | null // 集序号
  episode_type: string | null // 集类型（如 standard / finale）
  name: string // 集标题
  overview: string | null // 简介
  runtime: number | null // 时长（分钟）
  season_number: number | null // 所属季序号
  still_path: string | null // 剧照路径或 URL
  vote_average: number | null // 评分
}

/** 识别结果上下文：本地识别得到的元信息 + 最佳努力刮削得到的媒体信息。 */
export interface RecognizeContext {
  meta_info: MetaInfo // 本地识别结果（始终存在）
  media_info: MediaInfo | null // 刮削结果（无可用数据源或失败时为 None）
}

/** Recognised metadata for one media title or file path.  All textual fields default to an empty string and all numeric/optional fields default to None, so partial JSON documents deserialize cleanly. The media category defaults to unknown. */
export interface MetaInfo {
  type: MediaType // Strongly typed media category. Serialized as type using English snake_case.
  is_anime: boolean // Whether the title carries anime naming signals.
  cn_name: string // Chinese title.
  en_name: string // English (or romaji/kana) title.
  name: string // Preferred display name: Chinese when it is pure Chinese, otherwise English.
  original_name: string // Name parsed before custom-word replacements were applied.
  title: string // Original title/path handed to the recognizer.
  subtitle: string // Subtitle after custom-word replacements.
  year: string // Release year (four digits) when one was found.
  part: string // Part marker such as PartA.
  begin_season: number | null // First recognised season number.
  end_season: number | null // Last recognised season number for season ranges.
  season_list: number[] // Season numbers covered (bounded to MAX_LIST_ENTRIES).
  begin_episode: number | null // First recognised episode number.
  end_episode: number | null // Last recognised episode number for episode ranges.
  episode_list: number[] // Episode numbers covered (bounded to MAX_LIST_ENTRIES).
  total_episode: number | null // Total episode count when obvious.
  season: string // Display season such as S01 or S01-S02.
  episode: string // Display episode such as E01 or E13-E14.
  season_episode: string // Combined display string such as S01 E01.
  resource_type: string // Combined resource edition (resource_type + resource_effect).
  resource_effect: string // Resource effect such as HDR, HDRVivid, DoVi, 10bit.
  resource_pix: string // Resolution marker such as 1080p.
  video_encode: string // Video codec such as H265, x265 10bit.
  audio_encode: string // Audio codec such as AAC 2.0, DTS-HD MA 5.1.
  resource_team: string // Release group / fansub group.
  web_source: string // Streaming platform source such as Amazon.
  fps: number | null // Frames per second when explicitly tagged.
  apply_words: string[] // Custom word rules that actually changed the input.
  media_source: string | null // Unified media source (tmdb, bangumi, anilist).
  media_id: string | null // Native media id for MetaInfo::media_source.
  confidence: number // Recognition confidence in the range 0.0..=1.0.
  trace?: RecognitionTrace | null // Optional trace, only populated by *_with_trace entry points.
}

/** Bounded, optional explanation of how a result was produced. */
export interface RecognitionTrace {
  entries: TraceEntry[] // Ordered trace entries.
}

/** One explainable recognition step. */
export interface TraceEntry {
  rule: string // Name of the rule or heuristic that fired (e.g. year, custom_word).
  token: string // Matched token or value.
  field: string // Resulting field name.
  confidence: number // Confidence contributed by this step.
}

// ---- 响应：搜索 ----

/** 单条搜索结果上下文。  评分总分只存在于 score_breakdown.total，不再维护重复字段；可通过 SearchContext::score 读取（未评分时为 0）。 */
export interface SearchContext {
  meta_info: MetaInfo | null // 本地识别得到的元信息
  media_info: MediaInfo | null // 媒体信息；标题搜索为空，媒体搜索为目标媒体回填（站点间共享同一 Arc）
  torrent_info: TorrentInfo | null // 种子信息
  resource_source: string // 候选资源来源（search / rss / spider / unknown）
  match_source: string // 候选匹配来源（媒体来源枚举值 / title / unknown）
  candidate_recognized: boolean // 候选自身是否已经识别出有效媒体 ID
  media_info_is_target: boolean // 当前 media_info 是否为目标媒体回填
  match_status: string | null // 资源匹配状态（matched / rejected / candidate）
  match_reason: string | null // 资源匹配或未匹配的原因代码
  score_breakdown: ScoreBreakdown | null // 确定性评分明细；总分见 score_breakdown.total
}

/** 搜索种子信息。  不包含 site_cookie / site_ua：站点凭据只存在于 omni_storage::SiteRecord，绝不进入搜索结果或缓存。  Debug 为手写实现：enclosure / page_url 的查询参数值脱敏为 REDACTED，保留 URL 主体。 */
export interface TorrentInfo {
  site: number | null // 站点主键
  site_name: string | null // 站点名称
  site_priority: number // 站点搜索优先级（数值越小越靠前）
  title: string | null // 种子名称
  description: string | null // 种子副标题/描述
  media_source: string | null // 种子页面声明的媒体来源
  media_id: string | null // 媒体来源内的原生 ID
  enclosure: string | null // 种子下载链接
  page_url: string | null // 详情页面地址
  size: number // 种子包含的文件总大小（字节）
  seeders: number // 做种者数量
  peers: number // 下载者数量
  grabs: number // 完成者数量
  pubdate: string | null // 发布时间文本
  upload_factor: number | null // 上传统计倍率
  download_factor: number | null // 下载统计倍率（0 表示免费，0.5 表示半价）
  hit_and_run: boolean // 是否存在下载后做种义务（H&R）
  labels: string[] // 种子标签
  category: MediaType // 强类型种子分类
}

/** 确定性评分明细。  每个分量独立计分，total 为全部分量之和；reasons 按固定顺序记录 每个分量的来源与取值，便于解释与排序。 */
export interface ScoreBreakdown {
  resolution: number // 分辨率得分（2160p/4K > 1080p > 720p > SD）
  source: number // 片源得分（Remux > BluRay > WEB-DL > WEBRip > HDTV）
  hdr: number // HDR 得分（Dolby Vision > HDR10+ > HDR）
  language: number // 语言/字幕得分（中字/国语/粤语）
  promotion: number // 促销得分（2xFree > Free > 50% > 30% > normal）
  health: number // 健康度得分（log2(seeders + 1) 平滑加成；0 做种重罚）
  site_priority: number // 站点优先级得分（数值越小得分越高）
  hit_and_run: number // H&R 惩罚（有做种义务时为负）
  custom: number // 自定义加减分规则命中后的合计（无自定义规则时为 0）
  total: number // 全部分量之和（含自定义加减分）
  reasons: string[] // 逐分量解释（固定顺序）
}

/** 最近一次完整搜索的上下文（参数、结果、诊断）。 */
export interface SearchLastContext {
  params: unknown // 搜索请求参数 JSON
  results: SearchContext[] // 搜索最终结果
  diagnostics: SearchDiagnostics | null // 完整诊断快照（未完成搜索时为 None）
}

/** 与一次搜索结果绑定的诊断快照。 */
export interface SearchDiagnostics {
  version: number // 诊断契约版本（固定为 1）
  search_id: string // 本轮搜索的不透明标识
  scope: string // 诊断范围（search）
  searched_sites: SearchDiagnosticSite[] // 本次实际调度的来源（按完成顺序）
  stage_counts: SearchDiagnosticCounts // 当前处理范围的候选数与保留数
  rejection_reasons: SearchDiagnosticRejection[] // 有证据的资源拒绝原因与数量（按代码排序）
  warnings: SearchDiagnosticWarning[] // 规则适用性和来源状态警告
  site_timings: SearchDiagnosticTiming[] // 各站点请求耗时
}

/** 本次请求实际调度的来源事实。 */
export interface SearchDiagnosticSite {
  site_id: number | null // 站点主键
  site_name: string // 站点名称
  attempted: boolean // 是否实际发起过该来源请求（熔断冷却跳过时为 false）
  outcome: string // 来源结果：success / empty / error / cooldown / unknown
  raw_count: number // 来源报告的原始资源数
}

/** 当前页处理的候选与最终保留数量。 */
export interface SearchDiagnosticCounts {
  candidates: number // 来源返回并交给本次过滤匹配的候选数
  retained: number // 完成过滤、匹配与去重后的结果数
}

/** 有实际过滤证据的资源拒绝计数。 */
export interface SearchDiagnosticRejection {
  code: string // 稳定原因代码（如 site_filter / duplicate / title_mismatch）
  count: number // 该阶段排除的候选数
}

/** 配置适用性或来源请求警告（不计入资源拒绝数）。 */
export interface SearchDiagnosticWarning {
  code: string // 稳定警告代码（如 site_filter_invalid / provider_error）
  message?: string | null // 可选的安全摘要（绝不包含上游原始响应体/错误原文/凭据）
  site_id?: number | null // 相关站点主键
  site_name?: string | null // 相关站点名称
  rule_group?: string | null // 相关规则组名称（规则类警告使用）
  rule_ids?: string[] // 规则配置错误涉及的完整 ID（无相关 ID 时省略）
}

/** 单个站点的请求耗时事实。 */
export interface SearchDiagnosticTiming {
  site_id: number | null // 站点主键
  site_name: string // 站点名称
  elapsed_ms: number // 该站点请求耗时（毫秒，不含信号量排队时间）
  outcome: string // 来源结果（success / empty / error / cooldown）
}

/** 单页 SSE 的来源结果。 */
export interface SearchSourcePage {
  source: string // 不透明的来源标识，客户端不解析
  site_name: string | null // 站点名称
  site_page: number // 站点抓取页号（内部 0-based；公开 API 的 1-based page 在 server 层转换）
  can_continue: boolean // 是否允许继续请求（成功后翻页、失败后重试）
  error: string | null // 本页请求失败的安全错误码（如 timeout / http_error），不含上游原文
}

// ---- 响应：优先级方案 ----

/** API 响应视图：同时暴露强类型 rules 与持久化 rules_json。 */
export interface PriorityProfileView {
  id: number
  name: string
  description: string
  is_default: boolean
  rules: PriorityProfileRules
  rules_json: string
  created_at: number
  updated_at: number
}

/** 一套优先级方案的完整强类型规则（硬过滤 + 评分权重 + 自定义加减分）。 */
export interface PriorityProfileRules {
  filter: ResourceFilter // 硬过滤条件
  weights: ScoringWeights // 评分权重
  custom_rules: CustomScoreRule[] // 自定义加减分条目
}

/** 强类型资源硬过滤条件（零正则，全部 O(n) 线性匹配）。 */
export interface ResourceFilter {
  resolutions: string[] // 仅保留这些分辨率（白名单：2160p / 1080p / 720p / sd）
  exclude_resolutions: string[] // 排除这些分辨率
  video_sources: string[] // 仅保留这些片源（白名单：remux / bluray / web_dl / webrip / hdtv）
  exclude_video_sources: string[] // 排除这些片源
  hdr_formats: string[] // 仅保留这些 HDR 格式（白名单：dv / hdr10+ / hdr / sdr）
  exclude_hdr_formats: string[] // 排除这些 HDR 格式
  free_only: boolean // 仅保留免费种子（download_factor == 0.0）
  exclude_hr: boolean // 排除 H&R 种子
  min_seeders: number | null // 最小做种数
  min_size_gb: number | null // 最小体积（GB，0..=10000，有限数）
  max_size_gb: number | null // 最大体积（GB，0..=10000，有限数，且不小于最小体积）
  include_keywords: string[] // 命中任一关键词即保留（大小写不敏感字面量子串）
  exclude_keywords: string[] // 命中任一屏蔽词即排除（大小写不敏感字面量子串）
  site_ids: number[] | null // 仅保留这些站点主键（None 或空表示不限）
}

/** 可调评分权重（所有维度钳制在 -5000, 5000）。  默认值与旧版 scorer.rs 常量完全一致；反序列化时缺失字段自动使用默认值。 */
export interface ScoringWeights {
  resolution_2160: number // 2160p/4K 分辨率得分
  resolution_1080: number // 1080p 分辨率得分
  resolution_720: number // 720p 分辨率得分
  resolution_sd: number // SD（480p/576p/未知）分辨率得分
  source_remux: number // Remux 片源得分
  source_bluray: number // BluRay 片源得分
  source_web_dl: number // WEB-DL 片源得分
  source_webrip: number // WEBRip 片源得分
  source_hdtv: number // HDTV 片源得分
  hdr_dolby_vision: number // Dolby Vision 得分
  hdr10_plus: number // HDR10+ 得分
  hdr_base: number // HDR10/HDR 得分
  language_chinese_subs: number // 中文字幕得分
  language_mandarin: number // 国语（普通话）音轨得分
  language_cantonese: number // 粤语音轨得分
  promotion_2x_free: number // 2xFree 促销得分
  promotion_free: number // Free 促销得分
  promotion_50: number // 50% 促销得分
  promotion_30: number // 30% 促销得分
  health_zero_seeders: number // 零做种惩罚
  health_cap: number // 健康度加成上限
  hit_and_run: number // H&R 惩罚
  site_priority_base: number // 站点优先级基准分
  site_priority_step: number // 站点优先级每级扣分
  site_priority_floor: number // 站点优先级得分下限
}

/** 自定义加减分条目：pattern 命中标题/描述/制作组后叠加 delta。 */
export interface CustomScoreRule {
  label: string // 展示标签（≤ 48 字符）
  pattern: string // 大小写不敏感字面量子串（≤ 64 字符，绝不当作正则）
  delta: number // 命中后加减的分值（钳制到 -2000, 2000）
}

// ---- 响应：下载 ----

/** 实时下载分页结果（附离线下载器警告）。 */
export interface DownloadListResult {
  items: LiveDownload[] // 当前页条目
  total: number // 过滤后总数
  page: number // 当前页码
  page_size: number // 每页条数
  warnings: DownloaderWarning[] // 离线/失败下载器提示
}

/** 实时下载条目（下载器进度 + 持久化任务元信息）。 */
export interface LiveDownload {
  downloader_id: number // 下载器 ID
  downloader_name: string // 下载器名称
  info_hash: string // 规范 info hash
  title: string // 合并后的标题
  status: DownloadStatus // 归一化状态
  progress: number // 进度 0..=1
  download_speed: number // 下载速度
  upload_speed: number // 上传速度
  eta: number | null // 预计剩余秒数
  size_bytes: number // 总大小
  downloaded_bytes: number // 已下载字节
  save_path: string // 保存路径
  category: string | null // 分类
  tags: string[] // 标签
  ratio: number // 分享率
  seeds: number | null // 做种者数量
  peers: number | null // 下载者数量
  added_on: number | null // 添加时间
  completion_on: number | null // 完成时间
  error: string | null // 安全错误摘要
  download_limit: number | null // 下载限速
  upload_limit: number | null // 上传限速
  task_id: number | null // 持久化任务 ID（下载器存在但任务表无记录时为 None）
  user_id: number | null // 提交用户 ID（超级管理员视角可能为 None）
  site_id: number | null // 站点 ID
  site_name: string | null // 站点名称
  media_type: MediaType // 媒体类型
  media_source: string | null // 媒体数据源
  media_id: string | null // 数据源原生 ID
  season: number | null // 季号
  episodes: string | null // 集号文本
}

/** 实时下载列表中的离线/失败下载器提示。 */
export interface DownloaderWarning {
  downloader_id: number // 下载器 ID
  downloader_name: string // 下载器名称
  code: string // 机器可读错误码
  message: string // 安全提示文本
}

/** 下载任务状态。 */
export type DownloadStatus = 'queued' | 'downloading' | 'paused' | 'seeding' | 'completed' | 'failed' | 'deleted'

/** 下载任务记录。 */
export interface DownloadTaskRecord {
  id: number // 数据库自增主键
  downloader_id: number // 所属下载器主键
  user_id: number // 首次创建任务的用户主键（后续 upsert 不改变）
  info_hash: string // 规范小写 40/64 位十六进制 info hash
  title: string // 种子标题
  site_id: number | null // 来源站点主键；站点删除后置空
  site_name: string | null // 来源站点名称快照
  media_type: MediaType // 媒体类型
  media_source: string | null // 媒体来源（tmdb / douban）
  media_id: string | null // 来源媒体主键
  season: number | null // 季号
  episodes: string | null // 集数描述
  save_path: string | null // 保存路径
  category: string | null // 分类
  tags: string[] // 标签集合
  size_bytes: number // 种子总字节数
  status: DownloadStatus // 当前状态
  created_at: number // 创建时间（Unix 秒）
  updated_at: number // 最近修改时间（Unix 秒）
}

/** 提交下载结果（任务详情 + 是否重复）。 */
export interface DownloadSubmission extends DownloadTaskRecord {
  duplicate: boolean // 下载器返回重复种子（幂等成功）
}

/** 下载器配置记录。  password 在 Debug 与序列化输出中一律脱敏：非空值输出 "REDACTED"， None 或空串输出 null。 */
export interface DownloaderRecord {
  id: number // 数据库自增主键
  name: string // 下载器名称（全局不区分大小写唯一）
  kind: DownloaderKind // 下载器类型
  base_url: string // 下载器 WebUI / RPC 基地址
  username: string | null // 登录用户名
  password: string | null // 登录密码（静态加密；序列化时脱敏）
  default_save_path: string | null // 添加任务时的默认保存路径
  default_category: string | null // 添加任务时的默认分类
  default_tags: string[] // 添加任务时的默认标签集合
  is_default: boolean // 是否为全局默认下载器（全局至多一个）
  is_active: boolean // 是否启用
  timeout_secs: number // 单次请求超时秒数
  created_at: number // 创建时间（Unix 秒）
  updated_at: number // 最近修改时间（Unix 秒）
}

/** 下载器类型。 */
export type DownloaderKind = 'qbittorrent' | 'transmission'

// ---- 响应：追更 ----

/** 订阅记录。 */
export interface SubscriptionRecord {
  id: number // 数据库自增主键
  user_id: number // 所属用户主键
  title: string // 媒体标题
  media_type: MediaType // 媒体类型（movie / tv）
  media_source: string // 媒体数据源（tmdb / douban）
  media_id: string // 数据源原生 ID
  year: number | null // 年份
  season: number | null // 季号（电影为 None）
  total_episodes: number | null // 可选总集数（用于判断剧集自动完结）
  downloaded_episodes: number[] // 已下载集数（去重、升序）
  quality_filter: string | null // 画质过滤表达式（可选）
  resolution_filter: string | null // 分辨率过滤表达式（可选）
  site_ids: number[] // 限定站点 ID（空表示全部启用站点）
  downloader_id: number | null // 指定下载器（None 使用默认启用下载器）
  save_path: string | null // 保存路径
  priority_profile_id: number | null // 绑定的资源优先级方案（None 使用全局默认方案）
  status: SubscriptionStatus // 当前状态
  check_interval_secs: number // 检查间隔（秒，300..=604800）
  last_checked_at: number | null // 上次检查时间（Unix 秒）
  next_check_at: number // 下次检查时间（Unix 秒）
  last_error: string | null // 上次检查的安全错误摘要
  created_at: number // 创建时间（Unix 秒）
  updated_at: number // 最近修改时间（Unix 秒）
}

/** 订阅状态。 */
export type SubscriptionStatus = 'active' | 'paused' | 'completed'

/** 单次订阅检查结果。 */
export interface SubscriptionCheckResult {
  subscription: SubscriptionRecord // 检查后的订阅记录（已落库）
  checked: boolean // 是否实际执行了检查（已完结的订阅为 false）
  library_hit: boolean // 是否命中媒体库已有条目（命中后自动完结并跳过推种）
  submitted: boolean // 是否成功提交了下载
  torrent_title: string | null // 被选中种子的标题（若提交成功）
  info_hash: string | null // 被选中种子的 info hash（若提交成功）
  new_episodes: number[] // 本次新覆盖的集号
  completed: boolean // 订阅是否已完结
  message: string // 人类可读的结果摘要（submitted / no_candidates / library_present 等）
}

// ---- 响应：入库 ----

/** 转移记录。 */
export interface TransferRecord {
  id: number // 数据库自增主键
  user_id: number | null // 触发用户（watcher 自动转移或用户删除后为 None）
  watch_directory_id: number | null // 监控目录（删除后置空）
  source_path: string // 源文件路径（规范路径）
  target_path: string // 目标文件路径
  transfer_mode: TransferMode // 转移方式
  status: TransferStatus // 当前状态
  media_type: MediaType | null // 识别出的媒体类型
  media_source: string | null // 媒体数据源（tmdb / douban）
  media_id: string | null // 数据源原生 ID
  title: string | null // 媒体标题
  year: number | null // 年份
  season: number | null // 季号
  episode: number | null // 集号
  file_size: number // 源文件字节数
  nfo_written: boolean // 是否写入 NFO
  artwork_written: boolean // 是否写入封面/背景图
  error_message: string | null // 失败原因的安全摘要（绝不包含凭据）
  created_at: number // 创建时间（Unix 秒）
  updated_at: number // 最近修改时间（Unix 秒）
}

/** 文件转移方式。 */
export type TransferMode = 'hardlink' | 'symlink' | 'copy' | 'move'

/** 转移记录状态。 */
export type TransferStatus = 'pending' | 'completed' | 'skipped' | 'failed' | 'rolled_back'

/** 监控目录配置记录。 */
export interface WatchDirectoryRecord {
  id: number // 数据库自增主键
  name: string // 名称（全局不区分大小写唯一）
  source_dir: string // 源目录（绝对路径）
  target_dir: string // 目标目录（绝对路径）
  transfer_mode: TransferMode // 转移方式
  media_type: MediaType | null // 可选的媒体类型限制（movie / tv）
  rename_template: string | null // 可选安全重命名模板
  overwrite_mode: OverwriteMode // 覆写策略
  scrape_nfo: boolean // 是否写入 NFO
  download_artwork: boolean // 是否下载封面/背景图
  auto_refresh_media_servers: boolean // 转移完成后是否自动刷新媒体服务器
  is_active: boolean // 是否启用（仅启用的目录会被 watcher 监听）
  created_at: number // 创建时间（Unix 秒）
  updated_at: number // 最近修改时间（Unix 秒）
}

/** 目标文件已存在时的覆写策略。 */
export type OverwriteMode = 'skip' | 'overwrite_larger' | 'overwrite'

// ---- 响应：站点和媒体服务器 ----

/** 站点配置记录。  rss / cookie / apikey / token 在 Debug 与序列化输出中一律脱敏。 */
export interface SiteRecord {
  id: number // 数据库自增主键
  name: string // 站点名称
  domain: string // 归一化后的站点域名键
  url: string // 站点访问地址
  priority: number // 搜索优先级，数值越小越靠前
  rss: string | null // RSS 地址；序列化时脱敏
  cookie: string | null // 登录 Cookie；序列化时脱敏
  ua: string | null // 请求使用的 User-Agent
  apikey: string | null // 接口认证 API Key；序列化时脱敏
  token: string | null // 接口认证令牌；序列化时脱敏
  filter: string | null // 站点过滤规则
  note: unknown | null // 附加配置 JSON（解析器 schema、选择器等）
  limit_interval: number | null // 流控统计窗口长度（秒）
  limit_count: number | null // 流控窗口内允许的最大请求数
  limit_seconds: number | null // 相邻请求的最小间隔（秒）
  timeout: number // 单次站点请求的超时秒数
  is_active: boolean // 是否启用
  updated_at: number // 最近修改时间（Unix 秒）
}

/** 站点请求成功率与耗时统计记录。 */
export interface SiteStatisticRecord {
  domain: string // 归一化域名键
  success: number // 成功次数
  fail: number // 失败次数
  seconds: number // 最近样本的平均耗时（秒，四舍五入，存在正耗时样本时至少为 1）
  last_state: number // 最后一次访问状态：0 成功，1 失败
  updated_at: number // 最后访问时间（Unix 秒）
  note: unknown | null // 最近至多 MAX_STAT_SAMPLES 个耗时样本：样本键 -> elapsed_ms
}

/** 媒体服务器配置记录。  api_key 在 Debug 与序列化输出中一律脱敏：非空值输出 "REDACTED"， None 或空串输出 null。 */
export interface MediaServerRecord {
  id: number // 数据库自增主键
  name: string // 名称（全局不区分大小写唯一）
  kind: MediaServerKind // 服务器类型
  base_url: string // 服务器基地址
  api_key: string | null // API Key（静态加密；序列化时脱敏）
  is_active: boolean // 是否启用
  timeout_secs: number // 单次请求超时秒数（1..=120）
  created_at: number // 创建时间（Unix 秒）
  updated_at: number // 最近修改时间（Unix 秒）
}

/** 媒体服务器类型。 */
export type MediaServerKind = 'emby' | 'jellyfin' | 'plex'

// ---- 响应：音乐 ----

/** 归一化音乐搜索响应。 */
export interface MusicSearchResponse {
  source: string // 数据源名称
  kind: string // 搜索类型
  query: string // 原始查询
  total: number // 命中总数（可能大于本次返回条数）
  items: MusicSearchItem[] // 结果列表
}

/** 归一化音乐搜索结果项。 */
export interface MusicSearchItem {
  mbid: string // MusicBrainz ID
  title: string // 标题/名称
  artist: string | null // 艺术家
  album: string | null // 专辑/发行版
  year: number | null // 年份
  duration_secs: number | null // 时长（秒）
  score: number | null // 相关度分数
  kind: string // 结果类型
}

/** 归一化发行版详情。 */
export interface MusicRelease {
  mbid: string // 发行版 MBID
  title: string // 标题
  artist: string | null // 艺术家
  date: string | null // 发行日期
  status: string | null // 状态
  country: string | null // 国家/地区
  labels: string[] // 厂牌列表
  tracks: MusicReleaseTrack[] // 曲目列表
}

/** 发行版曲目。 */
export interface MusicReleaseTrack {
  id: string | null // 录音 MBID
  title: string // 曲目标题
  artist: string | null // 曲目艺术家
  number: string | null // 曲目编号
  position: string | null // 碟内位置
  duration_secs: number | null // 时长（秒）
}

/** 扫描到的单个音频文件。 */
export interface ScannedAudioFile {
  path: string // 规范化后的绝对路径
  relative_path: string // 相对扫描根的路径（/ 分隔）
  size_bytes: number // 文件大小（字节）
  tags: MusicTag // 标签快照；读取失败时为默认值
  tag_read_error: string | null // 标签读取失败原因（成功时为 None）
}

/** 音频标签快照。 */
export interface MusicTag {
  title: string | null // 标题
  artist: string | null // 艺术家
  album: string | null // 专辑
  album_artist: string | null // 专辑艺术家
  track: number | null // 音轨号
  disc: number | null // 碟号
  year: number | null // 年份
  genre: string | null // 流派
  duration_secs: number | null // 时长（秒）
  bitrate_kbps: number | null // 音频码率（kbps）
  sample_rate_hz: number | null // 采样率（Hz）
  has_cover: boolean // 是否包含封面
}

/** 整理结果。 */
export interface OrganizeResult {
  source: string // 规范化后的源路径
  target: string // 规范化后的目标路径
  mode: string // 使用的模式
  bytes: number // 文件字节数
  fallback: boolean // 是否触发了跨盘/失败回退
}

// ---- 响应：控制中心 ----

/** 模块脱敏视图（绝不输出明文凭据）。 */
export interface ModuleView {
  id: string
  enabled: boolean
  config: unknown
  config_keys: string[]
  has_config: boolean
  has_secret: boolean
  interval_secs: number
  last_run_at: number | null
  last_status: string | null
  last_summary: string | null
  updated_at: number
}

export interface ModuleRunResponse extends ModuleRunOutcome {
  module: ModuleView
}

/** 一次模块运行的结果（摘要绝不含凭据）。 */
export interface ModuleRunOutcome {
  id: string // 模块 ID
  status: string // ok 或 error
  summary: string // 安全摘要（≤512 字节）
}

export interface NotificationView {
  id: number
  name: string
  kind: NotificationKind
  config: unknown
  config_keys: string[]
  has_secret: boolean
  events: string[]
  enabled: boolean
  created_at: number
  updated_at: number
}

/** 通知渠道类型。 */
export type NotificationKind = 'telegram' | 'wecom' | 'bark' | 'webhook'

export interface WebhookView {
  id: number
  name: string
  url: string
  has_secret: boolean
  events: string[]
  enabled: boolean
  timeout_secs: number
  created_at: number
  updated_at: number
}

/** 单次 Webhook 投递结果。 */
export interface WebhookDeliveryResult {
  ok: boolean // 是否成功（2xx）
  attempts: number // 实际尝试次数（1..=3）
  status: number | null // 最后一次 HTTP 状态码（若可获取）
  message: string // 脱敏后的结果/错误摘要
}

/** MCP API Key 记录（key_hash 永不参与序列化输出）。 */
export interface McpApiKeyRecord {
  id: number // 主键
  user_id: number // 所属用户
  name: string // 用户可读名称
  key_prefix: string // 明文密钥的固定前缀，仅用于展示与识别
  scopes: string[] // 已授予的 Scope 字符串列表（解析为强类型枚举由调用方完成）
  is_active: boolean // 是否启用
  expires_at: number | null // 过期时间（Unix 秒，None 永不过期）
  last_used_at: number | null // 最近一次成功认证时间（Unix 秒）
  created_at: number // 创建时间（Unix 秒）
  updated_at: number // 最近修改时间（Unix 秒）
}

export interface CreatedMcpKeyResponse extends McpApiKeyRecord {
  raw_key: string
}

/** MCP 审计日志记录。 */
export interface McpAuditRecord {
  id: number // 主键
  key_id: number | null // 关联 Key（Key 被删除后为 None）
  user_id: number | null // 关联用户（用户被删除后为 None）
  method: string // JSON-RPC 方法名或认证阶段标记
  tool_name: string | null // 工具名（仅 tools/call 时提供）
  status: string // 结果状态：ok / denied / error
  error_code: string | null // 机器可读错误码（成功时为 None）
  duration_ms: number // 耗时毫秒
  authenticated: boolean // 请求是否通过认证（配额隔离依据）
  created_at: number // 创建时间（Unix 秒）
}

/** 目录扫描结果。 */
export interface MusicScanResult {
  root: string // 规范化后的扫描根
  files: ScannedAudioFile[] // 扫描到的音频文件（最多 MAX_SCAN_FILES 个）
  total_files: number // 实际返回的文件数
  truncated: boolean // 是否因达到单次上限而截断
  skipped: number // 跳过的非音频/符号链接/越界条目数
  tag_text_bytes: number // 已纳入结果的标签文本总字节数（受 2 MiB 硬预算约束）
}

/** 一次主动扫描的统计结果。 */
export interface WatchScanResult {
  watch_directory_id: number // 监控目录主键
  scanned: number // 发现并尝试转移的媒体文件数
  completed: number // 成功转移数
  skipped: number // 因覆写策略跳过数
  failed: number // 失败数（含参数/安全校验失败）
  truncated: boolean // 是否因目录项/深度上限而截断
}

// ---- 响应：普通成员拿到的精简列表、连接测试 ----
// /sites、/downloaders、/media-servers 对管理员返回完整记录，对普通成员只返回下面这几个字段。

/** 普通成员可见的站点选项。 */
export interface SiteOption {
  id: number
  name: string
  is_active: boolean
}

/** 普通成员可见的下载器选项（只含已启用的）。 */
export interface DownloaderOption {
  id: number
  name: string
  kind: DownloaderKind
  is_default: boolean
}

/** 普通成员可见的媒体服务器选项（只含已启用的）。 */
export interface MediaServerOption {
  id: number
  name: string
  kind: MediaServerKind
}

/** POST /sites/{id}/test */
export interface SiteTestResult {
  ok: boolean
  status_code: number | null
  elapsed_ms: number
  message: string
}

/** POST /downloaders/{id}/test */
export interface DownloaderTestResult {
  ok: boolean
  kind: DownloaderKind
  version: string | null // 失败时为 null
  elapsed_ms: number
  message: string
}

/** POST /media-servers/{id}/test */
export interface MediaServerTestResult {
  ok: boolean
  kind: MediaServerKind
  server_name: string | null
  version: string | null
  elapsed_ms: number
  message: string
}

/** POST /notifications/{id}/test，发送失败时也是 200，看 ok。 */
export interface NotificationTestResult {
  ok: boolean
  message: string
}

/** GET /system/info */
export interface SystemInfo {
  name: string
  version: string
  initialized: boolean
}

/** GET /system/settings/{key} */
export interface SystemSetting {
  key: string
  value: unknown // 敏感项是脱敏后的内容
  sensitive: boolean
  configured: boolean
}

/** GET /system/settings */
export interface SystemSettingList {
  items: SystemSetting[]
}

// ---- 播放时自动限速 ----

/** KiB 字段都是所有下载器合计；0 表示不限。 */
export interface PlaybackThrottleConfig {
  enabled: boolean
  total_upload_kib: number
  wan_safety_factor: number
  min_upload_floor_kib: number
  lan_download_limit_kib: number
  cooldown_secs: number
  /** 空数组表示全部启用的下载器。 */
  downloader_ids: number[]
  updated_at: number
}

export type PlaybackThrottlePatch = Partial<Omit<PlaybackThrottleConfig, 'updated_at'>>

export interface PlaybackThrottleDirection {
  baseline_limit_bytes: number | null
  baseline_limit_enabled: boolean | null
  applied_limit_bytes: number | null
  observed_bps: number | null
  verification_ok: boolean | null
  diagnostic: string | null
}

export interface PlaybackThrottleDownloader {
  downloader_id: number
  name: string
  kind: DownloaderKind
  active: boolean
  upload: PlaybackThrottleDirection
  download: PlaybackThrottleDirection
}

/** GET /system/playback-throttle */
export interface PlaybackThrottleStatus {
  config: PlaybackThrottleConfig
  wan_sessions: number
  lan_sessions: number
  wan_total_bitrate_bps: number
  restore_pending_secs: number | null
  downloaders: PlaybackThrottleDownloader[]
}

/** POST /system/playback-throttle/preflight */
export interface PlaybackThrottleCheck {
  downloader_id: number
  name: string
  kind: DownloaderKind
  ok: boolean
  utp_rate_limited: boolean | null
  tcp_overhead_limited: boolean | null
}

// ---- 请求体（可省略的字段带 ?；PATCH 里传 null 是清空，不传是不改） ----

export interface InitializationRequest {
  username: string
  password: string
  confirm_password: string
  api_key: string
}

export interface LoginRequest {
  username: string
  password: string
}

export interface UserCreateRequest {
  name: string
  email?: string | null
  password?: string | null
  is_active?: boolean | null
  is_superuser?: boolean | null
  avatar?: string | null
  is_otp?: boolean | null
}

export interface UserPatchRequest {
  name?: string | null
  email?: string | null
  password?: string | null
  is_active?: boolean | null
  is_superuser?: boolean | null
  avatar?: string | null
  is_otp?: boolean | null
}

export interface SubscriptionCreateRequest {
  title: string
  media_type: MediaType
  media_source: string
  media_id: string
  year?: number | null
  season?: number | null
  total_episodes?: number | null
  quality_filter?: string | null
  resolution_filter?: string | null
  site_ids?: number[] | null
  downloader_id?: number | null
  save_path?: string | null
  priority_profile_id?: number | null
  status?: SubscriptionStatus | null
  check_interval_secs?: number | null
}

export interface SubscriptionPatchRequest {
  title?: string | null
  media_type?: MediaType | null
  media_source?: string | null
  media_id?: string | null
  year?: number | null
  season?: number | null
  total_episodes?: number | null
  downloaded_episodes?: number[] | null
  quality_filter?: string | null
  resolution_filter?: string | null
  site_ids?: number[] | null
  downloader_id?: number | null
  save_path?: string | null
  priority_profile_id?: number | null
  status?: SubscriptionStatus | null
  check_interval_secs?: number | null
}

export interface DownloadCreateRequest {
  enclosure?: string | null
  torrent_cache?: string | null
  site_id?: number | null
  downloader_id?: number | null
  media_type?: string | null
  media_source?: string | null
  media_id?: string | null
  season?: number | null
  episodes?: string | null
  title?: string | null
  save_path?: string | null
  category?: string | null
  tags?: string[] | null
  paused?: boolean | null
  ratio_limit?: number | null
  seeding_time_limit?: number | null
  download_limit?: number | null
  upload_limit?: number | null
}

export interface DownloadUpdateRequest {
  download_limit?: number | null
  upload_limit?: number | null
  category?: string | null
  tags?: string[] | null
  save_path?: string | null
  ratio_limit?: number | null
  seeding_time_limit?: number | null
}

export interface TransferRunRequest {
  watch_directory_id: number
  source_path: string
}

export interface WatcherCreateRequest {
  name: string
  source_dir: string
  target_dir: string
  transfer_mode?: TransferMode | null
  media_type?: MediaType | null
  rename_template?: string | null
  overwrite_mode?: OverwriteMode | null
  scrape_nfo?: boolean | null
  download_artwork?: boolean | null
  auto_refresh_media_servers?: boolean | null
  is_active?: boolean | null
}

export interface WatcherPatchRequest {
  name?: string | null
  source_dir?: string | null
  target_dir?: string | null
  transfer_mode?: TransferMode | null
  media_type?: MediaType | null
  rename_template?: string | null
  overwrite_mode?: OverwriteMode | null
  scrape_nfo?: boolean | null
  download_artwork?: boolean | null
  auto_refresh_media_servers?: boolean | null
  is_active?: boolean | null
}

export interface PriorityProfileCreateRequest {
  name: string
  description?: string | null
  is_default?: boolean | null
  rules?: PriorityProfileRules | null
  rules_json?: string | null
}

export interface PriorityProfilePatchRequest {
  name?: string | null
  description?: string | null
  is_default?: boolean | null
  rules?: PriorityProfileRules | null
  rules_json?: string | null
}

export interface SiteCreateRequest {
  name: string
  domain: string
  url: string
  priority?: number | null
  rss?: string | null
  cookie?: string | null
  ua?: string | null
  apikey?: string | null
  token?: string | null
  filter?: string | null
  note?: unknown | null
  limit_interval?: number | null
  limit_count?: number | null
  limit_seconds?: number | null
  timeout?: number | null
  is_active?: boolean | null
}

export interface SitePatchRequest {
  name?: string | null
  domain?: string | null
  url?: string | null
  priority?: number | null
  rss?: string | null
  cookie?: string | null
  ua?: string | null
  apikey?: string | null
  token?: string | null
  filter?: string | null
  note?: unknown | null
  limit_interval?: number | null
  limit_count?: number | null
  limit_seconds?: number | null
  timeout?: number | null
  is_active?: boolean | null
}

export interface SiteCookieRequest {
  cookie?: string | null
  ua?: string | null
}

export interface DownloaderCreateRequest {
  name: string
  kind: DownloaderKind
  base_url: string
  username?: string | null
  password?: string | null
  default_save_path?: string | null
  default_category?: string | null
  default_tags?: string[] | null
  is_default?: boolean | null
  is_active?: boolean | null
  timeout_secs?: number | null
}

export interface DownloaderPatchRequest {
  name?: string | null
  kind?: DownloaderKind | null
  base_url?: string | null
  username?: string | null
  password?: string | null
  default_save_path?: string | null
  default_category?: string | null
  default_tags?: string[] | null
  is_default?: boolean | null
  is_active?: boolean | null
  timeout_secs?: number | null
}

export interface MediaServerCreateRequest {
  name: string
  kind: MediaServerKind
  base_url: string
  api_key?: string | null
  is_active?: boolean | null
  timeout_secs?: number | null
}

export interface MediaServerPatchRequest {
  name?: string | null
  kind?: MediaServerKind | null
  base_url?: string | null
  api_key?: string | null
  is_active?: boolean | null
  timeout_secs?: number | null
}

export interface MusicScanRequest {
  path: string
  max_files?: number | null
}

export interface MusicTagRequest {
  path: string
  tags?: MusicTagPatch | null
  title?: string | null
  artist?: string | null
  album?: string | null
  album_artist?: string | null
  track?: number | null
  disc?: number | null
  year?: number | null
  genre?: string | null
}

/** 标签写回补丁；None 保持原值，空字符串或 0 表示清除该字段。 */
export interface MusicTagPatch {
  title: string | null // 标题
  artist: string | null // 艺术家
  album: string | null // 专辑
  album_artist: string | null // 专辑艺术家
  track: number | null // 音轨号；0 清除
  disc: number | null // 碟号；0 清除
  year: number | null // 年份；0 清除
  genre: string | null // 流派
}

export interface MusicOrganizeRequest {
  source: string
  target_dir: string
  mode: OrganizeMode
  filename?: string | null
}

/** 文件整理模式。 */
export type OrganizeMode = 'hardlink' | 'symlink' | 'copy' | 'move'

export interface ModulePatchRequest {
  enabled?: boolean | null
  config?: unknown | null
  interval_secs?: number | null
}

export interface NotificationCreateRequest {
  name: string
  kind: NotificationKind
  config: unknown
  events?: string[]
  enabled?: boolean
}

export interface NotificationPatchRequest {
  name?: string | null
  kind?: NotificationKind | null
  config?: unknown | null
  events?: string[] | null
  enabled?: boolean | null
}

export interface WebhookCreateRequest {
  name: string
  url: string
  secret?: string | null
  events?: string[]
  enabled?: boolean
  timeout_secs?: number
}

export interface WebhookPatchRequest {
  name?: string | null
  url?: string | null
  secret?: string | null
  events?: string[] | null
  enabled?: boolean | null
  timeout_secs?: number | null
}

export interface CreateMcpKeyRequest {
  name: string
  scopes?: string[] | null
  expires_at?: number | null
  expires_in_days?: number | null
}

// ---- 通用外壳 ----
export interface Page<T> {
  items: T[]
  total: number
  page: number // 从 1 开始
  page_size: number // 默认 20，最大 200
}

export interface ApiErrorBody {
  code: string
  message: string
  details?: { location: string[]; message: string; error_type: string }[]
}

export interface TokenResponse {
  access_token: string
  token_type: 'Bearer'
  expires_in: number // 秒
  user: User
}

/** 流式搜索 data: 里的 JSON。事件顺序：start，然后每个站点一条 site 和一条 result，最后 done 或 error。 */
export type SearchStreamEvent =
  | { type: 'start'; search_id: string; scope: string; total_sites: number }
  | { type: 'site'; page: SearchSourcePage; elapsed_ms: number; raw_count: number }
  | { type: 'result'; site: SearchSourcePage; results: SearchContext[]; diagnostics: SearchDiagnostics }
  | { type: 'done'; search_id: string; results: SearchContext[]; diagnostics: SearchDiagnostics }
  | { type: 'error'; code: string; message: string }

// ---- 前端补充类型（第 3 步） ----

/** GET /system/metrics：只读进程指标。rss_bytes 在非 Linux 平台为 null。 */
export interface SystemMetricsResponse {
  rss_bytes: number | null
  uptime_secs: number
  version: string
}

/** GET /health/live 与 GET /health/ready 的成功响应。 */
export interface HealthResponse {
  status: string
}

/** 单条校验问题（422 details 的条目）。 */
export type ApiErrorDetail = {
  location: string[]
  message: string
  error_type: string
}

/** 按字段名归并后的 422 校验错误；键为去掉 body/query/path 前缀后的 location 路径。 */
export type FieldErrors = Record<string, string>

/** 通用分页查询参数（页码从 1 开始）。 */
export interface PageQuery {
  page?: number
  page_size?: number
}

/** GET /media/search 查询参数。 */
export interface MediaSearchParams {
  title: string
  media_type?: MediaType
  page?: number
  page_size?: number
  sources?: string
}

/** GET /media/recognize 查询参数。 */
export interface MediaRecognizeParams {
  title: string
  subtitle?: string
  custom_words?: string
  sources?: string
}

/** GET /media/recognize-path 查询参数。 */
export interface MediaRecognizePathParams {
  path: string
  custom_words?: string
  sources?: string
}

/** GET /subscriptions 查询参数。 */
export interface SubscriptionListQuery extends PageQuery {
  status?: SubscriptionStatus
  media_type?: MediaType
}

/** GET /downloads 查询参数。 */
export interface DownloadListQuery extends PageQuery {
  downloader_id?: number
  status?: DownloadStatus
}

/** GET /transfers 查询参数。 */
export interface TransferListQuery extends PageQuery {
  status?: TransferStatus
}

/** GET /search/title 查询参数（与后端 TitleSearchParams 对齐，多余字段会被拒绝）。 */
export interface SearchTitleParams {
  keyword: string
  media_type?: MediaType
  page?: number
  page_size?: number
  source_page?: number
  sites?: number[] | string
  include_candidates?: boolean
  profile_id?: number
  resolution?: string
  exclude_resolution?: string
  source?: string
  exclude_source?: string
  hdr?: string
  exclude_hdr?: string
  free_only?: boolean
  exclude_hr?: boolean
  min_seeders?: number
  min_size_gb?: number
  max_size_gb?: number
  include?: string
  exclude?: string
  sort_by?: 'score' | 'seeders' | 'size' | 'pubdate'
  sort_order?: 'asc' | 'desc'
}

/** GET /search/media/{source}/{id} 查询参数（与后端 MediaSearchParams 对齐）。 */
export interface SearchMediaParams {
  media_type?: MediaType
  area?: 'title' | 'imdbid'
  season?: number
  page?: number
  page_size?: number
  source_page?: number
  sites?: number[] | string
  include_candidates?: boolean
  profile_id?: number
  resolution?: string
  exclude_resolution?: string
  source?: string
  exclude_source?: string
  hdr?: string
  exclude_hdr?: string
  free_only?: boolean
  exclude_hr?: boolean
  min_seeders?: number
  min_size_gb?: number
  max_size_gb?: number
  include?: string
  exclude?: string
  sort_by?: 'score' | 'seeders' | 'size' | 'pubdate'
  sort_order?: 'asc' | 'desc'
}

/** GET /search/last 查询参数：在最近一次搜索的缓存结果上按方案 + 临时筛选重算。 */
export interface SearchLastParams {
  page?: number
  page_size?: number
  profile_id?: number
  resolution?: string
  exclude_resolution?: string
  source?: string
  exclude_source?: string
  hdr?: string
  exclude_hdr?: string
  free_only?: boolean
  exclude_hr?: boolean
  min_seeders?: number
  min_size_gb?: number
  max_size_gb?: number
  include?: string
  exclude?: string
  sites?: string
  sort_by?: 'score' | 'seeders' | 'size' | 'pubdate'
  sort_order?: 'asc' | 'desc'
}

/** 管理员看到完整记录，普通成员看到选项；两者都满足这个最小结构。 */
export interface DownloaderChoice {
  id: number
  name: string
  kind: DownloaderKind
  is_default: boolean
  is_active?: boolean
}
