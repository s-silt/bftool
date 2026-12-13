//! 纯 Rust 顺序流式 ZIP 打包器（UTF-8 Bit 11 + Zip64 + Smart Store Bypass + 原始中央目录验包）。
//!
//! 关键不变量：
//! - 始终通过 `ZipWriter::new_stream` 顺序写入（零回跳寻道），确保机械盘顺序写入性能，
//!   且写入期外层 `SHA-256` 与落盘独立回读 `SHA-256` 严格逐字节相等；
//! - 超过 `4 GiB - 64 MiB` 的条目显式设置 `large_file(true)` 并叠加 `set_auto_large_file()`，
//!   超过 65,535 条目自动写出标准 Zip64 EOCD + Locator；
//! - 单个 `1 MiB` 读取缓冲在全部条目间复用，严格维持 O(1) 载荷内存占用；
//! - 所有源文件流式写完后，自动将完整 `.bftool-manifest.json` 写入包根目录末尾条目。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::archive_backup::path_safety::{
    raw_zip_attr_is_link_or_reparse, validate_archive_entry_path,
};
use crate::archive_backup::plan::format_mtime_utc;
use crate::archive_backup::stream_io::{
    check_cancel, OuterHashCancelWriter, SOURCE_READ_BUF_BYTES,
};
use crate::archive_backup::types::{
    ArchiveJobPlan, CompressionPreset, InArchiveManifest, ManifestFileEntry, ZipCodec,
};
use crate::archive_backup::{IN_ARCHIVE_MANIFEST_NAME, MANIFEST_SCHEMA};
use crate::engine::destination::{file_identity, SafeDir};
use crate::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};

/// 超过 4 GiB 减去 64 MiB 压缩膨胀余量时显式启用 64 位 Zip64 Local/Data Descriptor。
pub const ZIP64_LARGE_FILE_THRESHOLD: u64 = (u32::MAX as u64) - 64 * 1024 * 1024;

/// 打包输出回执。
#[derive(Debug, Clone)]
pub struct PackResult {
    pub archive_bytes: u64,
    pub outer_sha256: String,
    pub manifest: InArchiveManifest,
    pub manifest_json_bytes: Vec<u8>,
    pub manifest_sha256: String,
}

fn rfc3339_to_zip_datetime(rfc3339: &str) -> zip::DateTime {
    // ZIP 旧式 MS-DOS 时间头不含时区偏移，Bandizip / Windows 资源管理器均按本地墙钟时间解释，
    // 故此处按本地时区写入 DOS 字段；包内 `.bftool-manifest.json` 仍保留标准 RFC3339 UTC 时间。
    if let Ok(dt) = DateTime::parse_from_rfc3339(rfc3339) {
        let local = dt.with_timezone(&Local);
        let year = local.year().clamp(1980, 2107) as u16;
        if let Ok(zdt) = zip::DateTime::from_date_and_time(
            year,
            local.month() as u8,
            local.day() as u8,
            local.hour() as u8,
            local.minute() as u8,
            local.second() as u8,
        ) {
            return zdt;
        }
    }
    zip::DateTime::default()
}

fn resolve_entry_zip_options(
    level: CompressionPreset,
    codec: ZipCodec,
    smart_store_bypassed: bool,
    planned_size: u64,
    mtime_utc: &str,
) -> (SimpleFileOptions, &'static str) {
    let (method, comp_level, label) =
        if smart_store_bypassed || level == CompressionPreset::Store || codec == ZipCodec::Store {
            (CompressionMethod::Stored, None, "store")
        } else {
            match codec {
                ZipCodec::Deflate => (
                    CompressionMethod::Deflated,
                    Some(level.deflate_level()),
                    "deflate",
                ),
                ZipCodec::Zstd => (
                    CompressionMethod::Zstd,
                    Some(i64::from(level.zstd_level())),
                    "zstd",
                ),
                ZipCodec::Store => (CompressionMethod::Stored, None, "store"),
            }
        };

    let mut opts = SimpleFileOptions::default()
        .compression_method(method)
        .last_modified_time(rfc3339_to_zip_datetime(mtime_utc))
        .large_file(planned_size >= ZIP64_LARGE_FILE_THRESHOLD);
    if let Some(lvl) = comp_level {
        opts = opts.compression_level(Some(lvl));
    }
    (opts, label)
}

