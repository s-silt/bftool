//! 预检只打开已有对象。首次创建、恢复与发布共享同一批次的目标目录。
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use anyhow::{ensure, Context, Result};

use super::plan::format_mtime_utc;
use super::stream_io::check_cancel;
use super::{ArchiveBackupBatchPlan, ArchiveJobPlan, ArchiveSourceItem};
use crate::engine::destination::{file_identity, SafeDir};
use crate::volume::{
    check_anchored, resolve_volume_from_safedir, source_directory, stable_directory_path,
    target_anchor, VolumeIdentity,
};

pub(super) struct CheckedTarget {
    pub dir: SafeDir,
    pub visible: PathBuf,
    volume: VolumeIdentity,
}

fn unchanged(expected: &VolumeIdentity, live: &VolumeIdentity) -> Result<()> {
    ensure!(
        !expected.canonical_id.is_empty()
            && expected
                .canonical_id
                .eq_ignore_ascii_case(&live.canonical_id)
            && expected.serial_number == live.serial_number,
        "卷绑定已变化，请重新预览"
    );
    Ok(())
}

impl CheckedTarget {
    /// 从可见路径定位，改用句柄解析出的卷 GUID 路径执行所有实际写入。
    pub(super) fn pin(path: &Path) -> Result<(Self, PathBuf)> {
        let (visible, suffix) = target_anchor(path)?;
        let original = SafeDir::open(&visible, false)?;
        let volume = resolve_volume_from_safedir(&original)?;
        let stable = stable_directory_path(&original)?;
        ensure!(
            stable.join(&suffix).ancestors().nth(256).is_none(),
            "目标祖先超过 256 层"
        );
        let dir = SafeDir::open(&stable, false)?;
        ensure!(original.identity()? == dir.identity()?, "目标目录已被替换");
        let pinned = Self {
            dir,
            visible,
            volume,
        };
        pinned.check_binding()?;
        Ok((pinned, suffix))
    }

    pub fn check_binding(&self) -> Result<()> {
        self.dir.require_current_binding()?;
        let current = SafeDir::open(&self.visible, false)?;
        ensure!(
            current.identity()? == self.dir.identity()?,
            "目标目录绑定已变化"
        );
        unchanged(&self.volume, &resolve_volume_from_safedir(&self.dir)?)?;
        unchanged(&self.volume, &resolve_volume_from_safedir(&current)?)
    }

    pub fn prepare(plan: &ArchiveBackupBatchPlan, cancel: &AtomicBool) -> Result<Self> {
        let (mut target, suffix) = Self::pin(&plan.request.target_dir)?;
        ensure!(
            plan.target_anchor_id.as_deref() == Some(target.dir.identity()?.as_str()),
            "目标目录或其祖先已变化，请重新预览"
        );
        let exists = suffix.as_os_str().is_empty();
        for job in &plan.jobs {
            target.validate_job(job, exists, plan.request.allow_same_volume, cancel)?;
            check_files(job, cancel)?;
        }
        check_cancel(cancel)?;
        target.check_binding()?;
        // 后缀原本不存在。拒绝复用检查后突然出现的目录。
        for name in suffix.iter() {
            check_cancel(cancel)?;
            target.dir = target.dir.create_new_dir(Path::new(name))?;
            target.visible.push(name);
            target.check_binding()?;
        }
        Ok(target)
    }

    pub fn validate_job(
        &self,
        job: &ArchiveJobPlan,
        exists: bool,
        allow_same: bool,
        cancel: &AtomicBool,
    ) -> Result<()> {
        ensure!(
            !job.sources.is_empty()
                && job.sources.len() == job.source_root_ids.len()
                && job.sources.len() == job.source_volumes.len(),
            "源身份信息不完整，请重新预览"
        );
        for name in [&job.job_id, &job.requested_archive_name] {
            ensure!(!name.contains('/'), "任务名和输出名须是单个文件名");
            super::path_safety::validate_archive_entry_path(name, false)?;
        }
        ensure!(
            super::ArchiveFormat::detect_from_name(&job.requested_archive_name) == Some(job.format),
            "输出格式与名称不匹配"
        );
        unchanged(&job.target_volume, &self.volume)?;
        for (i, item) in job.sources.iter().enumerate() {
            check_cancel(cancel)?;
            let (path, is_dir) = source_directory(item.path())?;
            ensure!(
                is_dir == matches!(item, ArchiveSourceItem::Directory { .. }),
                "源类型已变化：{}",
                item.path().display()
            );
            let root = SafeDir::open(&path, false)?;
            ensure!(
                root.identity()? == job.source_root_ids[i],
                "源根目录已变化：{}",
                path.display()
            );
            let status = check_anchored(item.path(), &self.dir, exists, allow_same)?;
            ensure!(
                !status.blocked,
                "{}",
                status.reason.as_deref().unwrap_or("跨盘安全策略阻断")
            );
            unchanged(&job.source_volumes[i], &status.source_volume)?;
            root.require_current_binding()?;
        }
        self.check_binding()
    }
}

