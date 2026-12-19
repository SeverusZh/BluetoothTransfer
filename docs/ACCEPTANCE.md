# 功能对等验收清单

本文档逐条列出 Rust 版需要对齐的功能、验证方法与当前状态。状态含义：

- 已验证：命令或测试实际执行并通过，附可复现命令。
- 契约已验证：在 `BT_BACKEND=mock` 下验证了 CLI 契约、JSON 与退出码；真实蓝牙路径未验证。
- 未验证：缺少硬件、系统服务或对应实现，注明原因。
- 平台层已验证：GUI 无窗口自检、平台单元测试与打包脚本可重复执行；窗口渲染、托盘宿主面板与真机安装未验证。

早期验收环境为无蓝牙硬件和显示服务的 WSL2。2.2.0 补充了隔离 X11 桌面与 Windows 原生程序验证。真实扫描、配对、RFCOMM 和 OPP 互操作仍需真机验收，并记录设备型号、系统版本与操作步骤。

通用验证入口：

```bash
. ./.toolchain/env.sh
cargo fmt --all --check
cargo clippy -p bt-cli --all-targets -- -D warnings
cargo test -p bt-cli
cargo build -p bt-cli --no-default-features
```

CLI e2e 用例位于 `crates/bt-cli/tests/e2e.rs` 与 `crates/bt-cli/tests/pair_pin.rs`，默认使用临时 `BT_HOME` 与 `BT_BACKEND=mock`。

## 设备

| 编号 | 功能 | 验证方法 | 状态 |
| --- | --- | --- | --- |
| DEV-01 | 扫描设备并展示名称、地址、配对状态 | `bt devices scan --seconds 1 --json`；e2e `devices_scan_reports_devices_and_events` | 契约已验证；真实蓝牙未验证 |
| DEV-02 | 仅已配对过滤 | `bt devices scan --paired-only --json` | 契约已验证 |
| DEV-03 | 设备缓存列表与三种排序 | `bt devices list --json --sort last\\|name\\|favorite`；e2e `devices_list_and_sort` | 契约已验证 |
| DEV-04 | 配对与配对交互 | `bt devices pair <ADDR> --pin <PIN>`；e2e `devices_alias_favorite_and_noninteractive_pair_requires_confirmation`、`pair_pin.rs`；bt-app e2e `pin_pairing_reaches_the_transport_handler`；传输层确认/匹配口令与脱敏单测 | 契约已验证：PIN 经 answer_pin 到传输层；确认类请求非交互或用 `--pin` 均拒绝自动核码，事件 JSON 两处 kind 脱敏；Windows ConfirmPinMatch 与 Linux DisplayYesNo passkey 的确认策略、传参与脱敏由纯函数/单元测试验证；真实 WinRT/BlueZ 配对回调与蓝牙 PIN 未验证 |
| DEV-05 | 收藏与取消收藏 | `bt devices favorite <ADDR> [--unset]` | 契约已验证 |
| DEV-06 | 别名设置与清除 | `bt devices alias <ADDR> [ALIAS...]` | 契约已验证 |
| DEV-07 | 助手通道三态探测与退出码 | `bt devices detect <ADDR>`；e2e `devices_detect_uses_three_state_exit_codes`；单元测试 `detect_maps_three_states_to_exit_codes` | 契约已验证；absent 为单元验证，真实探测未验证 |
| DEV-08 | 打开系统蓝牙设置 | GUI/平台能力，非 CLI 命令 | 入口已接线；无显示环境未验证 |

`--pin` 或 GUI 对话框输入的 PIN 经 bt-api 的 `answer_pin` 传到 bt-app 与 bt-transport；Linux BlueZ 的 RequestPinCode 与 Windows ProvidePin 使用该值，不再固定回填 0000。PIN 不进入日志、记录与 JSON。确认与数字比较类配对只接受用户交互明确同意，非交互环境不会自动接受；Linux `request_confirmation` 传递 passkey，Windows 应用内配对支持 `ConfirmPinMatch` 并复用六位口令对话框和 `answer_prompt`。Unix/Linux 交互 TTY 的 PIN 提示通过 `termios` 关闭回显并在取消/超时/异常退出且未读到完整提示行时先 `tcflush(TCIFLUSH)` 清空半行输入再恢复回显；Windows 交互控制台通过 `GetConsoleMode`/`SetConsoleMode` 关闭 `ENABLE_ECHO_INPUT` 并在取消/超时/异常退出且未读到完整提示行时先 `FlushConsoleInputBuffer` 清空未读控制台输入缓冲再恢复原模式（非控制台管道不改变控制台状态）；唯一输入读取者按 `read()` 返回时刻拦截提示窗口迟到字节，对在途半行打污点并在关闭后清零丢弃，提示内无换行半行遇 EOF 清零丢弃且不提交，半行 PIN 不进入 REPL 命令解析。

## 发送

| 编号 | 功能 | 验证方法 | 状态 |
| --- | --- | --- | --- |
| SND-01 | OPP 单文件发送 | `bt send file <ADDR> <PATH> --json`；e2e `send_file_and_folder_and_zip` | 契约已验证；真实 OPP 未验证 |
| SND-02 | 多文件顺序发送与汇总 | `bt send files <ADDR> <PATH>...`；e2e 同上 | 契约已验证 |
| SND-03 | 文本发送 | `bt send text <ADDR> <TEXT>`；e2e `send_text_returns_jobs_and_summary` | 契约已验证 |
| SND-04 | 文件夹自动打包发送 | `bt send folder <ADDR> <DIR>`；e2e `send_file_and_folder_and_zip`、`send_folder_rejects_zip32_limit_with_unsupported_error` | 契约已验证（引擎打包与 ZIP32 命令级预检）；真实 OPP 发送未验证 |
| SND-05 | 单文件 zip 与列表整体 zip | `bt send file <ADDR> <PATH> --zip`；e2e `send_file_and_folder_and_zip` 校验名称与 pending 清理、`zip_rejects_4gib_source_and_leaves_no_artifact` 校验 4 GiB 上限；e2e `zip_cancel_keeps_payload_and_resume_run_finishes_it` 校验取消保留、续传完成清理与显式取消清理；e2e `send_rejects_user_source_inside_pending` 校验 pending 内源文件被拒绝且不删除；引擎 `enqueue_rejects_user_file_inside_pending`、journal `complete_keeps_payload_when_produced_flag_is_false` 校验显式 provenance，`duplicate_entry_names_are_case_insensitive_within_a_directory`、`folder_zip_sanitizes_windows_illegal_and_control_characters`、`entry_segments_neutralize_windows_reserved_names_and_trailing_separators` 与 `folder_entries_dedupe_after_reserved_and_trailing_cleanup` 校验条目名清洗、保留设备名、尾随点与尾随空格及大小写不敏感去重；`archive_file_name_neutralizes_reserved_and_illegal_names_idempotently` 与 `archive_file_name_bounds_bytes_and_keeps_zip_suffix` 校验批量归档名规避保留设备名、单后缀、清洗后真实后端二次清洗幂等及 110 字节上限；GUI `canceled_zip_job_keeps_payload_for_resume` 校验同一语义，`pending_source_is_rejected_before_packing` 与 `batch_zip_rejects_pending_source` 校验 GUI 在打包前拒绝 pending 源文件；`batch_zip_enqueues_single_produced_item_and_tracks_payload` 校验两个文件加一个文件夹只产生一个 produced 任务、登记 zip 载荷并清空列表及时间戳默认名，`custom_batch_zip_name_is_used_for_all_listed_files` 校验自定义名称用于全部列表文件且不改变归档内容，`real_backend_preserves_zip_suffix_for_reserved_and_existing_extension_names` 校验真实后端链路下 `CON.zip`、`COM1.report`、`FOO.ZIP` 的最终名称与归档内容，`single_zip_keeps_items_added_while_packaging` 与 `batch_zip_keeps_items_added_while_packaging` 校验打包期间新加入的拖放或外部投递项与警告保留及成功后清空名称输入，`batch_zip_folder_root_excludes_pending_subtree` 校验父目录源中的 pending 子树被过滤且不删除，`batch_zip_failure_keeps_items_and_pending_clean` 校验打包失败保留列表、保留名称输入且无残留产物 | 契约已验证（含单文件与列表整体 zip、自定义名称与时间戳默认名、保留设备名与后缀规范化、4 GiB 拒绝、取消保留、条目名清洗、显式 provenance 与终态清理；真实 OPP 未验证） |
| SND-06 | 通道模式 auto/assistant/opp | `--mode`；e2e 校验 assistant 通道与记录 | 契约已验证；真实助手通道未验证 |
| SND-07 | 助手通道探测与发送 | `devices detect` + `send --mode assistant`；bt-app e2e `assistant_send_end_to_end_uses_journal_and_records_completed` | 协议与引擎已用脚本化传输验证；真实 RFCOMM 未验证 |
| SND-08 | 断点续传 | `bt resume list/run/cancel`；e2e `resume_list_run_and_cancel_use_the_real_journal`、`resume_run_recovers_paused_entries_and_prunes_missing_payloads` | 契约已验证：BTJ1 journal 计划、paused 恢复与 abandon 清理；真实断线续传未验证 |
| SND-09 | 顺序队列与逐任务暂停/继续/取消/重试/移除 | 引擎队列单元测试与 GUI 队列页动作 | 已接线；无长传输可验证真实暂停与重试 |
| SND-10 | Ctrl+C 取消发送并保留续传信息 | e2e `cancel_keeps_resume_entry_and_resume_run_finishes_it`、`zip_cancel_keeps_payload_and_resume_run_finishes_it`：脚本化传输取消后 journal 保持 paused、自产 zip 保留，CLI `resume list/run` 可继续并在完成后清理；e2e `cli_sigint_keeps_zip_payload_for_resume` 用真实 CLI 二进制、SIGINT 与停顿链路复现同一路径；引擎单测 `cancel_preserves_paused_journal_entry`、`cancel_keeps_produced_zip_until_journal_terminal_state`、`completed_produced_zip_is_removed_with_journal_entry`；GUI `canceled_zip_job_keeps_payload_for_resume` | 契约已验证（含真实进程 SIGINT）；真实蓝牙长传输未验证 |
| SND-11 | 进度与速率 | `--events` 的 `job_progress`；e2e `send_events_are_ndjson_with_result_line` | 契约已验证 |
| SND-12 | 剪贴板与拖放发起 | GUI 发送页动作与平台剪贴板测试 | 已接线；无显示环境未验证真实剪贴板 |