/// 将计划中的全部真实源文件单遍流式打包进已持有的目标盘 `.part` 句柄。
pub fn pack_zip_job(
    plan: &ArchiveJobPlan,
    stage_file: &mut File,
    cancel: &Arc<AtomicBool>,
    reporter: &dyn Reporter,
) -> Result<PackResult> {
    check_cancel(cancel)?;
    let bytes_written = Arc::new(AtomicU64::new(0));
    let outer_writer = OuterHashCancelWriter::new(
        &mut *stage_file,
        Arc::clone(&bytes_written),
        Arc::clone(cancel),
    );
    let mut zip = ZipWriter::new_stream(outer_writer).set_auto_large_file();

    let mut read_buf = vec![0u8; SOURCE_READ_BUF_BYTES];
    let mut manifest_files = Vec::with_capacity(plan.entries.len());
    let mut source_bytes_read: u64 = 0;

    // 缓存已打开的源根目录 SafeDir，避免 10,000 小文件反复重开同一根目录句柄
    let mut open_anchors: std::collections::HashMap<std::path::PathBuf, SafeDir> =
        std::collections::HashMap::new();

    for (idx, entry) in plan.entries.iter().enumerate() {
        check_cancel(cancel)?;
        let anchor_safe = match open_anchors.entry(entry.source_anchor_dir.clone()) {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(SafeDir::open(&entry.source_anchor_dir, false)?)
            }
        };

        let mut src_file = anchor_safe.read_source_shared(&entry.source_relative_path)?;
        let pre_id = file_identity(&src_file)?;
        if pre_id != entry.file_identity {
            anyhow::bail!(
                "源文件对象身份在打包前发生变化（{}），中止以防打包错误对象",
                entry.archive_path
            );
        }
        let pre_meta = src_file.metadata()?;
        if pre_meta.len() != entry.size {
            anyhow::bail!(
                "源文件大小在打包前发生变化（{}：计划 {} 字节，当前 {} 字节）",
                entry.archive_path,
                entry.size,
                pre_meta.len()
            );
        }

        let (file_opts, method_label) = resolve_entry_zip_options(
            plan.level,
            plan.zip_codec,
            entry.smart_store_bypassed,
            entry.size,
            &entry.mtime_utc,
        );
        zip.start_file(&entry.archive_path, file_opts)
            .with_context(|| format!("ZIP 写入条目头失败：{}", entry.archive_path))?;

        let mut entry_hasher = Sha256::new();
        let mut entry_read: u64 = 0;
        loop {
            check_cancel(cancel)?;
            let n = src_file.read(&mut read_buf)?;
            if n == 0 {
                break;
            }
            check_cancel(cancel)?;
            entry_hasher.update(&read_buf[..n]);
            zip.write_all(&read_buf[..n])
                .with_context(|| format!("ZIP 流式写入条目失败：{}", entry.archive_path))?;
            entry_read = entry_read.saturating_add(n as u64);
            source_bytes_read = source_bytes_read.saturating_add(n as u64);
        }

        // 读完后复验大小、修改时间与对象身份，防并发修改导致撕裂快照
        let post_meta = src_file.metadata()?;
        let post_id = file_identity(&src_file)?;
        let post_mtime = format_mtime_utc(post_meta.modified().unwrap_or(std::time::UNIX_EPOCH));
        if entry_read != entry.size
            || post_meta.len() != entry.size
            || post_id != entry.file_identity
        {
            anyhow::bail!(
                "源文件在读取期间被修改（{}），已中止打包并保留源",
                entry.archive_path
            );
        }
        if post_mtime != entry.mtime_utc {
            anyhow::bail!(
                "源文件修改时间在读取期间发生漂移（{}），已中止打包以防撕裂快照",
                entry.archive_path
            );
        }

        let entry_sha256 = format!("{:X}", entry_hasher.finalize());
        manifest_files.push(ManifestFileEntry {
            archive_path: entry.archive_path.clone(),
            source_index: entry.source_index,
            source_relative_path: entry
                .source_relative_path
                .to_string_lossy()
                .replace('\\', "/"),
            size: entry.size,
            mtime_utc: entry.mtime_utc.clone(),
            sha256: entry_sha256,
            compression_method: method_label.to_string(),
            smart_store_bypassed: entry.smart_store_bypassed,
        });

        if idx.is_multiple_of(32) || idx + 1 == plan.entries.len() {
            reporter.on_archive_progress(&ArchiveProgressSnapshot {
                phase: ArchivePhase::Packing,
                current_file: entry.archive_path.clone(),
                files_done: (idx + 1) as u64,
                files_total: plan.total_files,
                source_bytes_read,
                source_bytes_total: plan.total_raw_bytes,
                archive_bytes_written: bytes_written.load(Ordering::Relaxed),
            });
        }
    }

    // 汇总并写出包内自包含只读清单 `.bftool-manifest.json` 作为根目录最后一个条目
    check_cancel(cancel)?;
    let manifest = InArchiveManifest {
        schema: MANIFEST_SCHEMA.to_string(),
        version: 2,
        job_id: plan.job_id.clone(),
        created_at_utc: Utc::now().to_rfc3339(),
        format: plan.format,
        compression_preset: plan.level,
        zip_codec: plan.zip_codec,
        smart_store_bypass: plan.smart_store_bypass,
        layout: plan.layout,
        source_volumes: plan
            .source_volumes
            .iter()
            .map(|v| v.display_drive.clone())
            .collect(),
        target_volume: plan.target_volume.display_drive.clone(),
        total_files: manifest_files.len() as u64,
        total_raw_bytes: plan.total_raw_bytes,
        files: manifest_files,
    };
    let manifest_json_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_sha256 = format!("{:X}", Sha256::digest(&manifest_json_bytes));

    let manifest_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(6));
    zip.start_file(IN_ARCHIVE_MANIFEST_NAME, manifest_opts)
        .context("ZIP 写入 .bftool-manifest.json 头失败")?;
    zip.write_all(&manifest_json_bytes)
        .context("ZIP 写入 .bftool-manifest.json 内容失败")?;

    let stream_writer = zip.finish().context("ZIP 封装中央目录失败")?;
    let outer = stream_writer.into_inner();
    let (_file_ref, archive_bytes, outer_sha256) = outer.finish()?;
    stage_file.sync_all().context("刷盘 .part 压缩包失败")?;

    Ok(PackResult {
        archive_bytes,
        outer_sha256,
        manifest,
        manifest_json_bytes,
        manifest_sha256,
    })
}

