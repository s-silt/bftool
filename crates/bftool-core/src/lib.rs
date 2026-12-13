//! `bftool-core` —— 纯 Rust 跨盘原子压缩备份引擎。
//!
//! 模块分工：
//! - [`archive_backup`]：v2 跨盘压缩备份、独立回读校验、原子发布、Fast/Deep 校验、安全还原与历史管理
//! - [`volume`]：Windows 内核物理卷身份识别与跨盘/父子嵌套防线
//! - [`filter`]：文件夹独立递归开关与严格后缀筛选规则
//! - [`bandizip`]：Bandizip 可选检测、快捷打开与 `bz.exe t` 外部交叉验包
//! - [`config`]：v2 配置文件加载与保存
//! - [`reporter`]：界面无关日志与结构化实时压缩进度上报
//! - [`engine`]：`SafeDir` 句柄级安全原语与原子落盘写入

pub mod archive_backup;
pub mod bandizip;
pub mod config;
pub mod engine;
pub mod filter;
pub mod reporter;
pub mod volume;
