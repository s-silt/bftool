//! 打包备份元数据预览规划器（零源正文读取、跨盘/嵌套硬阻断、独立目录筛选、确定性路径消歧）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use chrono::{DateTime, Local, Utc};

use crate::archive_backup::path_safety::{sanitize_filename_stem, validate_archive_entry_path};
use crate::archive_backup::smart_store::should_store_bypass;
use crate::archive_backup::stream_io::check_cancel;
use crate::archive_backup::types::{
    ArchiveBackupBatchPlan, ArchiveBackupRequest, ArchiveFormat, ArchiveJobPlan, ArchiveSourceItem,
    IssueCode, PackageLayout, PlanIssue, PlannedFileEntry,
};
use crate::archive_backup::{
    estimate_manifest_json_bytes, IN_ARCHIVE_MANIFEST_NAME, MAX_MANIFEST_JSON_BYTES,
};
use crate::config::validate_name_prefix;
use crate::engine::cruft::{is_cruft_dir, is_cruft_file};
use crate::engine::destination::{file_identity, SafeDir};
use crate::filter::DirectoryOptions;
use crate::reporter::{ArchivePhase, ArchiveProgressSnapshot, Reporter};
use crate::volume::{check_cross_volume, resolve_volume_identity, VolumeIdentity};

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_job_id() -> String {
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("job-{ts}-{}-{seq:04}-{nanos:09}", std::process::id())
}

pub(crate) fn format_mtime_utc(modified: SystemTime) -> String {
    let dt: DateTime<Utc> = modified.into();
    dt.to_rfc3339()
}

/// 供 GUI / CLI 实时渲染时间戳命名预览（不触碰文件系统）。
pub fn preview_archive_names(
    prefix: &str,
    format: ArchiveFormat,
    layout: PackageLayout,
    sources: &[ArchiveSourceItem],
    stamp: Option<&str>,
) -> Vec<String> {
    let clean_prefix = validate_name_prefix(prefix).unwrap_or_else(|_| "backup".to_string());
    let ts = stamp
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| Local::now().format("%Y%m%d_%H%M%S").to_string());
    let ext = format.extension();
    match layout {
        PackageLayout::MergedSingleArchive => vec![format!("{clean_prefix}_{ts}.{ext}")],
        PackageLayout::PerSourceArchive => {
            if sources.is_empty() {
                return vec![format!("{clean_prefix}_<源名称>_{ts}.{ext}")];
            }
            let mut seen: HashMap<String, usize> = HashMap::new();
            sources
                .iter()
                .map(|src| {
                    let raw_name = src
                        .path()
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("source");
                    let stem = sanitize_filename_stem(raw_name);
                    let key = stem.to_ascii_lowercase();
                    let idx = seen.entry(key).or_insert(0);
                    *idx += 1;
                    if *idx == 1 {
                        format!("{clean_prefix}_{stem}_{ts}.{ext}")
                    } else {
                        format!("{clean_prefix}_{stem}_{}_{ts}.{ext}", *idx)
                    }
                })
                .collect()
        }
    }
}

