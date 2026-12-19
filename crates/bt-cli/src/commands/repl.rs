use std::io::{IsTerminal, Write};
use std::time::Duration;

use bt_api::Event;
use clap::Parser;
use serde::Serialize;

use crate::backend::Context;
use crate::cli::{Cli, Command};
use crate::error::CliError;
use crate::input::{LineStatus, SharedInput};
use crate::output::{emit_event, emit_result, event_to_json, OutputMode};
use crate::signal;

const EVENT_DRAIN_LIMIT: usize = 128;
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(15);

const REPL_COMMANDS: &[&str] = &[
    "devices list|scan|pair|alias|favorite|detect",
    "send file|files|text|folder <ADDR> ...",
    "records list|delete|clear|stats",
    "export <csv|jsonl> <OUT>",
    "config list|get|set",
    "resume list|run|cancel",
    "selftest",
    "help 或 ? 显示本帮助",
    "quit 或 exit 退出",
];

#[derive(Serialize)]
struct ReplHelp {
    ok: bool,
    command: &'static str,
    commands: Vec<&'static str>,
    note: &'static str,
}

#[derive(Serialize)]
struct ReplVersion {
    ok: bool,
    command: &'static str,
    name: &'static str,
    version: &'static str,
}

pub fn run(cli: &Cli) -> i32 {
    let mode = OutputMode::from_flags(cli.json, cli.events);
    let mut ctx = match Context::open_without_resume(mode) {
        Ok(ctx) => ctx,
        Err(error) => return i32::from(error.report(mode, "repl")),
    };
    ctx.repl = true;
    let interactive = std::io::stdin().is_terminal();
    if interactive {
        eprintln!("交互模式：输入 help 查看命令，quit 退出");
    }
    let input = SharedInput::stdin();
    ctx.input = Some(input.clone());
    loop {
        drain_idle_events(&ctx);
        if interactive {
            eprint!("bt> ");
            let _ = std::io::stderr().flush();
        }
        let line = loop {
            match input.try_next_line() {
                LineStatus::Line(Ok(line)) => break Some(line),
                LineStatus::Line(Err(error)) => {
                    eprintln!("读取输入失败：{error}");
                    break None;
                }
                LineStatus::Empty => {
                    drain_idle_events(&ctx);
                    std::thread::sleep(INPUT_POLL_INTERVAL);
                }
                LineStatus::Closed => break None,
            }
        };
        let Some(line) = line else {
            break;
        };
        let line_text = line.text.trim();
        if line_text.is_empty() {
            continue;
        }
        if matches!(line_text, "quit" | "exit" | ":q") {
            break;
        }
        if matches!(line_text, "help" | "?" | ":help") {
            print_help(mode);
            continue;
        }
        let tokens = split_args(line_text);
        if tokens.is_empty() {
            continue;
        }
        let line_mode = OutputMode::from_args(&tokens);
        let parsed = match Cli::try_parse_from(std::iter::once("bt".to_string()).chain(tokens)) {
            Ok(parsed) => parsed,
            Err(error) => {
                let output_mode = if line_mode.is_human() { mode } else { line_mode };
                match error.kind() {
                    clap::error::ErrorKind::DisplayHelp => {
                        if output_mode.is_human() {
                            let _ = error.print();
                        } else {
                            print_help(output_mode);
                        }
                        continue;
                    }
                    clap::error::ErrorKind::DisplayVersion => {
                        if output_mode.is_human() {
                            let _ = error.print();
                        } else {
                            emit_result(
                                output_mode,
                                &ReplVersion {
                                    ok: true,
                                    command: "repl.version",
                                    name: "bt",
                                    version: env!("CARGO_PKG_VERSION"),
                                },
                            );
                        }
                        continue;
                    }
                    _ => {}
                }
                let message = repl_parse_error_message(&error);
                if output_mode.is_human() {
                    eprintln!("{message}");
                } else {
                    let _ = CliError::usage(message)
                        .with_hint("在 repl 中输入 help 查看命令")
                        .report(output_mode, "bt");
                }
                continue;
            }
        };
        let mut parsed = parsed;
        if cli.json {
            parsed.json = true;
        }
        if cli.events {
            parsed.events = true;
        }
        let inner_mode = OutputMode::from_flags(parsed.json, parsed.events);
        let name = parsed.command_name();
        let Some(command) = parsed.command.take() else {
            if mode.is_human() {
                eprintln!("未指定子命令；输入 help 查看命令");
            } else {
                let _ = CliError::usage("未指定子命令")
                    .with_hint("在 repl 中输入 help 查看命令")
                    .report(inner_mode, "bt");
            }
            continue;
        };
        match &command {
            Command::Repl => {
                let _ = CliError::usage("已在 repl 中，不能再次启动 repl")
                    .with_hint("输入 quit 退出后重新运行 bt repl")
                    .report(inner_mode, name);
                continue;
            }
            Command::Gui => {
                let _ = CliError::usage("repl 中不能启动图形界面")
                    .with_hint("输入 quit 退出后运行 bt gui")
                    .report(inner_mode, name);
                continue;
            }
            Command::Recv(_) => {
                let _ = CliError::usage("repl 中不能启动阻塞接收")
                    .with_hint("输入 quit 退出后运行 bt recv 或 btrecv")
                    .report(inner_mode, name);
                continue;
            }
            _ => {}
        }
        signal::reset();
        if let Err(error) = crate::commands::dispatch(&command, &ctx) {
            error.report(inner_mode, name);
        }
        drain_idle_events(&ctx);
    }
    ctx.shutdown();
    0
}

