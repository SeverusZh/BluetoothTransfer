use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use bt_core::BtErrorKind;
use bt_transport::TransportStream;

use super::super::wire::{
    ABORT_CANCELED, ABORT_ERROR, ABORT_PROTOCOL, CHUNK_SIZE, COMPLETE_OK, COMPLETE_REASON_NONE, MAX_PAYLOAD,
    REJECT_STORAGE,
};
use super::*;

#[test]
fn wire_frames_match_documented_layout() {
    assert_eq!(
        encode_frame(WireKind::Empty, &[]).unwrap(),
        vec![7, 0, 0, 0, 0x43, 1, 1]
    );
    assert_eq!(
        encode_frame(WireKind::Allow, &[]).unwrap(),
        vec![7, 0, 0, 0, 0x43, 1, 3]
    );
    assert_eq!(
        encode_frame(WireKind::ManifestOk, &[]).unwrap(),
        vec![7, 0, 0, 0, 0x43, 1, 7]
    );
    let mut offer = vec![20, 0, 0, 0, 0x43, 1, 2, 0];
    offer.extend_from_slice(&5u64.to_le_bytes());
    offer.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(encode_frame(WireKind::Offer, &offer_payload(0, 5, 0)).unwrap(), offer);
    let mut too_large = vec![15, 0, 0, 0, 0x43, 1, 4];
    too_large.extend_from_slice(&1048576u64.to_le_bytes());
    assert_eq!(
        encode_frame(WireKind::TooLarge, &1048576u64.to_le_bytes()).unwrap(),
        too_large
    );
    assert_eq!(
        encode_frame(WireKind::Reject, &[REJECT_STORAGE]).unwrap(),
        vec![8, 0, 0, 0, 0x43, 1, 5, 2]
    );
    let mut end = vec![15, 0, 0, 0, 0x43, 1, 9];
    end.extend_from_slice(&7u64.to_le_bytes());
    assert_eq!(encode_frame(WireKind::End, &7u64.to_le_bytes()).unwrap(), end);
    assert_eq!(
        encode_frame(WireKind::Complete, &[COMPLETE_OK, COMPLETE_REASON_NONE]).unwrap(),
        vec![9, 0, 0, 0, 0x43, 1, 10, 0, 0]
    );
    assert_eq!(
        encode_frame(WireKind::Abort, &[ABORT_CANCELED]).unwrap(),
        vec![8, 0, 0, 0, 0x43, 1, 11, 1]
    );

    let manifest = manifest_payload(&[(b"a.txt", 3)]);
    assert_eq!(&manifest[..4], &1u32.to_le_bytes());
    assert_eq!(&manifest[4..6], &5u16.to_le_bytes());
    assert_eq!(&manifest[6..11], b"a.txt");
    assert_eq!(&manifest[11..19], &3u64.to_le_bytes());
    let manifest_frame = encode_frame(WireKind::Manifest, &manifest).unwrap();
    assert_eq!(&manifest_frame[..4], &(7 + manifest.len() as u32).to_le_bytes());
    assert_eq!(manifest_frame[6], 6);

    assert!(encode_frame(WireKind::Data, &vec![0u8; MAX_PAYLOAD + 1]).is_err());
    assert!(encode_frame(WireKind::Data, &vec![0u8; MAX_PAYLOAD]).is_ok());

    let mut wrong_magic = encode_frame(WireKind::Empty, &[]).unwrap();
    wrong_magic[4] = 0;
    let mut wrong_version = encode_frame(WireKind::Empty, &[]).unwrap();
    wrong_version[5] = 2;
    let mut unknown_type = encode_frame(WireKind::Empty, &[]).unwrap();
    unknown_type[6] = 99;
    let too_short = vec![6, 0, 0, 0, 0x43, 1, 1];
    let too_large = vec![0xff, 0xff, 0xff, 0xff, 0x43, 1, 1];
    for bad in [wrong_magic, wrong_version, unknown_type, too_short, too_large] {
        let mut reader = Cursor::new(bad.as_slice());
        let error = read_frame(&mut reader, &|| true).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Protocol);
    }
    let truncated = vec![7, 0, 0];
    let mut reader = Cursor::new(truncated.as_slice());
    assert_eq!(read_frame(&mut reader, &|| true).unwrap_err().kind(), BtErrorKind::Io);
}

