# 蓝牙传输线协议与不变量

本文描述助手私有协议 v1、OBEX 对象推送、接收半成品、发送 journal 与平台差异。字节序列以旧版 .NET 实现为兼容基线，参考 legacy/dotnet/src/BluetoothTransfer.Core/Protocol/AsstFrame.cs、AsstMessages.cs、Client/AssistantClient.cs、Server/AssistantServer.cs、AppServices/ObexPacket.cs 与 ObexClient.cs。

## 助手私有协议 v1

服务 UUID：9F3C0E2A-1B4D-4E6F-8A9B-0C1D2E3F4A5B。SDP 服务名 BluetoothTransfer，角色 server。

### 帧头

总长 7 字节，整数小端。

| 偏移 | 长度 | 字段 | 取值 |
| --- | --- | --- | --- |
| 0 | 4 | total length | 整帧字节数，含 7 字节帧头，范围 7 到 1048576 |
| 4 | 1 | magic | 固定 0x41 |
| 5 | 1 | version | 固定 1 |
| 6 | 1 | type | 1 HELLO、2 OFFER、3 DATA、4 ACK、5 DONE、6 CANCEL、7 ERROR |

接收端在解码时必须校验：长度与实际字节数一致、范围合法、magic 与 version 正确、type 已知。任一失败为协议错误，连接关闭；HELLO 之后的接收半成品保留。

分片上限：单帧 1048576 字节减去帧头 7 与 DATA 字段 12，得到 1048557 字节。配置上限与此一致。

### 字符串与整数

字符串为 u32 小端长度加 UTF-8 字节，长度不得超过剩余载荷。整数一律小端。旧实现按 Int32 读到长度后做边界检查，本实现额外要求长度不溢出且字符串为合法 UTF-8。

### HELLO

客户端首个消息必须是 HELLO。

| 顺序 | 类型 | 字段 | 约束 |
| --- | --- | --- | --- |
| 1 | string | transferId | 与 expectedSha256 同值，64 位十六进制 |
| 2 | string | fileName | 对端落盘文件名，接收端清洗为单段名称 |
| 3 | i64 | fileSize | 非负 |
| 4 | i32 | chunkSize | 1 到 1048557 |
| 5 | string | expectedSha256 | 64 位十六进制，大小写不敏感比较 |

接收端在发 OFFER 前校验 fileSize 非负、SHA 为 64 位十六进制、分片大小合法。非法时回 ERROR 码 3，随后关闭连接。

### OFFER

| 顺序 | 类型 | 字段 | 取值 |
| --- | --- | --- | --- |
| 1 | u8 | status | 0 Accept、1 Busy、2 Reject |
| 2 | i64 | resumeOffset | Accept 时为已确认落盘偏移，非负且不大于 fileSize |
| 3 | string | reason | Busy 或 Reject 时的说明 |

Busy 语义：接收端单活跃。第二个并发连接在读到 HELLO 之前即收到 OFFER(Busy, 0, 接收端忙)，随后连接关闭。发送端把 Busy 视为可重试失败，不做数据发送。

### DATA

| 顺序 | 类型 | 字段 | 约束 |
| --- | --- | --- | --- |
| 1 | i64 | offset | 必须等于接收端当前偏移 |
| 2 | i32 | payloadLength | 必须等于载荷剩余字节数，且为正数、不大于 fileSize 减 offset |
| 3 | bytes | payload | 非空分片内容 |

接收端写盘并 flush 到磁盘后才回 ACK。写入越过文件末尾或偏移不连续时回 ERROR 码 3，保留半成品。

### ACK

i64 偏移，表示接收端已落盘并确认的累计偏移。协议使用停等发送：每个 DATA 后等待一个 ACK，因此 ACK 必须精确等于刚发送分片的结束偏移（`offset + payloadLength`）；无进展、跳跃或超出 `fileSize` 都是协议错误。滑动窗口与累计 ACK 不属于本版本语义。

### DONE

| 顺序 | 类型 | 字段 | 取值 |
| --- | --- | --- | --- |
| 1 | u8 | ok | 1 成功，其余为失败 |
| 2 | string | hash | 实际文件 SHA-256 十六进制 |

接收端完成时计算整文件 SHA-256。匹配则把半成品改名为正式文件并回 DONE(1, hash)；不匹配删除半成品与 sidecar 并回 DONE(0, 实际 hash)。发送端收到 DONE(0) 视为可重试失败，下一次从 0 开始。

### CANCEL 与 ERROR

CANCEL 载荷为 string reason，表示发送端主动停止，接收端保留半成品。ERROR 载荷为 i32 code 加 string message，code 取值 1 Busy、2 DiskFull、3 Mismatch、4 HashMismatch、5 IoError。

HELLO 之后发生连接中断、协议错误、读取超时、对端 ERROR 或主动取消，接收端一律保留 .btpart 与 .btpart.meta，供下一次同文件名加同 SHA 加同大小重连续传。

### 助手通道状态机

发送端：HELLO → 等 OFFER → 若 Accept 则按 offset 读源文件、发 DATA、等 ACK，循环至 fileSize → 等 DONE。

接收端：读首帧并校验 HELLO → 询问回调或直接接受 → 打开半成品并回 OFFER → 读 DATA 或 CANCEL 或 ERROR → 写盘后回 ACK → 累计到 fileSize 时校验并回 DONE。

### 续传命中条件

接收端半成品路径由清洗后的 fileName 决定，命中条件同时满足：

1. .btpart 与 .btpart.meta 都存在；
2. sidecar 中的传输标识等于 HELLO 的 expectedSha256；
3. sidecar 中的总长等于 HELLO 的 fileSize；
4. 半成品当前长度不大于总长。

命中时返回半成品实际长度作为 resumeOffset，并以实际长度回写 sidecar；未命中时删除残留并从头开始。

## 共享剪贴板协议 v1

独立 RFCOMM 服务 UUID 为 `5F65F395-0990-4E48-888B-624C49D8F952`。两端启用共享并选中对方后，蓝牙地址较小的一端连接，较大的一端监听。双方依据系统配对状态和连接对端地址决定是否接受。无法取得身份或地址不符时关闭连接。握手不携带剪贴板数据，发起端写 `BTCLIP`、字节 `01` 和 `?`，监听端用相同前缀及版本加 `!` 应答。每次握手后重新建立本机剪贴板基线，离线复制没有待发队列。

单条连接上双方交替发送，发起端先发。每帧为小端 u32 总长度、魔数 `43`、版本 `01`、u8 类型和载荷，魔数与版本均为十六进制，整帧为 7 至 262144 字节。所有多字节整数使用小端序。

| 类型 | 载荷与处理 |
| --- | --- |
| 1 Empty | 无新复制或发送方本地拒传时的空轮次 |
| 2 Offer | u8 类型，0 文本、1 文件，随后为 u64 总字节数和 u32 文件数。文本的文件数为 0 |
| 3 Allow、4 TooLarge、5 Reject | 许可无载荷，超限返回 u64 本机上限，其他拒绝返回 u8 原因。未获许可前不传文件名和正文 |
| 6 Manifest、7 ManifestOk | 文件批次先传 u32 数量，每项为 u16 名称字节数、UTF-8 单段名称和 u64 大小。接收方检查数量、总大小、名称和创建条件后回空确认 |
| 8 Data、9 End | 每片 1 至 65536 字节，按清单顺序拼接。结束帧携带 u64 总大小，必须与实际接收和声明值相符 |
| 10 Complete、11 Abort | 写入系统剪贴板后回完成状态及原因，各 u8。中止帧使用 u8 原因 |