## 共享剪贴板

| 编号 | 验证场景 | 通过条件 |
| --- | --- | --- |
| CLP-01 | 新旧配置、重启、单方指定、错误地址、未配对和第三台主机接入 | 初始关闭，保存后恢复，只有已配对且互选的双方进入共享 |
| CLP-02 | 连接前复制、双向新复制、有系统变更序号时重复复制、离线修改和重连 | 初次连接与重连都不覆盖本地内容，联机后新复制只写入对端一次。写回后一秒内首个同内容通知按回传处理 |
| CLP-03 | 中文文本、单文件、多文件、空文件、两端大小设置不同 | 允许等于上限，任一端超限弹窗拒传，随后仍能在同一会话复制粘贴 |
| CLP-04 | 传输中改选、停用、中断、接收方再次复制、非法文件名 | 不写入不完整的批次，不覆盖接收期间本机的新复制，不越出缓存目录 |
| CLP-05 | 专页和其他页超限、托盘状态、普通接收并行、独立诊断日志 | 可见的超限提示，进度与简要日志只在专页显示，普通任务、历史和普通落盘日志不增加共享条目；共享诊断写入 `clipboard-logs/` 独立目录，约 1 MiB 轮转三代，只含固定阶段、原因、耗时、角色与数值码，专页可查看并导出，普通日志隔离 |
| CLP-06 | 握手前后状态与未上线失败诊断、恢复及上线后断线 | 握手完成前（未上线）失败通过 `ConnectionIssue(String)` 单独诊断，不发送 `Connected` 或 `Disconnected`；相同原因重复出现合并为一条，恢复联机后清除；只有真正建立连接后的中断才发送 `Disconnected`；原协议 v1 与已配对、互选等共享授权条件不变 |

