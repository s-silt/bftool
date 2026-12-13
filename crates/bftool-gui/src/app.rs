//! bftool v2 纯 Rust 桌面应用壳层（四大清爽主视图：打包备份 / 历史与还原 / 完整性校验 / 设置）。

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui::{self, Color32};

use bftool_core::archive_backup::{
    ArchiveBackupBatchPlan, ArchiveBackupBatchSummary, ArchiveBackupRequest, ArchiveFormat,
    ArchiveHistoryRecord, ArchiveOutcome, ArchiveSourceItem, ArchiveVerifyReport,
    CompressionPreset, JobReceipt, PackageLayout, RestoreRequest, RestoreSummary, VerifyMode,
    ZipCodec,
};
use bftool_core::bandizip::BandizipInstall;
use bftool_core::config::{Config, ConfigSource, SaveTarget};
use bftool_core::filter::{parse_extensions, DirectoryOptions};
use bftool_core::reporter::LogLevel;
use bftool_core::volume::VolumeIdentity;

use crate::backend::Backend;
use crate::reporter::{GuiReporter, ProgressState, UiEvent};
use crate::screenshot::ScreenshotRunner;
use crate::task::{BackgroundTask, TaskOutcome};
use crate::views::{self, theme, util};

/// 四大主界面枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum View {
    Backup,
    History,
    Verify,
    Settings,
}

impl View {
    pub const PRIMARY: [View; 4] = [View::Backup, View::History, View::Verify, View::Settings];

    pub fn label(self) -> &'static str {
        match self {
            Self::Backup => "打包备份",
            Self::History => "历史与还原",
            Self::Verify => "完整性校验",
            Self::Settings => "设置",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    PlanBackup,
    RunBackup,
    RefreshHistory,
    VerifyArchive,
    RestoreArchive,
}

impl TaskKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::PlanBackup => "扫描预览",
            Self::RunBackup => "流式打包备份",
            Self::RefreshHistory => "刷新备份历史",
            Self::VerifyArchive => "完整性校验",
            Self::RestoreArchive => "安全还原",
        }
    }

    pub fn is_write_task(self) -> bool {
        matches!(self, Self::RunBackup | Self::RestoreArchive)
    }
}

pub enum ExecutionResult {
    Planned(Box<ArchiveBackupBatchPlan>, String),
    BackupDone(Box<ArchiveBackupBatchSummary>),
    HistoryLoaded(Vec<ArchiveHistoryRecord>),
    Verified {
        from_history: bool,
        reports: Vec<ArchiveVerifyReport>,
    },
    Restored(Box<RestoreSummary>),
}

/// 源列表中的单行状态（每个文件夹独立维护递归开关与后缀筛选）。
#[derive(Debug, Clone)]
pub struct SourceRowState {
    pub path: PathBuf,
    pub is_dir: bool,
    pub drive_badge: String,
    pub same_volume_as_target: bool,
    pub recursive: bool,
    pub extensions_text: String,
    pub include_extensionless: bool,
}

/// 跨盘状态横幅。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrossVolumeBanner {
    Incomplete,
    Ready(String),
    Blocked(String),
}

pub struct BackupUiState {
    pub sources: Vec<SourceRowState>,
    pub target_dir_text: String,
    pub target_volume: Option<VolumeIdentity>,
    pub target_volume_dirty: bool,
    pub cross_volume_banner: CrossVolumeBanner,
    pub format: ArchiveFormat,
    pub level: CompressionPreset,
    pub zip_codec: ZipCodec,
    pub layout: PackageLayout,
    pub name_prefix: String,
    pub smart_store_bypass: bool,
    pub run_bandizip_test: bool,
    pub allow_same_volume_override: bool,
    pub planned: Option<ArchiveBackupBatchPlan>,
    pub plan_signature: Option<String>,
    pub last_summary: Option<ArchiveBackupBatchSummary>,
    pub last_error: Option<String>,
    pub notice_msg: Option<String>,
}

pub struct HistoryUiState {
    pub target_dir_text: String,
    pub records: Vec<ArchiveHistoryRecord>,
    pub loaded: bool,
    pub restore_dest_text: String,
    pub last_verify: Option<ArchiveVerifyReport>,
    pub last_restore: Option<RestoreSummary>,
    pub last_error: Option<String>,
    pub notice_msg: Option<String>,
}

pub struct VerifyUiState {
    pub target_path_text: String,
    pub mode: VerifyMode,
    pub run_bandizip_test: bool,
    pub reports: Vec<ArchiveVerifyReport>,
    pub last_error: Option<String>,
    pub notice_msg: Option<String>,
}

