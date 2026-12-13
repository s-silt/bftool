//! ZIP 和 TAR.ZST 共用的源文件检查、进度及清单生成。
use std::collections::{hash_map::Entry, HashMap};
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Result};
use chrono::Utc;
use sha2::{Digest, Sha256};

use super::types::{ArchiveJobPlan, InArchiveManifest, ManifestFileEntry, PlannedFileEntry};
use super::MANIFEST_SCHEMA;
use crate::engine::destination::{file_identity, SafeDir};
use crate::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};

/// 根目录句柄跨条目复用，持有至打包器返回。每个源文件由打包器在当前迭代内释放。
pub(super) struct Packing<'a> {
    plan: &'a ArchiveJobPlan,
    reporter: &'a dyn Reporter,
    written: &'a AtomicU64,
    files: Vec<ManifestFileEntry>,
    source_bytes_read: u64,
    anchors: HashMap<PathBuf, SafeDir>,
}

impl<'a> Packing<'a> {
    pub(super) fn new(
        plan: &'a ArchiveJobPlan,
        reporter: &'a dyn Reporter,
        written: &'a AtomicU64,
    ) -> Self {
        Self {
            plan,
            reporter,
            written,
            files: Vec::with_capacity(plan.entries.len()),
            source_bytes_read: 0,
            anchors: HashMap::new(),
        }
    }

    pub(super) fn open_source(&mut self, entry: &PlannedFileEntry) -> Result<File> {
        let anchor = match self.anchors.entry(entry.source_anchor_dir.clone()) {
            Entry::Occupied(o) => o.into_mut(),
            Entry::Vacant(v) => v.insert(SafeDir::open(&entry.source_anchor_dir, false)?),
        };
        let file = anchor.read_source_shared(&entry.source_relative_path)?;
        if file_identity(&file)? != entry.file_identity {
            bail!(
                "源文件对象身份在打包前发生变化（{}），中止以防打包错误对象",
                entry.archive_path
            );
        }
        let size = file.metadata()?.len();
        if size != entry.size {
            bail!(
                "源文件大小在打包前发生变化（{}：计划 {} 字节，当前 {} 字节）",
                entry.archive_path,
                entry.size,
                size
            );
        }
        Ok(file)
    }

    /// 仅记录已通过读后复验的条目，此时实读字节数等于计划大小。
    pub(super) fn record(
        &mut self,
        entry: &PlannedFileEntry,
        sha256: String,
        method: &str,
        bypassed: bool,
    ) {
        let idx = self.files.len();
        self.source_bytes_read = self.source_bytes_read.saturating_add(entry.size);
        self.files.push(ManifestFileEntry {
            archive_path: entry.archive_path.clone(),
            source_index: entry.source_index,
            source_relative_path: entry
                .source_relative_path
                .to_string_lossy()
                .replace('\\', "/"),
            size: entry.size,
            mtime_utc: entry.mtime_utc.clone(),
            sha256,
            compression_method: method.to_string(),
            smart_store_bypassed: bypassed,
        });

        if idx.is_multiple_of(32) || idx + 1 == self.plan.entries.len() {
            self.reporter.on_archive_progress(&ArchiveProgressSnapshot {
                phase: ArchivePhase::Packing,
                current_file: entry.archive_path.clone(),
                files_done: (idx + 1) as u64,
                files_total: self.plan.total_files,
                source_bytes_read: self.source_bytes_read,
                source_bytes_total: self.plan.total_raw_bytes,
                archive_bytes_written: self.written.load(Ordering::Relaxed),
            });
        }
    }

    pub(super) fn manifest(
        &mut self,
        smart_store_bypass: bool,
    ) -> Result<(InArchiveManifest, Vec<u8>, String)> {
        let plan = self.plan;
        let manifest = InArchiveManifest {
            schema: MANIFEST_SCHEMA.to_string(),
            version: 2,
            job_id: plan.job_id.clone(),
            created_at_utc: Utc::now().to_rfc3339(),
            format: plan.format,
            compression_preset: plan.level,
            zip_codec: plan.zip_codec,
            smart_store_bypass,
            layout: plan.layout,
            source_volumes: plan
                .source_volumes
                .iter()
                .map(|v| v.display_drive.clone())
                .collect(),
            target_volume: plan.target_volume.display_drive.clone(),
            total_files: self.files.len() as u64,
            total_raw_bytes: plan.total_raw_bytes,
            files: std::mem::take(&mut self.files),
        };
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        let sha256 = format!("{:X}", Sha256::digest(&bytes));
        Ok((manifest, bytes, sha256))
    }
}