自动验证入口为 `cargo test --workspace`（含 `bt-platform` 的 X11 target 分类、X11 假会话与纯函数测试）以及定向 `cargo test -p bt-app -p bt-engine clipboard`、`cargo test -p bt-gui -p bt-transport`、`cargo test -p bt-cli` 和 `cargo run -p bt-gui -- --selftest`。双端内存流、MockTransport/pipe_pair、Probe、模拟三态配对查询、真实短超时计时与假剪贴板用于验证应用逻辑；覆盖撤权锁存与立即中断（先中断再写诊断日志）、强校验点强制刷新与数据块边界的新鲜缓存快检/2 秒新鲜度过期退化未知、慢文件/等锁后严格授权与持锁快路径、写回慢授权与慢准备全部前置/锁内先本机核对再快路径授权（有序号核对序号，无序号严格快照且 `Other` 永不判等并拒写）、无序号初读失败首次恢复只建基线不 Offer、临时读取失败保留可信基线与 echo/suppressed 抑制状态、空快照建立基线/接收远端/首次本地复制、Linux 仅 X11/XWayland 且无 DISPLAY 时返回 Unsupported 与 revision None（忽略 WAYLAND_DISPLAY）、Linux bt-platform 依赖隔离不引入 arboard/wl-clipboard-rs、X11 非阻塞有界建连与操作绝对 deadline（假连接验证慢滴流握手总超时、BoundedStream 操作截止、poll 后复核 deadline、Unix/抽象/TCP 路径、DNS 单飞与超时注入、认证单飞有界槽位超时后不再派生新线程并在释放后恢复、显式 XAUTHORITY 失败、持续无关事件流不能绕过等待 deadline、SelectionServer 批次到期后继续排空 x11rb 已缓冲事件且不被持续事件流绕过、排空批次 deadline）、纯语法 DISPLAY 校验零 stat/零连接（不存在的绝对路径与 `unix:0`/`unix:0.0` 等标准 `unix:` 格式被接受且归一化，空值/非法/越界被拒绝）、X11 双向 INCR（接收忽略自身 DELETE 只认 NEW_VALUE、首块 INCR/32 标记校验、宣布数据长度下界校验与结束块不完整拒绝并清理属性、TARGETS 与文本/URI/GNOME/PNG 按期望校验 ATOM/32 或目标类型加 format=8、错误类型/格式拒绝并清理属性、零长度结束、>64MB 拒绝、直接属性非法清理、发送状态机按含 BIG-REQUESTS 额外 4 字节扣除后的 maximum_request_bytes 直写边界与分块、262140/262144/262148/300000 边界与 64 KiB 分块上限、仅响应 DELETE、窗口事件掩码引用计数与 SelectionClear 清理、协议错误回复 NONE）、严格 RFC 8089 本地 file:// 与 GNOME copy/cut 解析、XFixes 观察者注册校验、断连重建与进程全局单调递增序号防归 1（`observer_counts_only_clipboard_xfixes_events_and_rebuilds_after_disconnect`、`observer_revision_stays_monotonic_across_reconnect`）、服务器时间戳要求 `PropertyNotify{state=NEW_VALUE}` 且拒绝零时间戳（`time == 0`，即 `CURRENT_TIME`）、提交线性化/取消/超时类别与 detached 线程回收、Unsupported 上线前零 Connected/零 ConnectionIssue/零 Disconnected 且仅发一条平台 Error、上线后允许既有 Connected 后仅发一条平台 Error 并终止不重连（发送端读取、接收端写回、写回后刷新读取与 current() 均验证，写回仅发 Complete(failed, apply) 且无通用写入失败 Error、无下一轮 Offer/Empty、刷新与 current() 原样透传 Unsupported 并仅收一条平台 Error）、启动 capability 仅纯语法环境检查零 I/O（capability/snapshot/read/write 计数与配置校验先于能力检查、前台能力拦截在创建会话线程与事件队列前返回错误且不发出任何 ShareEvent、不调用 transport 工厂/不打开日志/不撤销旧代、会话线程运行期上线前 Unsupported 才发单条平台 Error 且零 Connected/ConnectionIssue/Disconnected）、GUI 适配层 capability() 委托平台轻量检查与单锁 read_share_content() 映射/错误传播、GUI 平台不支持转非连接 Error 状态并清空连接进度且关闭后不自动重启、非 Unsupported warmup 错误显式展示、X11 TARGETS 严格分类（文件优先读失败不降级文本、仅纯文本 target 读文本、仅 HTML 映射 Other 且不作纯文本外发、无真实非元 target 为 Empty、查询失败为 Err）、混合格式读取失败返回错误而非 Other 且恢复后绝不反向 Offer 旧文本、NUL 文本/路径拒绝且不反向 Offer、相对路径规范化为绝对路径、Linux 文件列表预编码完整 URI/gnome 载荷与缺失路径整体失败、Linux X11 准备前移预启动待提交线程并在核对前读取要求 `NEW_VALUE` 且拒绝零时间戳（`time == 0`，即 `CURRENT_TIME`）的服务器时间戳、夺权使用该时间戳且再次拒绝 0、GetSelectionOwner 非自有窗口按未生效 Busy 失败不标 maybe_applied、X11 取消在发出 SetSelectionOwner 之前于 1 秒清理等待内有界等待工作线程销毁自有窗口后按未生效返回、发出夺权请求或超时/竞态才标记 maybe_applied、未结束线程登记 detached 注册表后续回收、会话撤权/停机取消检查在夺权点阻断发布、失败/取消结果发出前先提交销毁自有窗口请求并 flush 而清理只销毁自有窗口不误清其他所有者、写后复核 echo 抑制、有界 ClipboardActor 池（容量 1 通道与 faulted 拒绝入队、reset/next 超时、故障 actor 摘除后异步回收、`Clipboard::revision()` 仅在同一观察线程内有效且 `ClipboardActorPool` 跨线程持久化三态内容快照锚点 `CrossThreadAnchor::{ColdUnknown, ChangedUnknown, Known(Snapshot)}` 并在每次 Reset / Next / Apply 后存回最新锚点、`sample_stable_state` 回传 `drifted` 漂移证据供所有采样分支先检查、新 actor 线程绝不将旧线程 revision 整数与新线程 `revision()` 比对、`Next` 故障后预算允许时立即重建并探测一次新线程 `revision()`/严格快照，故障恢复探测检出间隙本地新复制时按旧内容快照锚点严格差异作为正常本地变更上报且不重复重放、恢复推迟到 `Apply` 时新线程探测后按锚点 fail-closed 返回 Busy“剪贴板已更新”且底层写入次数为 0、会话保持在线并在下一发送轮次发送本地新内容、模拟 X11 线程局部序号重置的跨线程快照锚点单测覆盖间隙复制上报、未变内容不重放、ColdUnknown 启动锚点拒绝盲目 Apply 与恢复后本地复制不被迟到 Apply 覆写、观察者瞬断/模式切换保留 `pending` 与内容锚点并作废旧序号（`observer_fault_during_next_recheck_does_not_allow_stale_apply_after_reconnect_to_one`、`observer_fault_after_recover_apply_preserves_pending_and_rejects_stale_apply`）、恢复探测与轮询前后稳定序号采样消除漂移与重复 Offer（`recover_next_samples_stable_revision_after_gap_copy_and_does_not_repeat_offer`）、三态跨线程锚点跨线程持久化与 `sample_stable_state` 回传 `drifted` 漂移证据（`unknown_apply_revision_bump_then_lock_none_preserves_change_for_latest_c`、`unknown_switchback_drift_then_stabilize_reports_latest_c_once`、`cold_start_none_then_switchback_three_drifts_reports_stable_c_once`、`unknown_change_survives_actor_timeout_replacement_and_reports_c_once`，覆盖 Apply 写前见序号 2 != 1 后锁内复查见 None 仍升级 `ChangedUnknown` 并拒绝覆写最新 C、切回采样首轮 2 -> 3 漂移次轮 3 -> 3 稳定凭 `drifted` 直接上报 C 恰好一次、冷启动先遇 `None` 后切回三对 `Some` 持续漂移 `Unstable` 保留证据并拒绝抢先 Apply 后稳定上报 C 恰好一次、复制 B 遇 `ObserverLost` 把 `ChangedUnknown` 存回池后快照超时换新 actor 由 `RecoverNext` 上报 C 恰好一次且抢先 `RecoverApply` 拒写 Busy 零写入并保留 `ChangedUnknown`）、初始 `ColdUnknown` 启动锚点下已观测本机变更防吞最新复制与写后 `revision() == None` 立即作废旧序号并以已写快照防远端回声（`unknown_startup_hanging_local_copy_reports_latest_after_recovery_once`、`unknown_startup_drifting_samples_reports_stable_latest_once`、`post_write_revision_none_with_local_copy_invalidates_stale_revision`、`post_write_revision_none_with_read_failure_never_echoes_after_echo_window`，覆盖复查 `ObserverLost` 挂起 `pending` 后再复制 `C` 恰好上报一次且抢先 `Apply` 拒写、首轮 3 次 `Some` 漂移 `Unstable` 后稳定 `C` 恰好上报一次且抢先 `Apply` 拒写、写后 `revision() == None` 且回读为本机新复制 `B` 时 mock 重连归 `1` 旧序号已作废不覆写并正常上报 `B`、写后 `revision() == None` 且回读失败时超过 1 秒回声窗口后以递增序号重连绝不回传远端回声且随后新复制正常上报）、连续挂起达到 MAX_DETACHED_ACTORS=2 时 fail-closed 返回超时不再派生线程且旧线程退出归还后自动恢复、单次 Apply 提交前超时原子撤销返回普通 Timeout 且底层写入次数为 0、越过提交点后超时保留 maybe_applied、旧代卡读取超时后释放代际租约并由新代接管）、固定线程 cache::prune（经 Current 命令读取当前剪贴板、Text/None 清理过期批次、读取失败保守跳过、过期 clip-* 符号链接只删除链接自身且外部目标保留）、慢 `plan_source` 后强制重查禁止 Offer、配对缓存新鲜度过期退化 Unknown 并拦截发送/写回、写后复核与已发布/未发布批次区分、握手累计超时、后台代际串行化/折叠与满队列无阻塞接管、过时等待代接收端立即关闭、非阻塞有界事件队列与终态淘汰优先级、跨轮进度边界、诊断日志完整 UTF-8 行截断与跨轮转文件补换行、配对目标绑定与并发/错答不覆盖、主动配对操作 ID 关联与会话串行、主动配对期间被动/旧操作隔离、同设备同源单槽位冲突拒绝、早取消仅在当前配对预登记窗口 arm 且无活动请求时锁存、窗口绑定目标设备且仅目标设备登记会 disarm 并消费锁存、无关设备登记不消费目标早取消锁存且照常进入 active、存在活动请求时 `Agent1.Cancel` 仅取消活动请求且仅在活动请求包含当前 arm 窗口目标设备时清除目标早取消锁存（取消无关目标设备的活动请求不清目标锁存，含确定性交错单测）、窗口按代际 disarm 并清零未消费锁存、无 arm 窗口的空槽迟到 Cancel 被忽略且不影响下一台设备、早取消锁存在 pending 登记前立即返回且不发 Prompt 不留孤儿提示、取消锁存记录过期与上限清理、应答与取消双就绪时取消严格优先且提交前复核取消令牌、被动入站超时/Agent Cancel 通知自动关闭弹窗、Linux Agent 异步等待 Cancel 解除与事件发布严序、过期应答清理、CLI 错设备/旧操作拒绝与可打断输入、CLI 与 REPL 共用唯一 bt-input 行读取线程并按匹配输入完成交互配对，PromptInputLease 按 floor 只消费提示激活后完整行且预输入命令原位保留给 REPL、输入线程记录 `read()` 返回时刻并在取得 assembly 锁后按该时刻判定归属（实现清零丢弃不晚于最近提示关闭或早于当前提示打开的迟到读取，不分配序号、不进入 REPL；自动化以确定性注入 `ingest_read` 返回时刻与脚本化读取线程验证租约关闭前已返回的迟到块、跨提示半行与提示内 EOF 半行，未在真实终端以并发时序复现提示打开/关闭竞态）、唯一读取者对提示前已有未闭合半行及提示期间在途半行打污点，迟到/污点块无换行时清零暂存字节但保持污点、后续块在遇到 `\n` 或 EOF 前持续清零丢弃同一逻辑行尾段（跨 64 字节分块保持污点，尾段不进入 REPL 也不误作下一提示确认），遇到 `\n` 才闭合污点行并允许后续新命令，关闭后到达的换行/EOF 不分配序号并清零丢弃（含 EOF 路径与半行 PIN 不拼入后续 REPL）、提示内无换行半行遇 EOF 清零丢弃不提交且租约侧收到 Closed、已消费提示行（成功/校验失败/关闭/超时/NotFound/信号取消）永久丢弃并覆写清零、租约析构 retired 区间清理防止 PIN 回流 REPL、Linux 伪终端验证取消时 `tcflush` 清空半行与 ECHO 恢复及 panic 展开恢复（真实 TTY 未人工验收）、REPL 无效命令与解析错误不回显输入 token、REPL 内 `--help`/`-h`/`--version`/`-V` 人类模式正常打印且 `--json` 输出 `repl.help`/`repl.version` 对象、CLI 优先检查截止时间与非阻塞排空 PairPromptClosed/PairResult 且读入输入后、应答前再次检查、关闭/超时绝不批准、`--pin` 到期或提示关闭最终复核不调用 answer_pin、Reject 分支统一处理 NotFound 并先排空事件再映射取消/超时、超长/空 PIN 校验失败先拒绝 pending 再返回固定脱敏错误、人类模式“已提交 PIN”仅在 answer_pin 返回 Ok 后输出、非交互与 --pin 路径不启动多余 stdin 读取线程、后端生命周期锁下 answer_prompt/answer_pin 与超时竞态不返回假成功且 Closed 恰好一次、主动配对成功/失败均先回收残留 pending 并发布 Closed 再发 PairResult、事件源 PairResult.error 固定脱敏且 GUI 配对弹窗在 Closed/Result/NotFound/拒绝路径清空 PIN、错绑定事件不误清、WinRT 限时等待就绪/超时取消/取消信号/错误映射、pending-read/pending_load 单飞复用同一在途 LoadAsync（读超时保留不取消）、跨缓冲长度暂存交付、Cancel 后 500ms 有界清理与取消/致命错误清空状态、剪贴板 await 超时取消单测、已取消流进入阻塞/有界等待时统一返回 `ConnectionAborted`（绝不返回 `Interrupted`）且 `write_all` 仅写一次即失败不重试的防死循环单测在 x86_64-pc-windows-msvc 目标编译检查（未在 Linux 运行或 Windows 真机执行；`windows/clipboard.rs` 空缓冲 `flush` 可能在取消检查前直接返回 `Ok(())`，`windows.rs` 写入/刷新先调用 WinRT `WriteBytes`/`StoreAsync`，底层直接报错时可能返回 `ErrorKind::Other`，两处均非 `Interrupted` 且不触发 `write_all` 重试）；Windows 交叉编译检查范围仅限 `cargo check --target x86_64-pc-windows-msvc -p bt-transport -p bt-platform -p bt-engine`（lib）与 `cargo check --target x86_64-pc-windows-msvc --tests -p bt-transport -p bt-platform`（测试代码），不覆盖 `bt-app` 与 `bt-cli`，不得据此声称 `bt-app` 已通过 MSVC 交叉编译；后端线程创建失败（OS `thread::spawn` 失败）回收残留 pending 后返回错误且不发出 PairResult 尚无专项注入测试，仅由代码审查覆盖；Windows PairingRequested 活动令牌清理与取消回调同样尚无自动化注入测试（仅代码审查覆盖）；CLI 错设备拒绝与 PIN 脱敏、相对缓存根路径在用批次保护、缓存符号链接不跟随删除缓存外目录且过期 clip-* 链接安全移除、Linux 剪贴板 D-Bus 每次调用 1.5 秒超时上限及多段查询/地址回退各阶段共享单一截止；Windows 身份解析与复合 ID 校验、确认策略、保护级别、DROPFILES/UTF-16 严格解析与快照格式判定、Windows 剪贴板负载编码、写前检查/占用重试/写后复核分离等平台相关逻辑中可在 Linux 运行的部分抽成纯函数测试（例如 `bt-gui/src/clipboard.rs` 的 GUI 适配层相对路径准备测试带 `#[cfg(not(target_os = "linux"))]`，在 Linux 不编译，Linux 相对路径规范化由 `bt-platform` 纯函数测试覆盖）。自动测试不覆盖真实蓝牙拨号/监听角色互换、真实链路安全等级、双向配对撤权与多设备取消、BlueZ 错设备与早取消真实交互、WinRT 系统调用与真机停用/重启、并发取消时序/OPP 并行、真实 X11/XWayland 桌面双向 INCR/事件积压/XFixes 故障恢复/观察者断连/非阻塞建连、真实桌面剪贴板、真实 Unix TTY 与 Windows 控制台的半行取消/回显恢复、双端 actor 故障间隙/恢复后重连、Windows 真机剪贴板写回与缓存日志，这些项目需按下方真机清单验证。仅在隔离的 Xvfb 显示器中可运行 `BT_TEST_XVFB="$DISPLAY" cargo test -p bt-platform isolated_x11_copy_and_paste -- --ignored`，该项测试会写入虚拟桌面的剪贴板且不再改动 `WAYLAND_DISPLAY`。

