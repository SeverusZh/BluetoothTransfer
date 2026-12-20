# 蓝牙传输架构

## 目标与范围

把现有 Windows 专用 .NET WPF 应用改写为跨平台 Rust 应用，实现现有全部功能并补齐原应用缺失的能力。功能域如下：

- 设备发现、配对、收藏、别名
- OPP 发送：单文件、多文件、文本、文件夹、单文件 zip 与待发送列表整体 zip
- 私有助手通道发送与断点续传
- 剪贴板与拖放发起
- 双端图形助手互选后共享新复制的文本和文件
- 顺序队列与逐任务控制
- 接收服务与接收询问
- 记录、统计、筛选、删除、复制、导出
- 日志落盘
- 设置
- 托盘与通知
- 单实例与外部收件箱
- Windows 资源管理器集成
- Linux 桌面集成
- CLI
- 迁移工具
- 自检

当前交付为 2.2.1-alpha.1 预发布版本：GUI、CLI、引擎、存储与平台集成均已接线，真实蓝牙与 Windows 路径的验证边界见下文。

## crate 依赖图与职责边界

    bt-core            纯逻辑模型，无操作系统依赖
      ↑
    bt-api             冻结契约，GUI 与 CLI 只依赖它
      ↑        ↑
    bt-store  bt-transport
      ↑        ↑
      bt-engine        协议状态机、队列、续传、journal、打包、探测
          ↑
        bt-app         装配根，唯一把其余 crate 拼成后端的位置
        ↑     ↑
    bt-gui   bt-cli
    bt-platform        平台集成，被 bt-gui 与 bt-cli 按需调用

依赖方向单向，禁止回指与循环。硬性约束：

- bt-core 不依赖任何其他工作区 crate，也不做文件系统与网络调用。
- bt-api 只依赖 bt-core 与 crossbeam-channel，不得依赖 bt-engine 或 bt-store。
- bt-gui 不得直接依赖 bt-engine，只能通过 bt-api 契约与 bt-app 装配根取后端。
- bt-store 与 bt-transport 互不依赖，由 bt-engine 组合。
- bt-app 是唯一的装配点，CLI 与 GUI 通过它获得 Arc 化的后端。

## bt-api 契约摘要

线程与调用模型：

- 后端一律 Send 加 Sync，装配后以 Arc 共享。
- 慢操作只排队并立即返回，进度与结果经事件回传，不得阻塞调用线程。慢操作包括扫描、配对、探测、入队、启停接收、导出、迁移与自检。
- 快查询同步返回缓存：配置、设备快照、任务快照、接收会话。
- 记录类读写同步返回结果：records、stats、delete_record、clear_records、copy_plan、export。
- 事件经 fn subscribe 返回独立通道；GUI 每帧轮询，CLI 阻塞带超时。

核心类型：

- 标识：JobId、AskId、PinRequestId 为进程内单调递增的 u64；TransferId 为整文件 SHA-256 的 32 字节值。
- 状态：JobState、RecordStatus、AssistantState、Channel、Direction、TransferMode、ProtectionLevel。
- 数据：Device、JobSnapshot、SendItem、Record、Stats、DayStat、CopyPlan、ExportSummary、SelftestReport、MigrateReport、ConfigPatch。

事件集合：

Log、ScanStarted、ScanFinished、DeviceList、DeviceUpdated、PairPrompt、PairPromptClosed、PairResult、AssistantStateChanged、JobAdded、JobProgress、JobStateChanged、QueueIdle、ReceiveListeningChanged、ReceiveProgress、ReceiveAsk、ReceiveDone、ConfigChanged、RecordsChanged。

错误模型：统一 BtError，带 BtErrorKind 分类，便于上层按类分支而不解析文本。

密码边界：配置共 15 项设置语义，Config 承载其中 14 项；第 15 项 OPP 认证密码不进入 Config 与配置文件，只经 set_auth_password 落到系统私密存储或权限 0600 的独立文件。

配对应答：confirm 类请求走 answer_prompt，PIN 类请求走 answer_pin；传输层的 PromptHandler 返回 Accept、Reject 或携带 PIN 的应答，PIN 只用于本次配对，不进入日志、记录与 JSON。Linux BlueZ Agent 收到请求时先创建唯一请求取消令牌并登记到取消表，再交给工作线程与 PromptHandler；阻塞 PromptHandler 不占用 zbus 执行线程。每次主动配对在发起 BlueZ `Pair` 前开启带代际且绑定目标设备的预登记窗口（arm），`register_request(device)` 仅当请求设备与该窗口目标匹配时才在同一临界区 disarm 并消费该窗口的一次性早取消锁存（命中早取消则取消令牌且不登记 active）；无关设备登记不消费也不清空目标设备的窗口与早取消锁存，照常进入 active；`Agent::Cancel` 只在存在已 arm 窗口且无已登记活动请求时锁存早取消，没有已 arm 窗口时到达的空槽迟到 Cancel 直接忽略；存在活动请求时取消全部活动请求，且仅当被取消的活动请求包含当前 arm 窗口的目标设备时才清除该目标未消费的早取消锁存，取消无关目标设备的活动请求保留已 arm 窗口与目标早取消锁存；`ActivePairGuard` 在配对正常结束、失败、panic 或超时退出时按代际 disarm 并清零未消费锁存，不污染下一次配对。等待应答时取消严格优先：进入等待前检查取消状态，应答与取消双就绪时走取消分支，拿到应答提交前再次核查取消令牌，一旦取消绝不返回 Accept/Pin。后端在同一生命周期锁下完成 pending 登记、PairPrompt 发布、取消/超时清理与 PairPromptClosed 发布，并按请求令牌锁存早于 pending 登记的取消（锁存记录按时间与数量上限清理），早取消直接返回且不发布 PairPrompt、不遗留 120s 孤儿提示，保证不会出现 Closed 先于 Prompt；`answer_prompt`/`answer_pin` 在持锁期间发送应答，超时路径取走 pending 时若应答已送达则从通道回收，保证返回 `Ok(())` 必已交付、未交付则报错且 Closed 恰好一次。主动配对带回单调 PairOperationId 且串行执行，主动操作期间到达的错目标、旧操作或被动请求直接拒绝；主动配对成功或失败都在发布 `PairResult` 前先清理 `active_pair` 与该 operation 的残留 pending（发布 `PairPromptClosed` 并发送 Canceled）；若后端线程创建本身失败（OS `thread::spawn` 失败），先清理 `active_pair` 与该 operation 的残留 pending，再直接向调用方返回错误而不发出 `PairResult`，后续配对不被孤儿提示阻塞；`Event::PairResult.error` 在事件源统一替换为固定脱敏文案，CLI 与 GUI 都不透传后端原始错误；Windows `PairingRequested` 为每个请求分配活动令牌并在拒绝、解析失败、接受失败或 `PairAsync` 异常/取消/结束时清理令牌并触发取消回调，拒绝路径不调用 `Accept`；WinRT 配对（60 秒）、取消配对（15 秒）、设备查询（5 秒）、SDP（5 秒）、本地地址查询（5 秒）、服务启动（5 秒）、RFCOMM 连接（默认 30 秒或调用预算）与 RFCOMM/剪贴板流写刷新（默认 30 秒或设置超时，剪贴板刷新默认 5 秒）均使用带绝对截止时间与可选取消信号的限时等待状态机，超时或取消时调用 WinRT `Cancel()` 并清理持有的回调令牌、套接字或监听器，不再有无限等待或 `.join()` 后台线程；RFCOMM 流读（包括普通 OPP 250ms 轮询与共享剪贴板流读）采用单飞 `pending_read`（`PendingRead`/`PendingLoad` 单飞复用 `pending_load`，持有至多一个 64 KiB `LoadAsync`，避免在同一 `DataReader` 上重叠调用 `LoadAsync`），读超时返回 `TimedOut` 并保留在途读取供下一次读取以新预算继续等待，不取消不丢弃，读出的全部字节暂存后按调用方缓冲长度交付；仅在流关闭、`Drop`、显式取消（`canceled` 标志或 `interrupt_handle`）时调用 `Cancel()` 并执行至多 500ms 有界清理（`cancel_and_drain`/`drain_future_bounded`），致命 WinRT 错误路径同样调用 `Cancel()` 并清除在途状态（不额外等待），剪贴板写入/刷新超时或取消同样在 `Cancel()` 后做 500ms 有界清理，关闭与 `Drop` 清空暂存并依次关闭 reader/writer/socket。BlueZ Agent 回调本身不携带主动/被动来源字段，同设备同一瞬间并发主动与被动只能按目标推断，并由单操作令牌与单 pending 槽位串行拒绝冲突请求，这是 BlueZ 协议的固有边界，不能视为协议层已提供主动来源字段。GUI 绑定主动目标与操作 ID，错设备/旧操作/被动请求不覆盖主动弹窗，`PairPromptClosed`/`PairResult`/`NotFound`/拒绝路径都清空 `pin_input`，通知与日志使用按错误类别映射的安全文案；CLI 与 REPL 共用唯一终端输入读取者和行通道，唯一 `bt-input` 线程按块增量读取并逐字节组装当前行，仅完整行分配单调递增序号，提示打印前用 `PromptInputLease` 捕获 `floor = next_seq`，只消费 `seq >= floor` 的行，`floor` 之前的预输入命令原位保留给 REPL；已消费的提示行永久丢弃并覆写清零，租约析构将 `[floor, next_seq)` 登记为 retired 区间并清理其中已读入未消费的行；唯一读取者对在途半行打污点（提示打开前已有未闭合半行或提示激活期间开始的半行在提示关闭时标污点）；迟到/污点块无换行时清零暂存字节但保持污点，后续块在同一逻辑行遇到 `\n` 或 EOF 前持续清零丢弃（跨 64 字节分块同样保持污点，尾段不会进入 REPL 或误作下一提示确认），遇到 `\n` 才闭合污点行并重置污点，之后同块新字节按正常逻辑行处理；污点半行遇换行或 EOF 不分配序号、原地清零丢弃，不会进入 REPL 解析，公开 `push_back`/`unread` 回退队列已移除；Unix/Linux 交互 TTY 在 PIN 提示期间通过 termios RAII 关闭 `ECHO`，取消/超时/异常退出且未正常读到完整提示行时先 `tcflush(TCIFLUSH)` 清空输入缓冲再恢复原始 termios 与回显，读到完整提示行时仅恢复回显；Windows 交互控制台在 PIN 提示期间通过 `GetConsoleMode`/`SetConsoleMode` 关闭 `ENABLE_ECHO_INPUT`，取消/超时/异常退出且未读到完整提示行时先 `FlushConsoleInputBuffer` 清空未读控制台输入缓冲再恢复原模式，读到完整提示行时仅恢复模式；Unix 非 TTY（管道/重定向）与 Windows 非控制台输入（`stdin` 非终端）跳过终端/控制台模式切换与缓冲清空，不改变控制台状态，沿用管道/重定向默认缓冲边界；输入线程在 `reader.read()` 返回后立即记录返回时刻，取得 assembly 锁后若该时刻不晚于最近提示租约关闭时刻或早于当前提示打开时刻，整块读取判定为迟到提示窗口字节并清零丢弃（栈上读缓冲同样覆零），块尾无换行时保持污点以吞掉后续同逻辑行分块，不分配序号不进入 REPL；提示内（或污点/活动提示上下文）无换行半行遇 EOF 时原地清零丢弃，不调用成行、不发送 `RawLine`，租约侧收到 `Closed`，绝不把不完整半行作为 PIN/确认提交或回流 REPL；REPL 内 `--help`/`-h`/`--version`/`-V` 被识别为帮助/版本次而非解析错误，人类模式正常打印帮助或版本，`--json`/`--events` 模式输出 `repl.help`/`repl.version` 结构化对象；REPL 无效命令与参数解析错误使用固定脱敏文案，不回显输入 token；配对等待期间并行核对 operation 与 request_id、等待事件/取消/超时并非阻塞轮询同一输入流，不被 stdin 阻塞，配对结束、取消或超时后控制权无缝回到 REPL；Accept/Pin/Reject 的 `NotFound`/`Canceled` 统一先排空配对事件再映射为取消或超时，Reject 不再把 `NotFound` 误报为已拒绝；`answer_pin` 返回 `Ok(())` 后才在人类模式输出“已提交 PIN，长度 N 位”，任何 PIN 输入校验失败（如空、超长或解析拒绝）先对当前请求调用 answer_prompt(false) 再返回固定脱敏错误。非 REPL 仅在真正需要交互输入时按需启动 stdin 读取线程。

