//! 将 `bftool_core::reporter::Reporter` 渲染为终端日志与实时进度条。

use std::sync::Mutex;

use bftool_core::reporter::{
    ArchivePhase, ArchiveProgressSnapshot, LogLevel, ProgressHandle, Reporter,
};
use indicatif::{ProgressBar, ProgressStyle};

pub struct TerminalReporter {
    last_phase: Mutex<Option<ArchivePhase>>,
}

impl TerminalReporter {
    pub fn new() -> Self {
        Self {
            last_phase: Mutex::new(None),
        }
    }
}

impl Reporter for TerminalReporter {
    fn log(&self, level: LogLevel, msg: &str) {
        match level {
            LogLevel::Info => println!("[i] {msg}"),
            LogLevel::Ok => println!("[✓] {msg}"),
            LogLevel::Warn => eprintln!("[!] {msg}"),
            LogLevel::Error => eprintln!("[x] {msg}"),
            LogLevel::Action => println!("[>] {msg}"),
        }
    }

    fn progress_bytes(&self, label: &str, total: u64) -> Box<dyn ProgressHandle> {
        let pb = ProgressBar::new(total);
        if let Ok(style) = ProgressStyle::with_template(
            "{prefix:>10} [{bar:30.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, ETA {eta})",
        ) {
            pb.set_style(style.progress_chars("=> "));
        }
        pb.set_prefix(label.to_string());
        Box::new(IndicatifHandle(pb))
    }

    fn on_archive_progress(&self, snapshot: &ArchiveProgressSnapshot) {
        if let Ok(mut prev) = self.last_phase.lock() {
            if *prev != Some(snapshot.phase) {
                *prev = Some(snapshot.phase);
                if let Some(ratio) = snapshot.compression_ratio() {
                    println!(
                        "[>] 阶段：{} | 文件 {}/{} | 已写 {} B（压缩占比 {:.1}%）",
                        snapshot.phase.label(),
                        snapshot.files_done,
                        snapshot.files_total,
                        snapshot.archive_bytes_written,
                        ratio * 100.0
                    );
                } else {
                    println!(
                        "[>] 阶段：{} | {}",
                        snapshot.phase.label(),
                        snapshot.current_file
                    );
                }
            }
        }
    }
}

struct IndicatifHandle(ProgressBar);

impl ProgressHandle for IndicatifHandle {
    fn inc(&mut self, delta: u64) {
        self.0.inc(delta);
    }
    fn finish(&mut self) {
        self.0.finish_and_clear();
    }
}

impl Drop for IndicatifHandle {
    fn drop(&mut self) {
        self.0.finish_and_clear();
    }
}
