//! 实盘验收仅在明确指定目标时运行。辅助门禁测试只读写自身临时目录。
use super::{
    guard::CheckedTarget, plan_archive_backup, run_archive_backup, verify_archive_file,
    ArchiveBackupRequest, ArchiveOutcome, ArchiveSourceItem, VerifyMode,
};
use crate::reporter::NoopReporter;
use crate::volume::{check_anchored, stable_directory_path, CrossVolumeStatus};
use std::{
    ffi::OsStr,
    fs,
    path::Path,
    sync::{atomic::AtomicBool, Arc},
};

// 将是否启用与执行分开，允许合成测试注入失败而不改动进程环境或访问其他磁盘。
fn require_real_volume_run(
    enabled: Option<&OsStr>,
    target: Option<&Path>,
    run: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    if enabled.is_none_or(|v| v == "0") {
        eprintln!("未启用实盘验收，本次结果不计入硬件验收");
        return Ok(());
    }
    anyhow::ensure!(
        enabled == Some(OsStr::new("1")),
        "BFTOOL_REAL_VOLUME_TESTS 仅接受 0 或 1"
    );
    let root = target
        .filter(|p| p.is_absolute() && p.is_dir())
        .ok_or_else(|| anyhow::anyhow!("须用 BFTOOL_REAL_VOLUME_TARGET 指定已存在的绝对目录"))?;
    run(root)
}

#[test]
fn real_volume_gate_propagates_failures() {
    let enabled = Some(OsStr::new("1"));
    require_real_volume_run(None, None, |_| panic!("未启用时不应执行")).unwrap();
    assert!(require_real_volume_run(enabled, None, |_| panic!()).is_err());
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("absent");
    assert!(require_real_volume_run(enabled, Some(&missing), |_| panic!()).is_err());
    let err = require_real_volume_run(enabled, Some(tmp.path()), |_| {
        anyhow::bail!("模拟目标目录不可写")
    })
    .unwrap_err();
    assert!(err.to_string().contains("模拟目标目录不可写"));
}

// 不枚举或自动选择盘符。先验证指定目录，再独占创建临时子目录。
fn real_volume_fixture(
    src: &Path,
    root: &Path,
) -> anyhow::Result<(CheckedTarget, CrossVolumeStatus, tempfile::TempDir)> {
    let (target, suffix) = CheckedTarget::pin(root)?;
    anyhow::ensure!(suffix.as_os_str().is_empty(), "验收根已消失");
    let status = check_anchored(src, &target.dir, true, false)?;
    anyhow::ensure!(!status.blocked, "实盘验收无法跨盘：{:?}", status.reason);
    target.check_binding()?;
    let dst = tempfile::tempdir_in(stable_directory_path(&target.dir)?)?;
    Ok((target, status, dst))
}

#[test]
fn real_volume_fixture_rejects_same_volume_before_creating_child() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let root = tmp.path().join("root");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(real_volume_fixture(&src, &root).is_err());
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

#[test]
fn real_volume_acceptance_when_requested() -> anyhow::Result<()> {
    let target = std::env::var_os("BFTOOL_REAL_VOLUME_TARGET");
    require_real_volume_run(
        std::env::var_os("BFTOOL_REAL_VOLUME_TESTS").as_deref(),
        target.as_deref().map(Path::new),
        |root| {
            if !cfg!(windows) {
                anyhow::bail!("实盘验收仅支持 Windows");
            }
            let src = tempfile::tempdir()?;
            let sample = src.path().join("alpha.txt");
            fs::write(&sample, b"cross volume")?;
            let (pinned, status, dst) = real_volume_fixture(src.path(), root)?;
            let cancel = Arc::new(AtomicBool::new(false));
            let request = ArchiveBackupRequest::new(
                vec![ArchiveSourceItem::File {
                    path: sample.clone(),
                }],
                dst.path().to_owned(),
            );
            assert!(!request.allow_same_volume);
            let plan = plan_archive_backup(&request, &cancel, &NoopReporter)?;
            assert!(
                !plan.has_blocking_issues(),
                "实盘预览失败：{:?}",
                plan.issues
            );
            let result = run_archive_backup(&plan, &cancel, &NoopReporter)?;
            assert_eq!(result.outcome, ArchiveOutcome::Completed);
            assert_eq!(result.jobs.len(), 1);
            assert!(result.jobs[0].published);
            let published = result.jobs[0]
                .published_path
                .as_ref()
                .expect("缺少实盘发布路径");
            let history = super::list_archive_history(dst.path(), &cancel)?;
            anyhow::ensure!(
                history.len() == 1 && history[0].archive_path == *published,
                "发布路径和收据不一致"
            );
            let receipt = history[0]
                .receipt
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("缺少实盘发布收据"))?;
            let report = verify_archive_file(
                published,
                VerifyMode::Deep,
                Some(receipt),
                false,
                None,
                &cancel,
                &NoopReporter,
            )?;
            assert!(report.ok, "实盘深度校验失败：{:?}", report.issues);
            assert_eq!(report.files_checked, 1);
            assert_eq!(fs::read(sample)?, b"cross volume");
            for entry in walkdir::WalkDir::new(dst.path()) {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy();
                anyhow::ensure!(
                    !name.ends_with(".part") && !name.ends_with(".bftool-meta-tmp"),
                    "发现暂存残留"
                );
            }
            pinned.check_binding()?;
            dst.close()?;
            src.close()?;
            eprintln!(
                "实盘验收完成：{} -> {}，已发布并深度校验 1 个文件",
                status.source_volume.canonical_id, status.target_volume.canonical_id
            );
            Ok(())
        },
    )
}
