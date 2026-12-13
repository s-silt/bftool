//! 多线程 Zstandard + POSIX PAX UTF-8 TAR 流式打包器（`.tar.zst`）。
//!
//! 关键特性：
//! - 静态链接 `zstd`（开启 `zstdmt` 多线程与 `include_checksum(true)` 帧 XXH64 内容校验和，
//!   零 `zstd.dll` 外部依赖）；
//! - 对含非 ASCII 中文、长路径（>95 字节）或大文件（≥8 GiB）显式写入标准 POSIX PAX 扩展头，
//!   在 Bandizip 与纯 Rust 引擎间 100% 无损往返；
//! - 单遍流式双哈希 + 固定 1 MiB 复用缓冲（O(1) 载荷内存）；
//! - 末尾写入包内自包含 `.bftool-manifest.json`。

use std::fs::File;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

use crate::archive_backup::pack_zip::PackResult;
use crate::archive_backup::plan::format_mtime_utc;
use crate::archive_backup::stream_io::{
    check_cancel, OuterHashCancelWriter, SOURCE_READ_BUF_BYTES,
};
use crate::archive_backup::types::{ArchiveJobPlan, InArchiveManifest, ManifestFileEntry};
use crate::archive_backup::{IN_ARCHIVE_MANIFEST_NAME, MANIFEST_SCHEMA};
use crate::engine::destination::{file_identity, SafeDir};
use crate::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};

const TAR_OCTAL_SIZE_LIMIT: u64 = 0o77_777_777_777; // ~8 GiB

fn rfc3339_to_unix_secs(rfc3339: &str) -> u64 {
    DateTime::parse_from_rfc3339(rfc3339)
        .map(|dt| dt.timestamp().max(0) as u64)
        .unwrap_or(0)
}

/// 包装源 `File` 以在 `tar::Builder` 消费期间单遍同步计算原始 `SHA-256`、检查取消并复用外部缓冲。
struct HashingCancelSourceReader<'a> {
    file: &'a mut File,
    hasher: Sha256,
    bytes_read: u64,
    expected_size: u64,
    cancel: &'a AtomicBool,
}

impl<'a> HashingCancelSourceReader<'a> {
    fn new(file: &'a mut File, expected_size: u64, cancel: &'a AtomicBool) -> Self {
        Self {
            file,
            hasher: Sha256::new(),
            bytes_read: 0,
            expected_size,
            cancel,
        }
    }

    fn finish(self) -> (u64, String) {
        (self.bytes_read, format!("{:X}", self.hasher.finalize()))
    }
}

impl Read for HashingCancelSourceReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Acquire) {
            // 严禁返回 ErrorKind::Interrupted（io::copy 会无限重试导致挂死）。
            return Err(io::Error::other(
                crate::archive_backup::stream_io::CancelledError,
            ));
        }
        let remaining = self.expected_size.saturating_sub(self.bytes_read);
        if remaining == 0 {
            return Ok(0);
        }
        let cap = (buf.len() as u64).min(remaining) as usize;
        let n = self.file.read(&mut buf[..cap])?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.bytes_read = self.bytes_read.saturating_add(n as u64);
        }
        Ok(n)
    }
}

/// 向 `tar::Builder` 写入条目：若路径非 ASCII、超长或大文件，自动附加标准 POSIX PAX UTF-8 扩展头。
fn append_pax_aware_entry<W: io::Write, R: Read>(
    builder: &mut tar::Builder<W>,
    archive_path: &str,
    size: u64,
    mtime_secs: u64,
    reader: R,
) -> Result<()> {
    let needs_pax_path = !archive_path.is_ascii() || archive_path.len() > 95;
    let needs_pax_size = size > TAR_OCTAL_SIZE_LIMIT;

    if needs_pax_path || needs_pax_size {
        let size_str = size.to_string();
        let mut pax_items: Vec<(&str, &[u8])> = Vec::new();
        if needs_pax_path {
            pax_items.push(("path", archive_path.as_bytes()));
        }
        if needs_pax_size {
            pax_items.push(("size", size_str.as_bytes()));
        }
        builder
            .append_pax_extensions(pax_items)
            .with_context(|| format!("写入 TAR PAX 扩展头失败：{archive_path}"))?;
    }

    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_mtime(mtime_secs);
    header.set_size(if needs_pax_size { 0 } else { size });
    header.set_uid(0);
    header.set_gid(0);

    // USTAR 兼容名：当路径已写入 PAX 时使用简短 ASCII 占位名，避免旧解析器被非 ASCII 字节截断报错
    let ustar_name = if needs_pax_path {
        format!("pax_entry_{:08x}", crc32fast::hash(archive_path.as_bytes()))
    } else {
        archive_path.to_string()
    };
    header
        .set_path(&ustar_name)
        .with_context(|| format!("设置 TAR USTAR 头路径失败：{archive_path}"))?;
    header.set_cksum();

    builder
        .append(&header, reader)
        .with_context(|| format!("流式写入 TAR 条目失败：{archive_path}"))?;
    Ok(())
}

