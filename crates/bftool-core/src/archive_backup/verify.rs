//! 纯 Rust 双重校验（Fast / Deep）、独立离线自证、历史枚举与 `staged.json` 崩溃恢复。

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use sha2::{Digest, Sha256};

use crate::archive_backup::pack_zip::inspect_zip_central_directory_raw;
use crate::archive_backup::path_safety::{
    validate_archive_entry_path, zip_entry_is_link_or_special,
};
use crate::archive_backup::stream_io::{
    check_cancel, hash_file_stream, hash_reader_bounded, SOURCE_READ_BUF_BYTES,
};
use crate::archive_backup::types::{
    ArchiveFormat, ArchiveHistoryRecord, ArchiveVerifyReport, InArchiveManifest, JobReceipt,
    JobRecord, JobState, StagedAnchor, VerifyIssue, VerifyMode,
};
use crate::archive_backup::{
    BACKUP_NAMESPACE, IN_ARCHIVE_MANIFEST_NAME, MANIFEST_SCHEMA, MAX_MANIFEST_JSON_BYTES,
    PROTOCOL_ID,
};
use crate::bandizip::{verify_with_bandizip_cli, BandizipInstall};
use crate::engine::destination::{file_identity, SafeDir};
use crate::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};

fn validate_manifest_schema(manifest: &InArchiveManifest) -> Result<()> {
    if manifest.schema != MANIFEST_SCHEMA || manifest.version != 2 {
        bail!(
            "不支持的包内清单协议：schema={:?} version={}",
            manifest.schema,
            manifest.version
        );
    }
    if manifest.total_files != manifest.files.len() as u64 {
        bail!(
            "包内清单文件总数不一致：声明 {}，实际条目 {}",
            manifest.total_files,
            manifest.files.len()
        );
    }
    let sum_bytes: u64 = manifest.files.iter().map(|f| f.size).sum();
    if sum_bytes != manifest.total_raw_bytes {
        bail!(
            "包内清单总字节数不一致：声明 {}，条目累加 {}",
            manifest.total_raw_bytes,
            sum_bytes
        );
    }
    Ok(())
}

/// 内部校验结果（供 `VerifyingStage` 回读校验与公开 `verify_archive_file` 复用）。
pub(crate) struct StructuralVerifyOutcome {
    pub manifest: InArchiveManifest,
    pub files_checked: u64,
    pub issues: Vec<VerifyIssue>,
}

