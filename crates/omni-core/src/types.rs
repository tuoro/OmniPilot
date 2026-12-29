use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// 媒体条目的业务类型。
///
/// 线上契约只使用英文 snake_case；中文别名仅在外部输入与 PT 标题识别边界
/// 通过 [`MediaType::parse_input`] 归一，不进入持久化或 JSON 契约。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MediaType {
    /// 电影。
    Movie,
    /// 电视剧。
    Tv,
    /// 音乐。
    Music,
    /// 系列（合集）。
    Collection,
    /// 未知。
    #[default]
    Unknown,
}

impl MediaType {
    /// 全部取值。
    pub const ALL: [Self; 5] = [
        Self::Movie,
        Self::Tv,
        Self::Music,
        Self::Collection,
        Self::Unknown,
    ];

    /// 返回线上契约中的稳定英文值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "movie",
            Self::Tv => "tv",
            Self::Music => "music",
            Self::Collection => "collection",
            Self::Unknown => "unknown",
        }
    }

    /// 从外部输入解析媒体类型，兼容中文别名与常见英文别名。
    #[must_use]
    pub fn parse_input(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "movie" | "film" | "电影" => Some(Self::Movie),
            "tv" | "series" | "show" | "电视剧" | "剧集" => Some(Self::Tv),
            "music" | "音乐" => Some(Self::Music),
            "collection" | "series_collection" | "系列" | "合集" => Some(Self::Collection),
            "unknown" | "未知" | "" => Some(Self::Unknown),
            _ => None,
        }
    }
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MediaType {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| format!("unknown MediaType value: {value}"))
    }
}

impl Serialize for MediaType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MediaType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct EnumVisitor;

        impl serde::de::Visitor<'_> for EnumVisitor {
            type Value = MediaType;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, "an OmniPilot MediaType string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(EnumVisitor)
    }
}

/// 统一 1-based 分页响应体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    /// 当前页条目。
    pub items: Vec<T>,
    /// 总条目数。
    pub total: u64,
    /// 当前页，从 1 开始。
    pub page: u32,
    /// 每页条目数。
    pub page_size: u32,
}

/// 默认页码（1-based）。
pub const DEFAULT_PAGE: u32 = 1;
/// 默认每页条数。
pub const DEFAULT_PAGE_SIZE: u32 = 20;
/// 最大每页条数。
pub const MAX_PAGE_SIZE: u32 = 200;

impl<T> Page<T> {
    /// 构造分页响应体。
    #[must_use]
    pub fn new(items: Vec<T>, total: u64, page: u32, page_size: u32) -> Self {
        Self {
            items,
            total,
            page,
            page_size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MediaType;
    use serde_json::json;

    #[test]
    fn media_type_uses_english_snake_case_on_the_wire() {
        let values: Vec<&str> = MediaType::ALL.iter().map(|kind| kind.as_str()).collect();
        assert_eq!(values, ["movie", "tv", "music", "collection", "unknown"]);
        assert_eq!(MediaType::Movie.to_string(), "movie");
        assert_eq!(
            serde_json::to_value(MediaType::Tv).expect("serializes"),
            json!("tv")
        );
    }

    #[test]
    fn serde_rejects_chinese_aliases_but_boundary_input_accepts_them() {
        assert!(serde_json::from_str::<MediaType>("\"电视剧\"").is_err());
        assert!(serde_json::from_str::<MediaType>("\"未知\"").is_err());
        assert_eq!(MediaType::parse_input("电视剧"), Some(MediaType::Tv));
        assert_eq!(MediaType::parse_input("电影"), Some(MediaType::Movie));
        assert_eq!(MediaType::parse_input(" TV "), Some(MediaType::Tv));
        assert_eq!(MediaType::parse_input("movie"), Some(MediaType::Movie));
        assert_eq!(MediaType::parse_input(""), Some(MediaType::Unknown));
        assert_eq!(MediaType::parse_input("bogus"), None);
    }

    #[test]
    fn all_media_types_round_trip() {
        for value in MediaType::ALL {
            let encoded = serde_json::to_string(&value).expect("MediaType encodes");
            let decoded: MediaType = serde_json::from_str(&encoded).expect("MediaType decodes");
            assert_eq!(decoded, value);
        }
        assert!(serde_json::from_str::<MediaType>("1").is_err());
    }
}