#[test]
fn empty_round_sends_single_frame_without_events_or_apply() {
    let dir = TestDir::new("empty");
    let cache = dir.cache();
    let st = settings(1, 1);
    let run = run_send(&st, Vec::new(), None);
    assert!(run.result.is_ok());
    assert_eq!(
        run.outbound,
        vec![WireFrame {
            kind: WireKind::Empty,
            payload: Vec::new()
        }]
    );
    assert!(run.events.is_empty());

    let outcome = run_duplex(&st, &st, &cache, None, |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(outcome.applied.is_empty());
    assert!(outcome.send_events.is_empty());
    assert!(outcome.recv_events.is_empty());

    let received = run_receive(&st, &cache, encode_frame(WireKind::Empty, &[]).unwrap());
    assert!(received.result.is_ok());
    assert!(received.applied.is_empty());
    assert!(received.events.is_empty());
    assert!(received.outbound.is_empty());
}

#[test]
fn sender_sends_only_after_permission_and_reports_truncation() {
    let dir = TestDir::new("sender-order");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let file = write_source(&source_dir.join("data.bin"), b"12345");
    let files_item = Content::Files(vec![file.clone()]);
    let text_item = Content::Text("secret-text".into());
    let st = settings(1, 1);

    let text_run = run_send(&st, Vec::new(), Some(&text_item));
    assert!(text_run.result.is_err());
    assert_eq!(text_run.outbound.len(), 1);
    assert_eq!(text_run.outbound[0].kind, WireKind::Offer);
    assert_eq!(text_run.outbound[0].payload, offer_payload(0, text_item_text_len(), 0));
    assert!(text_run.events.is_empty());
    assert!(text_run.result.unwrap_err().message().find("secret-text").is_none());

    let no_allow = run_send(&st, Vec::new(), Some(&files_item));
    assert!(no_allow.result.is_err());
    let kinds: Vec<WireKind> = no_allow.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer]);

    let allow_only = run_send(&st, encode_frame(WireKind::Allow, &[]).unwrap(), Some(&files_item));
    assert!(allow_only.result.is_err());
    let kinds: Vec<WireKind> = allow_only.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer, WireKind::Manifest]);
    assert_eq!(allow_only.outbound[1].payload, manifest_payload(&[(b"data.bin", 5)]));
    assert!(allow_only.events.is_empty());

    let allow_and_manifest = run_send(
        &st,
        encode_all(&[(WireKind::Allow, Vec::new()), (WireKind::ManifestOk, Vec::new())]),
        Some(&files_item),
    );
    assert!(allow_and_manifest.result.is_err());
    let kinds: Vec<WireKind> = allow_and_manifest.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(
        kinds,
        vec![WireKind::Offer, WireKind::Manifest, WireKind::Data, WireKind::End]
    );
    assert_eq!(allow_and_manifest.outbound[2].payload, b"12345");
    assert!(allow_and_manifest
        .events
        .iter()
        .any(|event| matches!(event, ShareEvent::Progress { bytes: 5, total: 5, .. })));
    assert!(!completed(&allow_and_manifest.events, true));
    assert!(error_texts(&allow_and_manifest.events).is_empty());

    let text_allow_only = run_send(&st, encode_frame(WireKind::Allow, &[]).unwrap(), Some(&text_item));
    assert!(text_allow_only.result.is_err());
    let kinds: Vec<WireKind> = text_allow_only.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer, WireKind::Data, WireKind::End]);
    assert_eq!(text_allow_only.outbound[1].payload, b"secret-text");
    assert!(cache.read_dir().unwrap().next().is_none());
}

fn text_item_text_len() -> u64 {
    "secret-text".len() as u64
}

