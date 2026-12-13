//! Ordinary history/verification requests must not sweep unowned files from stage/.
use std::{fs, path::Path, sync::atomic::AtomicBool};

use bftool_core::{
    archive_backup::{
        list_archive_history, verify_backup_target, ArchiveFormat, JobRecord, StagedAnchor,
        VerifyMode, BACKUP_NAMESPACE, PROTOCOL_ID,
    },
    reporter::NoopReporter,
};

fn scan(root: &Path) {
    let cancel = AtomicBool::new(false);
    assert!(list_archive_history(root, &cancel).unwrap().is_empty());
    assert!(
        verify_backup_target(root, VerifyMode::Fast, false, None, &cancel, &NoopReporter).is_err()
    );
}

#[test]
fn missing_or_bad_ownership_never_sweeps_stage_or_creates_lock() {
    let job = JobRecord {
        protocol: PROTOCOL_ID.into(),
        version: 2,
        job_id: "job-20261213T010000Z-1-0001-000000000".into(),
        created_at_utc: "2026-12-13T01:00:00Z".into(),
        format: ArchiveFormat::Zip,
        compression_preset: Default::default(),
        zip_codec: Default::default(),
        smart_store_bypass: true,
        layout: Default::default(),
        requested_archive_name: "backup.zip".into(),
        source_volumes: vec!["C:".into()],
        target_volume: "E:".into(),
        expected_files: 1,
        expected_raw_bytes: 1,
    };
    let anchor = StagedAnchor {
        protocol: PROTOCOL_ID.into(),
        version: 2,
        job_id: job.job_id.clone(),
        staged_at_utc: job.created_at_utc.clone(),
        format: job.format,
        requested_archive_name: job.requested_archive_name.clone(),
        stage_part_name: "backup.zip.1.2.3.part".into(),
        stage_file_identity: "unknown".into(),
        archive_bytes: 7,
        outer_sha256: "A".repeat(64),
        manifest_sha256: "B".repeat(64),
        total_files: 1,
        total_raw_bytes: 1,
    };
    for case in [
        "unknown",
        "missing",
        "corrupt",
        "mismatched",
        "invalid_name",
        "unknown_id",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join(BACKUP_NAMESPACE).join("jobs").join(&job.job_id);
        let stage = dir.join("stage");
        fs::create_dir_all(&stage).unwrap();
        let files = [
            "unknown.part",
            "unrelated.bftool-meta-tmp",
            "backup.zip.1.2.3.part",
        ];
        for name in files {
            fs::write(stage.join(name), b"unknown").unwrap();
        }
        if case != "unknown" {
            fs::write(dir.join("job.json"), serde_json::to_vec(&job).unwrap()).unwrap();
        }
        let mut record = anchor.clone();
        match case {
            "unknown" | "missing" => {}
            "corrupt" => fs::write(dir.join("staged.json"), b"{").unwrap(),
            _ => {
                match case {
                    "mismatched" => record.job_id.push('x'),
                    "invalid_name" => record.stage_part_name = "unknown.part".into(),
                    _ => fs::write(dir.join("job.lock"), b"").unwrap(),
                }
                fs::write(
                    dir.join("staged.json"),
                    serde_json::to_vec(&record).unwrap(),
                )
                .unwrap();
            }
        }
        scan(root);
        for name in files {
            assert_eq!(fs::read(stage.join(name)).unwrap(), b"unknown", "{case}");
        }
        assert_eq!(
            dir.join("job.lock").exists(),
            case == "unknown_id",
            "{case}"
        );
        assert!(!dir.join("receipt.json").exists(), "{case}");
    }
}