/// 在恢复和创建之前复验全部计划文件。只取元数据，不读载荷，不保留独占句柄。
fn check_files(job: &ArchiveJobPlan, cancel: &AtomicBool) -> Result<()> {
    ensure!(
        !job.entries.is_empty() && job.total_files == job.entries.len() as u64,
        "文件计划不完整"
    );
    let mut cached = None;
    for entry in &job.entries {
        check_cancel(cancel)?;
        let idx = entry.source_index;
        let source = job.sources.get(idx).context("源序号无效")?;
        let matches_source = match source {
            ArchiveSourceItem::Directory { path, .. } => path == &entry.source_anchor_dir,
            ArchiveSourceItem::File { path } => {
                path.parent() == Some(entry.source_anchor_dir.as_path())
                    && path.file_name() == Some(entry.source_relative_path.as_os_str())
            }
        };
        ensure!(matches_source, "文件与源根目录不匹配");
        if !matches!(&cached, Some((key, _)) if *key == idx) {
            let anchor = SafeDir::open(&entry.source_anchor_dir, false)?;
            ensure!(
                anchor.identity()? == job.source_root_ids[idx],
                "源根目录身份已变化"
            );
            cached = Some((idx, anchor));
        }
        let (_, anchor) = cached.as_ref().context("源目录不可用")?;
        let file = anchor.read_source_shared(&entry.source_relative_path)?;
        let meta = file.metadata()?;
        ensure!(
            file_identity(&file)? == entry.file_identity
                && meta.len() == entry.size
                && format_mtime_utc(meta.modified()?) == entry.mtime_utc,
            "源文件身份或元数据已变化：{}",
            entry.archive_path
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_backup::{plan_archive_backup, ArchiveBackupRequest};
    use crate::reporter::NoopReporter;
    use std::fs;

    #[test]
    fn rebound_visible_path_never_retargets_held_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let original = tmp.path().join("original");
        let other = tmp.path().join("other");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&other).unwrap();
        let (mut target, _) = CheckedTarget::pin(&original).unwrap();
        let held_id = target.dir.identity().unwrap();
        // Model a redirected drive mapping without requiring administrator privileges.
        target.visible = other.clone();
        assert!(target.check_binding().is_err());
        assert_eq!(target.dir.identity().unwrap(), held_id);
        assert_eq!(fs::read_dir(other).unwrap().count(), 0);
        assert_eq!(fs::read_dir(original).unwrap().count(), 0);
    }

    #[test]
    fn missing_leaf_is_created_only_below_verified_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("input");
        fs::write(&src, b"a").unwrap();
        let dst = tmp.path().join("output/sub");
        let mut request =
            ArchiveBackupRequest::new(vec![ArchiveSourceItem::File { path: src }], dst.clone());
        request.allow_same_volume = true;
        let cancel = AtomicBool::new(false);
        let plan = plan_archive_backup(&request, &cancel, &NoopReporter).unwrap();
        assert!(!plan.has_blocking_issues(), "{:?}", plan.issues);
        assert!(!dst.exists());
        let pinned = CheckedTarget::prepare(&plan, &cancel).unwrap();
        pinned.check_binding().unwrap();
        assert_eq!(
            pinned.dir.identity().unwrap(),
            SafeDir::open(&dst, false).unwrap().identity().unwrap()
        );
        assert_eq!(fs::read_dir(dst).unwrap().count(), 0);
    }
}