文本上限以 UTF-8 字节计算，文件上限按一次复制的所有文件累加。每批 1 至 256 个文件，名称占 1 至 255 个 UTF-8 字节。发送方本地超限只提示发送方，线上仅发送空轮次。接收方根据自己的上限拒收时，双方都收到提示。原剪贴板保持不变。文件按批次暂存，全部成功后才一次性公布本地路径。断线不续传，不生成普通任务、记录或日志。

`Reject` 的原因 0、1、2 依次表示请求无效、文件数过多和缓存不可用。`Complete` 的状态和原因组合为 `0,0` 表示成功，`1,1` 表示无法应用。`Abort` 的原因 0、1、2 依次表示业务错误、取消和协议错误。拒收、超限、写入失败或业务中止后可以继续下一轮。取消、连接中断、协议或帧错误会终止当前连接。写回遇到平台 `Unsupported`（含写回后的复核/刷新读取透传）是会话终态例外：接收方尽力写出 `Complete(1, 1)` 收尾，但写回刷新阶段透传原始 `Unsupported` 而不吞错，不发通用“剪贴板写入失败”错误，也不继续下一轮，会话立即发单条“平台不支持：”错误并终止。

线协议版本仍固定为 v1，帧头、类型编号与字节布局不变。BlueZ Agent 收到请求先创建唯一请求令牌并登记取消表再交给工作线程；每次主动配对在发起 BlueZ `Pair` 前开启带代际且绑定目标设备的预登记窗口（arm），`register_request(device)` 仅在请求设备与该窗口目标匹配时于同一临界区 disarm 并消费该窗口的一次性早取消锁存（命中早取消则取消令牌且不登记 active）；无关设备登记不消费也不清空目标窗口，照常进入 active。Agent::Cancel 仅在存在已 arm 窗口且无已登记活动请求时锁存早取消；有活动请求时取消全部活动请求，且仅在活动请求包含当前 arm 窗口目标设备时才清除该目标未消费的早取消锁存，取消无关目标设备的活动请求保留已 arm 窗口与目标锁存；配对窗口正常结束、失败、panic 或超时退出时按代际 disarm 并清零未消费锁存；没有已 arm 窗口时到达的空槽迟到 Cancel 直接忽略，不污染下一次配对。已登记令牌取消时立即通知等待方，等待时取消严格优先（进入等待前、双就绪与提交前三处核查，一旦取消绝不接受）。后端在同一生命周期锁下发布 PairPrompt/PairPromptClosed，按令牌锁存早于 pending 的取消并清理过期记录，早取消不发 PairPrompt、不留超时孤儿提示，Closed 绝不先于对应 Prompt；应答在持锁期间发送到配对通道，超时路径取走 pending 时若仍有已送达应答则从通道回收，保证 `answer_prompt`/`answer_pin` 返回成功必已交付，未交付或超时返回错误且 Closed 恰好一次；被动请求超时、取消或通道关闭都清理 pending。主动配对无论成功还是失败都在发布 PairResult 前先清理 active_pair 与同 operation 残留 pending（发布 Closed 并发送 Canceled）；若后端线程创建本身失败（OS `thread::spawn` 失败），命令在清理 active_pair 与同 operation 残留 pending 后直接返回错误而不发出 PairResult，后续配对不被 120 秒孤儿提示阻塞。`PairResult.error` 在事件产生处统一替换为固定脱敏文案，CLI 与 GUI 都不透传底层原始错误。Windows 对每个 `PairingRequested` 分配活动令牌，拒绝、解析失败、接受调用失败或 `PairAsync` 异常/取消/结束离开时清理令牌并触发取消通知，拒绝路径不调用 `Accept`；WinRT 配对（60 秒）、取消配对（15 秒）、设备查询（5 秒）、SDP（5 秒）、本地地址查询（5 秒）、服务启动（5 秒）、RFCOMM 连接（默认 30 秒或调用预算）及 RFCOMM/剪贴板流写刷新（默认 30 秒或设置超时，剪贴板刷新默认 5 秒）均使用带绝对截止时间与可选取消信号的限时等待状态机，超时或取消时调用 WinRT `Cancel()` 并清理持有的回调令牌、套接字或监听器，不再有无限等待或 `join` 后台线程；RFCOMM 流读（包括普通 OPP 250ms 轮询与共享剪贴板流读）采用单飞 `pending_read`（`PendingRead`/`PendingLoad` 单飞复用 `pending_load`，持有至多一个 64 KiB `LoadAsync`，避免在同一 `DataReader` 上重叠调用 `LoadAsync`），读超时返回 `TimedOut` 并保留在途读取供下一次读取以新预算继续等待，不取消不丢弃，读出的全部字节暂存后按调用方缓冲长度交付；仅在流关闭、`Drop`、显式取消（`canceled` 标志或 `interrupt_handle`）时调用 `Cancel()` 并做至多 500ms 有界清理，致命 WinRT 错误路径同样调用 `Cancel()` 并清除在途状态（不额外等待），剪贴板写入/刷新超时或取消同样在 `Cancel()` 后做 500ms 有界清理，已取消流在进入阻塞/有界等待时统一返回 `std::io::ErrorKind::ConnectionAborted`（绝不返回 `Interrupted`），避免 `wire.rs` 的 `write_all` 无限重试阻塞新代；`windows/clipboard.rs` 空缓冲 `flush` 可能在取消检查前直接返回 `Ok(())`，`windows.rs` 写入/刷新先调用 WinRT `WriteBytes`/`StoreAsync`，底层直接报错时可能返回 `ErrorKind::Other`，两处均非 `Interrupted` 同样不会引发 `write_all` 重试，关闭与 `Drop` 清空暂存并依次关闭 reader/writer/socket。主动配对期间同设备被动请求和旧操作请求被隔离拒绝，但 BlueZ Agent 协议本身不携带主动/被动来源字段，同设备同时并发时仅能由单操作令牌与单 pending 槽位串行拒绝冲突。CLI 与 REPL 共用唯一 `bt-input` 读取线程，按块增量读取并逐字节组装当前行，仅完整行分配单调递增序号；唯一读取线程在 `reader.read()` 返回后立即记录返回时刻，取得 assembly 锁后若该时刻不晚于最近提示租约关闭时刻或早于当前提示打开时刻，整块读取判定为迟到提示窗口字节并清零丢弃（栈上读缓冲同样覆零），不分配序号也不进入 REPL；提示打印前以 `begin_prompt` 捕获 `floor = next_seq` 形成 `PromptInputLease`，租约只消费 `seq >= floor` 的行，floor 之前的预输入命令原位保留在共享队列供 REPL 读取，已消费的提示行永久丢弃并在释放前覆写清零，租约析构将 `[floor, next_seq)` 登记为 retired 区间并清理其中已读入但未消费的行；唯一读取者对在途半行打污点（提示打开前已有未闭合半行或提示激活期间开始的半行在提示关闭时标污点）；迟到/污点块无换行时清零暂存字节但保持污点，跨 64 字节分块的后续块在同一逻辑行遇到 `\n` 或 EOF 前持续清零丢弃，尾段不会进入 REPL 或误作下一提示确认，遇到 `\n` 才闭合污点行并重置污点，之后同块新字节按正常逻辑行处理；污点半行遇换行或 EOF 不分配序号、原地清零丢弃，提示内（或污点/活动提示期间）无换行半行遇 EOF 时清零丢弃且不提交任何 `RawLine`、租约侧收到 `Closed`，不会进入 REPL 命令解析或报错；公开 `push_back`/`unread` 回退队列已移除。Unix/Linux 交互 TTY 在 PIN 提示期间通过 termios RAII 关闭 `ECHO`，取消/超时/异常退出且未正常读到完整提示行时先 `tcflush(TCIFLUSH)` 清空内核未送达半行输入再恢复原始 termios 与回显，读到完整提示行时仅恢复回显；Windows 交互控制台在 PIN 提示期间通过 `GetConsoleMode`/`SetConsoleMode` 关闭 `ENABLE_ECHO_INPUT`，取消/超时/异常退出且未读到完整提示行时先 `FlushConsoleInputBuffer` 清空未读控制台输入缓冲再恢复原模式，读到完整提示行时仅恢复模式；Unix 非 TTY（管道/重定向）与 Windows 非控制台输入（`stdin` 非终端）跳过终端/控制台模式切换与缓冲清空，不改变控制台状态，沿用管道/重定向默认缓冲边界；REPL 内 `--help`/`-h`/`--version`/`-V` 识别为帮助/版本次而非解析错误，人类模式正常打印帮助或版本，`--json`/`--events` 输出 `repl.help`/`repl.version` 结构化对象。CLI 消费输入前先检查截止时间并非阻塞排空已到达的 PairPromptClosed/PairResult，拿到输入后、发送应答前再次排空检查，立即回复（含 `--pin`）与交互回复提交前都执行同一最终核查；已关闭或超时绝不批准提示，`--pin` 到期或提示已关闭时不调用 `answer_pin`；Accept/Pin/Reject 的 `NotFound`/`Canceled` 统一先排空配对事件再映射为取消或超时，Reject 不再把 `NotFound` 误报为已拒绝；`answer_prompt`/`answer_pin` 返回 `Ok(())` 后才在人类模式输出“已提交 PIN，长度 N 位”，PIN 校验失败先拒绝 pending 再返回固定脱敏错误，不回显原文。非 REPL 仅在真正需要交互输入时按需启动 stdin 线程。

