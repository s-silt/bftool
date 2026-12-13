//! v2 纯 Rust GUI 核心交互与 Live 端到端验收测试：
//! 1. 跨盘状态横幅（同盘醒目阻断 vs 跨盘就绪）
//! 2. 每文件夹独立“包含子文件夹”与后缀筛选修改立即使旧预览失效
//! 3. 重复点击防重入与运行中自由切页保持
//! 4. 安全取消二阶段过渡（请求取消中 -> 已取消清理）
//! 5. 写入任务进行中拦截窗口关闭并弹出确认对话框
//! 6. Live 后端真实流式打包 → 历史读取 → Fast/Deep 校验 → 安全还原端到端闭环（源文件 100% 只读）

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bftool_core::archive_backup::{
    ArchiveFormat, ArchiveOutcome, CompressionPreset, PackageLayout, VerifyMode,
};
use bftool_gui::app::{App, CrossVolumeBanner, TaskKind, View};
use bftool_gui::backend::Backend;
use eframe::egui;

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("bftool_gui_test_{tag}_{}_{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp workspace");
        Self { root }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn demo_fixture() -> (App, egui::Context) {
    let ctx = egui::Context::default();
    let app = App::build_headless(&ctx, Backend::Demo);
    (app, ctx)
}

fn wait_idle(app: &mut App, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.is_busy() && Instant::now() < deadline {
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.render(ctx));
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.render(ctx));
    assert!(!app.is_busy(), "后台任务未在 15s 内收敛");
}

#[test]
fn cross_volume_banner_blocks_same_volume_and_allows_cross_volume() {
    let (mut app, _ctx) = demo_fixture();
    // 初始 Demo：C:\Synthetic\演示项目 -> E:\Backups（跨盘就绪）
    assert!(matches!(
        app.backup_ui.cross_volume_banner,
        CrossVolumeBanner::Ready(_)
    ));
    assert!(!app.backup_ui.sources[0].same_volume_as_target);

    // 切换目标为 C:\SameDiskBackups -> 必须立即标记同盘并阻断！
    app.set_target_dir(PathBuf::from(r"C:\SameDiskBackups"));
    assert!(
        matches!(app.backup_ui.cross_volume_banner, CrossVolumeBanner::Blocked(ref m) if m.contains("同盘")),
        "源和目标在同一物理卷时必须阻断：{:?}",
        app.backup_ui.cross_volume_banner
    );
    assert!(app.backup_ui.sources[0].same_volume_as_target);

    // 切回另一物理盘 E:\Backups -> 恢复跨盘就绪
    app.set_target_dir(PathBuf::from(r"E:\Backups"));
    assert!(matches!(
        app.backup_ui.cross_volume_banner,
        CrossVolumeBanner::Ready(_)
    ));
    assert!(!app.backup_ui.sources[0].same_volume_as_target);
}

#[test]
fn changing_per_folder_filter_or_options_invalidates_stale_plan() {
    let (mut app, ctx) = demo_fixture();

    let refresh_plan = |app: &mut App| {
        app.start_plan_backup();
        wait_idle(app, &ctx);
        assert!(app.backup_ui.planned.is_some(), "扫描预览应成功");
    };

    // 1. 修改单个文件夹的「包含子文件夹」开关 -> 旧预览必须立即失效
    refresh_plan(&mut app);
    app.backup_ui.sources[0].recursive = false;
    app.invalidate_plan_if_stale();
    assert!(app.backup_ui.planned.is_none());

    // 2. 修改单个文件夹的后缀筛选 -> 旧预览必须立即失效
    refresh_plan(&mut app);
    app.backup_ui.sources[0].extensions_text = "rs, md".into();
    app.invalidate_plan_if_stale();
    assert!(app.backup_ui.planned.is_none());

    // 3. 修改「含无后缀文件」开关 -> 旧预览必须立即失效
    refresh_plan(&mut app);
    app.backup_ui.sources[0].include_extensionless = false;
    app.invalidate_plan_if_stale();
    assert!(app.backup_ui.planned.is_none());

    // 4. 修改打包格式 / 档位 / 布局 / Bandizip 交叉验包开关 -> 旧预览必须立即失效
    refresh_plan(&mut app);
    app.backup_ui.format = ArchiveFormat::TarZst;
    app.invalidate_plan_if_stale();
    assert!(app.backup_ui.planned.is_none());

    refresh_plan(&mut app);
    app.backup_ui.layout = PackageLayout::PerSourceArchive;
    app.invalidate_plan_if_stale();
    assert!(app.backup_ui.planned.is_none());

    refresh_plan(&mut app);
    app.backup_ui.run_bandizip_test = !app.backup_ui.run_bandizip_test;
    app.invalidate_plan_if_stale();
    assert!(app.backup_ui.planned.is_none());

    // 5. 修改目标目录 -> 旧预览必须立即失效
    refresh_plan(&mut app);
    app.set_target_dir(PathBuf::from(r"E:\AnotherBackups"));
    assert!(app.backup_ui.planned.is_none());
}