/// 生成压缩包内不冲突的顶层根名（大小写不敏感消歧）。
fn allocate_root_name(raw_name: &str, is_dir: bool, used_lower: &mut HashSet<String>) -> String {
    let mut base = raw_name.to_string();
    // 包根目录 `.bftool-manifest.json` 严格保留给包内只读校验清单
    if !is_dir && base.eq_ignore_ascii_case(IN_ARCHIVE_MANIFEST_NAME) {
        base = ".bftool-manifest (source).json".to_string();
    }
    let key = base.to_ascii_lowercase();
    if used_lower.insert(key) {
        return base;
    }

    for n in 2..=10_000usize {
        let candidate = if is_dir {
            format!("{base} ({n})")
        } else if let Some(dot) = base.rfind('.') {
            if dot > 0 {
                format!("{} ({n}){}", &base[..dot], &base[dot..])
            } else {
                format!("{base} ({n})")
            }
        } else {
            format!("{base} ({n})")
        };
        if used_lower.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    format!("{base}_{}", used_lower.len() + 1)
}

#[allow(clippy::too_many_arguments)]
fn scan_directory_recursive(
    anchor_dir: &Path,
    current_safe: &SafeDir,
    rel_dir: &Path,
    archive_prefix: &str,
    source_index: usize,
    options: &DirectoryOptions,
    format: ArchiveFormat,
    smart_store: bool,
    entries: &mut Vec<PlannedFileEntry>,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<()> {
    check_cancel(cancel)?;
    let mut names = current_safe.list_entries_checked(|| check_cancel(cancel))?;
    names.sort();

    for os_name in names {
        check_cancel(cancel)?;
        let Some(name_str) = os_name.to_str() else {
            anyhow::bail!(
                "源目录包含非 UTF-8 文件名，无法写入标准 UTF-8 压缩包：{}",
                current_safe.anchored_path().join(&os_name).display()
            );
        };
        let child_rel = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(&os_name)
        } else {
            rel_dir.join(&os_name)
        };
        let child_full = current_safe.anchored_path().join(&os_name);
        let sym_meta = std::fs::symlink_metadata(&child_full)
            .with_context(|| format!("读取源条目元数据失败：{}", child_full.display()))?;

        // 严格拒绝符号链接 / Windows 重解析点（含 NTFS Junction）
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if sym_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                anyhow::bail!(
                    "检测到源内重解析点（符号链接 / 目录联接 / OneDrive 等云端占位重解析点），安全拦截拒绝打包（如为云盘文件请先设为“始终保留在此设备上”）：{}",
                    child_full.display()
                );
            }
        }
        if sym_meta.file_type().is_symlink() {
            anyhow::bail!(
                "检测到源内符号链接，安全拦截拒绝打包：{}",
                child_full.display()
            );
        }

        if sym_meta.is_dir() {
            if is_cruft_dir(name_str) {
                continue;
            }
            if !options.recursive {
                continue;
            }
            let child_safe = current_safe
                .open_existing_dir(Path::new(&os_name))
                .with_context(|| format!("安全进入源子目录失败：{}", child_full.display()))?;
            let next_archive_prefix = format!("{archive_prefix}/{name_str}");
            scan_directory_recursive(
                anchor_dir,
                &child_safe,
                &child_rel,
                &next_archive_prefix,
                source_index,
                options,
                format,
                smart_store,
                entries,
                cancel,
                reporter,
            )?;
        } else if sym_meta.is_file() {
            if is_cruft_file(name_str) {
                continue;
            }
            if !options.matches_file(Path::new(name_str)) {
                continue;
            }
            // 以零侵入只读共享方式打开，二次核对非重解析点普通文件并采集稳定对象身份
            let file = current_safe.read_source_shared(Path::new(&os_name))?;
            let meta = file.metadata()?;
            let id = file_identity(&file)?;
            let mtime_utc = format_mtime_utc(meta.modified().unwrap_or(UNIX_EPOCH));
            let size = meta.len();
            let archive_path = format!("{archive_prefix}/{name_str}");
            validate_archive_entry_path(&archive_path, false)?;
            let bypassed = format == ArchiveFormat::Zip
                && should_store_bypass(Path::new(name_str), size, smart_store);

            entries.push(PlannedFileEntry {
                archive_path: archive_path.clone(),
                source_index,
                source_anchor_dir: anchor_dir.to_path_buf(),
                source_relative_path: child_rel,
                size,
                mtime_utc,
                file_identity: id,
                smart_store_bypassed: bypassed,
            });
            if entries.len().is_multiple_of(512) {
                reporter.on_archive_progress(&ArchiveProgressSnapshot {
                    phase: ArchivePhase::Scanning,
                    current_file: archive_path,
                    files_done: entries.len() as u64,
                    files_total: entries.len() as u64,
                    source_bytes_read: 0,
                    source_bytes_total: entries.iter().map(|e| e.size).sum(),
                    archive_bytes_written: 0,
                });
            }
        } else {
            anyhow::bail!("源内包含非常规特殊文件，拒绝打包：{}", child_full.display());
        }
    }
    Ok(())
}