配置项与默认值：

| 字段 | 默认 | 约束 |
| --- | --- | --- |
| opp_chunk_size | 65023 | 4096 至 65023 |
| opp_connect_timeout_s | 30 | 1 至 3600 |
| opp_send_idle_timeout_s | 300 | 1 至 86400 |
| opp_retry_count | 3 | 0 至 10 |
| opp_retry_delay_s | 3 | 0 至 300 |
| opp_protection | auto | auto、plain、encrypt |
| opp_name_bom | false | 布尔 |
| assistant_chunk_size | 262144 | 4096 至 1048557 |
| push_text_file_name | bt-note.txt | 清洗后的单段文件名 |
| receive_dir | 平台下载目录下的 BluetoothReceive | 非空 |
| receive_ask | true | 布尔 |
| mode | auto | auto、assistant、opp |
| notify_enabled | true | 布尔 |
| close_to_tray | true | 布尔 |

开机自启由 bt-platform 以 OS 级方式实现：Windows 写入当前用户注册表启动项，Linux 写入用户级 desktop 文件。该开关不属于 Config，也不进入配置文件；GUI 直接查询 OS 状态判定当前是否启用。

opp_chunk_size 的默认值取协议单包上限 65023；设计说明曾给出超过上限的默认值，两者不能同时成立，故以「取上限」实现，避免默认值被静默钳制。

助手通道分片上限由单帧 1 MiB 扣除 7 字节帧头与 12 字节 DATA 字段得到，即 1048557。

MockBackend 提供内存实现：可预置设备、事件脚本与配对交互类型，可查询调用记录，供 GUI 与 CLI 在无硬件条件下开发与测试。PIN 应答在 MockBackend 中只记录长度，不保存明文。

## 共享剪贴板

普通接收服务占用一个监听槽，普通任务会落盘历史和续传信息。剪贴板使用独立的 RFCOMM 服务实例，Linux 使用单独的 BlueZ 配置文件对象，不重复注册配对代理。共享开关不依赖普通接收开关，发起端不走 OPP 或助手文件队列。