配对状态按代由单线程实时刷新：空闲间隔约 5 秒，建立会话后约 1 秒；查询失败按未知处理，不视为已取消配对，未知期间暂停敏感操作并限时重试；已配对缓存超过 2 秒新鲜度上限仍未获得新确认时自动退化为未知。握手开始前、握手后、每轮发送开始前、完成 `plan_source` 后与发送 Offer 前、收到 Allow/ManifestOk 后及写回准备前执行强制查询并等待结果（单次等待上限 `PAIR_UNKNOWN_DEADLINE`，生产 3 秒）；数据块边界使用 `boundary` 快检，仅在缓存仍处于 2 秒新鲜期且为 `Paired` 时直接通过，否则对未知状态限时强制刷新，明确未配对在观测当下立即锁存并中断活动流，后续查询结果不得覆盖。启动共享严格按配置校验、enabled/peer 校验、`Clipboard::capability()` 轻量能力检查次序执行，不读取剪贴板正文也不调用 `snapshot()`；前台 `capability()` 拦截发生在创建会话线程与事件队列之前，失败时直接向调用方返回错误，不创建 `Sharing`、不调用 transport 工厂、不打开诊断日志、不触碰旧代，也不发出任何 `ShareEvent`；新线程成功创建并等待代际编号后注册并取消旧代，线程创建失败不会提前撤销旧代。`Clipboard::capability()` 为契约版本 5 向后兼容的默认 trait 方法（默认 `Ok(())`，不新增公开字段或事件变体），平台前缀常量 `平台不支持：` 由 bt-api 统一导出。真实内容基线仍在后台固定 `bt-clipboard-copy` 观察线程执行：`Watch::baseline` 先在全局发布锁外调用 `capability()`，再在锁内查询序号/读取严格快照。会话线程运行期上线前（建连前或基线阶段）遇 `Unsupported`：会话直接失败，零 `Connected`、零 `ConnectionIssue`、零 `Disconnected`，只发恰一条平台 `Error` 并置 `active=false`，不重试不重连（前台 `capability()` 拦截在创建会话线程与事件队列前返回错误，不发出任何 `ShareEvent`）；上线后（已发 `Connected` 之后）发送端 `next`、接收端写回准备/执行、写回后刷新读取或 `current()` 返回 `Unsupported`：允许既有 `Connected`，立即结束当前流并只发一条平台 `Error`，不补发 `Disconnected`/`ConnectionIssue`，不进入下一轮也不重连；接收端写回遇 `Unsupported` 只尽力写 `Complete(1, 1)` 并返回会话终态，写后刷新读取与 `current()` 原样透传原始 `Unsupported` 不被降级吞没，不发通用写入失败错误，统一终止辅助函数保证只发单条 Error。传输层 `Unsupported`/`NotImplemented` 不折叠进剪贴板终态：`prepare_issue` 按消息保留 BlueZ 服务、适配器启用或系统蓝牙支持等安全提示，以 `ConnectionIssue` 重试且不回显地址或路径。GUI 以共享前缀判断平台终态，置 Error 状态、清空连接与进度且关闭后不自动重启。有界 `ClipboardActor` 由会话观察线程池管理，命令通道容量为 1，请求命中超时、通道满或通道断裂即置 faulted 并拒绝后续入队；生产预算 reset/next/apply 30 秒、current 10 秒（测试缩短为 500 毫秒），reset 超时映射 PreOnline 基线错误。faulted actor 在操作返回错误后立即从活跃槽摘除并异步分离：关闭命令通道，把退出等待交给独立 `bt-clipboard-reap` 线程在有界 grace（生产 250 毫秒、测试 60 毫秒）内等待，未结束则记录固定 `service/actor/shutdown_timeout` 日志；分离线程计入按数据目录共享的 `ActorBudget`，上限 `MAX_DETACHED_ACTORS = 2`，线程退出或 panic 展开时自动归还计数。池只在 `PoolState` 跨线程传递 `suppressed: Option<Content>`（`maybe_applied` 后的保守回声抑制），不跨线程传递旧序号或内容快照；`Clipboard::revision()` 仅在同一观察线程内有效，新 actor 从 `WatchMode::Uninitialized` 启动。`Watch` 仅保留正交三态 `WatchMode::{Uninitialized, Ordered { rev }, Unordered { baseline: Snapshot }}`、1 秒 `echo` 与 `suppressed`：`Uninitialized` 表示刚启动或刚经历 actor 故障替换/观察者断连失效，`Ordered { rev }` 空闲轮询仅比较 `rev` 零快照/内容读取，`Unordered { baseline }` 按严格快照比对基线。`Reset`/`Watch::baseline` 先 `capability()` 再查 `revision()`：`Some(rev)` 直接置 `Ordered { rev }`（冷启动零内容读取，绝不外发离线内容），`None` 才读严格 `snapshot()?` 置 `Unordered { baseline }` 并原样透传 `Unsupported`。`Next` 先 `capability()`：`Uninitialized` 干净重建基线返回 `Ok(None)`；`Ordered { rev }` 序号未变零快照返回 `Ok(None)`，遇 `None` 立即置 `Uninitialized` 返回 `Ok(None)`，遇 `Some(r) != rev` 经最多 3 次有界稳定采样（先查 `before` 序号，遇 `None` 立即判失联且绝不调用 `snapshot()`；再读严格快照并复查 `after` 序号，遇 `None` 或 3 次均漂移同样立即置 `Uninitialized` 返回 `Ok(None)`）后对齐新序号并走 echo/suppressed 检查恰好上报一次可共享内容（`Empty`/`Other` 不上报）；`Unordered { baseline }` 见 `Some(_)` 经 `sample_stable_ordered` 最多 3 次有界稳定采样（遇 `None` 或漂移保持 `Unordered { baseline }` 返回 `Ok(None)`）比对已知 `baseline`：一致则重锚 `Ordered { rev }` 返回 `Ok(None)` 且不误发离线/重复内容；若残留 `suppressed` 与该稳定快照同值则立即消费清除、不同值则保留（基线 `X` 稳定时保留 `suppressed = Some(A)` 继续抑制迟到 `A`），不一致走 echo/suppressed 检查恰好上报一次可共享内容（`Empty`/`Other` 不上报），见 `None` 读取严格快照并在匹配基线（`Other` 永不判等）时返回 `Ok(None)`、否则更新基线并走 echo/suppressed 检查上报可共享内容。`Apply` 先 `validate_write()`、`capability()?`、授权与 `prepare_write(...)`（保持 `Unsupported` 最高优先级，绝不被 `Busy` 掩盖），再按模式核对：`Uninitialized` 先同步 `baseline()` 建立干净基线后 fail-closed 返回 `Busy("剪贴板已更新")` 零写入（下一次操作立即恢复）；`Ordered { rev }` 见 `None` 先置 `Uninitialized` 并同步 `baseline()` 重建（`Unsupported` 原样优先透传，其他基线错误保留 `Uninitialized`）后返回 `Busy` 零写入（首次仅拒写一次，下一次 `Apply` 在有效基线下立即恢复；该“一次 Busy”仅在基线稳定且模式不再变化时成立，若观察者失联后经历 `None -> None -> Some` 等模式切换，即使内容相同仍可能连续返回两次 `Busy`；无序号 `Other` 除外仍严格拒写）、见 `Some(r) != rev` 保留 `Ordered { rev }` 返回 `Busy` 零写入、见 `Some(rev)` 进入单次 `Apply` 原子 `PENDING -> COMMITTED`/`CANCELED` 门控与 `commit_cancellable`，锁内复核序号相等（遇 `None` 同样先置 `Uninitialized` 并同步 `baseline()` 重建后返回 `Busy`，`Unsupported` 原样优先透传、其他基线错误保留 `Uninitialized`，遇其他序号保持 `Ordered { rev }` 返回 `Busy`）；`Unordered { baseline }` 见 `Some(_)` 经 `sample_stable_ordered` 稳定采样（`Unsupported` 优先原样透传）比对已知 `baseline`：一致才重锚 `Ordered { rev }`（同样仅当残留 `suppressed` 与稳定快照同值时消费清除，不同值保留）并 fail-closed 返回 `Busy` 零写入（下次有序号 `Apply` 正常通过），不一致或失联/漂移保持 `Unordered { baseline }` 并返回 `Busy` 零写入且不吞写后瞬间新复制 `B`（随后 `Next` 检出并 Offer `B` 恰好一次），见 `None` 进入原子门控并以严格快照比对基线（拒绝 `Other`）。健康 actor 写回返回 `maybe_applied` 时不清空既有基线：保留写前 `Ordered { rev }` 或保留写前原 `Unordered { baseline }`（绝不把未确认生效的 `written_snapshot` 当成已确认基线，仍严格保留 `baseline = X`），同步记录 `echo` 与 `suppressed = Some(written)`，下轮 `Next` 对写前旧基线 `X` 未变零外发、对实际已生效 `A` 命中 `suppressed` 零回声并消费匹配抑制、对不同本地新复制 `B` 正常 Offer 恰好一次（仅 actor 超时故障替换后的新 actor 从 `Uninitialized` 启动并继承 `suppressed`）。写回成功后清 `suppressed` 并记录 1 秒 `echo`，随后读取 `revision()` 与 `read()`：回读 `Unsupported` 时置 `Uninitialized`、记 `suppressed = Some(written)` 并返回带 `maybe_applied` 的 `Unsupported`；`post_rev == Some(new_rev)` 且回读一致时置 `Ordered { rev: new_rev }`；回读返回非 `Unsupported` 临时错误时记 `suppressed = Some(written)`，写前为 `Ordered { old_rev }` 且 `old_rev != new_rev` 保留旧序号让下轮 `Next` 复查（仍为 `written` 时即使超过 1 秒回声窗口也由 `suppressed` 抑制并推进到 `new_rev`，实为本地新复制 `B` 则正常 Offer `B` 恰好一次且抢先 `Apply` 不覆写 `B`），写前为 `Unordered` 或 `old_rev == new_rev` 时置 `Unordered { baseline: written_snapshot }`；回读为不同本机新复制 `B` 时若原为 `Ordered { old_rev }` 且 `old_rev != new_rev` 保留旧序号让下轮 `Next` 检出 `B`，否则置 `Unordered { baseline: written_snapshot }`；`post_rev == None` 时旧序号立即作废并置 `Unordered { baseline: written_snapshot }`，即使超过 1 秒回声窗口后以递增序号重连也绝不回传远端内容，本地新复制 `B` 由无序号 `Next` 快照比对检出且抢先 `Apply` 零写入不覆写。actor 线程故障替换或观察者短暂失联（`revision()` 返回 `None`）后不尝试跨故障自动补发间隙未观测复制：状态机直接退回 `Uninitialized`，当次远端 `Apply` 先校验 `capability()`/`prepare_write()`（保持 `Unsupported` 优先）后 fail-closed 返回 `Busy("剪贴板已更新")` 零写入并同步重建干净基线，下一次 `Next` 亦干净重建基线返回 `Ok(None)`，随后立刻恢复正常双向同步；达到 detached 上限时 fail-closed 返回 `Timeout` 且不派生新线程，旧线程退出归还计数后下一次操作自动恢复。单次 `Apply` 使用独立提交状态 `PENDING -> COMMITTED`：平台写锁内、系统写入前在完成本机核对与快路径授权后以原子 `compare_exchange` 标记 `COMMITTED`；调用方超时或通道断开时原子执行 `PENDING -> CANCELED`，若提交前撤销成功或已取消则确定未写入，返回普通 `Timeout` 且不标 `maybe_applied`，若已 `COMMITTED` 则返回带 `maybe_applied` 的 `Timeout` 保留不确定写入保护；`Drop` 自身也仅在有界 grace（250 毫秒）内等待，未结束则分离并记录同一审计日志，保证 Worker 退出并释放代际租约。`cache::prune` 不再在 `bt-clipboard` 工作线程直接读剪贴板，而是在文件接收完成后经固定观察线程的 `Current` 命令做一次有界读取：当前剪贴板为 Files 时按规范化路径保护在用批次，为 Text/None 时允许清理超过 24 小时的过期批次，读取失败或超时则保守跳过；过期 `clip-*` 符号链接进入候选并只 `remove_file` 链接自身，绝不跟随删除外部目录，真实子目录仅在原始父目录为缓存根、规范化路径严格位于缓存根内且不在保留集合时删除。本轮新增确定性回归单测：`maybe_applied_unordered_x_unchanged_is_never_offered`（写前无序号基线与实际剪贴板均为 X、写入 A 返回 `maybe_applied` 后，无序号维持与稳定重锚 `Next` 均返回 `Ok(None)` 零外发 X 并保留不匹配的 `suppressed(A)` 抑制迟到 A）、`maybe_applied_unordered_applied_a_is_suppressed_without_echo`（实际已生效为 A 时两种 `Next` 均返回 `Ok(None)` 零回声并消费匹配 `suppressed`）、`maybe_applied_unordered_local_b_is_offered_exactly_once`（本地新复制 B 下一轮 `Next` 返回 `Ok(Some(B))` 恰好一次且再调用返回 `Ok(None)`）、`unordered_reanchor_consumes_matching_suppressed_and_recopy_a_is_offered_once`（写后 `Some` 回读临时失败置 `suppressed = Some(A)` 后稳定重锚同值 A 消费匹配 `suppressed`，超过 1 秒回声窗口且序号递增内容再次为 A 时 `Next` 返回 `Ok(Some(A))` 恰好一次，`Apply` 分支同值稳定重锚同样消费匹配 `suppressed`）。