fn scan_sources_into_entries(
    sources: &[ArchiveSourceItem],
    format: ArchiveFormat,
    smart_store: bool,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<(Vec<PlannedFileEntry>, Vec<VolumeIdentity>)> {
    let mut entries = Vec::new();
    let mut source_volumes = Vec::new();
    let mut used_roots = HashSet::new();

    for (idx, item) in sources.iter().enumerate() {
        check_cancel(cancel)?;
        let vol = resolve_volume_identity(item.path())?;
        source_volumes.push(vol);

        match item {
            ArchiveSourceItem::File { path } => {
                let sym_meta = std::fs::symlink_metadata(path)
                    .with_context(|| format!("读取源文件元数据失败：{}", path.display()))?;
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if sym_meta.file_attributes() & 0x400 != 0 {
                        anyhow::bail!(
                            "源文件是重解析点（符号链接 / OneDrive 等云端占位重解析点），安全拦截拒绝打包（如为云盘文件请先设为“始终保留在此设备上”）：{}",
                            path.display()
                        );
                    }
                }
                if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                    anyhow::bail!("源路径不是普通文件：{}", path.display());
                }
                let parent = path.parent().context("源文件缺少父目录")?;
                let file_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .context("源文件名非有效 UTF-8")?;
                let safe_parent = SafeDir::open(parent, false)?;
                let file = safe_parent.read_source_shared(Path::new(file_name))?;
                let meta = file.metadata()?;
                let id = file_identity(&file)?;
                let mtime_utc = format_mtime_utc(meta.modified().unwrap_or(UNIX_EPOCH));
                let size = meta.len();

                let archive_path = allocate_root_name(file_name, false, &mut used_roots);
                validate_archive_entry_path(&archive_path, false)?;
                let bypassed = format == ArchiveFormat::Zip
                    && should_store_bypass(Path::new(file_name), size, smart_store);
                entries.push(PlannedFileEntry {
                    archive_path,
                    source_index: idx,
                    source_anchor_dir: parent.to_path_buf(),
                    source_relative_path: PathBuf::from(file_name),
                    size,
                    mtime_utc,
                    file_identity: id,
                    smart_store_bypassed: bypassed,
                });
            }
            ArchiveSourceItem::Directory { path, options } => {
                let canon_opts = options.canonicalized()?;
                let sym_meta = std::fs::symlink_metadata(path)
                    .with_context(|| format!("读取源目录元数据失败：{}", path.display()))?;
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if sym_meta.file_attributes() & 0x400 != 0 {
                        anyhow::bail!(
                            "源目录是重解析点（符号链接 / 目录联接 / 挂载点），安全拦截拒绝打包：{}",
                            path.display()
                        );
                    }
                }
                if sym_meta.file_type().is_symlink() || !sym_meta.is_dir() {
                    anyhow::bail!("源路径不是普通目录：{}", path.display());
                }
                let dir_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("root");
                let safe_dir = SafeDir::open(path, false)?;
                let root_name = allocate_root_name(dir_name, true, &mut used_roots);
                validate_archive_entry_path(&root_name, false)?;
                scan_directory_recursive(
                    path,
                    &safe_dir,
                    Path::new(""),
                    &root_name,
                    idx,
                    &canon_opts,
                    format,
                    smart_store,
                    &mut entries,
                    cancel,
                    reporter,
                )?;
            }
        }
    }
    Ok((entries, source_volumes))
}

