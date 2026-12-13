# bftool v2 — 纯 Rust 原生跨盘压缩原子备份工具

`bftool` v2 采用 **Single-Stack Pure Rust** 架构（无 WebView2、无 Node.js、无外部动态链接库依赖），提供 Windows 原生单文件 GUI (`bftool-gui.exe`) 与 CLI (`bftool.exe`)，专注于「**源文件 100% 只读保留 + Bandizip 友好型压缩打包 + 强制跨盘原子备份**」。

详细协议与安全不变量见 [CORE_ARCHIVE_BACKUP_V2_SPEC.md](docs/CORE_ARCHIVE_BACKUP_V2_SPEC.md)。

---

## 核心特性

1. **纯 Rust 静态单文件架构**
   - 统一收敛为单工作区三箱体：`crates/bftool-core`（核心引擎）、`crates/bftool-gui`（`eframe/egui` 原生桌面 GUI）、`crates/bftool-cli`（命令行工具），单一根 `Cargo.lock`。
   - Windows x64 Release 启用 `+crt-static` 与静态 Zstandard，零 `zstd.dll` / `vcruntime140.dll` / `WebView2Loader.dll` 外部运行库依赖。

2. **Bandizip 友好型压缩包与离线自证**
   - **默认 `.zip`（Bandizip 双击秒开目录树）**：流式标准 ZIP，强制 UTF-8 文件名编码（GP Bit 11，彻底杜绝中文乱码）与 Zip64 扩展（突破 4 GiB / 65,535 条目限制）；默认 `Deflate`，可选 `Store` 或 `Zstd`。
   - **Smart Store Bypass（智能免二次压缩）**：对 `.zip/.7z/.rar/.zst/.gz/.xz/.mp4/.mkv/.jpg/.png/.webp/.pdf` 等高熵已压缩后缀按条目自动直通 `Store` 写入，不浪费 CPU 且保持中央目录完整。
   - **可选 `.tar.zst`**：PAX UTF-8 TAR + 多线程 Zstandard（`zstdmt`）+ 帧级 XXH64 校验，适合海量碎文件高压缩归档。
   - **包内自包含清单 `.bftool-manifest.json`**：自动写入压缩包根目录，记录所有源文件的相对路径、原始字节数、修改时间与原始 SHA-256；用 Bandizip 打开压缩包即可查看，脱离备份软件亦可离线自证。
   - **可选 Bandizip 联动（零强依赖）**：本机检测到 `Bandizip.exe` / `bz.exe` 时，GUI 额外展示「用 Bandizip 打开查看」快捷按钮与可选 `bz.exe t` 外部交叉验包；未安装时全部功能仍由纯 Rust 内核独立完成。