pub struct SettingsUiState {
    pub default_target_dir: String,
    pub default_format: ArchiveFormat,
    pub default_level: CompressionPreset,
    pub default_zip_codec: ZipCodec,
    pub default_layout: PackageLayout,
    pub name_prefix: String,
    pub smart_store_bypass: bool,
    pub zstd_threads_text: String,
    pub bandizip_path: String,
    pub external_bandizip_verify: bool,
    pub status_msg: Option<(bool, String)>,
}

pub struct App {
    pub backend: Backend,
    pub view: View,
    pub cfg: Config,
    pub cfg_source: ConfigSource,
    pub font_status: String,
    pub mounted_volumes: Vec<VolumeIdentity>,
    pub bandizip: Option<BandizipInstall>,

    pub backup_ui: BackupUiState,
    pub history_ui: HistoryUiState,
    pub verify_ui: VerifyUiState,
    pub settings_ui: SettingsUiState,

    pub logs: Vec<(LogLevel, String)>,
    pub progress: Arc<Mutex<ProgressState>>,
    pub(crate) tx: Sender<UiEvent>,
    pub(crate) rx: Receiver<UiEvent>,
    pub(crate) active_task: Option<(TaskKind, Instant, BackgroundTask<ExecutionResult>)>,
    pub close_confirm_open: bool,
    pub allow_close: bool,
    pub screenshot_runner: Option<ScreenshotRunner>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::build(&cc.egui_ctx, Backend::Live)
    }

    pub fn new_demo(cc: &eframe::CreationContext<'_>) -> Self {
        Self::build(&cc.egui_ctx, Backend::Demo)
    }

    pub fn build_headless(ctx: &egui::Context, backend: Backend) -> Self {
        Self::build(ctx, backend)
    }

    fn build(ctx: &egui::Context, backend: Backend) -> Self {
        let font_status = theme::apply(ctx);
        let (cfg, cfg_source) = match backend.load_config() {
            Ok(loaded) => (loaded.config, loaded.source),
            Err(_) => (Config::default(), ConfigSource::Default),
        };
        let mounted_volumes = backend.mounted_volumes();
        let bandizip = backend.detect_bandizip(cfg.bandizip_path.as_deref());
        let (tx, rx) = mpsc::channel();
        let default_target_str = cfg
            .default_target_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        let backup_ui = BackupUiState {
            sources: Vec::new(),
            target_dir_text: default_target_str.clone(),
            target_volume: None,
            target_volume_dirty: false,
            cross_volume_banner: CrossVolumeBanner::Incomplete,
            format: cfg.default_format,
            level: cfg.default_level,
            zip_codec: cfg.default_zip_codec,
            layout: cfg.default_layout,
            name_prefix: cfg.name_prefix.clone(),
            smart_store_bypass: cfg.smart_store_bypass,
            run_bandizip_test: cfg.external_bandizip_verify,
            allow_same_volume_override: false,
            planned: None,
            plan_signature: None,
            last_summary: None,
            last_error: None,
            notice_msg: None,
        };

        let history_ui = HistoryUiState {
            target_dir_text: default_target_str.clone(),
            records: Vec::new(),
            loaded: false,
            restore_dest_text: String::new(),
            last_verify: None,
            last_restore: None,
            last_error: None,
            notice_msg: None,
        };

        let verify_ui = VerifyUiState {
            target_path_text: default_target_str.clone(),
            mode: VerifyMode::Fast,
            run_bandizip_test: cfg.external_bandizip_verify,
            reports: Vec::new(),
            last_error: None,
            notice_msg: None,
        };

        let settings_ui = SettingsUiState::from_config(&cfg);

        let mut app = Self {
            backend,
            view: View::Backup,
            cfg,
            cfg_source,
            font_status,
            mounted_volumes,
            bandizip,
            backup_ui,
            history_ui,
            verify_ui,
            settings_ui,
            logs: Vec::new(),
            progress: Arc::new(Mutex::new(ProgressState::default())),
            tx,
            rx,
            active_task: None,
            close_confirm_open: false,
            allow_close: false,
            screenshot_runner: None,
        };

        if !app.backup_ui.target_dir_text.is_empty() {
            app.recompute_cross_volume();
        }
        if backend.is_demo() {
            app.seed_demo_initial();
        }
        app
    }

    fn seed_demo_initial(&mut self) {
        self.add_source_path(PathBuf::from(r"C:\Synthetic\演示项目"));
        self.set_target_dir(PathBuf::from(r"E:\Backups"));
        self.history_ui.records = self
            .backend
            .list_history(
                Path::new(r"E:\Backups"),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap_or_default();
        self.history_ui.loaded = true;
    }

    pub fn is_busy(&self) -> bool {
        self.active_task.is_some()
    }

    pub fn task_running(&self, kind: TaskKind) -> bool {
        self.active_task
            .as_ref()
            .is_some_and(|(k, _, _)| *k == kind)
    }

    pub fn active_task_kind(&self) -> Option<TaskKind> {
        self.active_task.as_ref().map(|(k, _, _)| *k)
    }

    pub fn cancel_requested(&self) -> bool {
        self.active_task
            .as_ref()
            .is_some_and(|(_, _, t)| t.cancel_requested())
    }

    pub fn request_cancel(&mut self) {
        if let Some((kind, _, task)) = &self.active_task {
            task.request_cancel();
            self.push_log(
                LogLevel::Warn,
                format!(
                    "已请求安全取消「{}」，正在收尾并清理暂存 .part…",
                    kind.label()
                ),
            );
        }
    }

    pub fn push_log(&mut self, level: LogLevel, msg: impl Into<String>) {
        self.logs.push((level, msg.into()));
        if self.logs.len() > 400 {
            let drain = self.logs.len() - 400;
            self.logs.drain(0..drain);
        }
    }

    pub fn refresh_environment(&mut self) {
        self.mounted_volumes = self.backend.mounted_volumes();
        self.bandizip = self
            .backend
            .detect_bandizip(self.cfg.bandizip_path.as_deref());
        self.recompute_cross_volume();
    }

    pub fn current_backup_signature(&self) -> String {
        let mut s = format!(
            "target={}|fmt={:?}|lvl={:?}|codec={:?}|layout={:?}|prefix={}|smart={}|bz={}|allow_same={}",
            self.backup_ui.target_dir_text.trim(),
            self.backup_ui.format,
            self.backup_ui.level,
            self.backup_ui.zip_codec,
            self.backup_ui.layout,
            self.backup_ui.name_prefix.trim(),
            self.backup_ui.smart_store_bypass,
            self.backup_ui.run_bandizip_test,
            self.backup_ui.allow_same_volume_override
        );
        for row in &self.backup_ui.sources {
            s.push_str(&format!(
                ";src={}|dir={}|rec={}|ext={}|extless={}",
                row.path.display(),
                row.is_dir,
                row.recursive,
                row.extensions_text.trim(),
                row.include_extensionless
            ));
        }
        s
    }

    pub fn invalidate_plan_if_stale(&mut self) {
        let sig = self.current_backup_signature();
        if self.backup_ui.plan_signature.as_deref() != Some(sig.as_str()) {
            self.backup_ui.planned = None;
            self.backup_ui.plan_signature = None;
        }
    }

    pub fn add_source_path(&mut self, path: PathBuf) {
        if self.backup_ui.sources.iter().any(|r| r.path == path) {
            return;
        }
        let is_dir = if self.backend.is_demo() {
            path.extension().is_none()
        } else {
            path.is_dir()
        };
        let drive_badge = self
            .backend
            .resolve_volume(&path)
            .map(|v| v.display_drive)
            .unwrap_or_else(|_| "?".into());
        self.backup_ui.sources.push(SourceRowState {
            path,
            is_dir,
            drive_badge,
            same_volume_as_target: false,
            recursive: true,
            extensions_text: String::new(),
            include_extensionless: true,
        });
        self.backup_ui.last_error = None;
        self.recompute_cross_volume();
        self.invalidate_plan_if_stale();
    }

    pub fn remove_source_at(&mut self, index: usize) {
        if index < self.backup_ui.sources.len() {
            self.backup_ui.sources.remove(index);
            self.recompute_cross_volume();
            self.invalidate_plan_if_stale();
        }
    }

    pub fn set_target_dir(&mut self, path: PathBuf) {
        let text = path.display().to_string();
        self.backup_ui.target_dir_text = text.clone();
        if self.history_ui.target_dir_text.trim().is_empty() {
            self.history_ui.target_dir_text = text.clone();
        }
        if self.verify_ui.target_path_text.trim().is_empty() {
            self.verify_ui.target_path_text = text;
        }
        self.backup_ui.last_error = None;
        self.recompute_cross_volume();
        self.invalidate_plan_if_stale();
    }

    pub fn recompute_cross_volume(&mut self) {
        self.backup_ui.target_volume_dirty = false;
        let target_str = self.backup_ui.target_dir_text.trim();
        if target_str.is_empty() {
            self.backup_ui.target_volume = None;
            for row in &mut self.backup_ui.sources {
                row.same_volume_as_target = false;
            }
            self.backup_ui.cross_volume_banner = CrossVolumeBanner::Incomplete;
            return;
        }
        let target_path = PathBuf::from(target_str);
        self.backup_ui.target_volume = self.backend.resolve_volume(&target_path).ok();

        if self.backup_ui.sources.is_empty() {
            self.backup_ui.cross_volume_banner = CrossVolumeBanner::Incomplete;
            return;
        }

        let mut blocked_reasons = Vec::new();
        let mut src_drives = Vec::new();
        for row in &mut self.backup_ui.sources {
            match self.backend.check_cross_volume(
                &row.path,
                &target_path,
                self.backup_ui.allow_same_volume_override,
            ) {
                Ok(status) => {
                    row.drive_badge = status.source_volume.display_drive.clone();
                    row.same_volume_as_target = status.same_volume;
                    if !src_drives.contains(&row.drive_badge) {
                        src_drives.push(row.drive_badge.clone());
                    }
                    if status.blocked {
                        blocked_reasons.push(
                            status
                                .reason
                                .unwrap_or_else(|| "同盘备份已阻断".to_string()),
                        );
                    }
                }
                Err(err) => {
                    row.same_volume_as_target = false;
                    blocked_reasons.push(format!("无法校验源 {}：{err}", row.path.display()));
                }
            }
        }

        if !blocked_reasons.is_empty() {
            self.backup_ui.cross_volume_banner =
                CrossVolumeBanner::Blocked(blocked_reasons.join("；"));
        } else {
            let tgt_drive = self
                .backup_ui
                .target_volume
                .as_ref()
                .map(|v| v.display_drive.as_str())
                .unwrap_or("目标盘");
            let suffix = if self.backup_ui.allow_same_volume_override {
                "（已开启测试同盘覆盖）"
            } else {
                "物理隔离"
            };
            self.backup_ui.cross_volume_banner = CrossVolumeBanner::Ready(format!(
                "跨盘保护已就绪：源 [{}] → 目标 [{}]（{suffix}）",
                src_drives.join(", "),
                tgt_drive
            ));
        }
    }

    pub fn build_backup_request(&self) -> anyhow::Result<ArchiveBackupRequest> {
        let target_str = self.backup_ui.target_dir_text.trim();
        if target_str.is_empty() {
            anyhow::bail!("请先选择目标盘备份目录");
        }
        if self.backup_ui.sources.is_empty() {
            anyhow::bail!("请至少添加一个源文件或文件夹");
        }
        let mut items = Vec::with_capacity(self.backup_ui.sources.len());
        for row in &self.backup_ui.sources {
            if row.is_dir {
                let exts = if row.extensions_text.trim().is_empty() {
                    None
                } else {
                    Some(parse_extensions(&row.extensions_text)?)
                };
                let opts = DirectoryOptions {
                    recursive: row.recursive,
                    extensions: exts,
                    include_extensionless: row.include_extensionless,
                }
                .canonicalized()?;
                items.push(ArchiveSourceItem::Directory {
                    path: row.path.clone(),
                    options: opts,
                });
            } else {
                items.push(ArchiveSourceItem::File {
                    path: row.path.clone(),
                });
            }
        }

        Ok(ArchiveBackupRequest {
            sources: items,
            target_dir: PathBuf::from(target_str),
            format: self.backup_ui.format,
            level: self.backup_ui.level,
            zip_codec: self.backup_ui.zip_codec,
            layout: self.backup_ui.layout,
            name_prefix: self.backup_ui.name_prefix.clone(),
            smart_store_bypass: self.backup_ui.smart_store_bypass,
            zstd_threads: self.cfg.zstd_threads,
            allow_same_volume: self.backup_ui.allow_same_volume_override,
            run_bandizip_test: self.backup_ui.run_bandizip_test,
            bandizip_path: self.cfg.bandizip_path.clone(),
        })
    }

    fn reset_progress_snapshot(&self) {
        if let Ok(mut p) = self.progress.lock() {
            p.snapshot = None;
        }
    }

    pub fn start_plan_backup(&mut self) {
        if self.is_busy() {
            return;
        }
        if self.backup_ui.target_volume_dirty {
            self.recompute_cross_volume();
        }
        let sig = self.current_backup_signature();
        let req = match self.build_backup_request() {
            Ok(r) => r,
            Err(err) => {
                self.backup_ui.last_error = Some(err.to_string());
                return;
            }
        };
        self.backup_ui.last_error = None;
        self.backup_ui.notice_msg = None;
        self.reset_progress_snapshot();
        let backend = self.backend;
        let reporter = GuiReporter::new(self.tx.clone(), Arc::clone(&self.progress));
        let task = BackgroundTask::spawn(move |cancel| {
            let plan = backend.plan_backup(&req, cancel, &reporter)?;
            Ok(ExecutionResult::Planned(Box::new(plan), sig))
        })
        .detachable();
        self.active_task = Some((TaskKind::PlanBackup, Instant::now(), task));
    }

    pub fn start_run_backup(&mut self) {
        if self.is_busy() {
            return;
        }
        if self.backup_ui.target_volume_dirty {
            self.recompute_cross_volume();
        }
        self.invalidate_plan_if_stale();
        let backend = self.backend;
        let reporter = GuiReporter::new(self.tx.clone(), Arc::clone(&self.progress));
        // 计划一次性消费：执行后必须消耗 job_id，避免再次点击或取消后重试复用旧 job_id 导致目录冲突或快照过期
        let existing_plan = self.backup_ui.planned.take();
        self.backup_ui.plan_signature = None;
        let req_opt = if existing_plan.is_some() {
            None
        } else {
            match self.build_backup_request() {
                Ok(r) => Some(r),
                Err(err) => {
                    self.backup_ui.last_error = Some(err.to_string());
                    return;
                }
            }
        };
        self.backup_ui.last_error = None;
        self.backup_ui.notice_msg = None;
        self.backup_ui.last_summary = None;
        self.reset_progress_snapshot();

        let task = BackgroundTask::spawn_arc(move |cancel| {
            let plan = match existing_plan {
                Some(p) => p,
                None => backend.plan_backup(req_opt.as_ref().unwrap(), &cancel, &reporter)?,
            };
            let summary = backend.run_backup(&plan, &cancel, &reporter)?;
            Ok(ExecutionResult::BackupDone(Box::new(summary)))
        });
        self.active_task = Some((TaskKind::RunBackup, Instant::now(), task));
    }

    pub fn start_refresh_history(&mut self) {
        if self.is_busy() {
            return;
        }
        let target = self.history_ui.target_dir_text.trim().to_string();
        if target.is_empty() {
            self.history_ui.last_error = Some("请先选择要查看的目标盘备份目录".into());
            return;
        }
        self.history_ui.last_error = None;
        self.history_ui.notice_msg = None;
        self.reset_progress_snapshot();
        let backend = self.backend;
        // 刷新历史可能执行崩溃恢复（补写 receipt.json / 清理孤儿 .part），故不 detach，关窗时安全 join
        let task = BackgroundTask::spawn(move |cancel| {
            let list = backend.list_history(Path::new(&target), cancel)?;
            Ok(ExecutionResult::HistoryLoaded(list))
        });
        self.active_task = Some((TaskKind::RefreshHistory, Instant::now(), task));
    }

    pub fn start_verify(
        &mut self,
        target: PathBuf,
        mode: VerifyMode,
        receipt: Option<JobReceipt>,
        run_bandizip: bool,
        from_history: bool,
    ) {
        if self.is_busy() {
            return;
        }
        if from_history {
            self.history_ui.last_error = None;
            self.history_ui.last_verify = None;
        } else {
            self.verify_ui.last_error = None;
            self.verify_ui.reports.clear();
        }
        self.reset_progress_snapshot();
        let backend = self.backend;
        let bz = self.bandizip.clone();
        let reporter = GuiReporter::new(self.tx.clone(), Arc::clone(&self.progress));
        // 目录校验可能触发崩溃恢复写收据，且支持高频取消响应，不 detach 以避免关窗残留临时元数据
        let task = BackgroundTask::spawn(move |cancel| {
            let reports = backend.verify_target(
                &target,
                mode,
                receipt.as_ref(),
                run_bandizip,
                bz.as_ref(),
                cancel,
                &reporter,
            )?;
            Ok(ExecutionResult::Verified {
                from_history,
                reports,
            })
        });
        self.active_task = Some((TaskKind::VerifyArchive, Instant::now(), task));
    }

    pub fn start_restore(&mut self, archive_path: PathBuf, destination_dir: PathBuf) {
        if self.is_busy() {
            return;
        }
        self.history_ui.last_error = None;
        self.history_ui.last_restore = None;
        self.reset_progress_snapshot();
        let backend = self.backend;
        let reporter = GuiReporter::new(self.tx.clone(), Arc::clone(&self.progress));
        let task = BackgroundTask::spawn(move |cancel| {
            let sum = backend.restore(
                &RestoreRequest {
                    archive_path,
                    destination_dir,
                },
                cancel,
                &reporter,
            )?;
            Ok(ExecutionResult::Restored(Box::new(sum)))
        });
        self.active_task = Some((TaskKind::RestoreArchive, Instant::now(), task));
    }

    pub fn bandizip_gui_available(&self) -> bool {
        self.bandizip.as_ref().is_some_and(|b| b.gui_exe.is_some())
    }

    pub fn bandizip_cli_available(&self) -> bool {
        self.bandizip.as_ref().is_some_and(|b| b.cli_exe.is_some())
    }

    pub fn open_with_bandizip(&mut self, archive_path: &Path) {
        let Some(ref bz) = self.bandizip else {
            self.push_log(LogLevel::Warn, "未检测到 Bandizip.exe");
            return;
        };
        match self.backend.open_in_bandizip(bz, archive_path) {
            Ok(msg) => {
                self.push_log(LogLevel::Ok, msg.clone());
                match self.view {
                    View::Backup => self.backup_ui.notice_msg = Some(msg),
                    View::History => self.history_ui.notice_msg = Some(msg),
                    View::Verify => self.verify_ui.notice_msg = Some(msg),
                    View::Settings => {}
                }
            }
            Err(err) => {
                let msg = format!("调用 Bandizip 打开失败：{err}");
                self.push_log(LogLevel::Error, msg.clone());
                self.backup_ui.last_error = Some(msg);
            }
        }
    }

    pub fn pump(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::Log { level, msg } => self.push_log(level, msg),
            }
        }

        let finished = self
            .active_task
            .as_ref()
            .is_some_and(|(_, _, t)| t.is_finished());
        if finished {
            if let Some((kind, _, mut task)) = self.active_task.take() {
                if let Ok(mut p) = self.progress.lock() {
                    p.active = false;
                }
                match task.take_outcome() {
                    Some(TaskOutcome::Done(result)) => match result {
                        ExecutionResult::Planned(plan, sig) => {
                            if sig == self.current_backup_signature() {
                                self.backup_ui.planned = Some(*plan);
                                self.backup_ui.plan_signature = Some(sig);
                            }
                        }
                        ExecutionResult::BackupDone(summary) => {
                            if summary.outcome == ArchiveOutcome::Completed {
                                self.push_log(
                                    LogLevel::Ok,
                                    format!(
                                        "打包备份完成：{} 个压缩包，{} 文件",
                                        summary.jobs.len(),
                                        summary.total_files
                                    ),
                                );
                                self.history_ui.loaded = false;
                                if self.history_ui.target_dir_text.trim().is_empty() {
                                    self.history_ui.target_dir_text =
                                        self.backup_ui.target_dir_text.clone();
                                }
                            } else {
                                self.push_log(
                                    LogLevel::Warn,
                                    "打包备份已安全取消，暂存 .part 已清理，源文件未改动",
                                );
                            }
                            self.backup_ui.last_summary = Some(*summary);
                        }
                        ExecutionResult::HistoryLoaded(records) => {
                            self.history_ui.records = records;
                            self.history_ui.loaded = true;
                        }
                        ExecutionResult::Verified {
                            from_history,
                            reports,
                        } => {
                            if from_history {
                                self.history_ui.last_verify = reports.into_iter().next();
                            } else {
                                self.verify_ui.reports = reports;
                            }
                        }
                        ExecutionResult::Restored(summary) => {
                            self.push_log(
                                LogLevel::Ok,
                                format!(
                                    "安全还原完成：{} 文件全部通过 SHA-256 落盘复验",
                                    summary.sha256_verified
                                ),
                            );
                            self.history_ui.last_restore = Some(*summary);
                        }
                    },
                    Some(TaskOutcome::Failed(err)) => {
                        self.push_log(LogLevel::Error, format!("{}失败：{err}", kind.label()));
                        match kind {
                            TaskKind::PlanBackup | TaskKind::RunBackup => {
                                self.backup_ui.last_error = Some(err);
                            }
                            TaskKind::RefreshHistory | TaskKind::RestoreArchive => {
                                self.history_ui.last_error = Some(err);
                            }
                            TaskKind::VerifyArchive => {
                                self.verify_ui.last_error = Some(err);
                                self.history_ui.last_error = self.verify_ui.last_error.clone();
                            }
                        }
                    }
                    None => {}
                }
            }
        }

        if self.is_busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(60));
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.is_busy() {
            return;
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            if let Some(path) = f.path {
                if self.view == View::Verify {
                    self.verify_ui.target_path_text = path.display().to_string();
                } else {
                    self.view = View::Backup;
                    self.add_source_path(path);
                }
            }
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested && !self.allow_close {
            let write_busy = self
                .active_task
                .as_ref()
                .is_some_and(|(k, _, _)| k.is_write_task());
            if write_busy {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_confirm_open = true;
            }
        }
        if self.close_confirm_open {
            egui::Window::new("正在执行写入任务")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("当前有打包或安全还原任务正在进行中。");
                    ui.label("选择「安全取消并关闭」将等待暂存 .part 彻底清理后再退出，绝不留下半截文件。");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.add(theme::btn_secondary("继续运行")).clicked() {
                            self.close_confirm_open = false;
                        }
                        if ui.add(theme::btn_danger("安全取消并关闭")).clicked() {
                            self.request_cancel();
                            self.allow_close = true;
                            self.close_confirm_open = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                });
        }
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::default()
                    .fill(theme::CARD)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ctx, |ui| {
                if let Some((kind, started, task)) = &self.active_task {
                    let elapsed = started.elapsed().as_secs();
                    let snap = self.progress.lock().ok().and_then(|p| p.snapshot.clone());
                    let phase_text = snap
                        .as_ref()
                        .map(|s| s.phase.label())
                        .unwrap_or(kind.label());
                    let cancelling = task.cancel_requested();
                    let cancel_label = if cancelling {
                        "正在安全取消并清理 .part…"
                    } else {
                        "安全取消"
                    };
                    let mut cancel_clicked = false;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!cancelling, theme::btn_danger(cancel_label))
                            .clicked()
                        {
                            cancel_clicked = true;
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            theme::badge(ui, phase_text, theme::PRIMARY, Color32::WHITE);
                            ui.label(
                                egui::RichText::new(format!("耗时 {}s", elapsed))
                                    .size(12.0)
                                    .color(theme::TEXT_MUTED),
                            );
                            if let Some(s) = snap {
                                if s.source_bytes_total > 0 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "源 {} / {} · 包体 {} · 压缩率 {}",
                                            util::fmt_bytes(s.source_bytes_read),
                                            util::fmt_bytes(s.source_bytes_total),
                                            util::fmt_bytes(s.archive_bytes_written),
                                            util::fmt_compression_ratio(
                                                s.archive_bytes_written,
                                                s.source_bytes_read
                                            )
                                        ))
                                        .size(12.0)
                                        .color(theme::TEXT_BODY),
                                    );
                                }
                            }
                        });
                    });
                    if cancel_clicked {
                        self.request_cancel();
                    }
                } else {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.bandizip_gui_available() {
                            theme::badge(
                                ui,
                                "Bandizip 已联动",
                                theme::PRIMARY_SOFT,
                                theme::PRIMARY,
                            );
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            theme::badge(ui, "就绪", theme::OK, Color32::WHITE);
                            ui.label(
                                egui::RichText::new(
                                    "纯 Rust 单文件内核 · 源文件 100% 只读 · 强制跨盘原子发布",
                                )
                                .size(12.0)
                                .color(theme::TEXT_MUTED),
                            );
                        });
                    });
                }
            });
    }

    pub fn render(&mut self, ctx: &egui::Context) {
        self.pump(ctx);
        self.handle_dropped_files(ctx);
        self.handle_close_request(ctx);

        self.status_bar(ctx);

        let nav_width = if ctx.screen_rect().width() < 760.0 {
            136.0
        } else {
            188.0
        };
        egui::SidePanel::left("nav_rail")
            .resizable(false)
            .exact_width(nav_width)
            .frame(
                egui::Frame::default()
                    .fill(theme::CARD)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER))
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                ui.label(
                    egui::RichText::new("bftool v2")
                        .font(theme::h1_font())
                        .color(theme::TEXT_TITLE),
                );
                ui.label(
                    egui::RichText::new("跨盘原子压缩备份")
                        .size(11.5)
                        .color(theme::TEXT_MUTED),
                );
                ui.add_space(12.0);

                for view in View::PRIMARY {
                    let selected = self.view == view;
                    let fill = if selected {
                        theme::PRIMARY_SOFT
                    } else {
                        Color32::TRANSPARENT
                    };
                    let stroke = if selected {
                        egui::Stroke::new(1.0_f32, theme::PRIMARY_BORDER)
                    } else {
                        egui::Stroke::NONE
                    };
                    let text_color = if selected {
                        theme::PRIMARY
                    } else {
                        theme::TEXT_BODY
                    };
                    let btn = egui::Button::new(
                        egui::RichText::new(view.label())
                            .size(13.5)
                            .color(text_color),
                    )
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(theme::RADIUS)
                    .min_size(egui::vec2(ui.available_width(), 34.0));
                    if ui.add(btn).clicked() {
                        self.view = view;
                        if view == View::History
                            && !self.history_ui.loaded
                            && !self.history_ui.target_dir_text.trim().is_empty()
                            && !self.is_busy()
                        {
                            self.start_refresh_history();
                        }
                    }
                    ui.add_space(4.0);
                }

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new("本地可用物理卷")
                        .font(theme::subtitle_font())
                        .color(theme::TEXT_TITLE),
                );
                ui.add_space(4.0);
                for v in &self.mounted_volumes {
                    ui.horizontal(|ui| {
                        theme::badge(ui, &v.display_drive, theme::TRACK, theme::TEXT_TITLE);
                        ui.label(
                            egui::RichText::new(format!("剩 {}", util::fmt_gb(v.free_bytes)))
                                .size(11.0)
                                .color(theme::TEXT_MUTED),
                        );
                    });
                }
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::default()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("main_scroll", self.view))
                    .show(ui, |ui| match self.view {
                        View::Backup => views::backup::ui(self, ui),
                        View::History => views::history::ui(self, ui),
                        View::Verify => views::verify::ui(self, ui),
                        View::Settings => views::settings::ui(self, ui),
                    });
            });

        if let Some(mut runner) = self.screenshot_runner.take() {
            runner.step(self, ctx);
            self.screenshot_runner = Some(runner);
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render(ctx);
    }
}