共享剪贴板真机验证清单（需 Windows 与 Linux 各一台，记录系统版本、蓝牙芯片与设备名称，不复述地址）：

1. 两系统互换拨号/监听角色：Linux 地址较小与 Windows 地址较小各跑一轮，确认独立监听、双向新复制、文件管理器粘贴和重连不补发；普通 OPP 接收/发送（含 250ms 轮询读超时复用单飞 `pending_read`/`pending_load`）与共享剪贴板并行运行，确认剪贴板专用 SDP 超时与监听不影响普通 OPP 连接与传输。
2. 安全等级：确认连接满足认证加密（Windows 双向 `BluetoothEncryptionWithAuthentication`，Linux 拨号 `BT_SECURITY_HIGH`）；核对 Linux 监听侧 BlueZ Profile1 拒绝低于 `MEDIUM` 的连接以及实际链路安全等级，不能把监听继承等级当作实际等级；旧配对未启用认证加密时应出现“在系统蓝牙设置中核对配对码并重新配对”的引导，不得静默降级。
3. 应用内配对与错设备：Windows `ConfirmPinMatch` 与 Linux `DisplayYesNo` 的 `request_confirmation` 均弹出六位口令确认，只有用户明确点击允许才接受，拒绝或超时不接受；PIN 请求必须支持明确拒绝；CLI/GUI 发起的配对绑定目标设备与内部 operation，系统配对请求指向其他设备时（包括错设备请求先于目标到达）必须拒绝且不得串答 PIN，并发配对请求与错编号/错类型应答不得覆盖悬挂请求；同一时间只允许一个主动配对操作，迟到旧操作的 `PairResult` 不得清除新的提示或目标；主动配对期间到达的同设备被动请求或旧操作请求被直接拒绝且不影响主动目标与弹窗；BlueZ Agent 先按唯一请求令牌登记取消表再执行；每次主动配对的预登记窗口在发起 BlueZ `Pair` 前 arm 并绑定目标设备，窗口内无活动请求时到达的早取消锁存且只作用于当前配对、不发 PairPrompt、不留超时孤儿提示，仅目标设备登记在同一临界区 disarm 并消费早取消锁存，无关设备登记不消费也不清空目标窗口且照常进入 active，请求登记或配对结束/失败/panic/超时退出时按代际 disarm 并清零未消费锁存，无 arm 窗口的空槽迟到 Cancel 被忽略且不取消下一台设备的新配对，取消锁存记录有界清理；应答与取消双就绪时取消严格优先，拿到应答提交前再次核查取消令牌，一旦取消绝不接受；后端事件发布严格保证 Prompt 先于 Closed；BlueZ Agent 协议不携带主动/被动来源字段，同设备并发主动与被动请求只能由单操作令牌与单 pending 槽位串行拒绝，不夸大为协议层字段；CLI 与 REPL 共用唯一输入读取者，等待期间配对输入事件或取消/超时可立即打断且不被 stdin 卡死，配对循环在消费输入前先检查截止时间并排空已到达的 PairPromptClosed/PairResult，拿到输入后、发送应答前再次排空与检查截止，立即回复（含 --pin）与交互回复提交前都执行同一最终核查；已关闭或超时绝不批准并拒绝挂起请求，--pin 到期或提示关闭时绝不调用 answer_pin；提示激活前的预输入命令原位保留给 REPL；唯一输入读取者按块增量读取并逐字节组行并记录 `read()` 返回时刻，返回时刻不晚于最近提示租约关闭或早于当前提示打开时整块读取清零丢弃（不分配序号、不进入 REPL）；对提示激活前已存在的未闭合半行及提示激活期间开始的在途半行打污点，租约关闭后到达的换行或 EOF 不分配序号、原地清零丢弃，提示内无换行半行遇 EOF 清零丢弃且不提交任何行（租约侧收到 Closed），提示激活后消费的完整行（含最终校验失败、提示关闭、截止时间到达、应答 NotFound 与 Reject NotFound）永久丢弃并覆写清零，租约析构将 `[floor, next_seq)` 登记 retired 区间回收未消费行，结束或取消后 REPL 仍能读到之前预输入的命令且半行 PIN 不会跨关闭进入 REPL 解析；Unix/Linux 交互终端 PIN 提示期间通过 `termios` 关闭 `ECHO`，取消/超时/异常退出且未读到完整提示行时先 `tcflush(TCIFLUSH)` 清空输入缓冲再恢复原始 termios 与回显，读到完整提示行时仅恢复回显；Windows 交互控制台通过 `GetConsoleMode`/`SetConsoleMode` 关闭 `ENABLE_ECHO_INPUT`，取消/超时/异常退出且未读到完整提示行时先 `FlushConsoleInputBuffer` 清空未读控制台输入缓冲再恢复原模式，读到完整提示行时仅恢复模式；非控制台管道/重定向与 Unix 非 TTY 跳过模式切换与缓冲清空；REPL 内 `--help`/`-h`/`--version`/`-V` 正常打印或输出 `repl.help`/`repl.version` 对象而非解析错误；非 REPL 仅在真正需要交互输入时按需启动 stdin 读取线程；任何 PIN 输入校验失败（如空、超长或解析拒绝）先对挂起请求调用 answer_prompt(false) 拒绝再返回固定脱敏错误，不回显原文；人类模式“已提交 PIN，长度 N 位”仅在 answer_pin 返回 Ok 后输出；Reject 分支的 NotFound/Canceled 统一先排空配对事件再映射为取消或超时；Windows PairingRequested 拒绝路径不调用 Accept 并触发取消回调（该回调尚无自动化注入测试，需真机核对）；若后端线程创建失败则先回收残留提示并直接返回错误、不发布 PairResult（无自动化注入测试，代码审查覆盖）；WinRT 配对、取消配对、设备/地址查询、SDP、服务启动、连接与流写/刷新在并发请求、超时或取消信号下均通过限时等待调用 `Cancel()` 并清理令牌与资源，不再无限等待或 join；RFCOMM 流读（含普通 OPP 250ms 轮询与共享剪贴板流读）采用单飞 `pending_read`/`pending_load` 复用同一在途 `LoadAsync`，读超时保留在途读取而不取消，关闭/`Drop`/显式取消时调用 `Cancel()` 并做至多 500ms 有界清理；Linux 剪贴板会话不得重复注册配对 Agent；
4. 旧版配对与撤权：使用未认证加密的旧配对、系统撤权或在会话中取消配对，确认握手开始前、握手后、每轮发送开始前、完成 `plan_source` 后发送 Offer 前、收到 Allow/ManifestOk 后与写回准备前执行强制查询并等待结果，不能沿用旧 `Paired` 缓存；数据块边界使用新鲜缓存快检：仅缓存确认时间不超过 2 秒且在 `Paired` 状态时直接通过，缓存过期或出现 `Unknown` 才在 `PAIR_UNKNOWN_DEADLINE` 内强制刷新，明确未配对立即锁存并中止；查询失败显示为未知并限时重试，不当作已撤权；剪贴板专用 Linux D-Bus 每次调用（建连、适配器枚举/地址读取、Profile 注册/注销、配对查询、入站配对查询）各有 1.5 秒超时上限，`query_paired` 的枚举与 `Paired` 属性读取、适配器地址读取与回退枚举等多阶段各自共享本阶段同一截止时间，挂起时限时失败并在预算内释放旧代，不承诺整代共享单一 1.5 秒总预算；已配对缓存超过 2 秒新鲜度上限仍未获新确认时自动退化为未知并拦截发送/写回；撤权结果一旦观测到立即锁存并先中断活动流、再写诊断日志，后续 true 结果不得覆盖，周期中断不等待额外窗口。
5. 断连与超时：连接后关闭对端蓝牙/应用、拔插适配器、制造长时停顿，确认按 SDP 5s、拨号 8s、握手 10s（多步共享累计截止时间）、读 20s、写 15s、空闲 30s 的超时预算收敛，写超时不重发，半帧偏移不导致后续帧错位；双端分别制造读取/写入/空闲超时与短暂断连，确认两端均在预算内收敛、重连后重新建立基线且不补发离线旧内容。
6. 长传、慢 I/O 与并发复制：传输大文本/多文件期间在本机继续复制、制造慢 `plan_source`、慢文件读取或剪贴板锁等待并在期间切换为未知或撤权，确认只发送最新快照、不覆盖本地新复制、未知时暂停而不发送 Offer/数据/写回、撤权立即中止；慢授权与慢准备（路径规范化/绝对化）在锁外完成后，进入写锁先核对本机未变更再快路径授权，外部更新（含无序号平台）被拒绝覆盖；无序号初读失败与临时读取失败绝不把旧内容补发为 Offer，首次恢复只建基线，临时失败保留原基线与 echo/suppressed 抑制状态；无序号 `Empty -> 图片/其他` 与 `其他 -> 其他` 均因 `Other` 不确定而拒写；文件 target 读取失败/超时直接返回错误绝不降级读纯文本，混合格式读取失败返回错误而不降级为 `Other`，仅 HTML 等富文本映射为 `Other` 且不作纯文本外发，恢复后绝不反向 Offer 旧文本；Linux 仅在 X11/XWayland 下运行剪贴板，无 X11 `DISPLAY` 或 `DISPLAY` 语法非法（忽略 `WAYLAND_DISPLAY`）时读写、准备与快照探测返回 Unsupported 且 `revision()` 为 None；Linux bt-platform 不依赖 arboard 或 wl-clipboard-rs；启动只做轻量 capability 检查（不读剪贴板内容），真实基线在后台固定观察线程经有界 actor 执行，X11 连接为真非阻塞有界建连且建连/认证/握手共享绝对 deadline，X11/XWayland 双向 INCR（接收只认 NEW_VALUE、首块 INCR/32 标记作为宣布数据长度下界并校验 64 MiB 上限、结束块累计长度严格小于宣布下界报不完整并清理属性，后续块与直接属性校验 TARGETS 为 ATOM/format=32 且 4 字节对齐、文本/URI/GNOME/PNG 类型与 format=8，错误块清理属性；批次到期后继续排空 x11rb 已缓冲事件避免搁置 SelectionRequest/SelectionClear、BoundedStream 截止后 read 返回 WouldBlock 不丢已解析事件；发送在含 BIG-REQUESTS 额外 4 字节扣除的线上长度与 maximum_request_bytes 边界内直写或分块、仅响应 DELETE、零长度结束、16 并发上限与 SelectionClear 清理）、严格 RFC 8089 本地 file:// 与 GNOME copy/cut 解析、XFixes 观察校验、断连重建与进程全局单调递增序号（重建永不归 1）、服务器时间戳要求 `PropertyNotify{state=NEW_VALUE}` 且拒绝零时间戳（`time == 0`，即 `CURRENT_TIME`）后条件夺权与提交线性化（失败/取消结果发送前提交销毁自有窗口请求并 flush）；前台 capability() 拦截不创建会话线程、不发任何 ShareEvent；会话线程运行期上线前 Unsupported 零 Connected 直接失败，上线后 Unsupported 允许既有 Connected 后只发一条平台 Error 终止且不重连，写回及写后刷新/current() 的 Unsupported 均原样透传且无通用写入失败错误；有界 ClipboardActor 池在超时后置 faulted 并异步分离回收，`Clipboard::revision()` 仅在同一观察线程内有效，`ClipboardActorPool` 在每一次 Reset / Next（含返回 `Ok(None)` 的 `ObserverLost` / `Unstable`）/ Apply（含 Busy 拒写与故障恢复冲突）后都把最新的三态内容快照锚点 `CrossThreadAnchor::{ColdUnknown, ChangedUnknown, Known(Snapshot)}` 持久存回池中，新 actor 线程绝不将旧线程 `revision` 整数与新线程 `revision()` 比对；恢复探测在新线程先 `capability()` 再于 `PUBLICATION` 锁内读取新线程 `revision()` 与严格 `snapshot()`，仅非冲突恢复（`ColdUnknown` 未漂移重建冷基线、`Known` 未变或 `ChangedUnknown` 读到稳定当前快照）才把新 `Watch` 与池锚点重锚为 `Known(current_snapshot)`，`RecoverApply` 发生冲突时保留故障前旧锚点 `old_anchor`，不改写为 `Known(current_snapshot)`；观察者短暂返回 `None` 或有序号/无序号模式切换时立即作废旧序号并保留 `pending` 与最后可信内容锚点；仅 `RecoverNext`、`RecoverApply` 与 `Watch::next` 的序号变化/切回读取使用最多 3 次有界稳定采样（读序号→严格快照→复查序号，任一侧 `None` 转无序号态），`sample_stable_state` 返回结构体并回传 `drifted` 漂移证据（1..=3 次采样中任一次出现 `Some(a)` 与 `Some(b)` 且 `a != b` 即置真，即使随后稳定或失联也不丢失），各调用分支拿到结果的第一步即检查 `drifted` 为真便立刻把 `ColdUnknown` 升级为 `ChangedUnknown`；`RecoverNext`/`RecoverApply` 遇持续漂移返回 `Busy("剪贴板已更新")` 延迟下一轮，普通 `Watch::next` 遇持续漂移（`Unstable`）则作废旧序号并返回 `Ok(None)` 延迟到下一轮探测；普通 `Apply`（`apply_cancellable`）不走三次采样，`pending.is_some()` 或锚点为 `ChangedUnknown` 时一律先 fail-closed 返回 `Busy("剪贴板已更新")` 零写入；有序号时锁外预检与锁内复核都核对当前序号与 `expected_rev`，观测到不等（即使锁内复查观察者失联返回 `None`）即刻把 `ColdUnknown` 升级为 `ChangedUnknown`、立即作废 `self.revision = None`、fail-closed 返回 `Busy("剪贴板已更新")` 零写入并把最新锚点回传池保存；无序号时读取严格快照按基线拒写 `Other`；写后回读遇 `Unsupported` 时同步清 `self.revision = None`；有序号模式一旦观测到序号相对初始基线变化（含复查 `ObserverLost` 挂起 `pending` 或连续漂移 `Unstable` 清序号）或切回采样出现 `Some` 序号漂移（`drifted`）即保留已观测本机变更事实（无旧快照时由 `ColdUnknown` 升级为 `ChangedUnknown`），恢复或切回有序号/无序号分支读到稳定可共享快照 `C` 时以稳定 `(rev, Known(C))` 重锚并恰好上报一次（`Empty`/`Other` 重锚后不上报），上报前抢先 `Apply` 因 `pending` 或 `ChangedUnknown` fail-closed 返回 `Busy("剪贴板已更新")` 零写入，仅真正冷启动从未观测到变更的 `ColdUnknown` 锚点仍把首次稳定快照当基线不上报；写回成功后若 `revision() == None` 立即作废旧序号（绝不保留写前旧序号）并以已写内容快照 `Known(written)` 重锚，回读一致或回读失败均不会把刚写入的远端内容反向回传（即使超过 1 秒回声窗口后以更大递增序号重连），回读为不同本机新内容时保留已观测变更与 `pending` 保护供下轮上报并拒绝抢先 `Apply` 覆写，消除漂移、重复 Offer 与远端回声。时序一（故障恢复探测时检出的间隙本地新复制）：`Next` 故障后预算允许立即重建并探测一次，旧锚点 `Known` 与当前严格快照不等且为文本/文件时作为正常本地变更上报（Offer）且不重复重放，未变时不重复外发（即使旧线程序号大于新线程从 1 重置的序号）；旧锚点 `ColdUnknown`（本次恢复采样未见漂移）只重锚为 `Known(current_snapshot)` 不盲目外发离线旧内容，遇 `RecoverApply` fail-closed 返回 `Busy("剪贴板已更新")` 并保留 `ColdUnknown` 不盲目覆写；旧锚点 `ChangedUnknown` 采样到稳定可共享快照时重锚为 `Known(current_snapshot)` 并恰好上报一次，稳定为 `Empty`/`Other` 时仍重锚为 `Known(current_snapshot)` 但不上报，遇 `ObserverLost`/`Unstable` 继续保持 `ChangedUnknown`；恢复推迟到 `Apply` 成为新线程首操作时，`RecoverApply` 对 `ChangedUnknown` 一律 fail-closed 返回 `Busy("剪贴板已更新")` 零写入并保留 `ChangedUnknown`（不改写为 `Known(current_snapshot)` 并把可共享当前快照存入 `pending` 待下轮 `Next` 上报），对 `Known(old_snap)` 只比较旧内容快照锚点与新线程严格快照（`Other` 永不判等），冲突时保留故障前旧锚点 `old_anchor`、拒写并 fail-closed 返回 `Busy("剪贴板已更新")` 且不触达底层写入（传输收尾为失败 Complete 并报告“剪贴板更新冲突”，会话保持在线），可共享间隙内容由新 `Watch` 的一次性 `pending` 在后续 `Next` 上报，本地未变化则正常写入并更新锚点。时序二（恢复探测完成之后、远端 `Apply` 之前的新本地复制）：新线程已按自身 `revision`/严格快照重锚，随后本地复制推进新线程序号或改变快照，`Apply` 写前核对按新线程已重锚基线拦截并返回 Busy 零写入，下一轮 `Next` 正常上报该新本地复制；detached 线程达到上限 2 时 fail-closed 超时且不再派生线程并保留当前锚点，旧线程退出归还后下一次操作自动恢复，阻塞读取不再永久占住代际租约；GUI warmup/启动共享明确显示平台不支持；含内嵌 NUL 的文本/文件路径在写前拒绝且不得把截断内容反向 Offer；即使 `BT_HOME` 为相对路径，写入平台剪贴板的文件也必须是绝对路径，旧批次清理比较绝对规范化路径且不误删在用批次；Linux 文件列表完整预编码 URI/gnome 载荷，任一文件缺失在准备阶段整体失败且提交阶段不再做文件 I/O 或二次 canonicalize，X11 准备阶段预启动待提交线程、读取核对前服务器时间戳并接入会话撤权/停机取消检查，夺权点前再次校验取消与快路径授权，以该服务器时间戳条件夺权且 GetSelectionOwner 非自有窗口时按未生效 Busy 失败不标 maybe_applied，取消在发出 SetSelectionOwner 之前有界等待工作线程销毁自有窗口后按未生效返回，发出后或无法证明未发出的竞态/超时才标记 maybe_applied，失败/取消结果发送前先销毁自有窗口，超时/取消清理只销毁自有窗口不误清其他所有者；接收失败不保留不完整批次，写回前拒绝的失败批次清理，写入后复核失败保留已可能公布的批次且不重复写入、不误发成功 Complete，且相同内容不反向 Offer、不同新复制仍正常 Offer；在用缓存不被 24 小时清理删除，缓存清理经固定观察线程读取当前剪贴板（Files 保护在用路径、Text/None 清理过期批次、读取失败保守跳过），过期 `clip-*` 符号链接只移除链接本身绝不跟随删除缓存外目录；X11 预建资源在核对失败时直接清理不夺权，已发出夺权请求或不确定是否生效的超时/取消失败标记可能已提交并仅销毁自有窗口。
7. 并行与日志：与普通接收及普通 OPP 发送/接收并行运行，确认普通任务、记录、普通日志无共享条目；共享专页能查看并导出独立诊断日志，异常大日志读取有界且在 3 MiB 上限处按完整 UTF-8 行截断，不出现残缺字符或半截行；拼接多个轮转文件时若前一文件缺少尾换行，边界必须显式补换行并计入上限，禁止跨文件粘连成一行；日志中不出现地址、路径、口令、原始错误文本或剪贴板/文件内容；日志包含写后复核失败原因；Linux 上制造外部进程并发复制确认不被共享写回覆盖。
8. Windows 真实剪贴板写回与普通复制回归：在 Windows 真机确认共享文本/多文件写回使用有效隐藏所有者窗口完成锁外 payload/HGLOBAL/窗口准备→OpenClipboard(hwnd)→锁内按序号或（无序号时）严格快照核对本机未变更与快路径授权→EmptyClipboard→SetClipboardData→CloseClipboard；具备系统变更序号（`revision().is_some()`）的平台（Windows 与同线程 Linux X11）在空闲观察线程轮询时仅比较序号，序号未变不读取正文或快照，序号变化后才读取内容/严格快照；无序号平台每轮读取严格快照并与基线比对。远端 `Apply` 写回前的核对按 `session.rs` 的 `snapshot_needed = revision.is_none()`（基线 `fdeb5b8` 第 1018 行，合流后位于 `Watch::apply_cancellable`）与 `bt-platform/src/clipboard.rs` `commit_once`（第 457 行 `if snapshot_needed`）分支执行：有序号平台核对当前平台序号与会话基线序号，序号变化即冲突零写入；无序号平台读取严格快照并拒绝 `Other`（不可判等格式）；跨线程恢复的 `RecoverApply` 对任何平台都先探测新线程严格快照并以锚点比对。图片、富文本、其他格式或损坏 DROPFILES/文本快照返回 `Other`，读取失败返回错误而非空/Other，纯空剪贴板（CountClipboardFormats=0 且 GetLastError=0）才为 `Empty`；有序号平台观测到 `Other` 不将其作为文本/文件外发，无序号写前核对与跨线程恢复探测中 `Other` 永不判等并拒绝覆盖；文本或文件路径含 NUL 写前拒绝，相对路径写为绝对路径；Linux 仅支持 X11/XWayland，无 X11 `DISPLAY` 或纯 Wayland 无 XWayland（含 DISPLAY 语法非法）时读写、准备与快照探测返回 Unsupported 且 `revision()` 为 None，前台能力检查仅做零 stat/零连接的纯语法校验（支持并归一化 `unix:0`/`unix:0.0` 等标准本地格式与绝对路径可选 `.screen`）且拦截失败不发出 ShareEvent，X11 未知格式识别为 Other，文件/纯文本目标存在但读取失败返回错误，X11 文件写入在准备阶段预建连接/窗口/原子/载荷/服务器时间戳与待提交线程并有界超时（`SelectionServer` 排空批次到期后先继续排空 x11rb 已缓冲事件再回 fd 等待，`BoundedStream::read` 截止后返回 `WouldBlock`），使用核对前取得且拒绝零时间戳的服务器时间戳条件夺权并在失败/取消结果前先销毁自有窗口，取消发生在发出夺权请求之前在有界等待内等待销毁后按未生效返回，清理只销毁自有窗口；写前失败保证需区分阶段：OpenClipboard 占用、锁内快照读取失败或授权/本机核对失败发生在 EmptyClipboard 之前，可保留原剪贴板；EmptyClipboard 成功后会清空原内容，随后 SetClipboardData 失败无法恢复原剪贴板；SetClipboardData 成功后内存归系统，复核失败不回滚、不重写并保留已写入批次，未转交系统的 HGLOBAL 与隐藏窗口走释放路径；Windows 共享剪贴板流读使用单飞 `pending_read`/`pending_load`，读超时保留在途 `LoadAsync` 而不取消，仅在关闭、`Drop` 或显式取消时调用 `Cancel()` 并在至多 500ms 内清理，停机/撤权/取消后的流在进入阻塞/有界等待时统一返回 `ConnectionAborted`（绝不返回 `Interrupted`），避免 `wire.rs` 的 `write_all` 无限重试阻塞新代；`windows/clipboard.rs` 空缓冲 `flush` 可能在取消检查前直接返回 `Ok(())`，`windows.rs` 写入/刷新先调用 WinRT `WriteBytes`/`StoreAsync`，底层直接报错时可能返回 `ErrorKind::Other`，两处均非 `Interrupted` 且不触发 `write_all` 重试；Windows 交互控制台 PIN 提示退出时确认取消路径 `FlushConsoleInputBuffer` 清空半行并恢复 `ENABLE_ECHO_INPUT`；普通 `SystemClipboard::set` 文本与文件复制在 Windows 与 X11/XWayland 下验证正常，粘贴结果一致。
9. 代际重启与事件队列：慢注销/注销失败场景切换共享设置或主机时，确认调用线程立即返回、旧代完成中断/注销/退出后新代才注册监听或拨号、等待期间多次更新只启动最新一代，且新代日志只在取得租约后写入；事件发送路径有界且非阻塞，界面完全停止消费时协议线程仍能发送 Empty、失败 Complete 并推进下一轮；队满优先淘汰最旧非终态，其次淘汰最旧事件并保留最新关键/终态，内存严格有界；旧 `Sharing` 未释放且不消费时新代可正常接管，所有退出路径（包括被折叠跳过的等待代）都关闭事件队列，旧接收端 `recv` 立即结束不永久挂起；高频进度/连接问题事件不无限堆积，跨轮/不同方向进度不被错误覆盖。

