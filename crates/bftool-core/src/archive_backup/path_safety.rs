//! 归档路径安全净化器（Zip Slip / Windows 设备名 / ADS / Symlink 拦截）。

use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::engine::destination::is_windows_reserved_component;

/// 严格校验压缩包条目路径并返回安全的相对 `PathBuf`。
///
/// 防御清单（经 Stage 1 架构复核加固）：
/// - 拒绝空路径、NUL、控制字符 (`< 0x20`)、Windows 非法字符 (`< > " | ? *`)
/// - 拒绝任何 `\` 反斜杠（阻断 Windows `..\` Zip Slip）
/// - 拒绝任何 `:` 冒号（阻断 `C:/` 盘符绝对路径与 NTFS ADS `a.txt:Zone.Identifier`）
/// - 拒绝前导 `/`、空路径段 `//`、`.`、`..`
/// - 拒绝尾部点/空格分量及 Windows 保留设备名（含 `CON .txt`、`COM0`/`LPT0`、`COM¹²³`、`CONIN$`/`CONOUT$`）
pub fn validate_archive_entry_path(raw: &str, allow_trailing_slash: bool) -> Result<PathBuf> {
    if raw.is_empty() {
        bail!("压缩包条目路径为空");
    }
    if raw.starts_with('/') {
        bail!("压缩包条目包含绝对路径前缀：{raw:?}");
    }
    if raw.contains('\\') {
        bail!("压缩包条目包含非法反斜杠（疑似 Windows Zip Slip）：{raw:?}");
    }
    if raw.contains(':') {
        bail!("压缩包条目包含冒号（禁止盘符或 NTFS ADS 流）：{raw:?}");
    }
    if raw
        .chars()
        .any(|c| (c as u32) < 0x20 || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
    {
        bail!("压缩包条目包含控制字符或非法文件名字符：{raw:?}");
    }

    let trimmed = if allow_trailing_slash {
        raw.strip_suffix('/').unwrap_or(raw)
    } else {
        if raw.ends_with('/') {
            bail!("文件条目不能以 `/` 结尾：{raw:?}");
        }
        raw
    };
    if trimmed.is_empty() {
        bail!("压缩包条目路径为空：{raw:?}");
    }

    let mut out = PathBuf::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            bail!("压缩包条目包含路径穿越或空分段：{raw:?}");
        }
        if is_windows_reserved_component(seg) {
            bail!("压缩包条目包含 Windows 保留设备名或非法尾随点/空格：{raw:?}");
        }
        out.push(seg);
    }
    Ok(out)
}

/// 按 ZIP 条目创建平台（Unix vs DOS/NTFS）精确判定是否为符号链接、重解析点或特殊文件。
pub fn zip_entry_is_link_or_special<R: std::io::Read>(entry: &zip::read::ZipFile<'_, R>) -> bool {
    if entry.is_symlink() {
        return true;
    }
    if let Some(mode) = entry.unix_mode() {
        let ftype = mode & 0o170000;
        // 0 = unset/DOS default; 0o100000 = regular file; 0o040000 = directory.
        // Anything else (0o120000 symlink, FIFO, char/block device, socket) is forbidden.
        if ftype != 0 && ftype != 0o100000 && ftype != 0o040000 {
            return true;
        }
    }
    // DOS/NTFS 外部属性中的 FILE_ATTRIBUTE_REPARSE_POINT (0x0400) 由原始中央目录审计
    // `inspect_zip_central_directory_raw` -> `raw_zip_attr_is_link_or_reparse` 严格拦截。
    false
}

/// 根据 ZIP Central Directory 原始 `version_made_by` 与 `external_file_attributes` 判断链接/重解析点。
pub fn raw_zip_attr_is_link_or_reparse(version_made_by: u16, external_attrs: u32) -> bool {
    let host_os = (version_made_by >> 8) as u8;
    let unix_mode = (external_attrs >> 16) & 0xFFFF;
    let unix_ftype = unix_mode & 0o170000;
    // Host OS: 3 = Unix, 19 = macOS (OSX)
    if matches!(host_os, 3 | 19) {
        if unix_ftype != 0 && unix_ftype != 0o100000 && unix_ftype != 0o040000 {
            return true;
        }
    } else if matches!(host_os, 0 | 10 | 11 | 14) {
        // DOS / Windows NTFS / VFAT: low 16 bits carry Win32 file attributes
        let dos_attrs = external_attrs & 0xFFFF;
        if (dos_attrs & 0x0400) != 0 {
            // FILE_ATTRIBUTE_REPARSE_POINT
            return true;
        }
        // Also guard against Unix-style symlink mode embedded inside a DOS-tagged zip
        if unix_ftype == 0o120000 {
            return true;
        }
    } else if unix_ftype == 0o120000 {
        return true;
    }
    false
}

/// 清洗源名称以安全拼入输出压缩包文件名。
pub fn sanitize_filename_stem(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if (c as u32) < 0x20
                || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if cleaned.is_empty() || is_windows_reserved_component(&cleaned) {
        cleaned = format!("item_{}", cleaned);
    }
    if cleaned.chars().count() > 64 {
        cleaned = cleaned.chars().take(64).collect();
        cleaned = cleaned.trim_end_matches(['.', ' ']).to_string();
        if cleaned.is_empty() {
            cleaned = "item".to_string();
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_all_zip_slip_ads_and_windows_device_vectors() {
        let bad = [
            "",
            "../escape.txt",
            "a/../../escape.txt",
            r"a\..\escape.txt",
            r"..\escape.txt",
            "/etc/passwd",
            "C:/Windows/win.ini",
            "ads.txt:Zone.Identifier",
            "a//b.txt",
            "./a.txt",
            "a/./b.txt",
            "trailing_dot.",
            "trailing_space ",
            "CON",
            "con.txt",
            "CON .txt",
            "NUL.tar.gz",
            "COM0",
            "LPT0.log",
            "COM\u{00B9}.txt",
            "CONIN$",
            "CONOUT$.dat",
            "bad<name>.txt",
            "pipe|name.txt",
            "wild*card?.txt",
        ];
        for sample in bad {
            assert!(
                validate_archive_entry_path(sample, false).is_err(),
                "expected rejection for {sample:?}"
            );
        }
        assert!(validate_archive_entry_path("项目/文档/中文报告_2026.pdf", false).is_ok());
        assert!(validate_archive_entry_path(".bftool-manifest.json", false).is_ok());
    }

    #[test]
    fn detects_unix_symlink_and_windows_reparse_raw_attrs() {
        // Unix symlink (host_os = 3, mode = 0o120777)
        assert!(raw_zip_attr_is_link_or_reparse(
            (3 << 8) | 20,
            0o120777 << 16
        ));
        // Unix regular file (host_os = 3, mode = 0o100644)
        assert!(!raw_zip_attr_is_link_or_reparse(
            (3 << 8) | 20,
            0o100644 << 16
        ));
        // Windows NTFS reparse point (host_os = 10, FILE_ATTRIBUTE_REPARSE_POINT = 0x400)
        assert!(raw_zip_attr_is_link_or_reparse((10 << 8) | 20, 0x0410));
        // Windows normal archive file (host_os = 10, FILE_ATTRIBUTE_ARCHIVE = 0x20)
        assert!(!raw_zip_attr_is_link_or_reparse((10 << 8) | 20, 0x0020));
    }
}
