//! `bftool-archive-backup-v2` 核心领域类型与包级元数据协议定义。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::bandizip::BandizipTestOutput;
use crate::filter::DirectoryOptions;
use crate::volume::{CrossVolumeStatus, VolumeIdentity};

/// 压缩包格式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveFormat {
    /// 默认主力格式：标准 ZIP（UTF-8 Bit 11 + Zip64 + Smart Store Bypass，Bandizip 双击秒开）
    #[default]
    Zip,
    /// 可选高压缩格式：PAX TAR + 多线程 Zstandard（海量碎文件极致压缩）
    TarZst,
}

impl ArchiveFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::TarZst => "tar.zst",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Zip => ".zip [推荐·Bandizip秒开]",
            Self::TarZst => ".tar.zst [高压缩归档]",
        }
    }

    /// 根据文件名后缀识别格式（支持 `.zip` 与复合后缀 `.tar.zst`）。
    pub fn detect_from_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".tar.zst") {
            Some(Self::TarZst)
        } else if lower.ends_with(".zip") {
            Some(Self::Zip)
        } else {
            None
        }
    }

    /// 格式感知拆离主名与扩展名，避免 `.tar.zst` 冲突编号变成 `name.tar (1).zst`。
    pub fn split_stem_and_ext(self, filename: &str) -> (String, String) {
        let ext = self.extension();
        let dot_ext = format!(".{ext}");
        let lower = filename.to_ascii_lowercase();
        if lower.ends_with(&dot_ext) && filename.len() > dot_ext.len() {
            let split_at = filename.len() - dot_ext.len();
            return (filename[..split_at].to_string(), ext.to_string());
        }
        (filename.to_string(), ext.to_string())
    }

    /// 生成 `KeepBoth` 候选文件名（attempt = 0 返回原名；>= 1 返回 `<stem> (<attempt>).<ext>`）。
    pub fn keepboth_candidate(self, requested_name: &str, attempt: usize) -> String {
        if attempt == 0 {
            return requested_name.to_string();
        }
        let (stem, ext) = self.split_stem_and_ext(requested_name);
        format!("{stem} ({attempt}).{ext}")
    }
}

/// 压缩档位。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompressionPreset {
    Store,
    Fast,
    #[default]
    Balanced,
    Max,
}

impl CompressionPreset {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Store => "仅打包 (Store)",
            Self::Fast => "快速",
            Self::Balanced => "均衡",
            Self::Max => "极致",
        }
    }

    pub fn deflate_level(self) -> i64 {
        match self {
            Self::Store => 0,
            Self::Fast => 1,
            Self::Balanced => 6,
            Self::Max => 9,
        }
    }

    pub fn zstd_level(self) -> i32 {
        match self {
            Self::Store | Self::Fast => 1,
            Self::Balanced => 3,
            Self::Max => 15,
        }
    }
}

/// ZIP 内部压缩算法。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ZipCodec {
    #[default]
    Deflate,
    Store,
    Zstd,
}

impl ZipCodec {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Deflate => "Deflate（全平台/Bandizip 100% 兼容）",
            Self::Store => "Store（仅打包不压缩）",
            Self::Zstd => "Zstd（新版 Bandizip 极速高压缩）",
        }
    }
}

/// 多源打包布局。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageLayout {
    /// 所有所选源合并为一个压缩包
    #[default]
    MergedSingleArchive,
    /// 每个所选源各自生成一个独立压缩包
    PerSourceArchive,
}

impl PackageLayout {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::MergedSingleArchive => "所有源合并为一个压缩包",
            Self::PerSourceArchive => "每个所选源各自生成一个压缩包",
        }
    }
}

/// 单个待备份源（独立文件或带独立递归/后缀规则的文件夹）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArchiveSourceItem {
    File {
        path: PathBuf,
    },
    Directory {
        path: PathBuf,
        options: DirectoryOptions,
    },
}