以上真机清单中的 Linux X11/XWayland 双向 INCR（含 `TARGETS` ATOM/32、宣布数据长度下界校验与 BIG-REQUESTS 边界）、事件积压排空与 `BoundedStream` 截止行为、非阻塞建连绝对 deadline 与有界认证槽位、XFixes 观察者断连重建与进程全局单调递增序号（重建永不归 1）、严格 URI/GNOME 解析、纯语法 `DISPLAY` 归一化（含 `unix:0`/`unix:0.0` 与 launchd 冒号路径）、纯 Wayland 无 DISPLAY、Linux 交互 TTY 与 Windows 控制台的半行 PIN 取消/EOF 不提交/回显恢复、双向配对撤权与多设备取消（含 BlueZ 错设备拒绝、按目标设备匹配早取消/空槽迟到取消、活动请求取消不清无关目标早取消锁存、双向安全与撤权）、缓存过期符号链接清理、双端 actor 故障后跨线程快照锚点恢复与间隙/恢复后本地复制保护/超时重连、观察者瞬断/模式切换保留 `pending` 与内容锚点及稳定序号采样防重复 Offer、Windows 真机剪贴板写回与缓存日志，以及 Windows WinRT 停用/重启、并发/超时取消回调与普通 OPP 并行尚未在真机或真实终端完成人工验收，当前只有单元测试、假连接、伪终端与 Windows 目标交叉编译检查覆盖（`x86_64-pc-windows-msvc` 仅检查 `bt-transport`/`bt-platform`/`bt-engine` lib 与 `bt-transport`/`bt-platform` tests，不覆盖 `bt-app` 与 `bt-cli`；后端配对线程创建失败与 Windows PairingRequested 令牌清理无自动化注入测试，仅代码审查覆盖）。

