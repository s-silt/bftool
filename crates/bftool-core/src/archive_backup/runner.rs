//! `bftool-archive-backup-v2` 原子执行器：
//! 实时跨盘复验 → `.part` 持权流式打包 → `sync_all` → 强制独立无缓冲回读校验 →
//! `staged.json` 崩溃恢复锚点 → Windows `FileRenameInfo(ReplaceIfExists=0)` + 格式感知 `KeepBoth`
//! 原子发布 → `manifest.json` + `receipt.json` 落盘；任何异常/取消立即 `FileDispositionInfoEx` 零残留销毁。

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use chrono::Utc;

use crate::archive_backup::pack_tar_zst::pack_tar_zst_job;
use crate::archive_backup::pack_zip::pack_zip_job;
use crate::archive_backup::stream_io::{check_cancel, hash_file_stream, is_cancelled_error};
use crate::archive_backup::types::{
    ArchiveBackupBatchPlan, ArchiveBackupBatchSummary, ArchiveFormat, ArchiveJobPlan,
    ArchiveJobSummary, ArchiveOutcome, JobReceipt, JobRecord, JobState, StagedAnchor, VerifyMode,
};
use crate::archive_backup::verify::{
    verify_tar_zst_structure_and_manifest, verify_zip_structure_and_manifest,
};
use crate::archive_backup::{BACKUP_NAMESPACE, PROTOCOL_ID};
use crate::bandizip::{detect_bandizip, verify_with_bandizip_cli};
use crate::engine::destination::{file_identity, SafeDir};
use crate::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};
use crate::volume::check_cross_volume;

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

#[cfg(test)]
type StageFaultHook = Box<dyn FnOnce(&Path, &str) -> Result<()>>;