fn drain_idle_events(ctx: &Context) {
    for _ in 0..EVENT_DRAIN_LIMIT {
        let event = match ctx.events.try_recv() {
            Ok(event) => event,
            Err(_) => break,
        };
        if let Event::PairPrompt {
            request,
            device,
            kind,
            operation,
        } = event
        {
            let _ = ctx.backend.answer_prompt(request.id, false);
            if ctx.mode.is_human() {
                eprintln!("已拒绝未处理的配对请求：{}", device.label());
            } else if ctx.mode == OutputMode::Events {
                let emitted = Event::PairPrompt {
                    request,
                    device,
                    kind,
                    operation,
                };
                emit_event(ctx.mode, event_to_json(&emitted));
            }
        }
    }
}

fn print_help(mode: OutputMode) {
    if !mode.is_human() {
        emit_result(
            mode,
            &ReplHelp {
                ok: true,
                command: "repl.help",
                commands: REPL_COMMANDS.to_vec(),
                note: "输入中的双引号可保留空格，例如 send text AA:BB:CC:00:00:01 \"hello world\"",
            },
        );
        return;
    }
    eprintln!("repl 命令：与 bt 子命令相同，可附加 --json 或 --events");
    for command in REPL_COMMANDS {
        eprintln!("  {command}");
    }
    eprintln!("输入中的双引号可保留空格，例如 send text AA:BB:CC:00:00:01 \"hello world\"");
}

fn repl_parse_error_message(error: &clap::Error) -> String {
    use clap::error::ErrorKind;
    match error.kind() {
        ErrorKind::InvalidSubcommand => "未知子命令".to_string(),
        ErrorKind::UnknownArgument => "未知参数".to_string(),
        ErrorKind::InvalidValue => "参数值无效".to_string(),
        ErrorKind::MissingRequiredArgument => "缺少必需参数".to_string(),
        ErrorKind::MissingSubcommand => "缺少子命令".to_string(),
        ErrorKind::TooManyValues => "参数值过多".to_string(),
        ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues => "参数值数量不正确".to_string(),
        _ => "命令或参数无效".to_string(),
    }
}

/// 最小引号分词：双引号与单引号内的空白不拆分。
pub fn split_args(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in line.chars() {
        match quote {
            Some(mark) if ch == mark => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use bt_api::{Backend, Device, PinPromptKind, PinRequest, PinRequestId};
    use bt_core::DeviceId;
    use std::sync::Arc;

    #[test]
    fn repl_parse_errors_never_echo_input_tokens() {
        let cases: &[&[&str]] = &[&["bt", "123456"], &["bt", "devices", "list", "--bogus", "123456"]];
        for args in cases {
            let error = Cli::try_parse_from(args.iter().copied()).unwrap_err();
            let message = repl_parse_error_message(&error);
            assert!(!message.contains("123456"), "解析错误不得回显输入：{message}");
        }
    }

    #[test]
    fn split_args_keeps_quoted_spaces() {
        assert_eq!(
            split_args("send text AA:BB \"hello world\" --json"),
            vec!["send", "text", "AA:BB", "hello world", "--json"]
        );
        assert_eq!(split_args("  devices   list  "), vec!["devices", "list"]);
        assert_eq!(
            split_args("config set 'push_text_file_name' 'a b.txt'"),
            vec!["config", "set", "push_text_file_name", "a b.txt"]
        );
    }

    #[test]
    fn idle_repl_rejects_passive_pair_prompt_and_unblocks_next_pair() {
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
            mode: OutputMode::Json,
            repl: true,
            input: None,
        };
        let device = DeviceId::parse("AA:BB:CC:00:00:01").unwrap();
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let first_operation = mock.pair(&device).unwrap();
        ctx.drain_events();
        mock.emit(Event::PairPrompt {
            request: PinRequest {
                id: PinRequestId(1),
                device,
                kind: PinPromptKind::Confirm,
            },
            device: Device::new(device, "peer"),
            kind: PinPromptKind::Confirm,
            operation: None,
        });
        drain_idle_events(&ctx);
        let calls = mock.take_calls();
        assert!(
            calls
                .iter()
                .any(|call| call.method() == "answer_prompt" && call.detail().contains("accept=false")),
            "空闲 REPL 必须显式拒绝被动配对提示，避免遗留 pending"
        );
        mock.set_pair_prompt(PinPromptKind::Confirm);
        let second_operation = mock.pair(&device).expect("被动提示清理后必须允许再次发起配对");
        assert_ne!(second_operation, first_operation);
    }
}
