//! MCP 强类型 Scope 与工具清单（最小暴露）。

use std::fmt;
use std::str::FromStr;

use omni_storage::{MAX_EPISODE_NUMBER, MAX_EPISODE_OFFSET};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// MCP API Key 的强类型权限 Scope。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum McpScope {
    /// 媒体识别与媒体元数据搜索。
    #[serde(rename = "media:read")]
    MediaRead,
    /// 种子/站点搜索。
    #[serde(rename = "search:read")]
    SearchRead,
    /// 下载任务读取。
    #[serde(rename = "downloads:read")]
    DownloadsRead,
    /// 下载任务提交。
    #[serde(rename = "downloads:write")]
    DownloadsWrite,
    /// 订阅读取。
    #[serde(rename = "subscriptions:read")]
    SubscriptionsRead,
    /// 订阅创建/修改。
    #[serde(rename = "subscriptions:write")]
    SubscriptionsWrite,
    /// 文件转移记录读取（需超管）。
    #[serde(rename = "transfers:read")]
    TransfersRead,
    /// 音乐刮削读取。
    #[serde(rename = "music:read")]
    MusicRead,
    /// 音乐标签/整理写入。
    #[serde(rename = "music:write")]
    MusicWrite,
    /// 原地影视刮削写入（需超管）。
    #[serde(rename = "scrape:write")]
    ScrapeWrite,
    /// 媒体库孤儿巡检读取（需超管）。
    #[serde(rename = "library:read")]
    LibraryRead,
    /// 媒体库显式安全删除/清理（需超管）。
    #[serde(rename = "library:write")]
    LibraryWrite,
}

impl McpScope {
    /// 全部 Scope。
    pub const ALL: [Self; 12] = [
        Self::MediaRead,
        Self::SearchRead,
        Self::DownloadsRead,
        Self::DownloadsWrite,
        Self::SubscriptionsRead,
        Self::SubscriptionsWrite,
        Self::TransfersRead,
        Self::MusicRead,
        Self::MusicWrite,
        Self::ScrapeWrite,
        Self::LibraryRead,
        Self::LibraryWrite,
    ];

    /// 默认只读 Scope 集合（创建 Key 未显式指定 scopes 时使用）。
    pub const DEFAULT_READ_ONLY: [Self; 6] = [
        Self::MediaRead,
        Self::SearchRead,
        Self::DownloadsRead,
        Self::SubscriptionsRead,
        Self::TransfersRead,
        Self::MusicRead,
    ];

    /// 稳定字符串表示。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MediaRead => "media:read",
            Self::SearchRead => "search:read",
            Self::DownloadsRead => "downloads:read",
            Self::DownloadsWrite => "downloads:write",
            Self::SubscriptionsRead => "subscriptions:read",
            Self::SubscriptionsWrite => "subscriptions:write",
            Self::TransfersRead => "transfers:read",
            Self::MusicRead => "music:read",
            Self::MusicWrite => "music:write",
            Self::ScrapeWrite => "scrape:write",
            Self::LibraryRead => "library:read",
            Self::LibraryWrite => "library:write",
        }
    }
}

impl fmt::Display for McpScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for McpScope {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|scope| scope.as_str() == value)
            .ok_or_else(|| format!("unknown mcp scope: {value}"))
    }
}

/// 单个 MCP 工具描述。
#[derive(Debug, Clone, Copy)]
pub struct ToolSpec {
    /// 工具名。
    pub name: &'static str,
    /// 人类可读说明。
    pub description: &'static str,
    /// 所需 Scope。
    pub scope: McpScope,
    /// 是否仅超级管理员可用。
    pub superuser_only: bool,
}