#[test]
fn reentry_guard_tab_switching_and_two_phase_cancel() {
    let (mut app, ctx) = demo_fixture();

    app.start_run_backup();
    assert_eq!(app.active_task_kind(), Some(TaskKind::RunBackup));
    assert!(!app.cancel_requested());

    // 重复触发任何后台动作均被全局忙态拦截
    app.start_plan_backup();
    app.start_refresh_history();
    assert_eq!(
        app.active_task_kind(),
        Some(TaskKind::RunBackup),
        "运行中不得被其他动作抢占或重入"
    );

    // 自由切页到四个主界面，均不中断正在执行的打包任务
    for view in [View::History, View::Verify, View::Settings, View::Backup] {
        app.view = view;
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.render(ctx));
        assert!(app.is_busy(), "切页到 {:?} 不得中断后台任务", view);
    }

    // 二阶段取消：先进入 cancel_requested() == true，随后收敛为 Cancelled
    app.request_cancel();
    assert!(app.cancel_requested());
    wait_idle(&mut app, &ctx);
    assert!(!app.cancel_requested());
    assert_eq!(
        app.backup_ui.last_summary.as_ref().map(|s| s.outcome),
        Some(ArchiveOutcome::Cancelled)
    );
}

#[test]
fn close_request_intercepted_only_during_write_task() {
    let (mut app, ctx) = demo_fixture();

    // 空闲时请求关闭不会弹窗阻断
    let mut idle_input = egui::RawInput::default();
    idle_input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let _ = ctx.run(idle_input, |ctx| app.render(ctx));
    assert!(!app.close_confirm_open, "空闲时关窗不应弹窗");

    // 写任务运行中请求关闭必须拦截并弹出确认框
    app.start_run_backup();
    let mut busy_input = egui::RawInput::default();
    busy_input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let _ = ctx.run(busy_input, |ctx| app.render(ctx));
    assert!(
        app.close_confirm_open,
        "写入任务进行中关闭窗口必须触发确认弹窗"
    );

    app.request_cancel();
    wait_idle(&mut app, &ctx);
}