- `bt-core::ClipboardSettings` 由 `bt-store` 写入配置目录的 `clipboard.toml`。配置缺失时关闭共享，地址与普通发送目标独立。旧配置、数据库与 CLI 契约不变。
- `bt-api::clipboard` 定义剪贴板读写接口、内容和专用事件；契约版本 5 下新增带默认实现的 `Clipboard::capability()`（默认 `Ok(())`）与共享常量 `PLATFORM_UNSUPPORTED_PREFIX`，不新增公开结构字段或 `ShareEvent` 变体。`bt-app::clipboard` 只在图形助手启用共享时启动后台会话。切换或停用共享会撤销旧会话、唤醒并中断阻塞流，调用线程不阻塞；后台按数据路径代际串行化，旧代完成中断、注销与退出后才启动最新一代，等待期间被更新的代次折叠跳过。共享事件使用有界非阻塞队列（容量 64），发送路径从不等待界面消费：仅合并相邻且同方向同类型的进度系列（跨轮与不同方向进度保留边界）以及等待/连接问题等非终态事件；队满时先淘汰最旧非终态事件，若全为关键/终态事件则淘汰最旧事件并保留最新关键/终态槽位，确保内存严格有界，协议线程在界面停止消费时仍能继续发送 Empty、失败 Complete 并推进下一轮，正常或慢消费下最新终态事件可送达。已创建会话线程后的所有退出路径（正常退出、线程内运行失败、主动停机、被新代折叠跳过的等待代）都通过 RAII 关闭事件队列，任何旧接收端立即感知结束而非永久等待；新代诊断日志只在取得代际租约后打开。`start_with_factory` 按配置校验、enabled/peer 校验、`clipboard.capability()` 次序执行，启动阶段不调用 `snapshot()`/`read()`；前台 `capability()` 拦截发生在创建会话线程与事件队列之前，失败时直接向调用方返回错误，不创建 `Sharing`、不调用 transport 工厂、不打开诊断日志、不触碰旧代，也不发出任何 `ShareEvent`；先成功创建新线程并等待代际编号，再 `gate.register()` 取消旧代并派发编号，线程创建失败不提前撤销旧代。真实基线在后台固定 `bt-clipboard-copy` 观察线程执行，`Watch::baseline` 先在 `PUBLICATION` 锁外调用 `capability()` 再在锁内查询序号/读取严格快照。会话线程运行期上线前（建连前或基线阶段）遇到 `Unsupported` 时立即失败并透传，发出恰一条“平台不支持：”错误，`active=false`，零 `Connected`/`ConnectionIssue`/`Disconnected`，不重试不重连（前台 `capability()` 拦截在创建会话线程与事件队列前返回错误，不发出任何 `ShareEvent`）；上线后（已发 `Connected` 后）发送端读取、接收端写回准备/执行、写回后刷新读取或 `current()` 遇到 `Unsupported` 时允许既有 `Connected`，立即结束当前流、发出恰一条平台 `Error` 并 `active=false`，不补发 `Disconnected`/`ConnectionIssue`、不进入下一轮也不重连；写回遇到 `Unsupported` 时 `apply_failed` 尽力写 `Complete(failed, apply)` 后向会话返回 `Err(Unsupported)`，写后刷新读取与 `current()` 原样透传原始 `Unsupported` 不被 `from_read` 降级吞没，不发出通用“剪贴板写入失败”错误，统一终止辅助函数保证只发单条平台 `Error`。传输层 `Unsupported`/`NotImplemented` 与剪贴板终态区分：`prepare_issue` 保留 BlueZ 服务/适配器/系统蓝牙支持等安全提示并以 `ConnectionIssue` 重试，不回显地址或路径。GUI 的 warmup 或启动共享遇到 `Unsupported` 时保留明确错误状态并阻止启动，非 Unsupported warmup 错误显式展示；共享事件中的平台不支持错误转为非连接 Error 状态并清空连接/进度，关闭后不自动重启。`ClipboardActor` 由会话观察线程池管理，命令通道容量 1，请求超时、通道满或通道断裂即置 faulted 并拒绝后续入队；生产超时 reset/next/apply 30 秒、current 10 秒（测试缩短为 500 毫秒），reset 超时映射 PreOnline 基线失败。faulted actor 在操作返回错误后立即从活跃槽摘除并异步分离：关闭命令通道，把退出等待交给独立 `bt-clipboard-reap` 线程在有界 grace（生产 250 毫秒、测试 60 毫秒）内等待，未结束则记录固定 `service/actor/shutdown_timeout` 诊断；分离线程计入按数据目录共享的 `ActorBudget`，上限 `MAX_DETACHED_ACTORS = 2`，线程退出或 panic 展开时自动归还计数。池只在 `PoolState` 跨线程传递 `suppressed: Option<Content>`（`maybe_applied` 后的保守回声抑制），不跨线程传递旧序号或内容快照；`Watch` 仅保留正交三态 `WatchMode::{Uninitialized, Ordered { rev }, Unordered { baseline: Snapshot }}`、1 秒 `echo` 与 `suppressed`：`Uninitialized` 表示刚启动或刚经历 actor 故障替换/观察者断连失效，`Ordered { rev }` 空闲轮询仅比较 `rev` 零快照/内容读取，`Unordered { baseline }` 按严格快照比对基线。`Reset`/`Watch::baseline` 先 `capability()` 再查 `revision()`：`Some(rev)` 直接置 `Ordered { rev }`（冷启动零内容读取，绝不外发离线内容），`None` 才读严格 `snapshot()?` 置 `Unordered { baseline }` 并原样透传 `Unsupported`。`Next` 先 `capability()`：`Uninitialized` 干净重建基线返回 `Ok(None)`；`Ordered { rev }` 序号未变零快照返回 `Ok(None)`，遇 `None` 立即置 `Uninitialized` 返回 `Ok(None)`，遇 `Some(r) != rev` 经最多 3 次有界稳定采样（先查 `before` 序号，遇 `None` 立即判失联且绝不调用 `snapshot()`；再读严格快照并复查 `after` 序号，遇 `None` 或 3 次均漂移同样立即置 `Uninitialized` 返回 `Ok(None)`）后对齐新序号并走 echo/suppressed 检查恰好上报一次可共享内容（`Empty`/`Other` 不上报）；`Unordered { baseline }` 见 `Some(_)` 经 `sample_stable_ordered` 最多 3 次有界稳定采样（遇 `None` 或漂移保持 `Unordered { baseline }` 返回 `Ok(None)`）比对已知 `baseline`：一致则重锚 `Ordered { rev }` 返回 `Ok(None)`；若残留 `suppressed` 与该稳定快照同值则立即消费清除、不同值则保留（基线 `X` 稳定时保留 `suppressed = Some(A)` 继续抑制迟到 `A`），不一致走 echo/suppressed 检查恰好上报一次可共享内容（`Empty`/`Other` 不上报），见 `None` 读取严格快照并在匹配基线（`Other` 永不判等）时返回 `Ok(None)`、否则更新基线并走 echo/suppressed 检查上报可共享内容。`Apply` 先 `validate_write()`、`capability()?`、授权与 `prepare_write(...)`（保持 `Unsupported` 最高优先级，绝不被 `Busy` 掩盖），再按模式核对：`Uninitialized` 先同步 `baseline()` 建立干净基线后 fail-closed 返回 `Busy("剪贴板已更新")` 零写入（下一次操作立即恢复，不陷入永久 Busy）；`Ordered { rev }` 见 `None` 先置 `Uninitialized` 并同步 `baseline()` 重建（`Unsupported` 原样优先透传，其他基线错误保留 `Uninitialized`）后返回 `Busy` 零写入（首次仅拒写一次，下一次 `Apply` 在有效基线下立即恢复；该“一次 Busy”仅在基线稳定且模式不再变化时成立，若观察者失联后经历 `None -> None -> Some` 等模式切换，即使内容相同仍可能连续返回两次 `Busy`；无序号 `Other` 除外仍严格拒写）、见 `Some(r) != rev` 保留 `Ordered { rev }` 返回 `Busy` 零写入、见 `Some(rev)` 进入单次 `Apply` 原子 `PENDING -> COMMITTED`/`CANCELED` 门控与 `commit_cancellable`，锁内复核序号相等（遇 `None` 同样先置 `Uninitialized` 并同步 `baseline()` 重建后返回 `Busy`，`Unsupported` 原样优先透传、其他基线错误保留 `Uninitialized`，遇其他序号保持 `Ordered { rev }` 返回 `Busy`）；`Unordered { baseline }` 见 `Some(_)` 经 `sample_stable_ordered` 稳定采样（`Unsupported` 优先原样透传）比对已知 `baseline`：一致才重锚 `Ordered { rev }`（同样仅当残留 `suppressed` 与稳定快照同值时消费清除，不同值保留）并 fail-closed 返回 `Busy` 零写入（下次有序号 `Apply` 正常通过），不一致或失联/漂移保持 `Unordered { baseline }` 并返回 `Busy` 零写入且不吞写后瞬间新复制 `B`（随后 `Next` 检出并 Offer `B` 恰好一次），见 `None` 进入原子门控并以严格快照比对基线（拒绝 `Other`）。健康 actor 写回返回 `maybe_applied` 时不清空既有基线：保留写前 `Ordered { rev }` 或保留写前原 `Unordered { baseline }`（绝不把未确认生效的 `written_snapshot` 当成已确认基线，仍严格保留 `baseline = X`），同步记录 `echo` 与 `suppressed = Some(written)`，下轮 `Next` 对写前旧基线 `X` 未变零外发、对实际已生效 `A` 命中 `suppressed` 零回声并消费匹配抑制、对不同本地新复制 `B` 正常 Offer 恰好一次（仅 actor 超时故障摘除后的新 actor 从 `Uninitialized` 启动并继承 `suppressed`）。写回成功后清 `suppressed` 并记录 1 秒 `echo`，随后读取 `revision()` 与 `read()`：回读 `Unsupported` 时置 `Uninitialized`、记 `suppressed = Some(written)` 并返回带 `maybe_applied` 的 `Unsupported`；`post_rev == Some(new_rev)` 且回读一致时置 `Ordered { rev: new_rev }`；回读返回非 `Unsupported` 临时错误时记 `suppressed = Some(written)`，写前为 `Ordered { old_rev }` 且 `old_rev != new_rev` 保留旧序号让下轮 `Next` 复查（仍为 `written` 时即使超过 1 秒回声窗口也由 `suppressed` 抑制并推进到 `new_rev`，实为本地新复制 `B` 则正常 Offer `B` 恰好一次且抢先 `Apply` 不覆写 `B`），写前为 `Unordered` 或 `old_rev == new_rev` 时置 `Unordered { baseline: written_snapshot }`；回读为不同本机新复制 `B` 时若原为 `Ordered { old_rev }` 且 `old_rev != new_rev` 保留旧序号让下轮 `Next` 检出 `B`，否则置 `Unordered { baseline: written_snapshot }`；`post_rev == None` 时旧序号立即作废并置 `Unordered { baseline: written_snapshot }`，即使超过 1 秒回声窗口后以递增序号重连也绝不回传远端内容，本地新复制 `B` 由无序号 `Next` 快照比对检出且抢先 `Apply` 零写入不覆写。actor 超时故障摘除后，新 actor 从 `Uninitialized` 启动（仅继承 `suppressed`），不跨故障推测或补发间隙未观测复制：下一次 `Next` 干净重建基线返回 `Ok(None)`，若 `Apply` 先到则首次在 `capability()`/`prepare_write()` 保持 `Unsupported` 优先后 fail-closed 返回 `Busy` 零写入并同步重建干净基线、第二次立即恢复正常同步；达到 detached 上限时 fail-closed 返回 `Timeout` 且不再派生线程，旧线程退出归还计数后下一次操作自动恢复。单次 `Apply` 使用独立提交状态 `PENDING -> COMMITTED`：平台写锁内、系统写入前在完成本机核对与快路径授权后以原子 `compare_exchange` 标记 `COMMITTED`；调用方超时或通道断开时原子执行 `PENDING -> CANCELED`，提交前撤销成功或已取消则确定未写入，返回普通 `Timeout` 且不标 `maybe_applied`，已 `COMMITTED` 则返回带 `maybe_applied` 的 `Timeout`；`Drop` 自身也仅在有界 grace（250 毫秒）内等待，未结束则分离并记录同一审计日志，Worker 退出后释放代际租约，避免旧代永久占住租约。`cache::prune` 不再在 `bt-clipboard` 工作线程读取剪贴板，而在文件接收完成后经固定观察线程的 `Current` 命令做一次有界读取：当前为 Files 时按规范化路径保护在用批次，为 Text/None 时允许清理超过 24 小时的过期批次，读取失败或超时保守跳过；过期 `clip-*` 符号链接进入候选并只 `remove_file` 链接自身，绝不跟随删除外部目录；真实子目录仅在原始父目录为缓存根、规范化路径严格位于缓存根内且不在保留集合时删除原始子目录路径。本轮新增确定性回归单测：`maybe_applied_unordered_x_unchanged_is_never_offered`（写前无序号基线与实际剪贴板均为 X、写入 A 返回 `maybe_applied` 后，无序号维持与稳定重锚 `Next` 均返回 `Ok(None)` 零外发 X 并保留不匹配的 `suppressed(A)` 抑制迟到 A）、`maybe_applied_unordered_applied_a_is_suppressed_without_echo`（实际已生效为 A 时两种 `Next` 均返回 `Ok(None)` 零回声并消费匹配 `suppressed`）、`maybe_applied_unordered_local_b_is_offered_exactly_once`（本地新复制 B 下一轮 `Next` 返回 `Ok(Some(B))` 恰好一次且再调用返回 `Ok(None)`）、`unordered_reanchor_consumes_matching_suppressed_and_recopy_a_is_offered_once`（写后 `Some` 回读临时失败置 `suppressed = Some(A)` 后稳定重锚同值 A 消费匹配 `suppressed`，超过 1 秒回声窗口且序号递增内容再次为 A 时 `Next` 返回 `Ok(Some(A))` 恰好一次，`Apply` 分支同值稳定重锚同样消费匹配 `suppressed`）。
- `bt-transport` 提供连接身份、本机地址、配对状态查询（返回 `Result<bool>` 三态）和独立服务。`bt-engine::clipboard` 负责分片、双方限额、文件清单和按批次暂存。线格式见 `PROTOCOL.md`。
- `bt-app::clipboard` 为每代会话启动单线程配对刷新（空闲约 5s、传输约 1s），查询失败视为未知并限时重试；`Paired` 缓存仅在确认时间不超过 2s 新鲜度上限时由 `current()` 作为新鲜快路径返回，超时自动退化为 `Unknown`，迫使需要强校验的操作限时重新查询或暂停，不无限沿用陈旧缓存；明确未配对在观测当下先中断活动流、再记录诊断日志并锁存撤权，后续查询不得覆盖。握手开始前、握手结束后、发送轮次开始前、完成 `plan_source` 后且发送 `Offer` 前、收到 `Allow`/`ManifestOk` 后以及写回准备前调用 `force_refresh` 等待新查询结果（单次等待上限 `PAIR_UNKNOWN_DEADLINE`，生产配置 3 秒），不读取旧缓存；数据块边界与接收循环使用 `boundary` 快检：仅在缓存仍为新鲜 `Paired` 时直接通过，缓存超过 2 秒未确认或为 `Unknown` 时在 `PAIR_UNKNOWN_DEADLINE` 内强制刷新，已锁存 `Unpaired` 立即中止，因此数据块边界不是逐块强制查询。握手各步共享 10 秒累计截止时间。剪贴板专用 Linux D-Bus 每次调用（System Bus 建连、适配器枚举、ObjectManager 查询、适配器 Address 属性读取、配对状态查询、Profile 注册/注销、入站连接配对查询及入站线程属性查询）各有 1.5 秒超时上限；`query_paired` 的 ObjectManager 枚举与 `Paired` 属性读取以及适配器地址属性读取与回退枚举等多阶段各自共享本阶段同一个 1.5 秒截止时间，后续阶段只分配剩余预算，任一步挂起都限时失败并在预算内释放代际租约；超时预算按调用/阶段计，不是整代或整个会话的总时限；普通 OTA/OPP 操作的 D-Bus 契约不变。固定剪贴板观察线程持 `Watch`：具备系统变更序号（`revision().is_some()`）的平台每轮 `next` 仅查询并比较序号，序号未变不读取正文或快照，变更后才读取内容并复核读取期间序号一致；无序号平台以严格快照作为可信基线（基线读取经有界 `ClipboardActor` 保护，`Watch::baseline` 在 `PUBLICATION` 锁外先调用 `capability()`）：初读失败不建立基线，首次成功恢复只建立基线不发送 Offer；已有可信基线时临时读取失败返回错误并原样保留基线、echo 与 suppressed 抑制状态，当轮不 Offer，恢复后与基线一致也不反向 Offer；写回时快照读取失败直接拒写；写回后的刷新读取遇 `Unsupported` 不再静默吞掉，保留 echo/suppressed 抑制并透传带 `maybe_applied` 的原始 `Unsupported`，文件接收完成后的 `Current` 清理读取保留原始 `Unsupported` 不被降级为不可用，二者均由统一终止路径发送单条平台 `Error` 并终止会话。写回先在锁外完成慢授权与全部慢准备（拒绝内嵌 NUL、文件规范化并 canonicalize 为绝对路径、Windows 负载与 HGLOBAL/所有者窗口预分配、Linux 仅在 X11/XWayland 下预编码完整 `text/uri-list` 与 `x-special/gnome-copied-files` 字节载荷并预建 X11 连接/自有窗口/原子/待提交线程，并在最终核对前通过零长度属性更改读取 `PropertyNotify{state=NEW_VALUE}` 的服务器时间戳（拒绝 0/CURRENT_TIME），同时校验载荷不超过 64 MiB 并读取连接 `maximum_request_bytes`；任一准备失败整体拒绝且不标记可能已提交）。Linux 当前只支持 X11/XWayland，无 X11 `DISPLAY` 或 `DISPLAY` 语法非法（未设置、为空或非法；纯 Wayland 且无 XWayland；忽略 `WAYLAND_DISPLAY`）时读写、准备与快照探测统一返回 `Unsupported` 并提示当前需要 X11/XWayland，`revision()` 返回 None，不会误判为空；轻量 `clipboard_capability()`/`capability()` 只做纯语法 `DISPLAY` 校验（共享纯函数 `parse_linux_display`：标准 `[protocol/]host:display[.screen]` 与 `unix:<display>[.<screen>]` 数字 display/screen 在 u16 范围内，`unix:0` 等标准本地格式归一化为 `protocol=Some("unix")`、空 host，绝对路径（含 launchd 冒号路径）可选 `.screen`；拒绝空值、NUL、控制/空白、越界与畸形 `unix:`），零文件系统 stat/metadata、零 X11 socket I/O、零内容读取（不再调用会 stat 路径的 `parse_display`，连接侧 `parse_x11_display` 复用同一纯语法解析器归一化 `ParsedDisplay`，真实 socket 路径探测只在建连时执行）。X11 剪贴板直接在 bt-platform 中通过 x11rb 实现，Linux 构建不编译或链接 arboard 与 wl-clipboard-rs；GUI 的 arboard 仅由 eframe/egui-winit 引入以保留普通控件剪贴板能力。X11 建连是真非阻塞有界路径：Unix/抽象 socket 使用非阻塞 socket、connect 与 poll/SO_ERROR（抽象名失败按剩余预算回退文件路径），TCP 对 IP 字面量零 DNS、真实主机名经单飞解析线程受超时约束，认证读取经全局单飞有界槽位（`MAX_AUTH_READ_THREADS = 1`）在受限线程中共享绝对 deadline：槽位被既有挂起读取占用时不再派生新线程，只在剩余预算内等待或返回 `Timeout`，超时 detach 的线程继续占用唯一槽位防止无限累积，槽位 RAII 在完成、出错或 panic 展开时释放并唤醒等待者；显式 `XAUTHORITY` 读取失败直接报错；建连、认证与握手共享同一绝对 `Instant` deadline。`BoundedStream` 每次读写前检查操作级绝对截止并在操作内与轮询步长取最小值，`poll`/`wait_readable_until` 在 poll 返回可读后复核 deadline 过期即 `Timeout`，`read` 在操作截止后返回 `WouldBlock` 而非硬错误（阻塞路径由 `poll` 统一返回超时，避免 x11rb 读取循环在截止边界丢弃已解析事件）；`wait_event_until` 全程套用操作绝对 deadline，`poll_event_until` 每次取事件前后复核 deadline，`Observer::current` 事件排空受同一绝对 deadline 约束且超时清空槽位，`SelectionServer::serve` 每处理一个事件后立即 `expire` 超时传输并清理事件掩码、排空批次受有界 deadline 约束并在批次间复核，批次到期让出时若尚未观测到 x11rb 事件队列为空则先继续下一轮排空已缓冲事件（不阻塞 fd 等待），直到观测队列为空才回到 fd 轮询，防止已入队的 `SelectionRequest`/`SelectionClear` 被无限搁置；窗口/原子准备 2 秒、核对前取时、TARGETS/选区读取、提交总预算 2 秒、取消清理等待 1 秒均有界，持续无关事件流不能绕过绝对截止，服务挂起按超时失败返回；连接超时归类 `Timeout`，其余连接/初始化失败归类 `Unsupported`。X11 INCR 接收只接受 `PropertyNotify{state=NEW_VALUE}` 并忽略自身删除属性的 `DELETE`，首块必须 `type=INCR`/`format=32` 并读取前 4 字节作为宣布数据长度下界（同时校验 64 MiB 上限），后续块按目标期望校验（`TARGETS` 要求 `type=ATOM`/`format=32` 且 4 字节对齐，纯文本要求 `format=8` 且类型为目标 atom 或 `UTF8_STRING`/`STRING`/`TEXT`/`COMPOUND_TEXT`，URI/GNOME/PNG 等要求 `format=8` 且类型严格为目标 atom），首块错误类型或格式拒绝，零长度块结束且同样满足期望，结束块到达时累计数据长度严格小于宣布下界返回 `InvalidArgument`（“X11 INCR 剪贴板数据不完整”），属性在每块读取后、校验前尽力删除，`checked_add` 累加并限制 64 MiB（单块 1 秒、循环每轮复核全程 5 秒）；直接属性按同一期望校验，直接 TARGETS 校验 `type=ATOM`/`format=32` 与 4 字节对齐并在取 atom 名前按 4096 上限拒绝超长列表；所有错误路径尽力删除属性。X11 INCR 发送在准备阶段读取 `maximum_request_bytes`，单次 `ChangeProperty` 线上请求长度为 24 字节头加 4 字节对齐载荷，基础长度超过 `u16::MAX * 4 = 262140` 字节时再计入 x11rb 插入的 4 字节 BIG-REQUESTS 扩展长度头；只有线上总长度不超过上限才直写，否则写 `type=INCR, format=32, data=[len]` 初始标记；最大直写载荷按头部、对齐与 BIG-REQUESTS 额外 4 字节共同约束求值，分块大小为该最大载荷与 64 KiB 的较小值，仅响应请求方 `DELETE` 按分块推进（忽略自身 `NEW_VALUE`），末块后写零长度 `format=8` 结束，状态机只存索引/偏移/截止时间而不复制载荷，最多 16 个并发传输、按窗口引用计数维护 `EventMask::PROPERTY_CHANGE`、`SelectionClear` 清理全部状态，单传输超时 10 秒；直接写入校验请求长度与结果，协议错误回复 `SelectionNotify{property=NONE}`。X11 文件列表解析严格按 RFC 8089 本地 `file://`（scheme 大小写不敏感，authority 仅空或 `localhost`，路径必须 `/` 开头，拒绝远程 host、相对路径、`%00`/NUL、非法编码与非 file scheme，Unix 保留非 UTF-8 路径字节，非 Unix 要求 UTF-8；编码后的 `?`/`#` 作为路径字节不拆分 query/fragment），`x-special/gnome-copied-files` 首行严格为 `copy` 或 `cut`，`text/uri-list` 末尾带 CRLF；XFixes 观察者打开时校验版本 >= 2.0 与 `xfixes_select_selection_input(...).check()`，查询错误清空 thread-local 槽位允许重建；观察者序号由进程全局单调递增原子计数器分配并跳过 0，初始打开与每次 CLIPBOARD `XFixesSelectionNotify` 都取新序号，断连重建永不归 1，仅统计 CLIPBOARD 选区事件。X11 提交阶段只发送带取消令牌与同步截止的短提交，使用准备阶段取得且早于最终本机核对、非零（非 `CURRENT_TIME`）的服务器时间戳调用 `SetSelectionOwner`（读取与夺权前均拒绝零时间戳 `time == 0`），在夺权点前再次校验取消令牌与快路径授权；提交线性化由同一把锁决定 `Prepared -> Sending` 与取消的胜负，进入 `Sending`/`Owned` 后取消不再销毁窗口而继续服务选区，超时触发时父线程保留 `Timeout` 类别；若核对后已有其他客户端以更新时间戳接管选区，X11 服务端会拒绝过期时间戳，`GetSelectionOwner` 核实所有者不是自有窗口时直接清理并按未生效失败（`Busy`，不标 `maybe_applied`）返回。提交期间会话撤权/停机取消检查传入取消令牌，已取消/撤权绝不夺权；最终核对失败直接丢弃预建资源；取消发生在发出 `SetSelectionOwner` 之前时在 1 秒清理等待内等待工作线程销毁自有窗口后返回未生效（`maybe_applied=false`），仅在已发出夺权请求或无法证明未发出的竞态/超时失败时标记 `maybe_applied` 保护批次并触发 echo/抑制；工作线程有限等待后未结束则登记到全局 detached 注册表供后续调用回收；失败、取消或关闭路径先提交销毁自有 X11 窗口请求并 flush，再向调用方发送结果，清理只销毁自有窗口，绝不以 `set_selection_owner(NONE)` 误清其他客户端已接管的新选区。写回等待真实写入回执后才发送完成；写前确定未发布的失败批次清理，写入已提交但复核失败或状态不确定时保留已可能公布的批次；复核失败时对相同内容记录抑制，避免下一轮反向回传，同时不同新复制仍正常发送。Windows 写入后单独复核且只对剪贴板被占用类失败重试写入，复核失败不重走写入并回报失败原因。批清理比较前统一规范化缓存根与剪贴板批次路径，即使 `BT_HOME` 为相对路径也不误删在用批次；`cache::prune` 经固定观察线程的 `Current` 命令有界读取当前剪贴板，当前为 Files 时保护规范化路径、为 Text/None 时允许清理超过 24 小时的过期批次、读取失败或超时保守跳过；删除前对缓存根下原始条目执行 `symlink_metadata()`，过期 `clip-*` 符号链接只 `remove_file` 链接自身绝不跟随，仅对确认原始父目录为缓存根、规范化路径严格位于缓存根内且不在保留集合中的真实子目录删除原始子目录路径。
- `bt-transport` Windows 入站身份优先使用套接字系统地址，严格整串地址只在明确 Bluetooth 类型下接受，经典复合 ID 校验本机段后兜底；应用内配对支持 `ConfirmPinMatch` 并只接受明确同意，剪贴板双向使用认证加密。Linux `DisplayYesNo` Agent 的 `request_confirmation` 传递 passkey，剪贴板不注册配对 Agent，拨号保持 `BT_SECURITY_HIGH`；Profile1 拒绝路径输出固定阶段与原因码诊断。Linux Agent 请求先按唯一请求令牌登记取消表，主动/被动来源在 BlueZ 协议中无字段可辨，同设备并发仅能靠单槽位与操作令牌串行约束。Windows 剪贴板流与 RFCOMM 流在停机、撤权或取消后进入阻塞/有界等待时统一返回 `std::io::ErrorKind::ConnectionAborted`（绝不返回 `Interrupted`），避免 `wire.rs` 的 `write_all` 在永久取消后自旋重试并阻塞新代；`windows/clipboard.rs` 空缓冲 `flush` 可能在取消检查前直接返回 `Ok(())`，`windows.rs` 写入/刷新先调用 WinRT `WriteBytes`/`StoreAsync`，底层直接报错时可能返回 `ErrorKind::Other`，两处均非 `Interrupted` 且不会触发 `write_all` 重试。
- `bt-platform` 复用常驻系统剪贴板，Windows 使用系统序号并复核写入；Linux 仅支持 X11/XWayland，直接在 bt-platform 中通过 x11rb 操作 CLIPBOARD 选区（Linux 依赖不包含 arboard 或 wl-clipboard-rs；GUI 文本控件的 arboard 仅由 eframe/egui-winit 间接引入）与 XFixes 观察选区；轻量 `clipboard_capability()` / `SystemClipboard::capability()` 在 Linux 只做纯语法 DISPLAY 校验（共享 `parse_linux_display`，支持并归一化 `unix:0`/`unix:0.0` 等标准本地格式与绝对路径可选 `.screen`，零文件系统 stat/metadata、零 X11 socket 打开与 I/O、零内容读取，不再调用会 stat 路径的 `parse_display`，真实 socket 路径探测只在建连时执行），非 Linux 只初始化共享句柄不读取内容，`warmup()` 复用同一检查；`read_share_content()` 提供单锁原子复合读取（Linux 单锁/单连接/单次 TARGETS 查询后按文件优先/纯文本读取，非 Linux 单锁内读取文件优先，GUI 适配层直接调用它避免 `get_paths`/`get_text` 双锁双连接 TOCTOU）。Linux 无 X11 `DISPLAY` 或 `DISPLAY` 语法非法（未设置、为空或非法，即纯 Wayland 且无 XWayland）时 `revision()` 返回 None，`prepare_write`、读写与 `snapshot`/`get_paths`/`get_text`/`get_image` 探测统一返回 `BtErrorKind::Unsupported` 并提示 Linux 剪贴板当前需要 X11/XWayland，不崩溃、不降级误判为空；X11 真非阻塞有界建连（非阻塞 Unix/抽象/TCP socket 与 poll/SO_ERROR，IP 字面量零 DNS，主机名单飞解析线程，认证读取经单飞有界槽位 `MAX_AUTH_READ_THREADS = 1` 共享绝对 deadline、挂起占用时不再派生新线程只在剩余预算等待或超时、槽位 RAII 释放，显式 `XAUTHORITY` 失败报错），建连、认证与握手共享绝对 deadline，`BoundedStream` 每次读写受操作级绝对截止约束且 `poll` 后复核 deadline、`read` 在截止后返回 `WouldBlock` 避免 x11rb 读取循环丢失已解析事件，事件等待逐事件复核、服务排空批次与批次间均受绝对截止约束且批次到期后先排空 x11rb 已缓冲事件才回到 fd 等待；X11 连接/初始化非超时失败映射为 `Unsupported`，有界操作超时映射为 `Timeout`，忽略 `WAYLAND_DISPLAY`。Windows 文本与文件在写锁外预分配全局内存、校验 NUL 并创建消息专用隐藏所有者窗口；持系统剪贴板锁后按序号或（无序号时）读取严格快照执行本机核对/快路径授权，再 EmptyClipboard/SetClipboardData，失败路径释放未转交系统的 HGLOBAL 与隐藏窗口；注意 EmptyClipboard 成功后若 SetClipboardData 失败无法恢复原剪贴板内容，只有 EmptyClipboard 之前的失败（OpenClipboard 占用、快照或授权失败等）保留原内容；普通 `set` 与共享写回共用该预准备/提交路径，文件路径统一写为绝对路径。严格快照把读取失败作为 `Err` 返回而不是折叠为 `Empty`/`Other`：Windows 调用 `CountClipboardFormats` 前清错误码且仅在返回 0 且 `GetLastError()==0` 时为 `Empty`，非 0 错误码返回读取失败；有格式但非文本/文件或 DROPFILES 偏移越界/ANSI/奇数长度/缺少双 NUL/畸形 UTF-16 为 `Other`；读锁或 API 失败返回 `Err`。Linux 严格快照先查询 X11 `TARGETS`（支持 INCR 接收，属性等待只接受 `PropertyNotify{state=NEW_VALUE}` 并忽略自身删除属性的 `DELETE`，首块必须 `type=INCR`/`format=32` 并读取前 4 字节作为宣布数据长度下界（同时校验 64 MiB 上限），后续块与直接属性按目标期望校验：`TARGETS` 要求 `type=ATOM`/`format=32` 且 4 字节对齐，纯文本要求 `format=8` 且类型为目标 atom 或 `UTF8_STRING`/`STRING`/`TEXT`/`COMPOUND_TEXT`，URI/GNOME/PNG 等要求 `format=8` 且类型严格为目标 atom，零长度块结束且满足期望，结束块累计数据长度严格小于宣布下界返回 `InvalidArgument`（属性已清理），`checked_add` 限制 64 MiB，单块 1 秒/循环每轮复核全程 5 秒；直接 TARGETS 校验 `type=ATOM`/`format=32`/4 字节对齐并在取 atom 名前按 4096 上限拒绝）：无选区所有者、查询结果为空或仅含 `TARGETS`/`TIMESTAMP`/`MULTIPLE`/`DELETE`/`INSERT_PROPERTY`/`INSERT_SELECTION`/`SAVE_TARGETS`/`ATOM_PAIR`/`x-kde-passwordManagerHint` 等元 target 时返回 `Empty`；只要存在文件列表 target（`text/uri-list`、`x-special/gnome-copied-files`）就只读取文件列表，读取失败/超时或结果为空直接返回 `Err`，绝不降级再去读纯文本；存在纯文本 target（`UTF8_STRING`、`STRING`、`TEXT`、`COMPOUND_TEXT`、`text/plain`、`text/plain;charset=utf-8` 等）时只读取选中的纯文本 target（不选择 `text/html`），读取失败/超时返回 `Err`；仅当明确不含文件与纯文本 target、只含图片/`text/html`/自定义 MIME 等真实非元 target 时返回 `Other`；target 查询失败返回 `Err`；普通 `get_paths`/`get_text` 也先按同一 target 分类，仅文件/纯文本计划读取对应数据，文件列表读取失败或为空返回 `Err`，仅 HTML 等富文本不会作为纯文本返回；GUI 适配层原样传播读取失败。Linux 文件写入在 `prepare_write` 阶段预编码 `text/uri-list` 与 `x-special/gnome-copied-files` 载荷（校验 64 MiB 上限）、解析严格 RFC 8089 本地 `file://` 且 GNOME 首行严格为 `copy`/`cut`，并预建非阻塞有界 X11 连接/自有窗口/原子/待提交线程及非 0 服务器时间戳；X11 写入支持 INCR 发送（准备阶段读取 `maximum_request_bytes`，单次 `ChangeProperty` 线上请求长度为 24 字节头加 4 字节对齐载荷，基础长度超过 `u16::MAX * 4 = 262140` 字节时再计入 4 字节 BIG-REQUESTS 扩展长度头，只有线上总长度不超过上限才直写，否则写 `type=INCR,format=32` 标记；最大直写载荷按头部、对齐与 BIG-REQUESTS 额外 4 字节约束求值，分块大小为该最大载荷与 64 KiB 的较小值，仅响应请求方 `DELETE` 按分块推进并忽略自身 `NEW_VALUE`，末块后写零长度 `format=8`，最多 16 并发、窗口事件掩码引用计数、`SelectionClear` 清理全部状态，单传输 10 秒，直接写入校验请求长度且协议错误回复 `SelectionNotify{property=NONE}`）；无 X11 `DISPLAY` 或语法非法时准备阶段即返回 `Unsupported`。Linux 文件 URI 解析严格 RFC 8089 本地 `file://`（authority 空或 `localhost`、绝对路径、拒绝远程/相对/NUL/非 file scheme，Unix 保留非 UTF-8 字节，编码后的 `?`/`#` 作为路径字节），GNOME 首行严格 `copy`/`cut`；XFixes 观察者打开时校验版本 >= 2.0 与 `xfixes_select_selection_input(...).check()`，查询错误清空 thread-local 槽位可重建，观察者序号由进程全局单调递增计数器分配、断连重建永不归 1，仅统计 CLIPBOARD 事件；读取服务器时间戳要求 `PropertyNotify{state=NEW_VALUE}` 且拒绝 0（`CURRENT_TIME`）。具备系统变更序号（`revision().is_some()`）时（Windows 与同线程 Linux X11；X11 观察序号进程全局单调递增、断连重建永不归 1，但 `revision()` 仅相对同一观察线程的基线比较、不跨线程比较）空闲轮询每轮仅比较序号，序号未变不读取正文或快照，序号变化后才读取内容/严格快照；写回锁内按 `snapshot_needed = revision.is_none()` 分支核对，有序号平台重查当前序号、无序号平台读取严格快照并以 `snapshot_matches` 拒绝 `Other`；故障替换后的新 actor 从 `Uninitialized` 干净重建基线，`Next` 返回 `Ok(None)` 且不跨故障补发间隙复制，`Apply` 作为首操作先校验 `capability()`/`prepare_write()`（保持 `Unsupported` 优先）后 fail-closed 返回 `Busy("剪贴板已更新")` 零写入并同步重建基线，下一次操作立即恢复；`Other` 永不与任何快照判等，无序号平台此时连续复制相同内容无法区分。Windows 普通扫描在已配对列表整体枚举失败时降级为空集合继续发现设备，而共享剪贴板精确配对查询遇到整体枚举失败或无法判断目标的解析异常仍返回错误进入未知策略。`bt-gui` 只把共享事件送到专页和超限弹窗，不向普通事件总线转发；共享诊断日志独立写入 `clipboard-logs/`，单文件约 1 MiB、轮转三代，仅含固定字段与数值码，读取与导出有界且在达到上限时按完整 UTF-8 行截断；拼接多个轮转文件时若前一文件缺少尾换行会在文件边界补换行并计入上限，禁止跨文件粘连，可由专页查看并导出。