/// 内置工具清单（15 个）。
pub const TOOL_SPECS: [ToolSpec; 15] = [
    ToolSpec {
        name: "recognize_media",
        description: "识别标题或文件路径并返回归一化媒体元数据。",
        scope: McpScope::MediaRead,
        superuser_only: false,
    },
    ToolSpec {
        name: "search_media",
        description: "按标题搜索电影/剧集元数据，或按 source + id 查询详情。",
        scope: McpScope::MediaRead,
        superuser_only: false,
    },
    ToolSpec {
        name: "search_torrents",
        description: "搜索站点种子资源（支持关键词或媒体精确搜索）。",
        scope: McpScope::SearchRead,
        superuser_only: false,
    },
    ToolSpec {
        name: "list_downloads",
        description: "列出当前用户可见的下载任务与实时进度。",
        scope: McpScope::DownloadsRead,
        superuser_only: false,
    },
    ToolSpec {
        name: "submit_download",
        description: "提交磁力链/.torrent 链接或已缓存种子到下载器。",
        scope: McpScope::DownloadsWrite,
        superuser_only: false,
    },
    ToolSpec {
        name: "list_subscriptions",
        description: "列出当前用户可见的订阅。",
        scope: McpScope::SubscriptionsRead,
        superuser_only: false,
    },
    ToolSpec {
        name: "create_subscription",
        description: "为当前用户创建电影/剧集订阅；剧集必须指定季号。",
        scope: McpScope::SubscriptionsWrite,
        superuser_only: false,
    },
    ToolSpec {
        name: "list_transfers",
        description: "列出文件转移记录（仅超级管理员）。",
        scope: McpScope::TransfersRead,
        superuser_only: true,
    },
    ToolSpec {
        name: "search_music",
        description: "通过 MusicBrainz 搜索音乐录音/发行版/艺术家。",
        scope: McpScope::MusicRead,
        superuser_only: false,
    },
    ToolSpec {
        name: "scrape_path",
        description: "原地刮削允许根目录内指定路径的影视 NFO 与海报/背景图（仅超级管理员）。",
        scope: McpScope::ScrapeWrite,
        superuser_only: true,
    },
    ToolSpec {
        name: "scrape_library_root",
        description: "按媒体库根目录 ID 原地补刮影视条目并可触发增量扫描（仅超级管理员）。",
        scope: McpScope::ScrapeWrite,
        superuser_only: true,
    },
    ToolSpec {
        name: "identify_library_item",
        description: "手动识别纠偏媒体库视频条目：绑定 TMDB ID 与季/集号并锁定元数据（仅超级管理员）。",
        scope: McpScope::ScrapeWrite,
        superuser_only: true,
    },
    ToolSpec {
        name: "delete_library_item",
        description: "按 PT 级五重护栏显式安全删除媒体库条目（支持演练、整包确认与 H&R force；仅超级管理员）。",
        scope: McpScope::LibraryWrite,
        superuser_only: true,
    },
    ToolSpec {
        name: "inspect_library_orphans",
        description: "只读巡检失联媒体条目与未关联活跃条目的孤立种子（仅超级管理员）。",
        scope: McpScope::LibraryRead,
        superuser_only: true,
    },
    ToolSpec {
        name: "clean_library_orphans",
        description: "显式清理失联条目与孤立种子（支持 dry-run 与 PT H&R force；仅超级管理员）。",
        scope: McpScope::LibraryWrite,
        superuser_only: true,
    },
];

/// 按名称查找工具。
#[must_use]
pub fn find_tool(name: &str) -> Option<&'static ToolSpec> {
    TOOL_SPECS.iter().find(|tool| tool.name == name)
}

