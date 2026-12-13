//! 【打包备份】主视图：跨盘保护指示、每文件夹独立筛选、Bandizip 友好配置、实时压缩率与安全取消。

use std::path::PathBuf;

use eframe::egui::{self, Color32};

use bftool_core::archive_backup::plan::preview_archive_names;
use bftool_core::archive_backup::{
    ArchiveFormat, ArchiveOutcome, ArchiveSourceItem, CompressionPreset, PackageLayout, ZipCodec,
};
use bftool_core::filter::DirectoryOptions;

use crate::app::{App, CrossVolumeBanner, TaskKind};
use crate::views::{theme, util};

pub fn ui(app: &mut App, ui: &mut egui::Ui) {
    theme::page_header(
        ui,
        "打包备份",
        "源文件 100% 只读保留 · 默认强制跨盘保护 · 单遍流式双哈希 + 独立回读校验 + 原子发布",
    );

    let busy = app.is_busy();
    let mut dirty_plan = false;
    let mut dirty_volume = false;
    let mut remove_idx: Option<usize> = None;

    // ── 1. 源文件与文件夹列表 ──
    theme::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            theme::section_title(ui, "1. 选择源文件或文件夹（支持拖拽到窗口）");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !busy && !app.backup_ui.sources.is_empty(),
                        theme::btn_secondary("清空列表"),
                    )
                    .clicked()
                {
                    app.backup_ui.sources.clear();
                    dirty_plan = true;
                    dirty_volume = true;
                }
                if ui
                    .add_enabled(!busy, theme::btn_secondary("添加文件"))
                    .clicked()
                {
                    if let Some(files) = rfd::FileDialog::new().pick_files() {
                        for f in files {
                            app.add_source_path(f);
                        }
                    }
                }
                if ui
                    .add_enabled(!busy, theme::btn_primary("添加文件夹"))
                    .clicked()
                {
                    if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                        app.add_source_path(folder);
                    }
                }
            });
        });

        if app.backup_ui.sources.is_empty() {
            util::empty_state(
                ui,
                "尚未添加备份源",
                "点击「添加文件夹」/「添加文件」或直接将文件夹拖入本窗口。源文件全程只读，绝不被移动或删除。",
            );
        } else {
            for (idx, row) in app.backup_ui.sources.iter_mut().enumerate() {
                ui.add_space(4.0);
                theme::card_subtle(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let (badge_bg, badge_fg) = if row.same_volume_as_target {
                            (theme::DANGER_SOFT, theme::DANGER)
                        } else {
                            (theme::PRIMARY_SOFT, theme::PRIMARY)
                        };
                        theme::badge(ui, &format!("源 {}", row.drive_badge), badge_bg, badge_fg);
                        theme::badge(
                            ui,
                            if row.is_dir { "文件夹" } else { "文件" },
                            theme::TRACK,
                            theme::TEXT_BODY,
                        );
                        ui.monospace(util::truncate_path(&row.path.display().to_string(), 64));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!busy, theme::btn_secondary("移除"))
                                .clicked()
                            {
                                remove_idx = Some(idx);
                            }
                        });
                    });

                    // 每个文件夹独立维护“包含子文件夹”与后缀筛选规则
                    if row.is_dir {
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(
                                    !busy,
                                    egui::Checkbox::new(&mut row.recursive, "包含子文件夹"),
                                )
                                .changed()
                            {
                                dirty_plan = true;
                            }
                            ui.add_space(8.0);
                            ui.label(
                                egui::RichText::new("后缀筛选：")
                                    .size(12.0)
                                    .color(theme::TEXT_MUTED),
                            );
                            let ext_edit = ui.add_enabled(
                                !busy,
                                egui::TextEdit::singleline(&mut row.extensions_text)
                                    .desired_width(190.0)
                                    .hint_text("留空=全部，如 jpg, png, pdf"),
                            );
                            if ext_edit.changed() {
                                dirty_plan = true;
                            }
                            if ui
                                .add_enabled(
                                    !busy,
                                    egui::Checkbox::new(
                                        &mut row.include_extensionless,
                                        "含无后缀文件",
                                    ),
                                )
                                .changed()
                            {
                                dirty_plan = true;
                            }
                        });
                    }
                });
            }
        }
    });

    if let Some(idx) = remove_idx {
        app.remove_source_at(idx);
    }

    ui.add_space(theme::GAP);

    // ── 2. 目标目录与跨盘状态指示 ──
    theme::card(ui, |ui| {
        theme::section_title(ui, "2. 目标盘备份目录与跨盘隔离检查");
        ui.horizontal_wrapped(|ui| {
            ui.label("目标目录：");
            let edit = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.backup_ui.target_dir_text)
                    .desired_width((ui.available_width() - 180.0).max(200.0))
                    .hint_text(r"请选择与源不同物理盘的目录，例如 E:\Backups"),
            );
            if edit.changed() {
                dirty_plan = true;
                app.backup_ui.target_volume_dirty = true;
                app.backup_ui.cross_volume_banner = CrossVolumeBanner::Incomplete;
            }
            if app.backup_ui.target_volume_dirty
                && (edit.lost_focus() || ui.input(|i| i.key_pressed(egui::Key::Enter)))
            {
                dirty_volume = true;
            }
            if ui
                .add_enabled(!busy, theme::btn_secondary("选择目标目录"))
                .clicked()
            {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    app.set_target_dir(dir);
                }
            }
        });

        if let Some(ref tv) = app.backup_ui.target_volume {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                theme::badge(
                    ui,
                    &format!("目标 {}", tv.display_drive),
                    theme::OK_SOFT,
                    theme::OK,
                );
                ui.label(
                    egui::RichText::new(format!(
                        "剩余可用 {} / 总容量 {}（逻辑卷 {}）",
                        util::fmt_gb(tv.free_bytes),
                        util::fmt_gb(tv.total_bytes),
                        tv.canonical_id
                    ))
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );
            });
        }

        ui.add_space(6.0);
        match &app.backup_ui.cross_volume_banner {
            CrossVolumeBanner::Ready(msg) => {
                theme::callout_with_tag(ui, theme::OK, theme::OK_SOFT, "跨盘就绪", msg);
            }
            CrossVolumeBanner::Blocked(msg) => {
                theme::callout_with_tag(
                    ui,
                    theme::DANGER,
                    theme::DANGER_SOFT,
                    "隔离检查未通过",
                    msg,
                );
            }
            CrossVolumeBanner::Incomplete => {
                theme::callout_with_tag(
                    ui,
                    theme::WARN,
                    theme::WARN_SOFT,
                    "待选择",
                    "请同时添加至少一个源并选择另一块物理盘上的目标目录。",
                );
            }
        }
    });

    ui.add_space(theme::GAP);

    // ── 3. Bandizip 友好型压缩配置与实时命名预览 ──
    theme::card(ui, |ui| {
        theme::section_title(ui, "3. 打包格式、压缩档位与命名预览");

        ui.horizontal_wrapped(|ui| {
            ui.label("格式：");
            for fmt in [ArchiveFormat::Zip, ArchiveFormat::TarZst] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(app.backup_ui.format == fmt, fmt.display_name()),
                    )
                    .clicked()
                {
                    app.backup_ui.format = fmt;
                    dirty_plan = true;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("压缩档位：");
            for preset in [
                CompressionPreset::Store,
                CompressionPreset::Fast,
                CompressionPreset::Balanced,
                CompressionPreset::Max,
            ] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(
                            app.backup_ui.level == preset,
                            preset.display_name(),
                        ),
                    )
                    .clicked()
                {
                    app.backup_ui.level = preset;
                    dirty_plan = true;
                }
            }
        });

        if app.backup_ui.format == ArchiveFormat::Zip
            && app.backup_ui.level != CompressionPreset::Store
        {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("ZIP 算法：");
                for codec in [ZipCodec::Deflate, ZipCodec::Store, ZipCodec::Zstd] {
                    if ui
                        .add_enabled(
                            !busy,
                            egui::RadioButton::new(
                                app.backup_ui.zip_codec == codec,
                                codec.display_name(),
                            ),
                        )
                        .clicked()
                    {
                        app.backup_ui.zip_codec = codec;
                        dirty_plan = true;
                    }
                }
                ui.add_space(10.0);
                if ui
                    .add_enabled(
                        !busy,
                        egui::Checkbox::new(
                            &mut app.backup_ui.smart_store_bypass,
                            "智能免二次压缩 (Smart Store)",
                        ),
                    )
                    .changed()
                {
                    dirty_plan = true;
                }
            });
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("打包方式：");
            for layout in [
                PackageLayout::MergedSingleArchive,
                PackageLayout::PerSourceArchive,
            ] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(
                            app.backup_ui.layout == layout,
                            layout.display_name(),
                        ),
                    )
                    .clicked()
                {
                    app.backup_ui.layout = layout;
                    dirty_plan = true;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("包名前缀：");
            if ui
                .add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut app.backup_ui.name_prefix)
                        .desired_width(180.0)
                        .hint_text("backup"),
                )
                .changed()
            {
                dirty_plan = true;
            }
            if app.bandizip_cli_available() {
                ui.add_space(12.0);
                if ui
                    .add_enabled(
                        !busy,
                        egui::Checkbox::new(
                            &mut app.backup_ui.run_bandizip_test,
                            "发布后追加 Bandizip (bz.exe t) 交叉验包",
                        ),
                    )
                    .changed()
                {
                    dirty_plan = true;
                }
            }
        });

        // 实时时间戳命名预览
        let dummy_items: Vec<ArchiveSourceItem> = app
            .backup_ui
            .sources
            .iter()
            .map(|r| {
                if r.is_dir {
                    ArchiveSourceItem::Directory {
                        path: r.path.clone(),
                        options: DirectoryOptions::default(),
                    }
                } else {
                    ArchiveSourceItem::File {
                        path: r.path.clone(),
                    }
                }
            })
            .collect();
        let preview_names = preview_archive_names(
            &app.backup_ui.name_prefix,
            app.backup_ui.format,
            app.backup_ui.layout,
            &dummy_items,
            Some("YYYYMMDD_HHMMSS"),
        );
        ui.add_space(6.0);
        theme::card_subtle(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::badge(ui, "输出预览", theme::TRACK, theme::TEXT_TITLE);
                ui.monospace(preview_names.join("  |  "));
            });
        });
    });

    if dirty_volume {
        app.recompute_cross_volume();
    }
    if dirty_plan || dirty_volume {
        app.invalidate_plan_if_stale();
    }

    ui.add_space(theme::GAP);

    // ── 4. 预览与执行控制 + 实时进度面板 ──
    let can_execute = !busy
        && !app.backup_ui.sources.is_empty()
        && !app.backup_ui.target_dir_text.trim().is_empty()
        && matches!(
            app.backup_ui.cross_volume_banner,
            CrossVolumeBanner::Ready(_)
        );

    theme::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !busy
                        && !app.backup_ui.sources.is_empty()
                        && !app.backup_ui.target_dir_text.trim().is_empty(),
                    theme::btn_secondary("扫描预览"),
                )
                .clicked()
            {
                app.start_plan_backup();
            }

            if ui
                .add_enabled(can_execute, theme::btn_primary("开始打包备份"))
                .clicked()
            {
                app.start_run_backup();
            }

            if app.task_running(TaskKind::RunBackup) {
                let cancelling = app.cancel_requested();
                let txt = if cancelling {
                    "正在取消并清理 .part…"
                } else {
                    "安全取消"
                };
                if ui
                    .add_enabled(!cancelling, theme::btn_danger(txt))
                    .clicked()
                {
                    app.request_cancel();
                }
            }
        });

        // 实时进度面板
        if let Ok(prog) = app.progress.lock() {
            if let Some(ref snap) = prog.snapshot {
                if app.task_running(TaskKind::RunBackup) || app.task_running(TaskKind::PlanBackup) {
                    ui.add_space(10.0);
                    theme::card_subtle(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            theme::badge(ui, snap.phase.label(), theme::PRIMARY, Color32::WHITE);
                            ui.label(
                                egui::RichText::new(format!(
                                    "当前文件：{}",
                                    util::truncate_path(&snap.current_file, 64)
                                ))
                                .size(12.5)
                                .color(theme::TEXT_TITLE),
                            );
                        });
                        ui.add_space(4.0);
                        let frac = if snap.source_bytes_total > 0 {
                            snap.source_bytes_read as f32 / snap.source_bytes_total as f32
                        } else {
                            0.0
                        };
                        theme::hbar(ui, frac, theme::PRIMARY);
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(format!("文件：{}/{}", snap.files_done, snap.files_total));
                            ui.separator();
                            ui.label(format!(
                                "已读源：{} / {}",
                                util::fmt_bytes(snap.source_bytes_read),
                                util::fmt_bytes(snap.source_bytes_total)
                            ));
                            ui.separator();
                            ui.label(format!(
                                "已写包体：{}",
                                util::fmt_bytes(snap.archive_bytes_written)
                            ));
                            ui.separator();
                            ui.label(format!(
                                "实时压缩率：{}",
                                util::fmt_compression_ratio(
                                    snap.archive_bytes_written,
                                    snap.source_bytes_read
                                )
                            ));
                        });
                    });
                }
            }
        }

        if let Some(ref err) = app.backup_ui.last_error {
            ui.add_space(8.0);
            util::error_banner(
                ui,
                "打包备份未完成",
                err,
                "所有源文件均保持只读未改动；请根据提示调整源或目标目录后重试。",
            );
        }

        if let Some(ref note) = app.backup_ui.notice_msg {
            ui.add_space(6.0);
            theme::callout_with_tag(ui, theme::PRIMARY, theme::PRIMARY_SOFT, "提示", note);
        }

        // 完成摘要 + Bandizip 快捷打开按钮（置于扫描预览之上，完成后无需滚动即可直达操作）
        let mut open_bz_path: Option<PathBuf> = None;
        if let Some(ref sum) = app.backup_ui.last_summary {
            ui.add_space(8.0);
            let can_bz = app.bandizip_gui_available();
            theme::card_subtle(ui, |ui| match sum.outcome {
                ArchiveOutcome::Completed => {
                    ui.horizontal_wrapped(|ui| {
                        theme::badge(ui, "备份完成", theme::OK, Color32::WHITE);
                        ui.label(format!(
                            "共发布 {} 个压缩包 · {} 文件 · 原始 {} → 包体 {}（压缩率 {}）",
                            sum.jobs.len(),
                            sum.total_files,
                            util::fmt_bytes(sum.total_raw_bytes),
                            util::fmt_bytes(sum.total_archive_bytes),
                            util::fmt_compression_ratio(
                                sum.total_archive_bytes,
                                sum.total_raw_bytes
                            )
                        ));
                    });
                    for job in &sum.jobs {
                        if let Some(ref p) = job.published_path {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                util::copyable_path(ui, &p.display().to_string(), 64);
                                if let Some(ref sha) = job.outer_sha256 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "SHA-256: {}…",
                                            &sha[..12.min(sha.len())]
                                        ))
                                        .size(11.5)
                                        .color(theme::TEXT_MUTED),
                                    );
                                }
                                if can_bz
                                    && ui
                                        .add(theme::btn_secondary("用 Bandizip 打开查看"))
                                        .clicked()
                                {
                                    open_bz_path = Some(p.clone());
                                }
                            });
                        }
                        if let Some(ref bz_res) = job.bandizip_test {
                            let (c, tag) = if bz_res.ok {
                                (theme::OK, "bz.exe t 通过")
                            } else {
                                (theme::DANGER, "bz.exe t 失败")
                            };
                            ui.horizontal(|ui| {
                                theme::badge(ui, tag, c, Color32::WHITE);
                                ui.label(&bz_res.summary);
                            });
                        }
                    }
                }
                ArchiveOutcome::Cancelled => {
                    theme::callout_with_tag(
                        ui,
                        theme::WARN,
                        theme::WARN_SOFT,
                        "已安全取消",
                        "暂存 .part 已通过句柄彻底销毁（零残留），源文件 100% 完好。",
                    );
                }
                ArchiveOutcome::Failed => {
                    theme::callout_with_tag(
                        ui,
                        theme::DANGER,
                        theme::DANGER_SOFT,
                        "部分或全部失败",
                        "失败任务未发布半截压缩包，源文件 100% 完好。",
                    );
                    for job in &sum.jobs {
                        if let Some(ref p) = job.published_path {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                theme::badge(ui, "已发布", theme::OK_SOFT, theme::OK);
                                util::copyable_path(ui, &p.display().to_string(), 64);
                                if can_bz
                                    && ui
                                        .add(theme::btn_secondary("用 Bandizip 打开查看"))
                                        .clicked()
                                {
                                    open_bz_path = Some(p.clone());
                                }
                            });
                        } else if let Some(ref emsg) = job.error_message {
                            ui.colored_label(
                                theme::DANGER,
                                format!("• 任务 {} 失败：{emsg}", job.job_id),
                            );
                        }
                    }
                }
            });
        }
        if let Some(p) = open_bz_path {
            app.open_with_bandizip(&p);
        }

        // 扫描预览结果摘要
        if let Some(ref plan) = app.backup_ui.planned {
            ui.add_space(8.0);
            theme::card_subtle(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    theme::badge(ui, "扫描预览", theme::PRIMARY_SOFT, theme::PRIMARY);
                    ui.label(format!(
                        "预计产出 {} 个压缩包 · 共 {} 个文件 · 原始总大小 {}",
                        plan.jobs.len(),
                        plan.total_files,
                        util::fmt_bytes(plan.total_raw_bytes)
                    ));
                });
                for job in &plan.jobs {
                    ui.label(
                        egui::RichText::new(format!(
                            "• {}（{} 文件，{}，Smart Store 直通 {} 项）",
                            job.requested_archive_name,
                            job.total_files,
                            util::fmt_bytes(job.total_raw_bytes),
                            job.smart_store_files
                        ))
                        .size(12.0)
                        .color(theme::TEXT_BODY),
                    );
                }
                for issue in &plan.issues {
                    let (c, s, tag) = if issue.blocking {
                        (theme::DANGER, theme::DANGER_SOFT, "阻断")
                    } else {
                        (theme::WARN, theme::WARN_SOFT, "提示")
                    };
                    theme::callout_with_tag(ui, c, s, tag, &issue.message);
                }
            });
        }
    });

    ui.add_space(theme::GAP);
    theme::card(ui, |ui| {
        theme::section_title(ui, "运行日志");
        util::log_panel(&app.logs, ui);
    });
}
