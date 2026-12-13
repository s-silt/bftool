//! 跨盘物理卷身份解析与父子目录嵌套阻断。
//!
//! Windows 卷标识仅用于定位。不同卷须实时比较所有底层磁盘区段。
//! 目录嵌套仍由独立的句柄身份检查阻断。

#[cfg(any(windows, test))]
mod disks;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::engine::destination::SafeDir;

/// 逻辑卷身份与容量。磁盘区段只在实时校验时读取。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeIdentity {
    /// 规范化卷标识（Windows 为 `\\?\Volume{GUID}\` 或 `\\?\UNC\server\share\`；
    /// 非 Windows 为挂载根或设备 ID）。
    pub canonical_id: String,
    /// 卷序列号用于辅助检测变化，不能证明物理隔离。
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
    /// 兼容布尔接口。Windows 上无法确认隔离时保守返回 true。
    pub fn is_same_physical_volume(&self, other: &Self) -> bool {
        self.shares_disk(other).unwrap_or(true)
    }

    #[cfg(windows)]
    fn shares_disk(&self, other: &Self) -> Result<bool> {
        if self.is_unc
            || other.is_unc
            || self.canonical_id.is_empty()
            || other.canonical_id.is_empty()
        {
            bail!("无法确认物理盘隔离：网络共享或缺少本地卷 GUID");
        }
        if self.canonical_id.eq_ignore_ascii_case(&other.canonical_id) {
            return Ok(true);
        }
        disks::probe(&self.canonical_id, &other.canonical_id)
            .map_err(|e| anyhow::anyhow!("无法确认物理盘隔离（区段不可用或存储类型不受支持）：{e}"))
    }

    #[cfg(not(windows))]
    fn shares_disk(&self, other: &Self) -> Result<bool> {
        Ok(self.same_logical_volume(other))
    }

    /// 逻辑卷比较供演示和非 Windows 平台使用，不能证明物理隔离。
    pub fn same_logical_volume(&self, other: &Self) -> bool {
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
        match std::fs::symlink_metadata(cur) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(meta) => {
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
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => bail!("路径不存在且无有效祖先目录：{}", path.display()),
        }
    }
}

/// 只有目标目录允许回溯。源消失、类型改变或指向重解析点时必须停止。
pub(crate) fn source_directory(path: &Path) -> Result<(PathBuf, bool)> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("源路径含上级跳转");
    }
    let path = std::path::absolute(path)?;
    let meta = std::fs::symlink_metadata(&path)
        .with_context(|| format!("源已不存在或无法访问：{}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            bail!("拒绝重解析点源：{}", path.display());
        }
    }
    if meta.is_dir() {
        return Ok((path, true));
    }
    if !meta.is_file() {
        bail!("源不是普通文件或目录：{}", path.display());
    }
    Ok((
        path.parent().context("源文件缺少父目录")?.to_path_buf(),
        false,
    ))
}

/// 固定到句柄所指的卷路径，不把可改绑的 DOS 盘符传给后续写操作。
pub(crate) fn stable_directory_path(safe: &SafeDir) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        platform::guid_path(safe)
    }
    #[cfg(not(windows))]
    {
        Ok(std::fs::canonicalize(safe.anchored_path())?)
    }
}

pub(crate) fn target_anchor(path: &Path) -> Result<(PathBuf, PathBuf)> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        bail!("目标路径为空或含上级跳转");
    }
    let full = std::path::absolute(path)?;
    let anchor = nearest_existing_dir(&full)?;
    let suffix = full.strip_prefix(&anchor)?.to_path_buf();
    if !suffix.as_os_str().is_empty() && full.try_exists()? {
        bail!("目标不是目录：{}", full.display());
    }
    Ok((anchor, suffix))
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

/// 从句柄的真实路径回溯，避免在 subst 的虚拟根提前停止。
fn ancestor_identities(safe: &SafeDir, expected: &str) -> Result<HashSet<String>> {
    let dir = stable_directory_path(safe)?;
    // 逐级安全打开的成本随深度增长。超限时拒绝，不能用部分集合判定无嵌套。
    if !dir.is_absolute() || dir.ancestors().nth(256).is_some() {
        bail!(
            "无法完整核验目录祖先（非绝对路径或超过 256 层）：{}",
            dir.display()
        );
    }
    let mut ids = HashSet::new();
    for (depth, ancestor) in dir.ancestors().enumerate() {
        let id = SafeDir::open(ancestor, false)?.identity()?;
        if depth == 0 && id != expected {
            bail!("目录身份在祖先核验期间发生变化：{}", dir.display());
        }
        if !ids.insert(id) {
            bail!("目录祖先身份重复，无法确认嵌套关系：{}", ancestor.display());
        }
    }
    Ok(ids)
}

/// 通过打开的 `SafeDir` 句柄身份检测两个路径是否存在同目录或父子目录嵌套。
pub fn paths_overlap_by_identity(source_path: &Path, target_path: &Path) -> Result<bool> {
    let (anchor, suffix) = target_anchor(target_path)?;
    let target = SafeDir::open(&anchor, false)?;
    overlap_with_target(source_path, &target, suffix.as_os_str().is_empty())
}

