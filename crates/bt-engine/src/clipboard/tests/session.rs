use std::sync::atomic::{AtomicBool, Ordering};

use bt_api::clipboard::Kind;
use bt_core::{BtError, BtErrorKind};

use super::super::wire::{ABORT_CANCELED, ABORT_ERROR, ABORT_PROTOCOL, CHUNK_SIZE};
use super::*;

#[test]
fn connection_stays_synchronized_across_over_limit_and_apply_failure() {
    let dir = TestDir::new("reuse");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let limit = 1024 * 1024u64;
    let big = write_source(&source_dir.join("big.bin"), &vec![5u8; limit as usize + 1]);
    let big_item = Content::Files(vec![big]);
    let send_settings = settings(2, 2);
    let recv_settings = settings(1, 1);
    let (mut sender, mut receiver) = pipe_pair();
    let round = run_round_on(
        &mut sender,
        &mut receiver,
        &send_settings,
        &recv_settings,
        &cache,
        Some(&big_item),
        |_| Ok(()),
    );
    assert!(round.send.is_ok());
    assert!(round.receive.is_ok());
    assert!(round.applied.is_empty());
    assert_eq!(
        round.send_events,
        vec![ShareEvent::TooLarge {
            sending: true,
            kind: Kind::Files,
            size: limit + 1,
            limit,
            remote: true
        }]
    );
    assert_eq!(
        round.recv_events,
        vec![ShareEvent::TooLarge {
            sending: false,
            kind: Kind::Files,
            size: limit + 1,
            limit,
            remote: false
        }]
    );
    assert!(clip_dirs(&cache).is_empty());

    let text = Content::Text("second-round".into());
    let round = run_round_on(
        &mut sender,
        &mut receiver,
        &send_settings,
        &recv_settings,
        &cache,
        Some(&text),
        |_| Err(BtError::busy("更新复制冲突 /tmp/secret")),
    );
    assert!(round.send.is_ok());
    assert!(round.receive.is_ok());
    assert!(round.applied.is_empty());
    assert!(!completed(&round.send_events, true));
    assert!(!completed(&round.recv_events, false));
    assert_eq!(error_texts(&round.send_events), vec!["对端写入剪贴板失败"]);
    assert_eq!(error_texts(&round.recv_events), vec!["剪贴板更新冲突"]);
    assert!(!error_texts(&round.recv_events)[0].contains("/tmp/secret"));

    let third = Content::Text("third".into());
    let round = run_round_on(
        &mut sender,
        &mut receiver,
        &send_settings,
        &recv_settings,
        &cache,
        Some(&third),
        |_| Ok(()),
    );
    assert!(round.send.is_ok());
    assert!(round.receive.is_ok());
    assert_eq!(round.applied, vec![third.clone()]);
    assert_eq!(
        round.send_events.last(),
        Some(&ShareEvent::Completed {
            sending: true,
            kind: Kind::Text,
            size: 5
        })
    );
    assert_eq!(
        round.recv_events.last(),
        Some(&ShareEvent::Completed {
            sending: false,
            kind: Kind::Text,
            size: 5
        })
    );
}