写回时可能阻塞的慢授权与全部慢准备（路径规范化/绝对化、NUL 校验、Windows 负载/HGLOBAL 预分配、Linux X11/XWayland 下文件列表 URI/gnome 字节载荷预编码，以及 X11 会话下的连接/自有窗口/原子预建、待提交线程启动和核对前服务器时间戳读取）在剪贴板锁外完成；Linux 剪贴板当前只支持 X11/XWayland，无 X11 DISPLAY 或 DISPLAY 语法非法（纯 Wayland 无 XWayland；忽略 `WAYLAND_DISPLAY`）时读写、准备与快照探测返回 Unsupported 且 `revision()` 为 None，不连接其他后端。Linux X11 剪贴板直接在 bt-platform 中通过 x11rb 实现，Linux 构建依赖不包含 arboard 或 wl-clipboard-rs（GUI 文本控件的 arboard 仅由 eframe/egui-winit 引入）；Linux 下能力检查与 `warmup` 只做纯语法 `DISPLAY` 校验（非空、无 NUL/控制/空白，共享纯函数 `parse_linux_display` 支持 `[protocol/]host:display[.screen]` 与 `unix:<display>[.<screen>]` 数字 display/screen 在 u16 范围内，`unix:0` 等标准本地格式归一化为 `protocol=Some("unix")`、空 host，绝对路径（含 launchd 冒号路径）可选 `.screen`，拒绝畸形/越界 `unix:`），零文件系统 stat/metadata、零 X11 socket 打开与 I/O、零内容读取（不再调用会 stat 路径的 `parse_display`，连接侧 `parse_x11_display` 复用同一纯语法解析器，真实 socket 路径探测只在建连时执行），非 Linux 只初始化共享句柄不读取内容。X11 连接为非阻塞有界路径：Unix/抽象 socket 使用非阻塞 socket、connect 与 poll/SO_ERROR，抽象名失败按剩余预算回退文件路径；TCP 对 IP 字面量直接解析零 DNS，真实主机名经单飞解析线程受超时约束，端口使用带溢出检查的 `display + 6000`；认证读取经全局单飞有界槽位（`MAX_AUTH_READ_THREADS = 1`）在受限线程中执行并共享绝对截止：槽位被既有挂起读取占用时不再派生新线程，只在剩余预算内等待或返回 `Timeout`，超时 detach 的线程继续占用唯一槽位防止无限累积，槽位 RAII 在完成、出错或 panic 展开时释放并唤醒等待者；显式设置 `XAUTHORITY` 但读取失败直接返回错误，不静默无认证继续；建连、认证与 X11 握手共享同一绝对 `Instant` deadline。`BoundedStream` 每次读写前检查操作级绝对截止并在操作内与轮询步长取最小值，`poll` 与 `wait_readable_until` 在 poll 返回可读后再次复核 deadline 过期即 `Timeout`，`read` 在操作截止后返回 `WouldBlock` 而非硬错误（阻塞路径由 `poll` 统一超时，避免 x11rb 读取循环在截止边界丢失已解析事件）；`wait_event_until` 全程套用操作绝对 deadline，`poll_event_until` 在每次取事件前后复核 deadline，`Observer::current` 事件排空同样受绝对 deadline 约束且超时清空观察者槽位；`SelectionServer::serve` 每处理一个事件后立即 `expire` 超时传输并清理事件掩码，事件排空批次受有界 deadline 约束、批次间重新复核，批次到期让出时若尚未观测到 x11rb 事件队列为空则先继续下一轮排空已缓冲事件而不阻塞在 fd 等待，直到观测队列为空才回到 fd 轮询，持续无关事件流不能绕过绝对截止且不会搁置已入队的 `SelectionRequest`/`SelectionClear`。连接、握手、窗口与原子准备（2 秒）、核对前取时、TARGETS/选区读取、提交总预算 2 秒与取消清理等待（1 秒）均受有界 deadline 约束；INCR 接收单块 1 秒、循环每轮复核全程 5 秒 deadline，INCR 发送单传输 10 秒；连接超时归类 `Timeout`，其余连接/初始化失败归类 `Unsupported`。X11 选区读取支持 INCR 接收：属性等待只接受 `PropertyNotify{state=NEW_VALUE}` 并忽略自身删除属性产生的 `DELETE`；首块必须 `type=INCR` 且 `format=32`，从中读取前 4 字节作为宣布数据长度下界并校验不超过 64 MiB 上限，进入分块循环前复核总 deadline；后续块按目标期望校验（`TARGETS` 要求 `type=ATOM`、`format=32` 且载荷长度按 4 字节对齐，纯文本目标要求 `format=8` 且类型为目标 atom 或 `UTF8_STRING`/`STRING`/`TEXT`/`COMPOUND_TEXT`，`text/uri-list`/`x-special/gnome-copied-files`/`image/png` 等要求 `format=8` 且类型严格为目标 atom），首块错误类型或错误 format 直接拒绝；零长度块是唯一结束标志且同样满足期望类型与 format，结束块到达时累计数据长度严格小于宣布下界返回 `InvalidArgument`（“X11 INCR 剪贴板数据不完整”），属性在每块读取后、校验前尽力删除，长度以 `checked_add` 累加并限制在共享 64 MiB 上限内；直接属性同样按期望校验（直接 TARGETS 校验 `type=ATOM`、`format=32` 与 4 字节对齐，调用取 atom 名前按 4096 上限拒绝超长列表），直接属性非法返回 `Io`、INCR 分块非法返回 `InvalidArgument`，所有错误路径在返回前尽力删除属性。INCR 发送在准备阶段读取连接 `maximum_request_bytes`：单次 `ChangeProperty` 线上请求长度为 `24` 字节头加按 4 字节补齐的载荷，基础长度超过 `u16::MAX * 4 = 262140` 字节时再计入 x11rb 插入的 4 字节 BIG-REQUESTS 扩展长度头；只有该线上总长度不超过 `maximum_request_bytes` 才允许直写，否则走 INCR 先写 `type=INCR, format=32, data=[len]` 初始标记并回复成功。最大直写载荷按上述头部、4 字节对齐与 BIG-REQUESTS 额外 4 字节共同约束求值，INCR 分块大小为该最大载荷与 64 KiB 的较小值；仅响应请求方 `Property::DELETE` 按分块推进，忽略自身 `NEW_VALUE`，末块删除后写零长度 `format=8` 属性结束；状态机只保存选区索引、偏移与截止时间，不复制载荷；并发传输上限 16，按窗口引用计数设置/清理 `EventMask::PROPERTY_CHANGE`，`SelectionClear` 清理全部传输与事件掩码；直接 `ChangeProperty` 均校验请求长度与错误码，任何协议错误回复 `SelectionNotify{property=NONE}`；文本/URI/PNG 载荷在准备阶段即校验 64 MiB 上限。Linux 文件列表解析严格按 RFC 8089 本地 `file://`：scheme 大小写不敏感，authority 仅空或 `localhost`（大小写不敏感），路径必须 `/` 开头，拒绝远程 host、相对路径、`%00`/NUL、非法百分号编码与 `http://`/`smb://` 等非本地 scheme；Unix 保留解码后的非 UTF-8 路径字节，非 Unix 要求 UTF-8；`x-special/gnome-copied-files` 首行必须严格为 `copy` 或 `cut`，`text/uri-list` 写入末尾带 CRLF；编码后的 `?`/`#` 按路径字节保留，不拆分 RFC 8089 query/fragment。XFixes 观察者打开时校验 XFixes 版本 >= 2.0 并对 `xfixes_select_selection_input(...).check()` 校验失败即放弃，查询出错时清空 thread-local 观察者槽位允许后续重建；观察者序号由进程全局单调递增原子计数器分配并跳过 0，初始打开与每次 CLIPBOARD `XFixesSelectionNotify` 都取新序号，断连重建永不归 1 也不与旧观察者冲突，仅统计 CLIPBOARD 选区事件。读取服务器时间戳要求 `PropertyNotify{state=NEW_VALUE}` 且拒绝 `time == 0`（`CURRENT_TIME`）；夺权前同样拒绝 0 时间戳。提交线性化由同一把锁决定：只有在取消未触发时把 `Prepared -> Sending` 才允许发 `SetSelectionOwner`，取消在夺权点之前返回未生效，进入 `Sending`/`Owned` 后即使取消也不再销毁窗口而继续服务选区；超时触发时父线程保留 `Timeout` 类别（不被工作线程 `Canceled` 覆盖）；`SetSelectionOwner` 后经 `GetSelectionOwner` 核实所有者是自有窗口，外部新复制抢先导致服务端拒绝过期时间戳时按 `Busy` 未生效失败且不标 `maybe_applied`；取消/超时在 `BeforeSend` 状态下等待工作线程销毁自有窗口（最多 1 秒清理等待），仅在已发出夺权请求或无法证明未发出的竞态/超时失败标记 `maybe_applied` 并保护批次；成功/失败后的线程在有限等待内 join，未结束者登记到全局 detached 注册表供后续调用回收；失败、取消、关闭路径提交销毁自有窗口请求并 flush，清理只销毁自有窗口，绝不以 `set_selection_owner(NONE)` 误清其他所有者。GUI 适配层 `SystemClipboard::read` 直接调用平台单锁原子复合读取 `read_share_content()`：Linux 在单锁/单连接/单次 TARGETS 查询后按文件优先/纯文本计划读取，避免 `get_paths` 后 `get_text` 的双锁双连接 TOCTOU；非 Linux 在单锁内完成文件优先读取，图片或富文本不作为纯文本返回。