/// 面向合成流（如 >65,535 条目 Zip64 边界测试）的纯 Rust 流式 ZIP 打包入口。
/// 复用了完全相同的 `ZipWriter::new_stream` + `.set_auto_large_file()` + `OuterHashCancelWriter` +
/// `.bftool-manifest.json` 尾部写入管线。
pub struct SyntheticStreamEntry {
    pub archive_path: String,
    pub bytes: Vec<u8>,
    pub force_large_file_flag: bool,
}

pub fn pack_zip_synthetic_stream<I>(
    job_id: &str,
    entries: I,
    codec: ZipCodec,
    level: CompressionPreset,
    stage_file: &mut File,
    cancel: &Arc<AtomicBool>,
) -> Result<PackResult>
where
    I: IntoIterator<Item = SyntheticStreamEntry>,
{
    check_cancel(cancel)?;
    let bytes_written = Arc::new(AtomicU64::new(0));
    let outer_writer = OuterHashCancelWriter::new(
        &mut *stage_file,
        Arc::clone(&bytes_written),
        Arc::clone(cancel),
    );
    let mut zip = ZipWriter::new_stream(outer_writer).set_auto_large_file();

    let mut manifest_files = Vec::new();
    let mut total_raw_bytes: u64 = 0;
    let now_utc = Utc::now().to_rfc3339();

    for entry in entries {
        check_cancel(cancel)?;
        validate_archive_entry_path(&entry.archive_path, false)?;
        let size = entry.bytes.len() as u64;
        let (mut opts, method_label) = resolve_entry_zip_options(
            level,
            codec,
            false,
            if entry.force_large_file_flag {
                ZIP64_LARGE_FILE_THRESHOLD
            } else {
                size
            },
            &now_utc,
        );
        if entry.force_large_file_flag {
            opts = opts.large_file(true);
        }
        zip.start_file(&entry.archive_path, opts)?;
        zip.write_all(&entry.bytes)?;
        let sha256 = format!("{:X}", Sha256::digest(&entry.bytes));
        total_raw_bytes = total_raw_bytes.saturating_add(size);
        manifest_files.push(ManifestFileEntry {
            archive_path: entry.archive_path.clone(),
            source_index: 0,
            source_relative_path: entry.archive_path,
            size,
            mtime_utc: now_utc.clone(),
            sha256,
            compression_method: method_label.to_string(),
            smart_store_bypassed: false,
        });
    }

    let manifest = InArchiveManifest {
        schema: MANIFEST_SCHEMA.to_string(),
        version: 2,
        job_id: job_id.to_string(),
        created_at_utc: now_utc,
        format: crate::archive_backup::types::ArchiveFormat::Zip,
        compression_preset: level,
        zip_codec: codec,
        smart_store_bypass: false,
        layout: crate::archive_backup::types::PackageLayout::MergedSingleArchive,
        source_volumes: vec!["SYNTH-SRC:".into()],
        target_volume: "SYNTH-DST:".into(),
        total_files: manifest_files.len() as u64,
        total_raw_bytes,
        files: manifest_files,
    };
    let manifest_json_bytes = serde_json::to_vec_pretty(&manifest)?;
    let manifest_sha256 = format!("{:X}", Sha256::digest(&manifest_json_bytes));
    let manifest_opts =
        SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file(IN_ARCHIVE_MANIFEST_NAME, manifest_opts)?;
    zip.write_all(&manifest_json_bytes)?;

    let stream_writer = zip.finish()?;
    let outer = stream_writer.into_inner();
    let (_f, archive_bytes, outer_sha256) = outer.finish()?;
    stage_file.sync_all()?;

    Ok(PackResult {
        archive_bytes,
        outer_sha256,
        manifest,
        manifest_json_bytes,
        manifest_sha256,
    })
}