#[test]
fn malformed_headers_and_frames_return_protocol_errors() {
    let dir = TestDir::new("malformed-header");
    let cache = dir.cache();
    let st = settings(1, 1);
    let mut wrong_magic = encode_frame(WireKind::Empty, &[]).unwrap();
    wrong_magic[4] = 0;
    let mut wrong_version = encode_frame(WireKind::Empty, &[]).unwrap();
    wrong_version[5] = 2;
    let mut unknown_type = encode_frame(WireKind::Empty, &[]).unwrap();
    unknown_type[6] = 99;
    let too_short = vec![6, 0, 0, 0, 0x43, 1, 1];
    let huge_len = vec![0xff, 0xff, 0xff, 0xff, 0x43, 1, 1];
    let malformed = [wrong_magic, wrong_version, unknown_type, too_short, huge_len];
    for inbound in malformed {
        let run = run_receive(&st, &cache, inbound);
        assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Protocol);
        assert!(run.applied.is_empty());
        assert!(run.outbound.is_empty());
        assert!(run.events.is_empty());
    }
    let run = run_receive(&st, &cache, vec![7, 0, 0]);
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Io);
    let mut partial_payload = vec![20, 0, 0, 0, 0x43, 1, 2];
    partial_payload.extend_from_slice(&[0, 1, 2, 3, 4]);
    let run = run_receive(&st, &cache, partial_payload);
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Io);
    assert!(run.outbound.is_empty());

    let short_offer = run_receive(&st, &cache, encode_frame(WireKind::Offer, &[0u8; 12]).unwrap());
    assert_eq!(short_offer.result.unwrap_err().kind(), BtErrorKind::Protocol);
    assert_eq!(
        short_offer.outbound,
        vec![WireFrame {
            kind: WireKind::Abort,
            payload: vec![ABORT_PROTOCOL]
        }]
    );
    let bad_kind = run_receive(
        &st,
        &cache,
        encode_frame(WireKind::Offer, &offer_payload(9, 1, 0)).unwrap(),
    );
    assert_eq!(bad_kind.result.unwrap_err().kind(), BtErrorKind::Protocol);
    assert_eq!(bad_kind.outbound[0].kind, WireKind::Abort);
    let empty_bad = run_receive(&st, &cache, encode_frame(WireKind::Empty, &[1]).unwrap());
    assert_eq!(empty_bad.result.unwrap_err().kind(), BtErrorKind::Protocol);
    let unexpected_first = run_receive(&st, &cache, encode_frame(WireKind::Allow, &[]).unwrap());
    assert_eq!(unexpected_first.result.unwrap_err().kind(), BtErrorKind::Protocol);
    assert_eq!(unexpected_first.outbound[0].kind, WireKind::Abort);
    assert!(fs::read_dir(&cache).unwrap().next().is_none());
}

#[test]
fn abort_business_errors_keep_connection_synchronized() {
    let dir = TestDir::new("abort-error");
    let cache = dir.cache();
    let st = settings(1, 1);
    let text = Content::Text("abc".into());
    let run = run_send(
        &st,
        encode_all(&[(WireKind::Allow, Vec::new()), (WireKind::Abort, vec![ABORT_ERROR])]),
        Some(&text),
    );
    assert!(run.result.is_ok());
    let kinds: Vec<WireKind> = run.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer, WireKind::Data, WireKind::End]);
    assert_eq!(error_texts(&run.events), vec!["对端中止传输"]);
    assert!(!completed(&run.events, true));

    let inbound = encode_all(&[
        (WireKind::Offer, offer_payload(0, 2, 0)),
        (WireKind::Data, b"ab".to_vec()),
        (WireKind::Abort, vec![ABORT_ERROR]),
    ]);
    let run = run_receive(&st, &cache, inbound);
    assert!(run.result.is_ok());
    assert!(run.applied.is_empty());
    assert_eq!(
        run.outbound,
        vec![WireFrame {
            kind: WireKind::Allow,
            payload: Vec::new()
        }]
    );
    assert_eq!(error_texts(&run.events), vec!["对端中止传输"]);
}

