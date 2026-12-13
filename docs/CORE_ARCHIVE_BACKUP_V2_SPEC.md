# bftool Core Archive Backup v2 Specification (`bftool-archive-backup-v2`)

> 状态：冻结基线（Stage 1）  
> 适用范围：`crates/bftool-core`、`crates/bftool-gui`、`crates/bftool-cli`  
> 目标平台：Windows x64（`x86_64-pc-windows-msvc`，静态 CRT `+crt-static`，零外部 DLL 依赖）

---

## 1. 架构定位与不可违背红线

1. **单一技术栈纯 Rust 架构（Single-Stack Pure Rust）**
   - 彻底移除 Tauri / Vue / Node / npm / WebView2 桥接层（`apps/desktop` 与 `crates/bftool-desktop-bridge`）。
   - 仓库收敛为单一根 `Cargo.lock` 的纯 Rust Workspace：`bftool-core`、`bftool-gui`（`eframe/egui` 单文件原生 Windows GUI）、`bftool-cli`。
   - 全部核心压缩、解压、双哈希校验与还原由纯 Rust / 静态链接代码独立完成，编译产物（`bftool.exe`、`bftool-gui.exe`）不得依赖 `zstd.dll`、`vcruntime140.dll`、`WebView2Loader.dll` 等外部动态库。
   - Bandizip（`Bandizip.exe` / `bz.exe`）仅作为可选增强体验（检测到时提供快捷打开与可选 `bz.exe t` 外部交叉验包），绝不构成核心功能依赖。

2. **下线旧三根目录盘池模式**
   - 彻底废除旧版 `ready_root` / `archived_root` / `system_root` 三根目录盘池移动归档模型、盘封盘序号模型及散文件逐项 `checkpoint-NNNNNNNN.json` 机制。
   - 整个软件聚焦于单一清晰工作流：**源文件 100% 只读保留 → 流式压缩打包 → 跨盘顺序写入目标盘 → 独立回读校验 → 句柄级原子发布**。

3. **源文件 100% 只读零侵入红线**
   - 严禁删除、移动、重命名、截断或以写权限打开任何源文件或源目录。
   - 严禁在源盘（如系统/素材 SSD）生成任何临时压缩包或暂存文件。
   - 源扫描与读取全链路经由 `SafeDir` 以 `FILE_FLAG_OPEN_REPARSE_POINT` 打开，严格拦截符号链接（Symlink）、目录联接（NTFS Junction）及任何重解析点（`FILE_ATTRIBUTE_REPARSE_POINT`），并在读取前后校验文件对象身份（`FileIdentity`）、字节长度与修改时间，防止并发篡改导致的撕裂快照。

---

## 2. 跨盘保护协议（Cross-Volume Guard）

### 2.1 逻辑卷定位与物理盘识别

- 源必须存在，且类型与选择项一致。只允许尚未创建的目标目录回溯到最近已存在的祖先。访问被拒绝时停止回溯。
- 通过 `SafeDir::open(path, false)` 持有普通目录句柄，用 `GetFinalPathNameByHandleW(VOLUME_NAME_GUID)` 定位本地卷。DOS 盘符用于展示，卷序列号辅助检测变化，均不能独立证明跨盘。
- 从卷 GUID 路径去掉尾部反斜杠，以零访问权限查询 [磁盘区段](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-volume_disk_extents)。收到 `ERROR_MORE_DATA` 后按计数扩容一次，最多 1024 段。区段截断、无效或计数异常时拒绝放行。
- 对无交集的两组磁盘编号，分别查询 [设备描述符](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-storage_device_descriptor)。先读 8 字节头，再在同一设备句柄上读取最多 1 MiB 的完整描述符。长度、版本、原始属性长度或字符串偏移异常时拒绝。允许 ATA、USB、SAS、SATA、SD、MMC、NVMe、SCM 和 UFS。其余类型保守阻断，可能拒绝部分独立设备。
- `GetDiskFreeSpaceExW` 仅用于容量预检。

