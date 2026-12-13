//! All fixtures are disposable local paths. No disk selection or device changes.
use std::fs;
use std::path::Path;
use std::sync::{atomic::AtomicBool, Arc};

use bftool_core::archive_backup::{
    plan_archive_backup, run_archive_backup, ArchiveBackupBatchPlan, ArchiveBackupRequest,
    ArchiveSourceItem, PackageLayout, BACKUP_NAMESPACE,
};
use bftool_core::reporter::NoopReporter;

fn preview(sources: Vec<ArchiveSourceItem>, dst: &Path) -> ArchiveBackupBatchPlan {
    let mut r = ArchiveBackupRequest::new(sources, dst.to_owned());
    r.allow_same_volume = true;
    r.layout = PackageLayout::PerSourceArchive;
    let plan = plan_archive_backup(&r, &AtomicBool::new(false), &NoopReporter).unwrap();
    assert!(!plan.has_blocking_issues(), "{:?}", plan.issues);
    plan
}

fn rejected(plan: &ArchiveBackupBatchPlan, expected: &str) {
    let err =
        run_archive_backup(plan, &Arc::new(AtomicBool::new(false)), &NoopReporter).unwrap_err();
    assert!(format!("{err:#}").contains(expected), "{err:#}");
}

#[test]
fn stale_second_source_stops_entire_batch_before_recovery() {
    for cause in ["missing", "directory", "replaced", "resized"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src");
        let dst = root.join("dst");
        let orphan = dst.join(BACKUP_NAMESPACE).join("jobs/old/stage");
        fs::create_dir(&src).unwrap();
        fs::create_dir_all(&orphan).unwrap();
        fs::write(orphan.join("untouched.part"), b"held").unwrap();
        let first = src.join("a");
        let second = src.join("b");
        fs::write(&first, b"one").unwrap();
        fs::write(&second, b"two").unwrap();
        let plan = preview(
            vec![
                ArchiveSourceItem::File {
                    path: first.clone(),
                },
                ArchiveSourceItem::File {
                    path: second.clone(),
                },
            ],
            &dst,
        );
        assert_eq!(plan.jobs.len(), 2);
        fs::rename(&second, src.join("old")).unwrap();
        let reason = match cause {
            "missing" => "源已不存在",
            "directory" => {
                fs::create_dir(&second).unwrap();
                "源类型已变化"
            }
            "replaced" => {
                fs::write(&second, b"two").unwrap();
                "源文件身份"
            }
            _ => {
                fs::rename(src.join("old"), &second).unwrap();
                fs::write(&second, b"longer").unwrap();
                "源文件身份"
            }
        };
        rejected(&plan, reason);
        assert_eq!(fs::read(&first).unwrap(), b"one");
        assert_eq!(fs::read(orphan.join("untouched.part")).unwrap(), b"held");
        assert_eq!(fs::read_dir(orphan.parent().unwrap()).unwrap().count(), 1);
        assert_eq!(
            fs::read_dir(dst.join(BACKUP_NAMESPACE).join("jobs"))
                .unwrap()
                .count(),
            1
        );
    }
}

#[test]
fn missing_descendant_and_changed_source_directory_cannot_create_target() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("missing/output");
    let old = tmp.path().join("old");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("x.txt"), b"source").unwrap();
    let plan = preview(
        vec![ArchiveSourceItem::Directory {
            path: src.clone(),
            options: Default::default(),
        }],
        &dst,
    );
    fs::rename(&src, &old).unwrap();
    rejected(&plan, "源已不存在");
    fs::create_dir(&src).unwrap();
    fs::rename(old.join("x.txt"), src.join("x.txt")).unwrap();
    rejected(&plan, "源根目录已变化");
    fs::rename(src.join("x.txt"), old.join("x.txt")).unwrap();
    fs::remove_dir(&src).unwrap();
    fs::rename(&old, &src).unwrap();
    fs::rename(src.join("x.txt"), src.join("saved.txt")).unwrap();
    rejected(&plan, "安全只读打开源文件失败");
    assert!(!dst.parent().unwrap().exists());
    assert_eq!(fs::read(src.join("saved.txt")).unwrap(), b"source");
}

#[test]
fn changed_target_or_existing_ancestor_is_rejected_before_writes() {
    for leaf in ["", "new/sub"] {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let anchor = tmp.path().join("target");
        let old = tmp.path().join("old");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&anchor).unwrap();
        let path = src.join("x.txt");
        fs::write(&path, b"test").unwrap();
        let plan = preview(vec![ArchiveSourceItem::File { path }], &anchor.join(leaf));
        fs::rename(&anchor, &old).unwrap();
        fs::create_dir(&anchor).unwrap();
        rejected(&plan, "目标目录或其祖先已变化");
        for p in [&anchor, &old] {
            assert_eq!(fs::read_dir(p).unwrap().count(), 0);
        }
    }
}

#[test]
fn stale_volume_and_legacy_plan_require_new_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("target");
    fs::create_dir(&src).unwrap();
    let path = src.join("x.txt");
    fs::write(&path, b"test").unwrap();
    let plan = preview(vec![ArchiveSourceItem::File { path }], &dst);
    let mut stale = plan.clone();
    stale.jobs[0].target_volume.canonical_id = "different".into();
    rejected(&stale, "卷绑定已变化");
    let mut stale = plan.clone();
    stale.jobs[0].source_volumes[0].canonical_id = "different".into();
    rejected(&stale, "卷绑定已变化");
    let mut value = serde_json::to_value(plan).unwrap();
    value["jobs"][0]
        .as_object_mut()
        .unwrap()
        .remove("source_root_ids");
    rejected(
        &serde_json::from_value(value.clone()).unwrap(),
        "请重新预览",
    );
    value.as_object_mut().unwrap().remove("target_anchor_id");
    rejected(&serde_json::from_value(value).unwrap(), "请重新预览");
    assert!(!dst.exists());
}

#[test]
fn output_names_must_stay_within_the_checked_target() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("target");
    fs::write(&src, b"intact").unwrap();
    let plan = preview(vec![ArchiveSourceItem::File { path: src.clone() }], &dst);
    for target in ["job", "name"] {
        let mut changed = plan.clone();
        if target == "job" {
            changed.jobs[0].job_id = "dir/sub".into();
        } else {
            changed.jobs[0].requested_archive_name = "dir/sub.zip".into();
        }
        rejected(&changed, "单个文件名");
        assert!(!dst.exists());
        assert_eq!(fs::read(&src).unwrap(), b"intact");
    }
}
