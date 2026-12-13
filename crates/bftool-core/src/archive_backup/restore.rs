//! 纯 Rust 安全还原引擎（Zip Slip / ADS / 设备名 / 重解析点拦截 + `KeepBoth` 防覆盖 + 还原后逐文件重算 SHA-256）。

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::archive_backup::pack_zip::inspect_zip_central_directory_raw;
use crate::archive_backup::path_safety::{
    validate_archive_entry_path, zip_entry_is_link_or_special,
};
use crate::archive_backup::stream_io::{check_cancel, hash_file_stream, SOURCE_READ_BUF_BYTES};
use crate::archive_backup::types::{
    ArchiveFormat, InArchiveManifest, RestoreRequest, RestoreSummary,
};
use crate::archive_backup::{IN_ARCHIVE_MANIFEST_NAME, MANIFEST_SCHEMA, MAX_MANIFEST_JSON_BYTES};
use crate::engine::destination::{file_identity, SafeDir};
use crate::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};

const KEEPBOTH_MAX_ATTEMPTS: usize = 10_000;

fn is_already_exists_io(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::AlreadyExists {
        return true;
    }
    #[cfg(windows)]
    {
        if matches!(err.raw_os_error(), Some(80 | 183)) {
            return true;
        }
    }
    false
}

fn keepboth_leaf_candidate(leaf: &str, attempt: usize) -> String {
    if attempt == 0 {
        return leaf.to_string();
    }
    if let Some(dot) = leaf.rfind('.') {
        if dot > 0 {
            return format!("{} ({attempt}){}", &leaf[..dot], &leaf[dot..]);
        }
    }
    format!("{leaf} ({attempt})")
}