/// 预览打包备份请求：
/// - 校验前缀与每个文件夹的独立筛选规则；
/// - 强制执行物理卷跨盘保护与句柄祖先嵌套检查；
/// - 零源内容读取完成元数据快照与目标卷剩余空间评估。
pub fn plan_archive_backup(
    req: &ArchiveBackupRequest,
    cancel: &AtomicBool,
    reporter: &dyn Reporter,
) -> Result<ArchiveBackupBatchPlan> {
    check_cancel(cancel)?;
    let created_at_utc = Utc::now().to_rfc3339();
    let local_stamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
    let mut issues = Vec::new();
    let mut source_checks = Vec::new();

    reporter.on_archive_progress(&ArchiveProgressSnapshot {
        phase: ArchivePhase::Scanning,
        current_file: "正在校验跨盘策略与扫描源元数据…".into(),
        ..ArchiveProgressSnapshot::default()
    });

    let clean_prefix = match validate_name_prefix(&req.name_prefix) {
        Ok(p) => p,
        Err(err) => {
            issues.push(PlanIssue {
                code: IssueCode::InvalidOptions,
                blocking: true,
                message: err.to_string(),
            });
            "backup".to_string()
        }
    };

    if req.sources.is_empty() {
        issues.push(PlanIssue {
            code: IssueCode::EmptySelection,
            blocking: true,
            message: "尚未选择任何源文件或文件夹".to_string(),
        });
    }

    if req.target_dir.as_os_str().is_empty() {
        issues.push(PlanIssue {
            code: IssueCode::InvalidOptions,
            blocking: true,
            message: "尚未选择目标盘备份目录".to_string(),
        });
    }

    let target_volume = if req.target_dir.as_os_str().is_empty() {
        None
    } else {
        match resolve_volume_identity(&req.target_dir) {
            Ok(v) => Some(v),
            Err(err) => {
                issues.push(PlanIssue {
                    code: IssueCode::SourceMissingOrBlocked,
                    blocking: true,
                    message: format!("目标目录不可访问或含非法重解析点：{err}"),
                });
                None
            }
        }
    };

    // 校验每个源的跨盘保护与嵌套阻断
    if target_volume.is_some() {
        for item in &req.sources {
            check_cancel(cancel)?;
            match check_cross_volume(item.path(), &req.target_dir, req.allow_same_volume) {
                Ok(status) => {
                    if status.blocked {
                        let code = if status.nested_overlap {
                            IssueCode::NestedPathBlocked
                        } else {
                            IssueCode::SameVolumeBlocked
                        };
                        issues.push(PlanIssue {
                            code,
                            blocking: true,
                            message: status
                                .reason
                                .clone()
                                .unwrap_or_else(|| "跨盘策略阻断".into()),
                        });
                    }
                    source_checks.push(status);
                }
                Err(err) => {
                    issues.push(PlanIssue {
                        code: IssueCode::SourceMissingOrBlocked,
                        blocking: true,
                        message: format!("无法校验源 {}：{err}", item.path().display()),
                    });
                }
            }
        }
    }

    // 若前置校验尚无不可扫描的严重路径缺失，构建任务计划（即使同盘阻断也尽力展示统计供用户知情）
    let mut jobs = Vec::new();
    let names = preview_archive_names(
        &clean_prefix,
        req.format,
        req.layout,
        &req.sources,
        Some(&local_stamp),
    );

    if let Some(ref tgt_vol) = target_volume {
        if !req.sources.is_empty() {
            match req.layout {
                PackageLayout::MergedSingleArchive => {
                    match scan_sources_into_entries(
                        &req.sources,
                        req.format,
                        req.smart_store_bypass,
                        cancel,
                        reporter,
                    ) {
                        Ok((entries, src_vols)) => {
                            let total_files = entries.len() as u64;
                            let total_raw_bytes: u64 = entries.iter().map(|e| e.size).sum();
                            let smart_store_files =
                                entries.iter().filter(|e| e.smart_store_bypassed).count() as u64;
                            let est_manifest = estimate_manifest_json_bytes(&entries);
                            if total_files == 0 {
                                issues.push(PlanIssue {
                                    code: IssueCode::EmptySelection,
                                    blocking: true,
                                    message: "筛选后命中 0 个普通文件，无内容可打包".to_string(),
                                });
                            } else {
                                if est_manifest > MAX_MANIFEST_JSON_BYTES {
                                    issues.push(PlanIssue {
                                        code: IssueCode::InvalidOptions,
                                        blocking: true,
                                        message: format!(
                                            "单包预计清单体积（约 {} MiB，{} 个文件）超过 {} MiB 安全上限，请改用「每个源独立成包」或分批备份",
                                            est_manifest / (1024 * 1024),
                                            total_files,
                                            MAX_MANIFEST_JSON_BYTES / (1024 * 1024),
                                        ),
                                    });
                                }
                                jobs.push(ArchiveJobPlan {
                                    job_id: next_job_id(),
                                    requested_archive_name: names[0].clone(),
                                    format: req.format,
                                    level: req.level,
                                    zip_codec: req.zip_codec,
                                    smart_store_bypass: req.smart_store_bypass,
                                    zstd_threads: req.zstd_threads,
                                    layout: req.layout,
                                    sources: req.sources.clone(),
                                    entries,
                                    total_files,
                                    total_raw_bytes,
                                    smart_store_files,
                                    source_volumes: src_vols,
                                    target_volume: tgt_vol.clone(),
                                });
                            }
                        }
                        Err(err) => {
                            issues.push(PlanIssue {
                                code: IssueCode::SourceMissingOrBlocked,
                                blocking: true,
                                message: err.to_string(),
                            });
                        }
                    }
                }
                PackageLayout::PerSourceArchive => {
                    for (idx, item) in req.sources.iter().enumerate() {
                        check_cancel(cancel)?;
                        let single = std::slice::from_ref(item);
                        match scan_sources_into_entries(
                            single,
                            req.format,
                            req.smart_store_bypass,
                            cancel,
                            reporter,
                        ) {
                            Ok((entries, src_vols)) => {
                                let total_files = entries.len() as u64;
                                let total_raw_bytes: u64 = entries.iter().map(|e| e.size).sum();
                                let smart_store_files =
                                    entries.iter().filter(|e| e.smart_store_bypassed).count()
                                        as u64;
                                let est_manifest = estimate_manifest_json_bytes(&entries);
                                if total_files == 0 {
                                    issues.push(PlanIssue {
                                        code: IssueCode::EmptySelection,
                                        blocking: true,
                                        message: format!(
                                            "源 {} 筛选后命中 0 个普通文件",
                                            item.path().display()
                                        ),
                                    });
                                } else {
                                    if est_manifest > MAX_MANIFEST_JSON_BYTES {
                                        issues.push(PlanIssue {
                                            code: IssueCode::InvalidOptions,
                                            blocking: true,
                                            message: format!(
                                                "源 {} 预计清单体积（约 {} MiB，{} 个文件）超过 {} MiB 安全上限，请拆分目录分批备份",
                                                item.path().display(),
                                                est_manifest / (1024 * 1024),
                                                total_files,
                                                MAX_MANIFEST_JSON_BYTES / (1024 * 1024),
                                            ),
                                        });
                                    }
                                    jobs.push(ArchiveJobPlan {
                                        job_id: next_job_id(),
                                        requested_archive_name: names[idx].clone(),
                                        format: req.format,
                                        level: req.level,
                                        zip_codec: req.zip_codec,
                                        smart_store_bypass: req.smart_store_bypass,
                                        zstd_threads: req.zstd_threads,
                                        layout: req.layout,
                                        sources: vec![item.clone()],
                                        entries,
                                        total_files,
                                        total_raw_bytes,
                                        smart_store_files,
                                        source_volumes: src_vols,
                                        target_volume: tgt_vol.clone(),
                                    });
                                }
                            }
                            Err(err) => {
                                issues.push(PlanIssue {
                                    code: IssueCode::SourceMissingOrBlocked,
                                    blocking: true,
                                    message: err.to_string(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let total_files: u64 = jobs.iter().map(|j| j.total_files).sum();
    let total_raw_bytes: u64 = jobs.iter().map(|j| j.total_raw_bytes).sum();

    // 目标盘空间余量预检（保守要求至少容纳原始大小 + max(8 MiB, 预计包内清单体积) 元数据余量）
    let total_est_manifest: u64 = jobs
        .iter()
        .map(|j| estimate_manifest_json_bytes(&j.entries))
        .fold(0u64, u64::saturating_add);
    if let Some(ref tgt_vol) = target_volume {
        if tgt_vol.total_bytes > 0 {
            let headroom = (8 * 1024 * 1024).max(total_est_manifest);
            let required = total_raw_bytes.saturating_add(headroom);
            if tgt_vol.free_bytes < required {
                issues.push(PlanIssue {
                    code: IssueCode::InsufficientSpace,
                    blocking: true,
                    message: format!(
                        "目标盘 [{}] 剩余空间不足：剩余 {} 字节，保守需要 {} 字节",
                        tgt_vol.display_drive, tgt_vol.free_bytes, required
                    ),
                });
            }
        }
    }

    let mut clean_req = req.clone();
    clean_req.name_prefix = clean_prefix;

    Ok(ArchiveBackupBatchPlan {
        request: clean_req,
        target_volume,
        source_checks,
        jobs,
        issues,
        total_files,
        total_raw_bytes,
        created_at_utc,
    })
}
