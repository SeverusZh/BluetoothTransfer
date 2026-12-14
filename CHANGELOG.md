# 变更记录

## 2.1.0 2026-12-14

### 新增

- 待发送列表整体打包为 zip 发送：文件、文件夹与文本合并为单个任务；条目名去重规则为单文件按显示名、文件夹按前缀加相对路径、全局且大小写不敏感，重名追加 ` (1)`、` (2)` 后缀；文件夹条目名中的 Windows 非法字符与控制字符替换为 `_`；条目名拒绝绝对路径、`..` 穿越与反斜杠；累计源大小受 ZIP32 的 4 GiB 上限约束，超限在写入前拒绝；文本先写入 pending 临时文件，打包结束或失败后清理。
- 用底部状态栏替换顶部提示条：10 个指示灯覆盖后端、助手、接收、扫描、队列、待发送、通知、托盘、日志与最近操作，另显示最近消息、消息关闭按钮与版本号；指示灯悬停给出状态说明，窄窗口按行换行；信息与警告分别约 6 秒、12 秒后自动消失，错误消息保留到被新消息取代或手动关闭。

## 2.0.8 2026-12-12

### 修复

- Windows 托盘图标缺失：通知图标结构体大小字段从未赋值，`Shell_NotifyIconW` 直接失败，最小化到托盘后没有图标；同时补上 `TaskbarCreated` 重注册，资源管理器重启后图标自动恢复，重注册失败时每 5 秒重试。
- 托盘失效后窗口无法找回：窗口隐藏到托盘后若托盘不可用，界面会恢复主窗口并提示；Linux 托盘宿主掉线与排队隐藏命令同时发生时不再误隐藏。
- 窗口状态文件中的 `NaN` 与无穷值会导致尺寸或位置异常，加载与保存时回退默认值。
- 助手通道确认偏移校验过宽：发送端接受无进展或跳跃的确认，可能无限重发同一分片或跳过未发送字节；停等协议下改为必须精确等于刚发送分片的结束偏移。
- 接收端接受零长度数据分片，持续发送可长期占用单活跃接收槽；现在以协议错误拒绝。

### 变更

- 重新绘制品牌图标：蓝色圆角底、白色蓝牙符文与双向传输箭头，16 至 256 像素逐尺寸栅格化，16 与 32 像素做小尺寸简化以保证可读。
- 托盘图标改为由应用主图标缩放生成，窗口、安装包与托盘共用同一图案。

## 2.0.7 2026-12-08

### 新增

- 接收页、队列页与日志页新增清空操作。
- Windows 资源管理器右键菜单支持多选文件发送。
- 设置页新增三个开关。
- bt-api 契约版本升至 3：Config 与 ConfigPatch 新增 notify_enabled、close_to_tray，旧数据缺键保持默认 true。

## 2.0.6 2026-11-30

### 新增

- 文本框支持 Ctrl+V 原生粘贴，启用 eframe clipboard。
- 单文件待发送项可内联编辑发送文件名；仅修改上线名，不改本地文件；发送前清洗非法字符；单文件 zip 保留编辑名并补齐 `.zip` 后缀。
- 发送页支持把剪贴板中的文件、图片或文本作为待发送文件加入；文本保存为 `.txt`、图片保存为 `.png`，文件名可继续编辑。

### 说明

- 文件夹与文本的发送名称仍由打包或设置生成；界面选择的多个文件会拆成可逐项改名的单文件项。
- 发送名超过 110 字节时 journal 无法记录，任务仍会发送，但断点续传不可用。

## 2.0.5 2026-11-30

### 修复

- 升级迁移：首次启动删除 `devices` 表中地址等于本机蓝牙适配器地址的残留记录，修复旧版本错误解析导致的设备重复与 OPP 发送到本机地址。
- 队列移除：移除失败任务后不再回发状态，避免界面重新插回队列或重复写记录。
- 队列进度：进度事件补发发送态，状态显示为“发送中”；百分比移出进度条，未知总大小独立提示，避免文字与进度条重叠。

## 2.0.4 2026-11-30

### 修复

- OPP 发送失败：RFCOMM 服务发现默认使用缓存 SDP，远端在缓存建立后才启动的 OPP 服务查不到；连接与探测改用 Uncached 查询，并检查 `RfcommDeviceServicesResult.Error`，查询失败不再误报“未声明服务”。

## 2.0.3 2026-11-30

### 修复

- 接收服务启动失败：RFCOMM 服务提供者在 `StartAdvertising` 前先绑定 `StreamSocketListener` 的服务名，修复 Windows 接收服务启动报 `0x80070015`。

## 2.0.2 2026-11-30

### 修复

- Windows 配对超时：`DeviceInformation.Id` 的首个 MAC 是本机适配器地址，改为解析 `-` 之后的远端 MAC；`BluetoothAddress` 改用大端 48 位值，避免地址字节反转。
- 扫描配对状态：扫描开始时枚举系统已配对设备，修正 AEP 的 `Pairing.IsPaired` 误报；已配对设备不再显示未配对，`--paired-only` 可正确过滤。

## 2.0.1 2026-11-28

修复 Windows 真机反馈的四个缺陷。

### 修复