### 2.2 同盘阻断与嵌套阻断规则
1. **Windows 物理盘隔离**：
   - 同一 GUID 直接判同卷。不同 GUID 通过 IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS 读取完整区段，任一 DiskNumber 重合即共享磁盘，即使偏移不同。
   - 仅在两组非空、无交集且所有设备均报告支持的本地总线时判为跨盘。UNC、缺失 GUID、区段异常、查询失败或无法确认隔离的虚拟及聚合设备默认阻断，序列号和盘符不能放行。测试开关仅豁免已判同卷或共享磁盘的情形。
   - 计划预览、执行前整批检查（先于孤儿恢复）及逐任务写入前实时查询。磁盘号不持久化。判据限于 Windows 可见拓扑，无法证明隐藏的宿主介质独立。
   - 注：`SafeDir` 对路径祖先链路启用了 `FILE_FLAG_OPEN_REPARSE_POINT` 严格重解析点拦截，因此 NTFS 文件夹挂载点（`C:\mnt\d`）以及 OneDrive 未下载云端占位文件均会被安全拦截；跨盘目标请使用标准盘符挂载路径（如 `D:\`、`E:\`）。
2. **文件/目录对象身份标识**：
   - 优先通过 Win32 `GetFileInformationByHandleEx(FileIdInfo)` 获取 128 位对象身份（兼容 ReFS 与 NTFS），在 FAT32/exFAT/旧网络共享不支持时自动回退至 `GetFileInformationByHandle` 64 位索引。
3. **默认强阻断（`allow_same_volume = false`）**：
   - 在预览阶段（`plan_archive_backup`）：若任一所选源与目标目录同卷或共享底层磁盘，记录阻断级问题 `IssueCode::SameVolumeBlocked`，GUI 醒目红色提示并禁用执行按钮。
   - 预览记录目标现存目录身份和各源根目录身份。执行前检查整批源、目标卷绑定和所有已选文件的身份、大小与修改时间。只读元数据预检通过后才可创建目标或执行恢复。旧计划缺少这些身份时需重新预览，包内清单与收据协议保持 v2。
   - 执行器固定目标的卷 GUID 全路径并持有目录句柄，核对可见路径仍指向同一对象。缺失目录从已验证祖先逐级独占创建。恢复、各任务写入及原子发布沿用已核验目录，发布重试时再次检查绑定。预检不冻结源，打包仍须独立验证文件身份和读取前后元数据。
4. **测试专用显式开关（`allow_same_volume = true`）**：
   - 仅限内部配置 / 自动化单盘合成测试显式开启，GUI 默认界面永远关闭。
5. **祖先/子孙嵌套永禁（无条件句柄身份逐级比对）**：
   - 无论 `allow_same_volume` 真假，也无论卷标识是否判为同盘，均无条件通过逐级向上打开祖先目录句柄并比对 `FileIdentity`（免疫 8.3 短名、大小写与 `subst` 绕过），若目标目录与任意源路径互为同一对象或父子嵌套关系，一律硬阻断。祖先链从句柄的最终路径起算，超过 256 层或身份异常时拒绝，不能用部分结果放行。

---

## 3. 源选择、目录规则与压缩格式规范

### 3.1 多源选择与独立文件夹筛选
- 请求 `ArchiveBackupRequest` 支持同时选择多个源项（`ArchiveSourceItem::File` 或 `ArchiveSourceItem::Directory`）。
- 每个 `Directory` 源独立保存 `DirectoryOptions`：
  - `recursive: bool`（是否包含子文件夹）
  - `extensions: Option<Vec<String>>`（小写去重后缀白名单；`None` 表示全部非空后缀）
  - `include_extensionless: bool`（是否包含无后缀文件及 `.hidden` 类点文件）
- `parse_extensions` 沿用严格的输入规范化与边界检查（≤ 32768 字节、单项 ≤ 64 字符 / 128 字节、≤ 128 个后缀、拒绝路径/通配符/冒号/控制字符）。
- 筛选后命中 0 个普通文件时，预览报告阻断问题 `IssueCode::EmptySelection`，执行前直接拒绝且不在目标盘创建元数据。

### 3.2 打包布局与包内路径确定性消歧
支持两种打包方式（`PackageLayout`）：
1. **`MergedSingleArchive`（默认：所有源合并为一个压缩包）**
   - 输出命名：`<prefix>_<YYYYMMDD_HHMMSS>.<ext>`（如 `backup_20261213_003500.zip`）。
   - 包内相对路径统一采用 UTF-8 正斜杠 `/` 分隔符（严禁出现 `\`），不带前导 `/`：
     - 文件夹源 `Alpha` 映射为 `<RootName>/<rel_path>`，保证 Bandizip 双击/解压时结构整洁不炸包（no tarbomb）；
     - 单个文件源 `report.pdf` 映射为 `<FileName>`；
     - 多源顶层名称发生大小写不敏感冲突时，按选择顺序确定性编号为 `<Name> (2)`、`<Name> (3)`（文件保留后缀如 `report (2).pdf`）；
     - 包根目录名称 `.bftool-manifest.json` 严格保留给自包含清单，若用户显式选择了同名根目录单文件，自动重命名为 `.bftool-manifest (source).json`（并在清单的 `source_relative_path` 中保留原始名）。
2. **`PerSourceArchive`（每个所选源各自生成一个压缩包）**
   - 批量计划拆分为 $N$ 个独立 `ArchiveJobPlan`，每个输出命名为 `<prefix>_<sanitized_source_stem>_<YYYYMMDD_HHMMSS>.<ext>`，各自具备独立的 `job_id`、`.part` 暂存、独立回读校验、原子发布与 `.bftool-manifest.json`。

### 3.3 Bandizip 友好型格式、算法与智能免二次压缩
| 格式 (`ArchiveFormat`) | 扩展名 | 核心特性 | 支持档位 (`CompressionPreset`) |
| :--- | :--- | :--- | :--- |
| `Zip`（默认主力） | `.zip` | `ZipWriter::new_stream` 纯顺序无回跳写入 + `.set_auto_large_file()` 自动 Zip64（突破 4 GiB 与 65,535 条目上限）+ 非 ASCII 路径强制设置通用位标志 Bit 11 (`0x0800`, UTF-8 EFS) + `/` 分隔符，Bandizip 双击秒开中央目录树 | `Store`（仅打包） / `Fast` / `Balanced`（默认） / `Max`；压缩算法可选 `Deflate`（默认 100% 兼容，纯 Rust `miniz_oxide`）、`Store` 或 `Zstd`（Bandizip 7+ 极速高压缩） |
| `TarZst`（碎文件高压缩） | `.tar.zst` | 标准 PAX UTF-8 扩展头 TAR（无损支持中文超长路径与 >8 GiB 单文件）+ 多线程静态链接 Zstandard (`zstdmt`) + 强制开启 Zstd 帧 XXH64 内容校验和 (`include_checksum(true)`) | `Store`（L1 极速封装）/ `Fast`（L1）/ `Balanced`（L3 默认）/ `Max`（L15） |

**智能免二次压缩（Smart Store Bypass，`.zip` 模式默认开启）**：
- 对以下高熵 / 已压缩扩展名（不区分大小写）以及 `< 64` 字节极小文件，在 `.zip` 中按条目自动降级为 `CompressionMethod::Stored` 直通写入，避免无效 CPU 消耗并保持中央目录索引完整：
  - 压缩/归档：`zip`, `7z`, `rar`, `zst`, `zstd`, `gz`, `tgz`, `bz2`, `tbz2`, `xz`, `txz`, `lz4`, `br`, `cab`, `iso`, `dmg`, `apk`, `ipa`, `jar`, `whl`, `nupkg`, `deb`, `rpm`
  - 音视频：`mp4`, `m4v`, `mkv`, `avi`, `mov`, `wmv`, `flv`, `webm`, `m2ts`, `mp3`, `aac`, `m4a`, `ogg`, `opus`, `flac`（刻意排除 `.ts` 以免误跳 TypeScript 源码）
  - 图片/压缩文档：`jpg`, `jpeg`, `png`, `webp`, `avif`, `heic`, `heif`, `gif`, `pdf`, `docx`, `xlsx`, `pptx`, `epub`

---

## 4. 单遍流式双哈希管线与 O(1) 内存保证

1. **预览阶段零内容读取**：`plan_archive_backup` 仅通过 `SafeDir` 采集元数据（路径、大小、mtime、`FileIdentity`、卷身份、可用空间），不在预览阶段读取 GB/TB 级正文。
2. **执行阶段单遍流式双哈希（Single-Pass Dual-Hash）**：
   - 每个任务仅分配一个固定大小的源读取缓冲区（`1 MiB`）与一个固定大小的目标顺序写入缓冲（`2 MiB` `OuterHashCancelWriter`），在全部文件循环中复用，载荷内存占用严格保持常数级 $O(1)$（与单文件体积、总数据体积无关）。
   - 逐文件以**零侵入只读共享模式**（`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` + `FILE_FLAG_OPEN_REPARSE_POINT`，绝不阻塞外部程序对源文件的读写，并校验 `ordinary` 非重解析点）打开源文件 → 校验 `FileIdentity` 与计划一致 → 分块读取并同步更新**单文件原始 `SHA-256`** → 送入内存压缩器 → 压缩字节经 `OuterHashCancelWriter` 顺序写入目标盘 `.part` 并同步更新**外层压缩包 `SHA-256`** → 文件 EOF 后校验总读入字节数、修改时间与 `FileIdentity` 未发生并发漂移。
   - **重要不变量**：ZIP 采用 `ZipWriter::new_stream`（使用 Data Descriptor，不回跳修改 Local File Header），对计划字节数 ≥ `4 GiB - 64 MiB` 的条目显式设置 `SimpleFileOptions::large_file(true)`（并叠加 `set_auto_large_file()` 兜底），确保目标盘写入为 100% 顺序追加 I/O，且写入期计算的 `write_outer_sha256` 与落盘后独立回读的 `readback_outer_sha256` 逐字节精确一致。
3. **包内自包含清单（`.bftool-manifest.json`）**：
   - 当所有源文件完成单遍流式写入后，将汇总好的 `InArchiveManifest`（`schema = "bftool-archive-manifest-v2"`）序列化为 UTF-8 JSON，作为最后一个条目写入压缩包根目录 `".bftool-manifest.json"`，再完成压缩包尾部（ZIP Central Directory / Zip64 EOCD 或 TAR EOF + Zstd Frame Checksum）封装、`flush` 与 `stage_file.sync_all()`。
   - **包内清单体积安全上限与规划期预检**：包内 `.bftool-manifest.json` 统一安全上限为 **`MAX_MANIFEST_JSON_BYTES = 512 MiB`**（约支持 85 万–120 万个文件条目）。`plan_archive_backup` 在扫描元数据时即通过 `estimate_manifest_json_bytes` 提前预估，超限直接产出阻断问题 `IssueCode::InvalidOptions`，绝不耗时打包数小时后才在发布前失败；单文件字节载荷缓冲区始终保持 $O(1)$，清单/中央目录元数据随文件数 $O(N)$ 增长。
   - 任何用户使用 Bandizip 打开压缩包即可直接查看 `.bftool-manifest.json`，包含：
     - `schema`: `"bftool-archive-manifest-v2"`
     - `version`: `2`
     - `job_id`, `created_at_utc`, `format`, `compression_preset`, `zip_codec`, `smart_store_bypass`, `layout`, `source_volume`, `target_volume`
     - `total_files`, `total_raw_bytes`
     - `files`: 数组，每项含 `archive_path`, `source_index`, `source_relative_path`, `size`, `mtime_utc`, `sha256`（大写 64 位十六进制）, `compression_method`, `smart_store_bypassed`。

---

## 5. 包级元数据协议、状态机与句柄级原子发布

### 5.1 目标盘目录布局（`bftool-archive-backup-v2`）
```text
<target_dir>/
  <published_archive>.zip              # 最终发布的只读备份包（KeepBoth 防覆盖）
  .bftool-backup/
    jobs/
      <job_id>/
        job.json                       # 阶段前落盘的不可变任务意图记录
        stage/
          <archive>.<pid>.<ns>.<seq>.part  # 句柄独占暂存文件（取消/异常即刻销毁，发布后移出）
        staged.json                    # 独立回读校验通过后、重命名发布前落盘的崩溃恢复锚点（含 FileIdentity/外层 SHA）
        manifest.json                  # 发布成功后落盘的包内清单镜像（加速历史页 O(jobs) 列表）
        receipt.json                   # 最终不可变收据（Completed / Interrupted / Cancelled / Failed）
