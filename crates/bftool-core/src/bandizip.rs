//! Bandizip 可选检测与联动增强（核心打包/校验/还原 100% 纯 Rust，绝不强依赖外部软件）。
//!
//! 检测到本机安装 Bandizip（`Bandizip.exe` / `bz.exe`）时：
//! - GUI 提供「用 Bandizip 打开查看」快捷按钮；
//! - GUI/CLI 提供可选的 `bz.exe t` 外部交叉验包。

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::engine::destination::SafeDir;

/// 本机探测到的 Bandizip 安装路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandizipInstall {
    pub gui_exe: Option<PathBuf>,
    pub cli_exe: Option<PathBuf>,
}

impl BandizipInstall {
    pub fn can_open_gui(&self) -> bool {
        self.gui_exe.as_ref().is_some_and(|p| p.is_file())
    }

    pub fn can_cli_test(&self) -> bool {
        self.cli_exe.as_ref().is_some_and(|p| p.is_file())
    }
}

/// 外部 `bz.exe t` 交叉验包回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandizipTestOutput {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub summary: String,
}

fn pair_from_dir(dir: &Path) -> Option<BandizipInstall> {
    let gui = dir.join("Bandizip.exe");
    let cli = dir.join("bz.exe");
    let gui_exe = gui.is_file().then_some(gui);
    let cli_exe = cli.is_file().then_some(cli);
    if gui_exe.is_some() || cli_exe.is_some() {
        Some(BandizipInstall { gui_exe, cli_exe })
    } else {
        None
    }
}

fn from_configured(path: &Path) -> Option<BandizipInstall> {
    if path.is_dir() {
        return pair_from_dir(path);
    }
    if path.is_file() {
        if let Some(parent) = path.parent() {
            if let Some(mut pair) = pair_from_dir(parent) {
                let lower = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                if lower == "bz.exe" {
                    pair.cli_exe = Some(path.to_path_buf());
                } else if lower == "bandizip.exe" {
                    pair.gui_exe = Some(path.to_path_buf());
                }
                return Some(pair);
            }
        }
    }
    None
}

