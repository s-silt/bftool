//! Stage 2 合成安全与故障注入完整测试套件（`bftool-archive-backup-v2`）。

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bftool_core::archive_backup::pack_zip::{
    inspect_zip_central_directory_raw, pack_zip_synthetic_stream, SyntheticStreamEntry,
};
use bftool_core::archive_backup::{
    list_archive_history, plan_archive_backup, restore_archive, run_archive_backup,
    verify_archive_file, ArchiveBackupRequest, ArchiveFormat, ArchiveOutcome, ArchiveSourceItem,
    CompressionPreset, IssueCode, PackageLayout, RestoreRequest, VerifyMode, ZipCodec,
    BACKUP_NAMESPACE, IN_ARCHIVE_MANIFEST_NAME,
};
use bftool_core::filter::{parse_extensions, DirectoryOptions};
use bftool_core::reporter::{
    ArchivePhase, ArchiveProgressSnapshot, LogLevel, NoopReporter, ProgressHandle, Reporter,
};
use bftool_core::volume::{list_mounted_volumes, resolve_volume_identity};

fn assert_no_part_residue(dir: &Path) {
    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        let name = entry.file_name().to_string_lossy();
        assert!(
            !name.ends_with(".part") && !name.ends_with(".bftool-meta-tmp"),
            "发现未清理的暂存残留：{}",
            entry.path().display()
        );
    }
}

/// 1. 同盘默认硬阻断 + 嵌套硬阻断 + 显式开关放行 + 真实跨盘（如本机存在 C: / E:）验证。
#[test]
fn same_volume_blocked_by_default_and_cross_volume_allowed() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("alpha.txt"), b"hello cross volume").unwrap();

    let cancel = Arc::new(AtomicBool::new(false));

    // 默认 allow_same_volume = false -> 预览直接标记 SameVolumeBlocked，执行零写入拒绝
    let req_default = ArchiveBackupRequest::new(
        vec![ArchiveSourceItem::Directory {
            path: src.clone(),
            options: DirectoryOptions::default(),
        }],
        dst.clone(),
    );
    let plan = plan_archive_backup(&req_default, &cancel, &NoopReporter).unwrap();
    assert!(plan.has_blocking_issues());
    assert!(plan.has_same_volume_block());
    assert!(run_archive_backup(&plan, &cancel, &NoopReporter).is_err());
    assert!(
        !dst.join(BACKUP_NAMESPACE).exists(),
        "同盘阻断时不得在目标目录创建 .bftool-backup"
    );

    // 即使 allow_same_volume = true，父子目录嵌套仍必须硬阻断
    let nested_dst = src.join("nested_out");
    fs::create_dir_all(&nested_dst).unwrap();
    let mut req_nested = ArchiveBackupRequest::new(
        vec![ArchiveSourceItem::Directory {
            path: src.clone(),
            options: DirectoryOptions::default(),
        }],
        nested_dst.clone(),
    );
    req_nested.allow_same_volume = true;
    let plan_nested = plan_archive_backup(&req_nested, &cancel, &NoopReporter).unwrap();
    assert!(plan_nested.has_blocking_issues());
    assert!(plan_nested
        .issues
        .iter()
        .any(|i| i.code == IssueCode::NestedPathBlocked));
    assert!(run_archive_backup(&plan_nested, &cancel, &NoopReporter).is_err());

    // 同盘测试显式 allow_same_volume = true 放行（非嵌套兄弟目录）
    let mut req_ok = req_default.clone();
    req_ok.allow_same_volume = true;
    let plan_ok = plan_archive_backup(&req_ok, &cancel, &NoopReporter).unwrap();
    assert!(!plan_ok.has_blocking_issues());
    let summary = run_archive_backup(&plan_ok, &cancel, &NoopReporter).unwrap();
    assert_eq!(summary.outcome, ArchiveOutcome::Completed);
    assert_no_part_residue(&dst);

    // 仅在显式设置 BFTOOL_REAL_VOLUME_TESTS=1 且本机存在两块物理卷时，才在另一物理盘写入临时目录做真实跨盘验证（L8）
    if std::env::var_os("BFTOOL_REAL_VOLUME_TESTS").is_some_and(|v| v == "1") {
        let vols = list_mounted_volumes();
        let src_vol = resolve_volume_identity(&src).unwrap();
        if let Some(other_vol) = vols
            .iter()
            .find(|v| !v.is_same_physical_volume(&src_vol) && v.free_bytes > 100 * 1024 * 1024)
        {
            let probe_root = std::path::PathBuf::from(format!("{}\\", other_vol.display_drive));
            let candidate_base = if probe_root.join("temp").is_dir() {
                probe_root.join("temp")
            } else {
                probe_root
            };
            if let Ok(cross_dst_td) = tempfile::tempdir_in(&candidate_base) {
                let req_real_cross = ArchiveBackupRequest::new(
                    vec![ArchiveSourceItem::Directory {
                        path: src.clone(),
                        options: DirectoryOptions::default(),
                    }],
                    cross_dst_td.path().to_path_buf(),
                );
                assert!(!req_real_cross.allow_same_volume);
                let cross_plan =
                    plan_archive_backup(&req_real_cross, &cancel, &NoopReporter).unwrap();
                assert!(
                    !cross_plan.has_blocking_issues(),
                    "真实跨盘（{} -> {}）不应阻断：{:?}",
                    src_vol.display_drive,
                    other_vol.display_drive,
                    cross_plan.issues
                );
                let cross_sum = run_archive_backup(&cross_plan, &cancel, &NoopReporter).unwrap();
                assert_eq!(cross_sum.outcome, ArchiveOutcome::Completed);
                let published = cross_sum.jobs[0].published_path.as_ref().unwrap();
                let rep = verify_archive_file(
                    published,
                    VerifyMode::Deep,
                    None,
                    false,
                    None,
                    &cancel,
                    &NoopReporter,
                )
                .unwrap();
                assert!(rep.ok, "真实跨盘深度校验应通过：{:?}", rep.issues);
            }
        }
    }
}