## 结果文件轻量化指标

体积数值取 v2.0.1 发布产物，本机 Linux 构建参考值见 `docs/RELEASE.md`。

| 指标 | 上限 | 实测 | 说明 |
| --- | --- | --- | --- |
| 接收最终文件额外字节 | 0 | 0 | bt-app e2e 断言 16 字节载荷落盘 16 字节 |
| 半成品 sidecar | 64 字节 | 53 字节 | 魔数 4 加传输标识 32 加偏移 8 加总长 8 加状态 1 |
| journal 单条目 | 256 字节 | 182 字节典型，253 字节最坏 | BTJ1 二进制条目，超长拒绝 |
| config 文件 | 只写非默认值 | 全默认 0 字节；mode=opp 13 字节 | TOML 空文件不落盘 |
| 导出 JSONL | 250 字节每行 | 内容 205 字节，含换行 206 字节 | 一条文本记录 |
| 导出 CSV | 200 字节每行 | 表头 74 字节，数据行 94 字节 | 一条含 CJK 名称的记录 |
| OPP 协议开销 | 0.03% 以内 | 0.00923% | 65023 字节分片，6 字节 OBEX 头 |
| 助手协议开销 | 0.01% 以内 | 0.00725% | 262144 字节分片，19 字节帧开销 |
| cli-only bt | 8 MB 以内 | 2,322,432 字节 | v2.0.1 包内 bt.exe，关闭 gui 特性的 release 构建 |
| cli-only btrecv | 8 MB 以内 | 2,098,176 字节 | v2.0.1 包内 btrecv.exe，同上 |
| GUI 单文件 bt-gui | 20 MB 以内 | 7,521,792 字节 | v2.0.1 包内 bt-gui.exe，strip、LTO、opt-level=z |
| NSIS 安装器 | 15 MB 以内 | 3,449,137 字节 | v2.0.1 发布资产，由 CI 的 Windows runner 构建并通过 15 MB 上限断言 |
| .deb | 20 MB 以内 | 5,553,444 字节 | v2.0.1 发布资产；重建不保证同字节，含 GUI、cli-only bt 与 btrecv |