/// 返回工具对应的 JSON Schema。
#[must_use]
pub fn tool_input_schema(name: &str) -> Value {
    match name {
        "recognize_media" => json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "待识别标题"},
                "subtitle": {"type": "string", "description": "副标题/集数信息"},
                "path": {"type": "string", "description": "待识别的媒体文件路径"}
            },
            "additionalProperties": false
        }),
        "search_media" => json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "媒体标题"},
                "media_type": {"type": "string", "enum": ["movie", "tv", "music", "collection", "unknown"]},
                "page": {"type": "integer", "minimum": 1, "default": 1},
                "page_size": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
                "media_source": {"type": "string", "description": "详情查询数据源（tmdb/douban）"},
                "media_id": {"type": "string", "description": "详情查询原生 ID"}
            },
            "additionalProperties": false
        }),
        "search_torrents" => json!({
            "type": "object",
            "properties": {
                "keyword": {"type": "string", "description": "关键词搜索"},
                "media_source": {"type": "string", "description": "媒体精确搜索数据源"},
                "media_id": {"type": "string", "description": "媒体精确搜索原生 ID"},
                "media_type": {"type": "string", "enum": ["movie", "tv", "music", "collection", "unknown"]},
                "season": {"type": "integer", "minimum": 0},
                "site_ids": {"type": "array", "items": {"type": "integer"}},
                "page": {"type": "integer", "minimum": 1, "default": 1},
                "page_size": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20},
                "profile_id": {"type": "integer", "minimum": 1, "description": "优先级方案 ID"},
                "resolution": {"type": "string", "description": "逗号分隔分辨率白名单（2160p,1080p,720p,sd）"},
                "exclude_resolution": {"type": "string"},
                "source": {"type": "string", "description": "逗号分隔片源白名单（remux,bluray,web_dl,webrip,hdtv）"},
                "exclude_source": {"type": "string"},
                "hdr": {"type": "string", "description": "逗号分隔 HDR 白名单（dv,hdr10+,hdr,sdr）"},
                "exclude_hdr": {"type": "string"},
                "free_only": {"type": "boolean", "default": false},
                "exclude_hr": {"type": "boolean", "default": false},
                "min_seeders": {"type": "integer", "minimum": 0},
                "min_size_gb": {"type": "number", "minimum": 0, "maximum": 10000},
                "max_size_gb": {"type": "number", "minimum": 0, "maximum": 10000},
                "include": {"type": "string", "description": "逗号分隔保留关键词"},
                "exclude": {"type": "string", "description": "逗号分隔屏蔽关键词"},
                "sort_by": {"type": "string", "enum": ["score", "seeders", "size", "pubdate"], "default": "score"},
                "sort_order": {"type": "string", "enum": ["desc", "asc"], "default": "desc"}
            },
            "additionalProperties": false
        }),
        "list_downloads" => json!({
            "type": "object",
            "properties": {
                "downloader_id": {"type": "integer"},
                "status": {"type": "string", "enum": ["queued", "downloading", "paused", "seeding", "completed", "failed", "deleted"]},
                "page": {"type": "integer", "minimum": 1, "default": 1},
                "page_size": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20}
            },
            "additionalProperties": false
        }),
        "submit_download" => json!({
            "type": "object",
            "properties": {
                "enclosure": {"type": "string", "description": "磁力链或 HTTP(S) .torrent 链接"},
                "torrent_cache_hash": {"type": "string", "description": "已缓存种子摘要键"},
                "site_id": {"type": "integer"},
                "downloader_id": {"type": "integer"},
                "media_type": {"type": "string", "enum": ["movie", "tv", "music", "collection", "unknown"]},
                "media_source": {"type": "string"},
                "media_id": {"type": "string"},
                "season": {"type": "integer"},
                "episodes": {"type": "string"},
                "title": {"type": "string"},
                "save_path": {"type": "string"},
                "category": {"type": "string"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "paused": {"type": "boolean", "default": false}
            },
            "additionalProperties": false
        }),
        "list_subscriptions" => json!({
            "type": "object",
            "properties": {
                "status": {"type": "string", "enum": ["active", "paused", "completed"]},
                "media_type": {"type": "string", "enum": ["movie", "tv"]},
                "page": {"type": "integer", "minimum": 1, "default": 1},
                "page_size": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20}
            },
            "additionalProperties": false
        }),
        "create_subscription" => json!({
            "type": "object",
            "required": ["title", "media_type", "media_source", "media_id"],
            "properties": {
                "title": {"type": "string"},
                "media_type": {"type": "string", "enum": ["movie", "tv"]},
                "media_source": {"type": "string"},
                "media_id": {"type": "string"},
                "year": {"type": "integer"},
                "season": {"type": "integer", "minimum": 0, "maximum": 10_000, "description": "剧集必填季号（0-10000）；电影不填"},
                "episode_offset": {
                    "type": "integer",
                    "minimum": -MAX_EPISODE_OFFSET,
                    "maximum": MAX_EPISODE_OFFSET,
                    "default": 0,
                    "description": "换算后的集号 = 标题里的集号 + 偏移"
                },
                "total_episodes": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_EPISODE_NUMBER,
                    "description": "最后一集换算后的集号，必须大于集数偏移；不知道就不填，总集数未知时不会按集数自动完结（整季包提交成功后仍直接完结）"
                },
                "quality_filter": {"type": "string"},
                "resolution_filter": {"type": "string"},
                "site_ids": {"type": "array", "items": {"type": "integer"}},
                "downloader_id": {"type": "integer"},
                "save_path": {"type": "string"},
                "priority_profile_id": {"type": "integer", "minimum": 1},
                "check_interval_secs": {"type": "integer", "minimum": 300, "maximum": 604800}
            },
            "additionalProperties": false
        }),
        "list_transfers" => json!({
            "type": "object",
            "properties": {
                "status": {"type": "string", "enum": ["pending", "completed", "skipped", "failed", "rolled_back"]},
                "page": {"type": "integer", "minimum": 1, "default": 1},
                "page_size": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20}
            },
            "additionalProperties": false
        }),
        "search_music" => json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": {"type": "string", "description": "音乐搜索关键词"},
                "kind": {"type": "string", "enum": ["recording", "release", "artist"], "default": "recording"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 20}
            },
            "additionalProperties": false
        }),
        "scrape_path" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": {"type": "string", "description": "媒体库根目录或监控目标目录内的绝对路径"},
                "media_type": {"type": "string", "enum": ["movie", "tv"]},
                "tmdb_id": {"type": "integer", "minimum": 1},
                "overwrite_nfo": {"type": "boolean", "default": false},
                "overwrite_artwork": {"type": "boolean", "default": false},
                "download_artwork": {"type": "boolean", "default": true},
                "dry_run": {"type": "boolean", "default": false},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 200},
                "storage_mode": {"type": "string", "enum": ["managed", "sidecar"], "default": "managed"}
            },
            "additionalProperties": false
        }),
        "scrape_library_root" => json!({
            "type": "object",
            "required": ["root_id"],
            "properties": {
                "root_id": {"type": "integer", "minimum": 1},
                "overwrite_nfo": {"type": "boolean", "default": false},
                "overwrite_artwork": {"type": "boolean", "default": false},
                "download_artwork": {"type": "boolean", "default": true},
                "dry_run": {"type": "boolean", "default": false},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 200},
                "rescan_after": {"type": "boolean", "default": true},
                "storage_mode": {"type": "string", "enum": ["managed", "sidecar"], "default": "managed"}
            },
            "additionalProperties": false
        }),
        "identify_library_item" => json!({
            "type": "object",
            "required": ["item_id", "media_type", "tmdb_id"],
            "properties": {
                "item_id": {"type": "integer", "minimum": 1},
                "media_type": {"type": "string", "enum": ["movie", "tv"]},
                "tmdb_id": {"type": "integer", "minimum": 1},
                "season_number": {"type": "integer", "minimum": 0},
                "episode_number": {"type": "integer", "minimum": 0},
                "download_artwork": {"type": "boolean", "default": true},
                "lock": {"type": "boolean", "default": true}
            },
            "additionalProperties": false
        }),
        "delete_library_item" => json!({
            "type": "object",
            "required": ["item_id", "mode"],
            "properties": {
                "item_id": {"type": "integer", "minimum": 1},
                "mode": {"type": "string", "enum": ["library_only", "with_source"]},
                "dry_run": {"type": "boolean", "default": false},
                "confirm_entire_torrent": {"type": "boolean", "default": false},
                "force": {"type": "boolean", "default": false}
            },
            "additionalProperties": false
        }),
        "inspect_library_orphans" => json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        "clean_library_orphans" => json!({
            "type": "object",
            "properties": {
                "dry_run": {"type": "boolean", "default": false},
                "force": {"type": "boolean", "default": false},
                "missing_item_ids": {"type": "array", "items": {"type": "integer", "minimum": 1}},
                "unlinked_torrents": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["downloader_id", "torrent_hash", "delete_files"],
                        "properties": {
                            "downloader_id": {"type": "integer", "minimum": 1},
                            "torrent_hash": {"type": "string"},
                            "delete_files": {"type": "boolean"}
                        },
                        "additionalProperties": false
                    }
                }
            },
            "additionalProperties": false
        }),
        _ => json!({"type": "object"}),
    }
}