/// 2. 中文长文件名 UTF-8 Bit 11（ZIP Deflate/Store/Zstd）与 PAX UTF-8（TAR.ZST）无损往返验证。
#[test]
fn chinese_long_filenames_utf8_bit11_and_tar_zst_pax_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("中文项目根目录_【2026年度】");
    let deep = src
        .join("第一层子目录_财务归档（机密）")
        .join("第二层子目录_多媒体工程素材—终版");
    fs::create_dir_all(&deep).unwrap();

    // 构造超过 120 字节 UTF-8 的长中文文件名（含标点与空格）
    let long_cn_name =
        "超长中文文件名测试_跨盘原子压缩归档验证报告_Bandizip秒开兼容校验_第一部分_终稿（2026年12月）.txt";
    let payload = "这是一段用于测试 UTF-8 与 SHA-256 完整性的中文正文数据！".repeat(512);
    fs::write(deep.join(long_cn_name), payload.as_bytes()).unwrap();
    fs::write(src.join("普通ascii.md"), b"# hello markdown").unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let configs = [
        (
            ArchiveFormat::Zip,
            CompressionPreset::Balanced,
            ZipCodec::Deflate,
            "zip_deflate",
        ),
        (
            ArchiveFormat::Zip,
            CompressionPreset::Store,
            ZipCodec::Store,
            "zip_store",
        ),
        (
            ArchiveFormat::Zip,
            CompressionPreset::Fast,
            ZipCodec::Zstd,
            "zip_zstd",
        ),
        (
            ArchiveFormat::TarZst,
            CompressionPreset::Balanced,
            ZipCodec::Deflate,
            "tar_zst",
        ),
    ];

    for (fmt, preset, codec, tag) in configs {
        let dst = tmp.path().join(format!("out_{tag}"));
        let restored = tmp.path().join(format!("restore_{tag}"));
        fs::create_dir_all(&dst).unwrap();

        let mut req = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: src.clone(),
                options: DirectoryOptions::default(),
            }],
            dst.clone(),
        );
        req.allow_same_volume = true;
        req.format = fmt;
        req.level = preset;
        req.zip_codec = codec;
        req.name_prefix = format!("中文前缀_{tag}");

        let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
        assert!(
            !plan.has_blocking_issues(),
            "plan issues: {:?}",
            plan.issues
        );
        let summary = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
        assert_eq!(summary.outcome, ArchiveOutcome::Completed);
        assert_no_part_residue(&dst);

        let archive_path = summary.jobs[0].published_path.as_ref().unwrap();
        if fmt == ArchiveFormat::Zip {
            let mut zf = File::open(archive_path).unwrap();
            let raw_cd = inspect_zip_central_directory_raw(&mut zf).unwrap();
            assert!(!raw_cd.has_backslash_entry, "ZIP 内禁止出现反斜杠");
            assert!(raw_cd.non_ascii_entries >= 2, "应包含至少 2 个中文路径条目");
            assert_eq!(
                raw_cd.utf8_flagged_non_ascii, raw_cd.non_ascii_entries,
                "所有非 ASCII 条目必须设置通用位标志 Bit 11 (0x0800)"
            );
        }

        // Fast & Deep 校验均须通过
        let history = list_archive_history(&dst, &cancel).unwrap();
        assert_eq!(history.len(), 1);
        for mode in [VerifyMode::Fast, VerifyMode::Deep] {
            let rep = verify_archive_file(
                archive_path,
                mode,
                history[0].receipt.as_ref(),
                false,
                None,
                &cancel,
                &NoopReporter,
            )
            .unwrap();
            assert!(rep.ok, "{tag} {mode:?} verify failed: {:?}", rep.issues);
            assert_eq!(rep.files_checked, 2);
        }

        // 安全还原并核对中文长路径字节完全一致
        let rest = restore_archive(
            &RestoreRequest {
                archive_path: archive_path.clone(),
                destination_dir: restored.clone(),
            },
            &cancel,
            &NoopReporter,
        )
        .unwrap();
        assert_eq!(rest.files_restored, 2);
        assert_eq!(rest.sha256_verified, 2);

        let restored_file = restored
            .join("中文项目根目录_【2026年度】")
            .join("第一层子目录_财务归档（机密）")
            .join("第二层子目录_多媒体工程素材—终版")
            .join(long_cn_name);
        assert_eq!(fs::read(&restored_file).unwrap(), payload.as_bytes());
    }
}