/// 校验 `.zip` 中央目录结构、UTF-8 Bit 11、包内 `.bftool-manifest.json` 以及（Deep 模式下）
/// 纯 Rust 流式全量解压重算原始 `SHA-256`（不落盘，强制防解压炸弹字节上限）。
pub(crate) fn verify_zip_structure_and_manifest(
    file: &mut File,
    mode: VerifyMode,
    expected_manifest_bytes: Option<&[u8]>,
    expected_manifest_sha256: Option<&str>,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<StructuralVerifyOutcome> {
    check_cancel(cancel)?;
    let mut issues = Vec::new();

    // 1. 原始二进制中央目录审查（UTF-8 Bit 11、Zip64 EOCD、平台属性、反斜杠）
    let raw_cd = inspect_zip_central_directory_raw(file)?;
    if raw_cd.has_backslash_entry {
        issues.push(VerifyIssue {
            entry_path: "<central-directory>".into(),
            message: "ZIP 中央目录包含非法反斜杠路径分隔符".into(),
        });
    }
    if raw_cd.has_link_or_reparse_entry {
        issues.push(VerifyIssue {
            entry_path: "<central-directory>".into(),
            message: "ZIP 中央目录包含被禁止的符号链接或重解析点条目".into(),
        });
    }
    if raw_cd.non_ascii_entries > 0 && raw_cd.utf8_flagged_non_ascii != raw_cd.non_ascii_entries {
        issues.push(VerifyIssue {
            entry_path: "<central-directory>".into(),
            message: format!(
                "ZIP 非 ASCII 文件名缺少 UTF-8 标志位（Bit 11）：总计 {} 项，仅 {} 项置位",
                raw_cd.non_ascii_entries, raw_cd.utf8_flagged_non_ascii
            ),
        });
    }

    // 2. 打开 ZipArchive 读取 `.bftool-manifest.json` 并校验条目 1-to-1 双射
    file.seek(SeekFrom::Start(0))?;
    let mut archive = zip::ZipArchive::new(file).context("解析 ZIP 中央目录失败")?;

    let manifest_bytes = {
        let mut mf = archive
            .by_name(IN_ARCHIVE_MANIFEST_NAME)
            .context("压缩包根目录缺少自包含清单 .bftool-manifest.json")?;
        if mf.size() > MAX_MANIFEST_JSON_BYTES {
            bail!("包内 .bftool-manifest.json 体积超过安全上限");
        }
        let mut out = Vec::with_capacity(mf.size() as usize);
        let mut limited = (&mut mf).take(MAX_MANIFEST_JSON_BYTES + 1);
        limited.read_to_end(&mut out)?;
        if out.len() as u64 > MAX_MANIFEST_JSON_BYTES {
            bail!("包内 .bftool-manifest.json 解压体积超过安全上限");
        }
        out
    };
    let manifest_sha256 = format!("{:X}", Sha256::digest(&manifest_bytes));

    if let Some(exp_bytes) = expected_manifest_bytes {
        if manifest_bytes.as_slice() != exp_bytes {
            issues.push(VerifyIssue {
                entry_path: IN_ARCHIVE_MANIFEST_NAME.into(),
                message: "回读到的 .bftool-manifest.json 与内存清单字节不一致".into(),
            });
        }
    }
    if let Some(exp_sha) = expected_manifest_sha256 {
        if !manifest_sha256.eq_ignore_ascii_case(exp_sha) {
            issues.push(VerifyIssue {
                entry_path: IN_ARCHIVE_MANIFEST_NAME.into(),
                message: format!(
                    "包内清单 SHA-256 与收据锚点不符：预期 {exp_sha}，实际 {manifest_sha256}"
                ),
            });
        }
    }

    let manifest: InArchiveManifest =
        serde_json::from_slice(&manifest_bytes).context("解析包内 .bftool-manifest.json 失败")?;
    validate_manifest_schema(&manifest)?;

    let mut expected_map: BTreeMap<&str, &crate::archive_backup::types::ManifestFileEntry> =
        BTreeMap::new();
    for entry in &manifest.files {
        if expected_map
            .insert(entry.archive_path.as_str(), entry)
            .is_some()
        {
            issues.push(VerifyIssue {
                entry_path: entry.archive_path.clone(),
                message: "包内清单存在重复路径条目".into(),
            });
        }
    }

    let mut seen_manifest_entries = 0u64;
    let mut seen_paths = std::collections::HashSet::with_capacity(manifest.files.len());
    let mut files_checked = 0u64;
    let mut read_buf = if mode == VerifyMode::Deep {
        vec![0u8; SOURCE_READ_BUF_BYTES]
    } else {
        Vec::new()
    };
    let mut decompressed_bytes_total = 0u64;

    for idx in 0..archive.len() {
        check_cancel(cancel)?;
        let mut zf = archive
            .by_index(idx)
            .with_context(|| format!("读取 ZIP 第 {idx} 项头失败"))?;
        let name = zf
            .name()
            .with_context(|| format!("ZIP 第 {idx} 项包含非 UTF-8 文件名"))?
            .into_owned();

        if zip_entry_is_link_or_special(&zf) {
            issues.push(VerifyIssue {
                entry_path: name,
                message: "ZIP 条目为非法符号链接或特殊文件".into(),
            });
            continue;
        }

        if name == IN_ARCHIVE_MANIFEST_NAME {
            seen_manifest_entries += 1;
            continue;
        }

        if let Err(err) = validate_archive_entry_path(&name, false) {
            issues.push(VerifyIssue {
                entry_path: name,
                message: format!("条目路径不合法：{err}"),
            });
            continue;
        }

        if !seen_paths.insert(name.clone()) {
            issues.push(VerifyIssue {
                entry_path: name,
                message: "ZIP 内存在重复条目名".into(),
            });
            continue;
        }

        let Some(expected) = expected_map.get(name.as_str()) else {
            issues.push(VerifyIssue {
                entry_path: name,
                message: "ZIP 内存在清单未登记的额外条目".into(),
            });
            continue;
        };

        if zf.size() != expected.size {
            issues.push(VerifyIssue {
                entry_path: name.clone(),
                message: format!(
                    "中央目录声明大小不符：清单 {} 字节，ZIP 头 {} 字节",
                    expected.size,
                    zf.size()
                ),
            });
            continue;
        }

        if mode == VerifyMode::Deep {
            match hash_reader_bounded(&mut zf, &mut read_buf, expected.size, cancel, |delta| {
                decompressed_bytes_total = decompressed_bytes_total.saturating_add(delta);
            }) {
                Ok((actual_size, actual_sha)) => {
                    if actual_size != expected.size {
                        issues.push(VerifyIssue {
                            entry_path: name.clone(),
                            message: format!(
                                "解压后实际字节数不符：预期 {}，实际 {}",
                                expected.size, actual_size
                            ),
                        });
                    } else if !actual_sha.eq_ignore_ascii_case(&expected.sha256) {
                        issues.push(VerifyIssue {
                            entry_path: name.clone(),
                            message: format!(
                                "内容 SHA-256 校验失败：预期 {}，实际 {}",
                                expected.sha256, actual_sha
                            ),
                        });
                    }
                }
                Err(err) => {
                    if crate::archive_backup::stream_io::is_cancelled_error(&err) {
                        return Err(err);
                    }
                    issues.push(VerifyIssue {
                        entry_path: name.clone(),
                        message: format!("流式解压校验失败（CRC32/数据损坏或超限）：{err}"),
                    });
                }
            }
        }

        files_checked += 1;
        if files_checked.is_multiple_of(64) || files_checked == manifest.total_files {
            reporter.on_archive_progress(&ArchiveProgressSnapshot {
                phase: ArchivePhase::VerifyingArchive,
                current_file: name,
                files_done: files_checked,
                files_total: manifest.total_files,
                source_bytes_read: decompressed_bytes_total,
                source_bytes_total: manifest.total_raw_bytes,
                archive_bytes_written: 0,
            });
        }
    }

    if seen_manifest_entries != 1 {
        issues.push(VerifyIssue {
            entry_path: IN_ARCHIVE_MANIFEST_NAME.into(),
            message: format!("包内 .bftool-manifest.json 数量异常：{seen_manifest_entries}"),
        });
    }
    for exp_path in expected_map.keys() {
        if !seen_paths.contains(*exp_path) {
            issues.push(VerifyIssue {
                entry_path: (*exp_path).to_string(),
                message: "清单登记的文件在 ZIP 中缺失".into(),
            });
        }
    }

    Ok(StructuralVerifyOutcome {
        manifest,
        files_checked,
        issues,
    })
}

/// 校验 `.tar.zst`（流式解帧校验 Zstd XXH64 + TAR 头校验和 + `.bftool-manifest.json` 1-to-1 比对；
/// Deep 模式下同步逐文件重算原始 `SHA-256` 且强制限制每条目字节上限）。
pub(crate) fn verify_tar_zst_structure_and_manifest(
    file: &mut File,
    mode: VerifyMode,
    expected_manifest_bytes: Option<&[u8]>,
    expected_manifest_sha256: Option<&str>,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<StructuralVerifyOutcome> {
    check_cancel(cancel)?;
    file.seek(SeekFrom::Start(0))?;
    let decoder = zstd::stream::read::Decoder::new(file).context("初始化 Zstandard 解码器失败")?;
    let mut tar = tar::Archive::new(decoder);

    let mut read_buf = vec![0u8; SOURCE_READ_BUF_BYTES];
    let mut issues = Vec::new();
    let mut observed: HashMap<String, (u64, Option<String>)> = HashMap::new();
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut decompressed_bytes_total = 0u64;

    for entry_res in tar.entries().context("读取 TAR 条目流失败")? {
        check_cancel(cancel)?;
        let mut entry = entry_res.context("解析 TAR 条目头失败（可能存在数据损坏）")?;
        let etype = entry.header().entry_type();
        let raw_path = entry
            .path()
            .context("读取 TAR 条目路径失败")?
            .to_string_lossy()
            .into_owned();

        if !etype.is_file() {
            if etype.is_dir() {
                if let Err(err) = validate_archive_entry_path(&raw_path, true) {
                    issues.push(VerifyIssue {
                        entry_path: raw_path,
                        message: format!("TAR 目录路径非法：{err}"),
                    });
                }
                continue;
            }
            issues.push(VerifyIssue {
                entry_path: raw_path,
                message: format!("TAR 包含被禁止的特殊/链接条目类型：{etype:?}"),
            });
            continue;
        }

        if raw_path == IN_ARCHIVE_MANIFEST_NAME {
            let declared = entry.size();
            if declared > MAX_MANIFEST_JSON_BYTES {
                bail!("包内 .bftool-manifest.json 体积超过安全上限");
            }
            let mut out = Vec::with_capacity(declared as usize);
            (&mut entry)
                .take(MAX_MANIFEST_JSON_BYTES + 1)
                .read_to_end(&mut out)?;
            if out.len() as u64 != declared {
                bail!("包内 .bftool-manifest.json 实际长度与 TAR 头不符");
            }
            if manifest_bytes.is_some() {
                issues.push(VerifyIssue {
                    entry_path: IN_ARCHIVE_MANIFEST_NAME.into(),
                    message: "TAR 流中出现多个 .bftool-manifest.json".into(),
                });
            }
            manifest_bytes = Some(out);
            continue;
        }

        if let Err(err) = validate_archive_entry_path(&raw_path, false) {
            issues.push(VerifyIssue {
                entry_path: raw_path,
                message: format!("TAR 条目路径不合法：{err}"),
            });
            continue;
        }

        let declared_size = entry.size();
        let computed_sha = if mode == VerifyMode::Deep {
            let (actual_len, sha) =
                hash_reader_bounded(&mut entry, &mut read_buf, declared_size, cancel, |delta| {
                    decompressed_bytes_total = decompressed_bytes_total.saturating_add(delta);
                })?;
            if actual_len != declared_size {
                issues.push(VerifyIssue {
                    entry_path: raw_path.clone(),
                    message: format!(
                        "TAR 条目解压字节数不符：头声明 {declared_size}，实际 {actual_len}"
                    ),
                });
            }
            Some(sha)
        } else {
            // Fast 模式仍流式排空当前条目以驱动 Zstd 帧校验与读取流尾 manifest，不耗费 SHA-256 算力
            let mut skipped = 0u64;
            loop {
                check_cancel(cancel)?;
                let n = entry.read(&mut read_buf)?;
                if n == 0 {
                    break;
                }
                skipped = skipped.saturating_add(n as u64);
                decompressed_bytes_total = decompressed_bytes_total.saturating_add(n as u64);
            }
            if skipped != declared_size {
                issues.push(VerifyIssue {
                    entry_path: raw_path.clone(),
                    message: format!("TAR 条目截断：声明 {declared_size}，实读 {skipped}"),
                });
            }
            None
        };

        if observed
            .insert(raw_path.clone(), (declared_size, computed_sha))
            .is_some()
        {
            issues.push(VerifyIssue {
                entry_path: raw_path.clone(),
                message: "TAR 内存在重复路径条目".into(),
            });
        }

        if observed.len().is_multiple_of(64) {
            reporter.on_archive_progress(&ArchiveProgressSnapshot {
                phase: ArchivePhase::VerifyingArchive,
                current_file: raw_path,
                files_done: observed.len() as u64,
                files_total: observed.len() as u64,
                source_bytes_read: decompressed_bytes_total,
                source_bytes_total: decompressed_bytes_total,
                archive_bytes_written: 0,
            });
        }
    }

    // 显式排空剩余 TAR EOF 零块与 Zstd 帧尾 XXH64 校验和
    let mut decoder = tar.into_inner();
    let mut tail_buf = [0u8; 4096];
    loop {
        check_cancel(cancel)?;
        let n = decoder
            .read(&mut tail_buf)
            .context("Zstandard 帧尾 XXH64 校验或解帧失败（文件已损坏）")?;
        if n == 0 {
            break;
        }
    }

    let manifest_bytes = manifest_bytes.context("压缩包缺少自包含清单 .bftool-manifest.json")?;
    let manifest_sha256 = format!("{:X}", Sha256::digest(&manifest_bytes));

    if let Some(exp_bytes) = expected_manifest_bytes {
        if manifest_bytes.as_slice() != exp_bytes {
            issues.push(VerifyIssue {
                entry_path: IN_ARCHIVE_MANIFEST_NAME.into(),
                message: "回读到的 .bftool-manifest.json 与内存清单字节不一致".into(),
            });
        }
    }
    if let Some(exp_sha) = expected_manifest_sha256 {
        if !manifest_sha256.eq_ignore_ascii_case(exp_sha) {
            issues.push(VerifyIssue {
                entry_path: IN_ARCHIVE_MANIFEST_NAME.into(),
                message: format!(
                    "包内清单 SHA-256 与收据锚点不符：预期 {exp_sha}，实际 {manifest_sha256}"
                ),
            });
        }
    }

    let manifest: InArchiveManifest =
        serde_json::from_slice(&manifest_bytes).context("解析包内 .bftool-manifest.json 失败")?;
    validate_manifest_schema(&manifest)?;

    let mut files_checked = 0u64;
    let mut expected_set = std::collections::HashSet::with_capacity(manifest.files.len());
    for entry in &manifest.files {
        expected_set.insert(entry.archive_path.as_str());
        match observed.get(&entry.archive_path) {
            None => issues.push(VerifyIssue {
                entry_path: entry.archive_path.clone(),
                message: "清单登记的文件在 TAR.ZST 中缺失".into(),
            }),
            Some((actual_size, actual_sha)) => {
                if *actual_size != entry.size {
                    issues.push(VerifyIssue {
                        entry_path: entry.archive_path.clone(),
                        message: format!(
                            "文件大小不符：清单 {} 字节，TAR 实际 {} 字节",
                            entry.size, actual_size
                        ),
                    });
                }
                if let Some(sha) = actual_sha {
                    if !sha.eq_ignore_ascii_case(&entry.sha256) {
                        issues.push(VerifyIssue {
                            entry_path: entry.archive_path.clone(),
                            message: format!(
                                "内容 SHA-256 校验失败：预期 {}，实际 {}",
                                entry.sha256, sha
                            ),
                        });
                    }
                }
                files_checked += 1;
            }
        }
    }

    for obs_path in observed.keys() {
        if !expected_set.contains(obs_path.as_str()) {
            issues.push(VerifyIssue {
                entry_path: obs_path.clone(),
                message: "TAR.ZST 内存在清单未登记的额外条目".into(),
            });
        }
    }

    Ok(StructuralVerifyOutcome {
        manifest,
        files_checked,
        issues,
    })
}

/// 校验单个 `.zip` 或 `.tar.zst` 压缩包（支持有收据锚点核对与脱离 `.bftool-backup` 的独立离线自证）。
pub fn verify_archive_file(
    archive_path: &Path,
    mode: VerifyMode,
    expected_receipt: Option<&JobReceipt>,
    run_bandizip: bool,
    bandizip: Option<&BandizipInstall>,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<ArchiveVerifyReport> {
    check_cancel(cancel)?;
    let file_name = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("压缩包路径缺少有效 UTF-8 文件名")?;
    let format = ArchiveFormat::detect_from_name(file_name).with_context(|| {
        format!("无法从扩展名识别支持的归档格式（.zip / .tar.zst）：{file_name}")
    })?;

    let parent = archive_path.parent().context("压缩包路径缺少父目录")?;
    let safe_parent = SafeDir::open(parent, false)?;
    let mut file = safe_parent.read_regular(Path::new(file_name))?;
    let file_len = file.metadata()?.len();

    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::VerifyingArchive,
        current_file: format!("正在计算外层 SHA-256：{file_name}"),
        files_done: 0,
        files_total: 1,
        source_bytes_read: 0,
        source_bytes_total: file_len,
        archive_bytes_written: 0,
    });

    // 1. 外层 SHA-256 全量校验
    let mut hashed_bytes = 0u64;
    let (actual_len, actual_outer_sha256) =
        hash_file_stream(&mut file, false, Some(file_len), cancel, |delta| {
            hashed_bytes = hashed_bytes.saturating_add(delta);
        })?;

    let mut issues = Vec::new();
    let mut expected_outer = None;
    let mut expected_manifest_sha = None;
    if let Some(receipt) = expected_receipt {
        if receipt.archive_bytes != actual_len {
            issues.push(VerifyIssue {
                entry_path: file_name.to_string(),
                message: format!(
                    "压缩包体积与收据不符：收据 {} 字节，实际 {} 字节",
                    receipt.archive_bytes, actual_len
                ),
            });
        }
        if let Some(ref exp_sha) = receipt.outer_sha256 {
            expected_outer = Some(exp_sha.clone());
            if !actual_outer_sha256.eq_ignore_ascii_case(exp_sha) {
                issues.push(VerifyIssue {
                    entry_path: file_name.to_string(),
                    message: format!(
                        "压缩包外层 SHA-256 校验失败（可能发生比特翻转或篡改）：预期 {exp_sha}，实际 {actual_outer_sha256}"
                    ),
                });
            }
        }
        expected_manifest_sha = receipt.manifest_sha256.as_deref();
    }

    // 2. 结构 + 清单 + （Deep 模式下）流式全量解压校验
    let mut files_checked = 0u64;
    let mut total_raw_bytes = 0u64;
    let structural = match format {
        ArchiveFormat::Zip => verify_zip_structure_and_manifest(
            &mut file,
            mode,
            None,
            expected_manifest_sha,
            cancel,
            reporter,
        ),
        ArchiveFormat::TarZst => verify_tar_zst_structure_and_manifest(
            &mut file,
            mode,
            None,
            expected_manifest_sha,
            cancel,
            reporter,
        ),
    };
    match structural {
        Ok(outcome) => {
            files_checked = outcome.files_checked;
            total_raw_bytes = outcome.manifest.total_raw_bytes;
            issues.extend(outcome.issues);
        }
        Err(err) => {
            if crate::archive_backup::stream_io::is_cancelled_error(&err) {
                return Err(err);
            }
            issues.push(VerifyIssue {
                entry_path: file_name.to_string(),
                message: format!("归档结构或内容校验异常：{err}"),
            });
        }
    }

    // 释放读句柄，方便外部可选 bz.exe t 打开
    drop(file);

    // 3. 可选 Bandizip 外部交叉验包（核心校验始终独立完成）
    let bandizip_test = if run_bandizip {
        if let Some(bz) = bandizip.filter(|b| b.can_cli_test()) {
            let res = verify_with_bandizip_cli(bz, archive_path, cancel)?;
            if !res.ok {
                issues.push(VerifyIssue {
                    entry_path: file_name.to_string(),
                    message: format!("Bandizip (bz.exe t) 外部交叉验包失败：{}", res.summary),
                });
            }
            Some(res)
        } else {
            None
        }
    } else {
        None
    };

    let ok = issues.is_empty();
    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::Completed,
        current_file: file_name.to_string(),
        files_done: files_checked,
        files_total: files_checked,
        source_bytes_read: total_raw_bytes,
        source_bytes_total: total_raw_bytes,
        archive_bytes_written: actual_len,
    });

    Ok(ArchiveVerifyReport {
        archive_path: archive_path.to_path_buf(),
        format,
        mode,
        ok,
        has_receipt_anchor: expected_receipt.is_some(),
        archive_bytes: actual_len,
        actual_outer_sha256,
        expected_outer_sha256: expected_outer,
        files_checked,
        total_raw_bytes,
        bandizip_test,
        issues,
    })
}