#[test]
fn duplex_truncation_returns_err_and_cleans_cache() {
    let dir = TestDir::new("duplex-trunc");
    let cache = dir.cache();
    fs::write(cache.join("keep.txt"), b"old").unwrap();
    let st = settings(1, 1);
    let (mut sender_stream, mut peer_stream) = pipe_pair();
    let sender_result = thread::scope(|scope| {
        let peer_handle = scope.spawn(move || {
            let offer = read_frame(&mut peer_stream, &|| true).unwrap();
            assert_eq!(offer.kind, WireKind::Offer);
            peer_stream.close_stream().unwrap();
        });
        let active = || true;
        let noop = |_: ShareEvent| {};
        let transfer = Transfer {
            settings: &st,
            cache: &cache,
            active: &active,
            emit: &noop,
        };
        let result = transfer.send(&mut sender_stream, Some(&Content::Text("body".into())), &|| true);
        peer_handle.join().unwrap();
        result
    });
    assert!(sender_result.is_err());
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);

    let (mut receiver_stream, mut peer_stream) = pipe_pair();
    let applied = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let cache_ref: &Path = &cache;
    let receive_result = thread::scope(|scope| {
        let peer_handle = scope.spawn(move || {
            peer_stream
                .write_all(&encode_frame(WireKind::Offer, &offer_payload(1, 4, 1)).unwrap())
                .unwrap();
            let allow = read_frame(&mut peer_stream, &|| true).unwrap();
            assert_eq!(allow.kind, WireKind::Allow);
            peer_stream
                .write_all(&encode_frame(WireKind::Manifest, &manifest_payload(&[(b"a.bin", 4)])).unwrap())
                .unwrap();
            let confirmed = read_frame(&mut peer_stream, &|| true).unwrap();
            assert_eq!(confirmed.kind, WireKind::ManifestOk);
            peer_stream
                .write_all(&encode_frame(WireKind::Data, &[1, 2]).unwrap())
                .unwrap();
            peer_stream.close_stream().unwrap();
        });
        let sink = events.clone();
        let emit = move |event: ShareEvent| {
            if let Ok(mut list) = sink.lock() {
                list.push(event);
            }
        };
        let active = || true;
        let transfer = Transfer {
            settings: &st,
            cache: cache_ref,
            active: &active,
            emit: &emit,
        };
        let mut apply = |content: Content| {
            if let Ok(mut list) = applied.lock() {
                list.push(content);
            }
            Ok(())
        };
        let result = transfer.receive(&mut receiver_stream, &mut apply);
        peer_handle.join().unwrap();
        result
    });
    assert!(receive_result.is_err());
    assert!(applied.lock().unwrap().is_empty());
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
    assert_eq!(fs::read(cache.join("keep.txt")).unwrap(), b"old");
    assert!(clip_dirs(&cache).is_empty());
}