/// 3. Smart Store Bypass 验证：已压缩后缀自动 Store 直通，文本与 `.ts` 正常压缩。
#[test]
fn smart_store_bypass_switches_high_entropy_files_to_stored_while_compressing_text() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("media");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();

    fs::write(src.join("photo.JPG"), vec![0xAB; 8192]).unwrap();
    fs::write(src.join("clip.mp4"), vec![0xCD; 8192]).unwrap();
    fs::write(src.join("nested.zip"), vec![0xEF; 8192]).unwrap();
    fs::write(src.join("report.pdf"), vec![0x11; 8192]).unwrap();
    fs::write(
        src.join("notes.txt"),
        "compressible text line\n".repeat(400),
    )
    .unwrap();
    fs::write(
        src.join("index.ts"),
        "export const x: number = 42;\n".repeat(400),
    )
    .unwrap();

    let mut req = ArchiveBackupRequest::new(
        vec![ArchiveSourceItem::Directory {
            path: src,
            options: DirectoryOptions::default(),
        }],
        dst.clone(),
    );
    req.allow_same_volume = true;
    req.format = ArchiveFormat::Zip;
    req.level = CompressionPreset::Balanced;
    req.zip_codec = ZipCodec::Deflate;
    req.smart_store_bypass = true;

    let cancel = Arc::new(AtomicBool::new(false));
    let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
    assert_eq!(plan.jobs[0].smart_store_files, 4);
    let summary = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
    let archive_path = summary.jobs[0].published_path.as_ref().unwrap();

    let mut archive = zip::ZipArchive::new(File::open(archive_path).unwrap()).unwrap();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).unwrap();
        let name = entry.name().unwrap().into_owned();
        if name.ends_with(".JPG")
            || name.ends_with(".mp4")
            || name.ends_with(".zip")
            || name.ends_with(".pdf")
        {
            assert_eq!(
                entry.compression(),
                zip::CompressionMethod::Stored,
                "{name} 应触发 Smart Store 直通"
            );
        } else if name.ends_with(".txt") || name.ends_with(".ts") {
            assert_eq!(
                entry.compression(),
                zip::CompressionMethod::Deflated,
                "{name} 应保持 Deflate 压缩"
            );
        }
    }
}

/// 4. >65,535 条目 / Zip64 EOCD & Large-File Header 边界测试。
#[test]
fn zip64_over_65535_entries_boundary_and_large_file_headers() {
    let tmp = tempfile::tempdir().unwrap();
    let zip_path = tmp.path().join("zip64_boundary.zip");
    let cancel = Arc::new(AtomicBool::new(false));

    // 生成 65,540 个用户条目 + 1 个 `.bftool-manifest.json` = 65,541 > u16::MAX (65,535)
    let entry_count = 65_540usize;
    let stream = (0..entry_count).map(|i| SyntheticStreamEntry {
        archive_path: format!("d{:02}/f{:05}.bin", i / 1000, i),
        bytes: (i as u32).to_le_bytes().to_vec(),
        force_large_file_flag: i == 0,
    });

    let mut stage = File::create(&zip_path).unwrap();
    let pack = pack_zip_synthetic_stream(
        "job-zip64-test",
        stream,
        ZipCodec::Store,
        CompressionPreset::Store,
        &mut stage,
        &cancel,
    )
    .unwrap();
    drop(stage);

    let mut rf = File::open(&zip_path).unwrap();
    let raw_cd = inspect_zip_central_directory_raw(&mut rf).unwrap();
    assert!(
        raw_cd.has_zip64_eocd,
        "超过 65,535 条目必须写出 Zip64 EOCD (0x06064b50) 与 Locator (0x07064b50)"
    );
    assert_eq!(raw_cd.total_entries, (entry_count + 1) as u64);
    assert!(
        raw_cd.entries_with_zip64_extra >= 1,
        "force_large_file_flag 条目应带 Zip64 Extended Info (0x0001)"
    );

    // 验证 Fast 校验（65,541 条目全量中央目录 + 清单双射）通过
    let fast_rep = verify_archive_file(
        &zip_path,
        VerifyMode::Fast,
        None,
        false,
        None,
        &cancel,
        &NoopReporter,
    )
    .unwrap();
    assert!(
        fast_rep.ok,
        "Zip64 Fast verify failed: {:?}",
        fast_rep.issues
    );
    assert_eq!(fast_rep.files_checked, entry_count as u64);
    assert_eq!(fast_rep.actual_outer_sha256, pack.outer_sha256);

    // 验证 Deep 校验（65,540 条目全量解压重算 SHA-256）通过
    let deep_rep = verify_archive_file(
        &zip_path,
        VerifyMode::Deep,
        None,
        false,
        None,
        &cancel,
        &NoopReporter,
    )
    .unwrap();
    assert!(
        deep_rep.ok,
        "Zip64 Deep verify failed: {:?}",
        deep_rep.issues
    );
    assert_eq!(deep_rep.files_checked, entry_count as u64);
}

