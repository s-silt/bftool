//! O(1) 固定分块流式双哈希 I/O 原语与 4 KiB 扇区对齐物理回读支持。

use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};
use sha2::{Digest, Sha256};

/// 源文件单遍读取复用缓冲大小（1 MiB，严格 O(1) 内存）。
pub const SOURCE_READ_BUF_BYTES: usize = 1024 * 1024;
/// 目标盘顺序写入聚合缓冲大小（2 MiB，减少机械盘随机小块写）。
pub const TARGET_WRITE_BUF_BYTES: usize = 2 * 1024 * 1024;

/// 取消哨兵错误（供上层区分用户主动取消与真实 I/O 故障）。
#[derive(Debug)]
pub struct CancelledError;

impl std::fmt::Display for CancelledError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("操作已取消，已安全清理暂存文件并保留全部源文件")
    }
}

impl std::error::Error for CancelledError {}

pub fn is_cancelled_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.is::<CancelledError>()
            || cause.downcast_ref::<io::Error>().is_some_and(|io_err| {
                io_err
                    .get_ref()
                    .is_some_and(|inner| inner.is::<CancelledError>())
            })
    })
}

pub fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(CancelledError.into());
    }
    Ok(())
}

/// 目标盘顺序写入包装器：
/// - 内部维护固定 `2 MiB` 聚合缓冲（O(1) 内存）；
/// - 每次 `write` / `flush` 均高频检查 `cancel: &AtomicBool`；
/// - 对每一个按顺序落盘的字节同步更新外层 `Sha256` 及已写字节计数。
pub struct OuterHashCancelWriter<W: Write> {
    inner: W,
    buf: Vec<u8>,
    hasher: Sha256,
    bytes_written: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
}

impl<W: Write> OuterHashCancelWriter<W> {
    pub fn new(inner: W, bytes_written: Arc<AtomicU64>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(TARGET_WRITE_BUF_BYTES),
            hasher: Sha256::new(),
            bytes_written,
            cancel,
        }
    }

    fn check_io_cancel(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Acquire) {
            // 严禁返回 ErrorKind::Interrupted：std::io::Write::write_all 与 io::copy
            // 会无限重试 Interrupted，导致取消时 100% CPU 死循环并泄漏 .part 句柄。
            return Err(io::Error::other(CancelledError));
        }
        Ok(())
    }

    fn flush_buf(&mut self) -> io::Result<()> {
        self.check_io_cancel()?;
        if !self.buf.is_empty() {
            self.inner.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    /// 刷出全部缓冲并返还底层 `W`、总写入字节数与大写外层 `SHA-256`。
    pub fn finish(mut self) -> io::Result<(W, u64, String)> {
        self.flush_buf()?;
        self.inner.flush()?;
        let total = self.bytes_written.load(Ordering::Acquire);
        let hex = format!("{:X}", self.hasher.finalize());
        Ok((self.inner, total, hex))
    }
}

impl<W: Write> Write for OuterHashCancelWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.check_io_cancel()?;
        if data.is_empty() {
            return Ok(0);
        }
        self.hasher.update(data);
        self.bytes_written
            .fetch_add(data.len() as u64, Ordering::Relaxed);

        if data.len() >= TARGET_WRITE_BUF_BYTES {
            self.flush_buf()?;
            self.inner.write_all(data)?;
            return Ok(data.len());
        }
        if self.buf.len() + data.len() > TARGET_WRITE_BUF_BYTES {
            self.flush_buf()?;
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buf()?;
        self.inner.flush()
    }
}

/// 4 KiB 内存对齐页，用于 Windows `FILE_FLAG_NO_BUFFERING` 扇区对齐物理回读。
#[repr(align(4096))]
#[allow(dead_code)]
struct AlignedPage([u8; 4096]);

/// 顺序回读文件全部内容计算大写 `SHA-256`（支持 `FILE_FLAG_NO_BUFFERING` 扇区对齐直读）。
///
/// 当 `unbuffered = true` 时，Windows `ReadFile` 要求缓冲区地址、读取长度和偏移均为扇区
/// （4 KiB）整数倍；文件尾最后一次短读返回剩余实际字节后立即结束，不再对非对齐偏移发起二次读。
pub fn hash_file_stream(
    file: &mut File,
    unbuffered: bool,
    expected_len: Option<u64>,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(u64),
) -> Result<(u64, String)> {
    check_cancel(cancel)?;
    // 256 * 4 KiB = 1 MiB, 4096-byte aligned.
    let mut pages: Vec<AlignedPage> = (0..256).map(|_| AlignedPage([0u8; 4096])).collect();
    let buf: &mut [u8] = unsafe {
        std::slice::from_raw_parts_mut(pages.as_mut_ptr().cast::<u8>(), pages.len() * 4096)
    };

    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    loop {
        check_cancel(cancel)?;
        let n = file.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
        on_chunk(n as u64);
        // Under FILE_FLAG_NO_BUFFERING, a short read (< aligned buf size) indicates EOF;
        // issuing another ReadFile at a non-sector-aligned offset would fail with ERROR_INVALID_PARAMETER.
        if unbuffered && (n < buf.len() || expected_len.is_some_and(|exp| total >= exp)) {
            break;
        }
    }
    if let Some(exp) = expected_len {
        if total != exp {
            bail!("文件独立回读字节数不匹配：预期 {exp} 字节，实际 {total} 字节");
        }
    }
    Ok((total, format!("{:X}", hasher.finalize())))
}

/// 以复用缓冲从任意 `Read` 流式计算大写 `SHA-256`，同时强制执行解压炸弹字节上限。
pub fn hash_reader_bounded(
    reader: &mut dyn Read,
    buf: &mut [u8],
    max_expected_bytes: u64,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(u64),
) -> Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let limit = max_expected_bytes.saturating_add(1);
    let mut bounded = reader.take(limit);
    loop {
        check_cancel(cancel)?;
        let n = bounded.read(buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max_expected_bytes {
            bail!(
                "检测到解压字节数超限（潜在解压炸弹）：声明 {} 字节，已解压超过该上限",
                max_expected_bytes
            );
        }
        hasher.update(&buf[..n]);
        on_chunk(n as u64);
    }
    Ok((total, format!("{:X}", hasher.finalize())))
}
