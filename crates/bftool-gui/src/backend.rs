//! GUI 后端抽象：`Live`（真实调用 `bftool-core`）与 `Demo`（纯内存合成，绝不触碰真实卷）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use chrono::Utc;

use bftool_core::archive_backup::{
    list_archive_history, plan_archive_backup, restore_archive, run_archive_backup,
    verify_archive_file, verify_backup_target, ArchiveBackupBatchPlan, ArchiveBackupBatchSummary,
    ArchiveBackupRequest, ArchiveFormat, ArchiveHistoryRecord, ArchiveJobPlan, ArchiveJobSummary,
    ArchiveOutcome, ArchiveVerifyReport, CompressionPreset, IssueCode, JobReceipt, JobState,
    PackageLayout, PlanIssue, PlannedFileEntry, RestoreRequest, RestoreSummary, VerifyMode,
    ZipCodec, PROTOCOL_ID,
};
use bftool_core::bandizip::{detect_bandizip, open_in_bandizip, BandizipInstall};
use bftool_core::config::{Config, ConfigSource, LoadedConfig, SaveTarget};
use bftool_core::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};
use bftool_core::volume::{
    check_cross_volume, list_mounted_volumes, resolve_volume_identity, CrossVolumeStatus,
    VolumeIdentity,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Live,
    Demo,
}

impl Backend {
    pub fn is_demo(self) -> bool {
        matches!(self, Self::Demo)
    }

    pub fn load_config(self) -> Result<LoadedConfig> {
        match self {
            Self::Live => Config::load_with_source(None),
            Self::Demo => Ok(LoadedConfig {
                config: demo_config(),
                source: ConfigSource::Default,
            }),
        }
    }

    pub fn save_config(self, cfg: &Config, target: &SaveTarget) -> Result<PathBuf> {
        match self {
            Self::Live => cfg.save(target),
            Self::Demo => Ok(PathBuf::from(r"E:\SyntheticDemo\bftool.toml")),
        }
    }

    pub fn mounted_volumes(self) -> Vec<VolumeIdentity> {
        match self {
            Self::Live => list_mounted_volumes(),
            Self::Demo => demo_volumes(),
        }
    }

    pub fn resolve_volume(self, path: &Path) -> Result<VolumeIdentity> {
        match self {
            Self::Live => resolve_volume_identity(path),
            Self::Demo => Ok(demo_volume_for_path(path)),
        }
    }

    pub fn check_cross_volume(
        self,
        source: &Path,
        target: &Path,
        allow_same_volume: bool,
    ) -> Result<CrossVolumeStatus> {
        match self {
            Self::Live => check_cross_volume(source, target, allow_same_volume),
            Self::Demo => {
                let sv = demo_volume_for_path(source);
                let tv = demo_volume_for_path(target);
                let same = sv.is_same_physical_volume(&tv);
                let blocked = same && !allow_same_volume;
                Ok(CrossVolumeStatus {
                    reason: blocked.then(|| {
                        format!(
                            "同盘备份已阻断：源 [{}] 与目标 [{}] 位于同一物理卷，请选择其他物理盘目录",
                            sv.display_drive, tv.display_drive
                        )
                    }),
                    source_volume: sv,
                    target_volume: tv,
                    same_volume: same,
                    nested_overlap: false,
                    blocked,
                })
            }
        }
    }

    pub fn detect_bandizip(self, configured: Option<&Path>) -> Option<BandizipInstall> {
        match self {
            Self::Live => detect_bandizip(configured),
            Self::Demo => Some(BandizipInstall {
                gui_exe: Some(PathBuf::from(r"C:\Program Files\Bandizip\Bandizip.exe")),
                cli_exe: Some(PathBuf::from(r"C:\Program Files\Bandizip\bz.exe")),
            }),
        }
    }

