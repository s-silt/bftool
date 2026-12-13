//! 【历史与还原】主视图：目标盘全部历史压缩包列表、一键快速/深度校验、安全还原与 Bandizip 快捷打开。

use std::path::PathBuf;

use eframe::egui::{self, Color32};

use bftool_core::archive_backup::{JobReceipt, VerifyMode};

use crate::app::App;
use crate::views::{theme, util};

enum HistoryAction {
    Verify(PathBuf, VerifyMode, Option<Box<JobReceipt>>),
    Restore(PathBuf, PathBuf),
    OpenBandizip(PathBuf),
}

pub fn ui(app: &mut App, ui: &mut egui::Ui) {
    theme::page_header(
        ui,
        "历史与还原",
        "浏览目标盘历史备份包、压缩比与收据状态；一键快速/深度校验、安全防 Zip Slip 还原及 Bandizip 快捷查看",
    );

    let busy = app.is_busy();
    let can_bz = app.bandizip_gui_available();
    let mut pending_action: Option<HistoryAction> = None;

    theme::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label("目标备份目录：");
            ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.history_ui.target_dir_text)
                    .desired_width((ui.available_width() - 250.0).max(180.0))
                    .hint_text(r"例如 E:\Backups"),
            );
            if ui
                .add_enabled(!busy, theme::btn_secondary("选择目录"))
                .clicked()
            {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    app.history_ui.target_dir_text = dir.display().to_string();
                    app.history_ui.loaded = false;
                }
            }
            if ui
                .add_enabled(!busy, theme::btn_primary("刷新历史"))
                .clicked()
            {
                app.start_refresh_history();
            }
        });

        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("默认还原输出目录（留空则点击还原时弹窗选择）：");
            ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.history_ui.restore_dest_text)
                    .desired_width(240.0)
                    .hint_text("可选：指定默认还原目录"),
            );
            if ui
                .add_enabled(!busy, theme::btn_secondary("选择还原目录"))
                .clicked()
            {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    app.history_ui.restore_dest_text = dir.display().to_string();
                }
            }
        });
    });

    ui.add_space(theme::GAP);

    if let Some(ref err) = app.history_ui.last_error {
        util::error_banner(
            ui,
            "历史操作异常",
            err,
            "请确认目标目录存在且具备读取权限。",
        );
        ui.add_space(theme::GAP);
    }

    if let Some(ref note) = app.history_ui.notice_msg {
        theme::callout_with_tag(ui, theme::PRIMARY, theme::PRIMARY_SOFT, "提示", note);
        ui.add_space(theme::GAP);
    }

    // 历史包列表
    theme::card(ui, |ui| {
        theme::section_title(
            ui,
            &format!("历史备份包（共 {} 个）", app.history_ui.records.len()),
        );
        if app.history_ui.records.is_empty() {
            util::empty_state(
                ui,
                "暂无历史备份包记录",
                "选择目标备份目录并点击「刷新历史」，或在「打包备份」页完成一次跨盘备份。",
            );
        } else {
            for rec in &app.history_ui.records {
                ui.add_space(6.0);
                theme::card_subtle(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        theme::badge(
                            ui,
                            rec.format.extension(),
                            theme::PRIMARY_SOFT,
                            theme::PRIMARY,
                        );
                        ui.label(
                            egui::RichText::new(&rec.archive_name)
                                .font(theme::subtitle_font())
                                .color(theme::TEXT_TITLE),
                        );
                        if rec.archive_exists {
                            theme::badge(ui, "包体完好在位", theme::OK_SOFT, theme::OK);
                        } else {
                            theme::badge(ui, "文件缺失", theme::DANGER_SOFT, theme::DANGER);
                        }
                        if rec.recovered {
                            theme::badge(ui, "崩溃恢复收据", theme::WARN_SOFT, theme::WARN);
                        }
                    });
                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "时间：{} · 文件数：{} · 原始大小：{} · 包体大小：{} · 压缩比：{}",
                                rec.finished_at_utc,
                                rec.total_files,
                                util::fmt_bytes(rec.total_raw_bytes),
                                util::fmt_bytes(rec.archive_bytes),
                                util::fmt_compression_ratio(rec.archive_bytes, rec.total_raw_bytes)
                            ))
                            .size(12.0)
                            .color(theme::TEXT_MUTED),
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let enabled = !busy && rec.archive_exists;
                        if ui
                            .add_enabled(enabled, theme::btn_secondary("快速校验"))
                            .clicked()
                        {
                            pending_action = Some(HistoryAction::Verify(
                                rec.archive_path.clone(),
                                VerifyMode::Fast,
                                rec.receipt.clone().map(Box::new),
                            ));
                        }
                        if ui
                            .add_enabled(enabled, theme::btn_secondary("深度全量解压校验"))
                            .clicked()
                        {
                            pending_action = Some(HistoryAction::Verify(
                                rec.archive_path.clone(),
                                VerifyMode::Deep,
                                rec.receipt.clone().map(Box::new),
                            ));
                        }
                        if ui
                            .add_enabled(enabled, theme::btn_primary("安全还原到目录"))
                            .clicked()
                        {
                            let dest = if !app.history_ui.restore_dest_text.trim().is_empty() {
                                Some(PathBuf::from(app.history_ui.restore_dest_text.trim()))
                            } else if app.backend.is_demo() {
                                Some(PathBuf::from(r"D:\SyntheticRestore"))
                            } else {
                                rfd::FileDialog::new().pick_folder()
                            };
                            if let Some(d) = dest {
                                pending_action =
                                    Some(HistoryAction::Restore(rec.archive_path.clone(), d));
                            }
                        }
                        if can_bz
                            && ui
                                .add_enabled(enabled, theme::btn_secondary("用 Bandizip 打开"))
                                .clicked()
                        {
                            pending_action =
                                Some(HistoryAction::OpenBandizip(rec.archive_path.clone()));
                        }
                    });
                });
            }
        }
    });

    // 最近校验与还原回执
    if let Some(ref rep) = app.history_ui.last_verify {
        ui.add_space(theme::GAP);
        theme::card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let (tag, bg) = if rep.ok {
                    ("校验通过", theme::OK)
                } else {
                    ("校验异常", theme::DANGER)
                };
                theme::badge(ui, tag, bg, Color32::WHITE);
                ui.label(format!(
                    "[{}] {} · 核验 {} 文件 · 外层 SHA-256: {}…",
                    rep.mode.display_name(),
                    rep.archive_path.display(),
                    rep.files_checked,
                    &rep.actual_outer_sha256[..12.min(rep.actual_outer_sha256.len())]
                ));
            });
            for issue in &rep.issues {
                ui.colored_label(
                    theme::DANGER,
                    format!("• {}：{}", issue.entry_path, issue.message),
                );
            }
        });
    }

    if let Some(ref rest) = app.history_ui.last_restore {
        ui.add_space(theme::GAP);
        theme::card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::badge(ui, "安全还原完成", theme::OK, Color32::WHITE);
                ui.label(format!(
                    "已还原 {} 个文件（{}），落盘 SHA-256 全部核对通过（{} 项），KeepBoth 避让重命名 {} 项",
                    rest.files_restored,
                    util::fmt_bytes(rest.bytes_restored),
                    rest.sha256_verified,
                    rest.keepboth_renamed
                ));
            });
            util::copyable_path(ui, &rest.destination_dir.display().to_string(), 70);
        });
    }

    if let Some(action) = pending_action {
        match action {
            HistoryAction::Verify(path, mode, receipt) => {
                app.start_verify(
                    path,
                    mode,
                    receipt.map(|r| *r),
                    app.cfg.external_bandizip_verify,
                    true,
                );
            }
            HistoryAction::Restore(archive, dest) => {
                app.start_restore(archive, dest);
            }
            HistoryAction::OpenBandizip(path) => {
                app.open_with_bandizip(&path);
            }
        }
    }
}