/// 将单条解压流安全写入目标 `SafeDir` 下的 `.part` 持权句柄（施加解压炸弹上限），
/// **在原子发布前**先核对流式 `SHA-256` 与清单一致，不一致即销毁 `.part` 不留篡改文件；
/// 校验通过且 `sync_all` 后再按 `KeepBoth` `no-replace` 原子发布。
#[allow(clippy::too_many_arguments)]
fn extract_stream_to_safedir(
    parent_safe: &SafeDir,
    leaf_name: &str,
    reader: &mut dyn Read,
    expected_size: u64,
    expected_sha256: &str,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> Result<(String, String, u64, bool)> {
    check_cancel(cancel)?;
    let (_part_name, mut stage_file) =
        parent_safe.create_owned_stage_file(OsStr::new(leaf_name))?;
    let mut published = false;

    let res = (|| -> Result<(String, String, u64, bool)> {
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        let limit = expected_size.saturating_add(1);
        let mut bounded = reader.take(limit);
        loop {
            check_cancel(cancel)?;
            let n = bounded.read(buf)?;
            if n == 0 {
                break;
            }
            written = written.saturating_add(n as u64);
            if written > expected_size {
                bail!(
                    "还原检测到解压字节超限（潜在解压炸弹）：{leaf_name} 声明 {expected_size} 字节"
                );
            }
            stage_file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
        }
        if written != expected_size {
            bail!("还原条目 {leaf_name} 长度不匹配：预期 {expected_size}，实际 {written}");
        }
        let stream_sha = format!("{:X}", hasher.finalize());
        if !stream_sha.eq_ignore_ascii_case(expected_sha256) {
            bail!(
                "解压内容 SHA-256 与清单不符（{leaf_name}）：预期 {expected_sha256}，实际 {stream_sha}（已拦截发布并销毁暂存）"
            );
        }
        stage_file
            .sync_all()
            .context("还原文件落盘 sync_all 失败")?;

        let mut final_name = None;
        let mut renamed = false;
        for attempt in 0..=KEEPBOTH_MAX_ATTEMPTS {
            check_cancel(cancel)?;
            let cand = keepboth_leaf_candidate(leaf_name, attempt);
            match parent_safe.publish_owned_stage_to(&stage_file, parent_safe, OsStr::new(&cand)) {
                Ok(()) => {
                    published = true;
                    renamed = attempt > 0;
                    final_name = Some(cand);
                    break;
                }
                Err(err) if is_already_exists_io(&err) => continue,
                Err(err) => {
                    return Err(err).with_context(|| format!("还原文件原子发布失败：{cand}"));
                }
            }
        }
        let final_name = final_name.context("还原 KeepBoth 冲突编号已达上限，拒绝覆盖已有文件")?;
        let published_id = file_identity(&stage_file)?;
        Ok((final_name, published_id, written, renamed))
    })();

    if res.is_err() && !published {
        let _ = SafeDir::discard_owned_stage_file(&stage_file);
    }
    drop(stage_file);
    res
}

/// 还原落盘后从磁盘独立回读单个文件并核对 `FileIdentity` 与 `SHA-256`。
fn verify_restored_on_disk(
    restore_root: &SafeDir,
    rel_path: &Path,
    expected_id: &str,
    expected_size: u64,
    expected_sha256: &str,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut disk_file = restore_root.read_regular(rel_path)?;
    let actual_id = file_identity(&disk_file)?;
    if actual_id != expected_id {
        bail!(
            "还原后磁盘文件身份异常漂移（{}）：预期 {}，实际 {}",
            rel_path.display(),
            expected_id,
            actual_id
        );
    }
    let (disk_len, disk_sha) =
        hash_file_stream(&mut disk_file, false, Some(expected_size), cancel, |_| {})?;
    if disk_len != expected_size || !disk_sha.eq_ignore_ascii_case(expected_sha256) {
        bail!(
            "还原后落盘 SHA-256 核对失败（{}）：预期 {}，实际 {}",
            rel_path.display(),
            expected_sha256,
            disk_sha
        );
    }
    Ok(())
}

fn restore_zip(
    archive_path: &Path,
    dest_dir: &Path,
    mut file: std::fs::File,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<RestoreSummary> {
    // 1. 原始中央目录安全预审（零写入前拦截链接、重解析点与反斜杠 Zip Slip）
    let raw_cd = inspect_zip_central_directory_raw(&mut file)?;
    if raw_cd.has_backslash_entry {
        bail!("安全拦截：ZIP 包含非法反斜杠路径（疑似 Windows Zip Slip）");
    }
    if raw_cd.has_link_or_reparse_entry {
        bail!("安全拦截：ZIP 包含符号链接或重解析点条目，拒绝还原");
    }

    file.seek(SeekFrom::Start(0))?;
    let mut archive = zip::ZipArchive::new(file).context("打开 ZIP 归档失败")?;

    // 2. 读取包内 `.bftool-manifest.json`
    let manifest_bytes = {
        let mut mf = archive
            .by_name(IN_ARCHIVE_MANIFEST_NAME)
            .context("压缩包缺少 .bftool-manifest.json，拒绝盲还原")?;
        let mut out = Vec::new();
        (&mut mf)
            .take(MAX_MANIFEST_JSON_BYTES + 1)
            .read_to_end(&mut out)?;
        if out.len() as u64 > MAX_MANIFEST_JSON_BYTES {
            bail!(".bftool-manifest.json 超出体积安全上限");
        }
        out
    };
    let manifest: InArchiveManifest =
        serde_json::from_slice(&manifest_bytes).context("解析包内 .bftool-manifest.json 失败")?;
    if manifest.schema != MANIFEST_SCHEMA || manifest.version != 2 {
        bail!("不支持的包内清单版本");
    }

    let manifest_map: HashMap<&str, &crate::archive_backup::types::ManifestFileEntry> = manifest
        .files
        .iter()
        .map(|e| (e.archive_path.as_str(), e))
        .collect();

    // 3. 零写入前预审全部条目的路径安全性与条目身份（防部分写入后才发现恶意条目）
    let mut seen_user_entries = HashSet::with_capacity(manifest.files.len());
    for i in 0..archive.len() {
        check_cancel(cancel)?;
        let zf = archive.by_index(i)?;
        if zip_entry_is_link_or_special(&zf) {
            bail!("安全拦截：ZIP 包含非法符号链接或特殊条目：{:?}", zf.name());
        }
        let name = zf
            .name()
            .context("ZIP 条目包含非法非 UTF-8 编码文件名")?
            .into_owned();
        if name == IN_ARCHIVE_MANIFEST_NAME {
            continue;
        }
        if zf.is_dir() {
            validate_archive_entry_path(&name, true)?;
            continue;
        }
        validate_archive_entry_path(&name, false)?;
        if !manifest_map.contains_key(name.as_str()) {
            bail!("安全拦截：ZIP 包含清单未登记的未知条目：{name}");
        }
        if !seen_user_entries.insert(name.clone()) {
            bail!("安全拦截：ZIP 包含重复条目：{name}");
        }
    }
    if seen_user_entries.len() != manifest.files.len() {
        bail!("安全拦截：ZIP 实际文件条目数与清单不符，拒绝还原");
    }

    // 4. 打开锚定目标还原目录（拦截目标或其祖先为 Junction / Symlink）并校验可用磁盘空间上限
    let restore_root = SafeDir::open(dest_dir, true)
        .with_context(|| format!("安全打开还原目标目录失败：{}", dest_dir.display()))?;
    if let Ok(dest_vol) = crate::volume::resolve_volume_from_safedir(&restore_root) {
        if dest_vol.total_bytes > 0 && manifest.total_raw_bytes > dest_vol.free_bytes {
            bail!(
                "安全拦截：还原清单声明总大小（{} 字节）超过目标盘 [{}] 可用空间（{} 字节）",
                manifest.total_raw_bytes,
                dest_vol.display_drive,
                dest_vol.free_bytes
            );
        }
    }

    let mut read_buf = vec![0u8; SOURCE_READ_BUF_BYTES];
    let mut files_restored = 0u64;
    let mut bytes_restored = 0u64;
    let mut keepboth_renamed = 0u64;
    let mut sha256_verified = 0u64;

    for i in 0..archive.len() {
        check_cancel(cancel)?;
        let mut zf = archive.by_index(i)?;
        let raw_name = zf
            .name()
            .context("ZIP 条目包含非法非 UTF-8 编码文件名")?
            .into_owned();
        if raw_name == IN_ARCHIVE_MANIFEST_NAME || zf.is_dir() {
            continue;
        }
        let rel_path = validate_archive_entry_path(&raw_name, false)?;
        let expected = manifest_map
            .get(raw_name.as_str())
            .context("内部错误：缺少清单项")?;

        let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
        let leaf_name = rel_path
            .file_name()
            .and_then(|n| n.to_str())
            .context("条目缺少合法文件名")?;

        // 直接复用已持有的 restore_root（不按路径重开根，消除 TOCTOU 窗口）
        let owned_sub;
        let parent_safe: &SafeDir = if parent_rel.as_os_str().is_empty() {
            &restore_root
        } else {
            owned_sub = restore_root.ensure_dir(parent_rel)?;
            &owned_sub
        };

        let (published_leaf, published_id, written, renamed) = extract_stream_to_safedir(
            parent_safe,
            leaf_name,
            &mut zf,
            expected.size,
            &expected.sha256,
            &mut read_buf,
            cancel,
        )?;

        let published_rel = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(&published_leaf)
        } else {
            parent_rel.join(&published_leaf)
        };
        // 还原后逐文件从磁盘独立回读复验 SHA-256
        verify_restored_on_disk(
            &restore_root,
            &published_rel,
            &published_id,
            expected.size,
            &expected.sha256,
            cancel,
        )?;

        files_restored += 1;
        bytes_restored = bytes_restored.saturating_add(written);
        if renamed {
            keepboth_renamed += 1;
        }
        sha256_verified += 1;

        if files_restored.is_multiple_of(16) || files_restored == manifest.total_files {
            reporter.on_archive_progress(&ArchiveProgressSnapshot {
                phase: ArchivePhase::Restoring,
                current_file: raw_name,
                files_done: files_restored,
                files_total: manifest.total_files,
                source_bytes_read: bytes_restored,
                source_bytes_total: manifest.total_raw_bytes,
                archive_bytes_written: bytes_restored,
            });
        }
    }

    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::Completed,
        current_file: format!("还原并逐文件核对完成（{files_restored} 个文件）"),
        files_done: files_restored,
        files_total: files_restored,
        source_bytes_read: bytes_restored,
        source_bytes_total: bytes_restored,
        archive_bytes_written: bytes_restored,
    });

    Ok(RestoreSummary {
        archive_path: archive_path.to_path_buf(),
        destination_dir: dest_dir.to_path_buf(),
        files_restored,
        bytes_restored,
        keepboth_renamed,
        sha256_verified,
    })
}

