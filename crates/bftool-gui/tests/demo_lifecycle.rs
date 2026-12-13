//! 纯 Rust v2 GUI 完整交互生命周期验收测试（合成 Demo 后端，绝不触碰真实卷）。
//! 覆盖：四大视图多分辨率/缩放渲染、扫描预览、跨盘打包、安全取消、历史刷新、Fast/Deep 校验、
//! 安全还原、Bandizip 按钮显隐联动、设置保存以及窗口关闭 Drop 安全收尾。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use bftool_core::archive_backup::{ArchiveOutcome, VerifyMode};
use bftool_gui::app::{App, CrossVolumeBanner, TaskKind, View};
use bftool_gui::backend::Backend;
use eframe::egui;

fn fixture() -> (App, egui::Context) {
    let ctx = egui::Context::default();
    let app = App::build_headless(&ctx, Backend::Demo);
    (app, ctx)
}

fn frame_sized(
    app: &mut App,
    ctx: &egui::Context,
    size: egui::Vec2,
    pixels_per_point: f32,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    assert_eq!(
        app.backend,
        Backend::Demo,
        "demo_lifecycle 严禁触碰 Live 后端"
    );
    ctx.set_pixels_per_point(pixels_per_point);
    ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..Default::default()
        },
        |ctx| app.render(ctx),
    )
}

fn frame(app: &mut App, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
    frame_sized(app, ctx, egui::vec2(1280.0, 1100.0), 1.0, events)
}

fn collect_visible_texts(output: &egui::FullOutput) -> Vec<String> {
    output
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
            _ => None,
        })
        .collect()
}