- 安装器中文乱码：安装器脚本与被 include 文件统一为 UTF-8 带 BOM，编译时显式指定输入字符集，界面中文正常显示。
- 设置页无法滚动：纵向超长页面改用滚动容器，滚轮与拖动可用，窗口缩小时内容仍可到达。
- 右键菜单与任务栏图标缺失：bt-gui 嵌入 ico 资源并设置窗口图标，右键菜单项与 SendTo 快捷方式写入图标。
- GUI 启动弹出控制台窗口：bt-gui 改为 Windows GUI 子系统，bt 保持控制台子系统以保留 CLI 输出。

## 2.0.0

Rust 重写版本，取代原 Windows .NET 8 WPF 实现。

### 重构要点

- 单一 Rust workspace：bt-core、bt-api、bt-transport、bt-store、bt-engine、bt-app、bt-platform、bt-gui 与 bt-cli。
- GUI 与 CLI 共用 bt-api 契约和 bt-app 装配根，后端可替换为无硬件 MockBackend。
- 助手私有协议 v1、OBEX 对象推送、断点续传 journal、接收服务与旧版数据迁移全部重写。
- 新增跨平台 GUI、Linux BlueZ / Windows WinRT 传输后端、NSIS 安装器与 Linux 打包。
- 单文件 zip 打包统一由 bt-app 提供，CLI 与 GUI 行为一致，产物生命周期由 journal 终态决定：取消后保留供续传，完成、显式取消或 TTL 清理时删除。
- 配对 PIN 通过 answer_pin 从 CLI 或 GUI 回填到传输层，不再固定为 0000。

### 审查修复

- 单文件与文件夹 zip 按 ZIP32 上限校验：单文件或累计未压缩大小达到 4 GiB 时以退出码 1 拒绝，不产出归档、不残留 `pending/` 半成品。
- 发送取消保留可续传条目：Ctrl+C 后 journal 条目转为 paused 并保留载荷（包括 CLI/GUI 预打包的 zip），`resume list` 可见、`resume run` 可继续；只有 `resume cancel`、完成、abandon 规则或 TTL 清理会移除。
- 权限错误映射为 `error.kind=permission` 与退出码 4；新增 `locked` 分类对应锁等待失败，退出码同样为 4。
- `--json` 与 `--events` 在参数解析失败、btrecv 解析失败、REPL 内错误与 REPL 的 `help`/`?` 时输出契约内的对象。
- 发送进度每 60 秒续租 journal 并更新已确认偏移；无进度超过 6 分钟时退回租约判断，Linux 与 Windows 有进程存活判定兜底，其它平台仍可能按租约被接管，边界见 `docs/PROTOCOL.md`。
- 打开后端时只有 `send`、`recv` 与 `gui` 自动恢复 journal；查询、配置、导出与 `resume list` 不再触发发送。
- MSRV 由 1.85 修正为 1.95，依据 eframe/egui 0.37 的 `rust-version`；`cargo xtask msrv` 与 CI 校验声明一致性。
- `send folder` 在入队前预检 ZIP32 上限，超限时输出 `error.kind=unsupported` 与拆分建议，而不是仅落到任务错误字符串。
- CLI e2e 增加真实后端路径：只读命令不改 journal，`send` 触发自动续传；并用真实进程 SIGINT 与停顿链路验证取消后保留 zip 载荷。
- 发送 provenance 显式化：打包与恢复步骤写入自产标志，journal cleaner 只清理自产载荷；pending 内的用户源文件在 CLI/GUI/引擎入队被拒绝。损坏 journal 与 symlink 或 `..` 逃逸不再触发 settle 误删。
- GUI selftest 支持 skipped 状态；CLI 退出码文档把单实例占用归入 3，与 Busy 实现一致。
- bt-api 契约版本升至 2：SendItem 增加内部 produced/recovered 字段并禁止从外部 JSON 置位，SelftestCheck 增加 skipped；公开结构字段变更不再以 1 发布。
- GUI 与 CLI 一致拒绝 pending/ 内的用户源文件，zip 打包前同样提示移出；单实例占用时 CLI 的 gui 命令给出对应 hint 而非无显示环境提示。

### 破坏性变更

- 程序与数据目录改为 Rust 版本的布局：配置在 `<配置根>/BluetoothTransfer/config.toml`，数据在 `<数据根>/BluetoothTransfer/`，journal 位于 `journal/send-journal.bin`。
- CLI 改为 `bt` 与 `btrecv` 两个可执行文件，退出码统一为 0 成功、1 操作失败、2 用法错误、3 占用、4 权限、5 未找到；旧命令名保留隐藏别名。
- GUI 无子命令入口、托盘、单实例与外部收件箱行为由新实现接管。
- OPP 分片默认值与上限统一为 65023 字节；旧配置中的越界值由归一化规则收敛。

### 迁移

- 用 `bt migrate --from <旧配置目录>` 导入旧版 config.json、data.db 与 send-journal.json；重复执行幂等，`--dry-run` 先探测。
- 旧版 .NET 源码归档在 `legacy/dotnet/`，只读参考，不参与构建。
- 真机验收边界见 `docs/ACCEPTANCE.md` 与 `docs/RELEASE.md`。
