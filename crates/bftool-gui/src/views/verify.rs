//! 【完整性校验】主视图：支持单个压缩包离线自证或整个目标盘目录校验（Fast / Deep + 可选 bz.exe t）。

use std::path::PathBuf;

use eframe::egui::{self, Color32};

use bftool_core::archive_backup::VerifyMode;

use crate::app::{App, TaskKind};
use crate::views::{theme, util};

pub fn ui(app: &mut App, ui: &mut egui::Ui) {
    theme::page_header(
        ui,
        "完整性校验",
        "支持快速校验（外层 SHA-256 + 中央目录 + 清单）与深度校验（纯 Rust 流式全量解压重算原始 SHA-256，不落盘）",
    );

    let busy = app.is_busy();
    let can_bz_gui = app.bandizip_gui_available();
    let can_bz_cli = app.bandizip_cli_available();

    theme::card(ui, |ui| {
        theme::section_title(ui, "选择校验目标（单个压缩包或目标盘备份目录）");
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.verify_ui.target_path_text)
                    .desired_width((ui.available_width() - 280.0).max(200.0))
                    .hint_text(r"拖入或选择 .zip / .tar.zst 压缩包，或选择备份目录"),
            );
            if ui
                .add_enabled(!busy, theme::btn_secondary("选择压缩包"))
                .clicked()
            {
                if let Some(f) = rfd::FileDialog::new()
                    .add_filter("bftool 备份包", &["zip", "zst"])
                    .pick_file()
                {
                    app.verify_ui.target_path_text = f.display().to_string();
                }
            }
            if ui
                .add_enabled(!busy, theme::btn_secondary("选择目录"))
                .clicked()
            {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    app.verify_ui.target_path_text = dir.display().to_string();
                }
            }
        });

        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("校验深度：");
            for mode in [VerifyMode::Fast, VerifyMode::Deep] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(app.verify_ui.mode == mode, mode.display_name()),
                    )
                    .clicked()
                {
                    app.verify_ui.mode = mode;
                }
            }
            if can_bz_cli {
                ui.add_space(12.0);
                ui.add_enabled(
                    !busy,
                    egui::Checkbox::new(
                        &mut app.verify_ui.run_bandizip_test,
                        "附加 Bandizip (bz.exe t) 外部交叉验包",
                    ),
                );
            }
        });

        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            let ready = !busy && !app.verify_ui.target_path_text.trim().is_empty();
            if ui
                .add_enabled(ready, theme::btn_primary("开始完整性校验"))
                .clicked()
            {
                let path = PathBuf::from(app.verify_ui.target_path_text.trim());
                let mode = app.verify_ui.mode;
                let bz = app.verify_ui.run_bandizip_test;
                app.start_verify(path, mode, None, bz, false);
            }
            if app.task_running(TaskKind::VerifyArchive) {
                let cancelling = app.cancel_requested();
                if ui
                    .add_enabled(
                        !cancelling,
                        theme::btn_danger(if cancelling {
                            "取消中…"
                        } else {
                            "安全取消"
                        }),
                    )
                    .clicked()
                {
                    app.request_cancel();
                }
            }
        });

        if app.task_running(TaskKind::VerifyArchive) {
            ui.add_space(6.0);
            util::progress_bar(&app.progress, ui);
        }
    });

    if let Some(ref err) = app.verify_ui.last_error {
        ui.add_space(theme::GAP);
        util::error_banner(
            ui,
            "校验未能执行",
            err,
            "请确认所选路径是有效的 .zip / .tar.zst 压缩包或包含 v2 收据的备份目录。",
        );
    }

    if let Some(ref note) = app.verify_ui.notice_msg {
        ui.add_space(theme::GAP);
        theme::callout_with_tag(ui, theme::PRIMARY, theme::PRIMARY_SOFT, "提示", note);
    }

    ui.add_space(theme::GAP);
    let mut open_bz_path: Option<PathBuf> = None;
    theme::card(ui, |ui| {
        theme::section_title(
            ui,
            &format!("校验报告（共 {} 个包）", app.verify_ui.reports.len()),
        );
        if app.verify_ui.reports.is_empty() {
            util::empty_state(
                ui,
                "尚未执行校验",
                "即使脱离原备份目录，任何含 `.bftool-manifest.json` 的备份包也可在此独立离线自证。",
            );
        } else {
            for rep in &app.verify_ui.reports {
                ui.add_space(6.0);
                theme::card_subtle(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let (tag, bg) = if rep.ok {
                            ("全部通过", theme::OK)
                        } else {
                            ("发现损坏", theme::DANGER)
                        };
                        theme::badge(ui, tag, bg, Color32::WHITE);
                        theme::badge(
                            ui,
                            rep.mode.display_name(),
                            theme::PRIMARY_SOFT,
                            theme::PRIMARY,
                        );
                        theme::badge(
                            ui,
                            if rep.has_receipt_anchor {
                                "收据锚点校验"
                            } else {
                                "离线自包含清单校验"
                            },
                            theme::TRACK,
                            theme::TEXT_BODY,
                        );
                        if can_bz_gui && ui.add(theme::btn_secondary("用 Bandizip 打开")).clicked()
                        {
                            open_bz_path = Some(rep.archive_path.clone());
                        }
                    });
                    ui.add_space(4.0);
                    util::copyable_path(ui, &rep.archive_path.display().to_string(), 68);
                    ui.label(
                        egui::RichText::new(format!(
                            "包体 {} · 原始 {} · 核验 {} 文件 · 外层 SHA-256: {}",
                            util::fmt_bytes(rep.archive_bytes),
                            util::fmt_bytes(rep.total_raw_bytes),
                            rep.files_checked,
                            rep.actual_outer_sha256
                        ))
                        .size(11.5)
                        .color(theme::TEXT_MUTED),
                    );
                    if let Some(ref bz) = rep.bandizip_test {
                        let (c, t) = if bz.ok {
                            (theme::OK, "Bandizip bz.exe t 通过")
                        } else {
                            (theme::DANGER, "Bandizip bz.exe t 失败")
                        };
                        ui.horizontal(|ui| {
                            theme::badge(ui, t, c, Color32::WHITE);
                            ui.label(&bz.summary);
                        });
                    }
                    for issue in &rep.issues {
                        ui.colored_label(
                            theme::DANGER,
                            format!("• {}：{}", issue.entry_path, issue.message),
                        );
                    }
                });
            }
        }
    });

    if let Some(p) = open_bz_path {
        app.open_with_bandizip(&p);
    }
}
