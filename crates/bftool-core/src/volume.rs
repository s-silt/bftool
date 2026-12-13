//! 跨盘物理卷身份解析与父子目录嵌套阻断。
//!
//! 关键不变量（经 Stage 1 架构复核加固）：
//! 1. 同盘判定以 Windows 内核 `VOLUME_NAME_GUID`（或 UNC 共享根）为唯一主判据，
//!    不因 NTFS 文件夹挂载点（如 `C:\mnt\d`）共享 DOS 盘符前缀而误判；
//! 2. 仅当无法获取 `VOLUME_NAME_GUID` 时回退到非零 `dwVolumeSerialNumber`；
//! 3. 源与目标的父子嵌套校验通过逐级向上打开目录句柄并比对 `FileIdentity` 完成，
//!    免疫 8.3 短名、大小写、`subst` 虚拟盘符绕过。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::engine::destination::SafeDir;

/// 物理卷身份信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeIdentity {
    /// 规范化卷标识（Windows 为 `\\?\Volume{GUID}\` 或 `\\?\UNC\server\share\`；
    /// 非 Windows 为挂载根或设备 ID）。
    pub canonical_id: String,
    /// 卷序列号（仅当无法获得 GUID 时作为兜底比对）。
    pub serial_number: Option<u32>,
    /// 面向 UI 展示的盘符/卷标签（例如 `C:`、`E:` 或 `\\server\share`）。
    pub display_drive: String,
    /// 该卷当前剩余可用字节。
    pub free_bytes: u64,
    /// 该卷总容量字节。
    pub total_bytes: u64,
    /// 是否为网络 UNC 共享卷。
    pub is_unc: bool,
}

impl VolumeIdentity {
    /// 判断两个卷身份是否指向同一物理卷。
    ///
    /// 主判据：`canonical_id`（`VOLUME_NAME_GUID` / UNC 根），不依赖 DOS 盘符以免误判
    /// NTFS 挂载点；仅在任一方 `canonical_id` 为空时以非零 `serial_number` 兜底。
    pub fn is_same_physical_volume(&self, other: &Self) -> bool {
        if !self.canonical_id.is_empty() && !other.canonical_id.is_empty() {
            return self.canonical_id.eq_ignore_ascii_case(&other.canonical_id);
        }
        if !self.is_unc && !other.is_unc {
            if let (Some(a), Some(b)) = (self.serial_number, other.serial_number) {
                if a != 0 && b != 0 {
                    return a == b;
                }
            }
        }
        !self.display_drive.is_empty()
            && self
                .display_drive
                .eq_ignore_ascii_case(&other.display_drive)
    }
}

/// 单个源路径与目标目录之间的跨盘校验结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossVolumeStatus {
    pub source_volume: VolumeIdentity,
    pub target_volume: VolumeIdentity,
    pub same_volume: bool,
    pub nested_overlap: bool,
    pub blocked: bool,
    pub reason: Option<String>,
}

/// 向上回溯至最近已存在的目录（若 `path` 是现有文件，则返回其父目录）。
pub(crate) fn nearest_existing_dir(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cur = abs.as_path();
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(cur) {
            if meta.is_dir() {
                return Ok(cur.to_path_buf());
            }
            if meta.is_file() {
                return cur
                    .parent()
                    .map(Path::to_path_buf)
                    .context("源文件路径缺少父目录");
            }
            // Reparse point / symlink -> let SafeDir::open fail closed on it.
            return Ok(cur.to_path_buf());
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => bail!("路径不存在且无有效祖先目录：{}", path.display()),
        }
    }
}

/// 通过实时打开的 `SafeDir` 句柄解析路径所在物理卷身份。
pub fn resolve_volume_identity(path: &Path) -> Result<VolumeIdentity> {
    let anchor = nearest_existing_dir(path)?;
    let safe = SafeDir::open(&anchor, false)
        .with_context(|| format!("无法安全打开目录以识别卷身份：{}", anchor.display()))?;
    resolve_volume_from_safedir(&safe)
}

pub(crate) fn resolve_volume_from_safedir(safe: &SafeDir) -> Result<VolumeIdentity> {
    platform::resolve_from_safedir(safe)
}