/// 崩溃恢复（Stage 1 复核 S2 项）：
/// 针对存在 `staged.json` 但缺失 `receipt.json` 的任务目录，先持排他锁，再按 `stage_file_identity`
/// 在 `target_dir` 中检索已重命名的孤儿压缩包：
/// - 若命中且字节数匹配：补写 `Completed (recovered = true)` 收据；
/// - 若未命中：仅清理 `stage/` 下符合命名格式的受管 `.part`/`.bftool-meta-tmp` 并补写 `Interrupted` 收据。
pub(crate) fn recover_interrupted_jobs(target_safe: &SafeDir, cancel: &AtomicBool) -> Result<()> {
    check_cancel(cancel)?;
    let Ok(ns) = target_safe.open_existing_dir(Path::new(BACKUP_NAMESPACE)) else {
        return Ok(());
    };
    let Ok(jobs_dir) = ns.open_existing_dir(Path::new("jobs")) else {
        return Ok(());
    };

    let job_names = jobs_dir.list_entries_checked(|| check_cancel(cancel))?;
    for os_job in job_names {
        check_cancel(cancel)?;
        let Ok(job_dir) = jobs_dir.open_existing_dir(Path::new(&os_job)) else {
            continue;
        };
        // 已落盘 receipt.json 的任务无需恢复
        if job_dir.read_regular(Path::new("receipt.json")).is_ok() {
            continue;
        }
        // 获取任务排他锁：若正在运行中则跳过，绝不干扰活跃写入任务
        let Ok(_lock) = job_dir.lock_exclusive(Path::new("job.lock")) else {
            continue;
        };
        // 双检 receipt.json
        if job_dir.read_regular(Path::new("receipt.json")).is_ok() {
            continue;
        }

        let staged: Option<StagedAnchor> = job_dir
            .read_regular(Path::new("staged.json"))
            .ok()
            .and_then(|mut f| {
                let mut bytes = Vec::new();
                f.read_to_end(&mut bytes).ok()?;
                serde_json::from_slice(&bytes).ok()
            });

        if let Some(anchor) = staged {
            // 按 FileIdentity 扫描 target_dir 寻找重命名成功但写收据前掉电的压缩包
            let mut matched_name: Option<String> = None;
            if let Ok(target_entries) = target_safe.list_entries_checked(|| check_cancel(cancel)) {
                for cand in target_entries {
                    let Some(cname) = cand.to_str() else {
                        continue;
                    };
                    if ArchiveFormat::detect_from_name(cname) != Some(anchor.format) {
                        continue;
                    }
                    if let Ok(f) = target_safe.read_regular(Path::new(cname)) {
                        if let (Ok(id), Ok(meta)) = (file_identity(&f), f.metadata()) {
                            if id == anchor.stage_file_identity
                                && meta.len() == anchor.archive_bytes
                            {
                                matched_name = Some(cname.to_string());
                                break;
                            }
                        }
                    }
                }
            }

            if let Some(published_name) = matched_name {
                let receipt = JobReceipt {
                    protocol: PROTOCOL_ID.to_string(),
                    version: 2,
                    job_id: anchor.job_id.clone(),
                    state: JobState::Completed,
                    recovered: true,
                    finished_at_utc: Utc::now().to_rfc3339(),
                    format: anchor.format,
                    published_archive_name: Some(published_name),
                    published_file_identity: Some(anchor.stage_file_identity),
                    archive_bytes: anchor.archive_bytes,
                    total_files: anchor.total_files,
                    total_raw_bytes: anchor.total_raw_bytes,
                    outer_sha256: Some(anchor.outer_sha256),
                    manifest_sha256: Some(anchor.manifest_sha256),
                    error_message: None,
                    bandizip_test: None,
                };
                if let Ok(bytes) = serde_json::to_vec_pretty(&receipt) {
                    let _ = job_dir.write_metadata_new(Path::new("receipt.json"), &bytes);
                }
                let _ = job_dir.remove_empty_child_dir(std::ffi::OsStr::new("stage"));
                continue;
            }

            // 未在 target_dir 找到已发布包 -> 仅清理与 staged.json 记录的 FileIdentity 精确匹配的受管 .part，绝不误删未知文件
            if let Ok(stage_dir) = job_dir.open_existing_dir(Path::new("stage")) {
                if let Ok(stage_entries) = stage_dir.list_entries_checked(|| check_cancel(cancel)) {
                    for se in stage_entries {
                        if let Some(sname) = se.to_str() {
                            if sname == anchor.stage_part_name {
                                if let Ok(f) = stage_dir.read_regular(Path::new(sname)) {
                                    let matches_id = file_identity(&f)
                                        .is_ok_and(|id| id == anchor.stage_file_identity);
                                    drop(f);
                                    if matches_id {
                                        let _ = stage_dir.remove_regular(Path::new(sname));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let _ = job_dir.remove_empty_child_dir(std::ffi::OsStr::new("stage"));
            let receipt = JobReceipt {
                protocol: PROTOCOL_ID.to_string(),
                version: 2,
                job_id: anchor.job_id,
                state: JobState::Interrupted,
                recovered: true,
                finished_at_utc: Utc::now().to_rfc3339(),
                format: anchor.format,
                published_archive_name: None,
                published_file_identity: None,
                archive_bytes: 0,
                total_files: anchor.total_files,
                total_raw_bytes: anchor.total_raw_bytes,
                outer_sha256: None,
                manifest_sha256: None,
                error_message: Some("任务在发布前异常中断，已安全清理孤儿暂存文件".into()),
                bandizip_test: None,
            };
            if let Ok(bytes) = serde_json::to_vec_pretty(&receipt) {
                let _ = job_dir.write_metadata_new(Path::new("receipt.json"), &bytes);
            }
        } else {
            // 尚未写到 staged.json 即强杀：仅清理 stage/ 下受管 .part 并写 Interrupted 收据
            if let Ok(stage_dir) = job_dir.open_existing_dir(Path::new("stage")) {
                if let Ok(stage_entries) = stage_dir.list_entries_checked(|| check_cancel(cancel)) {
                    for se in stage_entries {
                        if let Some(sname) = se.to_str() {
                            if sname.ends_with(".part") || sname.ends_with(".bftool-meta-tmp") {
                                let _ = stage_dir.remove_regular(Path::new(sname));
                            }
                        }
                    }
                }
            }
            let _ = job_dir.remove_empty_child_dir(std::ffi::OsStr::new("stage"));
            let job_meta: Option<JobRecord> = job_dir
                .read_regular(Path::new("job.json"))
                .ok()
                .and_then(|mut f| {
                    let mut buf = Vec::new();
                    f.read_to_end(&mut buf).ok()?;
                    serde_json::from_slice(&buf).ok()
                });
            let (job_id, format, total_files, total_raw_bytes) = match job_meta {
                Some(r) => (r.job_id, r.format, r.expected_files, r.expected_raw_bytes),
                None => (
                    os_job.to_string_lossy().into_owned(),
                    ArchiveFormat::Zip,
                    0,
                    0,
                ),
            };
            let receipt = JobReceipt {
                protocol: PROTOCOL_ID.to_string(),
                version: 2,
                job_id,
                state: JobState::Interrupted,
                recovered: true,
                finished_at_utc: Utc::now().to_rfc3339(),
                format,
                published_archive_name: None,
                published_file_identity: None,
                archive_bytes: 0,
                total_files,
                total_raw_bytes,
                outer_sha256: None,
                manifest_sha256: None,
                error_message: Some("任务在生成暂存锚点前异常中断，已安全清理孤儿暂存文件".into()),
                bandizip_test: None,
            };
            if let Ok(bytes) = serde_json::to_vec_pretty(&receipt) {
                let _ = job_dir.write_metadata_new(Path::new("receipt.json"), &bytes);
            }
        }
    }
    Ok(())
}

/// 列出目标盘目录下全部历史备份包（含掉电恢复后的收据记录，按时间倒序）。
pub fn list_archive_history(
    target_dir: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<ArchiveHistoryRecord>> {
    check_cancel(cancel)?;
    if !target_dir.exists() {
        return Ok(Vec::new());
    }
    let target_safe = SafeDir::open(target_dir, false)?;
    let _ = recover_interrupted_jobs(&target_safe, cancel);

    let mut records = Vec::new();
    let mut tracked_names = std::collections::HashSet::new();

    if let Ok(ns) = target_safe.open_existing_dir(Path::new(BACKUP_NAMESPACE)) {
        if let Ok(jobs_dir) = ns.open_existing_dir(Path::new("jobs")) {
            for os_job in jobs_dir.list_entries_checked(|| check_cancel(cancel))? {
                check_cancel(cancel)?;
                let Ok(job_dir) = jobs_dir.open_existing_dir(Path::new(&os_job)) else {
                    continue;
                };
                let Ok(mut rf) = job_dir.read_regular(Path::new("receipt.json")) else {
                    continue;
                };
                let mut bytes = Vec::new();
                if rf.read_to_end(&mut bytes).is_err() {
                    continue;
                }
                let Ok(receipt) = serde_json::from_slice::<JobReceipt>(&bytes) else {
                    continue;
                };
                if receipt.state != JobState::Completed {
                    continue;
                }
                let Some(ref archive_name) = receipt.published_archive_name else {
                    continue;
                };
                tracked_names.insert(archive_name.to_ascii_lowercase());
                let archive_path = target_dir.join(archive_name);
                let archive_exists = target_safe.read_regular(Path::new(archive_name)).is_ok();
                records.push(ArchiveHistoryRecord {
                    job_id: receipt.job_id.clone(),
                    archive_name: archive_name.clone(),
                    archive_path,
                    format: receipt.format,
                    state: receipt.state,
                    recovered: receipt.recovered,
                    archive_exists,
                    finished_at_utc: receipt.finished_at_utc.clone(),
                    total_files: receipt.total_files,
                    total_raw_bytes: receipt.total_raw_bytes,
                    archive_bytes: receipt.archive_bytes,
                    outer_sha256: receipt.outer_sha256.clone(),
                    receipt: Some(receipt),
                });
            }
        }
    }

    // 按完成时间倒序排列（最新在最前）
    records.sort_by(|a, b| b.finished_at_utc.cmp(&a.finished_at_utc));
    Ok(records)
}

/// 校验目标目录下所有已记录的历史备份包。
pub fn verify_backup_target(
    target_dir: &Path,
    mode: VerifyMode,
    run_bandizip: bool,
    bandizip: Option<&BandizipInstall>,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<Vec<ArchiveVerifyReport>> {
    let history = list_archive_history(target_dir, cancel)?;
    if history.is_empty() {
        bail!(
            "目标目录下未找到任何已完成的 v2 备份包记录：{}",
            target_dir.display()
        );
    }
    let mut reports = Vec::with_capacity(history.len());
    for rec in history {
        check_cancel(cancel)?;
        if !rec.archive_exists {
            reports.push(ArchiveVerifyReport {
                archive_path: rec.archive_path,
                format: rec.format,
                mode,
                ok: false,
                has_receipt_anchor: rec.receipt.is_some(),
                archive_bytes: 0,
                actual_outer_sha256: String::new(),
                expected_outer_sha256: rec.outer_sha256,
                files_checked: 0,
                total_raw_bytes: rec.total_raw_bytes,
                bandizip_test: None,
                issues: vec![VerifyIssue {
                    entry_path: rec.archive_name,
                    message: "目标盘上找不到该历史备份包文件（可能已被移动或删除）".into(),
                }],
            });
            continue;
        }
        let rep = verify_archive_file(
            &rec.archive_path,
            mode,
            rec.receipt.as_ref(),
            run_bandizip,
            bandizip,
            cancel,
            reporter,
        )?;
        reports.push(rep);
    }
    Ok(reports)
}
