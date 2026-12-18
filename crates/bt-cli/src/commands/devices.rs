use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bt_api::{Device, Event, PinPromptKind, PinRequestId, ScanOptions};
use bt_core::{AssistantState, BtErrorKind, DeviceId};
use crossbeam_channel::RecvTimeoutError;
use serde::Serialize;

use crate::backend::{find_device, Context};
use crate::cli::{AliasArgs, DetectArgs, FavoriteArgs, ListArgs, PairArgs, ScanArgs, SortArg};
use crate::error::{CliError, EXIT_FAILED, EXIT_NOT_FOUND, EXIT_OK};
use crate::output::{emit_event, emit_result, event_to_json, Table};
use crate::signal;

#[derive(Serialize)]
struct DevicesResult {
    ok: bool,
    devices: Vec<Device>,
    count: usize,
}

#[derive(Serialize)]
struct PairResult {
    ok: bool,
    address: String,
    paired: bool,
    device: Option<Device>,
}

#[derive(Serialize)]
struct AliasResult {
    ok: bool,
    address: String,
    alias: Option<String>,
    device: Option<Device>,
}

#[derive(Serialize)]
struct FavoriteResult {
    ok: bool,
    address: String,
    favorite: bool,
    device: Option<Device>,
}

#[derive(Serialize)]
struct ScanResult {
    ok: bool,
    devices: Vec<Device>,
    count: usize,
    paired_only: bool,
    duration_s: Option<u32>,
}