/// 按句柄 `FileIdentity` 逐级向上收集某路径到卷根的全部祖先目录身份。
fn ancestor_identities(dir: &Path) -> Result<HashSet<String>> {
    let mut ids = HashSet::new();
    let mut cur = dir.to_path_buf();
    for _ in 0..256 {
        let safe = SafeDir::open(&cur, false)?;
        let id = safe.identity()?;
        if !ids.insert(id) {
            break;
        }
        match cur.parent() {
            Some(p) if p != cur && !p.as_os_str().is_empty() => cur = p.to_path_buf(),
            _ => break,
        }
    }
    Ok(ids)
}

/// 通过打开的 `SafeDir` 句柄身份检测两个路径是否存在同目录或父子目录嵌套。
pub fn paths_overlap_by_identity(source_path: &Path, target_path: &Path) -> Result<bool> {
    let src_dir = nearest_existing_dir(source_path)?;
    let dst_dir = nearest_existing_dir(target_path)?;

    let src_safe = SafeDir::open(&src_dir, false)?;
    let dst_safe = SafeDir::open(&dst_dir, false)?;
    let src_id = src_safe.identity()?;
    let dst_id = dst_safe.identity()?;
    if src_id == dst_id {
        // 如果源是单个文件，且目标目录恰好是该文件所在父目录，也视为同目录重叠禁止。
        return Ok(true);
    }

    // 若源本身是文件，且目标处于源父目录之内但不是同目录（例如 src=D:\a\f.txt, dst=D:\a\out），
    // 文件不递归扫描目录，因此仅在源是目录时检查 dst 是否在 src 内部；
    // 总是检查 src 是否在 dst 内部（防止源处于目标目录内部）。
    let src_is_dir = std::fs::symlink_metadata(source_path)
        .map(|m| m.is_dir())
        .unwrap_or(false);

    let dst_ancestors = ancestor_identities(&dst_dir)?;
    if src_is_dir && dst_ancestors.contains(&src_id) {
        return Ok(true);
    }

    let src_ancestors = ancestor_identities(&src_dir)?;
    Ok(src_ancestors.contains(&dst_id))
}

/// 校验单个源与目标目录的跨盘与嵌套约束。
pub fn check_cross_volume(
    source_path: &Path,
    target_path: &Path,
    allow_same_volume: bool,
) -> Result<CrossVolumeStatus> {
    let source_volume = resolve_volume_identity(source_path)?;
    let target_volume = resolve_volume_identity(target_path)?;
    let same_volume = source_volume.is_same_physical_volume(&target_volume);
    // 无论卷识别是否判定为同盘，始终执行句柄身份级父子嵌套校验（防御纵深）
    let nested_overlap = paths_overlap_by_identity(source_path, target_path)?;

    if nested_overlap {
        return Ok(CrossVolumeStatus {
            reason: Some(format!(
                "路径嵌套阻断：源 {} 与目标 {} 存在包含或同目录重叠关系，严禁自打包",
                source_path.display(),
                target_path.display()
            )),
            source_volume,
            target_volume,
            same_volume,
            nested_overlap: true,
            blocked: true,
        });
    }

    if same_volume && !allow_same_volume {
        return Ok(CrossVolumeStatus {
            reason: Some(format!(
                "同盘备份已阻断：源 [{}] 与目标 [{}] 位于同一物理卷（{}），请选择其他物理盘作为目标目录",
                source_volume.display_drive,
                target_volume.display_drive,
                source_volume.canonical_id
            )),
            source_volume,
            target_volume,
            same_volume: true,
            nested_overlap: false,
            blocked: true,
        });
    }

    Ok(CrossVolumeStatus {
        source_volume,
        target_volume,
        same_volume,
        nested_overlap: false,
        blocked: false,
        reason: None,
    })
}