/// 5. 1-bit 翻转损坏检出（ZIP 与 TAR.ZST，覆盖有收据 Fast 与无收据独立 Deep 校验）。
#[test]
fn single_bit_flip_detected_in_fast_and_deep_verify_for_zip_and_tar_zst() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(
        src.join("data.bin"),
        (0u8..=255).cycle().take(128 * 1024).collect::<Vec<_>>(),
    )
    .unwrap();
    let cancel = Arc::new(AtomicBool::new(false));

    for (fmt, tag) in [
        (ArchiveFormat::Zip, "zip"),
        (ArchiveFormat::TarZst, "tarzst"),
    ] {
        let dst = tmp.path().join(format!("dst_{tag}"));
        fs::create_dir_all(&dst).unwrap();
        let mut req = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: src.clone(),
                options: DirectoryOptions::default(),
            }],
            dst.clone(),
        );
        req.allow_same_volume = true;
        req.format = fmt;
        let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
        let summary = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
        let archive_path = summary.jobs[0].published_path.clone().unwrap();
        let history = list_archive_history(&dst, &cancel).unwrap();
        let receipt = history[0].receipt.clone().unwrap();

        // 在压缩包载荷中段精准翻转 1 个 bit
        let len = fs::metadata(&archive_path).unwrap().len();
        let flip_pos = len / 3;
        let mut f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&archive_path)
            .unwrap();
        let mut byte = [0u8; 1];
        f.seek(SeekFrom::Start(flip_pos)).unwrap();
        f.read_exact(&mut byte).unwrap();
        byte[0] ^= 0x01;
        f.seek(SeekFrom::Start(flip_pos)).unwrap();
        f.write_all(&byte).unwrap();
        f.sync_all().unwrap();
        drop(f);

        // 5a. 有收据锚点 Fast 校验必须检出外层 SHA-256 失配
        let fast = verify_archive_file(
            &archive_path,
            VerifyMode::Fast,
            Some(&receipt),
            false,
            None,
            &cancel,
            &NoopReporter,
        )
        .unwrap();
        assert!(!fast.ok, "{tag} 有收据 Fast 校验必须检出 1-bit 翻转");

        // 5b. 脱离收据的独立离线 Deep 校验也必须检出（ZIP CRC32/Deflate/SHA256；TAR.ZST XXH64/解帧/SHA256）
        let deep_standalone = verify_archive_file(
            &archive_path,
            VerifyMode::Deep,
            None,
            false,
            None,
            &cancel,
            &NoopReporter,
        )
        .unwrap();
        assert!(
            !deep_standalone.ok,
            "{tag} 独立离线 Deep 校验必须检出 1-bit 翻转"
        );
    }
}

/// 6. 中途取消 `.part` 零残留且源文件 100% 保持原样（ZIP 与 TAR.ZST 双格式验证）。
#[test]
fn mid_stream_cancellation_leaves_zero_part_residue_and_retains_sources() {
    struct CancelOnPhaseReporter {
        cancel: Arc<AtomicBool>,
        target_phase: ArchivePhase,
    }
    struct NoopProg;
    impl ProgressHandle for NoopProg {
        fn inc(&mut self, _: u64) {}
        fn finish(&mut self) {}
    }
    impl Reporter for CancelOnPhaseReporter {
        fn log(&self, _: LogLevel, _: &str) {}
        fn progress_bytes(&self, _: &str, _: u64) -> Box<dyn ProgressHandle> {
            Box::new(NoopProg)
        }
        fn on_archive_progress(&self, snapshot: &ArchiveProgressSnapshot) {
            if snapshot.phase == self.target_phase {
                self.cancel.store(true, Ordering::Release);
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    for i in 0..80 {
        fs::write(
            src.join(format!("chunk_{i:03}.dat")),
            vec![i as u8; 16 * 1024],
        )
        .unwrap();
    }

    for (fmt, phase, tag) in [
        (ArchiveFormat::Zip, ArchivePhase::Packing, "zip_packing"),
        (
            ArchiveFormat::Zip,
            ArchivePhase::VerifyingStage,
            "zip_verifying",
        ),
        (
            ArchiveFormat::TarZst,
            ArchivePhase::Packing,
            "tarzst_packing",
        ),
        (
            ArchiveFormat::TarZst,
            ArchivePhase::VerifyingStage,
            "tarzst_verifying",
        ),
    ] {
        let dst = tmp.path().join(format!("dst_{tag}"));
        fs::create_dir_all(&dst).unwrap();
        let mut req = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: src.clone(),
                options: DirectoryOptions::default(),
            }],
            dst.clone(),
        );
        req.allow_same_volume = true;
        req.format = fmt;

        let plan_cancel = Arc::new(AtomicBool::new(false));
        let plan = plan_archive_backup(&req, &plan_cancel, &NoopReporter).unwrap();

        let exec_cancel = Arc::new(AtomicBool::new(false));
        let reporter = CancelOnPhaseReporter {
            cancel: Arc::clone(&exec_cancel),
            target_phase: phase,
        };
        let summary = run_archive_backup(&plan, &exec_cancel, &reporter).unwrap();
        assert_eq!(
            summary.outcome,
            ArchiveOutcome::Cancelled,
            "{tag} 应返回 Cancelled"
        );
        assert!(!summary.jobs[0].published);
        assert_no_part_residue(&dst);

        // 目标目录顶层不得出现半截压缩包
        for entry in fs::read_dir(&dst).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.ends_with(".zip") && !name.ends_with(".tar.zst"),
                "{tag} 取消后不应出现已发布压缩包：{name}"
            );
        }
    }
    // 确认 80 个源文件 100% 完好留存
    assert_eq!(fs::read_dir(&src).unwrap().count(), 80);
}

