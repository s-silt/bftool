//! `bftool-archive-backup-v2` 跨盘原子压缩备份子系统。

use std::io;

mod guard;
pub mod pack_tar_zst;
pub mod pack_zip;
mod packing;
pub mod path_safety;
pub mod plan;
#[cfg(test)]
mod real_volume;
pub mod restore;
pub mod runner;
pub mod smart_store;
pub mod stream_io;
pub mod types;
pub mod verify;

pub use plan::plan_archive_backup;
pub use restore::restore_archive;
pub use runner::run_archive_backup;
pub use types::{
    ArchiveBackupBatchPlan, ArchiveBackupBatchSummary, ArchiveBackupRequest, ArchiveFormat,
    ArchiveHistoryRecord, ArchiveJobPlan, ArchiveJobSummary, ArchiveOutcome, ArchiveSourceItem,
    ArchiveVerifyReport, CompressionPreset, InArchiveManifest, IssueCode, JobReceipt, JobRecord,
    JobState, ManifestFileEntry, PackageLayout, PlanIssue, PlannedFileEntry, RestoreRequest,
    RestoreSummary, StagedAnchor, VerifyIssue, VerifyMode, ZipCodec,
};
pub use verify::{list_archive_history, verify_archive_file, verify_backup_target};

pub const BACKUP_NAMESPACE: &str = ".bftool-backup";
pub const PROTOCOL_ID: &str = "bftool-archive-backup-v2";
pub const MANIFEST_SCHEMA: &str = "bftool-archive-manifest-v2";
pub const IN_ARCHIVE_MANIFEST_NAME: &str = ".bftool-manifest.json";

const KEEPBOTH_MAX_ATTEMPTS: usize = 10_000;

fn is_already_exists_io(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::AlreadyExists {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_FILE_EXISTS (80) | ERROR_ALREADY_EXISTS (183)
        if matches!(err.raw_os_error(), Some(80 | 183)) {
            return true;
        }
    }
    false
}

/// 包内 `.bftool-manifest.json` 统一体积上限（512 MiB，约可覆盖 85 万~120 万个文件条目）。
pub const MAX_MANIFEST_JSON_BYTES: u64 = 512 * 1024 * 1024;

/// 规划期保守估算 `.bftool-manifest.json`（pretty JSON）序列化体积，防止打包数小时后在发布前才触发超限。
pub fn estimate_manifest_json_bytes(entries: &[PlannedFileEntry]) -> u64 {
    1024u64.saturating_add(
        entries
            .iter()
            .map(|e| {
                480u64
                    .saturating_add((e.archive_path.len() as u64).saturating_mul(2))
                    .saturating_add(
                        (e.source_relative_path.as_os_str().len() as u64).saturating_mul(2),
                    )
            })
            .fold(0u64, u64::saturating_add),
    )
}

#[cfg(test)]
mod manifest_budget_tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn estimate_manifest_json_bytes_covers_pretty_json_size() {
        let entries: Vec<PlannedFileEntry> = (0..128)
            .map(|i| PlannedFileEntry {
                archive_path: format!("项目根目录/深层中文子目录_{i:03}/文档说明_终版_{i:04}.txt"),
                source_index: 0,
                source_anchor_dir: PathBuf::from(r"C:\Work"),
                source_relative_path: PathBuf::from(format!(
                    "深层中文子目录_{i:03}\\文档说明_终版_{i:04}.txt"
                )),
                size: 4096,
                mtime_utc: "2026-12-13T00:00:00Z".into(),
                file_identity: "ntfs:1:2".into(),
                smart_store_bypassed: false,
            })
            .collect();
        let manifest = InArchiveManifest {
            schema: MANIFEST_SCHEMA.into(),
            version: 2,
            job_id: "job-test-budget".into(),
            created_at_utc: "2026-12-13T00:00:00Z".into(),
            format: ArchiveFormat::Zip,
            compression_preset: CompressionPreset::Balanced,
            zip_codec: ZipCodec::Deflate,
            smart_store_bypass: true,
            layout: PackageLayout::MergedSingleArchive,
            source_volumes: vec!["C:".into()],
            target_volume: "E:".into(),
            total_files: entries.len() as u64,
            total_raw_bytes: 128 * 4096,
            files: entries
                .iter()
                .map(|e| ManifestFileEntry {
                    archive_path: e.archive_path.clone(),
                    source_index: e.source_index,
                    source_relative_path: e.source_relative_path.to_string_lossy().into_owned(),
                    size: e.size,
                    mtime_utc: e.mtime_utc.clone(),
                    sha256: "A".repeat(64),
                    compression_method: "deflate".into(),
                    smart_store_bypassed: false,
                })
                .collect(),
        };
        let actual = serde_json::to_vec_pretty(&manifest).unwrap().len() as u64;
        let est = estimate_manifest_json_bytes(&entries);
        assert!(
            est >= actual,
            "保守估算 ({est}) 必须不小于实际 pretty JSON 字节数 ({actual})"
        );
    }
}
