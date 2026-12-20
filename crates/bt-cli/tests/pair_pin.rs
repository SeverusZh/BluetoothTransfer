use std::sync::Arc;

use bt_api::{Event, PinPromptKind, SharedBackend};
use bt_app::AppPaths;
use bt_cli::backend::Context;
use bt_cli::cli::PairArgs;
use bt_cli::commands;
use bt_cli::error::EXIT_USAGE;
use bt_cli::output::OutputMode;

const PHONE: &str = "AA:BB:CC:00:00:01";

fn context() -> (tempfile::TempDir, Arc<bt_api::MockBackend>, Context) {
    let root = tempfile::tempdir().expect("临时目录");
    let paths = AppPaths::under(root.path());
    paths.create_dirs().expect("应用目录");
    let mock = Arc::new(bt_app::mock_backend(&paths).expect("模拟后端"));
    let backend: SharedBackend = mock.clone();
    let events = backend.subscribe();
    let ctx = Context {
        backend,
        events,
        paths,
        mode: OutputMode::Json,
        repl: false,
        input: None,
    };
    (root, mock, ctx)
}

#[test]
fn pair_forwards_pin_to_answer_pin() {
    let (_root, mock, ctx) = context();
    mock.set_pair_prompt(PinPromptKind::Pin);
    let args = PairArgs {
        address: PHONE.to_string(),
        pin: Some("1234".to_string()),
    };
    let code = commands::devices::pair(&ctx, &args).expect("PIN 配对应成功");
    assert_eq!(code, 0);
    assert!(mock.has_call("answer_pin"));
    assert!(!mock.has_call("answer_prompt"));
}

#[test]
fn pair_without_pin_reports_usage_error_for_pin_prompt() {
    let (_root, mock, ctx) = context();
    mock.set_pair_prompt(PinPromptKind::Pin);
    let args = PairArgs {
        address: PHONE.to_string(),
        pin: None,
    };
    let error = commands::devices::pair(&ctx, &args).expect_err("缺少 PIN 必须失败");
    assert_eq!(error.exit_code(), EXIT_USAGE);
    assert!(error.message().contains("--pin"));
    assert!(!mock.has_call("answer_pin"));
    let calls = mock.take_calls();
    assert!(
        calls
            .iter()
            .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")),
        "非交互拒绝必须回传拒绝，包括 PIN 请求"
    );
}

#[test]
fn pin_never_appears_in_mock_call_details() {
    let (_root, mock, ctx) = context();
    mock.set_pair_prompt(PinPromptKind::Pin);
    let args = PairArgs {
        address: PHONE.to_string(),
        pin: Some("987654".to_string()),
    };
    commands::devices::pair(&ctx, &args).expect("PIN 配对应成功");
    let calls = mock.take_calls();
    assert!(calls.iter().all(|call| !call.detail().contains("987654")));
}

#[test]
fn confirm_with_pin_rejects_without_leaking_secret() {
    let (_root, mock, ctx) = context();
    mock.set_pair_prompt(PinPromptKind::Confirm);
    let secret = "135790";
    let args = PairArgs {
        address: PHONE.to_string(),
        pin: Some(secret.to_string()),
    };
    let error = commands::devices::pair(&ctx, &args).expect_err("确认类请求不得用 --pin 自动核码");
    assert_eq!(error.exit_code(), EXIT_USAGE);
    assert!(
        !error.message().contains(secret),
        "错误不得包含用户 PIN：{}",
        error.message()
    );
    assert!(error.message().contains("--pin"));
    let calls = mock.take_calls();
    assert!(
        calls.iter().all(|call| !call.detail().contains(secret)),
        "后端调用详情不得包含 PIN"
    );
    assert!(
        calls
            .iter()
            .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")),
        "拒绝前必须回复系统配对请求为拒绝"
    );
}

#[test]
fn wrong_device_pair_prompt_is_rejected_without_answering_pin() {
    let (_root, mock, ctx) = context();
    let target = bt_core::DeviceId::parse(PHONE).unwrap();
    let other = bt_core::DeviceId::parse("AA:BB:CC:00:00:02").unwrap();
    mock.set_pair_prompt(PinPromptKind::Pin);
    mock.set_pair_prompt_target(Some(other));
    let args = PairArgs {
        address: PHONE.to_string(),
        pin: Some("135790".to_string()),
    };
    let handle = std::thread::spawn(move || commands::devices::pair(&ctx, &args));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let calls = mock.calls();
        if calls
            .iter()
            .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false"))
        {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "未拒绝错设备配对请求");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!mock.has_call("answer_pin"), "绝不得把 PIN 回答给错设备请求");
    mock.emit(Event::PairResult {
        operation: bt_api::PairOperationId(1),
        device_id: target,
        ok: true,
        error: None,
    });
    assert_eq!(
        handle.join().unwrap().unwrap(),
        0,
        "错设备结果应被忽略并等待目标设备结果"
    );
    let calls = mock.take_calls();
    assert!(
        calls.iter().all(|call| !call.detail().contains("135790")),
        "任何后端调用详情都不得包含 PIN"
    );
}