impl SettingsUiState {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            default_target_dir: cfg
                .default_target_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            default_format: cfg.default_format,
            default_level: cfg.default_level,
            default_zip_codec: cfg.default_zip_codec,
            default_layout: cfg.default_layout,
            name_prefix: cfg.name_prefix.clone(),
            smart_store_bypass: cfg.smart_store_bypass,
            zstd_threads_text: cfg.zstd_threads.to_string(),
            bandizip_path: cfg
                .bandizip_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            external_bandizip_verify: cfg.external_bandizip_verify,
            status_msg: None,
        }
    }

    pub fn to_config(&self) -> anyhow::Result<Config> {
        let zstd_threads: u32 = self
            .zstd_threads_text
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("Zstd 线程数必须是非负整数（0 表示自动）"))?;
        let mut cfg = Config {
            default_target_dir: (!self.default_target_dir.trim().is_empty())
                .then(|| PathBuf::from(self.default_target_dir.trim())),
            default_format: self.default_format,
            default_level: self.default_level,
            default_zip_codec: self.default_zip_codec,
            default_layout: self.default_layout,
            name_prefix: self.name_prefix.clone(),
            smart_store_bypass: self.smart_store_bypass,
            zstd_threads,
            bandizip_path: (!self.bandizip_path.trim().is_empty())
                .then(|| PathBuf::from(self.bandizip_path.trim())),
            external_bandizip_verify: self.external_bandizip_verify,
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

pub fn save_settings(app: &mut App, target: SaveTarget) {
    match app.settings_ui.to_config() {
        Ok(cfg) => match app.backend.save_config(&cfg, &target) {
            Ok(saved_path) => {
                app.cfg = cfg.clone();
                app.cfg_source = ConfigSource::Explicit(saved_path.clone());
                app.bandizip = app
                    .backend
                    .detect_bandizip(app.cfg.bandizip_path.as_deref());
                app.backup_ui.format = cfg.default_format;
                app.backup_ui.level = cfg.default_level;
                app.backup_ui.zip_codec = cfg.default_zip_codec;
                app.backup_ui.layout = cfg.default_layout;
                app.backup_ui.name_prefix = cfg.name_prefix;
                app.backup_ui.smart_store_bypass = cfg.smart_store_bypass;
                app.backup_ui.run_bandizip_test = cfg.external_bandizip_verify;
                app.invalidate_plan_if_stale();
                app.settings_ui.status_msg =
                    Some((true, format!("配置已原子保存到：{}", saved_path.display())));
            }
            Err(err) => {
                app.settings_ui.status_msg = Some((false, format!("保存配置失败：{err}")));
            }
        },
        Err(err) => {
            app.settings_ui.status_msg = Some((false, format!("配置校验失败：{err}")));
        }
    }
}