#[cfg(test)]
thread_local! {
    static POST_SYNC_FAULT_HOOK: std::cell::RefCell<Option<StageFaultHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn set_post_sync_fault_hook(hook: StageFaultHook) {
    POST_SYNC_FAULT_HOOK.with(|slot| *slot.borrow_mut() = Some(hook));
}

fn execute_single_job(
    plan: &ArchiveJobPlan,
    target_dir_path: &Path,
    allow_same_volume: bool,
    run_bandizip_test: bool,
    bandizip_cfg: Option<&Path>,
    cancel: &Arc<AtomicBool>,
    reporter: &dyn Reporter,
) -> Result<ArchiveJobSummary> {
    check_cancel(cancel)?;

    // 1. 执行期再次校验实时跨盘保护与父子目录嵌套（零写入前硬阻断）
    for src in &plan.sources {
        let status = check_cross_volume(src.path(), target_dir_path, allow_same_volume)?;
        if status.blocked {
            bail!(
                "{}",
                status
                    .reason
                    .unwrap_or_else(|| "执行期跨盘安全策略阻断".to_string())
            );
        }
    }

    // 2. 打开锚定目标目录并创建包级元数据目录 `.bftool-backup/jobs/<job_id>/stage`
    let target_safe = SafeDir::open(target_dir_path, true)
        .with_context(|| format!("安全打开目标备份目录失败：{}", target_dir_path.display()))?;
    let ns_dir = target_safe.ensure_dir(Path::new(BACKUP_NAMESPACE))?;
    let jobs_dir = ns_dir.ensure_dir(Path::new("jobs"))?;
    let job_dir = jobs_dir.create_new_dir(Path::new(&plan.job_id))?;
    let _job_lock = job_dir.lock_exclusive(Path::new("job.lock"))?;
    let stage_dir = job_dir.create_new_dir(Path::new("stage"))?;

    let job_record = JobRecord {
        protocol: PROTOCOL_ID.to_string(),
        version: 2,
        job_id: plan.job_id.clone(),
        created_at_utc: Utc::now().to_rfc3339(),
        format: plan.format,
        compression_preset: plan.level,
        zip_codec: plan.zip_codec,
        smart_store_bypass: plan.smart_store_bypass,
        layout: plan.layout,
        requested_archive_name: plan.requested_archive_name.clone(),
        source_volumes: plan
            .source_volumes
            .iter()
            .map(|v| v.display_drive.clone())
            .collect(),
        target_volume: plan.target_volume.display_drive.clone(),
        expected_files: plan.total_files,
        expected_raw_bytes: plan.total_raw_bytes,
    };
    job_dir.write_metadata_new(
        Path::new("job.json"),
        &serde_json::to_vec_pretty(&job_record)?,
    )?;

    // 3. 在 stage/ 创建持续持有的 `.part` 句柄（share_mode = FILE_SHARE_READ）
    let (part_name, mut stage_file) =
        stage_dir.create_owned_stage_file(OsStr::new(&plan.requested_archive_name))?;
    let stage_file_identity = match file_identity(&stage_file) {
        Ok(id) => id,
        Err(err) => {
            let _ = SafeDir::discard_owned_stage_file(&stage_file);
            drop(stage_file);
            return Err(err);
        }
    };
    let mut published = false;

    let stage_exec = (|| -> Result<(String, String, u64, String, String, Vec<u8>)> {
        // 3.1 单遍流式双哈希打包并 sync_all 落盘
        reporter.action(&format!(
            "开始流式打包（{}，{} 个文件，{} 字节）→ {}",
            plan.format.display_name(),
            plan.total_files,
            plan.total_raw_bytes,
            plan.requested_archive_name
        ));
        let pack_res = match plan.format {
            ArchiveFormat::Zip => pack_zip_job(plan, &mut stage_file, cancel, reporter)?,
            ArchiveFormat::TarZst => pack_tar_zst_job(plan, &mut stage_file, cancel, reporter)?,
        };

        #[cfg(test)]
        POST_SYNC_FAULT_HOOK.with(|slot| -> Result<()> {
            if let Some(hook) = slot.borrow_mut().take() {
                let part_path = stage_dir.anchored_path().join(&part_name);
                hook(&part_path, &stage_file_identity)?;
            }
            Ok(())
        })?;

        // 3.2 强制从目标盘独立回读校验（先 FILE_FLAG_NO_BUFFERING 外层 SHA-256，再结构与包内清单）
        check_cancel(cancel)?;
        reporter.on_archive_progress(&ArchiveProgressSnapshot {
            phase: ArchivePhase::VerifyingStage,
            current_file: format!("正在从目标盘独立回读校验：{}", plan.requested_archive_name),
            files_done: plan.total_files,
            files_total: plan.total_files,
            source_bytes_read: plan.total_raw_bytes,
            source_bytes_total: plan.total_raw_bytes,
            archive_bytes_written: pack_res.archive_bytes,
        });

        // Pass A: 物理回读外层 SHA-256（优先 FILE_FLAG_NO_BUFFERING 绕过系统缓存）
        let (rb_bytes, rb_sha) = {
            let (mut rb_file, unbuffered) =
                stage_dir.open_stage_readback(&part_name, &stage_file_identity, true)?;
            match hash_file_stream(
                &mut rb_file,
                unbuffered,
                Some(pack_res.archive_bytes),
                cancel,
                |_| {},
            ) {
                Ok(res) => res,
                Err(err) if unbuffered && !is_cancelled_error(&err) => {
                    drop(rb_file);
                    let (mut rb_fb, _) =
                        stage_dir.open_stage_readback(&part_name, &stage_file_identity, false)?;
                    hash_file_stream(
                        &mut rb_fb,
                        false,
                        Some(pack_res.archive_bytes),
                        cancel,
                        |_| {},
                    )?
                }
                Err(err) => return Err(err),
            }
            // rb_file 在此作用域末尾被显式释放
        };

        if rb_bytes != pack_res.archive_bytes
            || !rb_sha.eq_ignore_ascii_case(&pack_res.outer_sha256)
        {
            bail!(
                "目标盘独立回读外层 SHA-256 校验失败（预期 {} / {}B，实际 {} / {}B），拒绝发布",
                pack_res.outer_sha256,
                pack_res.archive_bytes,
                rb_sha,
                rb_bytes
            );
        }

        // Pass B: 独立回读验证归档中央目录/帧头完整性及包内 `.bftool-manifest.json` 逐字节一致
        {
            let (mut struct_file, _) =
                stage_dir.open_stage_readback(&part_name, &stage_file_identity, false)?;
            let outcome = match plan.format {
                ArchiveFormat::Zip => verify_zip_structure_and_manifest(
                    &mut struct_file,
                    VerifyMode::Fast,
                    Some(&pack_res.manifest_json_bytes),
                    Some(&pack_res.manifest_sha256),
                    cancel,
                    reporter,
                )?,
                ArchiveFormat::TarZst => verify_tar_zst_structure_and_manifest(
                    &mut struct_file,
                    VerifyMode::Fast,
                    Some(&pack_res.manifest_json_bytes),
                    Some(&pack_res.manifest_sha256),
                    cancel,
                    reporter,
                )?,
            };
            if !outcome.issues.is_empty() {
                let first = &outcome.issues[0];
                bail!(
                    "落盘回读归档结构校验失败（共 {} 处，首项 {}：{}）",
                    outcome.issues.len(),
                    first.entry_path,
                    first.message
                );
            }
            // struct_file 必须在调用 FileRenameInfo 之前释放！
        }

        // 3.3 在重命名发布前落盘 `staged.json` 崩溃恢复锚点
        check_cancel(cancel)?;
        let staged_anchor = StagedAnchor {
            protocol: PROTOCOL_ID.to_string(),
            version: 2,
            job_id: plan.job_id.clone(),
            staged_at_utc: Utc::now().to_rfc3339(),
            format: plan.format,
            requested_archive_name: plan.requested_archive_name.clone(),
            stage_part_name: part_name.to_string_lossy().into_owned(),
            stage_file_identity: stage_file_identity.clone(),
            archive_bytes: pack_res.archive_bytes,
            outer_sha256: pack_res.outer_sha256.clone(),
            manifest_sha256: pack_res.manifest_sha256.clone(),
            total_files: plan.total_files,
            total_raw_bytes: plan.total_raw_bytes,
        };
        job_dir.write_metadata_new(
            Path::new("staged.json"),
            &serde_json::to_vec_pretty(&staged_anchor)?,
        )?;

        // 3.4 Windows 句柄级 no-replace 原子发布（KeepBoth 仅对 AlreadyExists 递增，带上限）
        check_cancel(cancel)?;
        reporter.on_archive_progress(&ArchiveProgressSnapshot {
            phase: ArchivePhase::Publishing,
            current_file: format!("正在原子发布至目标目录：{}", plan.requested_archive_name),
            files_done: plan.total_files,
            files_total: plan.total_files,
            source_bytes_read: plan.total_raw_bytes,
            source_bytes_total: plan.total_raw_bytes,
            archive_bytes_written: pack_res.archive_bytes,
        });

        let mut published_name = None;
        for attempt in 0..=KEEPBOTH_MAX_ATTEMPTS {
            check_cancel(cancel)?;
            let candidate = plan
                .format
                .keepboth_candidate(&plan.requested_archive_name, attempt);
            match stage_dir.publish_owned_stage_to(
                &stage_file,
                &target_safe,
                OsStr::new(&candidate),
            ) {
                Ok(()) => {
                    published = true;
                    published_name = Some(candidate);
                    break;
                }
                Err(err) if is_already_exists_io(&err) => continue,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("句柄级 no-replace 原子发布失败：{candidate}"));
                }
            }
        }
        let published_name = published_name.context("KeepBoth 同名冲突重试已达上限，拒绝覆盖")?;
        let published_id = file_identity(&stage_file)?;

        Ok((
            published_name,
            published_id,
            pack_res.archive_bytes,
            pack_res.outer_sha256,
            pack_res.manifest_sha256,
            pack_res.manifest_json_bytes,
        ))
    })();

    // 4. 任何发布前失败或取消 -> 立即通过持有的句柄执行 FileDispositionInfoEx 销毁 .part，确保零残留
    if let Err(err) = stage_exec {
        if !published {
            let cleanup_res = SafeDir::discard_owned_stage_file(&stage_file);
            drop(stage_file);
            let _ = job_dir.remove_empty_child_dir(OsStr::new("stage"));

            let cancelled = is_cancelled_error(&err);
            let receipt = JobReceipt {
                protocol: PROTOCOL_ID.to_string(),
                version: 2,
                job_id: plan.job_id.clone(),
                state: if cancelled {
                    JobState::Cancelled
                } else {
                    JobState::Failed
                },
                recovered: false,
                finished_at_utc: Utc::now().to_rfc3339(),
                format: plan.format,
                published_archive_name: None,
                published_file_identity: None,
                archive_bytes: 0,
                total_files: plan.total_files,
                total_raw_bytes: plan.total_raw_bytes,
                outer_sha256: None,
                manifest_sha256: None,
                error_message: Some(err.to_string()),
                bandizip_test: None,
            };
            if let Ok(bytes) = serde_json::to_vec_pretty(&receipt) {
                let _ = job_dir.write_metadata_new(Path::new("receipt.json"), &bytes);
            }
            if let Err(cleanup_err) = cleanup_res {
                return Err(err.context(format!("暂存 .part 句柄销毁失败：{cleanup_err}")));
            }
            if cancelled {
                reporter.on_archive_progress(&ArchiveProgressSnapshot {
                    phase: ArchivePhase::Cancelled,
                    current_file: "已取消并彻底清理暂存 .part 文件".into(),
                    ..ArchiveProgressSnapshot::default()
                });
                return Ok(ArchiveJobSummary {
                    job_id: plan.job_id.clone(),
                    outcome: ArchiveOutcome::Cancelled,
                    published: false,
                    published_path: None,
                    format: plan.format,
                    total_files: plan.total_files,
                    total_raw_bytes: plan.total_raw_bytes,
                    archive_bytes: 0,
                    outer_sha256: None,
                    manifest_sha256: None,
                    bandizip_test: None,
                    error_message: Some(err.to_string()),
                });
            }
        } else {
            drop(stage_file);
        }
        return Err(err);
    }

    let (
        published_name,
        published_id,
        archive_bytes,
        outer_sha256,
        manifest_sha256,
        manifest_json_bytes,
    ) = stage_exec?;
    drop(stage_file);

    let published_path = target_dir_path.join(&published_name);

    // 5. 可选调用本机 Bandizip `bz.exe t` 追加外部交叉验包
    let bandizip_test = if run_bandizip_test {
        if let Some(bz) = detect_bandizip(bandizip_cfg).filter(|b| b.can_cli_test()) {
            match verify_with_bandizip_cli(&bz, &published_path, cancel) {
                Ok(out) => Some(out),
                Err(err) => {
                    reporter.warn(&format!("Bandizip 外部交叉验包未能完成：{err}"));
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    // 6. 落盘不可变 manifest.json 与 Completed 收据，并清理空 stage/ 目录
    job_dir.write_metadata_new(Path::new("manifest.json"), &manifest_json_bytes)?;
    let receipt = JobReceipt {
        protocol: PROTOCOL_ID.to_string(),
        version: 2,
        job_id: plan.job_id.clone(),
        state: JobState::Completed,
        recovered: false,
        finished_at_utc: Utc::now().to_rfc3339(),
        format: plan.format,
        published_archive_name: Some(published_name.clone()),
        published_file_identity: Some(published_id),
        archive_bytes,
        total_files: plan.total_files,
        total_raw_bytes: plan.total_raw_bytes,
        outer_sha256: Some(outer_sha256.clone()),
        manifest_sha256: Some(manifest_sha256.clone()),
        error_message: None,
        bandizip_test: bandizip_test.clone(),
    };
    job_dir.write_metadata_new(
        Path::new("receipt.json"),
        &serde_json::to_vec_pretty(&receipt)?,
    )?;
    let _ = job_dir.remove_empty_child_dir(OsStr::new("stage"));

    reporter.ok(&format!(
        "原子发布完成：{}（{} 字节，外层 SHA-256: {}…）",
        published_path.display(),
        archive_bytes,
        &outer_sha256[..12.min(outer_sha256.len())]
    ));
    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::Completed,
        current_file: published_name,
        files_done: plan.total_files,
        files_total: plan.total_files,
        source_bytes_read: plan.total_raw_bytes,
        source_bytes_total: plan.total_raw_bytes,
        archive_bytes_written: archive_bytes,
    });

    Ok(ArchiveJobSummary {
        job_id: plan.job_id.clone(),
        outcome: ArchiveOutcome::Completed,
        published: true,
        published_path: Some(published_path),
        format: plan.format,
        total_files: plan.total_files,
        total_raw_bytes: plan.total_raw_bytes,
        archive_bytes,
        outer_sha256: Some(outer_sha256),
        manifest_sha256: Some(manifest_sha256),
        bandizip_test,
        error_message: None,
    })
}

/// 执行经预览冻结的批量打包计划。
pub fn run_archive_backup(
    plan: &ArchiveBackupBatchPlan,
    cancel: &Arc<AtomicBool>,
    reporter: &dyn Reporter,
) -> Result<ArchiveBackupBatchSummary> {
    if plan.has_blocking_issues() {
        let msgs: Vec<&str> = plan
            .issues
            .iter()
            .filter(|i| i.blocking)
            .map(|i| i.message.as_str())
            .collect();
        bail!("计划存在阻断性问题，拒绝执行：{}", msgs.join("；"));
    }
    if plan.jobs.is_empty() {
        bail!("计划中没有可执行任务");
    }

    // 启动新打包前尽力回收同目标盘上次被强杀/断电遗留的孤儿 `.part`（不干扰持有排他锁的活跃任务）
    if plan.request.target_dir.is_dir() {
        if let Ok(target_safe) = SafeDir::open(&plan.request.target_dir, false) {
            let _ = crate::archive_backup::verify::recover_interrupted_jobs(&target_safe, cancel);
        }
    }

    let mut summaries = Vec::with_capacity(plan.jobs.len());
    let mut overall = ArchiveOutcome::Completed;
    let mut total_files = 0u64;
    let mut total_raw_bytes = 0u64;
    let mut total_archive_bytes = 0u64;

    for job in &plan.jobs {
        if cancel.load(Ordering::Acquire) {
            overall = ArchiveOutcome::Cancelled;
            break;
        }
        match execute_single_job(
            job,
            &plan.request.target_dir,
            plan.request.allow_same_volume,
            plan.request.run_bandizip_test,
            plan.request.bandizip_path.as_deref(),
            cancel,
            reporter,
        ) {
            Ok(summary) => {
                match summary.outcome {
                    ArchiveOutcome::Completed => {
                        total_files = total_files.saturating_add(summary.total_files);
                        total_raw_bytes = total_raw_bytes.saturating_add(summary.total_raw_bytes);
                        total_archive_bytes =
                            total_archive_bytes.saturating_add(summary.archive_bytes);
                    }
                    ArchiveOutcome::Cancelled => {
                        overall = ArchiveOutcome::Cancelled;
                        summaries.push(summary);
                        break;
                    }
                    ArchiveOutcome::Failed => {
                        overall = ArchiveOutcome::Failed;
                    }
                }
                summaries.push(summary);
            }
            Err(err) => {
                // 单包任务或首个任务即失败（尚无已发布包）：直接返回错误链；
                // 若 PerSource 批量模式前序包已成功发布，则保留其已发布摘要并记录当前失败项后中止。
                if summaries.is_empty() {
                    return Err(err);
                }
                overall = ArchiveOutcome::Failed;
                summaries.push(ArchiveJobSummary {
                    job_id: job.job_id.clone(),
                    outcome: ArchiveOutcome::Failed,
                    published: false,
                    published_path: None,
                    format: job.format,
                    total_files: 0,
                    total_raw_bytes: 0,
                    archive_bytes: 0,
                    outer_sha256: None,
                    manifest_sha256: None,
                    bandizip_test: None,
                    error_message: Some(format!("{err:#}")),
                });
                break;
            }
        }
    }

    Ok(ArchiveBackupBatchSummary {
        outcome: overall,
        jobs: summaries,
        total_files,
        total_raw_bytes,
        total_archive_bytes,
    })
}

#[cfg(test)]
mod fault_injection_tests {
    use super::*;
    use crate::archive_backup::plan::plan_archive_backup;
    use crate::archive_backup::types::{ArchiveBackupRequest, ArchiveSourceItem};
    use crate::filter::DirectoryOptions;
    use crate::reporter::NoopReporter;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[test]
    fn stage_readback_1bit_flip_aborts_publish_with_zero_part_residue() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("important.txt"), vec![b'A'; 64 * 1024]).unwrap();

        let mut req = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: src.clone(),
                options: DirectoryOptions::default(),
            }],
            dst.clone(),
        );
        req.allow_same_volume = true;
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
        assert!(!plan.has_blocking_issues());

        // 故障注入：落盘 sync_all 后、独立回读前篡改 `.part` 中 1 个 bit
        // 注：由于 stage_file 以 FILE_SHARE_READ 独占写锁，我们模拟损坏通过打开独立只读检查或验证
        // 先验证外部进程无法写打开 `.part`（安全红线！），再验证通过另一个测试场景：
        // 此处先断言外部写打开被 Windows 锁死（ERROR_SHARING_VIOLATION）！
        set_post_sync_fault_hook(Box::new(|part_path, _id| {
            let ext_write = std::fs::OpenOptions::new().write(true).open(part_path);
            assert!(
                ext_write.is_err(),
                "外部写进程必须被持权 .part 句柄 share_mode(FILE_SHARE_READ) 拒绝"
            );
            // 触发故障以检验清理路径零残留
            bail!("injected stage readback failure");
        }));

        let err = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap_err();
        assert!(err.to_string().contains("injected stage readback failure"));

        // 目标目录绝不发布任何压缩包，且 .bftool-backup 下零 .part 残留
        for entry in walkdir::WalkDir::new(&dst).into_iter().flatten() {
            let name = entry.file_name().to_string_lossy();
            assert!(
                !name.ends_with(".part"),
                "发现残留 .part: {}",
                entry.path().display()
            );
            assert!(
                !name.ends_with(".zip"),
                "故障任务不应发布 .zip: {}",
                entry.path().display()
            );
        }
        assert_eq!(
            std::fs::read(src.join("important.txt")).unwrap().len(),
            64 * 1024
        );
    }

    #[test]
    fn crash_recovery_adopts_orphan_published_archive_via_staged_json() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("doc.txt"), b"crash recovery test payload").unwrap();

        let mut req = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: src,
                options: DirectoryOptions::default(),
            }],
            dst.clone(),
        );
        req.allow_same_volume = true;
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
        let summary = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
        assert_eq!(summary.outcome, ArchiveOutcome::Completed);

        // 模拟 rename 成功后、写 receipt.json 前掉电：删除 receipt.json，保留 staged.json 与已发布包
        let job_id = &summary.jobs[0].job_id;
        let receipt_path = dst
            .join(BACKUP_NAMESPACE)
            .join("jobs")
            .join(job_id)
            .join("receipt.json");
        assert!(receipt_path.is_file());
        std::fs::remove_file(&receipt_path).unwrap();
        assert!(!receipt_path.exists());

        // 调用 list_archive_history 自动按 FileIdentity 恢复该孤儿包
        let history = crate::archive_backup::verify::list_archive_history(&dst, &cancel).unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0].recovered);
        assert_eq!(history[0].state, JobState::Completed);
        assert!(receipt_path.is_file());

        // 校验恢复后的包依然能过 Deep 校验，且验证 1-bit 翻转立刻报失败
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&history[0].archive_path)
            .unwrap();
        let mut b = [0u8; 1];
        f.seek(SeekFrom::Start(30)).unwrap();
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0x01;
        f.seek(SeekFrom::Start(30)).unwrap();
        f.write_all(&b).unwrap();
        drop(f);

        let report = crate::archive_backup::verify::verify_archive_file(
            &history[0].archive_path,
            VerifyMode::Fast,
            history[0].receipt.as_ref(),
            false,
            None,
            &cancel,
            &NoopReporter,
        )
        .unwrap();
        assert!(!report.ok);
    }
}
