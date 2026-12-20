# 蓝牙传输

[![CI](https://github.com/SeverusZh/BluetoothTransfer/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/SeverusZh/BluetoothTransfer/actions/workflows/ci.yml)
[![Version](https://img.shields.io/badge/version-2.2.1--alpha.1-blue)](CHANGELOG.md)
[![License](https://img.shields.io/badge/license-MIT-green)](LICENSE)

跨平台蓝牙文件传输工具，Rust 重写版本。图形界面与命令行共用同一套后端，覆盖设备发现、配对、OPP 与私有助手通道发送、断点续传、接收、记录、迁移与自检。

发送页支持文本框 Ctrl+V 原生粘贴；剪贴板中的文件、图片或文本可作为待发送文件加入，单文件待发送项可直接编辑发送文件名，改动只影响发送名称，不修改本地文件。待发送列表可整体打包为一个 zip 发送，可在打包按钮右侧自定义压缩包名，留空时生成带时间戳的默认名，累计源大小上限 4 GiB。底部状态栏使用固定名称与状态灯，状态变化只更新灯色与悬停说明。

- 仓库：https://github.com/SeverusZh/BluetoothTransfer
- 版本：2.2.1-alpha.1
- 许可证：MIT
- 工具链：固定 1.100.1，MSRV 1.95

## 项目定位

本仓库是原 Windows .NET 8 版本的 Rust 重写实现，产物为单一 workspace 下的 GUI 与 CLI，两者通过 `bt-api` 契约共用同一后端、同一配置与同一记录库，记录互通。

普通发送与接收使用两条通道：

- OPP：标准 OBEX 对象推送，兼容 Android 与常见蓝牙文件接收端，不要求对端安装本应用；传输为明文。
- 私有助手通道：自定义 RFCOMM 协议，要求收发两端都运行本应用，支持分片级断点续传与端到端 SHA-256 校验。

图形助手另有独立的蓝牙共享剪贴板服务。两端都需运行 2.2.0 或支持同一协议的版本。

与原 .NET 版本的关系：旧实现归档在 `legacy/dotnet/`，只读参考，不参与构建、测试与发布；v1.x 发布产物来自旧实现，旧配置、记录与发送 journal 可用 `bt migrate` 迁移。

## 下载与安装

发布由 `.github/workflows/ci.yml` 负责：`main` 上的质量门禁与 Windows、Linux 打包全部通过后，自动读取根 `Cargo.toml` 的 `workspace.package.version`，创建 `v<version>` 标签并发布稳定版 Release，不需要人工打标签或手动触发。预发布版本只由精确的 `v<version>` 标签触发，不合入 `main`，不标记为 latest；同名 Release 已存在时幂等跳过。

### 稳定版 2.2.0

| 平台 | 产物 | 文件名 |
| --- | --- | --- |
| Windows | 安装器 | `BluetoothTransfer-2.2.0-setup.exe` |
| Windows | 图形界面绿色包 | `BluetoothTransfer-2.2.0-windows-x64.zip` |
| Windows | cli-only 包 | `BluetoothTransfer-2.2.0-cli-windows-x64.zip` |
| Linux | deb 包 | `bluetooth-transfer_2.2.0_amd64.deb` |
| Linux | AppImage | `BluetoothTransfer-2.2.0-x86_64.AppImage` |

下载地址形如 `https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.0/<文件名>`：

- [BluetoothTransfer-2.2.0-setup.exe](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.0/BluetoothTransfer-2.2.0-setup.exe)
- [BluetoothTransfer-2.2.0-windows-x64.zip](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.0/BluetoothTransfer-2.2.0-windows-x64.zip)
- [BluetoothTransfer-2.2.0-cli-windows-x64.zip](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.0/BluetoothTransfer-2.2.0-cli-windows-x64.zip)
- [bluetooth-transfer_2.2.0_amd64.deb](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.0/bluetooth-transfer_2.2.0_amd64.deb)
- [BluetoothTransfer-2.2.0-x86_64.AppImage](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.0/BluetoothTransfer-2.2.0-x86_64.AppImage)

### 预发布 2.2.1-alpha.1

预发布不合入 `main`，也不更新 latest；稳定版仍为 2.2.0。Windows 安装器会覆盖 `%LOCALAPPDATA%\Programs\BluetoothTransfer` 下的同一安装位置，复测推荐使用绿色包。建议两端先退出原托盘程序，再同时换用本预发布版。真机蓝牙互通尚未确认；反馈请提供两端共享页显示的错误阶段与错误码，并遮盖设备名称与地址。

| 平台 | 产物 | 下载 |
| --- | --- | --- |
| Windows | 安装器 | [BluetoothTransfer-2.2.1-alpha.1-setup.exe](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.1-alpha.1/BluetoothTransfer-2.2.1-alpha.1-setup.exe) |
| Windows | 图形界面绿色包 | [BluetoothTransfer-2.2.1-alpha.1-windows-x64.zip](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.1-alpha.1/BluetoothTransfer-2.2.1-alpha.1-windows-x64.zip) |
| Windows | cli-only 包 | [BluetoothTransfer-2.2.1-alpha.1-cli-windows-x64.zip](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.1-alpha.1/BluetoothTransfer-2.2.1-alpha.1-cli-windows-x64.zip) |
| Linux | deb 包 | [bluetooth-transfer_2.2.1-alpha.1_amd64.deb](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.1-alpha.1/bluetooth-transfer_2.2.1-alpha.1_amd64.deb) |
| Linux | AppImage | [BluetoothTransfer-2.2.1-alpha.1-x86_64.AppImage](https://github.com/SeverusZh/BluetoothTransfer/releases/download/v2.2.1-alpha.1/BluetoothTransfer-2.2.1-alpha.1-x86_64.AppImage) |

### Windows

- 安装器：per-user 安装到 `%LOCALAPPDATA%\Programs\BluetoothTransfer`，写入 `HKCU`，不申请管理员权限；默认创建开始菜单项与卸载入口，可选资源管理器右键菜单、SendTo 快捷方式与开机自启。静默安装为 `BluetoothTransfer-<version>-setup.exe /S`。
- 绿色包：解压后直接运行 `bt-gui.exe`，包内附 `LICENSE`，仓库存在 `README.md` 时一并打入。
- cli-only 包：`bt.exe` 与 `btrecv.exe`，不链接 GUI 依赖，适合脚本与服务器环境。
- 升级只覆盖程序文件，保留 `%LOCALAPPDATA%\BlueToothTransfer` 与 `%APPDATA%\BlueToothTransfer` 下的配置、记录与日志。
- 图标：`bt-gui.exe` 内嵌应用图标，窗口、任务栏、资源管理器右键菜单与 SendTo 快捷方式使用同一图标。
- 无控制台窗口：`bt-gui.exe` 为 Windows GUI 子系统，双击启动不弹出命令行窗口；`bt.exe` 与 `btrecv.exe` 保持控制台子系统，保留标准输出与退出码。
- 界面自检：`bt-gui.exe --selftest` 没有控制台输出，默认把 JSON 报告写到 `%TEMP%\bt-gui-selftest.json`；可用 `--selftest --report <路径>` 指定报告文件。

### Linux

- deb 包：`sudo apt install ./bluetooth-transfer_<version>_amd64.deb`，安装 `/usr/bin/bt-gui`、`/usr/bin/bt`、`/usr/bin/btrecv`、桌面文件与图标。`postinst`/`postrm` 只尝试刷新桌面数据库与图标缓存，失败不阻断安装。
- AppImage：`chmod +x` 后直接运行；无 FUSE 环境使用 `APPIMAGE_EXTRACT_AND_RUN=1`。
- 运行依赖 BlueZ 提供的 `org.bluez` D-Bus 服务；图形界面还需要 X11 或 Wayland 会话；Linux 共享剪贴板当前需要 X11/XWayland（纯 Wayland 且无 XWayland 时返回不支持；启动能力检查只校验 DISPLAY 语法，不读取剪贴板内容）。

### 校验和

发布页提供 `combined-sha256sums.txt`，逐行列出除自身外的其余发布资产，行内只写文件名；下载全部资产后可直接校验：

```bash
sha256sum -c combined-sha256sums.txt
```

构建作业另输出 `sha256sums-windows.txt` 与 `sha256sums-linux.txt`，按平台列出各自产物。

构建未签名，Windows SmartScreen 会提示未知发布者。

### 从源码构建

工具链版本固定在根 `rust-toolchain.toml`，rustup 会按该文件选择并安装 1.100.1：

```bash
git clone https://github.com/SeverusZh/BluetoothTransfer.git
cd BlueToothTransfer
cargo --version        # rustup 按 rust-toolchain.toml 安装并使用 1.100.1
```

本机若已有仓库内工具链目录 `.toolchain/`（不纳入版本控制，由使用者自行准备），先加载环境可省去重复下载：

```bash
. ./.toolchain/env.sh
```

构建 CLI 与接收薄壳：

```bash
cargo build --release -p bt-cli --no-default-features
# 产物：target/release/bt 与 target/release/btrecv
```

构建图形界面与完整版 `bt`：

```bash
cargo build --release -p bt-gui
cargo build --release -p bt-cli
# 产物：target/release/bt-gui 与 target/release/bt
```

Linux 构建 GUI 需要 `libxkbcommon`、`libx11`、`libxi`、`libgl1-mesa`、`libegl-mesa`、`libwayland`、`libudev`、`pkg-config` 等开发包。`cargo xtask msrv` 校验 workspace 声明的 MSRV 不低于依赖要求。

## 快速开始

### 图形界面

1. 运行 `bt-gui`，或完整版 `bt` 不带子命令，在设备页点击扫描并设置扫描时长。
2. 在设备列表选中目标设备，未配对的先配对；已配对设备可直接发送。
3. 在发送页拖入文件、选择文件夹或输入文本加入队列，查看进度与结果；需要合并发送时在「打包为 zip 发送」右侧填写压缩包名或留空使用带时间戳的默认名，把整个列表打成一个 zip；接收方向在接收页开启监听。

无显示环境可运行 `bt-gui --selftest`，以退出码 0 结束表示界面依赖、页面状态与后端装配可用。

### 共享剪贴板

1. 在两台电脑上运行图形助手，通过「设备」页扫描并配对。
2. 分别打开「共享剪贴板」，选择对方主机，勾选「启用共享剪贴板」，点击「保存并应用」。不需要开启普通接收。
3. 等待双方连接，在任一端复制纯文本或普通文件。接收完成后，在另一端的编辑器或文件管理器中粘贴。连续复制时以最近一次观察到的内容为准。

共享默认关闭。连接前和离线期间的内容不会补发，接收写回不会触发反向发送。共享开启期间，新复制的敏感文本也可能同步，请只选择可信主机，不用时取消勾选并保存。

| 内容 | 默认上限 | 可设置范围 | 计算方式 |
| --- | --- | --- | --- |
| 纯文本 | 1 MiB | 1–16 MiB | UTF-8 字节数 |
| 普通文件 | 20 MiB | 1–1024 MiB | 每次复制最多 256 个文件，合计原始大小 |

超过任一端上限时弹窗提示并拒绝整次传输，接收端保留原剪贴板。调整上限后需重新复制。目录、符号链接和直接复制的图片像素不参与共享，图片文件可按普通文件复制。进度和简要日志只在此页显示，普通队列、记录和普通日志中不出现共享任务；共享专页另有独立诊断日志，位于数据目录的 `clipboard-logs/`，约 1 MiB 轮转三代，只含固定阶段、原因、耗时、角色与数值码，可在专页查看并导出，异常大文件读取有界、按完整 UTF-8 行截断并在轮转文件边界补换行。

请求配对时会弹出六位匹配口令确认框，只有明确允许才接受；Linux 标准配对与 Windows 应用内数字比较共用该确认流程。旧配对未满足认证加密时不会降级，会提示在系统蓝牙设置中核对配对码并重新配对。会话中会持续重新查询系统配对状态，查询失败按未知限时重试，明确取消配对会立即锁存并中止共享；配对请求与目标设备绑定，错设备请求与并发请求会被拒绝；被动请求超时或取消会自动关闭弹窗，过期应答会被清理，旧配对操作的迟到结果不会清除新提示；Linux Agent 先按唯一请求令牌登记取消表再执行；每次主动配对在发起 BlueZ `Pair` 前开启带代际且绑定目标设备的预登记窗口，仅窗口已 arm 且无活动请求时到达的提前取消才以一次性锁存记录并只作用于当前配对，请求登记仅在设备与该窗口目标匹配时 disarm 并消费该锁存，无关设备登记不消费也不清空目标窗口；存在活动请求时 `Agent1.Cancel` 仅取消活动请求，且仅在活动请求包含当前 arm 窗口目标设备时清除目标未消费锁存（取消无关目标设备的活动请求不清目标锁存），配对结束/失败/panic/超时退出时按代际 disarm 并清零未消费锁存，无 arm 窗口的空槽迟到 Cancel 直接忽略而不污染下一台设备。BlueZ Agent 回调不携带主动/被动来源字段，同设备并发只能由单操作令牌与单 pending 槽位串行拒绝冲突；BlueZ 应答与取消同时就绪时取消优先且提交前复核取消令牌；后端在同一生命周期锁下原子处理应答、超时与关闭，不返回未交付的假成功且 `PairPromptClosed` 恰好一次；主动配对成功或失败都先回收对应残留提示再发布 `PairResult`，若后端线程创建本身失败（OS `thread::spawn` 失败）则先回收残留提示后直接返回错误、不发出 `PairResult`；WinRT 配对、取消配对、设备/地址查询、SDP、服务启动、连接及流写/刷新均使用带绝对截止时间与可选取消信号的限时等待状态机，超时或取消调用 `Cancel()` 并清理回调令牌、套接字或监听器，不再有无限等待或 `.join()` 后台线程；RFCOMM 流读（含普通 OPP 250ms 轮询与共享剪贴板流读）采用单飞 `pending_read`/`pending_load`（`PendingRead`/`PendingLoad`）复用同一在途 64 KiB `LoadAsync`（避免重叠调用 `LoadAsync`），读超时返回 `TimedOut` 并保留在途读取供下次读取继续等待，仅在流关闭、`Drop`、显式取消时调用 `Cancel()` 并做至多 500ms 有界清理（致命 WinRT 错误路径同样调用 `Cancel()` 并清除在途状态但不额外等待），剪贴板写/刷新超时或取消同样在 `Cancel()` 后做 500ms 有界清理，已取消流在进入阻塞/有界等待时统一返回 `ConnectionAborted`（绝不返回 `Interrupted`），避免 `wire.rs` 的 `write_all` 无限重试阻塞新代；`windows/clipboard.rs` 空缓冲 `flush` 可能在取消检查前直接返回 `Ok(())`，`windows.rs` 写入/刷新先调用 WinRT `WriteBytes`/`StoreAsync`，底层直接报错时可能返回 `ErrorKind::Other`，两处均非 `Interrupted` 同样不触发 `write_all` 重试；配对失败在事件源统一为固定脱敏文案，GUI 弹窗在关闭、结果、NotFound 与拒绝路径清空 PIN 输入且不展示后端原始错误。CLI 与 REPL 共用唯一 `bt-input` 输入读取线程，按块增量读取并逐字节组行，仅完整行带单调序号；提示打印前以 `PromptInputLease` 记录起点边界：提示激活前已读入的预输入命令原位保留给 REPL，提示激活后消费的完整行永久丢弃并覆写清零，租约退出时登记 retired 区间清理未消费行。唯一读取者按 `read()` 返回时刻判定字节归属：若返回时刻不晚于最近提示租约关闭时刻或早于当前提示打开时刻，整块读取清零丢弃且不分配序号；对提示激活前已有未闭合半行及提示期间在途半行打污点，迟到/污点块无换行时清零暂存字节但保持污点，跨 64 字节分块的后续块在遇到 `\n` 或 EOF 前持续清零丢弃同一逻辑行尾段（尾段不进入 REPL 也不误作下一提示确认），遇到 `\n` 才闭合污点行并允许后续新命令；关闭后到达的换行/EOF 不分配序号并原地清零丢弃，提示内无换行半行遇 EOF 清零丢弃且不提交（租约侧收到 `Closed`），半行 PIN 不会跨关闭进入 REPL 解析；Unix/Linux 交互 TTY 在 PIN 提示期间通过 `termios` 关闭 `ECHO`，取消/超时/异常退出且未读到完整提示行时先 `tcflush(TCIFLUSH)` 清空输入缓冲再恢复原始 termios 与回显；Windows 交互控制台通过 `GetConsoleMode`/`SetConsoleMode` 关闭 `ENABLE_ECHO_INPUT`，取消/超时/异常退出且未读到完整提示行时先 `FlushConsoleInputBuffer` 清空未读控制台输入缓冲再恢复原模式，遇到完整提示行仅恢复模式；Unix 非 TTY 管道与 Windows 非控制台输入跳过终端/控制台模式切换与缓冲清空；REPL 内 `--help`/`-h`/`--version`/`-V` 不再当解析错误，人类模式正常打印，`--json`/`--events` 输出 `repl.help`/`repl.version` 结构化对象；REPL 无效命令与参数解析错误使用固定脱敏文案、不回显输入 token；配对等待可被取消/超时立即打断，消费输入前及发送应答前都会优先检查截止时间与已到达的关闭/结果事件，立即回复（含 `--pin`）与交互回复提交前都执行同一最终核查；绝不批准已关闭或超时提示，`--pin` 到期或提示已关闭时不会调用 `answer_pin`，Reject 分支的 NotFound/Canceled 统一先排空事件再按取消或超时处理；人类模式“已提交 PIN，长度 N 位”仅在应答成功后输出；非 REPL 仅在真正需要交互输入时按需启动 stdin 读取，任何 PIN 输入校验失败（如空、超长）会先拒绝挂起请求再返回固定脱敏错误。

接收文件先存入本机独立缓存，粘贴时使用这些副本；Linux 共享剪贴板仅支持 X11/XWayland，直接通过 x11rb 操作 X11 选区（Linux bt-platform 不依赖 arboard 或 wl-clipboard-rs；GUI 普通控件的 arboard 仅由 eframe/egui-winit 引入），忽略 `WAYLAND_DISPLAY`，无 X11 `DISPLAY` 或 `DISPLAY` 语法非法时读写、准备与快照探测清晰返回不支持且不提供变更序号；启动共享只做轻量平台能力检查（纯语法校验 `DISPLAY` 并归一化 `unix:0`/`unix:0.0` 等标准格式与绝对路径可选 `.screen`、零 stat/metadata、不读取剪贴板内容、不建立选区连接），真实内容基线在后台固定观察线程经有界超时执行，启动配置校验先于能力检查；前台 `capability()` 拦截发生在创建会话线程与事件队列之前，失败时直接向调用方返回错误，不创建 `Sharing`、不启动线程、不触碰旧代，也不发出任何 `ShareEvent`。会话线程运行期上线前（建连前或基线阶段）遇到 `Unsupported` 才立即失败、零 `Connected`/`ConnectionIssue`/`Disconnected` 并只发送一条“平台不支持：”错误，不重试不重连；上线后（已发 `Connected` 之后）发送端读取、接收端写回准备/执行、写回后刷新读取或 `current()` 遇到 `Unsupported` 允许既有 `Connected`，立即终止当前流、只发一条平台错误并停止重连；接收写回遇到不支持时只尽力写失败完成帧且不发通用写入失败错误，写后刷新与 `current()` 原样透传原始 `Unsupported`，由统一终止路径保证只发单条错误。写回在剪贴板锁外完成慢授权与路径/载荷准备；X11 准备阶段校验 64 MiB 上限与连接 `maximum_request_bytes`，预建非阻塞有界连接/自有窗口/原子/预编码 URI/gnome 字节载荷与待提交线程，并在最终核对前读取 `NEW_VALUE` 且拒绝零时间戳（`CURRENT_TIME`）后取得的服务器时间戳；X11 建连为真非阻塞有界路径（非阻塞 socket 与 poll，IP 字面量零 DNS，主机名单飞解析线程，认证读取经单飞有界槽位 `MAX_AUTH_READ_THREADS = 1` 共享绝对 deadline、挂起占用时不再派生新线程只在剩余预算等待或超时、槽位 RAII 释放，显式 `XAUTHORITY` 失败报错，建连/认证/握手共享绝对 deadline），`BoundedStream` 每次读写受操作级绝对截止约束且 poll 返回可读后复核 deadline，`read` 在截止后返回 `WouldBlock` 避免 x11rb 读取循环丢失已解析事件，事件等待逐事件复核、服务排空批次与批次间均受绝对截止约束且批次到期后先排空 x11rb 已缓冲事件才回到 fd 等待，连接、握手、准备、取时、读取、提交与清理等待均有界，服务挂起按超时失败返回；X11 读取与 TARGETS 支持 INCR 接收（属性等待只认 `NEW_VALUE`、忽略自身 `DELETE`，首块必须 `INCR/32` 并以 4 字节标记作为宣布数据长度下界同时校验 64 MiB 上限，后续块与直接属性按目标期望校验：`TARGETS` 要求 `ATOM`/`format=32` 且 4 字节对齐，纯文本要求目标类型或 `UTF8_STRING`/`STRING`/`TEXT`/`COMPOUND_TEXT` 加 `format=8`，URI/GNOME/PNG 要求目标类型加 `format=8`，零长度结束并限制 64 MiB，结束块累计长度严格小于宣布下界返回 `InvalidArgument` 并已清理属性，错误路径尽力删除属性），写入支持 INCR 发送（单次 `ChangeProperty` 线上长度为 24 字节头加 4 字节对齐载荷，基础长度超过 `u16::MAX * 4 = 262140` 字节时再计 4 字节 BIG-REQUESTS 头，仅线上总长不超过 `maximum_request_bytes` 才直写，否则先写 `INCR/32` 标记，最大直写载荷按头部、对齐与额外 4 字节求值并据此与 64 KiB 取较小值分块，仅响应请求方 `DELETE` 推进并忽略自身 `NEW_VALUE`，零长度 `format=8` 结束，最多 16 个并发传输并按窗口引用计数清理事件掩码），协议错误回复 `NONE`；Linux 文件列表严格解析本地 `file://`（authority 仅空或 `localhost`、绝对路径、拒绝远程/相对/NUL/非 file scheme，Unix 保留非 UTF-8 字节）与 GNOME 首行 `copy`/`cut`，XFixes 观察者校验版本与注册结果并在出错后重建，观察者序号由进程全局单调递增计数器分配并跳过 0，初始打开与每次 CLIPBOARD 事件都取新序号、断连重建永不归 1，仅统计 CLIPBOARD 事件；锁内提交接入会话撤权/停机取消检查并在夺权点前再次校验，使用拒绝零时间戳（`CURRENT_TIME`）后取得的服务器时间戳条件夺权，同锁线性化取消与夺权，外部新复制抢先时服务端拒绝过期时间戳并按未生效失败处理，进入提交后取消不再销毁窗口而继续服务选区，核对失败直接清理且绝不夺权，取消发生在发出夺权请求前时在 1 秒清理等待内等待工作线程销毁自有窗口后按未生效返回，仅在已发出夺权请求或无法证明未发出的竞态/超时失败时标记可能已提交并保留批次，失败或取消结果发送前先提交销毁自有窗口请求并 flush，清理只销毁自有窗口不误清其他所有者；锁内先做本机变更核对再做快路径授权；读取先查 X11 TARGETS，文件 target 读取失败或为空直接报错绝不降级读文本，存在纯文本 target 时只读取纯文本 target（不选 HTML），仅 HTML 等富文本视为其他格式而不当纯文本外发，混合格式读取失败按错误处理；读取失败不建立可信基线也不破坏旧基线或发送旧内容，`Uninitialized` 首次恢复只建立基线不补发离线旧内容，空剪贴板可正常建立基线、接收远端与首次本地复制；写前拒绝会清理未发布批次，写入已提交但复核失败时保留批次且不把相同内容反向回传，不同新复制仍正常同步。有界剪贴板观察 actor 池（命令通道容量 1，超时、繁忙或通道断裂即标记 faulted 拒绝后续入队，生产超时 reset/next/apply 30 秒、current 10 秒；故障 actor 摘除后交独立回收线程在有界 grace 内等待并记录固定诊断，分离线程按数据目录计入上限 2 的预算；池只在 `PoolState` 跨线程传递 `suppressed: Option<Content>`（`maybe_applied` 后的保守回声抑制），不跨线程传递旧序号或内容快照；`Clipboard::revision()` 仅在同一观察线程内有效，新 actor 从 `WatchMode::Uninitialized` 启动。`Watch` 仅保留 `WatchMode::{Uninitialized, Ordered { rev }, Unordered { baseline: Snapshot }}` 三态、1 秒 `echo` 与 `suppressed`：`Uninitialized` 表示刚启动或刚经历 actor 故障替换/观察者失联，`Ordered { rev }` 空闲轮询仅比较序号零快照/内容读取，`Unordered { baseline }` 按严格快照比对基线。`Reset`/`Watch::baseline` 先 `capability()` 再查 `revision()`：`Some(rev)` 直接建 `Ordered { rev }`（冷启动零内容读取，绝不外发离线内容），`None` 才读严格 `snapshot()?` 建 `Unordered { baseline }` 并原样透传 `Unsupported`。`Next` 先 `capability()`：`Uninitialized` 干净重建基线返回 `Ok(None)`；`Ordered { rev }` 序号未变零快照返回 `Ok(None)`，遇 `None` 立即置 `Uninitialized` 返回 `Ok(None)`，序号变化经最多 3 次有界稳定采样（先查 `before` 序号，遇 `None` 立即判失联且绝不调用 `snapshot()`；再读严格快照并复查 `after` 序号，遇 `None` 或 3 次均漂移同样立即置 `Uninitialized` 返回 `Ok(None)`）后对齐新序号并走 echo/suppressed 检查恰好上报一次可共享内容（`Empty`/`Other` 不上报）；`Unordered { baseline }` 见 `Some(_)` 经 `sample_stable_ordered` 最多 3 次有界稳定采样（遇 `None` 或漂移保持 `Unordered { baseline }` 返回 `Ok(None)`）比对已知 `baseline`：一致则重锚 `Ordered { rev }` 返回 `Ok(None)` 不误发离线或重复内容；若残留 `suppressed` 与该稳定快照同值则立即消费清除、不同值则保留（基线 `X` 稳定时保留 `suppressed = Some(A)` 继续抑制迟到 `A`），不一致走 echo/suppressed 检查恰好上报一次可共享内容（`Empty`/`Other` 不上报），见 `None` 严格快照比对基线（`Other` 永不判等）并上报新可共享内容。`Apply` 先 `validate_write()`/`capability()?`/授权/`prepare_write(...)` 保持 `Unsupported` 最高优先级绝不被 `Busy` 掩盖，`Uninitialized` 同步重建基线后 fail-closed 返回 `Busy("剪贴板已更新")` 零写入且下一次操作立即恢复，`Ordered` 锁外与锁内均核对序号（失联时先置 `Uninitialized` 并同步 `baseline()` 重建，`Unsupported` 优先原样透传、其他基线错误保留 `Uninitialized`，首次仅拒写一次返回 `Busy`、第二次 `Apply` 在有效基线下恢复成功（该“一次 Busy”仅在基线稳定且模式不再变化时成立；若观察者失联后经历 `None -> None -> Some` 等模式切换，即使内容相同仍可能连续返回两次 `Busy`），无序号 `Other` 除外仍严格拒写；其他序号保持 `Ordered` 并零写入），`Unordered { baseline }` 见 `Some(_)` 经 `sample_stable_ordered` 稳定采样（`Unsupported` 优先透传）比对已知 `baseline`：一致才重锚 `Ordered { rev }`（同样仅当残留 `suppressed` 与稳定快照同值时消费清除，不同值保留）并 fail-closed 拒写当次，不一致或失联/漂移保持 `Unordered { baseline }` 并拒写当次且不吞写后瞬间新复制 B（随后 `Next` 检出并 Offer B 恰好一次），见 `None` 严格快照核对拒绝 `Other`，单次 `Apply` 使用原子 `PENDING -> COMMITTED`/`CANCELED` 门控；健康 actor 写回返回 `maybe_applied` 时不清空既有基线：保留写前 `Ordered { rev }` 或保留写前原 `Unordered { baseline }`（绝不把未确认生效的 `written_snapshot` 当成已确认基线，仍严格保留 `baseline = X`），同步记录 `echo` 与 `suppressed = Some(written)`，下轮 `Next` 对写前旧基线 `X` 未变零外发、对实际已生效 `A` 命中 `suppressed` 零回声并消费匹配抑制、对不同本地新复制 B 正常 Offer 恰好一次（仅 actor 超时故障替换后的新 actor 从 `Uninitialized` 启动并继承 `suppressed`）；写回成功后清 `suppressed` 并记录 1 秒 `echo`，写后 `revision() == None` 立即作废旧序号并置 `Unordered { baseline: written_snapshot }`（即使超过 1 秒回声窗口后以递增序号重连也绝不回传远端内容，本地新复制由无序号快照比对检出且抢先 `Apply` 零写入不覆写），写后 `Some(new_rev)` 回读一致置 `Ordered { rev: new_rev }`；回读返回非 `Unsupported` 临时错误时记 `suppressed = Some(written)`，写前为 `Ordered { old_rev }` 且 `old_rev != new_rev` 保留旧序号让下轮 `Next` 复查（仍为 `written` 时即使超过 1 秒回声窗口也由 `suppressed` 抑制并推进到 `new_rev`，实为本地新复制 B 则正常 Offer B 恰好一次且抢先 `Apply` 不覆写 B），写前为 `Unordered` 或 `old_rev == new_rev` 时置 `Unordered { baseline: written_snapshot }`；回读为不同本机新复制时按旧序号是否变化保留旧 `Ordered` 或置 `Unordered { baseline: written_snapshot }` 供下轮检出，回读 `Unsupported` 置 `Uninitialized`、记 `suppressed = Some(written)` 并返回带 `maybe_applied` 的 `Unsupported`；actor 线程故障替换或观察者短暂失联（`revision()` 返回 `None`）后不尝试跨故障自动补发间隙未观测复制，状态机直接退回 `Uninitialized`，当次远端 `Apply` 先校验 `capability()`/`prepare_write()` 后 fail-closed 返回 `Busy("剪贴板已更新")` 零写入并同步重建干净基线，下一次 `Next` 亦干净重建基线返回 `Ok(None)`，随后立刻恢复正常双向同步；达到上限时 fail-closed 返回超时且不派生新线程，旧线程退出归还后下一次操作自动恢复；单次 `Apply` 在平台写锁内、写入前原子标记提交，超时或断开时提交前撤销成功返回普通超时且不标 `maybe_applied`、已越过提交点才保留 `maybe_applied`）以有界预算限制卡死的平台调用遗留线程累积，并在旧线程退出后自动恢复；再次收到文件后，助手经固定观察线程有界读取当前剪贴板，按绝对规范化路径保护在用批次，当前为文本或空时清理超过 24 小时的旧批次，读取失败保守跳过；调用线程与 `bt-clipboard` 工作线程不再直接访问平台剪贴板；删除前检查原始条目类型与缓存根范围，过期 `clip-*` 符号链接只移除链接自身、不会跟随删除缓存外目录。本轮新增确定性回归单测：`maybe_applied_unordered_x_unchanged_is_never_offered`（写前无序号 X 写入 A 返回 `maybe_applied` 后实际仍为 X，无序号与重锚 `Next` 均返回 `Ok(None)` 零外发 X 并保留不匹配 `suppressed(A)` 抑制迟到 A）、`maybe_applied_unordered_applied_a_is_suppressed_without_echo`（实际已生效 A 时无序号与重锚 `Next` 均返回 `Ok(None)` 零回声并消费匹配 `suppressed`）、`maybe_applied_unordered_local_b_is_offered_exactly_once`（本地新复制 B 下一轮 `Next` 返回 `Ok(Some(B))` 恰好一次且再调用返回 `Ok(None)`）、`unordered_reanchor_consumes_matching_suppressed_and_recopy_a_is_offered_once`（写后 `Some` 回读临时失败置 `suppressed = Some(A)` 后稳定重锚同值 A 消费匹配 `suppressed`，超过 1 秒回声窗口且序号递增内容再次为 A 时 `Next` 返回 `Ok(Some(A))` 恰好一次，`Apply` 分支同值稳定重锚同样消费匹配 `suppressed`）。需要长期保留的文件请及时粘贴到自己的目录。

两端几乎同时复制时，接收端若检测到本地尚未同步的新复制，会保留本地内容，在下一轮发送。双方不使用系统时钟比较先后。具备系统变更序号（`revision().is_some()`）的平台（Windows 与同线程 Linux X11；X11 观察序号进程全局单调递增、断连重建永不归 1，但 `revision()` 仅相对同一观察线程的基线比较、不跨线程比较）在空闲观察线程轮询时仅比较序号，序号未变不读取正文或快照，序号变化后才读取内容/严格快照；无序号平台每轮读取严格快照比对基线。远端 `Apply` 写回前核对按 `snapshot_needed = revision.is_none()` 分支：有序号平台核对当前序号（变化即冲突零写入），无序号平台读取严格快照并拒绝 `Other`（永不判等）；故障替换后的新 actor 从 `Uninitialized` 干净重建基线，不跨故障补发间隙复制，首次 `Apply` 先校验 `capability()`/`prepare_write()`（保持 `Unsupported` 优先）后 fail-closed 返回 `Busy("剪贴板已更新")` 零写入并同步重建基线，下一次操作立即恢复（该“一次 Busy”仅在基线稳定且模式不再变化时成立；若观察者失联后经历 `None -> None -> Some` 等模式切换，即使内容相同仍可能连续返回两次 `Busy`），图片/富文本等非共享格式映射为 `Other` 且不作为文本外发。写回后短时间内的一次同内容通知可能被识别为系统回传，在没有剪贴板变更序号的桌面上也无法区分连续的相同复制。

### 命令行

```bash
bt devices scan --seconds 8 --json
bt devices pair AA:BB:CC:DD:EE:FF --json
bt send file AA:BB:CC:DD:EE:FF ./report.pdf --json
bt recv --dir ~/Downloads/BluetoothReceive --no-ask --events
bt records list --direction send --limit 5 --json
```

- `bt --help` 列出全部命令与参数，`bt --version` 输出版本；`bt repl` 内 `--help`/`-h`/`--version`/`-V` 也正常打印帮助或版本，`--json`/`--events` 模式下分别输出 `repl.help` 与 `repl.version` 结构化对象。
- `bt recv` 或 `btrecv` 不带参数即开始监听，Ctrl+C 停止并以 0 退出。
- 完整契约见 `docs/CLI.md`。

## 图形界面能力

| 页面 | 能力 |
| --- | --- |
| 设备 | 扫描与取消、设备列表、配对与配对口令回填、助手通道三态探测、收藏、别名、打开系统蓝牙设置 |
| 发送 | 单文件、多文件、文本、文件夹、剪贴板与拖放发起；单文件 zip 选项、待发送列表整体打包为 zip、自定义压缩包名与带时间戳默认名；通道 auto/assistant/opp；总进度与速率 |
| 队列 | 逐任务暂停、继续、取消、重试、移除，清空已完成任务，状态与错误展示 |
| 接收 | 启停监听、落盘目录、接收前询问与待决询问、进度与完成列表、结果区分完成/已拒绝/已取消/失败、清空本会话列表、SHA-256 校验结果 |
| 共享剪贴板 | 双方互选一台已配对主机，设置文本和整批文件的上限，查看本次会话的进度与日志 |
| 记录 | 按方向、通道、状态、设备与关键字筛选，复制、单条删除、清空、CSV 与 JSONL 导出 |
| 日志 | 最近事件、底部状态栏：10 个固定名称指示灯与悬停状态说明 + 常驻状态与最近消息 + 消息关闭按钮 + 版本、日志落盘位置、清屏并复位自动滚动 |
| 设置 | 14 项普通配置（含完成通知、关闭窗口到托盘）、开机自启、OPP 认证密码、迁移入口、自检入口 |

桌面集成：

- 托盘与通知：最小化到托盘、传输完成与失败通知、托盘菜单快捷入口。
- 单实例与外部收件箱：重复启动唤起已有实例；系统「发送到」与文件管理器把路径投递给运行中的实例。
- Windows 集成：安装器可选写入 5 个资源管理器静态 Verb（文件、文件夹、文件夹背景、驱动器、`.txt`）与 SendTo 快捷方式；Windows 11 需在「显示更多选项」中查看。
- Linux 集成：安装 `.desktop` 文件与图标；用户级右键菜单与开机自启由设置页写入 `~/.local/share` 与 `~/.config/autostart`。
- 窗口状态记忆与可选开机自启。
- 行为设置：传输完成通知与关闭窗口最小化到托盘保存后立即生效；系统托盘不可用时关闭窗口直接退出。
- 清空操作只影响界面：接收完成列表不清除已保存文件与记录库，内存日志清屏不截断已落盘日志，队列清空仅移除已结束任务且操作前二次确认。

## 命令行

两个二进制：`bt` 提供完整命令集，`btrecv` 是只做接收的薄壳。数据写 stdout，诊断写 stderr。

### 命令矩阵

| 命令 | 用途 |
| --- | --- |
| `bt devices list/scan/pair/alias/favorite/detect` | 设备缓存、扫描、配对、别名、收藏、助手通道三态探测 |
| `bt send file/files/text/folder` | 顺序发送并等待终态，`--mode auto\|assistant\|opp`、`--zip`、`--name` |
| `bt recv`、`btrecv` | 接收服务，`--dir`、`--ask`/`--no-ask`、`--once` |
| `bt records list/delete/clear/stats` | 记录查询、单条删除、清空、统计 |
| `bt export csv\|jsonl` | 流式导出记录 |
| `bt config list/get/set` | 读写 14 项配置与 OPP 认证密码 |
| `bt resume list/run/cancel` | 按 BTJ1 journal 查询、恢复与取消待续传发送 |
| `bt migrate` | 迁移旧 .NET 数据，`--from`、`--dry-run` |
| `bt selftest` | 无硬件自检 |
| `bt repl` | 同一后端会话执行多条命令 |
| `bt gui` | 打开图形界面，cli-only 构建返回错误 |

### 输出模式

- `--json`：stdout 恰好一个 JSON 对象，不混入日志与进度；字段一律 snake_case，时间为 UTC RFC 3339。
- `--events`：stdout 为 NDJSON，每行一个事件，最后一行固定为 `type=result`，失败时为 `type=error`；事件类型包括 `job_progress`、`job_state_changed`、`receive_progress`、`receive_ask`、`receive_done`、`pair_prompt` 等。
- 参数解析失败时，带 `--json`/`--events` 同样输出结构化错误对象，退出码 2。

### 退出码

| 码 | 含义 |
| --- | --- |
| 0 | 成功，含 `selftest` 全部通过与接收被 Ctrl+C 停止 |
| 1 | 操作失败，含传输失败、自检未通过、续传条目全部跳过 |
| 2 | 用法错误，含未知命令、缺参数、地址非法、清空记录缺少 `--yes` |
| 3 | 已有实例或任务占用 |
| 4 | 权限或锁失败 |
| 5 | 目标未找到 |

`devices detect` 使用独立三态映射：`present=0`、`absent=1`、`unknown=5`。

### 密码处理

OPP 认证密码是第 15 项设置，不属于 14 项普通配置：

```bash
printf '%s' "$PASSWORD" | bt config set auth-password
```

- 值从 stdin 或 TTY 读取，TTY 下不回显；传入位置参数会被拒绝并返回 2。
- 密码不出现在 argv、日志、错误信息与 JSON 输出中；`bt config get auth-password` 永远返回用法错误。
- 空输入表示清除密码。

### 旧命令别名

以下旧命令名保留且不出现在帮助里：

| 旧名 | 等价命令 |
| --- | --- |
| `opp-scan` | `devices scan` |
| `opp-pair` | `devices pair` |
| `opp-send-file` | `send file` |
| `opp-send-files` | `send files` |
| `opp-send-text` | `send text` |
| `opp-send-folder` | `send folder` |
| `detect` | `devices detect` |
| `stats` | `records stats` |

`devices`、`records`、`config` 不带子命令时分别等价于 `devices list`、`records list`、`config list`。

## Agent Skill

`skills/bluetooth-transfer/SKILL.md` 是面向 Agent 的可执行指引，含命令矩阵、JSON 契约、退出码、错误恢复与安全边界；辅助脚本在 `skills/bluetooth-transfer/scripts/`。

加载方式：文件带 `name` 与 `description` 前置元数据，支持 Agent Skill 目录的运行时把 `skills/bluetooth-transfer/` 收入技能目录即可按需加载；不支持该机制的运行时直接读取该文件作为操作指引。

无蓝牙硬件的验证路径：

```bash
export BT_BACKEND=mock
export BT_HOME=$(mktemp -d)
bt devices list --json
```

- `BT_BACKEND=mock` 使用内存后端，不写磁盘、不访问蓝牙；固定设备为 `AA:BB:CC:00:00:01` Mock Phone（已配对、助手通道可用）与 `AA:BB:CC:00:00:02` Mock Tablet。
- `BT_HOME` 隔离便携根：配置在 `$BT_HOME/.config/BluetoothTransfer/`，数据在 `$BT_HOME/.local/share/BluetoothTransfer/`，默认接收目录为 `$BT_HOME/Downloads/BluetoothReceive`。
- 模拟后端不跨进程持久化，需要串联状态时用 `bt repl --json`。

## 轻量化指标

结果文件与协议指标由单元测试固化；体积指标取 v2.0.1 发布资产与 Windows CI 打包日志。包内二进制体积是解包后的可执行文件，分发包体积是发布页下载的原始文件。

| 指标 | 上限 | 实测 |
| --- | --- | --- |
| 接收最终文件额外字节 | 0 | 0 |
| 半成品 sidecar | 64 字节 | 53 字节 |
| journal 单条目 | 256 字节 | 182 字节典型，253 字节最坏 |
| 配置全默认时 | 不落盘 | 不创建文件；单个非默认项 13 字节 |
| 导出 JSONL 单行 | 250 字节 | 205 字节 |
| 导出 CSV 单行 | 200 字节 | 表头 74 字节，数据 94 字节 |
| OPP 协议开销 | 0.03% 以内 | 0.00923% |
| 助手协议开销 | 0.01% 以内 | 0.00725% |

包内二进制：

| 指标 | 上限 | v2.0.1 实测 |
| --- | --- | --- |
| cli-only `bt.exe` | 8 MB（CI 断言） | 2,322,432 字节 |
| cli-only `btrecv.exe` | 8 MB（CI 未单独断言） | 2,098,176 字节 |
| GUI `bt-gui.exe` | 20 MB（CI 断言） | 7,521,792 字节 |

分发包：

| 产物 | 上限 | v2.0.1 实测 |
| --- | --- | --- |
| Windows cli-only 包 | 无独立断言 | 2,471,238 字节 |
| Windows GUI 绿色包 | 无独立断言 | 3,434,227 字节 |
| NSIS 安装器 | 15 MB（CI 断言） | 3,449,137 字节 |
| deb 包 | 20 MB（CI 断言） | 5,553,444 字节 |
| AppImage | 25 MB（建议值，未在 CI 断言） | 8,559,096 字节 |

体积实测方法与验证边界见 `docs/RELEASE.md`，协议与导出指标由单元测试固化。

## 构建与测试

质量门禁与 CI 使用同一组命令，工具链由 `rust-toolchain.toml` 固定为 1.100.1：

```bash
. ./.toolchain/env.sh          # 使用仓库内工具链目录时
cargo xtask msrv               # workspace MSRV 与依赖要求一致性
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --workspace --release
cargo build -p bt-cli --no-default-features
cargo run -p bt-gui -- --selftest
cargo test -p bt-cli           # CLI 端到端用例，使用临时 BT_HOME 与 BT_BACKEND=mock
```

CI 在 `.github/workflows/ci.yml` 中按触发事件运行：`版本校验` 读取工作区版本并校验标签一致性；`质量门禁 (ubuntu-latest)` 与 `质量门禁 (windows-latest)` 依次执行 MSRV 元数据检查、格式化、静态检查、测试、发布构建、纯 CLI 构建与 GUI 自检；`MSRV 构建` 用 1.95.0 执行 `cargo check --workspace --all-targets` 校验声明的 MSRV；`Windows 打包` 与 `Linux 打包` 生成安装器、GUI 包、cli-only 包、`.deb` 与 AppImage，并断言体积与校验和。门禁与打包全部通过后，`main` 上的运行由 `发布 Release` 作业自动创建标签与 Release；PR 运行只验证不发布。

测试数量：v2.0.1 的 CI 中，`cargo test --workspace` 在 Linux runner 上 303 项通过、0 失败，1 项因缺少桌面会话 D-Bus 被忽略；在 Windows runner 上 292 项通过、0 失败。9 个 doc-test 目标均无用例。`cargo test -p bt-cli` 在 Linux runner 上合计 61 项，其中 `crates/bt-cli/tests/` 下的端到端用例 47 项（Windows runner 为 58 项与 44 项），使用临时 `BT_HOME` 与 `BT_BACKEND=mock`，不依赖蓝牙硬件。

## 平台与限制

- 支持 Windows x64 与 Linux x64；Linux 依赖 BlueZ 提供的 D-Bus 服务与 RFCOMM 套接字。
- OPP 为明文传输，不要在不可信链路发送敏感数据。
- iOS 不支持蓝牙文件接收；向 iPhone 发送文件需要对方运行本应用接收端或改用其他方式。
- 私有助手通道要求收发两端都运行本应用；普通 OPP 只要求接收端支持蓝牙文件接收。
- OPP 单包上限 65023 字节；助手通道单帧上限 1 MiB，默认分片 256 KiB。
- 接收端单实例：同一时刻只有一个接收会话占用 RFCOMM 通道。
- 接收文件名会被清洗为单段名称，拒绝 `..` 穿越；重名自动追加 ` (n)`。
- 单文件 zip 与文件夹打包走 ZIP32，源文件超过 4 GiB 时命令级拒绝；文件夹条目名会清洗 Windows 非法字符、控制字符、保留设备名、尾随点与尾随空格，并按大小写不敏感去重。散文件、多文件与文本条目沿用单文件名清洗，`CON.txt` 这类带扩展名的保留名与尾随点尚未修正，属后续单独修复项。
- 配对 PIN 由 CLI 的 `--pin` 或 GUI 对话框回填到传输层，只用于本次配对，不进入日志、记录与 JSON；确认与数字比较类请求必须交互明确同意，CLI 非交互环境不会自动接受。

## 验证范围与未验证边界

已在两台均安装 2.0.6 的 Windows 主机间使用 GUI、默认自动通道完成双向发送、接收与实际使用，覆盖真实蓝牙适配器、Windows WinRT 运行时、GUI 实际窗口交互以及安装后的文件收发链路；Windows 安装器已完成实际安装。标准 OPP 向 Windows 系统蓝牙接收端的发送也已完成实机验证。

以下路径仍未验证：

1. Windows 安装器的静默安装、升级、卸载、右键菜单与 SendTo 快捷方式。
2. AppImage 产物在真实桌面会话的窗口、托盘与桌面集成；已生成并运行 `--selftest`。
3. deb 包的实际安装与卸载。
4. 带真实旧 .NET 数据的迁移；空目录与缺失目录已验证。
5. 4 GiB 以上大文件的真实传输与磁盘满场景；4 GiB 边界拒绝已验证。
6. 退出码 3 的真实后端触发路径。
7. Ctrl+C 打断真实长传输与真实断线重连；续传语义用脚本化传输与 CLI 端到端用例验证。
8. Android 等第三方 OPP 接收端的互操作；本次仅验证 Windows 系统蓝牙接收端。
9. 2.0.7 新增的接收、队列与日志三处清空的真实窗口交互；完成通知与关闭到托盘两个开关的实际生效，包括通知弹出与抑制、关闭到托盘与直接退出；Windows 多选右键菜单的可见性与逐项调用在 400ms 内的合并。
10. 2.1.0 的 Windows 托盘图标在真实桌面的显示、最小化与关闭到托盘、资源管理器重启后的图标恢复，以及托盘失效时的窗口自动恢复；本机只验证 Windows 目标类型检查与图标资源结构。
11. 2.1.1 在 Windows/macOS 真实桌面以及真实蓝牙传输中的状态栏与自定义压缩包名交互；本机仅在 Xvfb 与 Mock 后端下实际操作验证输入、打包入队、默认时间戳命名和底栏固定名称。
12. 2.2.0 的共享剪贴板仍需两台真机验证蓝牙互连、系统剪贴板和托盘交互，尤其是 Windows 与 Linux 互通及 X11/XWayland 桌面选区桥接（Linux 当前要求 X11/XWayland，纯 Wayland 无 XWayland 返回不支持）。
13. 2.2.1-alpha.1 的 Windows 共享剪贴板连接识别、系统配对复核与握手前错误诊断仍需两台真机复测，真机蓝牙互通尚未确认。
14. 本轮 Linux X11/XWayland 双向 INCR（含 `TARGETS` ATOM/32 与 BIG-REQUESTS 边界）、事件积压排空与 XFixes 故障恢复（含进程全局单调递增观察序号跨重连不归 1）、非阻塞建连与有界认证槽位/逐事件 deadline、严格 `file://`/GNOME 解析、有界 `ClipboardActor` 故障替换从 `Uninitialized` 干净重建基线且不跨故障补发间隙复制（含模拟 X11 线程局部序号重置）、写后 `revision() == None` 转 `Unordered { baseline: written_snapshot }` 作废旧序号并防超 1 秒回声、有序号 3 次有界稳定采样与模式切换重锚防重复 Offer、未确认 maybe_applied 保留写前原无序号基线（`maybe_applied_unordered_x_unchanged_is_never_offered`、`maybe_applied_unordered_applied_a_is_suppressed_without_echo`、`maybe_applied_unordered_local_b_is_offered_exactly_once`）与稳定重锚消费匹配 suppressed 后超 1 秒再复制同值 A 恰报一次（`unordered_reanchor_consumes_matching_suppressed_and_recopy_a_is_offered_once`）、Windows 流取消终态（进入等待返回 `ConnectionAborted`，空缓冲 `flush` 可返回 `Ok(())` 与底层 `Other` 均非 `Interrupted`）与单次 `Apply` 提交前撤销、跨 64 字节污点分块与提示 EOF 丢弃、固定线程缓存清理与过期符号链接移除、纯 Wayland 无 `DISPLAY`，以及 Linux 交互 TTY 与 Windows 控制台的回显/半行 PIN 取消/`tcflush` 与 `FlushConsoleInputBuffer` 恢复、双向配对撤权与多设备取消（含另一设备活动请求取消不清目标早取消锁存）、Windows WinRT 停用/重启、配对/取消配对并发/超时取消回调与普通 OPP 并行、Windows 剪贴板写回与缓存日志，仅由单元测试、假连接、伪终端与 `x86_64-pc-windows-msvc` 交叉编译检查（仅覆盖 `bt-transport`/`bt-platform`/`bt-engine` lib 与 `bt-transport`/`bt-platform` `--tests`，不覆盖完整 `bt-cli` 与 `bt-app`）覆盖，未在真实 X11/XWayland 桌面、真实 TTY 或 Windows 真机验证。

开发阶段的验收记录与上述边界的细节见 `docs/ACCEPTANCE.md`，发布侧边界见 `docs/RELEASE.md`。

## 数据与迁移

数据目录：

```text
配置根/BluetoothTransfer/config.toml      仅写非默认值
配置根/BluetoothTransfer/clipboard.toml   共享开关、蓝牙地址和两项大小限制
数据根/BluetoothTransfer/clipboard/       收到的剪贴板文件缓存
数据根/BluetoothTransfer/clipboard-logs/  独立共享诊断日志（约 1 MiB 轮转三代）
数据根/BluetoothTransfer/records.db       SQLite 记录库
数据根/BluetoothTransfer/logs/            日志
数据根/BluetoothTransfer/journal/         BTJ1 断点续传索引 send-journal.bin
数据根/BluetoothTransfer/auth.token       OPP 认证密码，权限 0600
数据根/BluetoothTransfer/pending/         打包与续传临时产物
下载目录/BluetoothReceive/                 默认接收目录
```

配置根与数据根按平台拆分：Linux 使用 `$XDG_CONFIG_HOME` 与 `$XDG_DATA_HOME`，未设置时用 `$HOME/.config` 与 `$HOME/.local/share`；Windows 使用 `%APPDATA%` 与 `%LOCALAPPDATA%`。设置 `BT_HOME` 时切换为便携布局。

从旧 .NET 版本升级：

```bash
bt migrate --dry-run --json
bt migrate --from "%APPDATA%/BluetoothTransfer" --json
```

迁移覆盖旧配置、历史记录与发送 journal，重复执行幂等；省略 `--from` 时按平台配置目录推断。图形界面在设置页提供同一入口。

卸载保留策略：Windows 安装器卸载时询问是否同时删除用户数据，选择否即保留；Linux 下应用写入 `~/.local/share` 与 `~/.config/autostart` 的用户级右键菜单与开机自启项不由包管理器删除，可在设置页移除。

## 仓库结构

单一 Rust workspace，依赖方向单向：

```text
bt-core ← bt-api ← bt-store / bt-transport ← bt-engine ← bt-app ← bt-gui / bt-cli
                                                        ↑
                                                   bt-platform
```

| 路径 | 内容 |
| --- | --- |
| `crates/bt-core` | 传输层无关模型：设备标识、通道、配置、记录、错误、路径与哈希 |
| `crates/bt-api` | 冻结契约：`Backend` trait、事件模型与 DTO，GUI 与 CLI 唯一依赖的接口 |
| `crates/bt-store` | SQLite 记录库、TOML 配置、流式导出与旧格式迁移 |
| `crates/bt-transport` | 蓝牙抽象：Linux 走 BlueZ D-Bus 加 RFCOMM，Windows 走 WinRT RFCOMM 与配对代理 |
| `crates/bt-engine` | 助手协议状态机、OBEX 推送、顺序队列、journal、断点续传、打包与接收服务 |
| `crates/bt-app` | 装配根，`build_backend` 拼装 `Arc<dyn Backend>` |
| `crates/bt-platform` | 单实例、外部收件箱、Shell 集成、通知、剪贴板、对话框、自启与窗口状态 |
| `crates/bt-gui` | eframe/egui 界面、平台集成与无窗口自检入口 |
| `crates/bt-cli` | `bt` 完整命令集与 `btrecv` 接收薄壳 |
| `xtask` | `cargo xtask msrv` 等仓库任务 |
| `packaging/` | NSIS 安装器脚本、deb 与 AppImage 构建脚本、图标生成 |
| `skills/` | 面向 Agent 的 CLI 指引与脚本 |
| `docs/` | 架构、协议、CLI、验收、发布与评审记录 |
| `legacy/dotnet/` | 重构前的 Windows .NET 8 实现，只读参考，不参与 workspace 构建、测试与发布 |

协议字节级细节见 `docs/PROTOCOL.md`，架构与依赖约束见 `docs/ARCHITECTURE.md`。

## 许可证

MIT，见 `LICENSE`。
