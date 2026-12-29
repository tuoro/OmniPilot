use serde::{Deserialize, Serialize};

/// 媒体搜索结果分页容器。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchPage {
    /// 当前页码（从 1 开始）。
    #[serde(default)]
    pub page: u32,
    /// 总页数。
    #[serde(default)]
    pub total_pages: u32,
    /// 总结果数。
    #[serde(default)]
    pub total_results: u32,
    /// 当前页的媒体列表。
    #[serde(default)]
    pub results: Vec<MediaInfo>,
}

/// 统一的媒体信息模型（TMDB / 豆瓣等数据源归一化后的结果）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaInfo {
    /// 媒体类型：`电影` / `电视剧`（序列化为 JSON 字段 `"type"`）。
    #[serde(rename = "type")]
    pub media_type: String,
    /// 标题（数据源本地化标题）。
    pub title: String,
    /// 外文/原始标题。
    pub en_title: Option<String>,
    /// 年份（4 位数字字符串）。
    pub year: Option<String>,
    /// TMDB ID。
    pub tmdb_id: Option<u64>,
    /// 豆瓣 ID。
    pub douban_id: Option<String>,
    /// IMDb ID。
    pub imdb_id: Option<String>,
    /// 剧情简介。
    pub overview: Option<String>,
    /// 海报路径或 URL。
    pub poster_path: Option<String>,
    /// 背景图路径或 URL。
    pub backdrop_path: Option<String>,
    /// 评分。
    pub vote_average: Option<f64>,
    /// 总季数。
    pub number_of_seasons: Option<u32>,
    /// 总集数。
    pub number_of_episodes: Option<u32>,
    /// 季列表。
    pub seasons: Vec<SeasonInfo>,
    /// 数据源标识（`tmdb` / `douban`）。
    pub source: String,
    /// 类型列表。
    pub genres: Vec<String>,
    /// 片长（分钟）。
    pub runtime: Option<u32>,
    /// 上映/播出状态。
    pub status: Option<String>,
    /// 宣传语。
    pub tagline: Option<String>,
    /// 媒体来源标识（由调用方按需填写）。
    pub media_source: Option<String>,
    /// 媒体来源内的 ID（由调用方按需填写）。
    pub media_id: Option<String>,
    /// 原始标题。
    pub original_title: Option<String>,
}

/// 剧集的一季信息。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeasonInfo {
    /// 播出日期。
    pub air_date: Option<String>,
    /// 该季集数。
    pub episode_count: Option<u32>,
    /// 季名称。
    pub name: String,
    /// 简介。
    pub overview: Option<String>,
    /// 海报路径或 URL。
    pub poster_path: Option<String>,
    /// 季序号。
    pub season_number: u32,
    /// 评分。
    pub vote_average: Option<f64>,
    /// 数据源内的季 ID。
    pub id: Option<u64>,
    /// 分集列表（详情接口可能为空）。
    pub episodes: Vec<EpisodeInfo>,
}

/// 剧集的一集信息。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EpisodeInfo {
    /// 数据源内的集 ID。
    pub id: Option<u64>,
    /// 播出日期。
    pub air_date: Option<String>,
    /// 集序号。
    pub episode_number: Option<u32>,
    /// 集类型（如 `standard` / `finale`）。
    pub episode_type: Option<String>,
    /// 集标题。
    pub name: String,
    /// 简介。
    pub overview: Option<String>,
    /// 时长（分钟）。
    pub runtime: Option<u32>,
    /// 所属季序号。
    pub season_number: Option<u32>,
    /// 剧照路径或 URL。
    pub still_path: Option<String>,
    /// 评分。
    pub vote_average: Option<f64>,
}

/// 单季详情（季信息 + 分集列表）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeasonDetail {
    /// 数据源内的季 ID。
    pub id: Option<u64>,
    /// 播出日期。
    pub air_date: Option<String>,
    /// 季名称。
    pub name: String,
    /// 简介。
    pub overview: Option<String>,
    /// 海报路径或 URL。
    pub poster_path: Option<String>,
    /// 季序号。
    pub season_number: u32,
    /// 评分。
    pub vote_average: Option<f64>,
    /// 分集列表。
    pub episodes: Vec<EpisodeInfo>,
}

/// 识别结果上下文：本地识别得到的元信息 + 最佳努力刮削得到的媒体信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecognizeContext {
    /// 本地识别结果（始终存在）。
    pub meta_info: mp_meta::MetaInfo,
    /// 刮削结果（无可用数据源或失败时为 `None`）。
    pub media_info: Option<MediaInfo>,
}