#[test]
fn live_backend_end_to_end_pack_history_verify_and_restore() {
    let ws = TempWorkspace::new("live_e2e");
    let src = ws.root.join("中文项目源");
    let sub = src.join("子目录");
    let target = ws.root.join("目标备份盘");
    let restore_dir = ws.root.join("安全还原目录");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&restore_dir).unwrap();

    let payload_a = "纯 Rust 跨盘原子备份测试内容 — UTF-8 中文完好\n".repeat(120);
    let payload_b = vec![0xABu8; 4096];
    fs::write(src.join("说明文档.txt"), &payload_a).unwrap();
    fs::write(sub.join("跳过图片.png"), &payload_b).unwrap();

    let ctx = egui::Context::default();
    let mut app = App::build_headless(&ctx, Backend::Live);
    // 合成 tempdir 同盘，先验证默认阻断，再仅在测试中显式打开 allow_same_volume_override
    app.add_source_path(src.clone());
    app.set_target_dir(target.clone());
    assert!(
        matches!(
            app.backup_ui.cross_volume_banner,
            CrossVolumeBanner::Blocked(_)
        ),
        "Live 后端同盘目录必须默认阻断"
    );

    app.backup_ui.allow_same_volume_override = true;
    app.backup_ui.format = ArchiveFormat::Zip;
    app.backup_ui.level = CompressionPreset::Balanced;
    app.backup_ui.name_prefix = "gui_live".into();
    app.backup_ui.sources[0].recursive = true;
    app.backup_ui.sources[0].extensions_text = "txt, png".into();
    app.recompute_cross_volume();
    assert!(matches!(
        app.backup_ui.cross_volume_banner,
        CrossVolumeBanner::Ready(_)
    ));

    // 1. 扫描预览 + 连续两次执行流式打包备份（M1 回归：已执行计划必须一次性消费，第二次点击不得复用旧 job_id 冲突）
    app.start_plan_backup();
    wait_idle(&mut app, &ctx);
    assert_eq!(app.backup_ui.planned.as_ref().unwrap().total_files, 2);

    app.start_run_backup();
    assert!(
        app.backup_ui.planned.is_none(),
        "执行启动后应立即消费 planned，防止下次复用旧 job_id"
    );
    wait_idle(&mut app, &ctx);
    let summary = app
        .backup_ui
        .last_summary
        .as_ref()
        .expect("Live 第一次打包应产出摘要");
    assert_eq!(summary.outcome, ArchiveOutcome::Completed);
    assert_eq!(summary.total_files, 2);
    let published = summary.jobs[0]
        .published_path
        .clone()
        .expect("应产出已发布压缩包路径");
    assert!(published.is_file());

    // 紧接着直接再次点击打包（不重新点扫描预览）：必须自动重规划新 job_id 并 KeepBoth 再次成功发布
    app.start_run_backup();
    wait_idle(&mut app, &ctx);
    let summary2 = app
        .backup_ui
        .last_summary
        .as_ref()
        .expect("Live 第二次连续打包应产出摘要");
    assert_eq!(summary2.outcome, ArchiveOutcome::Completed);
    let published2 = summary2.jobs[0]
        .published_path
        .clone()
        .expect("第二次打包应产出新包路径");
    assert!(published2.is_file());
    assert_ne!(
        published, published2,
        "两次连续备份应分别 KeepBoth 保留两份"
    );

    // 2. 历史列表加载（应列出两次备份记录）
    app.history_ui.target_dir_text = target.display().to_string();
    app.start_refresh_history();
    wait_idle(&mut app, &ctx);
    assert_eq!(app.history_ui.records.len(), 2);
    let rec = app.history_ui.records[0].clone();
    assert!(rec.archive_exists);

    // 3. 完整性校验（Fast 与 Deep）
    app.start_verify(
        rec.archive_path.clone(),
        VerifyMode::Fast,
        rec.receipt.clone(),
        false,
        true,
    );
    wait_idle(&mut app, &ctx);
    assert!(app.history_ui.last_verify.as_ref().unwrap().ok);

    app.start_verify(published.clone(), VerifyMode::Deep, None, false, false);
    wait_idle(&mut app, &ctx);
    assert_eq!(app.verify_ui.reports.len(), 1);
    assert!(app.verify_ui.reports[0].ok);
    assert_eq!(app.verify_ui.reports[0].files_checked, 2);

    // 4. 安全还原并比对字节，同时确认源文件 100% 原地保留未改动
    app.start_restore(published, restore_dir.clone());
    wait_idle(&mut app, &ctx);
    let rest = app
        .history_ui
        .last_restore
        .as_ref()
        .expect("Live 安全还原应产出摘要");
    assert_eq!(rest.files_restored, 2);
    assert_eq!(rest.sha256_verified, 2);
    assert_eq!(
        fs::read_to_string(restore_dir.join("中文项目源/说明文档.txt")).unwrap(),
        payload_a
    );
    assert_eq!(
        fs::read(restore_dir.join("中文项目源/子目录/跳过图片.png")).unwrap(),
        payload_b
    );
    assert_eq!(
        fs::read_to_string(src.join("说明文档.txt")).unwrap(),
        payload_a
    );
}