共享会话线程运行期在基线、读取、写回准备、写回后刷新或 `current()` 遇到 `Unsupported` 时按上述上线前/上线后双语义终止并发出单条“平台不支持：”错误（前台 `capability()` 拦截不进入会话、不发出事件）；GUI warmup 或启动共享遇到 `Unsupported` 时明确展示该原因并阻止共享启动。取得系统剪贴板锁后先核对本机未变更（具备系统变更序号 `revision().is_some()` 的平台每轮轮询仅比较序号、序号未变不读取正文或快照，写锁内按 `snapshot_needed = revision.is_none()` 分支：有序号平台核对当前序号，无序号平台读取严格快照并与基线比对、`Other` 永不判等并拒绝覆盖），再执行非阻塞快路径授权，随后立即写入，Unknown、撤权或快照读取失败立即拒绝且不在锁内等待。无序号快照初读失败不建立可信基线，首次成功恢复只建立基线不 Offer；临时读取失败保留原基线与 echo 抑制状态且不反向 Offer 旧内容。Windows 仅在 CountClipboardFormats 返回 0 且 GetLastError 为 0 时判 Empty，读取失败返回 Err；Linux 先查询 X11 TARGETS：无所有者或仅元 target 判 Empty，存在文件列表 target（text/uri-list/gnome-copied-files）时只读文件列表，失败或空结果直接 Err 绝不降级读纯文本；存在纯文本 target 时只读取选中的纯文本 target（不选择 text/html），读取失败返回 Err；仅明确只有图片/HTML/自定义 MIME 等非文本非文件 target 判 Other；查询失败返回 Err。Linux 剪贴板专用 D-Bus 每次调用（建连、适配器枚举/地址读取、Profile 注册/注销、配对查询、入站配对查询）各有 1.5s 超时上限；query_paired 的 ObjectManager 与 Paired 属性读取、适配器地址与回退枚举等多阶段各自共享本阶段同一个 1.5s 截止时间并只分配剩余预算，超时进入未知或限时失败并在预算内释放旧代；超时预算按调用/阶段计，不是整代总时限；撤权先中断活动流再写诊断日志。