2.2.0 本地验证中，两个独立 Xvfb 桌面通过模拟连接完成了跨进程中文与表情同步、反向多文件粘贴、空文件接收、超限 1 字节拒传和同一会话后续同步。Windows 原生运行了应用、引擎、传输和图形界面的单元测试。蓝牙设备之间的无线链路未在这两组测试中覆盖。

## 接收

| 编号 | 功能 | 验证方法 | 状态 |
| --- | --- | --- | --- |
| RCV-01 | 接收服务启停与目录配置 | `bt recv --dir <DIR> --json`；e2e `btrecv_without_args_listens_and_stops_cleanly` | 契约已验证；真实接收未验证 |
| RCV-02 | Ctrl+C 干净退出 0 | 同上，SIGINT 后断言退出码 0 与 `stopped=true` | 已验证 |
| RCV-03 | 接收前询问 | `--ask`/`--no-ask`；非交互默认拒绝并提示 | 未验证（mock 无真实传输，需真机） |
| RCV-04 | 单次接收后退出 | `--once` | 契约已接；mock 无传输，未验证 |
| RCV-05 | SHA-256 校验、重名处理、半成品清理 | 引擎接收单元测试与 bt-app 接收 e2e | 引擎路径已验证；真实链路未验证 |
| RCV-06 | btrecv 无参数直接监听 | `btrecv`；SIGINT 测试 | 已验证（旧版缺陷已修复） |
| RCV-07 | btrecv 帮助与版本 | `btrecv --help`、`btrecv --version`；e2e `btrecv_help_and_version` | 已验证 |

