# bftool

Windows x64 跨盘压缩备份工具。源文件只读，备份包在目标盘写入，校验通过后原子发布。同名文件自动编号，保留两份。

**v0.2.1** · [架构与归档协议 v2](docs/CORE_ARCHIVE_BACKUP_V2_SPEC.md) · [配置示例](bftool.toml.example) · [MIT](LICENSE) · [第三方声明](THIRD_PARTY_NOTICES.txt)

## 第一次备份

准备一块与源文件所在磁盘独立的目标盘。**换盘符或换分区不一定换了物理盘。**

### 桌面版

打开 `bftool-gui.exe`，进入「打包备份」。

1. 点「添加文件夹」或「添加文件」。每个文件夹可单独设置递归和后缀筛选。
2. 点「选择目标目录」→「扫描预览」，核对跨盘检查结果、文件数和包名。
3. 点「开始打包备份」。完成后在「历史与还原」中校验或还原。

用 `.\bftool-gui.exe --demo` 体验演示数据。默认目录、压缩选项和 Bandizip 路径可在「设置」中修改。

### 命令行

在程序目录打开 PowerShell。将下方路径换成自己的目录，先预览，再执行。

```powershell
.\bftool.exe status
.\bftool.exe pack 'C:\Work' --to 'E:\Backups' --dry-run
.\bftool.exe pack 'C:\Work' --to 'E:\Backups'
```

`status` 显示卷、容量和配置信息。`--dry-run` 会检查本次备份计划，不写入目标目录。

## 选择打包方式

默认将所有源合并成一个 ZIP，使用 Deflate 均衡压缩。对 JPG、MP4、ZIP 等已压缩文件，默认直接存储。支持 UTF-8 文件名和 Zip64。

| 需求 | 在 `pack` 后添加 |
|---|---|
| 每个源单独成包 | `--layout per-source` |
| 多线程压缩为 TAR.ZST | `--format tar-zst` |
| 文件夹只选 JPG 和 PNG | `--ext 'jpg,png' --exclude-extensionless` |
| 只扫描文件夹第一层 | `--no-recursive` |
| 设置包名前缀 | `--prefix work` |

后缀筛选只作用于文件夹。仅指定 `--ext` 时仍会包含无扩展名文件。更多选项见 `.\bftool.exe pack --help`。

## 校验与还原

```powershell
.\bftool.exe history 'E:\Backups'
.\bftool.exe verify 'E:\Backups' --deep

# 将示例包名换成 history 列出的实际文件名
$archive = 'E:\Backups\backup_20261213_100000.zip'
.\bftool.exe verify $archive --deep
.\bftool.exe unpack $archive --to 'D:\Restored'
```

- **目录校验**按已完成的收据核对备份包。请保留目标目录下的 `.bftool-backup`。查看历史或校验目录时，程序可能恢复中断任务。
- **单包校验**读取包内的 `.bftool-manifest.json`。CLI 直接指定包时不会自动关联外部收据。
- **快速校验**计算整包 SHA-256 并检查结构与清单，有收据时比对摘要。加 `--deep` 会流式解压并逐文件重算 SHA-256，不写出解压文件。
- **还原**先检查路径与条目，再逐文件写入并回读校验。同名文件自动编号。

Bandizip 可选。检测到 `bz.exe` 时，`pack` 和 `verify` 可加 `--bandizip-test` 做额外交叉校验。

## 备份保护范围

| 环节 | 处理方式 |
|---|---|
| 磁盘隔离 | 默认拒绝同卷、同盘分区和共享任一磁盘的跨区卷。网络共享、已识别的虚拟盘或身份不明时阻断 |
| 源文件 | 拒绝源与目标嵌套，拦截符号链接和重解析点，读取前后复核文件状态 |
| 发布 | 在目标盘写入 `.part`，刷盘后独立回读，核对整包摘要、结构与清单，再按持有的句柄无覆盖发布 |
| 中断 | 取消时按句柄清理暂存文件。异常退出后，仅清理可核实归属的受管文件 |

隔离判断限于 Windows 可见的磁盘拓扑。虚拟机宿主、隐藏阵列或同一设备的多个命名空间可能共享介质。重要备份请另行核对实际硬件。

## 开发与测试

`bftool-core` 实现规划、打包、校验和还原，`bftool-gui` 与 `bftool-cli` 共用该引擎。构建需要 Rust 1.89 或更高版本及 Windows x64 MSVC 工具链。

<details>
<summary>构建与检查命令</summary>

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --target x86_64-pc-windows-msvc -- -D warnings
cargo test --workspace --all-targets --locked --target x86_64-pc-windows-msvc
cargo build --workspace --release --locked --target x86_64-pc-windows-msvc
cargo audit --file Cargo.lock
python scripts/collect-third-party-notices.py
```

</details>

<details>
<summary>可选的 Windows 双盘实测</summary>

先核实系统临时目录与指定验收目录位于两块独立磁盘。下例须将路径改为已授权、已存在的绝对目录。测试会在系统临时目录创建源样本，在指定目录新建临时子目录并尝试清理。

```powershell
$env:BFTOOL_REAL_VOLUME_TESTS = '1'
$env:BFTOOL_REAL_VOLUME_TARGET = 'E:\bftool-test'
try {
    cargo test --locked -p bftool-core --lib archive_backup::real_volume::real_volume_acceptance_when_requested -- --exact --nocapture
    if ($LASTEXITCODE -ne 0) { throw '实盘验收未通过' }
} finally {
    Remove-Item Env:BFTOOL_REAL_VOLUME_TESTS, Env:BFTOOL_REAL_VOLUME_TARGET
}
```

只在日志出现“实盘验收完成”且命令成功时记录结果。未启用时常规测试不执行实盘验收。启用后若目标无效、无法证明跨盘、写入或深度校验失败，测试报错。

</details>