#[derive(Serialize)]
struct DetectResult {
    ok: bool,
    address: String,
    state: &'static str,
    device: Option<Device>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub fn list(ctx: &Context, args: &ListArgs) -> Result<u8, CliError> {
    let mut devices = ctx.backend.devices();
    sort_devices(&mut devices, args.sort);
    emit_result(
        ctx.mode,
        &DevicesResult {
            ok: true,
            count: devices.len(),
            devices: devices.clone(),
        },
    );
    if ctx.mode.is_human() {
        if devices.is_empty() {
            println!("无设备缓存；运行 bt devices scan 扫描设备");
        } else {
            print_devices(&devices);
        }
    }
    Ok(EXIT_OK)
}

pub fn scan(ctx: &Context, args: &ScanArgs) -> Result<u8, CliError> {
    if args.seconds == Some(0) {
        return Err(CliError::usage("--seconds 必须大于 0"));
    }
    if ctx.mode.is_human() {
        match args.seconds {
            Some(seconds) => eprintln!("正在扫描设备（最多 {seconds} 秒）..."),
            None => eprintln!("正在扫描设备..."),
        }
    }
    ctx.drain_events();
    ctx.backend.start_scan(ScanOptions {
        duration_s: args.seconds,
        refresh_paired: false,
    })?;
    let wait = Duration::from_secs(u64::from(args.seconds.unwrap_or(15)) + 30);
    let deadline = Instant::now() + wait;
    let mut finished = false;
    loop {
        if signal::canceled() {
            let _ = ctx.backend.cancel_scan();
            return Err(CliError::canceled("扫描已取消"));
        }
        match ctx.events.recv_timeout(Duration::from_millis(200)) {
            Ok(event) => {
                let done = matches!(event, Event::ScanFinished { .. });
                emit_event(ctx.mode, event_to_json(&event));
                if done {
                    finished = true;
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if !finished {
        return Err(CliError::new(BtErrorKind::Timeout, "扫描未在预期时间内结束")
            .with_hint("检查蓝牙适配器与 BlueZ 服务；无硬件时可用 BT_BACKEND=mock"));
    }
    let mut devices = ctx.backend.devices();
    if args.paired_only {
        devices.retain(|device| device.paired);
    }
    devices.sort_by(|left, right| {
        right
            .paired
            .cmp(&left.paired)
            .then_with(|| left.label().to_lowercase().cmp(&right.label().to_lowercase()))
    });
    emit_result(
        ctx.mode,
        &ScanResult {
            ok: true,
            count: devices.len(),
            paired_only: args.paired_only,
            duration_s: args.seconds,
            devices: devices.clone(),
        },
    );
    if ctx.mode.is_human() {
        println!("扫描完成：{} 台设备", devices.len());
        if devices.is_empty() {
            println!("未发现设备；确认对端已开启蓝牙并处于可发现状态");
        } else {
            print_devices(&devices);
        }
    }
    Ok(EXIT_OK)
}

type PairInputReader = Arc<dyn Fn() -> std::io::Result<String> + Send + Sync>;

struct PendingCliInput {
    request: PinRequestId,
    receiver: crossbeam_channel::Receiver<Result<PairReply, CliError>>,
}

pub fn pair(ctx: &Context, args: &PairArgs) -> Result<u8, CliError> {
    let stdin_reader: PairInputReader = Arc::new(|| {
        let mut line = String::new();
        let read = std::io::stdin().read_line(&mut line)?;
        if read == 0 {
            Ok(String::new())
        } else {
            Ok(line)
        }
    });
    pair_with_io(
        ctx,
        args,
        std::io::stdin().is_terminal(),
        stdin_reader,
        Duration::from_secs(60),
    )
}

fn pair_with_io(
    ctx: &Context,
    args: &PairArgs,
    interactive: bool,
    input: PairInputReader,
    timeout: Duration,
) -> Result<u8, CliError> {
    let id = parse_device(&args.address)?;
    ctx.drain_events();
    let operation = ctx
        .backend
        .pair(&id)
        .map_err(|_| CliError::failed("无法发起配对，请检查设备与系统蓝牙设置"))?;
    let deadline = Instant::now() + timeout;
    let mut active_request: Option<PinRequestId> = None;
    let mut pending_input: Option<PendingCliInput> = None;
    loop {
        if signal::canceled() {
            if let Some(request) = active_request {
                let _ = ctx.backend.answer_prompt(request, false);
            }
            return Err(CliError::canceled("配对被取消"));
        }
        if let Some(pending) = pending_input.as_ref() {
            match pending.receiver.try_recv() {
                Ok(Ok(reply)) => {
                    let request = pending.request;
                    pending_input = None;
                    match reply {
                        PairReply::Accept => ctx
                            .backend
                            .answer_prompt(request, true)
                            .map_err(|_| CliError::failed("确认配对失败，请在系统蓝牙设置中检查配对状态"))?,
                        PairReply::Pin(pin) => {
                            if ctx.mode.is_human() {
                                eprintln!("已提交 PIN，长度 {} 位", pin.chars().count());
                            }
                            ctx.backend
                                .answer_pin(request, &pin)
                                .map_err(|_| CliError::failed("提交 PIN 失败，请重试或改用系统蓝牙设置完成配对"))?;
                        }
                        PairReply::Reject => {
                            let _ = ctx.backend.answer_prompt(request, false);
                            return Err(CliError::failed("配对请求被拒绝"));
                        }
                    }
                    continue;
                }
                Ok(Err(error)) => {
                    let request = pending.request;
                    let _ = ctx.backend.answer_prompt(request, false);
                    return Err(error);
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    let request = pending.request;
                    let _ = ctx.backend.answer_prompt(request, false);
                    return Err(CliError::failed("读取配对输入失败"));
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            if let Some(pending) = pending_input.take() {
                let _ = ctx.backend.answer_prompt(pending.request, false);
            }
            return Err(CliError::new(BtErrorKind::Timeout, "配对超时，未收到配对结果")
                .with_hint("确认对端在线；必要时先在系统蓝牙设置中完成配对"));
        }
        let wait = (deadline - now).min(Duration::from_millis(20));
        match ctx.events.recv_timeout(wait) {
            Ok(event) => {
                match &event {
                    Event::PairPrompt { request, device, .. } if request.device != id || device.id != id => {
                        let _ = ctx.backend.answer_prompt(request.id, false);
                        if ctx.mode.is_human() {
                            eprintln!("已拒绝其他设备的配对请求：{}", device.label());
                        }
                        continue;
                    }
                    Event::PairPrompt {
                        request,
                        operation: prompt_operation,
                        ..
                    } if *prompt_operation != Some(operation) => {
                        let _ = ctx.backend.answer_prompt(request.id, false);
                        if ctx.mode.is_human() {
                            eprintln!("已拒绝不匹配当前配对操作的请求");
                        }
                        continue;
                    }
                    Event::PairPromptClosed { request } if Some(*request) == active_request => {
                        emit_event(ctx.mode, event_to_json(&event));
                        return Err(CliError::canceled("配对请求已取消或超时"));
                    }
                    Event::PairResult {
                        operation: result_operation,
                        device_id,
                        ..
                    } if *device_id != id || *result_operation != operation => continue,
                    _ => {}
                }
                emit_event(ctx.mode, event_to_json(&event));
                match event {
                    Event::PairPrompt {
                        request,
                        device,
                        kind,
                        operation: _,
                    } => {
                        active_request = Some(request.id);
                        if ctx.mode.is_human() {
                            eprintln!("配对请求：{}（{}）", device.label(), prompt_label(&kind));
                        }
                        let plan = match prompt_plan(&kind, args.pin.as_deref(), interactive) {
                            Ok(plan) => plan,
                            Err(error) => {
                                let _ = ctx.backend.answer_prompt(request.id, false);
                                return Err(error);
                            }
                        };
                        match plan {
                            PromptPlan::Immediate(PairReply::Accept) => {
                                ctx.backend
                                    .answer_prompt(request.id, true)
                                    .map_err(|_| CliError::failed("确认配对失败，请在系统蓝牙设置中检查配对状态"))?;
                            }
                            PromptPlan::Immediate(PairReply::Pin(pin)) => {
                                if ctx.mode.is_human() {
                                    eprintln!("已提交 PIN，长度 {} 位", pin.chars().count());
                                }
                                ctx.backend
                                    .answer_pin(request.id, &pin)
                                    .map_err(|_| CliError::failed("提交 PIN 失败，请重试或改用系统蓝牙设置完成配对"))?;
                            }
                            PromptPlan::Immediate(PairReply::Reject) => {
                                let _ = ctx.backend.answer_prompt(request.id, false);
                                return Err(CliError::failed("配对请求被拒绝"));
                            }
                            PromptPlan::ReadInput { prompt, pin_prompt } => {
                                eprint!("{prompt}");
                                let _ = std::io::stderr().flush();
                                let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
                                let reader = input.clone();
                                std::thread::Builder::new()
                                    .name("bt-pair-input".into())
                                    .spawn(move || {
                                        let parsed = reader()
                                            .map_err(CliError::from)
                                            .and_then(|line| parse_prompt_reply(&line, pin_prompt));
                                        let _ = reply_tx.send(parsed);
                                    })
                                    .map_err(|error| CliError::failed(format!("无法启动输入读取线程：{error}")))?;
                                pending_input = Some(PendingCliInput {
                                    request: request.id,
                                    receiver: reply_rx,
                                });
                            }
                        }
                    }
                    Event::PairResult { ok, .. } => {
                        if !ok {
                            return Err(CliError::failed("配对失败，请检查设备状态或系统蓝牙设置后重试"));
                        }
                        let device = find_device(ctx.backend.as_ref(), id);
                        emit_result(
                            ctx.mode,
                            &PairResult {
                                ok: true,
                                address: id.to_string(),
                                paired: true,
                                device: device.clone(),
                            },
                        );
                        if ctx.mode.is_human() {
                            println!("配对成功：{id}");
                        }
                        return Ok(EXIT_OK);
                    }
                    _ => {}
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(CliError::failed("事件通道已关闭，配对未完成"));
            }
        }
    }
}

pub fn alias(ctx: &Context, args: &AliasArgs) -> Result<u8, CliError> {
    let id = parse_device(&args.address)?;
    let joined = args.alias.join(" ");
    let trimmed = joined.trim();
    let value = if trimmed.is_empty() { None } else { Some(trimmed) };
    ctx.backend.set_alias(&id, value)?;
    let device = find_device(ctx.backend.as_ref(), id);
    let alias = value.map(|text| text.to_string());
    emit_result(
        ctx.mode,
        &AliasResult {
            ok: true,
            address: id.to_string(),
            alias: alias.clone(),
            device: device.clone(),
        },
    );
    if ctx.mode.is_human() {
        match alias {
            Some(alias) => println!("已设置别名：{id} = {alias}"),
            None => println!("已清除别名：{id}"),
        }
    }
    Ok(EXIT_OK)
}

pub fn favorite(ctx: &Context, args: &FavoriteArgs) -> Result<u8, CliError> {
    let id = parse_device(&args.address)?;
    let favorite = !args.unset;
    ctx.backend.set_favorite(&id, favorite)?;
    let device = find_device(ctx.backend.as_ref(), id);
    emit_result(
        ctx.mode,
        &FavoriteResult {
            ok: true,
            address: id.to_string(),
            favorite,
            device: device.clone(),
        },
    );
    if ctx.mode.is_human() {
        if favorite {
            println!("已收藏：{id}");
        } else {
            println!("已取消收藏：{id}");
        }
    }
    Ok(EXIT_OK)
}

pub fn detect(ctx: &Context, args: &DetectArgs) -> Result<u8, CliError> {
    let id = parse_device(&args.address)?;
    ctx.drain_events();
    let mut failure = None;
    if let Err(error) = ctx.backend.detect(&id) {
        match error.kind() {
            BtErrorKind::Permission | BtErrorKind::InvalidArgument => {
                return Err(CliError::from(error));
            }
            _ => failure = Some(CliError::from(error)),
        }
    }
    let mut state = if failure.is_some() {
        AssistantState::Unknown
    } else {
        AssistantState::Probing
    };
    if failure.is_none() {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(device) = find_device(ctx.backend.as_ref(), id) {
                state = device.assistant_state;
            }
            if matches!(state, AssistantState::Available | AssistantState::Unavailable) {
                break;
            }
            if Instant::now() >= deadline {
                state = AssistantState::Unknown;
                break;
            }
            match ctx.events.recv_timeout(Duration::from_millis(200)) {
                Ok(event) => {
                    emit_event(ctx.mode, event_to_json(&event));
                    if let Event::AssistantStateChanged { device_id, .. } = event {
                        if device_id == id {
                            if let Some(device) = find_device(ctx.backend.as_ref(), id) {
                                state = device.assistant_state;
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    state = AssistantState::Unknown;
                    break;
                }
            }
        }
    }
    let (label, code) = detect_outcome(state);
    let device = find_device(ctx.backend.as_ref(), id);
    emit_result(
        ctx.mode,
        &DetectResult {
            ok: label == "present",
            address: id.to_string(),
            state: label,
            device: device.clone(),
            error: failure.as_ref().map(|error| error.message().to_string()),
        },
    );
    if ctx.mode.is_human() {
        match state {
            AssistantState::Available => println!("设备 {id}：对端助手通道可用（present）"),
            AssistantState::Unavailable => println!("设备 {id}：对端助手通道不可用（absent）"),
            _ => println!("设备 {id}：助手通道状态未知（unknown）"),
        }
        if let Some(error) = &failure {
            eprintln!("错误：{}", error.message());
        }
    }
    Ok(code)
}

fn detect_outcome(state: AssistantState) -> (&'static str, u8) {
    match state {
        AssistantState::Available => ("present", EXIT_OK),
        AssistantState::Unavailable => ("absent", EXIT_FAILED),
        _ => ("unknown", EXIT_NOT_FOUND),
    }
}

#[derive(Debug)]
enum PairReply {
    Accept,
    Reject,
    Pin(String),
}

enum PromptPlan {
    Immediate(PairReply),
    ReadInput { prompt: String, pin_prompt: bool },
}

fn prompt_plan(kind: &PinPromptKind, pin: Option<&str>, interactive: bool) -> Result<PromptPlan, CliError> {
    match kind {
        PinPromptKind::Pin => {
            if let Some(pin) = pin {
                return Ok(PromptPlan::Immediate(PairReply::Pin(validate_pin(pin)?)));
            }
            if !interactive {
                return Err(CliError::usage("对端要求 PIN，请用 --pin 提供")
                    .with_hint("示例：bt devices pair AA:BB:CC:DD:EE:FF --pin 1234 --json"));
            }
            Ok(PromptPlan::ReadInput {
                prompt: "输入对端显示的 PIN：".to_string(),
                pin_prompt: true,
            })
        }
        PinPromptKind::Confirm | PinPromptKind::Passkey(_) => {
            if pin.is_some() {
                return Err(CliError::usage("该配对请求需要用户明确交互确认，--pin 不能自动核码")
                    .with_hint("请在终端交互运行 bt devices pair，或先在系统蓝牙设置中完成配对"));
            }
            if !interactive {
                return Err(
                    CliError::usage("该配对请求需要用户明确交互确认，非交互环境不会自动核码")
                        .with_hint("请在终端交互运行 bt devices pair，或先在系统蓝牙设置中完成配对"),
                );
            }
            let prompt = match kind {
                PinPromptKind::Pin => unreachable!(),
                PinPromptKind::Passkey(code) => format!("核对对端匹配口令 {code:06} 一致后确认配对？[y/N] "),
                PinPromptKind::Confirm => "确认配对请求？[y/N] ".to_string(),
            };
            Ok(PromptPlan::ReadInput {
                prompt,
                pin_prompt: false,
            })
        }
    }
}

#[cfg(test)]
fn decide_pair(kind: &PinPromptKind, pin: Option<&str>, interactive: bool) -> Result<PairReply, CliError> {
    match prompt_plan(kind, pin, interactive)? {
        PromptPlan::Immediate(reply) => Ok(reply),
        PromptPlan::ReadInput { prompt, pin_prompt } => prompt_and_read(&prompt, pin_prompt),
    }
}

fn parse_prompt_reply(line: &str, pin_prompt: bool) -> Result<PairReply, CliError> {
    let answer = line.trim();
    if pin_prompt {
        if answer.is_empty() {
            return Ok(PairReply::Reject);
        }
        return Ok(PairReply::Pin(validate_pin(answer)?));
    }
    let accepted = answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes");
    Ok(if accepted { PairReply::Accept } else { PairReply::Reject })
}

#[cfg(test)]
fn prompt_and_read(prompt: &str, pin_prompt: bool) -> Result<PairReply, CliError> {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    let read = std::io::stdin().read_line(&mut answer).map_err(CliError::from)?;
    if read == 0 {
        return Ok(PairReply::Reject);
    }
    parse_prompt_reply(&answer, pin_prompt)
}

fn validate_pin(pin: &str) -> Result<String, CliError> {
    let pin = pin.trim();
    if pin.is_empty() {
        return Err(CliError::usage("--pin 不能为空"));
    }
    if pin.chars().count() > 16 {
        return Err(CliError::usage("--pin 最多 16 个字符"));
    }
    Ok(pin.to_string())
}

fn prompt_label(kind: &PinPromptKind) -> String {
    match kind {
        PinPromptKind::Pin => "需要 PIN".to_string(),
        PinPromptKind::Confirm => "需要确认".to_string(),
        PinPromptKind::Passkey(_) => "需要核对匹配口令".to_string(),
    }
}

pub fn parse_device(text: &str) -> Result<DeviceId, CliError> {
    DeviceId::parse(text).map_err(|_| {
        CliError::usage(format!("蓝牙地址无效：{text}"))
            .with_hint("地址形如 AA:BB:CC:DD:EE:FF；可先用 bt devices scan 获取")
    })
}

fn sort_devices(devices: &mut [Device], sort: SortArg) {
    match sort {
        SortArg::Last => devices.sort_by(|left, right| {
            match (left.last_seen.as_deref(), right.last_seen.as_deref()) {
                (Some(a), Some(b)) => b.cmp(a),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => left.label().to_lowercase().cmp(&right.label().to_lowercase()),
            }
            .then_with(|| left.label().to_lowercase().cmp(&right.label().to_lowercase()))
        }),
        SortArg::Name => devices.sort_by_key(|device| device.label().to_lowercase()),
        SortArg::Favorite => devices.sort_by(|left, right| {
            right
                .favorite
                .cmp(&left.favorite)
                .then_with(|| left.label().to_lowercase().cmp(&right.label().to_lowercase()))
        }),
    }
}

fn print_devices(devices: &[Device]) {
    let mut table = Table::new(&["地址", "名称", "别名", "配对", "收藏", "助手", "最近发现"]);
    table = table.cap(1, 24).cap(2, 16).cap(6, 20);
    for device in devices {
        table.row([
            device.id.to_string(),
            device.name.clone(),
            device.alias.clone().unwrap_or_default(),
            yes_no(device.paired),
            yes_no(device.favorite),
            assistant_label(device.assistant_state).to_string(),
            device.last_seen.clone().unwrap_or_else(|| "-".to_string()),
        ]);
    }
    table.print();
}

fn yes_no(value: bool) -> String {
    if value {
        "是".to_string()
    } else {
        "否".to_string()
    }
}

pub fn assistant_label(state: AssistantState) -> &'static str {
    match state {
        AssistantState::Unknown => "未知",
        AssistantState::Probing => "探测中",
        AssistantState::Available => "可用",
        AssistantState::Unavailable => "不可用",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::EXIT_USAGE;

    #[test]
    fn detect_maps_three_states_to_exit_codes() {
        assert_eq!(detect_outcome(AssistantState::Available), ("present", EXIT_OK));
        assert_eq!(detect_outcome(AssistantState::Unavailable), ("absent", EXIT_FAILED));
        assert_eq!(detect_outcome(AssistantState::Unknown), ("unknown", EXIT_NOT_FOUND));
        assert_eq!(detect_outcome(AssistantState::Probing), ("unknown", EXIT_NOT_FOUND));
    }

    #[test]
    fn invalid_address_is_usage_error() {
        let error = parse_device("not-an-address").unwrap_err();
        assert_eq!(error.exit_code(), EXIT_USAGE);
    }

    #[test]
    fn pin_prompt_requires_pin_in_noninteractive_mode() {
        let error = decide_pair(&PinPromptKind::Pin, None, false).unwrap_err();
        assert_eq!(error.exit_code(), EXIT_USAGE);
        assert!(error.message().contains("--pin"));
        assert!(matches!(
            decide_pair(&PinPromptKind::Pin, Some("1234"), false).unwrap(),
            PairReply::Pin(pin) if pin == "1234"
        ));
        assert!(decide_pair(&PinPromptKind::Pin, Some("   "), false).is_err());
        assert!(decide_pair(&PinPromptKind::Pin, Some("12345678901234567"), false).is_err());
    }

    #[test]
    fn prompt_labels_and_errors_never_include_passkeys_or_pins() {
        for kind in [
            PinPromptKind::Pin,
            PinPromptKind::Confirm,
            PinPromptKind::Passkey(987654),
        ] {
            let label = prompt_label(&kind);
            assert!(!label.contains("987654"), "人类提示不得包含匹配口令：{label}");
        }
        let secret = "246813";
        for kind in [PinPromptKind::Confirm, PinPromptKind::Passkey(246813)] {
            let error = decide_pair(&kind, Some(secret), false).unwrap_err();
            let text = format!("{}{:?}", error.message(), error.hint_text());
            assert!(!text.contains(secret), "错误不得回显 PIN：{text}");
        }
    }

    #[test]
    fn confirm_and_passkey_prompts_never_auto_accept() {
        for kind in [PinPromptKind::Confirm, PinPromptKind::Passkey(123456)] {
            let error = decide_pair(&kind, None, false).unwrap_err();
            assert_eq!(error.exit_code(), EXIT_USAGE);
            assert!(error.message().contains("交互确认"));
            let error = decide_pair(&kind, Some("123456"), false).unwrap_err();
            assert_eq!(error.exit_code(), EXIT_USAGE);
            assert!(error.message().contains("--pin"));
        }
    }
    fn cli_context() -> (tempfile::TempDir, Arc<bt_api::MockBackend>, Context) {
        let root = tempfile::tempdir().expect("临时目录");
        let paths = bt_app::AppPaths::under(root.path());
        paths.create_dirs().expect("应用目录");
        let mock = Arc::new(bt_app::mock_backend(&paths).expect("模拟后端"));
        let backend: bt_api::SharedBackend = mock.clone();
        let events = backend.subscribe();
        let ctx = Context {
            backend,
            events,
            paths,
            mode: crate::output::OutputMode::Json,
            repl: false,
        };
        (root, mock, ctx)
    }

    #[test]
    fn pair_input_wait_returns_immediately_on_prompt_closed() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = PairArgs {
            address: "AA:BB:CC:00:00:01".to_string(),
            pin: None,
        };
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let input: PairInputReader = Arc::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok("y".to_string())
        });
        let mock_clone = mock.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, input, Duration::from_secs(5)));
        assert!(
            entered_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
            "应进入阻塞输入等待"
        );
        mock_clone.cancel_pair_prompt();
        let result = handle.join().unwrap();
        assert!(result.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "PairPromptClosed 必须立即打断 stdin 等待"
        );
        let _ = release_tx.send(());
    }

    #[test]
    fn pair_input_wait_returns_immediately_on_timeout() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = PairArgs {
            address: "AA:BB:CC:00:00:01".to_string(),
            pin: None,
        };
        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let input: PairInputReader = Arc::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Ok("y".to_string())
        });
        let started = Instant::now();
        let error = pair_with_io(&ctx, &args, true, input, Duration::from_millis(80)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "超时必须立即结束等待，不能被 read_line 卡死"
        );
        assert!(entered_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        let _ = release_tx.send(());
    }
}