3. **硬性安全红线**
   - **源文件 100% 只读保留**：全程只读打开源文件，绝不移动或删除源文件；通过 `SafeDir` 句柄遍历拦截符号链接、NTFS Junction、祖先挂载点及云端占位重解析点（如未固定到本地的 OneDrive 按需文件，需先设为“始终保留在此设备上”），并在打包前后核对文件身份（`FILE_ID_INFO`）与大小/修改时间漂移。
   - **强制跨盘物理隔离（Cross-Volume Guard）**：基于 Windows `VOLUME_NAME_GUID`（主）与卷序列号/盘符兜底校验源与目标盘，默认严禁同盘备份，且始终按句柄身份无条件拦截父子目录嵌套。跨盘目标请直接使用独立盘符路径（如 `D:\`、`E:\`）。
   - **单遍流式双哈希 + 目标盘顺序写入 + 常数载荷内存**：不在源盘生成任何临时压缩包；采用固定分块流（`1 MiB` 读 / `2 MiB` 写缓冲，载荷内存 $O(1)$；清单与中央目录元数据随文件数 $O(N)$ 增长，单包清单安全上限 `512 MiB` 并在规划期提前预检）同步计算各源文件原始 SHA-256 与外层压缩包 SHA-256，顺序写入目标盘 `.bftool-backup/jobs/<job_id>/stage/<name>.part`。
   - **安全取消零残留与强杀自愈**：全链路高频检查 `&AtomicBool` 取消标志（支持 GUI「安全取消」与 CLI `Ctrl+C`），取消时通过 `FileDispositionInfoEx` 句柄级 POSIX 删除立即销毁受管 `.part`；若进程被外部强杀或突发断电，孤儿 `.part` 将在下一次执行 `pack` / `history` / `verify` 时自动安全回收并落盘 `Interrupted` / 恢复 `Completed` 收据。
   - **强制独立回读校验 + 句柄级 `no-replace` 原子发布**：`.part` 落盘 `sync_all()` 后先持久化 `staged.json` 崩溃恢复锚点，再通过独立只读句柄（`FILE_FLAG_NO_BUFFERING` 绕过页缓存）回读校验外层 SHA-256 及压缩包结构/清单完整性；通过后由持有句柄执行 `FileRenameInfo(ReplaceIfExists=0)` 原子发布（同名冲突自动按格式后缀执行 `KeepBoth` 编号），最后原子落盘 `Completed` 收据。
   - **双重纯 Rust 校验与防 Zip Slip 安全还原**：支持 `Fast`（外层 SHA-256 + 中央目录/清单）与 `Deep`（纯 Rust 流式全量解压重算每个文件原始 SHA-256，不落盘）；`restore` 通过 `SafeDir` 严格拦截 `..` / 绝对路径 / 反斜杠 / ADS / Windows 保留设备名 / 符号链接 / 解压炸弹，并以 `KeepBoth` 原子落盘且逐文件二次回读复验 SHA-256。

---

## 桌面 GUI (`bftool-gui.exe`)

四大清爽主界面：
- **【打包备份】**：源列表（每个文件夹独立配置“包含子文件夹”与后缀筛选）、目标目录跨盘状态指示、格式/档位/算法/打包方式与实时时间戳命名预览、实时进度与压缩率面板、安全取消与 Bandizip 快捷打开。
- **【历史与还原】**：列出目标盘所有历史备份包、原始体积、包体大小与压缩比，一键快速校验 / 深度全量解压校验 / 安全还原到目录 / 用 Bandizip 打开。
- **【完整性校验】**：支持对整个目标盘目录或单个离线压缩包执行 Fast / Deep 纯 Rust 校验及可选 `bz.exe t` 交叉验包。
- **【设置】**：默认跨盘备份目录、默认压缩预设、Zstd 多线程数与可选 Bandizip 路径配置。

支持纯内存演示模式（绝不触碰真实卷）：

```powershell
.\target\x86_64-pc-windows-msvc\release\bftool-gui.exe --demo
```

---

## 命令行 (`bftool.exe`)

```powershell
# 查看本地可用物理卷、Bandizip 探测状态与当前配置
bftool status

# 跨盘打包备份（默认 .zip + Deflate + Smart Store）
bftool pack C:\Work\ProjectA --to E:\Backups --prefix work --format zip --level balanced

# 按每个源独立打包为 .tar.zst，仅预览不落盘
bftool pack C:\DirA C:\DirB --to E:\Backups --format tar-zst --layout per-source --dry-run

# 完整性校验（支持单个包离线自证或整个目标盘目录；--deep 执行流式全量解压重算 SHA-256）
bftool verify E:\Backups --deep
bftool verify E:\Backups\work_20261213_100000.zip --deep --bandizip-test

# 安全解压还原（防 Zip Slip + KeepBoth + 落盘逐文件 SHA-256 复验）
bftool unpack E:\Backups\work_20261213_100000.zip --to D:\Restored

# 查看目标盘历史备份包列表
bftool history E:\Backups
```

---

## 构建、测试与安全门禁

需要 Rust/Cargo（MSRV `1.89`）与 Windows MSVC 工具链（`x86_64-pc-windows-msvc`）。

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --target x86_64-pc-windows-msvc -- -D warnings
cargo test --workspace --all-targets --locked --target x86_64-pc-windows-msvc
cargo build --workspace --release --locked --target x86_64-pc-windows-msvc
cargo audit --file Cargo.lock
python scripts/collect-third-party-notices.py
```

---

## 许可证

- 项目代码：[MIT License](LICENSE)
- 第三方依赖声明：[THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt)（由 `scripts/collect-third-party-notices.py` 根据单一根 `Cargo.lock` 校验生成）