/// 自动探测本机 Bandizip 安装位置（优先配置路径 → 标准安装目录 → PATH → Windows 注册表）。
pub fn detect_bandizip(configured: Option<&Path>) -> Option<BandizipInstall> {
    if let Some(cfg_path) = configured {
        if let Some(found) = from_configured(cfg_path) {
            return Some(found);
        }
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Ok(base) = std::env::var(env_key) {
            dirs.push(PathBuf::from(base).join("Bandizip"));
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for seg in std::env::split_paths(&path_env) {
            if seg.join("bz.exe").is_file() || seg.join("Bandizip.exe").is_file() {
                dirs.push(seg);
            }
        }
    }

    for dir in dirs {
        if let Some(found) = pair_from_dir(&dir) {
            return Some(found);
        }
    }

    #[cfg(windows)]
    if let Some(reg_path) = detect_from_windows_registry() {
        if let Some(found) = from_configured(&reg_path) {
            return Some(found);
        }
    }

    None
}

#[cfg(windows)]
fn detect_from_windows_registry() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const HKEY_LOCAL_MACHINE: isize = -2147483646; // 0x80000002
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegGetValueW(
            hkey: isize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut std::ffi::c_void,
            pcb_data: *mut u32,
        ) -> i32;
    }

    let queries = [
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\Bandizip.exe",
            None,
        ),
        (
            HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\Bandizip.exe",
            None,
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Bandizip",
            Some("ProgramFolder"),
        ),
        (
            HKEY_CURRENT_USER,
            r"SOFTWARE\Bandizip",
            Some("ProgramFolder"),
        ),
    ];

    for (root, subkey, val) in queries {
        let sub_w: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
        let val_w: Option<Vec<u16>> = val.map(|v| v.encode_utf16().chain(Some(0)).collect());
        let val_ptr = val_w.as_ref().map_or(std::ptr::null(), |v| v.as_ptr());
        let mut buf = vec![0u16; 512];
        let mut bytes = (buf.len() * 2) as u32;
        let status = unsafe {
            RegGetValueW(
                root,
                sub_w.as_ptr(),
                val_ptr,
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status == 0 && bytes >= 2 {
            let len = ((bytes as usize) / 2).saturating_sub(1);
            let s = OsString::from_wide(&buf[..len]);
            let p = PathBuf::from(s);
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

/// 使用本机 Bandizip GUI 打开指定普通压缩包。
pub fn open_in_bandizip(install: &BandizipInstall, archive_path: &Path) -> Result<()> {
    let gui = install
        .gui_exe
        .as_ref()
        .filter(|p| p.is_file())
        .context("未找到 Bandizip.exe")?;
    let parent = archive_path.parent().context("压缩包路径缺少父目录")?;
    let name = archive_path.file_name().context("压缩包路径缺少文件名")?;
    // 通过 SafeDir 校验目标确实是普通文件而非重解析点
    let safe = SafeDir::open(parent, false)?;
    let _f = safe.read_regular(Path::new(name))?;

    Command::new(gui)
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("启动 Bandizip 打开失败：{}", archive_path.display()))?;
    Ok(())
}

const PIPE_TAIL_LIMIT_BYTES: usize = 4096;

/// 持续消费子进程管道直到 EOF，仅保留末尾 `limit` 字节，彻底防止大输出写满 OS 管道缓冲造成死锁。
fn drain_pipe_tail<R: Read>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        if n >= limit {
            tail.clear();
            tail.extend_from_slice(&chunk[n - limit..n]);
        } else {
            let overflow = tail.len().saturating_add(n).saturating_sub(limit);
            if overflow > 0 {
                tail.drain(0..overflow);
            }
            tail.extend_from_slice(&chunk[..n]);
        }
    }
    tail
}

pub(crate) fn run_cli_test_command(
    exe: &Path,
    args: &[&OsStr],
    cancel: &AtomicBool,
) -> Result<BandizipTestOutput> {
    if cancel.load(Ordering::Acquire) {
        bail!("外部 Bandizip 交叉验包已取消");
    }

    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动外部校验进程失败：{}", exe.display()))?;

    let stdout_thread = child
        .stdout
        .take()
        .map(|out| std::thread::spawn(move || drain_pipe_tail(out, PIPE_TAIL_LIMIT_BYTES)));
    let stderr_thread = child
        .stderr
        .take()
        .map(|err| std::thread::spawn(move || drain_pipe_tail(err, PIPE_TAIL_LIMIT_BYTES)));

    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(t) = stdout_thread {
                let _ = t.join();
            }
            if let Some(t) = stderr_thread {
                let _ = t.join();
            }
            bail!("外部 Bandizip 交叉验包已取消");
        }
        if let Some(status) = child.try_wait()? {
            let out_bytes = stdout_thread
                .and_then(|t| t.join().ok())
                .unwrap_or_default();
            let err_bytes = stderr_thread
                .and_then(|t| t.join().ok())
                .unwrap_or_default();
            let ok = status.success();
            let stdout = String::from_utf8_lossy(&out_bytes);
            let stderr = String::from_utf8_lossy(&err_bytes);
            let detail = if !stderr.trim().is_empty() {
                stderr.lines().last().unwrap_or("").trim().to_string()
            } else if !stdout.trim().is_empty() {
                stdout.lines().last().unwrap_or("").trim().to_string()
            } else if ok {
                "bz.exe t 校验通过".to_string()
            } else {
                "bz.exe t 返回非零退出码".to_string()
            };
            return Ok(BandizipTestOutput {
                ok,
                exit_code: status.code(),
                summary: detail,
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 可选调用 `bz.exe t <archive>` 进行外部交叉验包（支持取消标志中断子进程，后台双线程排空管道绝不死锁）。
pub fn verify_with_bandizip_cli(
    install: &BandizipInstall,
    archive_path: &Path,
    cancel: &AtomicBool,
) -> Result<BandizipTestOutput> {
    let cli = install
        .cli_exe
        .as_ref()
        .filter(|p| p.is_file())
        .context("未找到 bz.exe")?;
    if cancel.load(Ordering::Acquire) {
        bail!("外部 Bandizip 交叉验包已取消");
    }
    let parent = archive_path.parent().context("压缩包路径缺少父目录")?;
    let name = archive_path.file_name().context("压缩包路径缺少文件名")?;
    let safe = SafeDir::open(parent, false)?;
    let _f = safe.read_regular(Path::new(name))?;

    run_cli_test_command(cli, &[OsStr::new("t"), archive_path.as_os_str()], cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_bandizip_resolves_configured_synthetic_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let gui = tmp.path().join("Bandizip.exe");
        let cli = tmp.path().join("bz.exe");
        std::fs::write(&gui, b"stub").unwrap();
        std::fs::write(&cli, b"stub").unwrap();

        let found = detect_bandizip(Some(tmp.path())).unwrap();
        assert_eq!(found.gui_exe, Some(gui.clone()));
        assert_eq!(found.cli_exe, Some(cli.clone()));
        assert!(found.can_open_gui());
        assert!(found.can_cli_test());

        let found_from_exe = detect_bandizip(Some(&cli)).unwrap();
        assert_eq!(found_from_exe.gui_exe, Some(gui));
        assert_eq!(found_from_exe.cli_exe, Some(cli));
    }

    #[cfg(windows)]
    #[test]
    fn cli_test_command_drains_large_stdout_without_pipe_deadlock() {
        // M2 回归：输出 >200 KiB（远超 Windows 管道缓冲），验证并发排空不死锁且保留尾部摘要
        let cancel = AtomicBool::new(false);
        let script =
            "for /L %i in (1,1,4000) do @echo 0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF_%i";
        let res = run_cli_test_command(
            Path::new("cmd.exe"),
            &[OsStr::new("/C"), OsStr::new(script)],
            &cancel,
        )
        .unwrap();
        assert!(res.ok);
        assert!(
            res.summary.contains("4000"),
            "unexpected tail: {}",
            res.summary
        );
    }
}