/// 7. Zip Slip / Windows 反斜杠 / ADS 冒号 / 保留设备名 / Symlink / NTFS Junction 拦截与 KeepBoth 还原验证。
#[test]
fn zip_slip_ads_reserved_names_reparse_junction_and_keepboth_restore_defense() {
    let tmp = tempfile::tempdir().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));

    // 7a. 构造多种恶意 ZIP 归档，逐一验证 restore_archive 零越界写入拦截
    let malicious_names = [
        "../outside_slip.txt",
        "sub/../../outside_slip.txt",
        r"..\win_backslash_slip.txt",
        "C:/abs_drive.txt",
        "/abs_root.txt",
        "normal.txt:Zone.Identifier",
        "CON .txt",
        "NUL.txt",
    ];
    for (idx, bad_name) in malicious_names.iter().enumerate() {
        let evil_zip = tmp.path().join(format!("evil_{idx}.zip"));
        let restore_dir = tmp.path().join(format!("restore_evil_{idx}"));
        fs::create_dir_all(&restore_dir).unwrap();
        {
            let f = File::create(&evil_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file(*bad_name, opts).unwrap();
            zw.write_all(b"evil").unwrap();
            zw.start_file(IN_ARCHIVE_MANIFEST_NAME, opts).unwrap();
            zw.write_all(br#"{"schema":"bftool-archive-manifest-v2","version":2,"job_id":"x","created_at_utc":"2026-12-13T00:00:00Z","format":"zip","compression_preset":"store","zip_codec":"store","smart_store_bypass":false,"layout":"merged_single_archive","source_volumes":[],"target_volume":"","total_files":1,"total_raw_bytes":4,"files":[]}"#).unwrap();
            zw.finish().unwrap();
        }
        let err = restore_archive(
            &RestoreRequest {
                archive_path: evil_zip,
                destination_dir: restore_dir.clone(),
            },
            &cancel,
            &NoopReporter,
        );
        assert!(err.is_err(), "恶意 ZIP 条目 {bad_name:?} 必须被拦截");
        assert!(!tmp.path().join("outside_slip.txt").exists());
        assert!(!tmp.path().join("win_backslash_slip.txt").exists());
    }

    // 7b. 恶意 Unix Symlink ZIP 条目拦截
    let symlink_zip = tmp.path().join("evil_symlink.zip");
    {
        let f = File::create(&symlink_zip).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(0o120777);
        zw.start_file("link.txt", opts).unwrap();
        zw.write_all(b"../target").unwrap();
        zw.finish().unwrap();
    }
    assert!(restore_archive(
        &RestoreRequest {
            archive_path: symlink_zip,
            destination_dir: tmp.path().join("restore_symlink"),
        },
        &cancel,
        &NoopReporter,
    )
    .is_err());

    // 7c. 恶意 TAR.ZST Symlink 条目拦截
    let evil_tar = tmp.path().join("evil_link.tar.zst");
    {
        let f = File::create(&evil_tar).unwrap();
        let enc = zstd::stream::write::Encoder::new(f, 1).unwrap();
        let mut tb = tar::Builder::new(enc);
        let mut hdr = tar::Header::new_gnu();
        hdr.set_entry_type(tar::EntryType::Symlink);
        hdr.set_size(0);
        hdr.set_cksum();
        tb.append_link(&mut hdr, "bad_link", "../secret.txt")
            .unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }
    assert!(restore_archive(
        &RestoreRequest {
            archive_path: evil_tar,
            destination_dir: tmp.path().join("restore_evil_tar"),
        },
        &cancel,
        &NoopReporter,
    )
    .is_err());

    // 7d. 真实 Windows NTFS Directory Junction 拦截（`mklink /J` 无需管理员权限）
    #[cfg(windows)]
    {
        let outside = tmp.path().join("outside_secret");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), b"DO-NOT-READ-OR-WRITE").unwrap();

        let src_with_junc = tmp.path().join("src_junc");
        let dst_junc = tmp.path().join("dst_junc");
        fs::create_dir_all(&src_with_junc).unwrap();
        fs::create_dir_all(&dst_junc).unwrap();
        let junc_path = src_with_junc.join("linked_dir");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junc_path.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J 应可由普通用户创建");

        let mut req_j = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: src_with_junc.clone(),
                options: DirectoryOptions::default(),
            }],
            dst_junc.clone(),
        );
        req_j.allow_same_volume = true;
        let plan_j = plan_archive_backup(&req_j, &cancel, &NoopReporter).unwrap();
        assert!(
            plan_j.has_blocking_issues(),
            "源内包含 NTFS Directory Junction 时必须拦截"
        );
        // 清理 junction 目录项以便 TempDir 干净释放
        let _ = fs::remove_dir(&junc_path);
    }

    // 7e. KeepBoth 防覆盖（覆盖 .tar.zst 复合后缀原子发布 + 还原已有文件保留不覆盖）
    let src = tmp.path().join("kb_src");
    let dst = tmp.path().join("kb_dst");
    let rest_dir = tmp.path().join("kb_restore");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    fs::write(src.join("doc.txt"), b"FRESH-CONTENT").unwrap();

    let mut req = ArchiveBackupRequest::new(
        vec![ArchiveSourceItem::Directory {
            path: src,
            options: DirectoryOptions::default(),
        }],
        dst.clone(),
    );
    req.allow_same_volume = true;
    req.format = ArchiveFormat::TarZst;
    req.name_prefix = "keepboth".into();

    let plan1 = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
    // 预先在目标目录放置一个与计划同名的既有文件，验证发布自动改名为 `<stem> (1).tar.zst` 且不覆盖既有文件
    let occupied = dst.join(&plan1.jobs[0].requested_archive_name);
    fs::write(&occupied, b"PREEXISTING-DO-NOT-OVERWRITE").unwrap();

    let sum1 = run_archive_backup(&plan1, &cancel, &NoopReporter).unwrap();
    let published = sum1.jobs[0].published_path.as_ref().unwrap();
    assert_ne!(published, &occupied);
    assert!(
        published
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(" (1).tar.zst"),
        "复合后缀 KeepBoth 必须为 ` (1).tar.zst`，实际：{}",
        published.display()
    );
    assert_eq!(
        fs::read(&occupied).unwrap(),
        b"PREEXISTING-DO-NOT-OVERWRITE"
    );

    // 还原时目标目录已存在同名文件 -> 必须保留未知旧文件，将还原产物发布为 `doc (1).txt`
    fs::create_dir_all(rest_dir.join("kb_src")).unwrap();
    fs::write(rest_dir.join("kb_src/doc.txt"), b"UNKNOWN-USER-FILE").unwrap();

    let rsum = restore_archive(
        &RestoreRequest {
            archive_path: published.clone(),
            destination_dir: rest_dir.clone(),
        },
        &cancel,
        &NoopReporter,
    )
    .unwrap();
    assert_eq!(rsum.files_restored, 1);
    assert_eq!(rsum.keepboth_renamed, 1);
    assert_eq!(rsum.sha256_verified, 1);
    assert_eq!(
        fs::read(rest_dir.join("kb_src/doc.txt")).unwrap(),
        b"UNKNOWN-USER-FILE"
    );
    assert_eq!(
        fs::read(rest_dir.join("kb_src/doc (1).txt")).unwrap(),
        b"FRESH-CONTENT"
    );
}