#[test]
fn authorization_is_rechecked_before_offer_after_allow_and_after_manifest_ok() {
    let st = settings(1, 1);
    let none_calls = AtomicUsize::new(0);
    let run = run_send_authorized(&st, Vec::new(), None, || {
        none_calls.fetch_add(1, Ordering::SeqCst);
        false
    });
    assert!(run.result.is_ok());
    assert_eq!(
        run.outbound,
        vec![WireFrame {
            kind: WireKind::Empty,
            payload: Vec::new()
        }]
    );
    assert_eq!(none_calls.load(Ordering::SeqCst), 0);

    let item = Content::Text("secret-body".into());
    let calls = AtomicUsize::new(0);
    let authorized = || {
        calls.fetch_add(1, Ordering::SeqCst);
        false
    };
    let run = run_send_authorized(&st, Vec::new(), Some(&item), authorized);
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Canceled);
    assert_eq!(
        run.outbound,
        vec![WireFrame {
            kind: WireKind::Abort,
            payload: vec![ABORT_CANCELED]
        }]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(run.events.is_empty());

    let calls = AtomicUsize::new(0);
    let authorized = || calls.fetch_add(1, Ordering::SeqCst) < 2;
    let run = run_send_authorized(
        &st,
        encode_frame(WireKind::Allow, &[]).unwrap(),
        Some(&item),
        authorized,
    );
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Canceled);
    let kinds: Vec<WireKind> = run.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer, WireKind::Abort]);
    assert_eq!(run.outbound[1].payload, vec![ABORT_CANCELED]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(run.events.is_empty());

    let dir = TestDir::new("auth");
    let source_dir = dir.source_dir();
    let file_item = Content::Files(vec![write_source(&source_dir.join("note.txt"), b"data")]);
    let calls = AtomicUsize::new(0);
    let authorized = || calls.fetch_add(1, Ordering::SeqCst) < 2;
    let run = run_send_authorized(
        &st,
        encode_frame(WireKind::Allow, &[]).unwrap(),
        Some(&file_item),
        authorized,
    );
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Canceled);
    let kinds: Vec<WireKind> = run.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer, WireKind::Abort]);
    assert_eq!(run.outbound[1].payload, vec![ABORT_CANCELED]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(run.events.is_empty());

    let calls = AtomicUsize::new(0);
    let authorized = || calls.fetch_add(1, Ordering::SeqCst) < 3;
    let inbound = encode_all(&[(WireKind::Allow, Vec::new()), (WireKind::ManifestOk, Vec::new())]);
    let run = run_send_authorized(&st, inbound, Some(&file_item), authorized);
    assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Canceled);
    let kinds: Vec<WireKind> = run.outbound.iter().map(|frame| frame.kind).collect();
    assert_eq!(kinds, vec![WireKind::Offer, WireKind::Manifest, WireKind::Abort]);
    assert_eq!(run.outbound[2].payload, vec![ABORT_CANCELED]);
    assert!(run
        .outbound
        .iter()
        .all(|frame| frame.kind != WireKind::Data && frame.kind != WireKind::End));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert!(run.events.is_empty());
}

#[test]
fn partial_frame_reads_preserve_offset_across_would_block() {
    struct Chunked {
        chunks: Vec<Result<Vec<u8>, std::io::ErrorKind>>,
    }
    impl std::io::Read for Chunked {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.chunks.is_empty() {
                return Ok(0);
            }
            match self.chunks.remove(0) {
                Ok(bytes) => {
                    let count = buffer.len().min(bytes.len());
                    buffer[..count].copy_from_slice(&bytes[..count]);
                    if count < bytes.len() {
                        self.chunks.insert(0, Ok(bytes[count..].to_vec()));
                    }
                    Ok(count)
                }
                Err(kind) => Err(std::io::Error::from(kind)),
            }
        }
    }
    let frame = encode_frame(WireKind::Data, b"half-frame-body").unwrap();
    let chunks = vec![
        Ok(frame[..3].to_vec()),
        Err(std::io::ErrorKind::WouldBlock),
        Ok(frame[3..9].to_vec()),
        Err(std::io::ErrorKind::TimedOut),
        Ok(frame[9..].to_vec()),
    ];
    let mut reader = Chunked { chunks };
    let decoded = read_frame(&mut reader, &|| true).unwrap();
    assert_eq!(decoded.kind, WireKind::Data);
    assert_eq!(decoded.payload, b"half-frame-body");
}