测量方法：

- 包内二进制与分发包体积用 stat 取字节数；发布工作流对 GUI、CLI bt、安装器与 deb 做上限断言。
- 接收额外字节由 bt-app 的接收端到端测试断言落盘长度等于载荷长度；协议不写尾部元数据。
- sidecar 与 journal 由 bt-engine 的 size_budget 测试构造典型与最坏条目并断言上限。
- 导出体积在同一 REPL 会话发送一条文本记录后执行 export，用 wc -c 与 awk 统计字节。
- 协议开销按 (帧头 + DATA 字段开销) / 分片大小计算，分片取默认配置。
- 配置体积用全默认配置不落盘、仅写一个非默认值后 stat 验证。

## 续传并发与 journal

- journal 条目认领时写入状态 sending、持有者 PID 与启动标识、6 分钟租约。进程存活判定可靠的平台优先看进程是否仍存活，无法判定时退回租约。
- 发送进度回调每 60 秒调用一次 heartbeat：一次加锁内续租到当前时间加 6 分钟并更新已确认偏移。心跳只在有进度时触发；Linux 与 Windows 以进程存活判定为准，无进度也不会被误接管，其它平台在超过 6 分钟无进度时仍可能按租约被接管，边界见 docs/PROTOCOL.md。
- 用户取消把条目转为 paused 并保留自产载荷；只有 `bt resume cancel`、传输完成、abandon 规则（载荷缺失、内容变化、超过尝试上限）或 7 天 TTL 清理会删除条目。
- journal 条目的 produced 标志由打包或恢复步骤显式写入，cleaner 只删除该标志为真的载荷；CLI、GUI 与引擎入队都会拒绝 pending 内的用户源文件。
- CLI 只在 `send`、`recv` 与 `gui` 流程启用 journal 自动恢复；查询与配置命令打开后端时不触发发送，续传由 `resume run` 显式执行。