/// 原始 ZIP 中央目录二进制结构审计结果（用于验证 UTF-8 Bit 11、Zip64 EOCD 与原始重解析属性）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawZipCentralDirAudit {
    pub has_zip64_eocd: bool,
    pub total_entries: u64,
    pub non_ascii_entries: u64,
    pub utf8_flagged_non_ascii: u64,
    pub entries_with_zip64_extra: u64,
    pub has_link_or_reparse_entry: bool,
    pub has_backslash_entry: bool,
}

/// 直接解析原始 ZIP EOCD / Zip64 EOCD 与所有中央目录头（`0x02014b50`），
/// 验证 UTF-8 标志位（Bit 11 = `0x0800`）、Zip64 记录及平台外部属性。
pub fn inspect_zip_central_directory_raw(file: &mut File) -> Result<RawZipCentralDirAudit> {
    let file_len = file.seek(SeekFrom::End(0))?;
    if file_len < 22 {
        bail!("文件过小，不是合法 ZIP（{file_len} 字节）");
    }
    let tail_len = file_len.min(65_557 + 128) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    // 从末尾向前查找 EOCD 签名 `PK\x05\x06` (`0x06054b50`)
    let mut eocd_rel: Option<usize> = None;
    for pos in (0..=tail.len() - 22).rev() {
        if &tail[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([tail[pos + 20], tail[pos + 21]]) as usize;
            if pos + 22 + comment_len == tail.len() {
                eocd_rel = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_rel.context("未找到合法的 ZIP End of Central Directory 记录")?;
    let eocd_entries = u16::from_le_bytes([tail[eocd_pos + 10], tail[eocd_pos + 11]]) as u64;
    let eocd_cd_size = u32::from_le_bytes(tail[eocd_pos + 12..eocd_pos + 16].try_into()?) as u64;
    let eocd_cd_offset = u32::from_le_bytes(tail[eocd_pos + 16..eocd_pos + 20].try_into()?) as u64;

    let mut has_zip64_eocd = false;
    let mut total_entries = eocd_entries;
    let mut cd_offset = eocd_cd_offset;
    let mut cd_size = eocd_cd_size;

    // 检查紧邻 EOCD 之前的 20 字节 Zip64 EOCD Locator (`PK\x06\x07`)
    if eocd_pos >= 20 && &tail[eocd_pos - 20..eocd_pos - 16] == b"PK\x06\x07" {
        let loc = &tail[eocd_pos - 20..eocd_pos];
        let zip64_eocd_offset = u64::from_le_bytes(loc[8..16].try_into()?);
        file.seek(SeekFrom::Start(zip64_eocd_offset))?;
        let mut z64 = [0u8; 56];
        file.read_exact(&mut z64)?;
        if &z64[0..4] != b"PK\x06\x06" {
            bail!("Zip64 EOCD Locator 指向无效签名");
        }
        has_zip64_eocd = true;
        total_entries = u64::from_le_bytes(z64[32..40].try_into()?);
        cd_size = u64::from_le_bytes(z64[40..48].try_into()?);
        cd_offset = u64::from_le_bytes(z64[48..56].try_into()?);
    }

    if cd_offset.saturating_add(cd_size) > file_len {
        bail!("ZIP 中央目录偏移或长度越界");
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut reader = std::io::BufReader::with_capacity(256 * 1024, file);
    let mut non_ascii_entries = 0u64;
    let mut utf8_flagged_non_ascii = 0u64;
    let mut entries_with_zip64_extra = 0u64;
    let mut has_link_or_reparse_entry = false;
    let mut has_backslash_entry = false;

    for i in 0..total_entries {
        let mut hdr = [0u8; 46];
        reader
            .read_exact(&mut hdr)
            .with_context(|| format!("读取 ZIP 中央目录第 {i} 项失败"))?;
        if &hdr[0..4] != b"PK\x01\x02" {
            bail!("ZIP 中央目录第 {i} 项签名无效");
        }
        let version_made_by = u16::from_le_bytes([hdr[4], hdr[5]]);
        let flags = u16::from_le_bytes([hdr[8], hdr[9]]);
        let name_len = u16::from_le_bytes([hdr[28], hdr[29]]) as usize;
        let extra_len = u16::from_le_bytes([hdr[30], hdr[31]]) as usize;
        let comment_len = u16::from_le_bytes([hdr[32], hdr[33]]) as usize;
        let external_attrs = u32::from_le_bytes(hdr[38..42].try_into()?);

        if raw_zip_attr_is_link_or_reparse(version_made_by, external_attrs) {
            has_link_or_reparse_entry = true;
        }

        let mut name_buf = vec![0u8; name_len];
        reader.read_exact(&mut name_buf)?;
        if name_buf.contains(&b'\\') {
            has_backslash_entry = true;
        }
        if !name_buf.is_ascii() {
            non_ascii_entries += 1;
            if (flags & 0x0800) != 0 {
                utf8_flagged_non_ascii += 1;
            }
        }

        if extra_len > 0 {
            let mut extra = vec![0u8; extra_len];
            reader.read_exact(&mut extra)?;
            let mut cursor = 0usize;
            while cursor + 4 <= extra.len() {
                let header_id = u16::from_le_bytes([extra[cursor], extra[cursor + 1]]);
                let data_size = u16::from_le_bytes([extra[cursor + 2], extra[cursor + 3]]) as usize;
                if header_id == 0x0001 {
                    entries_with_zip64_extra += 1;
                    break;
                }
                cursor = cursor.saturating_add(4 + data_size);
            }
        }
        if comment_len > 0 {
            let mut skip = vec![0u8; comment_len];
            reader.read_exact(&mut skip)?;
        }
    }

    Ok(RawZipCentralDirAudit {
        has_zip64_eocd,
        total_entries,
        non_ascii_entries,
        utf8_flagged_non_ascii,
        entries_with_zip64_extra,
        has_link_or_reparse_entry,
        has_backslash_entry,
    })
}

/// 将单遍读取并写入的本地文件路径规范化检查（辅助检查 `.zip` 扩展名）。
pub fn is_zip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
}