#[test]
fn write_timeout_does_not_resend_partial_frame() {
    use crate::clipboard::wire::write_all_active;
    use bt_transport::{TransportResult, TransportStream};
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    struct TimeoutStream {
        state: Arc<Mutex<(Vec<u8>, usize)>>,
    }
    impl Read for TimeoutStream {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }
    impl Write for TimeoutStream {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            let mut state = self.state.lock().unwrap();
            state.1 += 1;
            if state.1 == 1 {
                let count = buffer.len().min(4);
                state.0.extend_from_slice(&buffer[..count]);
                Ok(count)
            } else {
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "模拟写超时"))
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl TransportStream for TimeoutStream {
        fn set_timeouts(
            &mut self,
            _: Option<std::time::Duration>,
            _: Option<std::time::Duration>,
        ) -> TransportResult<()> {
            Ok(())
        }
        fn peer(&self) -> Option<bt_core::DeviceId> {
            None
        }
        fn close_stream(&mut self) -> TransportResult<()> {
            Ok(())
        }
    }
    let state = Arc::new(Mutex::new((Vec::new(), 0usize)));
    let mut stream = TimeoutStream { state: state.clone() };
    let bytes = encode_frame(WireKind::Data, b"payload").unwrap();
    let error = write_all_active(&mut stream, &|| true, &bytes).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    let (written, calls) = state.lock().unwrap().clone();
    assert_eq!(written.len(), 4, "只保留首次部分写入的字节");
    assert_eq!(calls, 2, "写超时后不得重新发送整帧");
    assert_eq!(written, bytes[..4]);
}

#[test]
fn partial_frame_stalled_beyond_idle_budget_reports_timeout() {
    struct PrefixThenStall {
        sent: bool,
    }
    impl std::io::Read for PrefixThenStall {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !self.sent {
                let prefix = [7u8, 0, 0];
                let count = buffer.len().min(prefix.len());
                buffer[..count].copy_from_slice(&prefix[..count]);
                self.sent = true;
                return Ok(count);
            }
            Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "模拟半帧后停顿"))
        }
    }
    let mut reader = PrefixThenStall { sent: false };
    let started = std::time::Instant::now();
    let error = read_frame(&mut reader, &|| true).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(started.elapsed() >= crate::clipboard::wire::IDLE_TIMEOUT / 2);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[test]
fn transfer_pauses_and_aborts_when_boundary_denies_mid_data() {
    let dir = TestDir::new("boundary-data");
    let cache = dir.cache();
    let st = settings(1, 1);
    let text = Content::Text("a".repeat(CHUNK_SIZE * 3));
    let events = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let boundary_calls = Arc::new(AtomicUsize::new(0));
    let events_sink = events.clone();
    let boundary_counter = boundary_calls.clone();
    let boundary = move || {
        let current = boundary_counter.fetch_add(1, Ordering::SeqCst) + 1;
        current <= 1
    };
    let authorized = {
        let calls = calls.clone();
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            true
        }
    };
    let mut stream = MockStream::new(None, encode_frame(WireKind::Allow, &[]).unwrap());
    let watcher = stream.clone();
    let emit = move |event: ShareEvent| {
        events_sink.lock().unwrap().push(event);
    };
    let active = || true;
    let transfer = Transfer {
        settings: &st,
        cache: &cache,
        active: &active,
        emit: &emit,
    };
    let result = transfer.send_with_boundary(&mut stream, Some(&text), &authorized, &boundary);
    assert_eq!(result.unwrap_err().kind(), BtErrorKind::Canceled);
    let kinds: Vec<WireKind> = parse_frames(&watcher.written())
        .into_iter()
        .map(|frame| frame.kind)
        .collect();
    assert!(kinds.contains(&WireKind::Offer));
    assert!(kinds.contains(&WireKind::Abort), "{kinds:?}");
    assert_eq!(
        kinds.iter().filter(|kind| **kind == WireKind::Data).count(),
        1,
        "边界拒绝后不得继续发送剩余数据块"
    );
    assert!(!kinds.contains(&WireKind::End));
    assert!(calls.load(Ordering::SeqCst) >= 2);
}

