use std::sync::atomic::AtomicBool;

use bt_api::clipboard::Kind;

use super::super::files::MAX_FILES;
use super::super::wire::{CHUNK_SIZE, COMPLETE_OK, COMPLETE_REASON_NONE, REJECT_INVALID, REJECT_TOO_MANY_FILES};
use super::*;

#[test]
fn text_round_trips_unicode_with_progress_and_completion() {
    let dir = TestDir::new("text");
    let cache = dir.cache();
    let st = settings(1, 1);
    let text = "蓝牙 Clipboard ✨\n".repeat(6000);
    let item = Content::Text(text.clone());
    let outcome = run_duplex(&st, &st, &cache, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert_eq!(outcome.applied, vec![item.clone()]);
    let total = text.len() as u64;
    assert!(total > CHUNK_SIZE as u64);
    let mut previous = 0u64;
    let mut chunks = 0;
    for event in &outcome.send_events {
        if let ShareEvent::Progress {
            sending,
            kind,
            bytes,
            total: event_total,
        } = event
        {
            assert!(*sending);
            assert_eq!(*kind, Kind::Text);
            assert!(*bytes > previous);
            assert_eq!(*event_total, total);
            previous = *bytes;
            chunks += 1;
        }
    }
    assert!(chunks >= 2);
    assert_eq!(previous, total);
    assert_eq!(
        outcome.send_events.last(),
        Some(&ShareEvent::Completed {
            sending: true,
            kind: Kind::Text,
            size: total
        })
    );
    assert_eq!(
        outcome.recv_events.last(),
        Some(&ShareEvent::Completed {
            sending: false,
            kind: Kind::Text,
            size: total
        })
    );
    assert!(error_texts(&outcome.send_events).is_empty());
    assert!(error_texts(&outcome.recv_events).is_empty());
}

#[test]
fn empty_text_is_allowed_and_reported_as_zero_size() {
    let dir = TestDir::new("empty-text");
    let cache = dir.cache();
    let st = settings(1, 1);
    let item = Content::Text(String::new());
    let outcome = run_duplex(&st, &st, &cache, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert_eq!(outcome.applied, vec![item.clone()]);
    assert_eq!(
        outcome.send_events,
        vec![ShareEvent::Completed {
            sending: true,
            kind: Kind::Text,
            size: 0
        }]
    );
    assert_eq!(
        outcome.recv_events,
        vec![ShareEvent::Completed {
            sending: false,
            kind: Kind::Text,
            size: 0
        }]
    );
    let wire = run_send(
        &st,
        encode_all(&[
            (WireKind::Allow, Vec::new()),
            (WireKind::Complete, vec![COMPLETE_OK, COMPLETE_REASON_NONE]),
        ]),
        Some(&item),
    );
    assert!(wire.result.is_ok());
    let kinds: Vec<WireKind> = wire.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer, WireKind::End]);
}

#[test]
fn text_limit_boundaries_reject_over_limit_with_hint_before_empty_round() {
    let dir = TestDir::new("text-limit");
    let cache = dir.cache();
    let limit = 1024 * 1024u64;
    let exact = "a".repeat(limit as usize);
    let accepted = Content::Text(exact.clone());
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &cache, Some(&accepted), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert_eq!(outcome.applied, vec![accepted.clone()]);
    assert_eq!(
        outcome.send_events.last(),
        Some(&ShareEvent::Completed {
            sending: true,
            kind: Kind::Text,
            size: limit
        })
    );

    let over = Content::Text("a".repeat(limit as usize + 1));
    let stream = MockStream::new(None, Vec::new());
    let watcher = stream.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let hint_before_write = Arc::new(AtomicBool::new(false));
    let flag = hint_before_write.clone();
    let emit = move |event: ShareEvent| {
        if matches!(
            event,
            ShareEvent::TooLarge {
                sending: true,
                remote: false,
                ..
            }
        ) && watcher.written().is_empty()
        {
            flag.store(true, Ordering::SeqCst);
        }
        if let Ok(mut list) = sink.lock() {
            list.push(event);
        }
    };
    let active = || true;
    let transfer = Transfer {
        settings: &settings(1, 1),
        cache: &cache,
        active: &active,
        emit: &emit,
    };
    let mut local_stream = stream;
    assert!(transfer.send(&mut local_stream, Some(&over), &|| true).is_ok());
    assert!(
        hint_before_write.load(Ordering::SeqCst),
        "本地超限提示必须早于空轮次帧写出"
    );
    assert_eq!(
        parse_frames(&local_stream.written()),
        vec![WireFrame {
            kind: WireKind::Empty,
            payload: Vec::new()
        }]
    );
    assert_eq!(
        events.lock().unwrap().clone(),
        vec![ShareEvent::TooLarge {
            sending: true,
            kind: Kind::Text,
            size: limit + 1,
            limit,
            remote: false
        }]
    );

    let outcome = run_duplex(&settings(2, 1), &settings(1, 1), &cache, Some(&over), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(outcome.applied.is_empty());
    assert_eq!(
        outcome.send_events,
        vec![ShareEvent::TooLarge {
            sending: true,
            kind: Kind::Text,
            size: limit + 1,
            limit,
            remote: true
        }]
    );
    assert_eq!(
        outcome.recv_events,
        vec![ShareEvent::TooLarge {
            sending: false,
            kind: Kind::Text,
            size: limit + 1,
            limit,
            remote: false
        }]
    );

    let raw = run_receive(
        &settings(1, 1),
        &cache,
        encode_frame(WireKind::Offer, &offer_payload(0, limit + 1, 0)).unwrap(),
    );
    assert!(raw.result.is_ok());
    assert!(raw.applied.is_empty());
    assert_eq!(
        raw.outbound,
        vec![WireFrame {
            kind: WireKind::TooLarge,
            payload: limit.to_le_bytes().to_vec()
        }]
    );
    assert_eq!(
        raw.events,
        vec![ShareEvent::TooLarge {
            sending: false,
            kind: Kind::Text,
            size: limit + 1,
            limit,
            remote: false
        }]
    );
}

#[test]
fn receiver_rejects_invalid_offers_without_allowing() {
    let dir = TestDir::new("offer-reject");
    let cache = dir.cache();
    let st = settings(1, 1);
    let cases = vec![
        (offer_payload(1, 5, 0), REJECT_INVALID, "文件列表为空"),
        (
            offer_payload(1, 5, MAX_FILES as u32 + 1),
            REJECT_TOO_MANY_FILES,
            "文件数量超出上限",
        ),
        (offer_payload(0, 1, 1), REJECT_INVALID, "请求无效"),
    ];
    for (payload, reason, message) in cases {
        let inbound = encode_frame(WireKind::Offer, &payload).unwrap();
        let run = run_receive(&st, &cache, inbound);
        assert!(run.result.is_ok());
        assert!(run.applied.is_empty());
        assert_eq!(
            run.outbound,
            vec![WireFrame {
                kind: WireKind::Reject,
                payload: vec![reason]
            }]
        );
        assert_eq!(error_texts(&run.events), vec![message]);
        assert!(clip_dirs(&cache).is_empty());
    }
}