```
- 彻底废除每拷贝 1 个散文件就写 1 个 `checkpoint-NNNNNNNN.json` 的机制，元数据写入量从 $O(\text{files})$ 降至每包恒定 $O(1)$（仅 3 个小 JSON 文件）。

### 5.2 任务状态机与 Windows 句柄级原子发布协议
状态迁移：`Planned` → `Staging` → `VerifyingStage` → `Publishing` → `Completed`（任意发布前失败或取消均进入 `Cancelled` / `Failed` 并执行 `.part` 句柄销毁）。

1. **创建持权 `.part` 句柄（`Staging`）**：
   - 在 `stage/`（`SafeDir`）中通过 `CreateFileW` 以 `create_new(true)`、`access_mode(GENERIC_WRITE | DELETE | FILE_READ_ATTRIBUTES)`、`share_mode(FILE_SHARE_READ)`、`FILE_FLAG_OPEN_REPARSE_POINT` 创建 `.part`，并校验非重解析点普通文件。
   - 由于 `share_mode` 仅允许 `FILE_SHARE_READ`（拒绝外部 `WRITE` 与 `DELETE`），在句柄持续持有期间任何外部进程均无法篡改、重命名或删除 `.part`。
2. **落盘与强制独立回读校验（`VerifyingStage`）**：
   - 压缩包流封装完毕后执行 `BufWriter::flush` + `stage_file.sync_all()`（`FlushFileBuffers` 强制刷入目标物理盘）。
   - 记录 `stage_id = SafeDir::file_identity(&stage_file)` 与 `archive_bytes`。
   - 通过 `SafeDir::open_stage_readback` 打开**独立只读句柄 `readback_file`**（`GENERIC_READ`，`share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)`，`FILE_FLAG_OPEN_REPARSE_POINT`），断言 `ordinary` 且 `file_identity(&readback_file) == stage_id`。
   - **独立回读双验**：
     1. 外层 SHA-256 独立回读（优先采用 `FILE_FLAG_NO_BUFFERING` + 4 KiB 扇区对齐 1 MiB 缓冲区绕过 OS 页面缓存直读物理介质；在不支持无缓冲的文件系统上自动回退至标准顺序读句柄），从偏移 0 读至 EOF，验证实际字节数 == `archive_bytes` 且 `readback_outer_sha256 == write_outer_sha256`；
     2. 归档结构完整性校验：
        - `.zip`：用 `ZipArchive` 解析 EOCD / Zip64 EOCD 与 Central Directory，校验条目数 == `files.len() + 1`、逐项校验路径与原始字节数一致、校验所有非 ASCII 条目原始中央目录通用位标志 Bit 11 (`0x0800`) 置位、提取包内 `.bftool-manifest.json` 并验证其与内存清单逐字节一致；
        - `.tar.zst`：流式解压所有 Zstd 帧（触发 Zstd 帧 XXH64 校验）与 TAR 头校验和，核对全部条目路径与字节数，提取包内 `.bftool-manifest.json` 逐字节比对一致。
   - **关键句柄顺序与崩溃恢复锚点**：回读校验结束后**立即显式 `drop(readback_file)`**，使 `stage_file` 恢复为 `.part` 的唯一存活句柄；在调用重命名之前，先经 `SafeDir::write_metadata_new` 落盘 `staged.json`（记录 `stage_file_identity`、`archive_bytes`、`outer_sha256`、`manifest_sha256`、`requested_archive_name`）。
3. **句柄级 `no-replace` 原子发布 + 格式感知 `KeepBoth`（`Publishing`）**：
   - 再次校验 `stage_dir` 与 `target_dir` 的 `SafeDir` 绑定未漂移，且取消标志未置位。
   - 候选命名按格式感知拆分后缀：
     - `.zip`：`name.zip` → `name (1).zip` → `name (2).zip` ...
     - `.tar.zst`：`name.tar.zst` → `name (1).tar.zst` → `name (2).tar.zst` ...（绝不破坏 `.tar.zst` 复合后缀）。
   - 对当前持续持有的 `stage_file` 调用 `SetFileInformationByHandle(..., FileRenameInfo { ReplaceIfExists: 0 })` 原子发布到 `target_dir`。仅在内核返回 `AlreadyExists` 时递增序号重试（上限 10,000 次），其余错误直接中止失败，绝不覆盖目标盘已有文件。
   - 发布成功后记录 `published_archive_name` 与 `published_file_identity`，再释放 `stage_file`，并经 `SafeDir::write_metadata_new` 原子写入 `manifest.json` 与 `receipt.json`（`state = "Completed"`），清理空的 `stage/` 目录。
4. **崩溃恢复（断电/强杀孤儿修复）与并发取消零残留清理**：
   - **掉电孤儿恢复**仅处理缺失收据的合法任务。备份启动、历史扫描和整目录校验均可触发恢复。历史与校验入口若无法固定原目录，则跳过恢复写入。
   - 校验已有 `job.json` 与 `staged.json`（每份不超过 1 MiB）的协议、任务、格式、命名及计数，排他打开已有 `job.lock`。缺失、损坏、锁被占用、收据不可读或归属不明时保留现场。禁止按后缀批量删除。
   - 核对文件身份、大小、外层 SHA-256、包内清单哈希和任务信息。已发布的有效包可补写 `Completed`。对核验通过的未发布暂存包，先原子写入 `Interrupted` 收据，再通过同一持权句柄尽力清理。收据写入失败时保留文件，后续可重试。写收据后若断电或清理失败，仍可能留下暂存文件。缺失恢复锚点时不作猜测性清理。
   - **并发取消与故障清理**：写入循环、压缩回调、回读校验与发布前均高频检查 `cancel: &AtomicBool`（`Ordering::Acquire`）。在 `published == false` 的任意取消或错误路径：先销毁包装器与 `readback_file`，再对持有的 `stage_file` 优先调用 `SetFileInformationByHandle(..., FileDispositionInfoEx { FILE_DISPOSITION_DELETE | FILE_DISPOSITION_POSIX_SEMANTICS })`（不支持时回退至 `FileDispositionInfo`）并 `drop(stage_file)`，由 Windows 内核按对象句柄立即解除目录项并销毁暂存文件，确保**零 `.part` 残留**且绝不误删未知同名文件。

---

## 6. 纯 Rust 双重校验与安全还原防御边界

### 6.1 `verify_archive_file` / `verify_backup_target`
- **双源兼容与信任边界**：既支持基于 `<target_dir>/.bftool-backup/jobs/<job_id>/receipt.json` 的有收据核对（以 `receipt.json` 的 `outer_sha256` 与 `manifest_sha256` 为防篡改信任锚），也支持对任意独立拷贝出来的 `.zip` / `.tar.zst` 备份包依靠包内 `.bftool-manifest.json` 离线自证（防范存储介质比特腐烂与意外截断损坏）。
- **`VerifyMode::Fast`（快速校验）**：
  - 经 `SafeDir::read_regular` 只读打开（拒绝对符号链接校验）；
  - 单遍回读计算外层 `SHA-256` 并与收据比对（若有收据）；
  - 解析 ZIP Central Directory（含 Zip64）或对 `.tar.zst` 流式解帧扫描 TAR 头与帧校验和（注：由于固实流结构，`.tar.zst` 快速校验亦需流式解帧至流尾读取 `.bftool-manifest.json`，但不重算每个源文件的内部 `SHA-256`），核对条目集合 1 对 1 双射、字节大小与合法路径；
  - 若收据存在，额外比对 `manifest_sha256` 与 `published_file_size`。
- **`VerifyMode::Deep`（深度全量解压校验）**：
  - 执行 `Fast` 的全部检查；
  - 纯 Rust 流式解压包内**全部文件条目**（固定 1 MiB 内存缓冲，**零磁盘落地**，支持高频取消），**对每个条目强制施加解压炸弹上限（`Read::take(expected_size + 1)`，实际解压字节超过清单声明 `size` 立即中止报错）**，逐条目重算原始 `SHA-256`（`.zip` 同步校验 CRC-32）并与 `.bftool-manifest.json` 逐项比对。
- **可选 Bandizip 外部交叉验包**：在纯 Rust 校验完成后，若用户显式开启且本机检测到 `bz.exe`，附加执行 `bz.exe t <archive_path>`（支持取消时终止子进程）并汇报外部验证结果。

### 6.2 `restore_archive` 与 Zip Slip 防御规范
1. **严格路径净化器（`validate_archive_entry_path`）**：
   - 拒绝空字符串、NUL (`\0`)、ASCII 控制字符 (`< 0x20`) 及 Windows 非法文件名字符 `< > " | ? *`；
   - 拒绝任何反斜杠 `\`（阻断 Windows 特有 `..\evil` 穿越攻击）；
   - 拒绝任何冒号 `:`（阻断盘符绝对路径 `C:/...` 与 NTFS Alternate Data Stream `a.txt:Zone.Identifier` 注入）；
   - 拒绝前导 `/` 或尾随空路径段（`//`）；
   - 按 `/` 切分后逐段检查：拒绝 `.`、`..`、以点 `.` 或空格结尾的分量（阻断 Win32 静默截断陷阱）；提取首个 `.` 之前的主名并去除尾随空格与点后，拒绝大小写不敏感的 Windows 保留设备名（`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM0`..`COM9`, `COM¹`, `COM²`, `COM³`, `LPT0`..`LPT9`, `LPT¹`, `LPT²`, `LPT³`，阻断 `NUL.txt` 与 `CON .txt` 等变体）。