fn click(app: &mut App, ctx: &egui::Context, label: &str) {
    let output = frame(app, ctx, Vec::new());
    let pos = output
        .shapes
        .iter()
        .find_map(|s| match &s.shape {
            egui::epaint::Shape::Text(t) if t.galley.text().contains(label) => {
                let center = t.pos + t.galley.size() * 0.5;
                s.clip_rect.contains(center).then_some(center)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("未找到可见按钮文案：{label}"));
    for pressed in [true, false] {
        frame(
            app,
            ctx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
}

fn wait_idle(app: &mut App, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.is_busy() && Instant::now() < deadline {
        frame(app, ctx, Vec::new());
        std::thread::sleep(Duration::from_millis(8));
    }
    // 再泵一帧确保状态落地
    frame(app, ctx, Vec::new());
    assert!(!app.is_busy(), "合成后台任务未在 5s 内收敛");
}

#[test]
fn all_four_views_render_cleanly_across_viewports_and_dpi() {
    let (mut app, ctx) = fixture();
    let cases = [
        (egui::vec2(1180.0, 800.0), 1.0),
        (egui::vec2(720.0, 560.0), 1.0),
        (egui::vec2(1180.0, 800.0), 1.5),
    ];
    for (size, ppp) in cases {
        for view in View::PRIMARY {
            app.view = view;
            let out = frame_sized(&mut app, &ctx, size, ppp, Vec::new());
            let texts = collect_visible_texts(&out);
            assert!(
                texts.iter().any(|t| t.contains(view.label())),
                "视图 {:?} 在 {:?} @ {}x 下未渲染标题",
                view,
                size,
                ppp
            );
        }
    }
}

#[test]
fn backup_plan_cancel_complete_and_bandizip_button_visibility() {
    let (mut app, ctx) = fixture();
    assert!(matches!(
        app.backup_ui.cross_volume_banner,
        CrossVolumeBanner::Ready(_)
    ));

    // 1. 点击「扫描预览」
    click(&mut app, &ctx, "扫描预览");
    wait_idle(&mut app, &ctx);
    assert!(app.backup_ui.planned.is_some(), "扫描预览应产出计划");

    // 2. 启动「开始打包备份」并测试重入防护与安全取消
    click(&mut app, &ctx, "开始打包备份");
    assert_eq!(app.active_task_kind(), Some(TaskKind::RunBackup));
    // 运行中点击「安全取消」
    click(&mut app, &ctx, "安全取消");
    assert!(app.cancel_requested(), "点击安全取消后应立即置位取消标志");
    wait_idle(&mut app, &ctx);
    let cancelled = app.backup_ui.last_summary.as_ref().expect("取消后应有摘要");
    assert_eq!(cancelled.outcome, ArchiveOutcome::Cancelled);

    // 3. 完整跑通一次打包备份并校验 Bandizip 快捷按钮显隐
    click(&mut app, &ctx, "开始打包备份");
    wait_idle(&mut app, &ctx);
    let done = app.backup_ui.last_summary.as_ref().expect("完成后应有摘要");
    assert_eq!(done.outcome, ArchiveOutcome::Completed);

    // Demo 模式默认检测到 Bandizip，完成卡片应出现「用 Bandizip 打开查看」
    let out_with_bz = frame(&mut app, &ctx, Vec::new());
    let texts_with_bz = collect_visible_texts(&out_with_bz);
    assert!(
        texts_with_bz
            .iter()
            .any(|t| t.contains("用 Bandizip 打开查看")),
        "检测到 Bandizip 时应展示快捷打开按钮"
    );
    click(&mut app, &ctx, "用 Bandizip 打开查看");
    assert!(
        app.backup_ui
            .notice_msg
            .as_deref()
            .is_some_and(|m| m.contains("Bandizip")),
        "点击 Bandizip 打开应记录提示"
    );

    // 未检测到 Bandizip 时按钮必须隐藏，软件独立运行
    app.bandizip = None;
    let out_no_bz = frame(&mut app, &ctx, Vec::new());
    let texts_no_bz = collect_visible_texts(&out_no_bz);
    assert!(
        !texts_no_bz
            .iter()
            .any(|t| t.contains("用 Bandizip 打开查看")),
        "未检测到 Bandizip 时不应渲染 Bandizip 快捷按钮"
    );
}

#[test]
fn history_verify_restore_and_settings_lifecycle_in_demo_mode() {
    let (mut app, ctx) = fixture();

    // 1. 历史与还原页：刷新、快速校验、深度校验、安全还原
    app.view = View::History;
    click(&mut app, &ctx, "刷新历史");
    wait_idle(&mut app, &ctx);
    assert!(app.history_ui.records.len() >= 2);

    click(&mut app, &ctx, "快速校验");
    wait_idle(&mut app, &ctx);
    let fast_rep = app
        .history_ui
        .last_verify
        .as_ref()
        .expect("快速校验应返回报告");
    assert!(fast_rep.ok && fast_rep.mode == VerifyMode::Fast);

    click(&mut app, &ctx, "深度全量解压校验");
    wait_idle(&mut app, &ctx);
    let deep_rep = app
        .history_ui
        .last_verify
        .as_ref()
        .expect("深度校验应返回报告");
    assert!(deep_rep.ok && deep_rep.mode == VerifyMode::Deep);

    click(&mut app, &ctx, "安全还原到目录");
    wait_idle(&mut app, &ctx);
    let rest = app
        .history_ui
        .last_restore
        .as_ref()
        .expect("安全还原应返回摘要");
    assert_eq!(rest.files_restored, rest.sha256_verified);

    // 2. 完整性校验页：直接点击开始校验
    app.view = View::Verify;
    app.verify_ui.target_path_text = r"E:\Backups\backup_20261213_093000.zip".into();
    click(&mut app, &ctx, "开始完整性校验");
    wait_idle(&mut app, &ctx);
    assert_eq!(app.verify_ui.reports.len(), 1);
    assert!(app.verify_ui.reports[0].ok);

    // 3. 设置页：修改前缀并保存，验证同步到备份页
    app.view = View::Settings;
    app.settings_ui.name_prefix = "nightly".into();
    click(&mut app, &ctx, "保存配置");
    assert_eq!(app.backup_ui.name_prefix, "nightly");
    assert!(
        app.settings_ui
            .status_msg
            .as_ref()
            .is_some_and(|(ok, _)| *ok),
        "保存设置应显示成功状态"
    );

    // 4. 关闭窗口 Drop 时，进行中的写任务必须迅速取消并安全 join
    app.view = View::Backup;
    app.set_target_dir(PathBuf::from(r"E:\Backups"));
    app.start_run_backup();
    assert_eq!(app.active_task_kind(), Some(TaskKind::RunBackup));
    let t0 = Instant::now();
    drop(app);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "关闭窗口 Drop 未在 2s 内取消并 join 写任务"
    );
}
