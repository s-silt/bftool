//! v2 配置文件加载、校验与原子保存（废除旧三根目录盘池字段）。

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::archive_backup::{ArchiveFormat, CompressionPreset, PackageLayout, ZipCodec};
use crate::engine::destination::is_windows_reserved_component;

/// bftool v2 应用配置。
///
/// 注意：不设置 `#[serde(deny_unknown_fields)]`，以平滑兼容旧版 `%APPDATA%\bftool\config.toml`
/// 中可能遗留的 `ready_root` / `archived_root` / `system_root` 字段，避免老用户升级启动报错。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub default_target_dir: Option<PathBuf>,
    #[serde(default)]
    pub default_format: ArchiveFormat,
    #[serde(default)]
    pub default_level: CompressionPreset,
    #[serde(default)]
    pub default_zip_codec: ZipCodec,
    #[serde(default)]
    pub default_layout: PackageLayout,
    #[serde(default = "default_name_prefix")]
    pub name_prefix: String,
    #[serde(default = "default_true")]
    pub smart_store_bypass: bool,
    #[serde(default)]
    pub zstd_threads: u32,
    #[serde(default)]
    pub bandizip_path: Option<PathBuf>,
    #[serde(default)]
    pub external_bandizip_verify: bool,
}

fn default_name_prefix() -> String {
    "backup".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_target_dir: None,
            default_format: ArchiveFormat::Zip,
            default_level: CompressionPreset::Balanced,
            default_zip_codec: ZipCodec::Deflate,
            default_layout: PackageLayout::MergedSingleArchive,
            name_prefix: default_name_prefix(),
            smart_store_bypass: true,
            zstd_threads: 0,
            bandizip_path: None,
            external_bandizip_verify: false,
        }
    }
}

/// 校验压缩包名称前缀是否合法（不可含路径分隔符、控制字符、Windows 非法字符或设备名）。
pub fn validate_name_prefix(prefix: &str) -> Result<String> {
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        bail!("压缩包名称前缀不能为空");
    }
    if trimmed.chars().count() > 80 {
        bail!("压缩包名称前缀不能超过 80 个字符");
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains('\0')
        || trimmed.contains("..")
        || trimmed
            .chars()
            .any(|c| (c as u32) < 0x20 || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
    {
        bail!("压缩包名称前缀包含非法路径或文件名字符：{trimmed:?}");
    }
    if is_windows_reserved_component(trimmed) {
        bail!("压缩包名称前缀不能为 Windows 保留设备名或以点/空格结尾：{trimmed:?}");
    }
    Ok(trimmed.to_string())
}

impl Config {
    pub fn validate(&mut self) -> Result<()> {
        self.name_prefix = validate_name_prefix(&self.name_prefix)?;
        if let Some(ref p) = self.default_target_dir {
            if p.as_os_str().to_string_lossy().trim().is_empty() {
                self.default_target_dir = None;
            }
        }
        if let Some(ref p) = self.bandizip_path {
            if p.as_os_str().to_string_lossy().trim().is_empty() {
                self.bandizip_path = None;
            }
        }
        if self.zstd_threads > 256 {
            bail!("zstd_threads 不能超过 256");
        }
        Ok(())
    }

    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        Ok(Self::load_with_source(explicit)?.config)
    }

    pub fn load_with_source(explicit: Option<&Path>) -> Result<LoadedConfig> {
        if let Some(path) = explicit {
            let config = Self::from_path(path)?;
            return Ok(LoadedConfig {
                config,
                source: ConfigSource::Explicit(path.to_path_buf()),
            });
        }
        for cand in candidate_paths() {
            if cand.is_file() {
                let config = Self::from_path(&cand)?;
                return Ok(LoadedConfig {
                    config,
                    source: ConfigSource::Candidate(cand),
                });
            }
        }
        let mut config = Self::default();
        config.validate()?;
        Ok(LoadedConfig {
            config,
            source: ConfigSource::Default,
        })
    }

    fn from_path(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取配置文件失败：{}", path.display()))?;
        let mut cfg: Self = toml::from_str(&text)
            .with_context(|| format!("解析 TOML 配置文件失败：{}", path.display()))?;
        cfg.validate()
            .with_context(|| format!("配置文件校验失败：{}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, target: &SaveTarget) -> Result<PathBuf> {
        let mut validated = self.clone();
        validated.validate()?;
        let path = match target {
            SaveTarget::CurrentSource(ConfigSource::Explicit(p))
            | SaveTarget::CurrentSource(ConfigSource::Candidate(p)) => p.clone(),
            SaveTarget::CurrentSource(ConfigSource::Default) => {
                appdata_config_path().context("无法确定 %APPDATA% 配置保存路径")?
            }
            SaveTarget::AppData => {
                appdata_config_path().context("无法确定 %APPDATA% 配置保存路径")?
            }
            SaveTarget::Custom(p) => p.clone(),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建配置目录失败：{}", parent.display()))?;
        }
        let rendered = toml::to_string_pretty(&validated).context("序列化 TOML 配置失败")?;
        crate::engine::durable::write_synced(&path, rendered.as_bytes())
            .with_context(|| format!("原子写入配置文件失败：{}", path.display()))?;
        Ok(path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    Explicit(PathBuf),
    Candidate(PathBuf),
    Default,
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub source: ConfigSource,
}

#[derive(Debug, Clone)]
pub enum SaveTarget {
    CurrentSource(ConfigSource),
    AppData,
    Custom(PathBuf),
}

pub fn appdata_config_path() -> Option<PathBuf> {
    if let Ok(appdata) = std::env::var("APPDATA") {
        let trimmed = appdata.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("bftool").join("config.toml"));
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("bftool")
                    .join("config.toml"),
            );
        }
    }
    None
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        out.push(cwd.join("bftool.toml"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("bftool.toml"));
        }
    }
    if let Some(appdata) = appdata_config_path() {
        out.push(appdata);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_validates_and_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("bftool.toml");
        let cfg = Config {
            default_target_dir: Some(PathBuf::from(r"E:\Backups")),
            default_format: ArchiveFormat::TarZst,
            default_level: CompressionPreset::Max,
            default_zip_codec: ZipCodec::Zstd,
            default_layout: PackageLayout::PerSourceArchive,
            name_prefix: "项目备份".into(),
            smart_store_bypass: false,
            zstd_threads: 4,
            bandizip_path: Some(PathBuf::from(r"C:\Program Files\Bandizip")),
            external_bandizip_verify: true,
        };
        cfg.save(&SaveTarget::Custom(cfg_path.clone())).unwrap();
        let loaded = Config::load(Some(&cfg_path)).unwrap();
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn legacy_three_root_toml_loads_gracefully_with_v2_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("legacy.toml");
        std::fs::write(
            &cfg_path,
            r#"
ready_root = "C:\\ready"
archived_root = "C:\\archived"
system_root = "C:\\system"
name_prefix = "日常备份"
"#,
        )
        .unwrap();
        let loaded = Config::load(Some(&cfg_path)).unwrap();
        assert_eq!(loaded.name_prefix, "日常备份");
        assert_eq!(loaded.default_format, ArchiveFormat::Zip);
    }

    #[test]
    fn prefix_validation_blocks_traversal_and_reserved_names() {
        assert!(validate_name_prefix("").is_err());
        assert!(validate_name_prefix("../evil").is_err());
        assert!(validate_name_prefix("CON").is_err());
        assert!(validate_name_prefix("NUL.txt").is_err());
        assert!(validate_name_prefix("a:b").is_err());
        assert_eq!(validate_name_prefix("  日常备份  ").unwrap(), "日常备份");
    }
}