#[cfg(windows)]
#[test]
fn recovery_checks_identity_and_hash_before_discarding_only_the_held_part() {
    use bftool_core::archive_backup::{
        plan_archive_backup, run_archive_backup, ArchiveBackupRequest, ArchiveSourceItem,
        JobReceipt, JobState,
    };
    use std::sync::Arc;
    for format in [ArchiveFormat::Zip, ArchiveFormat::TarZst] {
        let temp = tempfile::tempdir().unwrap();
        let dst = temp.path().join("dst");
        let src = temp.path().join("src");
        fs::create_dir(&dst).unwrap();
        fs::create_dir(&src).unwrap();
        let path = src.join("a.txt");
        fs::write(&path, b"payload").unwrap();
        let mut req =
            ArchiveBackupRequest::new(vec![ArchiveSourceItem::File { path }], dst.clone());
        req.allow_same_volume = true;
        req.format = format;
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
        let summary = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
        let published = summary.jobs[0].published_path.as_ref().unwrap();
        let dir = dst
            .join(BACKUP_NAMESPACE)
            .join("jobs")
            .join(&summary.jobs[0].job_id);
        let receipt = dir.join("receipt.json");
        let anchor: StagedAnchor =
            serde_json::from_slice(&fs::read(dir.join("staged.json")).unwrap()).unwrap();
        fs::remove_file(&receipt).unwrap();

        // Same object and length, changed bytes. Do not adopt this published archive.
        let original = fs::read(published).unwrap();
        let mut damaged = original.clone();
        damaged[0] ^= 1;
        fs::write(published, &damaged).unwrap();
        scan(&dst);
        assert!(!receipt.exists());

        // An unrelated file has borrowed the stage name, length and original bytes.
        let stage = dir.join("stage");
        fs::create_dir_all(&stage).unwrap();
        let part = stage.join(&anchor.stage_part_name);
        let held = temp.path().join("held");
        fs::rename(published, &held).unwrap();
        fs::write(&part, &original).unwrap();
        scan(&dst);
        assert_eq!(fs::read(&part).unwrap(), original);
        assert!(!receipt.exists());

        fs::remove_file(&part).unwrap();
        fs::rename(&held, &part).unwrap();
        scan(&dst);
        assert_eq!(fs::read(&part).unwrap(), damaged);
        assert!(!receipt.exists());

        // Restore the exact object and content. Leave unrelated siblings untouched.
        fs::write(&part, &original).unwrap();
        let lock = dir.join("job.lock");
        fs::remove_file(&lock).unwrap();
        scan(&dst);
        assert!(!lock.exists() && part.exists() && !receipt.exists());
        fs::write(&lock, b"").unwrap();

        let record = dir.join("staged.json");
        let mut invalid = anchor.clone();
        invalid.job_id.push('x');
        fs::write(&record, serde_json::to_vec(&invalid).unwrap()).unwrap();
        scan(&dst);
        assert!(part.exists() && !receipt.exists());
        let mut invalid = anchor.clone();
        invalid.stage_part_name = "unmanaged.part".into();
        fs::rename(&part, stage.join(&invalid.stage_part_name)).unwrap();
        fs::write(&record, serde_json::to_vec(&invalid).unwrap()).unwrap();
        scan(&dst);
        assert!(stage.join(&invalid.stage_part_name).exists() && !receipt.exists());
        fs::rename(stage.join(&invalid.stage_part_name), &part).unwrap();
        fs::write(&record, serde_json::to_vec(&anchor).unwrap()).unwrap();
        let unknown = stage.join("unknown.part");
        fs::write(&unknown, b"preserved").unwrap();
        scan(&dst);
        assert!(!part.exists());
        assert_eq!(fs::read(unknown).unwrap(), b"preserved");
        let recovered: JobReceipt = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
        assert!(recovered.recovered);
        assert_eq!(recovered.state, JobState::Interrupted);
    }
}

#[cfg(windows)]
#[test]
fn stale_batch_leaves_an_actually_recoverable_orphan_untouched() {
    use bftool_core::archive_backup::{
        plan_archive_backup, run_archive_backup, ArchiveBackupRequest, ArchiveSourceItem,
        PackageLayout,
    };
    use std::sync::Arc;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("source");
    let dst = tmp.path().join("dest");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let a = src.join("a.txt");
    let b = src.join("b.txt");
    fs::write(&a, b"one").unwrap();
    fs::write(&b, b"two").unwrap();
    let mut req = ArchiveBackupRequest::new(vec![ArchiveSourceItem::File { path: a }], dst.clone());
    req.allow_same_volume = true;
    req.layout = PackageLayout::PerSourceArchive;
    let cancel = Arc::new(AtomicBool::new(false));
    let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
    let run = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
    let jobs = dst.join(BACKUP_NAMESPACE).join("jobs");
    let receipt = jobs.join(&run.jobs[0].job_id).join("receipt.json");
    fs::remove_file(&receipt).unwrap();
    req.sources
        .push(ArchiveSourceItem::File { path: b.clone() });
    let stale = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
    assert!(!stale.has_blocking_issues() && stale.jobs.len() == 2);
    fs::remove_file(b).unwrap();
    assert!(run_archive_backup(&stale, &cancel, &NoopReporter).is_err());
    assert!(!receipt.exists());
    assert_eq!(fs::read_dir(&jobs).unwrap().count(), 1);
    let history = list_archive_history(&dst, &cancel).unwrap();
    assert!(receipt.exists() && history.len() == 1 && history[0].recovered);
}