/// 8. 10,000 小文件常数内存流式打包 + 深度校验测试（实测 Win32 进程工作集增量）。
#[test]
fn ten_thousand_small_files_constant_memory_streaming() {
    #[cfg(windows)]
    fn current_working_set_bytes() -> u64 {
        #[repr(C)]
        struct ProcessMemoryCounters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn K32GetProcessMemoryInfo(
                process: *mut std::ffi::c_void,
                ppsmem_counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let mut pmc = std::mem::MaybeUninit::<ProcessMemoryCounters>::zeroed();
        unsafe {
            let ptr = pmc.as_mut_ptr();
            (*ptr).cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), ptr, (*ptr).cb) != 0 {
                return (*ptr).working_set_size as u64;
            }
        }
        0
    }
    #[cfg(not(windows))]
    fn current_working_set_bytes() -> u64 {
        0
    }

    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("small_10k");
    let dst = tmp.path().join("dst_10k");
    fs::create_dir_all(&dst).unwrap();

    // 10 个子目录 × 1,000 个小文件 = 10,000 个真实文件
    for d in 0..10 {
        let sub = src.join(format!("bucket_{d:02}"));
        fs::create_dir_all(&sub).unwrap();
        for f in 0..1000 {
            let content =
                format!("bucket={d:02};file={f:04};payload=constant_memory_streaming_check");
            fs::write(sub.join(format!("f_{f:04}.txt")), content.as_bytes()).unwrap();
        }
    }

    let mut req = ArchiveBackupRequest::new(
        vec![ArchiveSourceItem::Directory {
            path: src,
            options: DirectoryOptions::default(),
        }],
        dst.clone(),
    );
    req.allow_same_volume = true;
    req.format = ArchiveFormat::Zip;
    req.level = CompressionPreset::Fast;
    req.zip_codec = ZipCodec::Deflate;

    let cancel = Arc::new(AtomicBool::new(false));
    let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
    assert_eq!(plan.total_files, 10_000);

    let ws_before = current_working_set_bytes();
    let summary = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
    let ws_after_pack = current_working_set_bytes();

    assert_eq!(summary.outcome, ArchiveOutcome::Completed);
    assert_eq!(summary.total_files, 10_000);
    assert_no_part_residue(&dst);

    let archive_path = summary.jobs[0].published_path.as_ref().unwrap();
    let rep = verify_archive_file(
        archive_path,
        VerifyMode::Deep,
        None,
        false,
        None,
        &cancel,
        &NoopReporter,
    )
    .unwrap();
    let ws_after_verify = current_working_set_bytes();
    assert!(rep.ok, "10,000 文件深度校验失败：{:?}", rep.issues);
    assert_eq!(rep.files_checked, 10_000);

    // 断言工作集增量保持在有界常数范围（< 96 MiB，排除 OS 缓存波动但严防载荷堆膨胀）
    let peak_delta = ws_after_pack.max(ws_after_verify).saturating_sub(ws_before);
    assert!(
        peak_delta < 96 * 1024 * 1024,
        "10,000 小文件打包+深度校验工作集增量异常：{} MiB",
        peak_delta / (1024 * 1024)
    );
}