## 记录与导出

| 编号 | 功能 | 验证方法 | 状态 |
| --- | --- | --- | --- |
| REC-01 | 记录列表 | `bt records list --json`；e2e `records_export_and_stats_flow_in_one_session` | 契约已验证 |
| REC-02 | 方向、类型、状态、对端、关键词筛选与分页 | `--direction/--type/--status/--peer/--search/--limit/--offset`；e2e `records_filters_and_missing_delete` | 契约已验证 |
| REC-03 | 单条删除与不存在提示 | `bt records delete <ID>`；退出 5 | 契约已验证 |
| REC-04 | 清空与数量准确 | `bt records clear --yes`；缺少 --yes 退出 2 | 契约已验证 |
| REC-05 | 统计 | `bt records stats --json` | 契约已验证 |
| REC-06 | CSV/JSONL 导出 | `bt export csv|jsonl <OUT> --json`；e2e 校验 CSV 表头与行数 | 契约已验证；真实大库未验证 |
| REC-07 | 记录复制计划 | bt-api copy_plan 与 bt-platform 剪贴板执行 | 单元测试已验证计划生成；真实剪贴板未验证 |
| REC-08 | 记录与 GUI 共享 | 同一 bt-app 后端与数据目录；GUI selftest 读取 MockBackend 记录 | 结构已验证；真实持久化共享未在窗口环境验证 |

## 配置与数据

| 编号 | 功能 | 验证方法 | 状态 |
| --- | --- | --- | --- |
| CFG-01 | 14 项配置查看与修改 | `bt config list/get/set`；e2e `config_flow_reports_effective_values` | 契约已验证 |
| CFG-02 | 越界值归一化 | `config set opp_chunk_size 999999` 后实际值 65023 | 已验证 |
| CFG-03 | OPP 认证密码只从 stdin/TTY 读取且不回显 | e2e `password_never_appears_in_argv_like_output_or_json` | 已验证 |
| CFG-04 | 密码不进配置文件 | 真实后端设置密码后检查：`auth.token` 权限 0600、`config.toml` 不含密码 | 已验证（2026-11-27 本机） |
| CFG-05 | 设置持久化 | 真实后端 `config set mode opp` 后新进程 `config get mode` 返回 opp，配置文件只含非默认值 | 已验证 |
| CFG-06 | 行为设置：开机自启、完成通知、关闭时最小化到托盘 | GUI 设置页行为分组与 `bt config set notify_enabled/close_to_tray`；GUI 单元测试与 selftest 校验两个开关渲染、保存后立即生效与恢复默认值 | 渲染、保存与默认值已验证；系统通知实际弹出与关闭窗口托盘行为待真机验证 |
| DAT-01 | 迁移旧 .NET 数据 | `bt migrate [--from DIR] --json`；e2e `migrate_reports_warnings_for_missing_legacy_root`；真实后端空目录返回 0 与警告，缺失目录返回 5 与可操作提示 | 部分验证：空/缺失目录已验证；带旧数据的真实迁移未验证（无旧数据样本） |
| DAT-02 | 日志落盘与级别 | bt-gui LogStore 单元测试与 GUI selftest；CLI 日志走 stderr | 日志落盘已验证；CLI 不污染 --json |

## 自检、平台与打包