超时预算按阶段区分：SDP 查询 5 秒、RFCOMM 拨号 8 秒、握手总预算 10 秒（多步共享同一累计截止时间）、在线读取 20 秒、在线写入 15 秒、空闲总预算 30 秒；保留 400 毫秒 Empty 往返节奏。读取超时后继续保留已读的半帧偏移并基于空闲预算重试，避免把剩余半帧误当成新帧；写入超时直接终止连接，不重发整帧，避免重复写入对端。写回在真实写入回执（Windows 含写入后复核）返回后才发送 `Complete`；剪贴板被占用类失败才有限重试写入，写入成功后复核失败不重发写入并回报失败状态；写前确定未发布的失败清理缓存批次，写入已提交但复核失败或状态不确定时保留已可能公布的缓存批次。复核失败且可能已写入时按相同内容记录 echo 抑制，避免下一轮将该内容反向 Offer，不同新复制仍正常触发。失败 `Complete` 帧先于界面事件写出；共享事件队列有界且非阻塞，队满优先淘汰非终态，其次淘汰最旧事件保留最新关键终态，所有退出路径关闭事件队列，协议线程不因界面停止消费而阻塞。内嵌 NUL 的文本或路径在写前拒绝且不得触发反向 Offer；文件写回路径统一为绝对路径。

共享诊断日志与协议无关：写入 `AppPaths` 下的独立 `clipboard-logs/` 目录，单文件约 1 MiB、轮转三代，读取与导出有界并在截断时保留完整 UTF-8 行，跨轮转文件边界自动补换行避免粘连，只记录固定阶段、原因、耗时、角色与数值码，不记录原始错误文本、蓝牙地址、文件路径、口令或剪贴板/文件内容。

## 接收半成品 sidecar

文件名为清洗后的文件名加 .btpart，sidecar 为同名加 .meta，二进制定长 53 字节，小端。

| 偏移 | 长度 | 字段 |
| --- | --- | --- |
| 0 | 4 | 魔数 BTS1 |
| 4 | 32 | 传输标识 SHA-256 |
| 36 | 8 | 已落盘偏移 |
| 44 | 8 | 文件总长 |
| 52 | 1 | 状态位：bit0 暂停，bit1 已校验 |