/// 枚举当前系统所有可用的本地可写卷（用于 GUI/CLI 快捷展示）。
pub fn list_mounted_volumes() -> Vec<VolumeIdentity> {
    platform::list_mounted_volumes()
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::AsRawHandle;

    const VOLUME_NAME_DOS: u32 = 0x0;
    const VOLUME_NAME_GUID: u32 = 0x1;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;

    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: [u32; 2],
        last_access_time: [u32; 2],
        last_write_time: [u32; 2],
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            file: *mut std::ffi::c_void,
            information: *mut ByHandleFileInformation,
        ) -> i32;
        fn GetFinalPathNameByHandleW(
            file: *mut std::ffi::c_void,
            path: *mut u16,
            cch_path: u32,
            flags: u32,
        ) -> u32;
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available_to_caller: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(root_path_name: *const u16) -> u32;
    }

    fn final_path(handle: *mut std::ffi::c_void, flags: u32) -> Option<String> {
        let mut buf = vec![0u16; 1024];
        let len =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags) };
        if len == 0 {
            return None;
        }
        if len as usize >= buf.len() {
            buf.resize(len as usize + 2, 0);
            let len2 = unsafe {
                GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags)
            };
            if len2 == 0 || len2 as usize >= buf.len() {
                return None;
            }
            buf.truncate(len2 as usize);
        } else {
            buf.truncate(len as usize);
        }
        Some(OsString::from_wide(&buf).to_string_lossy().into_owned())
    }

    pub(super) fn extract_volume_root(guid_path: &str) -> (String, bool) {
        // e.g. `\\?\Volume{461704e3-5301-4edf-b2b9-95540d925fb4}\foo\bar`
        if let Some(rest) = guid_path.strip_prefix(r"\\?\Volume{") {
            if let Some(end) = rest.find("}\\") {
                return (format!(r"\\?\Volume{{{}}}\", &rest[..end]), false);
            }
            if let Some(end) = rest.find('}') {
                return (format!(r"\\?\Volume{{{}}}\", &rest[..end]), false);
            }
        }
        if let Some(rest) = guid_path.strip_prefix(r"\\?\UNC\") {
            let mut parts = rest.split('\\');
            if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
                return (format!(r"\\?\UNC\{server}\{share}\"), true);
            }
        }
        // 非 GUID 且非 UNC 的本地 DOS 路径（例如无 MountMgr GUID 的虚拟盘/RAM disk `\\?\G:\a\b`）
        // 严禁把完整路径当作卷标识返回（否则同盘不同目录会误判为“跨盘”），留空交由 serial / 盘符兜底。
        (String::new(), false)
    }

    fn extract_display_drive(dos_path: &str, anchored: &Path) -> String {
        let stripped = dos_path.strip_prefix(r"\\?\").unwrap_or(dos_path);
        if let Some(unc) = stripped.strip_prefix("UNC\\") {
            let mut parts = unc.split('\\');
            if let (Some(server), Some(share)) = (parts.next(), parts.next()) {
                return format!(r"\\{server}\{share}");
            }
        }
        let bytes = stripped.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return format!("{}:", (bytes[0] as char).to_ascii_uppercase());
        }
        let fallback = anchored.to_string_lossy();
        let fb = fallback.strip_prefix(r"\\?\").unwrap_or(&fallback);
        let fb_bytes = fb.as_bytes();
        if fb_bytes.len() >= 2 && fb_bytes[0].is_ascii_alphabetic() && fb_bytes[1] == b':' {
            return format!("{}:", (fb_bytes[0] as char).to_ascii_uppercase());
        }
        fb.to_string()
    }

    fn disk_space(path: &Path) -> (u64, u64) {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok != 0 {
            (avail, total)
        } else {
            (0, 0)
        }
    }

    pub(super) fn resolve_from_safedir(safe: &SafeDir) -> Result<VolumeIdentity> {
        let handle = safe
            .dir_handle()
            .context("SafeDir 缺少有效的 Windows 目录句柄")?
            .as_raw_handle();

        let mut serial_number = None;
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::uninit();
        if unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) } != 0 {
            let info = unsafe { info.assume_init() };
            if info.volume_serial_number != 0 {
                serial_number = Some(info.volume_serial_number);
            }
        }

        let guid_raw = final_path(handle, VOLUME_NAME_GUID);
        let dos_raw = final_path(handle, VOLUME_NAME_DOS);

        let (canonical_id, is_unc) = match guid_raw {
            Some(g) => extract_volume_root(&g),
            None => match dos_raw.as_deref().map(extract_volume_root) {
                Some((root, true)) => (root, true),
                _ => (String::new(), false),
            },
        };
        let display_drive = match dos_raw {
            Some(ref d) => extract_display_drive(d, &safe.anchored_path()),
            None => extract_display_drive("", &safe.anchored_path()),
        };
        let (free_bytes, total_bytes) = disk_space(&safe.anchored_path());

        Ok(VolumeIdentity {
            canonical_id,
            serial_number,
            display_drive,
            free_bytes,
            total_bytes,
            is_unc,
        })
    }

    pub(super) fn list_mounted_volumes() -> Vec<VolumeIdentity> {
        let mask = unsafe { GetLogicalDrives() };
        let mut out = Vec::new();
        for bit in 0..26u32 {
            if mask & (1u32 << bit) == 0 {
                continue;
            }
            let letter = (b'A' + bit as u8) as char;
            let root_str = format!("{letter}:\\");
            let wide: Vec<u16> = root_str.encode_utf16().chain(Some(0)).collect();
            let dtype = unsafe { GetDriveTypeW(wide.as_ptr()) };
            if dtype != DRIVE_FIXED && dtype != DRIVE_REMOVABLE {
                continue;
            }
            if let Ok(vol) = resolve_volume_identity(Path::new(&root_str)) {
                out.push(vol);
            }
        }
        out
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub(super) fn resolve_from_safedir(safe: &SafeDir) -> Result<VolumeIdentity> {
        let id = safe.identity()?;
        let dev = id.split(':').nth(1).unwrap_or("unknown").to_string();
        Ok(VolumeIdentity {
            canonical_id: format!("posix-dev:{dev}"),
            serial_number: None,
            display_drive: "/".to_string(),
            free_bytes: 0,
            total_bytes: 0,
            is_unc: false,
        })
    }

    pub(super) fn list_mounted_volumes() -> Vec<VolumeIdentity> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_guid_is_primary_over_dos_letter() {
        let vol_c = VolumeIdentity {
            canonical_id: r"\\?\Volume{11111111-1111-1111-1111-111111111111}\".into(),
            serial_number: Some(0x1111),
            display_drive: "C:".into(),
            free_bytes: 100,
            total_bytes: 200,
            is_unc: false,
        };
        // NTFS folder-mounted volume inside C:\mnt\d shares display_drive "C:" but has a distinct GUID!
        let mounted_d = VolumeIdentity {
            canonical_id: r"\\?\Volume{22222222-2222-2222-2222-222222222222}\".into(),
            serial_number: Some(0x2222),
            display_drive: "C:".into(),
            free_bytes: 500,
            total_bytes: 1000,
            is_unc: false,
        };
        assert!(!vol_c.is_same_physical_volume(&mounted_d));

        // subst Z: -> C:\folder resolves to the same GUID despite distinct user letter
        let subst_z = VolumeIdentity {
            display_drive: "Z:".into(),
            ..vol_c.clone()
        };
        assert!(vol_c.is_same_physical_volume(&subst_z));
    }

    #[test]
    fn nested_dirs_are_detected_by_handle_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let nested = src.join("inner").join("target");
        let sibling = tmp.path().join("sibling");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();

        assert!(paths_overlap_by_identity(&src, &nested).unwrap());
        assert!(paths_overlap_by_identity(&nested, &src).unwrap());
        assert!(paths_overlap_by_identity(&src, &src).unwrap());
        assert!(!paths_overlap_by_identity(&src, &sibling).unwrap());
    }

    #[test]
    fn missing_volume_guid_falls_back_fail_closed_to_serial_or_drive() {
        #[cfg(windows)]
        {
            // S2 回归：无 GUID 时本地 DOS 路径不得原样作为 canonical_id 返回
            assert_eq!(
                platform::extract_volume_root(r"\\?\G:\src\subdir"),
                (String::new(), false)
            );
            assert_eq!(
                platform::extract_volume_root(r"\\?\UNC\nas01\backup\dir"),
                (r"\\?\UNC\nas01\backup\".to_string(), true)
            );
            assert_eq!(
                platform::extract_volume_root(
                    r"\\?\Volume{461704e3-5301-4edf-b2b9-95540d925fb4}\foo"
                ),
                (
                    r"\\?\Volume{461704e3-5301-4edf-b2b9-95540d925fb4}\".to_string(),
                    false
                )
            );
        }

        // 两端 canonical_id 均为空（如 RAM disk 无 GUID）：通过序列号判定为同盘
        let a = VolumeIdentity {
            canonical_id: String::new(),
            serial_number: Some(0xDEAD_BEEF),
            display_drive: "G:".into(),
            free_bytes: 100,
            total_bytes: 200,
            is_unc: false,
        };
        let b = VolumeIdentity {
            canonical_id: String::new(),
            serial_number: Some(0xDEAD_BEEF),
            display_drive: "H:".into(),
            free_bytes: 100,
            total_bytes: 200,
            is_unc: false,
        };
        assert!(a.is_same_physical_volume(&b));

        // 序列号也缺失时按盘符兜底判定为同盘（fail-closed）
        let c = VolumeIdentity {
            serial_number: None,
            ..a.clone()
        };
        let d = VolumeIdentity {
            serial_number: None,
            ..a
        };
        assert!(c.is_same_physical_volume(&d));
    }
}