/// 9. 独立文件夹递归开关、后缀筛选与多源合并/分包布局契约测试。
#[test]
fn per_folder_filter_and_merged_vs_per_source_layout_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_a = tmp.path().join("folder_a");
    let dir_b = tmp.path().join("folder_b");
    fs::create_dir_all(dir_a.join("sub")).unwrap();
    fs::create_dir_all(dir_b.join("sub")).unwrap();
    fs::write(dir_a.join("root.txt"), b"root a").unwrap();
    fs::write(dir_a.join("sub/deep.txt"), b"deep a").unwrap();
    fs::write(dir_a.join("skip.log"), b"log a").unwrap();
    fs::write(dir_b.join("pic.jpg"), b"jpg b").unwrap();
    fs::write(dir_b.join("sub/code.rs"), b"fn main() {}").unwrap();

    let dst = tmp.path().join("out");
    fs::create_dir_all(&dst).unwrap();

    let mut req = ArchiveBackupRequest::new(
        vec![
            ArchiveSourceItem::Directory {
                path: dir_a,
                options: DirectoryOptions {
                    recursive: false, // 仅根层，排除 sub/deep.txt
                    extensions: Some(parse_extensions("txt").unwrap()),
                    include_extensionless: false,
                },
            },
            ArchiveSourceItem::Directory {
                path: dir_b,
                options: DirectoryOptions {
                    recursive: true,
                    extensions: Some(parse_extensions("rs, jpg").unwrap()),
                    include_extensionless: false,
                },
            },
        ],
        dst.clone(),
    );
    req.allow_same_volume = true;
    req.layout = PackageLayout::PerSourceArchive;

    let cancel = Arc::new(AtomicBool::new(false));
    let plan = plan_archive_backup(&req, &cancel, &NoopReporter).unwrap();
    assert!(!plan.has_blocking_issues());
    assert_eq!(plan.jobs.len(), 2);
    assert_eq!(plan.jobs[0].total_files, 1); // 仅 root.txt
    assert_eq!(plan.jobs[1].total_files, 2); // pic.jpg + sub/code.rs

    let sum = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
    assert_eq!(sum.outcome, ArchiveOutcome::Completed);
    assert_eq!(sum.jobs.len(), 2);
    assert_eq!(list_archive_history(&dst, &cancel).unwrap().len(), 2);
}

/// 10. Stage 2 审计回归：并发中途取消（mid-write_all）必须立即返回，绝不因 Interrupted 陷入死循环。
#[test]
fn concurrent_mid_write_cancel_exits_promptly_with_zero_residue() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("big_src");
    let dst = tmp.path().join("big_dst");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&dst).unwrap();
    // 构造 16 MiB 不可压缩伪随机载荷，确保触发多次流式 write_all / read
    let mut state: u64 = 0x1234_5678_9ABC_DEF0;
    let mut blob = vec![0u8; 16 * 1024 * 1024];
    for chunk in blob.as_chunks_mut::<8>().0 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        chunk.copy_from_slice(&state.to_le_bytes());
    }
    fs::write(src.join("stream.bin"), &blob).unwrap();

    for fmt in [ArchiveFormat::Zip, ArchiveFormat::TarZst] {
        let out_dir = dst.join(fmt.extension().replace('.', "_"));
        fs::create_dir_all(&out_dir).unwrap();
        let mut req = ArchiveBackupRequest::new(
            vec![ArchiveSourceItem::Directory {
                path: src.clone(),
                options: DirectoryOptions::default(),
            }],
            out_dir.clone(),
        );
        req.allow_same_volume = true;
        req.format = fmt;
        req.level = CompressionPreset::Balanced;

        let plan = plan_archive_backup(&req, &AtomicBool::new(false), &NoopReporter).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let killer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(15));
            cancel_trigger.store(true, Ordering::Release);
        });

        let started = std::time::Instant::now();
        let res = run_archive_backup(&plan, &cancel, &NoopReporter).unwrap();
        killer.join().unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "并发取消耗时过长（疑似 write_all Interrupted 死循环）"
        );
        assert!(
            matches!(
                res.outcome,
                ArchiveOutcome::Cancelled | ArchiveOutcome::Completed
            ),
            "unexpected outcome: {:?}",
            res.outcome
        );
        assert_no_part_residue(&out_dir);
    }
}

