//! Windows disk numbers are live observations, never persisted identifiers.
use std::collections::BTreeSet;
use std::io::{self, ErrorKind};

const LIMIT: usize = 1024;
// Windows SDK default packing: DWORD, padding, DISK_EXTENT { DWORD, pad, i64, i64 }.
const HEADER: usize = 8;
const STRIDE: usize = 24;

fn word(data: &[u8], offset: usize) -> io::Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or(ErrorKind::UnexpectedEof)?;
    Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
}

fn size(data: &[u8]) -> io::Result<usize> {
    let count = word(data, 0)? as usize;
    if !(1..=LIMIT).contains(&count) {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(HEADER + count * STRIDE)
}

fn disks(data: &[u8]) -> io::Result<BTreeSet<u32>> {
    if size(data)? != data.len() {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut ids = BTreeSet::new();
    let (extents, _) = data[HEADER..].as_chunks::<STRIDE>();
    for extent in extents {
        let id = word(extent, 0)?;
        let start = i64::from_le_bytes(extent[8..16].try_into().unwrap());
        let len = i64::from_le_bytes(extent[16..24].try_into().unwrap());
        if id == u32::MAX || start < 0 || len <= 0 || start.checked_add(len).is_none() {
            return Err(ErrorKind::InvalidData.into());
        }
        ids.insert(id);
    }
    Ok(ids)
}

fn shared(a: &[u8], b: &[u8], mut bus: impl FnMut(u32) -> io::Result<u32>) -> io::Result<bool> {
    let (a, b) = (disks(a)?, disks(b)?);
    if !a.is_disjoint(&b) {
        return Ok(true);
    }
    for &id in a.union(&b) {
        // ATA, USB, SAS, SATA, SD, MMC, NVMe, SCM, UFS. Deny opaque stacks.
        if !matches!(bus(id)?, 3 | 7 | 10..=13 | 17..=19) {
            return Err(ErrorKind::Unsupported.into());
        }
    }
    Ok(false)
}

pub(super) fn volume_name(root: &str) -> io::Result<&str> {
    let name = root.strip_suffix('\\').ok_or(ErrorKind::InvalidInput)?;
    let guid = name
        .strip_prefix(r"\\?\Volume{")
        .and_then(|s| s.strip_suffix('}'))
        .ok_or(ErrorKind::InvalidInput)?;
    if guid.len() != 36
        || !guid.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
    {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(name)
}

fn read_extents(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<Vec<u8>> {
    let mut out = vec![0; HEADER + STRIDE];
    let n = match read(&mut out) {
        Err(e) if e.raw_os_error() == Some(234) => {
            // ERROR_MORE_DATA. Retry once; a second resize fails closed.
            let need = size(&out)?;
            out = vec![0; need];
            let used = read(&mut out)?;
            if used != need {
                return Err(ErrorKind::InvalidData.into());
            }
            used
        }
        result => result?,
    };
    out.truncate(n);
    Ok(out)
}

// STORAGE_DEVICE_DESCRIPTOR::RawDeviceProperties begins at byte 36, before
// the trailing padding of the SDK's one-byte placeholder.
const RAW_OFFSET: usize = 36;
const MAX_DESCRIPTOR: usize = 1024 * 1024;

fn descriptor_size(out: &[u8]) -> io::Result<usize> {
    let version = word(out, 0)? as usize;
    let total = word(out, 4)? as usize;
    if version < RAW_OFFSET || total < version || total > MAX_DESCRIPTOR {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(total)
}

fn device_bus(out: &[u8]) -> io::Result<u32> {
    let total = descriptor_size(out)?;
    if total != out.len() || out[8] != 0 || word(out, 32)? as usize > total - RAW_OFFSET {
        return Err(ErrorKind::InvalidData.into());
    }
    // Vendor, product, revision and serial offsets are zero or point to
    // NUL-terminated strings in the variable portion of this descriptor.
    for field in [12, 16, 20, 24] {
        let pos = word(out, field)? as usize;
        if pos != 0 && (pos < RAW_OFFSET || pos >= total || !out[pos..].contains(&0)) {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    word(out, 28)
}

fn read_bus(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<u32> {
    // Query STORAGE_DESCRIPTOR_HEADER, then the complete descriptor on the
    // same handle. Never allocate from an unchecked size or retry on drift.
    let mut header = [0; 8];
    if read(&mut header)? != header.len() {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut out = vec![0; descriptor_size(&header)?];
    if read(&mut out)? != out.len() || !out.starts_with(&header) {
        return Err(ErrorKind::InvalidData.into());
    }
    device_bus(&out)
}

#[cfg(windows)]
pub(super) fn probe(a: &str, b: &str) -> io::Result<bool> {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, RawHandle},
    };
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            h: RawHandle,
            code: u32,
            input: *const c_void,
            n: u32,
            out: *mut c_void,
            cap: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
    fn open(name: &str) -> io::Result<File> {
        // OPEN_EXISTING, zero desired access, FILE_SHARE_READ | FILE_SHARE_WRITE
        OpenOptions::new()
            .read(true)
            .access_mode(0)
            .share_mode(3)
            .open(name)
    }
    fn query(file: &File, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        let mut used = 0;
        let ptr = if input.is_empty() {
            std::ptr::null()
        } else {
            input.as_ptr().cast()
        };
        // SAFETY: synchronous call, live buffers with sizes bounded by MAX_DESCRIPTOR.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                ptr,
                input.len() as u32,
                out.as_mut_ptr().cast(),
                out.len() as u32,
                &mut used,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        if used as usize > out.len() {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(used as usize)
    }
    // IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS
    let extents = |file: &File| read_extents(|out| query(file, 0x00560000, &[], out));
    let left = open(volume_name(a)?)?;
    let right = open(volume_name(b)?)?;
    shared(&extents(&left)?, &extents(&right)?, |id| {
        let disk = open(&format!(r"\\.\PhysicalDrive{id}"))?;
        // IOCTL_STORAGE_QUERY_PROPERTY, StorageDeviceProperty / PropertyStandardQuery.
        read_bus(|out| query(&disk, 0x002d1400, &[0; 12], out))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn reply(ids: &[u32]) -> Vec<u8> {
        let mut v = vec![0; HEADER + STRIDE * ids.len()];
        v[..4].copy_from_slice(&(ids.len() as u32).to_le_bytes());
        let (extents, _) = v[HEADER..].as_chunks_mut::<STRIDE>();
        for (e, id) in extents.iter_mut().zip(ids) {
            e[..4].copy_from_slice(&id.to_le_bytes());
            e[16..].copy_from_slice(&4096i64.to_le_bytes());
        }
        v
    }
    #[test]
    fn independent() {
        assert!(!shared(&reply(&[0]), &reply(&[1]), |_| Ok(17)).unwrap());
    }
    #[test]
    fn partitions() {
        let mut b = reply(&[0]);
        b[16..24].copy_from_slice(&8192i64.to_le_bytes());
        assert!(shared(&reply(&[0]), &b, |_| Ok(11)).unwrap());
    }
    #[test]
    fn spanned() {
        let a = reply(&[0, 2, 2]);
        assert!(shared(&a, &reply(&[3, 2]), |_| Ok(7)).unwrap());
        assert!(!shared(&a, &reply(&[3, 4]), |_| Ok(7)).unwrap());
    }
    #[test]
    fn opaque_member() {
        for bus in [0, 1, 8, 9, 14, 15, 16, 255] {
            assert!(shared(&reply(&[0]), &reply(&[1, 2]), |id| Ok(if id == 2 {
                bus
            } else {
                17
            }))
            .is_err());
        }
    }
    #[test]
    fn unknown() {
        for root in ["", r"\\?\UNC\s\share\", r"G:\", r"\\?\Volume{bad}\"] {
            assert!(volume_name(root).is_err());
        }
        assert!(volume_name(r"\\?\Volume{461704e3-5301-4edf-b2b9-95540d925fb4}\").is_ok());
        assert!(shared(&reply(&[0]), &reply(&[1]), |_| Err(
            ErrorKind::PermissionDenied.into()
        ))
        .is_err());
    }
    #[test]
    fn malformed() {
        let mut v = reply(&[1, 2]);
        for n in 0..v.len() {
            assert!(disks(&v[..n]).is_err());
        }
        for count in [0u32, 1025, u32::MAX] {
            v[..4].copy_from_slice(&count.to_le_bytes());
            assert!(size(&v).is_err());
        }
        assert!(disks(&reply(&[u32::MAX])).is_err());
        assert!(disks(&reply(&[])).is_err());
        let mut bad = reply(&[0]);
        bad[24..].fill(0);
        assert!(disks(&bad).is_err());
    }

    #[test]
    fn bounded_resize() {
        let expected = reply(&[1, 3, 5]);
        let mut calls = 0;
        let result = read_extents(|out| {
            calls += 1;
            if calls == 1 {
                out[..4].copy_from_slice(&3u32.to_le_bytes());
                return Err(io::Error::from_raw_os_error(234));
            }
            out.copy_from_slice(&expected);
            Ok(out.len())
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(result, expected);
        let mut retries = 0;
        assert!(read_extents(|out| {
            retries += 1;
            out[..4].copy_from_slice(&2u32.to_le_bytes());
            Err(io::Error::from_raw_os_error(234))
        })
        .is_err());
        assert_eq!(retries, 2);
    }

    #[test]
    fn descriptor_bounds() {
        let mut d = [0u8; 40];
        d[0] = 40;
        d[4] = 40;
        d[28] = 15;
        for n in 0..40 {
            assert!(device_bus(&d[..n]).is_err());
        }
        assert_eq!(device_bus(&d).unwrap(), 15);
        d[8] = 5;
        assert!(device_bus(&d).is_err());
    }

    #[test]
    fn descriptor_larger_than_one_page() {
        let mut d = vec![0; 8192];
        d[0] = 40;
        d[4..8].copy_from_slice(&8192u32.to_le_bytes());
        d[28] = 17;
        d[32..36].copy_from_slice(&8000u32.to_le_bytes());
        d[24..28].copy_from_slice(&8188u32.to_le_bytes());
        d[8188..].copy_from_slice(b"abc\0");
        let mut requests = Vec::new();
        let bus = read_bus(|out| {
            requests.push(out.len());
            out.copy_from_slice(&d[..out.len()]);
            Ok(out.len())
        });
        assert_eq!(bus.unwrap(), 17);
        assert_eq!(requests, [8, 8192]);
        d[8191] = b'd';
        assert!(device_bus(&d).is_err());
    }

    #[test]
    fn inconsistent_descriptor_fields_are_rejected() {
        for (offset, value) in [
            (0, 35u32),
            (0, 41),
            (12, 1),
            (16, 40),
            (20, u32::MAX),
            (24, 41),
            (32, 5),
            (32, u32::MAX),
        ] {
            let mut d = [0; 40];
            d[0] = 40;
            d[4] = 40;
            d[28] = 17;
            d[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            assert!(device_bus(&d).is_err());
        }
    }

    #[test]
    fn descriptor_reads_are_bounded_and_stable() {
        for size in [0u32, 39, MAX_DESCRIPTOR as u32 + 1, u32::MAX] {
            let mut calls = 0;
            assert!(read_bus(|out| {
                calls += 1;
                out[0] = 40;
                out[4..8].copy_from_slice(&size.to_le_bytes());
                Ok(out.len())
            })
            .is_err());
            assert_eq!(calls, 1);
        }
        assert!(read_bus(|_| Ok(7)).is_err());
        for scenario in 0..4 {
            let mut calls = 0;
            assert!(read_bus(|out| {
                calls += 1;
                out[0] = 40;
                out[4] = 64;
                if calls == 2 {
                    match scenario {
                        0 => return Ok(63),
                        1 => out[0] = 48,
                        2 => out[4] = 65,
                        _ => return Err(io::Error::from_raw_os_error(234)),
                    }
                }
                Ok(out.len())
            })
            .is_err());
            assert_eq!(calls, 2);
        }
    }
}