完成时只做改名，正式文件不追加任何字节。7 天未更新的半成品与孤儿 sidecar 在接收服务启动时清理。

## OBEX 对象推送

OPP 服务 UUID：00001105-0000-1000-8000-00805F9B34FB。

### 包结构

请求与响应均为：1 字节操作码、2 字节大端总长、可选 CONNECT 固定字段、头序列。

CONNECT 固定字段 4 字节：版本 0x10、标志 0、最大包长 u16 大端。请求 CONNECT 携带固定字段；成功响应 0x20 或 0xA0 按带固定字段解析，失败时回退为不带固定字段解析。

操作码：CONNECT 0x80、DISCONNECT 0x81、PUT 0x02、PUT_FINAL 0x82、ABORT 0x7F。

响应码：0x20 OK、0xA0 Success Final、0x90 Continue、0x41 Unauthorized、0xC3 Forbidden、0xD3 Service Unavailable、0xE0 Internal Server Error。0x20、0xA0、0x90 视为成功。

### 头编码

头 ID 高两位决定编码：

| ID 范围 | 编码 | 长度字段 |
| --- | --- | --- |
| 0x00 到 0x3F | Unicode 字符串 | 2 字节大端，值长度加 3 |
| 0x40 到 0x7F | 字节序列 | 2 字节大端，值长度加 3 |
| 0x80 到 0xBF | 单字节值 | 无 |
| 0xC0 到 0xFF | 4 字节大端值 | 无 |

Name 头 ID 0x01，值为 UTF-16BE 后跟 0x0000，默认不带 BOM。开启 BOM 时前置 0xFE 0xFF。值总长不超过 250 字节，超长按 UTF-16 码元边界截断且不留下孤立高位代理。

常用头：Name 0x01、Type 0x42、Body 0x48、EndOfBody 0x49、Length 0xC3、ConnectionId 0xCB、AuthChallenge 0x4C、AuthResponse 0x4D。

### 两阶段 PUT

1. 首包 PUT 仅携带 Name、Type、Length，不携带 Body；等待 0x90 Continue。若对端直接返回成功，则按空对象成功处理。
2. 随后按分片发送 Body 包；非末包操作码 PUT 加 Body 头，末包操作码 PUT_FINAL 加 EndOfBody 头。
3. 每个 Body 包等待响应；Continue 继续，成功码提前结束，0xC3 等错误码终止。
4. 空文件：头包之后直接发 PUT_FINAL 加空 EndOfBody。
5. 完成后发 DISCONNECT；部分 Android 接收端在最终 PUT 后主动断开，DISCONNECT 失败不影响成功判定。

单包大小不超过对端 CONNECT 响应的 max packet length 减 512 字节预留，且不超过配置分片大小。Length 头限制单对象不超过 4 GiB。

### 认证挑战

CONNECT 收到 0x41 时解析 AuthChallenge 的 nonce 标签 0x00，长度 16。摘要为 MD5(nonce 字节 + 冒号 + UTF-8 密码)。AuthResponse 头值为 0x00 0x10 加 16 字节摘要加 0x02 0x10 加 16 字节 nonce。密码只从独立凭据文件读取，不进入配置、不写日志。

### OPP 重试

可重试错误：超时、忙、连接失败、对端提前关闭、0xC3、设备未就绪、中止。不可重试：取消、未配对、不支持、未声明 OPP、文件不存在、超过 4 GiB。重试间隔为 base 乘 2 的 n 次方，最多配置次数加重试次数次尝试。

## 发送 journal

文件为数据目录下 journal/send-journal.bin，格式 BTJ1：4 字节魔数加连续记录，每条记录为 u16 小端长度加条目字节。条目固定 91 字节头加变长文件名与载荷路径，单条不超过 256 字节。

条目字段：版本、8 字节条目 ID、6 字节对端地址、32 字节内容 SHA-256、总长、已确认偏移、租约到期、持有者 PID 与启动标识、创建与更新时间、尝试次数、状态、来源类型、是否打包产物、文件名长度、载荷路径长度、文件名、载荷路径。文件名上限 110 字节；载荷路径相对 pending 目录存储，放不下时拒绝记录并继续发送。

幂等键为对端地址加内容 SHA-256 加落盘文件名，与接收端半成品命中条件一致。状态为 pending、sending、paused。

并发规则：

- 所有读改写都在跨进程文件锁内完成，先写同目录临时文件并 fsync，再原子改名替换。
- 认领条目写入 sending、持有者 PID 与启动标识、租约到期。
- 持有者进程仍存活时条目为忙，任何进程不得重复发送；进程已死则立即允许接管，不必等租约到期；无法判定进程存活时退化为租约判断。
- 租约 6 分钟；发送进度回调每 60 秒续租一次，并在同一次加锁内把已确认偏移写回 resumeOffset。续租只在出现进度回调时发生：Linux 与 Windows 有进程存活判定兜底，租约到期不会导致误接管；其它平台没有可靠的进程存活判定，若单次载荷连续超过 6 分钟没有任何进度（例如链路停顿且把 opp_send_idle_timeout_s 调到 360 秒以上），条目会按租约过期被并发进程视为可接管。默认 300 秒空闲超时通常先终止该传输。
- 条目 7 天未更新、尝试次数达到 6、载荷大小或 SHA 变化、载荷不存在时放弃。
- 条目上限 200，超出按创建时间淘汰最旧的非忙条目。
- journal 文件损坏时改名留证为 .corrupt.时间戳 并当作空日志，不使启动失败。
- 条目带 produced 标志，由打包或恢复步骤显式写入；完成或取消条目时只删除该标志为真的打包产物，原始用户文件永不删除。pending 目录只容纳自产载荷与恢复载荷，用户源文件位于该目录时命令层与引擎入队都会拒绝。

## 版本兼容策略

- 助手协议版本固定为 1。接收端拒绝非 1 版本；发送端不发送其他版本。字段顺序、整数宽度与字节序不可变更。
- 新增消息类型会使旧接收端拒绝，因此只能在提升版本号后引入；当前无计划。
- 解码器对 HELLO 等载荷末尾的多余字节保持容忍，对长度字段与实际不符的帧严格拒绝。
- journal 与 sidecar 带魔数与版本字节。sidecar 长度变化即视为不兼容并重新开始；journal 版本字节不匹配按损坏处理并留证。
- 配置只写非默认值，未知配置项被忽略，不阻塞启动。

## 平台后端能力矩阵