#[test]
fn file_send_rechecks_boundary_after_slow_read_before_data_frame() {
    let dir = TestDir::new("slow-file-boundary");
    let cache = dir.cache();
    let st = settings(1, 1);
    let source_dir = dir.source_dir();
    let path = write_source(&source_dir.join("slow.txt"), b"payload");
    let item = Content::Files(vec![path]);
    let mut inbound = Vec::new();
    inbound.extend_from_slice(&encode_frame(WireKind::Allow, &[]).unwrap());
    inbound.extend_from_slice(&encode_frame(WireKind::ManifestOk, &[]).unwrap());
    let mut stream = MockStream::new(None, inbound);
    let watcher = stream.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_sink = events.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let boundary_calls = Arc::new(AtomicUsize::new(0));
    let boundary_counter = boundary_calls.clone();
    let boundary = move || {
        let current = boundary_counter.fetch_add(1, Ordering::SeqCst) + 1;
        current < 3
    };
    let authorized = move || {
        calls.fetch_add(1, Ordering::SeqCst);
        true
    };
    let emit = move |event: ShareEvent| {
        events_sink.lock().unwrap().push(event);
    };
    let active = || true;
    let transfer = Transfer {
        settings: &st,
        cache: &cache,
        active: &active,
        emit: &emit,
    };
    let error = transfer
        .send_with_boundary(&mut stream, Some(&item), &authorized, &boundary)
        .unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Canceled);
    let frames = parse_frames(&watcher.written());
    let kinds: Vec<WireKind> = frames.iter().map(|frame| frame.kind).collect();
    assert!(kinds.contains(&WireKind::Offer), "{kinds:?}");
    assert!(kinds.contains(&WireKind::Manifest), "{kinds:?}");
    assert!(kinds.contains(&WireKind::Abort), "{kinds:?}");
    assert_eq!(
        kinds.iter().filter(|kind| **kind == WireKind::Data).count(),
        0,
        "读文件后边界拒绝不得发送 Data：{kinds:?}"
    );
    assert!(!kinds.contains(&WireKind::End));
    assert!(boundary_calls.load(Ordering::SeqCst) >= 3);
}

#[test]
fn plan_source_completion_forces_fresh_authorized_check_before_offer() {
    let dir = TestDir::new("slow-plan-boundary");
    let cache = dir.cache();
    let st = settings(1, 1);
    let source_dir = dir.source_dir();
    let path = write_source(&source_dir.join("slow-plan.txt"), b"planned");
    let item = Content::Files(vec![path]);
    let mut stream = MockStream::new(None, encode_frame(WireKind::Allow, &[]).unwrap());
    let watcher = stream.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_sink = events.clone();
    let checked = Arc::new(AtomicUsize::new(0));
    let authorized_counter = checked.clone();
    let authorized = move || authorized_counter.fetch_add(1, Ordering::SeqCst) == 0;
    let boundary_counter = checked.clone();
    let boundary = move || boundary_counter.load(Ordering::SeqCst) == 0;
    let emit = move |event: ShareEvent| {
        events_sink.lock().unwrap().push(event);
    };
    let active = || true;
    let transfer = Transfer {
        settings: &st,
        cache: &cache,
        active: &active,
        emit: &emit,
    };
    let error = transfer
        .send_with_boundary(&mut stream, Some(&item), &authorized, &boundary)
        .unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Canceled);
    assert_eq!(
        checked.load(Ordering::SeqCst),
        2,
        "plan_source 前后必须各调用一次强制授权闭包"
    );
    let kinds: Vec<WireKind> = parse_frames(&watcher.written())
        .into_iter()
        .map(|frame| frame.kind)
        .collect();
    assert!(
        !kinds.contains(&WireKind::Offer),
        "plan_source 后强制授权失败不得发送 Offer：{kinds:?}"
    );
    assert!(kinds.contains(&WireKind::Abort), "{kinds:?}");
    assert_eq!(events.lock().unwrap().len(), 0);
}