    pub fn open_in_bandizip(
        self,
        install: &BandizipInstall,
        archive_path: &Path,
    ) -> Result<String> {
        match self {
            Self::Live => {
                open_in_bandizip(install, archive_path)?;
                Ok(format!("已调用 Bandizip 打开：{}", archive_path.display()))
            }
            Self::Demo => Ok(format!(
                "【演示】已模拟调用 Bandizip 打开：{}",
                archive_path.display()
            )),
        }
    }

    pub fn plan_backup(
        self,
        req: &ArchiveBackupRequest,
        cancel: &AtomicBool,
        reporter: &dyn Reporter,
    ) -> Result<ArchiveBackupBatchPlan> {
        match self {
            Self::Live => plan_archive_backup(req, cancel, reporter),
            Self::Demo => Ok(demo_plan(req)),
        }
    }

    pub fn run_backup(
        self,
        plan: &ArchiveBackupBatchPlan,
        cancel: &Arc<AtomicBool>,
        reporter: &dyn Reporter,
    ) -> Result<ArchiveBackupBatchSummary> {
        match self {
            Self::Live => run_archive_backup(plan, cancel, reporter),
            Self::Demo => demo_run_backup(plan, cancel, reporter),
        }
    }

    pub fn list_history(
        self,
        target_dir: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<ArchiveHistoryRecord>> {
        match self {
            Self::Live => list_archive_history(target_dir, cancel),
            Self::Demo => Ok(demo_history(target_dir)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn verify_target(
        self,
        target: &Path,
        mode: VerifyMode,
        expected_receipt: Option<&JobReceipt>,
        run_bandizip: bool,
        bandizip: Option<&BandizipInstall>,
        cancel: &AtomicBool,
        reporter: &dyn Reporter,
    ) -> Result<Vec<ArchiveVerifyReport>> {
        match self {
            Self::Live => {
                if target.is_file() {
                    Ok(vec![verify_archive_file(
                        target,
                        mode,
                        expected_receipt,
                        run_bandizip,
                        bandizip,
                        cancel,
                        reporter,
                    )?])
                } else {
                    verify_backup_target(target, mode, run_bandizip, bandizip, cancel, reporter)
                }
            }
            Self::Demo => demo_verify(target, mode, cancel, reporter),
        }
    }

    pub fn restore(
        self,
        req: &RestoreRequest,
        cancel: &AtomicBool,
        reporter: &dyn Reporter,
    ) -> Result<RestoreSummary> {
        match self {
            Self::Live => restore_archive(req, cancel, reporter),
            Self::Demo => demo_restore(req, cancel, reporter),
        }
    }
}

pub fn demo_config() -> Config {
    Config {
        default_target_dir: Some(PathBuf::from(r"E:\Backups")),
        default_format: ArchiveFormat::Zip,
        default_level: CompressionPreset::Balanced,
        default_zip_codec: ZipCodec::Deflate,
        default_layout: PackageLayout::MergedSingleArchive,
        name_prefix: "backup".into(),
        smart_store_bypass: true,
        zstd_threads: 0,
        bandizip_path: None,
        external_bandizip_verify: false,
    }
}

pub fn demo_volumes() -> Vec<VolumeIdentity> {
    vec![
        VolumeIdentity {
            canonical_id: r"\\?\Volume{DEMO-C-SSD}\".into(),
            serial_number: Some(0xC000_0001),
            display_drive: "C:".into(),
            free_bytes: 120 * 1024 * 1024 * 1024,
            total_bytes: 512 * 1024 * 1024 * 1024,
            is_unc: false,
        },
        VolumeIdentity {
            canonical_id: r"\\?\Volume{DEMO-E-HDD}\".into(),
            serial_number: Some(0xE000_0002),
            display_drive: "E:".into(),
            free_bytes: 1820 * 1024 * 1024 * 1024,
            total_bytes: 4000 * 1024 * 1024 * 1024,
            is_unc: false,
        },
    ]
}

fn demo_volume_for_path(path: &Path) -> VolumeIdentity {
    let s = path.to_string_lossy();
    let vols = demo_volumes();
    if s.to_ascii_uppercase().starts_with("E:") {
        vols[1].clone()
    } else {
        vols[0].clone()
    }
}

fn demo_plan(req: &ArchiveBackupRequest) -> ArchiveBackupBatchPlan {
    let target_vol = demo_volume_for_path(&req.target_dir);
    let mut checks = Vec::new();
    let mut issues = Vec::new();
    for src in &req.sources {
        let sv = demo_volume_for_path(src.path());
        let same = sv.is_same_physical_volume(&target_vol);
        let blocked = same && !req.allow_same_volume;
        if blocked {
            issues.push(PlanIssue {
                code: IssueCode::SameVolumeBlocked,
                blocking: true,
                message: format!(
                    "同盘备份已阻断：源 [{}] 与目标 [{}] 位于同一物理卷",
                    sv.display_drive, target_vol.display_drive
                ),
            });
        }
        checks.push(CrossVolumeStatus {
            source_volume: sv,
            target_volume: target_vol.clone(),
            same_volume: same,
            nested_overlap: false,
            blocked,
            reason: blocked.then(|| "同盘备份已阻断".into()),
        });
    }
    if req.sources.is_empty() {
        issues.push(PlanIssue {
            code: IssueCode::EmptySelection,
            blocking: true,
            message: "尚未选择任何源文件或文件夹".into(),
        });
    }

    let names = bftool_core::archive_backup::plan::preview_archive_names(
        &req.name_prefix,
        req.format,
        req.layout,
        &req.sources,
        Some("20261213_100000"),
    );
    let jobs: Vec<ArchiveJobPlan> = names
        .into_iter()
        .enumerate()
        .map(|(idx, name)| ArchiveJobPlan {
            job_id: format!("demo-job-{idx:02}"),
            requested_archive_name: name,
            format: req.format,
            level: req.level,
            zip_codec: req.zip_codec,
            smart_store_bypass: req.smart_store_bypass,
            zstd_threads: req.zstd_threads,
            layout: req.layout,
            sources: req.sources.clone(),
            entries: vec![PlannedFileEntry {
                archive_path: "演示项目/文档/设计稿.docx".into(),
                source_index: 0,
                source_anchor_dir: PathBuf::from(r"C:\Synthetic\演示项目"),
                source_relative_path: PathBuf::from(r"文档\设计稿.docx"),
                size: 12 * 1024 * 1024,
                mtime_utc: Utc::now().to_rfc3339(),
                file_identity: "demo:1".into(),
                smart_store_bypassed: true,
            }],
            total_files: 128,
            total_raw_bytes: 512 * 1024 * 1024,
            smart_store_files: 42,
            source_volumes: vec![demo_volumes()[0].clone()],
            target_volume: target_vol.clone(),
        })
        .collect();

    let total_files = jobs.iter().map(|j| j.total_files).sum();
    let total_raw_bytes = jobs.iter().map(|j| j.total_raw_bytes).sum();
    ArchiveBackupBatchPlan {
        request: req.clone(),
        target_volume: Some(target_vol),
        source_checks: checks,
        jobs,
        issues,
        total_files,
        total_raw_bytes,
        created_at_utc: Utc::now().to_rfc3339(),
    }
}

fn demo_run_backup(
    plan: &ArchiveBackupBatchPlan,
    cancel: &Arc<AtomicBool>,
    reporter: &dyn Reporter,
) -> Result<ArchiveBackupBatchSummary> {
    if plan.has_blocking_issues() {
        anyhow::bail!("计划存在阻断性问题");
    }
    let phases = [
        (ArchivePhase::Scanning, 0u64, 0u64),
        (ArchivePhase::Packing, 256 * 1024 * 1024, 160 * 1024 * 1024),
        (
            ArchivePhase::VerifyingStage,
            512 * 1024 * 1024,
            318 * 1024 * 1024,
        ),
        (
            ArchivePhase::Publishing,
            512 * 1024 * 1024,
            318 * 1024 * 1024,
        ),
    ];
    for (phase, read_b, arch_b) in phases {
        reporter.on_archive_progress(&ArchiveProgressSnapshot {
            phase,
            current_file: "演示项目/文档/设计稿.docx".into(),
            files_done: 64,
            files_total: 128,
            source_bytes_read: read_b,
            source_bytes_total: 512 * 1024 * 1024,
            archive_bytes_written: arch_b,
        });
        for _ in 0..8 {
            if cancel.load(Ordering::Acquire) {
                reporter.on_archive_progress(&ArchiveProgressSnapshot {
                    phase: ArchivePhase::Cancelled,
                    current_file: "【演示】已安全取消并清理 .part".into(),
                    ..ArchiveProgressSnapshot::default()
                });
                return Ok(ArchiveBackupBatchSummary {
                    outcome: ArchiveOutcome::Cancelled,
                    jobs: vec![],
                    total_files: 0,
                    total_raw_bytes: 0,
                    total_archive_bytes: 0,
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }

    let archive_name = plan
        .jobs
        .first()
        .map(|j| j.requested_archive_name.clone())
        .unwrap_or_else(|| "backup_20261213_100000.zip".into());
    let published_path = plan.request.target_dir.join(&archive_name);
    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::Completed,
        current_file: archive_name,
        files_done: 128,
        files_total: 128,
        source_bytes_read: 512 * 1024 * 1024,
        source_bytes_total: 512 * 1024 * 1024,
        archive_bytes_written: 318 * 1024 * 1024,
    });
    Ok(ArchiveBackupBatchSummary {
        outcome: ArchiveOutcome::Completed,
        jobs: vec![ArchiveJobSummary {
            job_id: "demo-job-00".into(),
            outcome: ArchiveOutcome::Completed,
            published: true,
            published_path: Some(published_path),
            format: plan.request.format,
            total_files: 128,
            total_raw_bytes: 512 * 1024 * 1024,
            archive_bytes: 318 * 1024 * 1024,
            outer_sha256: Some(
                "DEMO0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789AB".into(),
            ),
            manifest_sha256: Some(
                "DEMO999999999999999999999999999999999999999999999999999999999999".into(),
            ),
            bandizip_test: None,
            error_message: None,
        }],
        total_files: 128,
        total_raw_bytes: 512 * 1024 * 1024,
        total_archive_bytes: 318 * 1024 * 1024,
    })
}

fn demo_history(target_dir: &Path) -> Vec<ArchiveHistoryRecord> {
    let zip_name = "backup_20261213_093000.zip";
    let tz_name = "assets_20261212_211500.tar.zst";
    vec![
        ArchiveHistoryRecord {
            job_id: "demo-hist-01".into(),
            archive_name: zip_name.into(),
            archive_path: target_dir.join(zip_name),
            format: ArchiveFormat::Zip,
            state: JobState::Completed,
            recovered: false,
            archive_exists: true,
            finished_at_utc: "2026-12-13T01:30:00Z".into(),
            total_files: 342,
            total_raw_bytes: 1_280 * 1024 * 1024,
            archive_bytes: 794 * 1024 * 1024,
            outer_sha256: Some(
                "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789".into(),
            ),
            receipt: Some(JobReceipt {
                protocol: PROTOCOL_ID.into(),
                version: 2,
                job_id: "demo-hist-01".into(),
                state: JobState::Completed,
                recovered: false,
                finished_at_utc: "2026-12-13T01:30:00Z".into(),
                format: ArchiveFormat::Zip,
                published_archive_name: Some(zip_name.into()),
                published_file_identity: Some("demo:hist:1".into()),
                archive_bytes: 794 * 1024 * 1024,
                total_files: 342,
                total_raw_bytes: 1_280 * 1024 * 1024,
                outer_sha256: Some(
                    "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789".into(),
                ),
                manifest_sha256: Some(
                    "1111111111111111111111111111111111111111111111111111111111111111".into(),
                ),
                error_message: None,
                bandizip_test: None,
            }),
        },
        ArchiveHistoryRecord {
            job_id: "demo-hist-02".into(),
            archive_name: tz_name.into(),
            archive_path: target_dir.join(tz_name),
            format: ArchiveFormat::TarZst,
            state: JobState::Completed,
            recovered: false,
            archive_exists: true,
            finished_at_utc: "2026-12-12T13:15:00Z".into(),
            total_files: 12_400,
            total_raw_bytes: 640 * 1024 * 1024,
            archive_bytes: 215 * 1024 * 1024,
            outer_sha256: Some(
                "9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA".into(),
            ),
            receipt: None,
        },
    ]
}

fn demo_verify(
    target: &Path,
    mode: VerifyMode,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<Vec<ArchiveVerifyReport>> {
    if cancel.load(Ordering::Acquire) {
        anyhow::bail!("校验已取消");
    }
    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::VerifyingArchive,
        current_file: target.display().to_string(),
        files_done: 342,
        files_total: 342,
        source_bytes_read: 1_280 * 1024 * 1024,
        source_bytes_total: 1_280 * 1024 * 1024,
        archive_bytes_written: 794 * 1024 * 1024,
    });
    std::thread::sleep(std::time::Duration::from_millis(30));
    let fmt =
        ArchiveFormat::detect_from_name(&target.to_string_lossy()).unwrap_or(ArchiveFormat::Zip);
    Ok(vec![ArchiveVerifyReport {
        archive_path: target.to_path_buf(),
        format: fmt,
        mode,
        ok: true,
        has_receipt_anchor: true,
        archive_bytes: 794 * 1024 * 1024,
        actual_outer_sha256: "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789"
            .into(),
        expected_outer_sha256: Some(
            "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789".into(),
        ),
        files_checked: 342,
        total_raw_bytes: 1_280 * 1024 * 1024,
        bandizip_test: None,
        issues: vec![],
    }])
}

fn demo_restore(
    req: &RestoreRequest,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<RestoreSummary> {
    if cancel.load(Ordering::Acquire) {
        anyhow::bail!("还原已取消");
    }
    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::Restoring,
        current_file: "演示项目/文档/设计稿.docx".into(),
        files_done: 342,
        files_total: 342,
        source_bytes_read: 1_280 * 1024 * 1024,
        source_bytes_total: 1_280 * 1024 * 1024,
        archive_bytes_written: 1_280 * 1024 * 1024,
    });
    std::thread::sleep(std::time::Duration::from_millis(30));
    Ok(RestoreSummary {
        archive_path: req.archive_path.clone(),
        destination_dir: req.destination_dir.clone(),
        files_restored: 342,
        bytes_restored: 1_280 * 1024 * 1024,
        keepboth_renamed: 0,
        sha256_verified: 342,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bftool_core::archive_backup::ArchiveSourceItem;
    use bftool_core::filter::DirectoryOptions;
    use bftool_core::reporter::NoopReporter;

    #[test]
    fn demo_backend_detects_same_vs_cross_volume_in_memory() {
        let same = Backend::Demo
            .check_cross_volume(Path::new(r"C:\Work"), Path::new(r"C:\Backups"), false)
            .unwrap();
        assert!(same.blocked);
        assert!(same.same_volume);

        let cross = Backend::Demo
            .check_cross_volume(Path::new(r"C:\Work"), Path::new(r"E:\Backups"), false)
            .unwrap();
        assert!(!cross.blocked);
        assert!(!cross.same_volume);

        let req = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: PathBuf::from(r"C:\Work"),
                options: DirectoryOptions::default(),
            }],
            PathBuf::from(r"E:\Backups"),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = Backend::Demo
            .plan_backup(&req, &cancel, &NoopReporter)
            .unwrap();
        assert!(!plan.has_blocking_issues());
        let sum = Backend::Demo
            .run_backup(&plan, &cancel, &NoopReporter)
            .unwrap();
        assert_eq!(sum.outcome, ArchiveOutcome::Completed);
    }
}
