use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

use bt_api::{Device, Event, PairOperationId, PinPromptKind, PinRequestId, ScanOptions};
use bt_core::{AssistantState, BtError, BtErrorKind, DeviceId};
use crossbeam_channel::{RecvTimeoutError, TryRecvError};
use serde::Serialize;

use crate::backend::{find_device, Context};
use crate::cli::{AliasArgs, DetectArgs, FavoriteArgs, ListArgs, PairArgs, ScanArgs, SortArg};
use crate::error::{CliError, EXIT_FAILED, EXIT_NOT_FOUND, EXIT_OK};
use crate::input::{LineStatus, PromptInputLease, SharedInput};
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

struct PendingCliInput {
    request: PinRequestId,
    pin_prompt: bool,
    lease: PromptInputLease,
}

struct ScrubText(String);

impl ScrubText {
    fn new(text: String) -> Self {
        Self(text)
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    fn char_count(&self) -> usize {
        self.0.chars().count()
    }
}

impl Drop for ScrubText {
    fn drop(&mut self) {
        crate::input::scrub_secret(&mut self.0);
    }
}

pub fn pair(ctx: &Context, args: &PairArgs) -> Result<u8, CliError> {
    let input = ctx.input.clone().unwrap_or_else(SharedInput::stdin);
    pair_with_io(
        ctx,
        args,
        std::io::stdin().is_terminal(),
        input,
        Duration::from_secs(60),
    )
}

fn discard_stale_pair_prompts(ctx: &Context) {
    while let Ok(event) = ctx.events.try_recv() {
        if let Event::PairPrompt { request, .. } = event {
            let _ = ctx.backend.answer_prompt(request.id, false);
        }
    }
}

fn prompt_gone(error: &BtError) -> bool {
    matches!(error.kind(), BtErrorKind::NotFound | BtErrorKind::Canceled)
}

fn reject_current_prompt(
    ctx: &Context,
    active_request: &Option<PinRequestId>,
    pending_input: &mut Option<PendingCliInput>,
) {
    let request = pending_input.take().map(|pending| pending.request).or(*active_request);
    if let Some(request) = request {
        let _ = ctx.backend.answer_prompt(request, false);
    }
}

fn pair_with_io(
    ctx: &Context,
    args: &PairArgs,
    interactive: bool,
    input: SharedInput,
    timeout: Duration,
) -> Result<u8, CliError> {
    let id = parse_device(&args.address)?;
    discard_stale_pair_prompts(ctx);
    let operation = ctx
        .backend
        .pair(&id)
        .map_err(|_| CliError::failed("无法发起配对，请检查设备与系统蓝牙设置"))?;
    let deadline = Instant::now() + timeout;
    let mut active_request: Option<PinRequestId> = None;
    let mut pending_input: Option<PendingCliInput> = None;
    loop {
        if signal::canceled() {
            reject_current_prompt(ctx, &active_request, &mut pending_input);
            return Err(CliError::canceled("配对被取消"));
        }
        if let Some(result) = drain_pair_events(
            ctx,
            args,
            id,
            operation,
            interactive,
            &input,
            &mut active_request,
            &mut pending_input,
            deadline,
        ) {
            return result;
        }
        if Instant::now() >= deadline {
            return pair_timeout(ctx, &active_request, &mut pending_input);
        }
        if pending_input.is_some() {
            let status = match pending_input.as_ref() {
                Some(pending) => pending.lease.try_next_line(),
                None => LineStatus::Empty,
            };
            match status {
                LineStatus::Line(Ok(line)) => {
                    let Some(pending) = pending_input.take() else {
                        continue;
                    };
                    let request = pending.request;
                    let pin_prompt = pending.pin_prompt;
                    drop(pending);
                    if let Some(result) = drain_pair_events(
                        ctx,
                        args,
                        id,
                        operation,
                        interactive,
                        &input,
                        &mut active_request,
                        &mut pending_input,
                        deadline,
                    ) {
                        return result;
                    }
                    if signal::canceled() {
                        let _ = ctx.backend.answer_prompt(request, false);
                        return Err(CliError::canceled("配对被取消"));
                    }
                    if Instant::now() >= deadline {
                        let _ = ctx.backend.answer_prompt(request, false);
                        return Err(pair_timeout_error());
                    }
                    let reply = match parse_prompt_reply(&line.text, pin_prompt) {
                        Ok(reply) => reply,
                        Err(error) => {
                            let _ = ctx.backend.answer_prompt(request, false);
                            return Err(error);
                        }
                    };
                    if let Some(result) = final_pair_check(
                        ctx,
                        args,
                        id,
                        operation,
                        interactive,
                        &input,
                        &mut active_request,
                        &mut pending_input,
                        deadline,
                        request,
                    ) {
                        return result;
                    }
                    match reply {
                        PairReply::Accept => {
                            let result = ctx.backend.answer_prompt(request, true);
                            if let Some(terminal) = handle_prompt_answer(
                                ctx,
                                args,
                                id,
                                operation,
                                interactive,
                                &input,
                                &mut active_request,
                                &mut pending_input,
                                deadline,
                                result,
                                "确认配对失败，请在系统蓝牙设置中检查配对状态",
                            ) {
                                return terminal;
                            }
                        }
                        PairReply::Pin(pin) => {
                            let pin = ScrubText::new(pin);
                            let result = ctx.backend.answer_pin(request, pin.as_str());
                            let submitted = result.is_ok();
                            if let Some(terminal) = handle_prompt_answer(
                                ctx,
                                args,
                                id,
                                operation,
                                interactive,
                                &input,
                                &mut active_request,
                                &mut pending_input,
                                deadline,
                                result,
                                "提交 PIN 失败，请重试或改用系统蓝牙设置完成配对",
                            ) {
                                return terminal;
                            }
                            if submitted && ctx.mode.is_human() {
                                eprintln!("已提交 PIN，长度 {} 位", pin.char_count());
                            }
                        }
                        PairReply::Reject => {
                            return handle_reject_answer(
                                ctx,
                                args,
                                id,
                                operation,
                                interactive,
                                &input,
                                &mut active_request,
                                &mut pending_input,
                                deadline,
                                request,
                            );
                        }
                    }
                    continue;
                }
                LineStatus::Line(Err(error)) => {
                    reject_current_prompt(ctx, &active_request, &mut pending_input);
                    return Err(CliError::from(error));
                }
                LineStatus::Closed => {
                    reject_current_prompt(ctx, &active_request, &mut pending_input);
                    return Err(CliError::failed("读取配对输入失败"));
                }
                LineStatus::Empty => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return pair_timeout(ctx, &active_request, &mut pending_input);
        }
        let wait = (deadline - now).min(Duration::from_millis(20));
        match ctx.events.recv_timeout(wait) {
            Ok(event) => {
                if let Some(result) = handle_pair_event(
                    ctx,
                    args,
                    id,
                    operation,
                    interactive,
                    &input,
                    &mut active_request,
                    &mut pending_input,
                    event,
                    deadline,
                ) {
                    return result;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(CliError::failed("事件通道已关闭，配对未完成"));
            }
        }
    }
}

fn pair_timeout(
    ctx: &Context,
    active_request: &Option<PinRequestId>,
    pending_input: &mut Option<PendingCliInput>,
) -> Result<u8, CliError> {
    reject_current_prompt(ctx, active_request, pending_input);
    Err(pair_timeout_error())
}

fn pair_timeout_error() -> CliError {
    CliError::new(BtErrorKind::Timeout, "配对超时，未收到配对结果")
        .with_hint("确认对端在线；必要时先在系统蓝牙设置中完成配对")
}

#[allow(clippy::too_many_arguments)]
fn final_pair_check(
    ctx: &Context,
    args: &PairArgs,
    id: DeviceId,
    operation: PairOperationId,
    interactive: bool,
    input: &SharedInput,
    active_request: &mut Option<PinRequestId>,
    pending_input: &mut Option<PendingCliInput>,
    deadline: Instant,
    request: PinRequestId,
) -> Option<Result<u8, CliError>> {
    if signal::canceled() {
        let _ = ctx.backend.answer_prompt(request, false);
        pending_input.take();
        return Some(Err(CliError::canceled("配对被取消")));
    }
    if let Some(result) = drain_pair_events(
        ctx,
        args,
        id,
        operation,
        interactive,
        input,
        active_request,
        pending_input,
        deadline,
    ) {
        return Some(result);
    }
    if Instant::now() >= deadline {
        let _ = ctx.backend.answer_prompt(request, false);
        pending_input.take();
        return Some(Err(pair_timeout_error()));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn handle_prompt_answer(
    ctx: &Context,
    args: &PairArgs,
    id: DeviceId,
    operation: PairOperationId,
    interactive: bool,
    input: &SharedInput,
    active_request: &mut Option<PinRequestId>,
    pending_input: &mut Option<PendingCliInput>,
    deadline: Instant,
    result: Result<(), BtError>,
    failure_message: &str,
) -> Option<Result<u8, CliError>> {
    match result {
        Ok(()) => None,
        Err(error) if prompt_gone(&error) => {
            pending_input.take();
            if let Some(result) = drain_pair_events(
                ctx,
                args,
                id,
                operation,
                interactive,
                input,
                active_request,
                pending_input,
                deadline,
            ) {
                return Some(result);
            }
            Some(Err(CliError::canceled("配对请求已取消或超时")))
        }
        Err(_) => {
            pending_input.take();
            Some(Err(CliError::failed(failure_message)))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_reject_answer(
    ctx: &Context,
    args: &PairArgs,
    id: DeviceId,
    operation: PairOperationId,
    interactive: bool,
    input: &SharedInput,
    active_request: &mut Option<PinRequestId>,
    pending_input: &mut Option<PendingCliInput>,
    deadline: Instant,
    request: PinRequestId,
) -> Result<u8, CliError> {
    match ctx.backend.answer_prompt(request, false) {
        Ok(()) => {
            pending_input.take();
            Err(CliError::failed("配对请求被拒绝"))
        }
        Err(error) if prompt_gone(&error) => {
            pending_input.take();
            if let Some(result) = drain_pair_events(
                ctx,
                args,
                id,
                operation,
                interactive,
                input,
                active_request,
                pending_input,
                deadline,
            ) {
                return result;
            }
            Err(CliError::canceled("配对请求已取消或超时"))
        }
        Err(_) => {
            pending_input.take();
            Err(CliError::failed("配对请求被拒绝"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_pair_events(
    ctx: &Context,
    args: &PairArgs,
    id: DeviceId,
    operation: PairOperationId,
    interactive: bool,
    input: &SharedInput,
    active_request: &mut Option<PinRequestId>,
    pending_input: &mut Option<PendingCliInput>,
    deadline: Instant,
) -> Option<Result<u8, CliError>> {
    loop {
        match ctx.events.try_recv() {
            Ok(event) => {
                if let Some(result) = handle_pair_event(
                    ctx,
                    args,
                    id,
                    operation,
                    interactive,
                    input,
                    active_request,
                    pending_input,
                    event,
                    deadline,
                ) {
                    return Some(result);
                }
            }
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                return Some(Err(CliError::failed("事件通道已关闭，配对未完成")));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_pair_event(
    ctx: &Context,
    args: &PairArgs,
    id: DeviceId,
    operation: PairOperationId,
    interactive: bool,
    input: &SharedInput,
    active_request: &mut Option<PinRequestId>,
    pending_input: &mut Option<PendingCliInput>,
    event: Event,
    deadline: Instant,
) -> Option<Result<u8, CliError>> {
    match &event {
        Event::PairPrompt { request, device, .. } if request.device != id || device.id != id => {
            let _ = ctx.backend.answer_prompt(request.id, false);
            if ctx.mode.is_human() {
                eprintln!("已拒绝其他设备的配对请求：{}", device.label());
            }
            return None;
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
            return None;
        }
        Event::PairPromptClosed { request } if Some(*request) == *active_request => {
            pending_input.take();
            emit_event(ctx.mode, event_to_json(&event));
            return Some(Err(CliError::canceled("配对请求已取消或超时")));
        }
        Event::PairResult {
            operation: result_operation,
            device_id,
            ..
        } if *device_id != id || *result_operation != operation => return None,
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
            pending_input.take();
            *active_request = Some(request.id);
            if ctx.mode.is_human() {
                eprintln!("配对请求：{}（{}）", device.label(), prompt_label(&kind));
            }
            let plan = match prompt_plan(&kind, args.pin.as_deref(), interactive) {
                Ok(plan) => plan,
                Err(error) => {
                    let _ = ctx.backend.answer_prompt(request.id, false);
                    return Some(Err(error));
                }
            };
            match plan {
                PromptPlan::Immediate(reply) => {
                    if let Some(result) = final_pair_check(
                        ctx,
                        args,
                        id,
                        operation,
                        interactive,
                        input,
                        active_request,
                        pending_input,
                        deadline,
                        request.id,
                    ) {
                        return Some(result);
                    }
                    match reply {
                        PairReply::Accept => {
                            let result = ctx.backend.answer_prompt(request.id, true);
                            if let Some(terminal) = handle_prompt_answer(
                                ctx,
                                args,
                                id,
                                operation,
                                interactive,
                                input,
                                active_request,
                                pending_input,
                                deadline,
                                result,
                                "确认配对失败，请在系统蓝牙设置中检查配对状态",
                            ) {
                                return Some(terminal);
                            }
                        }
                        PairReply::Pin(pin) => {
                            let pin = ScrubText::new(pin);
                            let result = ctx.backend.answer_pin(request.id, pin.as_str());
                            let submitted = result.is_ok();
                            if let Some(terminal) = handle_prompt_answer(
                                ctx,
                                args,
                                id,
                                operation,
                                interactive,
                                input,
                                active_request,
                                pending_input,
                                deadline,
                                result,
                                "提交 PIN 失败，请重试或改用系统蓝牙设置完成配对",
                            ) {
                                return Some(terminal);
                            }
                            if submitted && ctx.mode.is_human() {
                                eprintln!("已提交 PIN，长度 {} 位", pin.char_count());
                            }
                        }
                        PairReply::Reject => {
                            return Some(handle_reject_answer(
                                ctx,
                                args,
                                id,
                                operation,
                                interactive,
                                input,
                                active_request,
                                pending_input,
                                deadline,
                                request.id,
                            ));
                        }
                    }
                }
                PromptPlan::ReadInput { prompt, pin_prompt } => {
                    let mut lease = input.begin_prompt();
                    if pin_prompt {
                        lease.suppress_echo();
                    }
                    eprint!("{prompt}");
                    let _ = std::io::stderr().flush();
                    *pending_input = Some(PendingCliInput {
                        request: request.id,
                        pin_prompt,
                        lease,
                    });
                }
            }
        }
        Event::PairResult { ok, .. } => {
            pending_input.take();
            if !ok {
                return Some(Err(CliError::failed("配对失败，请检查设备状态或系统蓝牙设置后重试")));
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
            return Some(Ok(EXIT_OK));
        }
        _ => {}
    }
    None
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
        return Err(CliError::usage("PIN 不能为空"));
    }
    if pin.chars().count() > 16 {
        return Err(CliError::usage("PIN 最多 16 个字符"));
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
    use std::sync::Arc;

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
            repl: true,
            input: None,
        };
        (root, mock, ctx)
    }

    struct ScriptReader {
        rx: crossbeam_channel::Receiver<String>,
        pending: Vec<u8>,
    }

    impl std::io::Read for ScriptReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.pending.is_empty() {
                match self.rx.recv() {
                    Ok(line) => self.pending = line.into_bytes(),
                    Err(_) => return Ok(0),
                }
            }
            let count = buffer.len().min(self.pending.len());
            buffer[..count].copy_from_slice(&self.pending[..count]);
            self.pending.drain(..count);
            Ok(count)
        }
    }

    fn scripted_input() -> (crossbeam_channel::Sender<String>, SharedInput) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (
            tx,
            SharedInput::from_reader(ScriptReader {
                rx,
                pending: Vec::new(),
            }),
        )
    }

    fn pair_args() -> PairArgs {
        PairArgs {
            address: "AA:BB:CC:00:00:01".to_string(),
            pin: None,
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < deadline, "{label}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn preload_preprompt_line(tx: &crossbeam_channel::Sender<String>, input: &SharedInput, line: &str) {
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
        tx.send(format!("{line}\n")).unwrap();
        wait_until(|| input.lines_issued() >= 1, "输入线程未读取预输入行");
    }

    fn injected_prompt(id: DeviceId) -> Event {
        Event::PairPrompt {
            request: bt_api::PinRequest {
                id: PinRequestId(1),
                device: id,
                kind: PinPromptKind::Confirm,
            },
            device: Device::new(id, "peer"),
            kind: PinPromptKind::Confirm,
            operation: Some(PairOperationId(1)),
        }
    }

    fn injected_pin_prompt(id: DeviceId) -> Event {
        Event::PairPrompt {
            request: bt_api::PinRequest {
                id: PinRequestId(1),
                device: id,
                kind: PinPromptKind::Pin,
            },
            device: Device::new(id, "peer"),
            kind: PinPromptKind::Pin,
            operation: Some(PairOperationId(1)),
        }
    }

    #[test]
    fn pair_input_wait_returns_immediately_on_prompt_closed() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let (_tx, input) = scripted_input();
        let mock_clone = mock.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, input, Duration::from_secs(5)));
        let deadline = Instant::now() + Duration::from_secs(1);
        while !mock_clone.has_call("pair") {
            assert!(Instant::now() < deadline, "未发起配对");
            std::thread::sleep(Duration::from_millis(5));
        }
        mock_clone.cancel_pair_prompt();
        let result = handle.join().unwrap();
        assert!(result.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "PairPromptClosed 必须立即打断输入等待"
        );
    }

    #[test]
    fn pair_input_wait_returns_immediately_on_timeout() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let (_tx, input) = scripted_input();
        let started = Instant::now();
        let error = pair_with_io(&ctx, &args, true, input, Duration::from_millis(80)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "超时必须立即结束等待，不能被输入读取卡死"
        );
    }

    #[test]
    fn overlong_pin_input_rejects_pending_and_discards_line_without_leak() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let (tx, input) = scripted_input();
        let secret = "12345678901234567";
        tx.send(format!("{secret}\n")).unwrap();
        drop(tx);
        let error = pair_with_io(&ctx, &args, true, input.clone(), Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.exit_code(), EXIT_USAGE);
        assert!(error.message().contains("最多 16"));
        assert!(!error.message().contains(secret), "错误不得回显 PIN 原文");
        let calls = mock.take_calls();
        assert!(
            calls
                .iter()
                .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")),
            "超长 PIN 校验失败必须显式拒绝挂起请求"
        );
        assert!(mock.cancel_pair_prompt().is_none(), "拒绝后不得残留悬挂配对请求");
        assert!(
            input.next_line().is_none(),
            "已作为提示消费的超长 PIN 行不得回流输入系统"
        );
    }

    #[test]
    fn empty_pin_input_rejects_pending_with_fixed_error() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let (tx, input) = scripted_input();
        tx.send("\n".into()).unwrap();
        drop(tx);
        let error = pair_with_io(&ctx, &args, true, input.clone(), Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.exit_code(), EXIT_USAGE);
        assert!(error.message().contains("不能为空"));
        assert!(mock
            .take_calls()
            .iter()
            .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")));
        assert!(input.next_line().is_none(), "空 PIN 提示行同样必须永久丢弃");
    }

    #[test]
    fn invalid_pin_line_is_never_returned_to_repl() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let (tx, input) = scripted_input();
        let secret = "12345678901234567";
        tx.send(format!("{secret}\n")).unwrap();
        drop(tx);
        let error = pair_with_io(&ctx, &args, true, input.clone(), Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.exit_code(), EXIT_USAGE);
        assert!(!error.message().contains(secret));
        assert!(mock.cancel_pair_prompt().is_none());
        assert!(input.next_line().is_none(), "校验失败的提示输入行绝不得归还 REPL");
    }

    #[test]
    fn pretyped_commands_are_preserved_and_never_submitted_as_pin() {
        for command in ["devices list --sort name", "devices list"] {
            let (_root, mock, ctx) = cli_context();
            mock.set_pair_prompt(PinPromptKind::Pin);
            let args = pair_args();
            let (tx, input) = scripted_input();
            preload_preprompt_line(&tx, &input, command);
            let pair_input = input.clone();
            let mock_clone = mock.clone();
            let handle =
                std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(5)));
            wait_until(|| mock_clone.has_call("pair"), "未发起配对");
            wait_until(|| input.prompts_started() >= 1, "配对提示未激活");
            tx.send("4321\n".into()).unwrap();
            wait_until(|| input.lines_issued() >= 2, "输入线程未读取 PIN 行");
            assert_eq!(handle.join().unwrap().unwrap(), 0);
            let calls = mock.take_calls();
            assert!(!calls
                .iter()
                .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")));
            assert!(
                calls
                    .iter()
                    .any(|call| call.method() == "answer_pin" && call.detail().contains("len=4")),
                "提示激活后的新行应作为 PIN 提交"
            );
            assert!(
                calls.iter().all(|call| !call.detail().contains(command)),
                "预输入命令绝不得作为 PIN 提交：{calls:?}"
            );
            assert_eq!(
                input.next_line().unwrap().unwrap().text.trim(),
                command,
                "预输入命令必须原位保留给 REPL"
            );
        }
    }

    #[test]
    fn pretyped_command_is_preserved_when_prompt_times_out() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let (tx, input) = scripted_input();
        let command = "devices list --sort name";
        preload_preprompt_line(&tx, &input, command);
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle =
            std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_millis(120)));
        wait_until(|| input.prompts_started() >= 1, "配对提示未激活");
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        let calls = mock.take_calls();
        assert!(!calls.iter().any(|call| call.method() == "answer_pin"));
        assert!(
            !calls
                .iter()
                .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=true")),
            "超时的提示绝不得批准"
        );
        assert_eq!(
            input.next_line().unwrap().unwrap().text.trim(),
            command,
            "预输入命令不得被超时的配对提示消费"
        );
        let _ = mock_clone;
    }

    #[test]
    fn noninteractive_and_pin_paths_do_not_start_input_reader() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let (_tx, input) = scripted_input();
        let error = pair_with_io(&ctx, &args, false, input.clone(), Duration::from_secs(2)).unwrap_err();
        assert_eq!(error.exit_code(), EXIT_USAGE);
        assert!(!input.is_started(), "非交互拒绝不得启动 stdin 读取线程");

        let (_root2, mock2, ctx2) = cli_context();
        mock2.set_pair_prompt(PinPromptKind::Pin);
        let args2 = PairArgs {
            address: "AA:BB:CC:00:00:01".to_string(),
            pin: Some("1234".to_string()),
        };
        let (_tx2, input2) = scripted_input();
        let code = pair_with_io(&ctx2, &args2, false, input2.clone(), Duration::from_secs(2)).unwrap();
        assert_eq!(code, 0);
        assert!(!input2.is_started(), "使用 --pin 的即时路径不得启动 stdin 读取线程");
    }

    #[test]
    fn shared_input_answers_pair_and_preserves_next_line_after_interrupt() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let (tx, input) = scripted_input();
        tx.send("y\n".into()).unwrap();
        let code = pair_with_io(&ctx, &args, true, input.clone(), Duration::from_secs(2)).unwrap();
        assert_eq!(code, 0);
        tx.send("records list\n".into()).unwrap();
        assert_eq!(
            input.next_line().unwrap().unwrap().text.trim(),
            "records list",
            "配对成功后 REPL 必须继续读取下一行"
        );

        let (_root2, mock2, ctx2) = cli_context();
        mock2.set_pair_prompt(PinPromptKind::Confirm);
        let args2 = pair_args();
        let (tx2, input2) = scripted_input();
        let pair_input2 = input2.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx2, &args2, true, pair_input2, Duration::from_secs(5)));
        wait_until(|| mock2.has_call("pair"), "未发起配对");
        wait_until(|| input2.prompts_started() >= 1, "配对提示未激活");
        mock2.cancel_pair_prompt();
        assert!(handle.join().unwrap().is_err());
        tx2.send("next command\n".into()).unwrap();
        assert_eq!(
            input2.next_line().unwrap().unwrap().text.trim(),
            "next command",
            "PairPromptClosed 打断后 REPL 必须读到下一行"
        );

        let (_root3, mock3, ctx3) = cli_context();
        mock3.set_pair_prompt(PinPromptKind::Confirm);
        let args3 = pair_args();
        let (tx3, input3) = scripted_input();
        let error = pair_with_io(&ctx3, &args3, true, input3.clone(), Duration::from_millis(80)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        tx3.send("after timeout\n".into()).unwrap();
        assert_eq!(
            input3.next_line().unwrap().unwrap().text.trim(),
            "after timeout",
            "超时打断后 REPL 必须读到下一行"
        );
    }

    #[test]
    fn pair_prompt_closed_wins_over_ready_input_and_never_reads_it() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let id = DeviceId::parse(&args.address).unwrap();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let mut ctx = ctx;
        ctx.events = event_rx;
        let (line_tx, input) = scripted_input();
        line_tx.send("y\n".into()).unwrap();
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(2)));
        wait_until(|| mock_clone.has_call("pair"), "未发起配对");
        event_tx.send(injected_prompt(id)).unwrap();
        event_tx
            .send(Event::PairPromptClosed {
                request: PinRequestId(1),
            })
            .unwrap();
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        let calls = mock.take_calls();
        assert!(
            !calls.iter().any(|call| call.method() == "answer_prompt"),
            "已关闭的提示绝不能批准或应答"
        );
        assert!(!input.is_started(), "事件优先且提示关闭时不得读取 stdin");
        assert_eq!(
            input.next_line().unwrap().unwrap().text.trim(),
            "y",
            "未被提示消费的 REPL 输入行必须保留"
        );
    }

    struct ClosedOnRead {
        line: Vec<u8>,
        sent: bool,
        events: crossbeam_channel::Sender<Event>,
    }

    impl std::io::Read for ClosedOnRead {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.line.is_empty() {
                if !self.sent {
                    self.sent = true;
                    let _ = self.events.send(Event::PairPromptClosed {
                        request: PinRequestId(1),
                    });
                }
                return Ok(0);
            }
            let count = buffer.len().min(self.line.len());
            buffer[..count].copy_from_slice(&self.line[..count]);
            self.line.drain(..count);
            Ok(count)
        }
    }

    #[test]
    fn pair_prompt_closed_arriving_with_consumed_input_never_approves_or_returns_line() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let id = DeviceId::parse(&args.address).unwrap();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let mut ctx = ctx;
        ctx.events = event_rx;
        let input = SharedInput::from_reader(ClosedOnRead {
            line: b"y\n".to_vec(),
            sent: false,
            events: event_tx.clone(),
        });
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(2)));
        wait_until(|| mock_clone.has_call("pair"), "未发起配对");
        event_tx.send(injected_prompt(id)).unwrap();
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(
            !mock.take_calls().iter().any(|call| call.method() == "answer_prompt"),
            "读入输入后到达的关闭事件必须优先且不得批准"
        );
        assert!(
            input.next_line().is_none(),
            "关闭事件抢先时已消费的提示输入行必须永久丢弃，不得归还 REPL"
        );
    }

    #[test]
    fn pin_flag_expired_deadline_rejects_without_answer_pin() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = PairArgs {
            address: "AA:BB:CC:00:00:01".to_string(),
            pin: Some("1234".to_string()),
        };
        let (_tx, input) = scripted_input();
        let error = pair_with_io(&ctx, &args, false, input, Duration::ZERO).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        let calls = mock.take_calls();
        assert!(
            !calls.iter().any(|call| call.method() == "answer_pin"),
            "--pin 超过截止时间绝不得提交 answer_pin"
        );
    }

    #[test]
    fn pin_flag_prompt_closed_before_submit_rejects_without_answer_pin() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = PairArgs {
            address: "AA:BB:CC:00:00:01".to_string(),
            pin: Some("1234".to_string()),
        };
        let id = DeviceId::parse(&args.address).unwrap();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let mut ctx = ctx;
        ctx.events = event_rx;
        let (_line_tx, input) = scripted_input();
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(2)));
        wait_until(|| mock_clone.has_call("pair"), "未发起配对");
        event_tx.send(injected_pin_prompt(id)).unwrap();
        event_tx
            .send(Event::PairPromptClosed {
                request: PinRequestId(1),
            })
            .unwrap();
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        let calls = mock.take_calls();
        assert!(
            !calls.iter().any(|call| call.method() == "answer_pin"),
            "已关闭提示 --pin 提交前必须复核事件且绝不调用 answer_pin"
        );
        let _ = mock.cancel_pair_prompt();
    }

    #[test]
    fn immediate_pin_not_found_maps_to_canceled_without_false_submission() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = PairArgs {
            address: "AA:BB:CC:00:00:01".to_string(),
            pin: Some("1234".to_string()),
        };
        let id = DeviceId::parse(&args.address).unwrap();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let mut ctx = ctx;
        ctx.events = event_rx;
        let (_line_tx, input) = scripted_input();
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(2)));
        wait_until(|| mock_clone.has_call("pair"), "未发起配对");
        let _ = mock.cancel_pair_prompt();
        event_tx.send(injected_pin_prompt(id)).unwrap();
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(error.message().contains("已取消或超时"));
        let calls = mock.take_calls();
        assert!(!calls.iter().any(|call| call.method() == "answer_pin"));
        assert!(!calls
            .iter()
            .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=true")));
    }

    struct CancelOnRead {
        line: Vec<u8>,
        canceled: bool,
        mock: Arc<bt_api::MockBackend>,
    }

    impl std::io::Read for CancelOnRead {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !self.canceled {
                self.canceled = true;
                let _ = self.mock.cancel_pair_prompt();
            }
            if self.line.is_empty() {
                return Ok(0);
            }
            let count = buffer.len().min(self.line.len());
            buffer[..count].copy_from_slice(&self.line[..count]);
            self.line.drain(..count);
            Ok(count)
        }
    }

    fn run_cancel_on_read(line: &[u8]) -> (Result<u8, CliError>, Arc<bt_api::MockBackend>, SharedInput) {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let id = DeviceId::parse(&args.address).unwrap();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let mut ctx = ctx;
        ctx.events = event_rx;
        let input = SharedInput::from_reader(CancelOnRead {
            line: line.to_vec(),
            canceled: false,
            mock: mock.clone(),
        });
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(2)));
        wait_until(|| mock_clone.has_call("pair"), "未发起配对");
        event_tx.send(injected_prompt(id)).unwrap();
        let result = handle.join().unwrap();
        (result, mock, input)
    }

    #[test]
    fn answer_not_found_maps_to_canceled_and_never_returns_consumed_line() {
        let (result, mock, input) = run_cancel_on_read(b"y\n");
        let error = result.unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(error.message().contains("已取消或超时"));
        assert!(
            !mock.take_calls().iter().any(|call| call.method() == "answer_prompt"),
            "应答返回 NotFound 时不得认为已提交"
        );
        assert!(
            input.next_line().is_none(),
            "NotFound 时已消费的提示输入行绝不得归还 REPL 缓冲"
        );
    }

    #[test]
    fn reject_not_found_maps_to_canceled_instead_of_false_rejection() {
        let (result, mock, input) = run_cancel_on_read(b"n\n");
        let error = result.unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(error.message().contains("已取消或超时"));
        assert!(!error.message().contains("被拒绝"));
        assert!(!mock.take_calls().iter().any(|call| call.method() == "answer_prompt"));
        assert!(
            input.next_line().is_none(),
            "Reject 分支 NotFound 同样不得回流提示输入行"
        );
    }

    #[test]
    fn pair_deadline_wins_over_ready_input_and_preserves_unconsumed_repl_line() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let (line_tx, input) = scripted_input();
        line_tx.send("y\n".into()).unwrap();
        let error = pair_with_io(&ctx, &args, true, input.clone(), Duration::from_millis(0)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        let calls = mock.take_calls();
        assert!(
            !calls
                .iter()
                .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=true")),
            "已超时的提示绝不得批准"
        );
        assert!(!input.is_started(), "截止优先时不得先读取 stdin");
        assert_eq!(
            input.next_line().unwrap().unwrap().text.trim(),
            "y",
            "未被提示消费的 REPL 输入行必须保留"
        );
    }

    #[test]
    fn prompt_eof_half_line_is_discarded_and_never_submitted() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let id = DeviceId::parse(&args.address).unwrap();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let mut ctx = ctx;
        ctx.events = event_rx;
        let input = SharedInput::from_reader(std::io::Cursor::new(b"1234".to_vec()));
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(2)));
        wait_until(|| mock_clone.has_call("pair"), "未发起配对");
        event_tx.send(injected_pin_prompt(id)).unwrap();
        let error = handle.join().unwrap().unwrap_err();
        assert!(error.message().contains("读取配对输入失败"));
        let calls = mock.take_calls();
        assert!(
            !calls.iter().any(|call| call.method() == "answer_pin"),
            "提示内 EOF 半行绝不得作为 PIN 提交"
        );
        assert!(
            calls
                .iter()
                .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")),
            "EOF 半行必须拒绝挂起配对请求"
        );
        assert!(
            input.next_line().is_none(),
            "提示内 EOF 半行必须清零丢弃，绝不得回流 REPL"
        );
        let _ = mock.cancel_pair_prompt();
    }

    #[test]
    fn prompt_channel_closed_rejects_pending_with_read_failure() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let args = pair_args();
        let input = SharedInput::from_reader(std::io::empty());
        let error = pair_with_io(&ctx, &args, true, input, Duration::from_secs(2)).unwrap_err();
        assert!(error.message().contains("读取配对输入失败"));
        let calls = mock.take_calls();
        assert!(
            calls
                .iter()
                .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")),
            "输入通道关闭时必须拒绝挂起请求"
        );
        assert!(mock.cancel_pair_prompt().is_none());
    }
    #[test]
    fn cancelled_prompt_discards_in_flight_half_pin_and_preserves_pretyped_and_followup() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let (tx, input) = scripted_input();
        preload_preprompt_line(&tx, &input, "status");
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(5)));
        wait_until(|| input.prompts_started() >= 1, "配对提示未激活");
        tx.send("123".into()).unwrap();
        wait_until(|| input.partial_line_len() == 3, "半行 PIN 未进入输入缓冲");
        let _ = mock_clone.cancel_pair_prompt();
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        tx.send("456\n".into()).unwrap();
        tx.send("help\n".into()).unwrap();
        wait_until(|| input.lines_issued() >= 2, "后续 help 行未被读取");
        assert_eq!(input.lines_issued(), 2, "半行 PIN 拼接后不得分配 REPL seq");
        assert_eq!(
            input.next_line().unwrap().unwrap().text.trim(),
            "status",
            "提示打开前完整入队的预输入命令必须原位保留"
        );
        assert_eq!(
            input.next_line().unwrap().unwrap().text.trim(),
            "help",
            "提示关闭后的全新命令必须可正常读取"
        );
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
        let calls = mock.take_calls();
        assert!(!calls.iter().any(|call| call.method() == "answer_pin"));
        assert!(calls.iter().all(|call| !call.detail().contains("123456")));
    }

    #[test]
    fn timed_out_prompt_discards_in_flight_half_pin_and_keeps_later_help() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let (tx, input) = scripted_input();
        let pair_input = input.clone();
        let handle =
            std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_millis(300)));
        wait_until(|| input.prompts_started() >= 1, "配对提示未激活");
        tx.send("123".into()).unwrap();
        wait_until(|| input.partial_line_len() == 3, "半行 PIN 未进入输入缓冲");
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        tx.send("456\n".into()).unwrap();
        tx.send("help\n".into()).unwrap();
        wait_until(|| input.lines_issued() >= 1, "后续 help 行未被读取");
        assert_eq!(input.lines_issued(), 1, "超时废弃的半行不得分配 REPL seq");
        assert_eq!(input.next_line().unwrap().unwrap().text.trim(), "help");
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
    }

    #[test]
    fn cancelled_prompt_without_half_line_keeps_fresh_help() {
        let (_root, mock, ctx) = cli_context();
        mock.set_pair_prompt(PinPromptKind::Pin);
        let args = pair_args();
        let (tx, input) = scripted_input();
        let pair_input = input.clone();
        let mock_clone = mock.clone();
        let handle = std::thread::spawn(move || pair_with_io(&ctx, &args, true, pair_input, Duration::from_secs(5)));
        wait_until(|| input.prompts_started() >= 1, "配对提示未激活");
        wait_until(|| mock_clone.has_call("pair"), "未发起配对");
        let _ = mock_clone.cancel_pair_prompt();
        let error = handle.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        tx.send("help\n".into()).unwrap();
        wait_until(|| input.lines_issued() >= 1, "提示关闭后的 help 行未被读取");
        assert_eq!(input.next_line().unwrap().unwrap().text.trim(), "help");
    }
}