## 平台策略

Linux：

- 设备发现、配对、SDP 与适配器状态走 BlueZ 的 D-Bus 接口。
- RFCOMM 客户端与服务端使用 AF_BLUETOOTH 与 SO_BT 绑定通道。
- 无 BlueZ 服务或适配器不可用时传输层返回 `Unsupported`/`NotImplemented`：`prepare_issue` 按消息保留“请确认 BlueZ 服务已启动/适配器已启用/系统蓝牙支持蓝牙剪贴板传输”等安全提示，不回显地址或路径，并作为 `ConnectionIssue` 按重试间隔重试；这与剪贴板平台能力 `Unsupported` 的单条 Error 终止语义区分。

Windows：

- 使用 windows crate 的 WinRT 绑定：BluetoothLEDevice、RfcommDeviceService、BluetoothDevice 配对代理。
- 所有 WinRT 异步操作（配对 60 秒、取消配对 15 秒、设备/本地地址查询 5 秒、SDP 5 秒、服务启动 5 秒、RFCOMM 连接默认 30 秒或调用预算、RFCOMM 流写/刷新与共享剪贴板流写/刷新默认 30 秒或设置超时，剪贴板刷新默认 5 秒）使用带绝对截止时间与可选取消信号的限时等待状态机，不再有无限等待或 `.join()`，超时或取消时调用 `Cancel()` 并清理持有的回调令牌、套接字、监听器或作废操作；RFCOMM 流读（含普通 OPP 250ms 轮询与共享剪贴板流读）采用单飞 `pending_read`（`PendingRead`/`PendingLoad` 单飞复用 `pending_load`，同一 `DataReader` 至多一个 64 KiB `LoadAsync` 在途，避免重叠调用 `LoadAsync`），读超时返回 `TimedOut` 并保留在途读取供下一次读取以新预算继续等待，不调用 `Cancel()` 也不丢弃，仅在流关闭、`Drop`、显式取消或致命 WinRT 错误时调用 `Cancel()`，其中关闭、`Drop` 与显式取消执行至多 500ms 有界清理（`cancel_and_drain`/`drain_future_bounded`），致命 WinRT 错误调用 `Cancel()` 并清除在途状态后直接返回（不额外等待）；共享剪贴板写入/刷新超时或取消同样在 `Cancel()` 后做至多 500ms 有界清理；已取消流进入阻塞/有界等待时返回 `ConnectionAborted`，`windows/clipboard.rs` 空缓冲 `flush` 可在取消检查前返回 `Ok(())`、`windows.rs` 先调用 WinRT `WriteBytes`/`StoreAsync` 且底层报错时可能返回 `ErrorKind::Other`，均非 `Interrupted` 不触发 `write_all` 重试。
- 资源管理器集成通过注册表写入右键菜单，卸载时精确回滚。
- 安装器为 NSIS，由 CI 在 Windows 运行器上生成。

