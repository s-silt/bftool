//! v2 CLI 解析与子命令分发（`pack` / `verify` / `unpack` / `history` / `status`）。

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use bftool_core::archive_backup::{
    list_archive_history, plan_archive_backup, restore_archive, run_archive_backup,
    verify_archive_file, verify_backup_target, ArchiveBackupRequest, ArchiveFormat, ArchiveOutcome,
    ArchiveSourceItem, CompressionPreset, PackageLayout, RestoreRequest, VerifyMode, ZipCodec,
};
use bftool_core::bandizip::detect_bandizip;
use bftool_core::config::{Config, ConfigSource};
use bftool_core::filter::{parse_extensions, DirectoryOptions};
use bftool_core::reporter::Reporter;
use bftool_core::volume::list_mounted_volumes;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliFormat {
    Zip,
    #[value(name = "tar-zst", alias = "tar_zst")]
    TarZst,
}

impl From<CliFormat> for ArchiveFormat {
    fn from(v: CliFormat) -> Self {
        match v {
            CliFormat::Zip => ArchiveFormat::Zip,
            CliFormat::TarZst => ArchiveFormat::TarZst,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliLevel {
    Store,
    Fast,
    Balanced,
    Max,
}

impl From<CliLevel> for CompressionPreset {
    fn from(v: CliLevel) -> Self {
        match v {
            CliLevel::Store => CompressionPreset::Store,
            CliLevel::Fast => CompressionPreset::Fast,
            CliLevel::Balanced => CompressionPreset::Balanced,
            CliLevel::Max => CompressionPreset::Max,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliZipCodec {
    Deflate,
    Store,
    Zstd,
}

impl From<CliZipCodec> for ZipCodec {
    fn from(v: CliZipCodec) -> Self {
        match v {
            CliZipCodec::Deflate => ZipCodec::Deflate,
            CliZipCodec::Store => ZipCodec::Store,
            CliZipCodec::Zstd => ZipCodec::Zstd,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliLayout {
    Merged,
    #[value(name = "per-source", alias = "per_source")]
    PerSource,
}

impl From<CliLayout> for PackageLayout {
    fn from(v: CliLayout) -> Self {
        match v {
            CliLayout::Merged => PackageLayout::MergedSingleArchive,
            CliLayout::PerSource => PackageLayout::PerSourceArchive,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum CliVerifyMode {
    Fast,
    Deep,
}

impl From<CliVerifyMode> for VerifyMode {
    fn from(v: CliVerifyMode) -> Self {
        match v {
            CliVerifyMode::Fast => VerifyMode::Fast,
            CliVerifyMode::Deep => VerifyMode::Deep,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "bftool",
    version,
    about = "纯 Rust 跨盘原子压缩备份工具：UTF-8+Zip64 ZIP / 多线程 TAR.ZST，单遍双哈希，绝不改动源文件",
    long_about = "\
bftool v2（纯 Rust 原生跨盘压缩备份）

源文件 100% 只读保留，默认强制跨盘保护；支持 Bandizip 秒开 UTF-8+Zip64 `.zip` 与
多线程 `.tar.zst`，内置 `.bftool-manifest.json` 自包含校验清单与句柄级原子发布。

常用命令：
  bftool status                                    # 查看当前磁盘卷与 Bandizip 检测状态
  bftool pack C:\\Work --to E:\\Backups             # 跨盘打包为 .zip（Deflate + Smart Store）
  bftool pack C:\\A C:\\B --to E:\\Out --layout per-source
  bftool verify E:\\Backups\\backup_xxx.zip --deep  # 深度流式解压校验（不落盘）
  bftool unpack E:\\Backups\\backup_xxx.zip --to D:\\Restore
  bftool history E:\\Backups                        # 列出目标盘所有历史备份包
"
)]
pub struct Cli {
    /// 可选配置文件路径（缺省按 当前目录\bftool.toml → exe目录\bftool.toml → %APPDATA%\bftool\config.toml 查找）
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub cmd: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// 查看本机可写磁盘卷、Bandizip 探测状态与配置来源
    Status,

    /// 将源文件/文件夹流式打包并跨盘原子备份到目标目录（源文件 100% 只读保留）
    Pack {
        /// 要打包的源文件或文件夹路径（可传多个）
        #[arg(required = true)]
        sources: Vec<PathBuf>,

        /// 目标盘备份目录（缺省取配置 default_target_dir）
        #[arg(long = "to")]
        to: Option<PathBuf>,

        /// 压缩包格式：zip（默认·Bandizip 秒开）或 tar-zst（多线程 Zstandard）
        #[arg(long, value_enum)]
        format: Option<CliFormat>,

        /// 压缩档位：store / fast / balanced / max
        #[arg(long, value_enum)]
        level: Option<CliLevel>,

        /// ZIP 内部算法：deflate（默认）/ store / zstd
        #[arg(long = "zip-codec", value_enum)]
        zip_codec: Option<CliZipCodec>,

        /// 打包方式：merged（全部合并为一个包）或 per-source（每个源独立成包）
        #[arg(long, value_enum)]
        layout: Option<CliLayout>,

        /// 输出包名前缀（默认 backup）
        #[arg(long)]
        prefix: Option<String>,

        /// 文件夹源不递归进入子目录（仅打包根层普通文件）
        #[arg(long = "no-recursive")]
        no_recursive: bool,

        /// 仅打包指定扩展名（逗号/分号分隔，如 jpg,png,pdf）
        #[arg(long = "ext")]
        ext: Option<String>,

        /// 排除无扩展名文件
        #[arg(long = "exclude-extensionless")]
        exclude_extensionless: bool,

        /// 关闭智能免二次压缩（Smart Store Bypass）
        #[arg(long = "no-smart-store")]
        no_smart_store: bool,

        /// Zstandard 并发线程数（0 = 自动）
        #[arg(long = "zstd-threads")]
        zstd_threads: Option<u32>,

        /// 演练预览：仅校验跨盘策略并统计文件与输出包名，不在目标盘写入任何文件
        #[arg(short = 'n', long = "dry-run")]
        dry_run: bool,

        /// 发布后若检测到本机 bz.exe，额外执行外部交叉验包
        #[arg(long = "bandizip-test")]
        bandizip_test: bool,

        /// 内部/单盘合成测试覆盖开关：允许源与目标位于同一物理卷（默认严禁同盘）
        #[arg(long = "allow-same-volume", hide = true)]
        allow_same_volume: bool,
    },

    /// 完整性校验：支持校验单个 .zip/.tar.zst 压缩包（可离线独立自证）或整个目标备份目录
    Verify {
        /// 压缩包文件路径或目标备份目录路径
        target: PathBuf,

        /// 校验模式：fast（默认，外层 SHA-256 + 结构 + 清单）或 deep（流式全量解压重算原始 SHA-256）
        #[arg(long, value_enum, default_value_t = CliVerifyMode::Fast)]
        mode: CliVerifyMode,

        /// 等同于 `--mode deep`
        #[arg(long)]
        deep: bool,

        /// 纯 Rust 校验完成后，若检测到 bz.exe 则附加执行外部交叉验包
        #[arg(long = "bandizip-test")]
        bandizip_test: bool,
    },

    /// 安全还原：通过 SafeDir 拦截 Zip Slip / 重解析点攻击，KeepBoth 不覆盖未知文件，还原后逐文件核对 SHA-256
    Unpack {
        /// 待还原的 .zip 或 .tar.zst 压缩包路径
        archive: PathBuf,

        /// 还原输出目录
        #[arg(long = "to")]
        to: PathBuf,
    },

    /// 列出目标备份目录下所有历史压缩包记录
    History {
        /// 目标盘备份目录（缺省取配置 default_target_dir）
        target_dir: Option<PathBuf>,
    },
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn print_status(cfg: &Config, source: &ConfigSource, reporter: &dyn Reporter) {
    reporter.info(&format!(
        "配置来源：{}",
        match source {
            ConfigSource::Explicit(p) => format!("命令行指定 ({})", p.display()),
            ConfigSource::Candidate(p) => format!("自动发现 ({})", p.display()),
            ConfigSource::Default => "内置默认".to_string(),
        }
    ));
    reporter.info(&format!(
        "默认格式：{} | 档位：{} | 布局：{} | 前缀：{}",
        cfg.default_format.display_name(),
        cfg.default_level.display_name(),
        cfg.default_layout.display_name(),
        cfg.name_prefix
    ));

    let vols = list_mounted_volumes();
    if vols.is_empty() {
        reporter.warn("未检测到本地固定/可移动卷");
    } else {
        reporter.info("已检测本机可写物理卷：");
        for v in vols {
            reporter.info(&format!(
                "  [{}] 可用 {} / 总计 {}  ({})",
                v.display_drive,
                format_bytes(v.free_bytes),
                format_bytes(v.total_bytes),
                v.canonical_id
            ));
        }
    }

    match detect_bandizip(cfg.bandizip_path.as_deref()) {
        Some(bz) => reporter.ok(&format!(
            "已检测到 Bandizip 联动支持：GUI={:?}, CLI={:?}",
            bz.gui_exe, bz.cli_exe
        )),
        None => reporter.info("未检测到本机 Bandizip（纯 Rust 内核独立完成全部打包/校验/还原）"),
    }
}

#[cfg(windows)]
mod ctrlc_guard {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, Once, OnceLock};

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler_routine: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    static ACTIVE_CANCEL: OnceLock<Mutex<Option<Arc<AtomicBool>>>> = OnceLock::new();
    static INSTALL_ONCE: Once = Once::new();

    unsafe extern "system" fn console_handler(ctrl_type: u32) -> i32 {
        if matches!(
            ctrl_type,
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT
        ) {
            if let Some(slot) = ACTIVE_CANCEL.get() {
                if let Ok(guard) = slot.lock() {
                    if let Some(ref flag) = *guard {
                        flag.store(true, Ordering::Release);
                        return 1;
                    }
                }
            }
        }
        0
    }

    pub struct Guard;

    pub fn install(cancel: &Arc<AtomicBool>) -> Guard {
        let slot = ACTIVE_CANCEL.get_or_init(|| Mutex::new(None));
        if let Ok(mut g) = slot.lock() {
            *g = Some(Arc::clone(cancel));
        }
        INSTALL_ONCE.call_once(|| unsafe {
            let _ = SetConsoleCtrlHandler(Some(console_handler), 1);
        });
        Guard
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(slot) = ACTIVE_CANCEL.get() {
                if let Ok(mut g) = slot.lock() {
                    *g = None;
                }
            }
        }
    }
}

pub fn dispatch(args: Cli, reporter: &dyn Reporter) -> Result<()> {
    let loaded = Config::load_with_source(args.config.as_deref())?;
    let cfg = loaded.config;
    let cancel = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    let _ctrlc = ctrlc_guard::install(&cancel);

    match args.cmd.unwrap_or(Command::Status) {
        Command::Status => {
            print_status(&cfg, &loaded.source, reporter);
            Ok(())
        }
        Command::Pack {
            sources,
            to,
            format,
            level,
            zip_codec,
            layout,
            prefix,
            no_recursive,
            ext,
            exclude_extensionless,
            no_smart_store,
            zstd_threads,
            dry_run,
            bandizip_test,
            allow_same_volume,
        } => {
            let target_dir = to.or(cfg.default_target_dir.clone()).context(
                "必须通过 `--to <目标目录>` 指定跨盘备份目标，或在配置中设置 default_target_dir",
            )?;

            let parsed_exts = match ext {
                Some(ref raw) if !raw.trim().is_empty() => Some(parse_extensions(raw)?),
                _ => None,
            };
            let dir_opts = DirectoryOptions {
                recursive: !no_recursive,
                extensions: parsed_exts,
                include_extensionless: !exclude_extensionless,
            }
            .canonicalized()?;

            let mut source_items = Vec::with_capacity(sources.len());
            for path in sources {
                let meta = std::fs::symlink_metadata(&path)
                    .with_context(|| format!("源路径不存在或无法访问：{}", path.display()))?;
                if meta.is_dir() {
                    source_items.push(ArchiveSourceItem::Directory {
                        path,
                        options: dir_opts.clone(),
                    });
                } else {
                    source_items.push(ArchiveSourceItem::File { path });
                }
            }

            if allow_same_volume {
                reporter.warn(
                    "已显式启用 --allow-same-volume（仅限单盘测试用途，跳过同盘物理隔离保护）",
                );
            }

            let req = ArchiveBackupRequest {
                sources: source_items,
                target_dir,
                format: format.map(Into::into).unwrap_or(cfg.default_format),
                level: level.map(Into::into).unwrap_or(cfg.default_level),
                zip_codec: zip_codec.map(Into::into).unwrap_or(cfg.default_zip_codec),
                layout: layout.map(Into::into).unwrap_or(cfg.default_layout),
                name_prefix: prefix.unwrap_or(cfg.name_prefix),
                smart_store_bypass: !no_smart_store && cfg.smart_store_bypass,
                zstd_threads: zstd_threads.unwrap_or(cfg.zstd_threads),
                allow_same_volume,
                run_bandizip_test: bandizip_test || cfg.external_bandizip_verify,
                bandizip_path: cfg.bandizip_path,
            };

            let plan = plan_archive_backup(&req, &cancel, reporter)?;
            for issue in &plan.issues {
                if issue.blocking {
                    reporter.error(&issue.message);
                } else {
                    reporter.warn(&issue.message);
                }
            }
            reporter.info(&format!(
                "预览结果：{} 个压缩包 | 共 {} 个文件 | 原始总大小 {}",
                plan.jobs.len(),
                plan.total_files,
                format_bytes(plan.total_raw_bytes)
            ));
            for job in &plan.jobs {
                reporter.info(&format!(
                    "  计划包：{}（{} 文件，{}，Smart Store 直通 {} 项）",
                    job.requested_archive_name,
                    job.total_files,
                    format_bytes(job.total_raw_bytes),
                    job.smart_store_files
                ));
            }
            if plan.has_blocking_issues() {
                bail!("预览发现阻断性问题，已中止打包");
            }
            if dry_run {
                reporter.ok("演练预览完成（未写入目标磁盘）");
                return Ok(());
            }

            let summary = run_archive_backup(&plan, &cancel, reporter)?;
            if summary.outcome != ArchiveOutcome::Completed {
                for job in &summary.jobs {
                    if let Some(ref p) = job.published_path {
                        reporter.ok(&format!("已安全发布前序包：{}", p.display()));
                    } else if let Some(ref emsg) = job.error_message {
                        reporter.error(&format!("任务 {} 失败：{emsg}", job.job_id));
                    }
                }
                bail!("打包任务未全部完成：{:?}", summary.outcome);
            }
            let ratio_pct = if summary.total_raw_bytes > 0 {
                summary.total_archive_bytes as f64 / summary.total_raw_bytes as f64 * 100.0
            } else {
                100.0
            };
            reporter.ok(&format!(
                "全部打包与落盘回读校验完成：{} 个压缩包，共 {} 文件，{} → {}（{:.1}%）",
                summary.jobs.len(),
                summary.total_files,
                format_bytes(summary.total_raw_bytes),
                format_bytes(summary.total_archive_bytes),
                ratio_pct
            ));
            Ok(())
        }
        Command::Verify {
            target,
            mode,
            deep,
            bandizip_test,
        } => {
            let eff_mode = if deep { VerifyMode::Deep } else { mode.into() };
            let use_bz = bandizip_test || cfg.external_bandizip_verify;
            let bz = if use_bz {
                detect_bandizip(cfg.bandizip_path.as_deref())
            } else {
                None
            };

            let reports = if target.is_file() {
                vec![verify_archive_file(
                    &target,
                    eff_mode,
                    None,
                    use_bz,
                    bz.as_ref(),
                    &cancel,
                    reporter,
                )?]
            } else if target.is_dir() {
                verify_backup_target(&target, eff_mode, use_bz, bz.as_ref(), &cancel, reporter)?
            } else {
                bail!("校验目标不存在：{}", target.display());
            };

            let mut failed = 0usize;
            for rep in &reports {
                if rep.ok {
                    reporter.ok(&format!(
                        "校验通过 [{}]：{}（{} 文件，{}，外层 SHA-256: {}…）",
                        rep.mode.display_name(),
                        rep.archive_path.display(),
                        rep.files_checked,
                        format_bytes(rep.archive_bytes),
                        &rep.actual_outer_sha256[..12.min(rep.actual_outer_sha256.len())]
                    ));
                } else {
                    failed += 1;
                    reporter.error(&format!(
                        "校验失败 [{}]：{}（发现 {} 处异常）",
                        rep.mode.display_name(),
                        rep.archive_path.display(),
                        rep.issues.len()
                    ));
                    for issue in &rep.issues {
                        reporter.error(&format!("  - {}: {}", issue.entry_path, issue.message));
                    }
                }
            }
            if failed > 0 {
                bail!("完整性校验发现 {failed} 个损坏或异常备份包");
            }
            Ok(())
        }
        Command::Unpack { archive, to } => {
            let summary = restore_archive(
                &RestoreRequest {
                    archive_path: archive,
                    destination_dir: to,
                },
                &cancel,
                reporter,
            )?;
            reporter.ok(&format!(
                "安全还原完成：共还原 {} 个文件（{}），SHA-256 落盘复验 {} 项，KeepBoth 避让重命名 {} 项 → {}",
                summary.files_restored,
                format_bytes(summary.bytes_restored),
                summary.sha256_verified,
                summary.keepboth_renamed,
                summary.destination_dir.display()
            ));
            Ok(())
        }
        Command::History { target_dir } => {
            let dir = target_dir
                .or(cfg.default_target_dir)
                .context("必须指定目标备份目录或在配置中设置 default_target_dir")?;
            let list = list_archive_history(&dir, &cancel)?;
            if list.is_empty() {
                reporter.info(&format!("目录 {} 下暂无历史备份包记录", dir.display()));
                return Ok(());
            }
            reporter.info(&format!("共找到 {} 条历史备份包记录：", list.len()));
            for rec in list {
                let ratio = rec
                    .compression_ratio()
                    .map(|r| format!("{:.1}%", r * 100.0))
                    .unwrap_or_else(|| "-".into());
                let exists_tag = if rec.archive_exists {
                    "存在"
                } else {
                    "缺失"
                };
                reporter.info(&format!(
                    "  [{}] {} | {} | {} 文件 | 原始 {} → 包 {} ({}) | {}",
                    exists_tag,
                    rec.archive_name,
                    rec.format.extension(),
                    rec.total_files,
                    format_bytes(rec.total_raw_bytes),
                    format_bytes(rec.archive_bytes),
                    ratio,
                    rec.finished_at_utc
                ));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bftool_core::reporter::NoopReporter;

    #[test]
    fn readme_cli_examples_parse_without_error() {
        // M3 回归：确保 README 与 CLI 帮助中给出的全部命令示例均能严格解析
        let examples: &[&[&str]] = &[
            &["bftool", "status"],
            &["bftool", "history", r"E:\Backups"],
            &["bftool", "pack", r"C:\Work", "--to", r"E:\Backups"],
            &[
                "bftool",
                "pack",
                r"C:\Work",
                "--to",
                r"E:\Backups",
                "--ext",
                "jpg,png",
                "--exclude-extensionless",
                "--no-recursive",
                "--dry-run",
            ],
            &[
                "bftool",
                "pack",
                r"C:\Work\ProjectA",
                "--to",
                r"E:\Backups",
                "--prefix",
                "work",
                "--format",
                "zip",
                "--level",
                "balanced",
            ],
            &[
                "bftool",
                "pack",
                r"C:\DirA",
                r"C:\DirB",
                "--to",
                r"E:\Backups",
                "--format",
                "tar-zst",
                "--layout",
                "per-source",
                "--dry-run",
            ],
            &["bftool", "verify", r"E:\Backups", "--deep"],
            &[
                "bftool",
                "verify",
                r"E:\Backups\work_20261213_100000.zip",
                "--deep",
                "--bandizip-test",
            ],
            &[
                "bftool",
                "unpack",
                r"E:\Backups\work_20261213_100000.zip",
                "--to",
                r"D:\Restored",
            ],
        ];
        for &argv in examples {
            Cli::try_parse_from(argv).unwrap_or_else(|e| {
                panic!("README CLI 示例解析失败 {:?}: {e}", argv);
            });
        }
    }

    #[test]
    fn cli_pack_history_verify_unpack_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("project_cn_中文");
        let dst = tmp.path().join("backup_dst");
        let restore_dir = tmp.path().join("restored");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("说明.txt"), "CLI 端到端测试内容").unwrap();

        // 默认同盘应阻断
        let blocked_cli = Cli::try_parse_from([
            "bftool",
            "pack",
            src.to_str().unwrap(),
            "--to",
            dst.to_str().unwrap(),
        ])
        .unwrap();
        assert!(dispatch(blocked_cli, &NoopReporter).is_err());

        // 显式 --allow-same-volume 打包
        let pack_cli = Cli::try_parse_from([
            "bftool",
            "pack",
            src.to_str().unwrap(),
            "--to",
            dst.to_str().unwrap(),
            "--format",
            "zip",
            "--level",
            "balanced",
            "--prefix",
            "cli_e2e",
            "--allow-same-volume",
        ])
        .unwrap();
        dispatch(pack_cli, &NoopReporter).unwrap();

        // history
        let hist_cli = Cli::try_parse_from(["bftool", "history", dst.to_str().unwrap()]).unwrap();
        dispatch(hist_cli, &NoopReporter).unwrap();

        // verify (fast & deep)
        let verify_cli =
            Cli::try_parse_from(["bftool", "verify", dst.to_str().unwrap(), "--deep"]).unwrap();
        dispatch(verify_cli, &NoopReporter).unwrap();

        // unpack
        let history = list_archive_history(&dst, &AtomicBool::new(false)).unwrap();
        assert_eq!(history.len(), 1);
        let unpack_cli = Cli::try_parse_from([
            "bftool",
            "unpack",
            history[0].archive_path.to_str().unwrap(),
            "--to",
            restore_dir.to_str().unwrap(),
        ])
        .unwrap();
        dispatch(unpack_cli, &NoopReporter).unwrap();
        assert_eq!(
            std::fs::read_to_string(restore_dir.join("project_cn_中文/说明.txt")).unwrap(),
            "CLI 端到端测试内容"
        );
    }
}
