//! 与界面解耦的报告与实时进度接口。
//!
//! `bftool-core` 永远不直接 `println!`；所有日志与结构化压缩/校验/还原进度通过
//! [`Reporter`] 通知调用方（CLI / GUI）。

/// 日志级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogLevel {
    Info,
    Ok,
    Warn,
    Error,
    Action,
}

/// 压缩备份 / 校验 / 还原的实时执行阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArchivePhase {
    Scanning,
    Packing,
    VerifyingStage,
    Publishing,
    VerifyingArchive,
    Restoring,
    Completed,
    Cancelled,
}

impl ArchivePhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Scanning => "扫描中",
            Self::Packing => "压缩写入中",
            Self::VerifyingStage => "落盘回读校验中",
            Self::Publishing => "原子发布中",
            Self::VerifyingArchive => "完整性校验中",
            Self::Restoring => "安全还原中",
            Self::Completed => "已完成",
            Self::Cancelled => "已安全取消",
        }
    }
}

/// 供 GUI / CLI 实时渲染的结构化压缩进度快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveProgressSnapshot {
    pub phase: ArchivePhase,
    pub current_file: String,
    pub files_done: u64,
    pub files_total: u64,
    pub source_bytes_read: u64,
    pub source_bytes_total: u64,
    pub archive_bytes_written: u64,
}

impl Default for ArchiveProgressSnapshot {
    fn default() -> Self {
        Self {
            phase: ArchivePhase::Scanning,
            current_file: String::new(),
            files_done: 0,
            files_total: 0,
            source_bytes_read: 0,
            source_bytes_total: 0,
            archive_bytes_written: 0,
        }
    }
}

impl ArchiveProgressSnapshot {
    /// 实时压缩后体积占比（0.0..=2.0+）；已读源字节为 0 时返回 `None`。
    pub fn compression_ratio(&self) -> Option<f64> {
        if self.source_bytes_read == 0 {
            None
        } else {
            Some(self.archive_bytes_written as f64 / self.source_bytes_read as f64)
        }
    }
}

/// 字节量进度句柄。
pub trait ProgressHandle: Send {
    fn inc(&mut self, delta: u64);
    fn finish(&mut self);
}

/// 报告接口（CLI 与 GUI 各自实现）。
pub trait Reporter: Send + Sync {
    fn log(&self, level: LogLevel, msg: &str);

    fn info(&self, msg: &str) {
        self.log(LogLevel::Info, msg);
    }
    fn ok(&self, msg: &str) {
        self.log(LogLevel::Ok, msg);
    }
    fn warn(&self, msg: &str) {
        self.log(LogLevel::Warn, msg);
    }
    fn error(&self, msg: &str) {
        self.log(LogLevel::Error, msg);
    }
    fn action(&self, msg: &str) {
        self.log(LogLevel::Action, msg);
    }

    fn progress_bytes(&self, label: &str, total: u64) -> Box<dyn ProgressHandle>;

    /// 结构化阶段与实时压缩进度回调（默认空实现）。
    fn on_archive_progress(&self, _snapshot: &ArchiveProgressSnapshot) {}
}

/// 静默 Reporter（用于测试与无界面后台调用）。
pub struct NoopReporter;

struct NoopProgress;
impl ProgressHandle for NoopProgress {
    fn inc(&mut self, _delta: u64) {}
    fn finish(&mut self) {}
}

impl Reporter for NoopReporter {
    fn log(&self, _level: LogLevel, _msg: &str) {}
    fn progress_bytes(&self, _label: &str, _total: u64) -> Box<dyn ProgressHandle> {
        Box::new(NoopProgress)
    }
}