/// 11. Stage 2 审计回归：还原遇到内容与清单 SHA-256 不符的篡改条目时，必须在发布前拦截并销毁暂存，绝不发布坏文件。
#[test]
fn restore_tampered_entry_aborts_before_publishing_final_file() {
    let tmp = tempfile::tempdir().unwrap();
    let bad_zip = tmp.path().join("tampered.zip");
    let restore_dir = tmp.path().join("restore_out");
    fs::create_dir_all(&restore_dir).unwrap();

    {
        let f = File::create(&bad_zip).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("doc/secret.txt", opts).unwrap();
        zw.write_all(b"TAMPERED-DATA").unwrap();
        // 清单记录了与 TAMPERED-DATA 长度相同但 SHA-256 不同的假哈希
        let manifest_json = r#"{
  "schema": "bftool-archive-manifest-v2",
  "version": 2,
  "job_id": "job-tamper",
  "created_at_utc": "2026-12-13T00:00:00Z",
  "format": "zip",
  "compression_preset": "store",
  "zip_codec": "store",
  "smart_store_bypass": false,
  "layout": "merged_single_archive",
  "source_volumes": ["C:"],
  "target_volume": "E:",
  "total_files": 1,
  "total_raw_bytes": 13,
  "files": [
    {
      "archive_path": "doc/secret.txt",
      "source_index": 0,
      "source_relative_path": "secret.txt",
      "size": 13,
      "mtime_utc": "2026-12-13T00:00:00Z",
      "sha256": "0000000000000000000000000000000000000000000000000000000000000000",
      "compression_method": "store",
      "smart_store_bypassed": false
    }
  ]
}"#;
        zw.start_file(IN_ARCHIVE_MANIFEST_NAME, opts).unwrap();
        zw.write_all(manifest_json.as_bytes()).unwrap();
        zw.finish().unwrap();
    }

    let cancel = AtomicBool::new(false);
    let err = restore_archive(
        &RestoreRequest {
            archive_path: bad_zip,
            destination_dir: restore_dir.clone(),
        },
        &cancel,
        &NoopReporter,
    );
    assert!(err.is_err(), "篡改条目必须拒绝还原");
    assert!(
        !restore_dir.join("doc/secret.txt").exists(),
        "篡改文件不得发布到最终还原路径"
    );
    assert_no_part_residue(&restore_dir);
}

/// 12. Stage 4 审计回归（S1）：包内 `.bftool-manifest.json` 超过旧 64 MiB 限制（~70 MiB、135,000 条长路径）时，
///     必须被统一 512 MiB 上限正常放行，Fast 离线校验 100% 通过。
#[test]
fn large_manifest_over_64mib_verifies_under_unified_512mib_cap() {
    use bftool_core::archive_backup::{
        InArchiveManifest, ManifestFileEntry, MANIFEST_SCHEMA, MAX_MANIFEST_JSON_BYTES,
    };

    const ENTRY_COUNT: usize = 135_000;
    const EMPTY_SHA256: &str = "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855";

    const {
        assert!(MAX_MANIFEST_JSON_BYTES >= 512 * 1024 * 1024);
    }

    let tmp = tempfile::tempdir().unwrap();
    let zip_path = tmp.path().join("manifest_over_64mib.zip");
    let mut files = Vec::with_capacity(ENTRY_COUNT);
    {
        let f = File::create(&zip_path).unwrap();
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::with_capacity(1024 * 1024, f));
        let store_opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..ENTRY_COUNT {
            let p = format!(
                "massive_dataset/bucket_{:03}/long_entry_padding_0123456789abcdef0123456789abcdef_item_{:06}.dat",
                i / 1000,
                i
            );
            zw.start_file(&p, store_opts).unwrap();
            files.push(ManifestFileEntry {
                archive_path: p.clone(),
                source_index: 0,
                source_relative_path: p,
                size: 0,
                mtime_utc: "2026-12-13T00:00:00Z".into(),
                sha256: EMPTY_SHA256.into(),
                compression_method: "store".into(),
                smart_store_bypassed: true,
            });
        }

        let manifest = InArchiveManifest {
            schema: MANIFEST_SCHEMA.into(),
            version: 2,
            job_id: "job-s1-large-manifest".into(),
            created_at_utc: "2026-12-13T00:00:00Z".into(),
            format: ArchiveFormat::Zip,
            compression_preset: CompressionPreset::Fast,
            zip_codec: ZipCodec::Deflate,
            smart_store_bypass: true,
            layout: PackageLayout::MergedSingleArchive,
            source_volumes: vec!["C:".into()],
            target_volume: "E:".into(),
            total_files: ENTRY_COUNT as u64,
            total_raw_bytes: 0,
            files,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        assert!(
            manifest_bytes.len() as u64 > 64 * 1024 * 1024,
            "回归样本清单必须超过旧 64 MiB 上限，实际 {} 字节",
            manifest_bytes.len()
        );
        let mf_opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(1));
        zw.start_file(IN_ARCHIVE_MANIFEST_NAME, mf_opts).unwrap();
        zw.write_all(&manifest_bytes).unwrap();
        zw.finish().unwrap();
    }

    let cancel = AtomicBool::new(false);
    let rep = verify_archive_file(
        &zip_path,
        VerifyMode::Fast,
        None,
        false,
        None,
        &cancel,
        &NoopReporter,
    )
    .unwrap();
    assert!(rep.ok, "超 64 MiB 清单应通过 Fast 校验：{:?}", rep.issues);
    assert_eq!(rep.files_checked, ENTRY_COUNT as u64);
}
