//! GUI 后台任务。工作线程通过 JoinHandle 返回结果，UI 轮询完成状态并取走一次结果。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

#[derive(Debug)]
pub enum TaskOutcome<T> {
    Done(T),
    Failed(String),
}

pub struct BackgroundTask<T> {
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<TaskOutcome<T>>>,
    detach_on_drop: bool,
}

impl<T: Send + 'static> BackgroundTask<T> {
    pub fn spawn_arc<F>(f: F) -> Self
    where
        F: FnOnce(Arc<AtomicBool>) -> anyhow::Result<T> + Send + 'static,
    {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || match f(flag) {
            Ok(value) => TaskOutcome::Done(value),
            Err(err) => TaskOutcome::Failed(format!("{err:#}")),
        });
        Self {
            cancel,
            handle: Some(handle),
            detach_on_drop: false,
        }
    }

    pub fn spawn<F>(f: F) -> Self
    where
        F: FnOnce(&AtomicBool) -> anyhow::Result<T> + Send + 'static,
    {
        Self::spawn_arc(move |cancel| f(&cancel))
    }

    /// 仅用于不写盘的预览，允许关窗时跳过等待阻塞的读取操作。
    pub fn detachable(mut self) -> Self {
        self.detach_on_drop = true;
        self
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// UI 应在 is_finished 返回 true 后调用，避免阻塞。
    pub fn take_outcome(&mut self) -> Option<TaskOutcome<T>> {
        let handle = self.handle.take()?;
        Some(
            handle
                .join()
                .unwrap_or_else(|_| TaskOutcome::Failed("后台任务崩溃（内部错误）".into())),
        )
    }
}

impl<T> Drop for BackgroundTask<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        // 写任务必须等工作线程完成取消清理后才能退出。
        if !self.detach_on_drop {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain<T: Send + 'static>(mut t: BackgroundTask<T>) -> TaskOutcome<T> {
        while !t.is_finished() {
            std::thread::yield_now();
        }
        t.take_outcome().unwrap()
    }

    #[test]
    fn task_runs_to_done() {
        let t = BackgroundTask::spawn(|_cancel| Ok("完成 3 项".to_string()));
        assert!(matches!(drain(t), TaskOutcome::Done(s) if s == "完成 3 项"));
    }

    #[test]
    fn arc_task_delivers_result_only_once() {
        let mut task = BackgroundTask::spawn_arc(Ok);
        let Some(TaskOutcome::Done(flag)) = task.take_outcome() else {
            panic!("缺少任务结果");
        };
        task.request_cancel();
        assert!(flag.load(Ordering::Acquire));
        assert!(task.is_finished());
        assert!(task.take_outcome().is_none());
    }

    #[test]
    fn task_reports_failure() {
        let t = BackgroundTask::spawn(|_cancel| anyhow::bail!("炸了"));
        assert!(matches!(drain::<String>(t), TaskOutcome::Failed(e) if e.contains("炸了")));
    }

    #[test]
    fn task_carries_non_string_result() {
        // 泛型:Done 可携带任意 Send 类型(这里 Vec<u32> 模拟结构化结果如 ArchivePlan)。
        let t = BackgroundTask::spawn(|_cancel| Ok(vec![1u32, 2, 3]));
        assert!(matches!(drain(t), TaskOutcome::Done(v) if v == vec![1, 2, 3]));
    }

    #[test]
    fn task_panic_maps_to_failed() {
        // 工作线程崩溃时返回失败，UI 仍可结束任务。
        // 临时静默 panic hook,避免测试输出里出现吓人的 backtrace。
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let t = BackgroundTask::<String>::spawn(|_cancel| panic!("boom"));
        let outcome = drain::<String>(t);
        std::panic::set_hook(prev);
        assert!(matches!(outcome, TaskOutcome::Failed(_)));
    }

    // ── review-r3 round3:只读任务 detachable() 后 Drop 不得 join 阻塞(否则关窗挂死)──
    #[test]
    fn detachable_task_drop_does_not_join() {
        // 任务阻塞等待一个永不到来的信号(模拟卡在慢速网络盘的阻塞读),且忽略 cancel。
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let t = BackgroundTask::spawn(move |_cancel| {
            let _ = rx.recv(); // 阻塞,直到 tx 被 drop 才返回 Err
            Ok("done".to_string())
        })
        .detachable();
        // 若 Drop 仍 join,这里会永久阻塞(测试挂死);detachable → 立即返回。
        drop(t);
        // 能走到这里即证明 Drop 未 join 阻塞。释放 tx 让被 detach 的线程收尾。
        drop(tx);
    }

    #[test]
    fn cancel_flag_visible_to_closure() {
        let t = BackgroundTask::spawn(|cancel| {
            while !cancel.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            Ok("已响应取消".to_string())
        });
        assert!(!t.cancel_requested());
        t.request_cancel();
        assert!(t.cancel_requested());
        assert!(matches!(drain(t), TaskOutcome::Done(_)));
    }

    #[test]
    fn write_task_drop_waits_for_cancelled_worker_cleanup() {
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        let task = BackgroundTask::spawn(move |cancel| {
            while !cancel.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            worker_finished.store(true, Ordering::Release);
            Ok(())
        });
        drop(task);
        assert!(
            finished.load(Ordering::Acquire),
            "write worker must finish before Drop returns"
        );
    }
}