#[test]
fn stream_read_enforces_idle_budget_without_blocking_for_read_timeout() {
    use crate::clipboard::wire::read_frame_stream;
    use bt_transport::{TransportResult, TransportStream};
    use std::io::{Read, Write};

    struct TimedStall {
        prefix: Vec<u8>,
        read_timeout: Duration,
        max_requested: Arc<Mutex<Duration>>,
    }
    impl Read for TimedStall {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if !self.prefix.is_empty() {
                let count = buffer.len().min(self.prefix.len());
                buffer[..count].copy_from_slice(&self.prefix[..count]);
                self.prefix.drain(..count);
                return Ok(count);
            }
            let wait = self.read_timeout.min(Duration::from_millis(25));
            std::thread::sleep(wait);
            Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "模拟停顿"))
        }
    }
    impl Write for TimedStall {
        fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
            Ok(0)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl TransportStream for TimedStall {
        fn set_timeouts(&mut self, read: Option<Duration>, _: Option<Duration>) -> TransportResult<()> {
            let timeout = read.unwrap_or(Duration::ZERO);
            self.read_timeout = timeout;
            let mut max = self.max_requested.lock().unwrap();
            if timeout > *max {
                *max = timeout;
            }
            Ok(())
        }
        fn peer(&self) -> Option<bt_core::DeviceId> {
            None
        }
        fn close_stream(&mut self) -> TransportResult<()> {
            Ok(())
        }
    }
    let max_requested = Arc::new(Mutex::new(Duration::ZERO));
    let mut stream = TimedStall {
        prefix: vec![7, 0, 0],
        read_timeout: Duration::from_secs(20),
        max_requested: max_requested.clone(),
    };
    let started = std::time::Instant::now();
    let error = read_frame_stream(&mut stream, &|| true).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "空闲预算不得被 20s 读超时放大：{elapsed:?}"
    );
    assert!(
        *max_requested.lock().unwrap() <= crate::clipboard::wire::IDLE_TIMEOUT,
        "每次读超时应收紧到剩余空闲预算"
    );
}

#[test]
fn local_issue_round_rechecks_authorization_after_plan_source_before_empty() {
    let dir = TestDir::new("local-issue-auth");
    let cache = dir.cache();
    let st = settings(1, 1);
    let checks = Arc::new(AtomicUsize::new(0));
    let authorized = {
        let checks = checks.clone();
        move || checks.fetch_add(1, Ordering::SeqCst) == 0
    };
    let mut stream = MockStream::new(None, Vec::new());
    let watcher = stream.clone();
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_sink = events.clone();
    let emit = move |event: ShareEvent| {
        events_sink.lock().unwrap().push(event);
    };
    let active = || true;
    let transfer = Transfer {
        settings: &st,
        cache: &cache,
        active: &active,
        emit: &emit,
    };
    let item = Content::Files(Vec::new());
    let error = transfer
        .send_with_boundary(&mut stream, Some(&item), &authorized, &authorized)
        .unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Canceled);
    assert_eq!(
        checks.load(Ordering::SeqCst),
        2,
        "plan_source 前后必须各检查一次授权，错误分支同样适用"
    );
    let kinds: Vec<WireKind> = parse_frames(&watcher.written())
        .into_iter()
        .map(|frame| frame.kind)
        .collect();
    assert_eq!(kinds, vec![WireKind::Abort], "未授权时不得发送 Empty：{kinds:?}");
    assert!(events.lock().unwrap().is_empty(), "未授权时不得发布本地错误事件");
}

#[test]
fn apply_unsupported_returns_error_without_generic_write_error() {
    let dir = TestDir::new("apply-unsupported");
    let cache = dir.cache();
    let st = settings(1, 1);
    let inbound = encode_all(&[
        (WireKind::Offer, offer_payload(0, 0, 0)),
        (WireKind::End, 0u64.to_le_bytes().to_vec()),
    ]);
    let run = run_receive_with(&st, &cache, inbound, |_| {
        Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ))
    });
    let error = run.result.unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Unsupported);
    assert!(
        run.events.is_empty(),
        "Unsupported 不得发出通用写入失败 Error：{:?}",
        run.events
    );
    let complete: Vec<_> = run
        .outbound
        .iter()
        .filter(|frame| frame.kind == WireKind::Complete)
        .collect();
    assert_eq!(complete.len(), 1, "{:?}", run.outbound);
    assert_eq!(complete[0].payload, vec![1, 1], "应尽力发送 Complete(failed, apply)");
}