/// 缺失目标的锚点是其现存祖先。共用祖先本身不意味着源位于目标中。
pub(crate) fn overlap_with_target(
    source_path: &Path,
    dst_safe: &SafeDir,
    target_exists: bool,
) -> Result<bool> {
    let (src_dir, src_is_dir) = source_directory(source_path)?;
    let src_safe = SafeDir::open(&src_dir, false)?;
    let src_id = src_safe.identity()?;
    let dst_id = dst_safe.identity()?;
    if src_id == dst_id && (src_is_dir || target_exists) {
        return Ok(true);
    }

    // 单文件源不会递归扫描同级的输出子目录。
    let dst_ancestors = ancestor_identities(dst_safe, &dst_id)?;
    if src_is_dir && dst_ancestors.contains(&src_id) {
        return Ok(true);
    }

    let src_ancestors = ancestor_identities(&src_safe, &src_id)?;
    Ok(target_exists && src_ancestors.contains(&dst_id))
}

/// 校验单个源与目标目录的跨盘与嵌套约束。
pub fn check_cross_volume(
    source_path: &Path,
    target_path: &Path,
    allow_same_volume: bool,
) -> Result<CrossVolumeStatus> {
    let (anchor, suffix) = target_anchor(target_path)?;
    let target = SafeDir::open(&anchor, false)?;
    check_anchored(
        source_path,
        &target,
        suffix.as_os_str().is_empty(),
        allow_same_volume,
    )
}

pub(crate) fn check_anchored(
    source_path: &Path,
    target: &SafeDir,
    target_exists: bool,
    allow_same_volume: bool,
) -> Result<CrossVolumeStatus> {
    let (root, _) = source_directory(source_path)?;
    let source = SafeDir::open(&root, false)?;
    let source_volume = resolve_volume_from_safedir(&source)?;
    let target_volume = resolve_volume_from_safedir(target)?;
    let nested_overlap = overlap_with_target(source_path, target, target_exists)?;
    source.require_current_binding()?;
    target.require_current_binding()?;

    let relation = source_volume.shares_disk(&target_volume);
    // 嵌套本身已足以阻断。仅在此情况下优先保留嵌套诊断。
    let same_volume = if nested_overlap {
        relation.unwrap_or(false)
    } else {
        relation?
    };
    let reason = if nested_overlap {
        Some(format!(
            "路径嵌套阻断：源 {} 与目标 {} 存在包含或同目录重叠关系，严禁自打包",
            source_path.display(),
            target.anchored_path().display()
        ))
    } else if same_volume && !allow_same_volume {
        Some(format!(
                "同盘备份已阻断：源 [{}] 与目标 [{}] 共享底层磁盘或同一卷（源卷 {}），请选择其他物理盘作为目标目录",
                source_volume.display_drive,
                target_volume.display_drive,
                source_volume.canonical_id
            ))
    } else {
        None
    };
    Ok(CrossVolumeStatus {
        source_volume,
        target_volume,
        same_volume,
        nested_overlap,
        blocked: reason.is_some(),
        reason,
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
        OsString::from_wide(&buf).into_string().ok()
    }

    pub(super) fn guid_path(safe: &SafeDir) -> Result<PathBuf> {
        let h = safe.dir_handle().context("缺少目录句柄")?.as_raw_handle();
        let path = final_path(h, VOLUME_NAME_GUID).context("无法解析本地卷 GUID 路径")?;
        let (root, _) = extract_volume_root(&path);
        disks::volume_name(&root).context("无效的本地卷 GUID")?;
        if !path.starts_with(&root) {
            bail!("无效的本地卷根路径");
        }
        Ok(PathBuf::from(path))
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
        // 严禁把完整路径当作卷标识返回（否则同盘不同目录会误判为“跨盘”），留空并阻断物理隔离校验。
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
        assert!(!vol_c.same_logical_volume(&mounted_d));

        // subst Z: -> C:\folder resolves to the same GUID despite distinct user letter
        let subst_z = VolumeIdentity {
            display_drive: "Z:".into(),
            ..vol_c.clone()
        };
        assert!(vol_c.same_logical_volume(&subst_z));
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
        assert!(paths_overlap_by_identity(&src, &nested.join("missing")).unwrap());
        assert!(paths_overlap_by_identity(&src.join("missing"), &sibling).is_err());
    }

    #[test]
    fn partial_ancestor_chains_never_clear_the_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let mut deep = src.clone();
        for _ in 0..257 {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        for (from, to) in [(&src, &deep), (&deep, &src)] {
            let err = check_cross_volume(from, to, true).unwrap_err();
            assert!(err.to_string().contains("256"), "{err:#}");
        }
    }

    #[test]
    fn mismatched_ancestor_anchor_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let safe = SafeDir::open(tmp.path(), false).unwrap();
        assert!(ancestor_identities(&safe, "different-identity").is_err());
    }

    #[test]
    fn missing_target_is_not_its_existing_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let file = src.join("input.txt");
        let dst = tmp.path().join("new-dst");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(&file, b"sample").unwrap();
        assert!(!paths_overlap_by_identity(&src, &dst).unwrap());
        assert!(paths_overlap_by_identity(&src, &src.join("new")).unwrap());
        assert!(paths_overlap_by_identity(&file, &src).unwrap());
        assert!(!paths_overlap_by_identity(&file, &src.join("new")).unwrap());
        assert!(!dst.exists());
    }

    #[test]
    fn logical_fallback_does_not_prove_physical_isolation() {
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
        assert!(a.same_logical_volume(&b));
        #[cfg(windows)]
        {
            let mut unknown = b.clone();
            unknown.serial_number = Some(7);
            assert!(!a.same_logical_volume(&unknown));
            assert!(a.shares_disk(&unknown).is_err());
            assert!(a.is_same_physical_volume(&unknown));
        }

        // 序列号也缺失时按盘符兜底判定为同盘（fail-closed）
        let c = VolumeIdentity {
            serial_number: None,
            ..a.clone()
        };
        let d = VolumeIdentity {
            serial_number: None,
            ..a
        };
        assert!(c.same_logical_volume(&d));
    }
}