| 能力 | Linux BlueZ | Windows WinRT | Mock |
| --- | --- | --- | --- |
| 设备发现 | Adapter1.StartDiscovery 加 ObjectManager 轮询 | DeviceWatcher | 预置列表 |
| 配对 | Agent1 加 Device1.Pair | DeviceInformationCustomPairing | 可脚本化 |
| 配对提示 | Agent1 回调 | PairingRequested 回调 | 回调 |
| 剪贴板写回 | Linux 仅支持 X11/XWayland：直接通过 x11rb 维持 X11 选区（Linux bt-platform 不依赖 arboard 或 wl-clipboard-rs），能力检查仅做零 I/O 纯语法 DISPLAY 校验（共享 `parse_linux_display` 归一化 `unix:0` 且零 stat）且不读取内容；准备阶段预建非阻塞有界连接/窗口/载荷/拒绝零时间戳（`CURRENT_TIME`）后取得的服务器时间戳与待提交线程，支持双向 INCR（接收 `NEW_VALUE` 过滤与 64 MiB 上限、首块 INCR/32 标记作为宣布数据长度下界并在结束块校验、按期望校验 `TARGETS` ATOM/32 与各目标 format/type、错误路径清理属性、发送按含 BIG-REQUESTS 额外 4 字节的 `maximum_request_bytes` 分块）、严格 RFC 8089 本地 `file://` 与 GNOME `copy`/`cut` 解析、XFixes 观察校验、重建与进程全局单调递增序号（重建永不归 1）、服务器时间戳非 0 条件夺权与提交线性化，结果发送前提交销毁自有窗口请求；无 X11 DISPLAY 或 DISPLAY 语法非法返回 Unsupported | 预分配 HGLOBAL 加消息专用隐藏所有者窗口，锁内检查/写入后复核；WinRT 配对、查询、SDP、连接、服务启动与流写/刷新均限时可取消且在取消时调用 `Cancel()` 清理，流读采用单飞 `pending_read`（`PendingRead`/`PendingLoad`）复用同一在途 `LoadAsync`（读超时保留、仅在关闭/`Drop`/显式取消时 `Cancel()` 并做至多 500ms 有界清理）；能力检查只初始化共享句柄不读内容 | 内存假剪贴板 |
| 按 UUID 查通道 | L2CAP SDP 查询 | GetRfcommServicesForIdAsync | 可配置 |
| RFCOMM 连接 | AF_BLUETOOTH 加 BTPROTO_RFCOMM | StreamSocket | 内存流 |
| 连接保护级别 | BT_SECURITY socket 选项，剪贴板拨号 HIGH | SocketProtectionLevel，剪贴板双向认证加密 | 忽略 |
| 配对状态查询 | Device1.Paired 实时属性，失败返回未知 | IsPaired 加实时已配对列表，失败返回未知 | 可配置三态 |
| 连接超时 | 非阻塞 connect 加 poll | 后台线程等待加超时 | 忽略 |
| 服务注册 | ProfileManager1 加 Profile1.NewConnection | RfcommServiceProvider 加 StreamSocketListener | 内存 handler |
| 读超时 | SO_RCVTIMEO | 无 API，依赖上层空闲超时 | 可配置 |
| 通道号返回 | 0 表示由 SDP 决定 | 0 表示由服务句柄决定 | 固定 3 |

## 未验证项

本机为 Linux，无蓝牙硬件、无 BlueZ 守护进程、无系统 D-Bus 的 org.bluez、无 Windows 运行环境。以下路径只完成编译检查或字节级单元测试，未做真机验证：

- BlueZ D-Bus 发现、配对、Agent 提示、Profile 注册与 NewConnection 文件描述符传递。
- AF_BLUETOOTH RFCOMM 地址字节序、连接、服务端数据流。
- L2CAP SDP 查询与真实设备返回的属性结构。
- WinRT DeviceWatcher、配对提示、Rfcomm 服务广播、StreamSocket 收发与读超时行为（含并发/超时取消回调与 250ms 轮询复用单飞 `pending_read`/`pending_load` 在普通 OPP 与共享剪贴板并行下的真机表现）。
- 与旧版 .NET btrecv 的跨实现互传；当前兼容性依据是逐字段字节布局与旧测试用例。
- OPP 与真实 Android、Windows、车机接收端的互操作。
- Linux 真实 X11/XWayland 桌面选区/时间戳/双向 INCR（含 `TARGETS` ATOM/32、宣布数据长度下界与 BIG-REQUESTS 边界）、事件积压排空、非阻塞建连与有界认证槽位、XFixes 观察者断连重建与进程全局单调递增序号（重建永不归 1）、纯语法 `DISPLAY` 归一化（含 `unix:0`/`unix:0.0` 与 launchd 冒号路径），以及纯 Wayland 无 XWayland/无 DISPLAY 行为；目前由假连接、假会话、纯函数与条件测试覆盖，未在真实桌面验证。真实 Unix 交互 TTY 与 Windows 控制台的半行 PIN 取消、EOF 不提交、`tcflush`/`FlushConsoleInputBuffer` 刷新与回显恢复、双向配对撤权与多设备取消（含 BlueZ 错设备、按目标设备匹配早取消、活动请求取消不清无关目标锁存、双向安全与撤权）、双端 actor 故障替换/观察者失联后 `Uninitialized` fail-closed 重建基线且不跨故障补发间隙复制、写后 `revision() == None` 转 `Unordered { baseline: written_snapshot }` 防超 1 秒回声与有序号稳定采样防重复 Offer、Windows 剪贴板写回与缓存日志、Windows 流停机/撤权/取消后的 `ConnectionAborted` 真机行为（含空缓冲 `flush` 返回 `Ok(())` 与底层 `ErrorKind::Other` 非 `Interrupted` 边界），以及 Windows WinRT 配对与取消配对、停用/重启、并发/超时取消回调与普通 OPP 并行也只做单元测试或交叉编译检查（`x86_64-pc-windows-msvc` 仅覆盖 `bt-transport`/`bt-platform`/`bt-engine` lib 与 `bt-transport`/`bt-platform` `--tests`，不覆盖完整 `bt-cli` 与 `bt-app`），未在真机终端验证。

验收这些路径需要一台有蓝牙适配器的 Linux 主机与一台 Windows 主机，并记录设备型号与操作步骤。

共享剪贴板平台安全边界：Windows 入站优先采用套接字系统地址，仅对明确 Bluetooth 类型的主机名接受严格整串地址，经典复合 ID 仅在验证本机段匹配后兜底，地址冲突、指向本机或未知格式一律拒绝；应用内配对包含 `ConfirmPinMatch`，复用六位匹配口令弹窗并只接受明确同意。Linux 标准 `DisplayYesNo` Agent 的 `request_confirmation` 传递 passkey，剪贴板角色不注册配对 Agent；拨号侧保持 `BT_SECURITY_HIGH`。BlueZ 配置文件监听把 `RequireAuthentication` 映射为 `MEDIUM`，且已连接 RFCOMM 套接字的 getsockopt 返回继承的监听等级而非实际链路等级，因此 Linux 监听侧保持拒绝低于 `MEDIUM` 的连接，不以“只收 HIGH”的伪检查替代；拨号侧 HIGH 与握手权限复核共同约束安全等级，该监听侧限制仍需真机验证实际链路等级与拒绝行为。Linux Profile1 各拒绝路径通过固定阶段与原因码回调诊断，不依赖拨号端握手失败推断。BlueZ Agent 应答与 Cancel 同时就绪时取消严格优先，提交前再次核查取消令牌；早取消锁存绑定预登记窗口目标设备，仅目标设备登记消费，无关设备登记不跨设备串槽消费。BlueZ Agent 回调不携带主动/被动来源字段，同设备并发主动与被动请求只能由后端操作令牌与单 pending 槽位串行拒绝冲突，这是协议固有边界。

## 体积实测

测量方法见 `docs/ARCHITECTURE.md` 的体积一节。当前实测值：接收最终文件额外字节 0；.btpart.meta 53 字节；journal 条目典型 182 字节、最坏 253 字节；默认配置 0 字节；单条文本记录的 JSONL 行 205 字节、CSV 数据行 94 字节；助手协议开销 0.00725%；OPP 协议开销 0.00923%。10 万条 JSONL 导出的行数由 bt-store 测试断言为 100000，无截断；字节数随记录字段变化。