fn restore_tar_zst(
    archive_path: &Path,
    dest_dir: &Path,
    mut file: std::fs::File,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<RestoreSummary> {
    // Pass 1：零写入前预扫 TAR.ZST 流，校验全部条目路径安全、拦截链接/特殊条目并取出 `.bftool-manifest.json`
    file.seek(SeekFrom::Start(0))?;
    let manifest = {
        let decoder =
            zstd::stream::read::Decoder::new(&mut file).context("初始化 Zstandard 解码器失败")?;
        let mut tar = tar::Archive::new(decoder);
        let mut manifest_bytes: Option<Vec<u8>> = None;
        let mut pre_entries = HashSet::new();
        for entry_res in tar.entries()? {
            check_cancel(cancel)?;
            let mut entry = entry_res?;
            let etype = entry.header().entry_type();
            let raw_path = entry.path()?.to_string_lossy().into_owned();
            if etype.is_dir() {
                validate_archive_entry_path(&raw_path, true)?;
                continue;
            }
            if !etype.is_file() {
                bail!("安全拦截：TAR.ZST 包含非法符号链接/硬链接/特殊条目：{raw_path} ({etype:?})");
            }
            if raw_path == IN_ARCHIVE_MANIFEST_NAME {
                let mut out = Vec::new();
                (&mut entry)
                    .take(MAX_MANIFEST_JSON_BYTES + 1)
                    .read_to_end(&mut out)?;
                if out.len() as u64 > MAX_MANIFEST_JSON_BYTES {
                    bail!(".bftool-manifest.json 体积超限");
                }
                manifest_bytes = Some(out);
                continue;
            }
            validate_archive_entry_path(&raw_path, false)?;
            if !pre_entries.insert(raw_path.clone()) {
                bail!("安全拦截：TAR.ZST 包含重复条目：{raw_path}");
            }
        }
        let mut dec = tar.into_inner();
        let mut drain = [0u8; 4096];
        while dec.read(&mut drain)? > 0 {
            check_cancel(cancel)?;
        }
        let bytes = manifest_bytes.context("TAR.ZST 缺少 .bftool-manifest.json，拒绝盲还原")?;
        let m: InArchiveManifest = serde_json::from_slice(&bytes)?;
        if m.schema != MANIFEST_SCHEMA || m.version != 2 {
            bail!("不支持的包内清单版本");
        }
        if pre_entries.len() != m.files.len()
            || !m
                .files
                .iter()
                .all(|f| pre_entries.contains(&f.archive_path))
        {
            bail!("安全拦截：TAR.ZST 条目集合与 .bftool-manifest.json 不一致");
        }
        m
    };

    // Pass 2：锚定 SafeDir 执行安全解压 + 磁盘空间上限检查 + KeepBoth 原子发布 + 落盘逐文件 SHA-256 复验
    let restore_root = SafeDir::open(dest_dir, true)
        .with_context(|| format!("安全打开还原目标目录失败：{}", dest_dir.display()))?;
    if let Ok(dest_vol) = crate::volume::resolve_volume_from_safedir(&restore_root) {
        if dest_vol.total_bytes > 0 && manifest.total_raw_bytes > dest_vol.free_bytes {
            bail!(
                "安全拦截：还原清单声明总大小（{} 字节）超过目标盘 [{}] 可用空间（{} 字节）",
                manifest.total_raw_bytes,
                dest_vol.display_drive,
                dest_vol.free_bytes
            );
        }
    }
    let manifest_map: HashMap<&str, &crate::archive_backup::types::ManifestFileEntry> = manifest
        .files
        .iter()
        .map(|e| (e.archive_path.as_str(), e))
        .collect();

    file.seek(SeekFrom::Start(0))?;
    let decoder = zstd::stream::read::Decoder::new(&mut file)?;
    let mut tar = tar::Archive::new(decoder);

    let mut read_buf = vec![0u8; SOURCE_READ_BUF_BYTES];
    let mut files_restored = 0u64;
    let mut bytes_restored = 0u64;
    let mut keepboth_renamed = 0u64;
    let mut sha256_verified = 0u64;

    for entry_res in tar.entries()? {
        check_cancel(cancel)?;
        let mut entry = entry_res?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let raw_path = entry.path()?.to_string_lossy().into_owned();
        if raw_path == IN_ARCHIVE_MANIFEST_NAME {
            continue;
        }
        let rel_path = validate_archive_entry_path(&raw_path, false)?;
        let expected = manifest_map
            .get(raw_path.as_str())
            .context("TAR.ZST 包含清单未登记的条目")?;

        let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
        let leaf_name = rel_path
            .file_name()
            .and_then(|n| n.to_str())
            .context("条目缺少文件名")?;
        let owned_sub;
        let parent_safe: &SafeDir = if parent_rel.as_os_str().is_empty() {
            &restore_root
        } else {
            owned_sub = restore_root.ensure_dir(parent_rel)?;
            &owned_sub
        };

        let (published_leaf, published_id, written, renamed) = extract_stream_to_safedir(
            parent_safe,
            leaf_name,
            &mut entry,
            expected.size,
            &expected.sha256,
            &mut read_buf,
            cancel,
        )?;

        let published_rel = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(&published_leaf)
        } else {
            parent_rel.join(&published_leaf)
        };
        verify_restored_on_disk(
            &restore_root,
            &published_rel,
            &published_id,
            expected.size,
            &expected.sha256,
            cancel,
        )?;

        files_restored += 1;
        bytes_restored = bytes_restored.saturating_add(written);
        if renamed {
            keepboth_renamed += 1;
        }
        sha256_verified += 1;

        if files_restored.is_multiple_of(16) || files_restored == manifest.total_files {
            reporter.on_archive_progress(&ArchiveProgressSnapshot {
                phase: ArchivePhase::Restoring,
                current_file: raw_path,
                files_done: files_restored,
                files_total: manifest.total_files,
                source_bytes_read: bytes_restored,
                source_bytes_total: manifest.total_raw_bytes,
                archive_bytes_written: bytes_restored,
            });
        }
    }

    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::Completed,
        current_file: format!("还原并逐文件核对完成（{files_restored} 个文件）"),
        files_done: files_restored,
        files_total: files_restored,
        source_bytes_read: bytes_restored,
        source_bytes_total: bytes_restored,
        archive_bytes_written: bytes_restored,
    });

    Ok(RestoreSummary {
        archive_path: archive_path.to_path_buf(),
        destination_dir: dest_dir.to_path_buf(),
        files_restored,
        bytes_restored,
        keepboth_renamed,
        sha256_verified,
    })
}

/// 纯 Rust 安全解压还原 `.zip` / `.tar.zst` 到指定目录。
pub fn restore_archive(
    req: &RestoreRequest,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<RestoreSummary> {
    check_cancel(cancel)?;
    let file_name = req
        .archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .context("归档文件路径缺少有效 UTF-8 文件名")?;
    let format = ArchiveFormat::detect_from_name(file_name)
        .with_context(|| format!("不支持的归档格式：{file_name}"))?;
    let parent = req.archive_path.parent().context("归档路径缺少父目录")?;
    let safe_parent = SafeDir::open(parent, false)?;
    let file = safe_parent.read_regular(Path::new(file_name))?;

    match format {
        ArchiveFormat::Zip => restore_zip(
            &req.archive_path,
            &req.destination_dir,
            file,
            cancel,
            reporter,
        ),
        ArchiveFormat::TarZst => restore_tar_zst(
            &req.archive_path,
            &req.destination_dir,
            file,
            cancel,
            reporter,
        ),
    }
}