| 编号 | 功能 | 验证方法 | 状态 |
| --- | --- | --- | --- |
| SYS-01 | 无硬件自检 | `bt selftest --json`；e2e `selftest_reports_checks`；真实后端无 BlueZ 时 transport/engine 标记 `skipped=true` | 已验证：mock 与真实后端均退出 0 |
| SYS-02 | 单实例与外部收件箱 | bt-platform 单元测试；e2e `second_instance_forwards_message_to_primary`；`single_instance_busy_maps_to_exit_3` 校验占用映射 3；`gui_error_hint_follows_error_kind` 校验 busy hint | 单实例与载荷转发已验证；无显示环境未验证窗口激活 |
| SYS-03 | 托盘、通知、通知点击 | bt-platform 托盘与通知单元测试 | 调用路径已验证；无托盘宿主与通知守护进程，未验证实际显示 |
| SYS-04 | Windows 资源管理器集成 | NSIS 脚本静态检查 | 脚本覆盖注册表项；无 Windows 运行环境，未验证 |
| SYS-05 | Linux 桌面集成 | .desktop、AppRun 与打包脚本静态检查 | 文件存在且脚本可重复执行；未在桌面环境验证 |
| SYS-06 | GUI 页面与交互 | 设备、发送、队列、接收、记录、日志、设置；接收清空列表、队列清空已完成、日志清屏；底部状态栏 10 个固定名称指示灯与悬停状态说明、常驻状态与最近消息、版本；批量 zip 按钮右侧压缩包名输入框 | 页面状态与动作已接线；无头测试覆盖三个清空按钮的渲染与空列表禁用态、状态栏状态切换前后标签与渲染位置不变、10 个指示灯探针与消息生命周期探针、接收仅真正失败时红灯且拒绝与取消保持中性、成功后恢复、中性灯白色填充加深色描边、打包期间列表编辑与压缩包名输入禁用、自定义与时间戳默认名入队、消息关闭按钮与顶部提示条移除；Xvfb + Mock 后端实际窗口操作验证自定义名 `project-delivery` 生成 `project-delivery.zip`、留空生成带时间戳默认名及底栏固定名称；真实蓝牙与真实桌面未验证 |
| SYS-07 | GUI selftest | `cargo run -p bt-gui -- --selftest` | 已验证：正常路径固定 24 项检查退出 0（含 `contract`、`backend`、`devices`、`events`、`jobs`、`records`、`receive`、`pages`、`settings_behavior`、`dialogs`、`font`、`config`、`inbox`、`zip`、`pin`、`log`、`gui_zip`、`status_bar`、`clipboard`、`batch_zip`、`send_guard`、`status_dot`、`notice_lifecycle`、`receive_lamp`），其中 `contract` 输出契约版本 5；缺少中文字体时 `font` 以 `[skip]` 标记（仍占 24 项）；临时目录清理失败时追加第 25 项 `tempdir` `[skip]`，临时目录创建失败时提前返回仅 1 项失败 `tempdir` 并退出 1 |
| SYS-08 | Windows 安装器 | NSIS 构建与安装/卸载/升级 | CI 已生成安装器并通过 PE 与 15 MB 断言；未在 Windows 安装/卸载/升级 |
| SYS-09 | GitHub Actions 发布 | `ci.yml` 在 GitHub 实际运行 | v2.0.1 由 `main` 自动发布；幂等重跑输出 notice 并跳过，未重复上传资产 |
| SYS-10 | 三处清空能力 | GUI 单元测试断言接收列表、终态任务与内存日志清空；无头渲染测试断言按钮可用与空列表禁用 | 动作与渲染已验证；真实窗口交互未验证 |

## CLI 契约专项

| 编号 | 要求 | 验证方法 | 状态 |
| --- | --- | --- | --- |
| CLI-01 | 全部命令支持 `--json`，stdout 单对象 | e2e 各用例用 `serde_json::from_slice` 整体解析 | 已验证 |
| CLI-02 | 长任务 `--events` 输出 NDJSON，末行 result | e2e `send_events_are_ndjson_with_result_line`、`devices_scan_reports_devices_and_events` | 已验证 |
| CLI-03 | 退出码 0/1/2/3/4/5 | e2e `usage_errors_exit_2`、`send_errors_have_stable_codes_and_shapes`、detect 三态、`permission_errors_exit_4_with_permission_kind`；`exit_code_for` 单测覆盖全部错误分类 | 已验证（3 依赖真实占用未触发；4 用只读目录与导出目标实测） |
| CLI-04 | 诊断走 stderr，数据走 stdout | e2e 解析 stdout 为 JSON，stderr 不参与 | 已验证 |
| CLI-05 | 密码不入 argv/日志/JSON | e2e 密码用例 | 已验证 |
| CLI-06 | 隐藏兼容别名 | e2e `hidden_compat_aliases_work` | 已验证 |
| CLI-07 | `bt --version`、`--help`、逐命令 `--help` | e2e `help_and_version_are_available` | 已验证 |
| CLI-08 | btrecv 透明转发参数 | `btrecv --help`、无参监听、`btrecv recv` | 已验证 |
| CLI-09 | 默认人类可读输出 CJK 对齐 | 人工检查表格宽度 | 已验证（人工） |
| CLI-10 | 未知命令/缺参数退出 2，带 --json 或 --events 时输出错误对象 | e2e `usage_errors_exit_2`、`usage_errors_are_json_when_requested`、`events_parse_errors_emit_ndjson_error` | 已验证 |
| CLI-15 | REPL 内错误与帮助/版本输出结构化对象 | e2e `repl_json_reports_errors_as_objects`、`repl_events_reports_errors_as_ndjson`、`repl_help_emits_structured_rows`、`repl_help_and_version_flags_print_instead_of_parse_error` | 已验证 |
| CLI-16 | 查询命令不触发 journal 续传 | `Command::auto_resumes_journal` 单测覆盖命令矩阵；bt-app `backend_can_open_without_auto_resuming_the_journal`、`backend_auto_resume_enqueues_journal_entries`；e2e `read_only_commands_do_not_touch_the_resume_journal` 与真实后端 `real_backend_resumes_only_for_transfer_commands` | 契约已验证（含真实 CLI 二进制的只读/发送对照） |
| CLI-11 | 数据根隔离 | `BT_HOME` 便携布局：配置与数据分居 `.config` 与 `.local/share` | 已验证 |
| CLI-12 | 模拟后端可用 | `BT_BACKEND=mock`，由 bt-app 装配层选择 MockBackend | 已验证 |
| CLI-13 | REPL 同一会话状态 | e2e 记录、配置、别名流程 | 已验证 |
| CLI-14 | cli-only 构建行为 | `cargo build -p bt-cli --no-default-features`；`bt gui` 退出 1，无子命令退出 2 并在 `--json`/`--events` 下输出结构化错误 | 已验证 |

## 体积指标

| 指标 | 上限 | 当前状态 |
| --- | --- | --- |
| cli-only 发布体积 | 8 MB | 已验证：v2.0.1 的 cli-only 包 2,471,238 字节，包内 `bt.exe` 2,322,432 字节、`btrecv.exe` 2,098,176 字节；CI 断言 `bt.exe` 上限 |
| GUI 单文件 | 20 MB | 已验证：v2.0.1 GUI 绿色包 3,434,227 字节，包内 `bt-gui.exe` 7,521,792 字节 |
| .deb | 20 MB | 已验证：v2.0.1 发布资产 5,553,444 字节；重建字节数不可复现，见 docs/RELEASE.md |
| NSIS 安装器 | 15 MB | 已验证：v2.0.1 发布资产 3,449,137 字节，CI 断言通过；Windows 真机安装未验证 |
| AppImage | 25 MB（建议值，CI 未断言） | 已验证：v2.0.1 发布资产 8,559,096 字节 |
| 接收最终文件额外字节 | 0 | 已验证：bt-app e2e 断言落盘长度等于载荷 |
| 半成品 sidecar | 64 字节 | 已验证：53 字节 |
| journal 单条目 | 256 字节 | 已验证：典型 182 字节，最坏 253 字节 |
| 导出 JSONL 单行 | 250 字节 | 已验证：内容 205 字节 |
| 导出 CSV 单行 | 200 字节 | 已验证：表头 74 字节，数据 94 字节 |
| 配置全默认时文件为空 | 0 字节 | 已验证：全默认不落盘，单个非默认值 13 字节 |

## 未验证项清单

1. 真实蓝牙适配器上的扫描、配对、SDP、RFCOMM 与 OPP 互操作；无硬件与 BlueZ。
2. 真实助手通道发送、断线重连与 journal 续传；无对端接收端与硬件。
3. 真实接收链路上的 SHA-256 校验、重名策略、7 天半成品清理与路径攻击面；引擎单元测试已覆盖，真机未验证。
4. Windows WinRT 路径、Windows 安装器、资源管理器集成；无 Windows 环境。
5. GUI 窗口渲染与真实交互、托盘宿主面板与桌面通知；无显示环境，只验证了无窗口自检与平台调用路径。
6. 真实迁移旧 .NET 数据；迁移实现与空目录/缺失目录已验证，但缺少旧数据样本做端到端验证。
7. 退出码 3 的真实后端触发路径；mock 不跨进程 busy。
8. Ctrl+C 打断真实长传输；取消后的 journal 保留已用脚本化传输与 CLI e2e 验证，真实长传输未验证。
9. 真实断线后的续传：journal 的 list/run/cancel 与 abandon 规则已用 mock 后端和真实 BTJ1 文件验证；接收端半成品偏移与真实链路重连未验证。
10. 4 GiB 以上的真实大文件传输与磁盘满；4 GiB 边界与只读目录权限拒绝已有单元/e2e 验证。
