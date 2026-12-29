use std::path::PathBuf;

/// 应用运行所需的最小核心配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppConfig {
    /// HTTP API 挂载前缀，默认与 MoviePilot v3 保持一致。
    pub api_prefix: String,
    /// 运行期数据目录（OmniPilot 自有默认值，不等同于上游 `CONFIG_PATH`）。
    pub data_dir: PathBuf,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            api_prefix: "/api/v1".to_owned(),
            data_dir: PathBuf::from("./data"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AppConfig;

    #[test]
    fn defaults_are_stable() {
        let config = AppConfig::default();
        assert_eq!(config.api_prefix, "/api/v1");
        assert_eq!(config.data_dir, std::path::Path::new("./data"));
    }
}