impl ArchiveSourceItem {
    pub fn path(&self) -> &std::path::Path {
        match self {
            Self::File { path } | Self::Directory { path, .. } => path.as_path(),
        }
    }

    pub fn is_directory(&self) -> bool {
        matches!(self, Self::Directory { .. })
    }
}

/// 打包备份请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveBackupRequest {
    pub sources: Vec<ArchiveSourceItem>,
    pub target_dir: PathBuf,
    pub format: ArchiveFormat,
    pub level: CompressionPreset,
    pub zip_codec: ZipCodec,
    pub layout: PackageLayout,
    pub name_prefix: String,
    pub smart_store_bypass: bool,
    pub zstd_threads: u32,
    /// 默认 `false`：严禁同盘备份。仅允许内部配置/单盘合成测试显式设为 `true`。
    #[serde(default)]
    pub allow_same_volume: bool,
    /// 可选：发布后使用本机 `bz.exe t` 追加外部交叉验包。
    #[serde(default)]
    pub run_bandizip_test: bool,
    #[serde(default)]
    pub bandizip_path: Option<PathBuf>,
}

impl ArchiveBackupRequest {
    pub fn new(sources: Vec<ArchiveSourceItem>, target_dir: PathBuf) -> Self {
        Self {
            sources,
            target_dir,
            format: ArchiveFormat::Zip,
            level: CompressionPreset::Balanced,
            zip_codec: ZipCodec::Deflate,
            layout: PackageLayout::MergedSingleArchive,
            name_prefix: "backup".to_string(),
            smart_store_bypass: true,
            zstd_threads: 0,
            allow_same_volume: false,
            run_bandizip_test: false,
            bandizip_path: None,
        }
    }
}

/// 预览问题代码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueCode {
    SameVolumeBlocked,
    NestedPathBlocked,
    EmptySelection,
    InsufficientSpace,
    SourceMissingOrBlocked,
    InvalidOptions,
}

/// 预览或预检发现的问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanIssue {
    pub code: IssueCode,
    pub blocking: bool,
    pub message: String,
}

/// 计划中的单个普通文件条目（预览期仅采元数据，零载荷读取）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedFileEntry {
    /// 压缩包内 UTF-8 正斜杠路径（例如 `Alpha/子目录/报告.docx`）
    pub archive_path: String,
    /// 对应 `ArchiveJobPlan.sources` 中的索引
    pub source_index: usize,
    /// 源根目录（单文件源为其父目录，目录源为目录本身）
    pub source_anchor_dir: PathBuf,
    /// 相对 `source_anchor_dir` 的本地相对路径
    pub source_relative_path: PathBuf,
    /// 预览时采集的字节长度
    pub size: u64,
    /// 预览时采集的 UTC 修改时间（RFC3339）
    pub mtime_utc: String,
    /// 预览时采集的 OS 文件对象身份（Windows 128-bit FILE_ID_INFO / 64-bit 回退）
    pub file_identity: String,
    /// ZIP 模式下是否触发智能免二次压缩（Smart Store Bypass）
    pub smart_store_bypassed: bool,
}

/// 单个压缩包任务的冻结计划。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveJobPlan {
    pub job_id: String,
    pub requested_archive_name: String,
    pub format: ArchiveFormat,
    pub level: CompressionPreset,
    pub zip_codec: ZipCodec,
    pub smart_store_bypass: bool,
    pub zstd_threads: u32,
    pub layout: PackageLayout,
    pub sources: Vec<ArchiveSourceItem>,
    pub entries: Vec<PlannedFileEntry>,
    pub total_files: u64,
    pub total_raw_bytes: u64,
    pub smart_store_files: u64,
    /// 对应 sources 顺序。旧计划缺少目录身份时必须重新预览。
    #[serde(default)]
    pub source_root_ids: Vec<String>,
    pub source_volumes: Vec<VolumeIdentity>,
    pub target_volume: VolumeIdentity,
}