2. **禁止链接与特殊文件还原（按平台解析属性）**：
   - `.zip`：依据创建平台（Unix/macOS 系按高 16 位 Unix mode 检查 symlink `0o120000` / 特殊文件类型；DOS/NTFS 系检查低 16 位 Windows 属性 `FILE_ATTRIBUTE_REPARSE_POINT = 0x400`，并结合 `zip::read::ZipFile::is_symlink()`）命中即硬拒绝；
   - `.tar.zst`：仅允许 `EntryType::Regular`（与合法的 `EntryType::Directory`），遇到 `Symlink`、`Link`（硬链接）、字符/块设备、FIFO 一律硬拒绝。
   - **解压炸弹防御**：还原每个条目时以 `Read::take(expected_size + 1)` 限流，若解压流超出清单声明 `size` 立即中止并销毁 `.part`。
3. **锚定 `SafeDir` 的 `KeepBoth` 还原与落盘复验**：
   - 目标还原根目录通过 `SafeDir::open(dest_dir, true)` 打开（拦截沿途与目标目录本身的重解析点/Junction）；
   - 逐文件在目标父 `SafeDir` 中创建持权 `.part` → 流式解压写入并算 `SHA-256` → `sync_all()` → 以 `FileRenameInfo(ReplaceIfExists=0)` 原子发布（遇到同名未知文件按 `KeepBoth` 自动编号为 `stem (1).ext`，绝不覆盖已有文件）；
   - 发布后经 `SafeDir::read_regular` 从磁盘独立回读每个还原文件（校验 `file_identity` 一致），逐文件核对落盘 `SHA-256` 与 `.bftool-manifest.json` 严格相等。