/// 推算 Zstandard 多线程并发数（0 = 自动按逻辑核数，默认上限 8 线程以控内存）。
pub fn resolve_zstd_threads(configured: u32) -> u32 {
    if configured > 0 {
        return configured.min(64);
    }
    let avail = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(2);
    avail.clamp(1, 8)
}

/// 将计划中的全部真实源文件单遍流式打包进已持有的目标盘 `.part` 句柄（`.tar.zst`）。
pub fn pack_tar_zst_job(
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

    let zstd_level = plan.level.zstd_level();
    let mut encoder = zstd::stream::write::Encoder::new(outer_writer, zstd_level)
        .context("初始化 Zstandard 编码器失败")?;
    encoder
        .include_checksum(true)
        .context("开启 Zstandard XXH64 帧校验和失败")?;
    let threads = resolve_zstd_threads(plan.zstd_threads);
    if threads > 1 {
        let _ = encoder.multithread(threads);
    }

    let mut tar_builder = tar::Builder::new(encoder);
    let mut manifest_files = Vec::with_capacity(plan.entries.len());
    let mut source_bytes_read: u64 = 0;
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
            bail!(
                "源文件对象身份在打包前发生变化（{}），中止以防打包错误对象",
                entry.archive_path
            );
        }
        let pre_meta = src_file.metadata()?;
        if pre_meta.len() != entry.size {
            bail!(
                "源文件大小在打包前发生变化（{}：计划 {} 字节，当前 {} 字节）",
                entry.archive_path,
                entry.size,
                pre_meta.len()
            );
        }

        let mtime_secs = rfc3339_to_unix_secs(&entry.mtime_utc);
        let mut reader = HashingCancelSourceReader::new(&mut src_file, entry.size, cancel);
        // 使用固定容量 BufReader（1 MiB）避免 tar 内部小块读取造成高频系统调用
        let mut buf_reader = io::BufReader::with_capacity(
            SOURCE_READ_BUF_BYTES.min(entry.size.max(4096) as usize),
            &mut reader,
        );
        append_pax_aware_entry(
            &mut tar_builder,
            &entry.archive_path,
            entry.size,
            mtime_secs,
            &mut buf_reader,
        )?;
        drop(buf_reader);
        let (entry_read, entry_sha256) = reader.finish();

        // 校验 EOF 后源文件未发生截断/追加/时间漂移/对象替换
        let post_meta = src_file.metadata()?;
        let post_id = file_identity(&src_file)?;
        let post_mtime = format_mtime_utc(post_meta.modified().unwrap_or(std::time::UNIX_EPOCH));
        if entry_read != entry.size
            || post_meta.len() != entry.size
            || post_id != entry.file_identity
            || post_mtime != entry.mtime_utc
        {
            bail!(
                "源文件在流式写入期间发生变化（{}），已中止打包并保留源",
                entry.archive_path
            );
        }

        source_bytes_read = source_bytes_read.saturating_add(entry_read);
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
            compression_method: "tar-zst".to_string(),
            smart_store_bypassed: false,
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

    // 写入包内自包含只读清单 `.bftool-manifest.json`
    check_cancel(cancel)?;
    let manifest = InArchiveManifest {
        schema: MANIFEST_SCHEMA.to_string(),
        version: 2,
        job_id: plan.job_id.clone(),
        created_at_utc: Utc::now().to_rfc3339(),
        format: plan.format,
        compression_preset: plan.level,
        zip_codec: plan.zip_codec,
        smart_store_bypass: false,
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
    let now_secs = Utc::now().timestamp().max(0) as u64;
    append_pax_aware_entry(
        &mut tar_builder,
        IN_ARCHIVE_MANIFEST_NAME,
        manifest_json_bytes.len() as u64,
        now_secs,
        manifest_json_bytes.as_slice(),
    )?;

    let encoder = tar_builder.into_inner().context("结束 TAR 归档流失败")?;
    let outer = encoder.finish().context("结束 Zstandard 压缩帧失败")?;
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
