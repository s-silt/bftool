//! GuiReporter：将 `bftool-core` 的日志与结构化实时压缩进度桥接到 GUI 共享状态。

use std::sync::{mpsc::Sender, Arc, Mutex};

use bftool_core::reporter::{
    ArchivePhase, ArchiveProgressSnapshot, LogLevel, ProgressHandle, Reporter,
};

/// 投递给 UI 线程的离散日志事件。
#[derive(Debug, Clone)]
pub enum UiEvent {
    Log { level: LogLevel, msg: String },
}

/// 实时进度共享状态（UI 线程每帧无阻塞读取）。
#[derive(Debug, Default, Clone)]
pub struct ProgressState {
    pub label: String,
    pub total: u64,
    pub current: u64,
    pub active: bool,
    pub snapshot: Option<ArchiveProgressSnapshot>,
}

pub struct GuiReporter {
    tx: Mutex<Sender<UiEvent>>,
    progress: Arc<Mutex<ProgressState>>,
}

impl GuiReporter {
    pub fn new(tx: Sender<UiEvent>, progress: Arc<Mutex<ProgressState>>) -> Self {
        Self {
            tx: Mutex::new(tx),
            progress,
        }
    }
}

impl Reporter for GuiReporter {
    fn log(&self, level: LogLevel, msg: &str) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(UiEvent::Log {
                level,
                msg: msg.to_string(),
            });
        }
    }

    fn progress_bytes(&self, label: &str, total: u64) -> Box<dyn ProgressHandle> {
        if let Ok(mut p) = self.progress.lock() {
            p.label = label.to_string();
            p.total = total;
            p.current = 0;
            p.active = true;
        }
        Box::new(GuiProgress {
            progress: Arc::clone(&self.progress),
        })
    }

    fn on_archive_progress(&self, snapshot: &ArchiveProgressSnapshot) {
        if let Ok(mut p) = self.progress.lock() {
            p.label = if snapshot.current_file.is_empty() {
                snapshot.phase.label().to_string()
            } else {
                format!("{} · {}", snapshot.phase.label(), snapshot.current_file)
            };
            p.total = snapshot.source_bytes_total;
            p.current = snapshot.source_bytes_read;
            p.active = !matches!(
                snapshot.phase,
                ArchivePhase::Completed | ArchivePhase::Cancelled
            );
            p.snapshot = Some(snapshot.clone());
        }
    }
}

struct GuiProgress {
    progress: Arc<Mutex<ProgressState>>,
}

impl ProgressHandle for GuiProgress {
    fn inc(&mut self, delta: u64) {
        if let Ok(mut p) = self.progress.lock() {
            p.current = p.current.saturating_add(delta);
        }
    }
    fn finish(&mut self) {
        if let Ok(mut p) = self.progress.lock() {
            p.active = false;
            p.current = p.total;
        }
    }
}

impl Drop for GuiProgress {
    fn drop(&mut self) {
        if let Ok(mut p) = self.progress.lock() {
            p.active = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_events_flow_to_receiver() {
        let (tx, rx) = std::sync::mpsc::channel();
        let prog = Arc::new(Mutex::new(ProgressState::default()));
        let rep = GuiReporter::new(tx, prog);
        rep.info("hello");
        rep.error("boom");
        let got: Vec<UiEvent> = rx.try_iter().collect();
        assert_eq!(got.len(), 2);
        assert!(matches!(&got[0], UiEvent::Log { level: LogLevel::Info, msg } if msg == "hello"));
        assert!(matches!(&got[1], UiEvent::Log { level: LogLevel::Error, msg } if msg == "boom"));
    }

    #[test]
    fn archive_progress_snapshot_updates_ratio_and_phase() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let prog = Arc::new(Mutex::new(ProgressState::default()));
        let rep = GuiReporter::new(tx, Arc::clone(&prog));
        rep.on_archive_progress(&ArchiveProgressSnapshot {
            phase: ArchivePhase::Packing,
            current_file: "文档/报告.docx".into(),
            files_done: 3,
            files_total: 10,
            source_bytes_read: 1000,
            source_bytes_total: 2000,
            archive_bytes_written: 600,
        });
        let p = prog.lock().unwrap();
        assert!(p.active);
        assert_eq!(p.current, 1000);
        assert_eq!(p.total, 2000);
        let snap = p.snapshot.as_ref().unwrap();
        assert_eq!(snap.phase, ArchivePhase::Packing);
        assert!((snap.compression_ratio().unwrap() - 0.6).abs() < 1e-6);
    }

    #[test]
    fn progress_handle_drop_resets_active() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let prog = Arc::new(Mutex::new(ProgressState::default()));
        let rep = GuiReporter::new(tx, Arc::clone(&prog));
        {
            let mut h = rep.progress_bytes("X", 100);
            h.inc(10);
            assert!(prog.lock().unwrap().active);
        }
        assert!(!prog.lock().unwrap().active);
    }

    #[test]
    fn is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GuiReporter>();
    }
}