#[test]
fn cancellation_mid_transfer_returns_err_and_cleans_cache() {
    let dir = TestDir::new("cancel");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let file = write_source(&source_dir.join("big.bin"), &vec![3u8; CHUNK_SIZE * 3]);
    let item = Content::Files(vec![file]);
    let st = settings(1, 1);

    let (mut client, mut server) = pipe_pair();
    let send_events = Arc::new(Mutex::new(Vec::new()));
    let recv_events = Arc::new(Mutex::new(Vec::new()));
    let applied = Arc::new(Mutex::new(Vec::new()));
    let active_flag = Arc::new(AtomicBool::new(true));
    let (send_result, recv_result) = thread::scope(|scope| {
        let recv_sink = recv_events.clone();
        let applied_sink = applied.clone();
        let recv_st = settings(1, 1);
        let cache_ref: &Path = &cache;
        let recv_handle = scope.spawn(move || {
            let emit = |event: ShareEvent| {
                if let Ok(mut list) = recv_sink.lock() {
                    list.push(event);
                }
            };
            let recv_active = || true;
            let transfer = Transfer {
                settings: &recv_st,
                cache: cache_ref,
                active: &recv_active,
                emit: &emit,
            };
            let mut wrapper = |content: Content| {
                if let Ok(mut list) = applied_sink.lock() {
                    list.push(content);
                }
                Ok(())
            };
            transfer.receive(&mut server, &mut wrapper)
        });
        let send_sink = send_events.clone();
        let flag = active_flag.clone();
        let emit = move |event: ShareEvent| {
            let progress = matches!(event, ShareEvent::Progress { sending: true, .. });
            if let Ok(mut list) = send_sink.lock() {
                list.push(event);
            }
            if progress {
                flag.store(false, Ordering::SeqCst);
            }
        };
        let active = || active_flag.load(Ordering::SeqCst);
        let transfer = Transfer {
            settings: &st,
            cache: &cache,
            active: &active,
            emit: &emit,
        };
        let send_result = transfer.send(&mut client, Some(&item), &|| true);
        let recv_result = match recv_handle.join() {
            Ok(result) => result,
            Err(_) => panic!("receiver thread panicked"),
        };
        (send_result, recv_result)
    });
    assert_eq!(send_result.unwrap_err().kind(), BtErrorKind::Canceled);
    assert_eq!(recv_result.unwrap_err().kind(), BtErrorKind::Canceled);
    assert!(applied.lock().unwrap().is_empty());
    assert!(clip_dirs(&cache).is_empty());
    assert!(!completed(&send_events.lock().unwrap(), true));
    assert!(!completed(&recv_events.lock().unwrap(), false));
    assert!(error_texts(&send_events.lock().unwrap()).is_empty());
    assert!(error_texts(&recv_events.lock().unwrap()).is_empty());

    let (mut client, mut server) = pipe_pair();
    let recv_events = Arc::new(Mutex::new(Vec::new()));
    let applied = Arc::new(Mutex::new(Vec::new()));
    let active_flag = Arc::new(AtomicBool::new(true));
    let (send_result, recv_result) = thread::scope(|scope| {
        let recv_sink = recv_events.clone();
        let applied_sink = applied.clone();
        let flag_emit = active_flag.clone();
        let flag_active = active_flag.clone();
        let recv_st = settings(1, 1);
        let cache_ref: &Path = &cache;
        let recv_handle = scope.spawn(move || {
            let emit = move |event: ShareEvent| {
                let progress = matches!(event, ShareEvent::Progress { sending: false, .. });
                if let Ok(mut list) = recv_sink.lock() {
                    list.push(event);
                }
                if progress {
                    flag_emit.store(false, Ordering::SeqCst);
                }
            };
            let active = || flag_active.load(Ordering::SeqCst);
            let transfer = Transfer {
                settings: &recv_st,
                cache: cache_ref,
                active: &active,
                emit: &emit,
            };
            let mut wrapper = |content: Content| {
                if let Ok(mut list) = applied_sink.lock() {
                    list.push(content);
                }
                Ok(())
            };
            transfer.receive(&mut server, &mut wrapper)
        });
        let active = || true;
        let noop = |_: ShareEvent| {};
        let transfer = Transfer {
            settings: &st,
            cache: &cache,
            active: &active,
            emit: &noop,
        };
        let send_result = transfer.send(&mut client, Some(&item), &|| true);
        let recv_result = match recv_handle.join() {
            Ok(result) => result,
            Err(_) => panic!("receiver thread panicked"),
        };
        (send_result, recv_result)
    });
    assert_eq!(send_result.unwrap_err().kind(), BtErrorKind::Canceled);
    assert_eq!(recv_result.unwrap_err().kind(), BtErrorKind::Canceled);
    assert!(applied.lock().unwrap().is_empty());
    assert!(clip_dirs(&cache).is_empty());
    assert!(!completed(&recv_events.lock().unwrap(), false));
    assert!(error_texts(&recv_events.lock().unwrap()).is_empty());
}

#[test]
fn canceled_at_start_and_abort_frames_are_handled() {
    let dir = TestDir::new("cancel-start");
    let cache = dir.cache();
    let st = settings(1, 1);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let emit = move |event: ShareEvent| {
        if let Ok(mut list) = sink.lock() {
            list.push(event);
        }
    };
    let active = || false;
    let mut stream = MockStream::new(None, Vec::new());
    let transfer = Transfer {
        settings: &st,
        cache: &cache,
        active: &active,
        emit: &emit,
    };
    let result = transfer.send(&mut stream, Some(&Content::Text("body".into())), &|| true);
    assert_eq!(result.unwrap_err().kind(), BtErrorKind::Canceled);
    assert_eq!(
        parse_frames(&stream.written()),
        vec![WireFrame {
            kind: WireKind::Abort,
            payload: vec![ABORT_CANCELED]
        }]
    );
    assert!(events.lock().unwrap().is_empty());
    let run = run_receive(&st, &cache, encode_frame(WireKind::Abort, &[ABORT_CANCELED]).unwrap());
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Canceled);
    assert!(run.applied.is_empty());
    assert!(run.events.is_empty());
    assert!(run.outbound.is_empty());
    let run = run_receive(&st, &cache, encode_frame(WireKind::Abort, &[ABORT_PROTOCOL]).unwrap());
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Protocol);
    let run = run_receive(&st, &cache, encode_frame(WireKind::Abort, &[ABORT_ERROR]).unwrap());
    assert!(run.result.is_ok());
    assert_eq!(error_texts(&run.events), vec!["对端中止传输"]);
}