/// 一次打包备份请求的完整预览计划（可能含 1 个合并包或 N 个独立源包）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveBackupBatchPlan {
    pub request: ArchiveBackupRequest,
    /// 预览时目标目录或最近已存在祖先的对象身份。
    #[serde(default)]
    pub target_anchor_id: Option<String>,
    pub target_volume: Option<VolumeIdentity>,
    pub source_checks: Vec<CrossVolumeStatus>,
    pub jobs: Vec<ArchiveJobPlan>,
    pub issues: Vec<PlanIssue>,
    pub total_files: u64,
    pub total_raw_bytes: u64,
    pub created_at_utc: String,
}

impl ArchiveBackupBatchPlan {
    pub fn has_blocking_issues(&self) -> bool {
        self.issues.iter().any(|i| i.blocking)
    }

    pub fn has_same_volume_block(&self) -> bool {
        self.issues
            .iter()
            .any(|i| i.blocking && i.code == IssueCode::SameVolumeBlocked)
    }
}

/// 写入压缩包根目录 `.bftool-manifest.json` 的每文件校验项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFileEntry {
    pub archive_path: String,
    pub source_index: usize,
    pub source_relative_path: String,
    pub size: u64,
    pub mtime_utc: String,
    pub sha256: String,
    pub compression_method: String,
    pub smart_store_bypassed: bool,
}

/// 包内自包含只读清单（`.bftool-manifest.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InArchiveManifest {
    pub schema: String,
    pub version: u32,
    pub job_id: String,
    pub created_at_utc: String,
    pub format: ArchiveFormat,
    pub compression_preset: CompressionPreset,
    pub zip_codec: ZipCodec,
    pub smart_store_bypass: bool,
    pub layout: PackageLayout,
    pub source_volumes: Vec<String>,
    pub target_volume: String,
    pub total_files: u64,
    pub total_raw_bytes: u64,
    pub files: Vec<ManifestFileEntry>,
}

/// `.bftool-backup/jobs/<job_id>/job.json` 不可变任务意图记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    pub protocol: String,
    pub version: u32,
    pub job_id: String,
    pub created_at_utc: String,
    pub format: ArchiveFormat,
    pub compression_preset: CompressionPreset,
    pub zip_codec: ZipCodec,
    pub smart_store_bypass: bool,
    pub layout: PackageLayout,
    pub requested_archive_name: String,
    pub source_volumes: Vec<String>,
    pub target_volume: String,
    pub expected_files: u64,
    pub expected_raw_bytes: u64,
}

/// `.bftool-backup/jobs/<job_id>/staged.json` 崩溃恢复锚点（在 `FileRenameInfo` 前落盘）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedAnchor {
    pub protocol: String,
    pub version: u32,
    pub job_id: String,
    pub staged_at_utc: String,
    pub format: ArchiveFormat,
    pub requested_archive_name: String,
    pub stage_part_name: String,
    pub stage_file_identity: String,
    pub archive_bytes: u64,
    pub outer_sha256: String,
    pub manifest_sha256: String,
    pub total_files: u64,
    pub total_raw_bytes: u64,
}

/// 任务收据状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Completed,
    Interrupted,
    Cancelled,
    Failed,
}

/// `.bftool-backup/jobs/<job_id>/receipt.json` 不可变最终收据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobReceipt {
    pub protocol: String,
    pub version: u32,
    pub job_id: String,
    pub state: JobState,
    #[serde(default)]
    pub recovered: bool,
    pub finished_at_utc: String,
    pub format: ArchiveFormat,
    pub published_archive_name: Option<String>,
    pub published_file_identity: Option<String>,
    pub archive_bytes: u64,
    pub total_files: u64,
    pub total_raw_bytes: u64,
    pub outer_sha256: Option<String>,
    pub manifest_sha256: Option<String>,
    pub error_message: Option<String>,
    #[serde(default)]
    pub bandizip_test: Option<BandizipTestOutput>,
}

