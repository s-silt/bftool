//! 底层文件安全与持久化原语。
//!
//! - `destination`: Windows 句柄级 `SafeDir`（禁止重解析点、`no-replace` 原子发布、POSIX 暂存销毁）
//! - `durable`: 原子落盘小元数据写入
//! - `cruft`: OS 杂文件常量与 `.part` 后缀定义

pub mod cruft;
pub(crate) mod destination;
pub mod durable;