验证边界：

- 本轮开发机为 WSL2，没有蓝牙硬件，/sys/class/bluetooth 不存在，系统 D-Bus 上没有 org.bluez，因此真实设备发现、配对、RFCOMM 收发与 OPP 互操作都无法在本机验证。
- 没有 Windows 运行环境，WinRT 路径只能做交叉编译与单元测试，功能验收需要在真实 Windows 机器上执行；`x86_64-pc-windows-msvc` 交叉编译检查仅覆盖 `bt-transport`/`bt-platform`/`bt-engine`（lib）与 `bt-transport`/`bt-platform`（`--tests`），不覆盖完整 `bt-cli` 与 `bt-app`。
- 本机可验证的部分：全部 crate 的构建、单元测试、CLI 端到端命令、GUI 无窗口自检、协议编解码与数据格式。
- 蓝牙行为验收必须列明设备型号与操作步骤，不以「模拟通过」代替真机结论。

## 质量门禁

提交前必须全部通过：

- cargo fmt --all --check
- cargo clippy --workspace --all-targets -- -D warnings
- cargo test --workspace
- cargo build --workspace --release
- cargo build -p bt-cli --no-default-features
- cargo test -p bt-cli 的端到端用例
- bt --version 与 bt --help 的端到端命令
- bt-gui --selftest 以退出码 0 结束
- cargo xtask --help 可运行
- 代码中不得出现日志类或步骤类注释，功能性注释保持简洁