/// 执行结局枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// 单包执行结果摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveJobSummary {
    pub job_id: String,
    pub outcome: ArchiveOutcome,
    pub published: bool,
    pub published_path: Option<PathBuf>,
    pub format: ArchiveFormat,
    pub total_files: u64,
    pub total_raw_bytes: u64,
    pub archive_bytes: u64,
    pub outer_sha256: Option<String>,
    pub manifest_sha256: Option<String>,
    pub bandizip_test: Option<BandizipTestOutput>,
    pub error_message: Option<String>,
}

/// 批量打包执行汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveBackupBatchSummary {
    pub outcome: ArchiveOutcome,
    pub jobs: Vec<ArchiveJobSummary>,
    pub total_files: u64,
    pub total_raw_bytes: u64,
    pub total_archive_bytes: u64,
}

/// 完整性校验模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyMode {
    /// 快速校验：外层 SHA-256 + 归档结构（ZIP 中央目录 / TAR.ZST 帧与头）+ `.bftool-manifest.json` 一致性
    #[default]
    Fast,
    /// 深度校验：纯 Rust 流式全量解压包内所有文件（不落盘），逐文件重算原始 SHA-256 比对
    Deep,
}

impl VerifyMode {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Fast => "快速校验 (Fast)",
            Self::Deep => "深度全量解压校验 (Deep)",
        }
    }
}

/// 单项校验异常详情。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyIssue {
    pub entry_path: String,
    pub message: String,
}

/// 单个压缩包的完整性校验报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveVerifyReport {
    pub archive_path: PathBuf,
    pub format: ArchiveFormat,
    pub mode: VerifyMode,
    pub ok: bool,
    pub has_receipt_anchor: bool,
    pub archive_bytes: u64,
    pub actual_outer_sha256: String,
    pub expected_outer_sha256: Option<String>,
    pub files_checked: u64,
    pub total_raw_bytes: u64,
    pub bandizip_test: Option<BandizipTestOutput>,
    pub issues: Vec<VerifyIssue>,
}

/// 历史备份包列表项（供 GUI 历史页与 CLI `history` 展示）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveHistoryRecord {
    pub job_id: String,
    pub archive_name: String,
    pub archive_path: PathBuf,
    pub format: ArchiveFormat,
    pub state: JobState,
    pub recovered: bool,
    pub archive_exists: bool,
    pub finished_at_utc: String,
    pub total_files: u64,
    pub total_raw_bytes: u64,
    pub archive_bytes: u64,
    pub outer_sha256: Option<String>,
    pub receipt: Option<JobReceipt>,
}

impl ArchiveHistoryRecord {
    pub fn compression_ratio(&self) -> Option<f64> {
        if self.total_raw_bytes == 0 {
            None
        } else {
            Some(self.archive_bytes as f64 / self.total_raw_bytes as f64)
        }
    }
}

/// 安全还原请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreRequest {
    pub archive_path: PathBuf,
    pub destination_dir: PathBuf,
}

/// 安全还原结果摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSummary {
    pub archive_path: PathBuf,
    pub destination_dir: PathBuf,
    pub files_restored: u64,
    pub bytes_restored: u64,
    pub keepboth_renamed: u64,
    pub sha256_verified: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_aware_keepboth_preserves_tar_zst_extension() {
        assert_eq!(
            ArchiveFormat::Zip.keepboth_candidate("backup_20261213.zip", 0),
            "backup_20261213.zip"
        );
        assert_eq!(
            ArchiveFormat::Zip.keepboth_candidate("backup_20261213.zip", 2),
            "backup_20261213 (2).zip"
        );
        assert_eq!(
            ArchiveFormat::TarZst.keepboth_candidate("backup_20261213.tar.zst", 1),
            "backup_20261213 (1).tar.zst"
        );
        assert_eq!(
            ArchiveFormat::detect_from_name("FOO.TAR.ZST"),
            Some(ArchiveFormat::TarZst)
        );
        assert_eq!(
            ArchiveFormat::detect_from_name("FOO.ZIP"),
            Some(ArchiveFormat::Zip)
        );
    }
}
