use omni_core::MediaType;
use serde::{Deserialize, Serialize};

fn default_page() -> u32 {
    1
}

/// 媒体搜索结果分页容器（1-based）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchPage {
    /// 当前页码（从 1 开始）。
    #[serde(default = "default_page")]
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

impl Default for SearchPage {
    fn default() -> Self {
        Self {
            page: 1,
            total_pages: 0,
            total_results: 0,
            results: Vec::new(),
        }
    }
}

/// 统一的媒体信息模型（TMDB / 豆瓣等数据源归一化后的结果）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaInfo {
    /// 强类型媒体类型（序列化为 JSON 字段 `"type"`，英文 snake_case）。
    #[serde(rename = "type")]
    pub media_type: MediaType,
    /// 标题（数据源本地化标题）。
    pub title: String,
    /// 原始/外文标题。
    pub original_title: Option<String>,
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
    /// 季列表（详情接口可携带分集）。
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
}

/// 剧集的一季信息（列表与详情共用同一模型）。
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
    /// 分集列表（列表接口为空，详情接口填充）。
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

/// 识别结果上下文：本地识别得到的元信息 + 最佳努力刮削得到的媒体信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecognizeContext {
    /// 本地识别结果（始终存在）。
    pub meta_info: omni_meta::MetaInfo,
    /// 刮削结果（无可用数据源或失败时为 `None`）。
    pub media_info: Option<MediaInfo>,
}

#[cfg(test)]
mod tests {
    use omni_core::MediaType;

    use super::{MediaInfo, SearchPage};

    #[test]
    fn search_page_defaults_to_first_page() {
        let page: SearchPage = serde_json::from_str("{}").expect("defaults deserialize");
        assert_eq!(page.page, 1);
        assert_eq!(page.total_pages, 0);
        assert_eq!(page.total_results, 0);
        assert!(page.results.is_empty());
    }

    #[test]
    fn media_info_serializes_type_as_english_snake_case() {
        let info = MediaInfo {
            media_type: MediaType::Movie,
            title: "Fight Club".to_owned(),
            ..MediaInfo::default()
        };
        let value = serde_json::to_value(&info).expect("serializes");
        assert_eq!(value["type"], "movie");
        assert!(value.get("en_title").is_none());
        assert!(value.get("media_source").is_none());
        assert!(value.get("media_id").is_none());
    }
}
