//! 【设置】主视图：默认跨盘目录、默认压缩参数、Zstd 线程数与 Bandizip 可选联动配置。

use eframe::egui::{self, Color32};

use bftool_core::archive_backup::{ArchiveFormat, CompressionPreset, PackageLayout, ZipCodec};
use bftool_core::config::{Config, SaveTarget};

use crate::app::{save_settings, App, SettingsUiState};
use crate::views::{theme, util};

pub fn ui(app: &mut App, ui: &mut egui::Ui) {
    theme::page_header(
        ui,
        "设置",
        "配置默认跨盘备份目录、压缩预设、Zstandard 多线程参数及可选 Bandizip 联动",
    );

    let busy = app.is_busy();

    theme::card(ui, |ui| {
        theme::section_title(ui, "默认备份参数");

        ui.horizontal_wrapped(|ui| {
            ui.label("默认目标备份目录：");
            ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.settings_ui.default_target_dir)
                    .desired_width((ui.available_width() - 220.0).max(180.0))
                    .hint_text(r"留空则每次手动选择，例如 E:\Backups"),
            );
            if ui
                .add_enabled(!busy, theme::btn_secondary("选择目录"))
                .clicked()
            {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    app.settings_ui.default_target_dir = dir.display().to_string();
                }
            }
        });

        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("默认格式：");
            for fmt in [ArchiveFormat::Zip, ArchiveFormat::TarZst] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(
                            app.settings_ui.default_format == fmt,
                            fmt.display_name(),
                        ),
                    )
                    .clicked()
                {
                    app.settings_ui.default_format = fmt;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("默认压缩档位：");
            for lvl in [
                CompressionPreset::Store,
                CompressionPreset::Fast,
                CompressionPreset::Balanced,
                CompressionPreset::Max,
            ] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(
                            app.settings_ui.default_level == lvl,
                            lvl.display_name(),
                        ),
                    )
                    .clicked()
                {
                    app.settings_ui.default_level = lvl;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("默认 ZIP 算法：");
            for codec in [ZipCodec::Deflate, ZipCodec::Store, ZipCodec::Zstd] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(
                            app.settings_ui.default_zip_codec == codec,
                            codec.display_name(),
                        ),
                    )
                    .clicked()
                {
                    app.settings_ui.default_zip_codec = codec;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("默认打包方式：");
            for layout in [
                PackageLayout::MergedSingleArchive,
                PackageLayout::PerSourceArchive,
            ] {
                if ui
                    .add_enabled(
                        !busy,
                        egui::RadioButton::new(
                            app.settings_ui.default_layout == layout,
                            layout.display_name(),
                        ),
                    )
                    .clicked()
                {
                    app.settings_ui.default_layout = layout;
                }
            }
        });

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("默认包名前缀：");
            ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.settings_ui.name_prefix).desired_width(150.0),
            );
            ui.add_space(12.0);
            ui.label("Zstd 线程数（0=自动）：");
            ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.settings_ui.zstd_threads_text)
                    .desired_width(60.0),
            );
            ui.add_space(12.0);
            ui.add_enabled(
                !busy,
                egui::Checkbox::new(
                    &mut app.settings_ui.smart_store_bypass,
                    "默认启用智能免二次压缩 (Smart Store)",
                ),
            );
        });
    });

    ui.add_space(theme::GAP);

    // Bandizip 可选联动配置
    theme::card(ui, |ui| {
        theme::section_title(ui, "Bandizip 可选联动（零强依赖）");
        match &app.bandizip {
            Some(bz) => {
                ui.horizontal_wrapped(|ui| {
                    theme::badge(ui, "已检测到 Bandizip", theme::OK, Color32::WHITE);
                    if let Some(ref g) = bz.gui_exe {
                        ui.label(format!("GUI: {}", g.display()));
                    }
                    if let Some(ref c) = bz.cli_exe {
                        ui.label(format!("CLI: {}", c.display()));
                    }
                });
            }
            None => {
                theme::callout_with_tag(
                    ui,
                    theme::PRIMARY,
                    theme::PRIMARY_SOFT,
                    "独立运行",
                    "未检测到本机 Bandizip。所有压缩打包、Fast/Deep 校验与安全还原均由纯 Rust 内核独立完成。",
                );
            }
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("自定义 Bandizip 目录/可执行文件（可选）：");
            ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut app.settings_ui.bandizip_path)
                    .desired_width(260.0)
                    .hint_text("留空则自动探测"),
            );
            if ui
                .add_enabled(!busy, theme::btn_secondary("重新探测"))
                .clicked()
            {
                let custom = (!app.settings_ui.bandizip_path.trim().is_empty())
                    .then(|| std::path::PathBuf::from(app.settings_ui.bandizip_path.trim()));
                app.bandizip = app.backend.detect_bandizip(custom.as_deref());
            }
        });
        ui.add_space(4.0);
        ui.add_enabled(
            !busy,
            egui::Checkbox::new(
                &mut app.settings_ui.external_bandizip_verify,
                "默认在纯 Rust 校验通过后附加执行 bz.exe t 外部交叉验包",
            ),
        );
    });

    ui.add_space(theme::GAP);

    theme::card(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy, theme::btn_primary("保存配置"))
                .clicked()
            {
                let target = SaveTarget::CurrentSource(app.cfg_source.clone());
                save_settings(app, target);
            }
            if ui
                .add_enabled(!busy, theme::btn_secondary("恢复内置默认"))
                .clicked()
            {
                app.settings_ui = SettingsUiState::from_config(&Config::default());
                app.settings_ui.status_msg =
                    Some((true, "已恢复默认参数（点击「保存配置」生效）".into()));
            }
        });

        if let Some((ok, ref msg)) = app.settings_ui.status_msg {
            ui.add_space(8.0);
            if ok {
                theme::callout_with_tag(ui, theme::OK, theme::OK_SOFT, "成功", msg);
            } else {
                theme::callout_with_tag(ui, theme::DANGER, theme::DANGER_SOFT, "错误", msg);
            }
        }

        ui.add_space(8.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(util::source_hint(&app.cfg_source))
                .size(11.5)
                .color(theme::TEXT_MUTED),
        );
        ui.label(
            egui::RichText::new(format!("字体状态：{}", app.font_status))
                .size(11.5)
                .color(theme::TEXT_MUTED),
        );
    });
}