## 版本与发布

- 整个工作区共用单一版本号，当前为 2.2.1-alpha.1，写在根 Cargo.toml 的 workspace.package 中。
- 版本号支持 `x.y.z` 以及 `x.y.z-alpha.N`、`x.y.z-beta.N`、`x.y.z-rc.N`。
- 构建工具链固定在根 `rust-toolchain.toml`，当前为 1.100.1，含 rustfmt 与 clippy；质量门禁与发布构建使用同一版本。
- MSRV 当前为 1.95，与 `clippy.toml` 的 `msrv`、README 和 CI 的 MSRV 构建任务一致；`cargo xtask msrv` 校验 workspace 声明不低于依赖要求。
- 发布标签形如 `v<version>`；标签必须与工作区版本一致，由 CI 校验。
- 预发布仅由精确的 `v<version>` 标签触发，不合入 main，不标记为 latest；main 只发布稳定版。
- CI 矩阵覆盖 ubuntu-latest 与 windows-latest，执行格式化、静态检查、测试、发布构建与 GUI 自检。
- 发布产物：cli-only 压缩包、GUI 单文件可执行、NSIS 安装器、deb 与 AppImage；发布流程只允许在 CI 里执行。
- 预发布产物文件名保留完整 SemVer；Windows 文件资源数值版本为 `x.y.z.0`，Linux `.deb` 包内版本使用 `~` 形式，例如 `x.y.z-alpha.N` 对应 `x.y.z~alpha.N`。
- CLI 的 --version、GUI 标题版本、安装器脚本与 CI 版本校验都读取同一份 workspace.package.version；变更记录写入 CHANGELOG.md。CLI 配对禁止非交互或用 `--pin` 自动核码，确认类请求必须交互确认；配对事件 JSON 中 `request.kind` 与顶层 `kind` 两处均对匹配口令脱敏。
- 契约版本记在 bt-api 的 CONTRACT_VERSION，当前为 5；经 bt-api 暴露的公开结构新增或删除字段属于不兼容变更，必须同时递增版本并在本节记录。
- 版本 5：Backend::pair 返回 PairOperationId，Event::PairPrompt 新增 operation，Event::PairResult 新增 operation，新增 Event::PairPromptClosed；配对超时/取消与旧操作结果按请求/操作 ID 关联，GUI 对过期应答进行清理。当前契约版本保持 5；本轮新增的 `Clipboard::capability()` 为带默认实现的向后兼容 trait 方法，`PLATFORM_UNSUPPORTED_PREFIX` 为共享常量，均不新增或删除公开结构字段或 `ShareEvent` 事件变体。
- 版本 4：ShareEvent 新增 ConnectionIssue(String)，未进入联机状态（握手完成前）的连接失败单独诊断，不发送 Connected 或 Disconnected；相同原因重复出现合并为一条，恢复联机后清除；只有真正建立连接后的中断才发送 Disconnected。公开枚举的穷尽匹配需要补充分支；原协议 v1 与共享授权条件不变。
- 版本 3：Config 与 ConfigPatch 新增 notify_enabled、close_to_tray；Config 旧配置文件缺键时取默认 true，ConfigPatch 缺键时保持原值。
- 版本 2：SendItem 新增 produced、recovered，SelftestCheck 新增 skipped。

## 界面页面清单

- 设备页：扫描与取消、设备列表、收藏、别名、配对、助手通道探测、发起发送
- 发送页：单文件、多文件、文本、文件夹与 zip 队列，单文件 zip 选项与待发送列表整体 zip，批量 zip 按钮右侧可填写压缩包名，留空时生成带时间戳的默认名；逐任务暂停恢复取消重试移除，总进度与速率；单文件 zip 选项只对单个文件生效，多文件时提示后按原样发送，整体 zip 与单文件 zip 选项并存时优先生效
- 队列页：任务列表、状态与错误、暂停恢复取消重试移除、总进度
- 共享剪贴板页提供共享开关、单台已配对主机、文本与文件上限、状态、进度、专属内存日志与独立持久诊断日志的查看和导出。
- 接收页：启停接收、落盘目录、接收询问开关、待决询问、接收进度
- 记录页：按方向、通道、状态、设备与关键字筛选，复制、删除、清空、导出
- 设置页：14 项配置、OPP 认证密码、迁移入口、自检入口
- 状态与日志：底部状态栏 10 个固定名称指示灯与悬停状态说明、常驻状态与最近消息、版本，最近事件、日志落盘位置；指示项固定为后端、助手、接收、扫描、队列、待发送、通知、托盘、日志与最近操作，状态变化仅更新灯色与悬停说明；仅真正失败时接收灯转红，拒绝与取消保持中性，中性灯以白色填充加深色描边保证在浅色面板上可见
- 最近消息：常驻状态只由信息消息更新；警告、错误与成功消息只占用最近消息，关闭或过期后回退到最近信息或就绪；信息与警告分别约 6 秒、12 秒后自动消失，错误消息保留到被新消息取代或手动关闭；消息右侧提供关闭按钮
- 托盘与单实例联动：最小化到托盘、通知、外部投递唤起

## 命令行矩阵

| 命令 | 用途 | 退出码 |
| --- | --- | --- |
| `bt --version`、`bt --help` | 版本与命令帮助 | 0 |
| `bt devices list/scan/pair/alias/favorite` | 设备发现、配对、收藏与别名 | 成功 0；操作失败 1；参数 2；占用 3；权限 4；未找到 5 |
| `bt devices detect` | 助手通道三态探测 | present 0、absent 1、unknown 5 |
| `bt send file/files/text/folder` | 顺序发送并等待终态 | 成功 0；任一失败或取消 1；用法 2 |
| `bt recv`、`btrecv` | 接收服务；`btrecv` 无参直接监听 | Ctrl+C 停止 0；启动失败 1/3/4 |
| `bt records list/delete/clear/stats` | 记录查询、单条删除、清空与统计 | 成功 0；记录不存在 5；清空缺少 --yes 2 |
| `bt export csv\|jsonl` | 流式导出记录 | 成功 0；目标不可写 1/5 |
| `bt config list/get/set` | 查看与修改 14 项配置 | 成功 0；未知键或非法值 2/5 |
| `bt resume list/run/cancel` | 按 BTJ1 journal 查询、恢复与取消 | 成功 0；有条目但全部跳过 1 |
| `bt migrate` | 迁移旧版 .NET 数据 | 成功 0；来源不存在 5 |
| `bt selftest` | 无硬件自检 | 全部通过 0，否则 1 |
| `bt repl` | 同一后端会话执行多条命令 | 0 |
| `bt gui` 或无子命令 | 打开图形界面 | 成功 0；无显示或无 gui 特性 1/2 |
| `opp-scan` 等旧命令名 | 隐藏别名转发到新命令 | 与原命令一致 |

退出码约定：0 成功，1 操作失败，2 用法错误，3 已有实例或忙碌，4 权限或锁失败，5 未找到。配对 PIN 由 `answer_pin` 从 CLI 或 GUI 回填到传输层；`--pin` 不进入日志、JSON 与记录。

## 构建与验证入口

开发机与 CI 使用同一组命令：

- `. ./.toolchain/env.sh` 加载仓库内工具链；`rust-toolchain.toml` 固定为 1.100.1，rustup 按该文件选择工具链，系统 Rust 1.95 及以上也可直接构建。MSRV 由根 `Cargo.toml` 的 `workspace.package.rust-version` 声明，依据是依赖声明的最高 `rust-version`（当前来自 eframe/egui 0.37 的 1.95），`cargo xtask msrv` 在本地与 CI 校验该一致性。
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`
- `cargo build --workspace --release`
- `cargo build -p bt-cli --no-default-features`
- `cargo run -p bt-gui -- --selftest`
- `cargo test -p bt-cli` 运行 CLI 端到端测试，使用临时 BT_HOME 与 BT_BACKEND=mock，不依赖蓝牙硬件。

旧 .NET 实现归档在 `legacy/dotnet/`，只读参考且不参与构建。真实蓝牙、Windows 安装器与 GUI 窗口的未验证边界见 `docs/ACCEPTANCE.md` 与 `docs/RELEASE.md`。
