use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use bt_api::clipboard::{Content, ShareEvent};
use bt_core::{BtError, ClipboardSettings};
use bt_transport::mock::{pipe_pair, MockStream, PipeStream};

use super::transfer::Transfer;
use super::wire::{encode_frame, read_frame, WireFrame, WireKind};

mod files;
mod session;
mod text;
mod wire;

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;
        let path = std::env::temp_dir().join(format!("bt-clipboard-test-{}-{tag}-{sequence}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cache(&self) -> PathBuf {
        let path = self.path.join("cache");
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn source_dir(&self) -> PathBuf {
        let path = self.path.join("src");
        fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn settings(text_mib: u32, files_mib: u32) -> ClipboardSettings {
    ClipboardSettings {
        enabled: true,
        peer: None,
        text_mib,
        files_mib,
    }
}

fn offer_payload(kind: u8, total: u64, count: u32) -> Vec<u8> {
    let mut payload = vec![kind];
    payload.extend_from_slice(&total.to_le_bytes());
    payload.extend_from_slice(&count.to_le_bytes());
    payload
}

fn manifest_payload(entries: &[(&[u8], u64)]) -> Vec<u8> {
    let mut payload = (entries.len() as u32).to_le_bytes().to_vec();
    for (name, size) in entries {
        payload.extend_from_slice(&(name.len() as u16).to_le_bytes());
        payload.extend_from_slice(name);
        payload.extend_from_slice(&size.to_le_bytes());
    }
    payload
}

fn encode_all(frames: &[(WireKind, Vec<u8>)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (kind, payload) in frames {
        bytes.extend_from_slice(&encode_frame(*kind, payload).unwrap());
    }
    bytes
}

fn parse_frames(bytes: &[u8]) -> Vec<WireFrame> {
    let mut reader = Cursor::new(bytes);
    let mut frames = Vec::new();
    while (reader.position() as usize) < bytes.len() {
        frames.push(read_frame(&mut reader, &|| true).unwrap());
    }
    frames
}

fn error_texts(events: &[ShareEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            ShareEvent::Error(message) => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

fn completed(events: &[ShareEvent], sending: bool) -> bool {
    events
        .iter()
        .any(|event| matches!(event, ShareEvent::Completed { sending: flag, .. } if *flag == sending))
}

struct SendRun {
    result: Result<(), BtError>,
    outbound: Vec<WireFrame>,
    events: Vec<ShareEvent>,
}

fn run_send(settings: &ClipboardSettings, inbound: Vec<u8>, item: Option<&Content>) -> SendRun {
    run_send_authorized(settings, inbound, item, || true)
}

fn run_send_authorized<F>(
    settings: &ClipboardSettings,
    inbound: Vec<u8>,
    item: Option<&Content>,
    authorized: F,
) -> SendRun
where
    F: Fn() -> bool,
{
    let mut stream = MockStream::new(None, inbound);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let emit = move |event: ShareEvent| {
        if let Ok(mut list) = sink.lock() {
            list.push(event);
        }
    };
    let active = || true;
    let cache = Path::new("");
    let transfer = Transfer {
        settings,
        cache,
        active: &active,
        emit: &emit,
    };
    let result = transfer.send(&mut stream, item, &authorized);
    let outbound = parse_frames(&stream.written());
    let events = events.lock().map(|list| list.clone()).unwrap_or_default();
    SendRun {
        result,
        outbound,
        events,
    }
}

struct ReceiveRun {
    result: Result<(), BtError>,
    outbound: Vec<WireFrame>,
    events: Vec<ShareEvent>,
    applied: Vec<Content>,
}

fn run_receive_with<F>(settings: &ClipboardSettings, cache: &Path, inbound: Vec<u8>, mut apply: F) -> ReceiveRun
where
    F: FnMut(Content) -> Result<(), BtError>,
{
    let mut stream = MockStream::new(None, inbound);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let emit = move |event: ShareEvent| {
        if let Ok(mut list) = sink.lock() {
            list.push(event);
        }
    };
    let active = || true;
    let transfer = Transfer {
        settings,
        cache,
        active: &active,
        emit: &emit,
    };
    let mut applied = Vec::new();
    let result = transfer.receive(&mut stream, &mut |content| {
        let outcome = apply(content.clone());
        if outcome.is_ok() {
            applied.push(content);
        }
        outcome
    });
    let outbound = parse_frames(&stream.written());
    let events = events.lock().map(|list| list.clone()).unwrap_or_default();
    ReceiveRun {
        result,
        outbound,
        events,
        applied,
    }
}

fn run_receive(settings: &ClipboardSettings, cache: &Path, inbound: Vec<u8>) -> ReceiveRun {
    run_receive_with(settings, cache, inbound, |_| Ok(()))
}

struct RoundOutcome {
    send: Result<(), BtError>,
    receive: Result<(), BtError>,
    applied: Vec<Content>,
    send_events: Vec<ShareEvent>,
    recv_events: Vec<ShareEvent>,
}

fn run_round_on<F>(
    sender_stream: &mut PipeStream,
    receiver_stream: &mut PipeStream,
    send_settings: &ClipboardSettings,
    recv_settings: &ClipboardSettings,
    cache: &Path,
    item: Option<&Content>,
    apply: F,
) -> RoundOutcome
where
    F: FnMut(Content) -> Result<(), BtError> + Send,
{
    let send_events = Arc::new(Mutex::new(Vec::new()));
    let recv_events = Arc::new(Mutex::new(Vec::new()));
    let applied = Arc::new(Mutex::new(Vec::new()));
    let recv_events_thread = recv_events.clone();
    let applied_thread = applied.clone();
    let mut apply = apply;
    let (send_result, receive_result) = thread::scope(|scope| {
        let recv_handle = scope.spawn(move || {
            let emit = |event: ShareEvent| {
                if let Ok(mut list) = recv_events_thread.lock() {
                    list.push(event);
                }
            };
            let active = || true;
            let transfer = Transfer {
                settings: recv_settings,
                cache,
                active: &active,
                emit: &emit,
            };
            let mut wrapper = |content: Content| {
                let outcome = apply(content.clone());
                if outcome.is_ok() {
                    if let Ok(mut list) = applied_thread.lock() {
                        list.push(content);
                    }
                }
                outcome
            };
            transfer.receive(receiver_stream, &mut wrapper)
        });
        let send_sink = send_events.clone();
        let emit = |event: ShareEvent| {
            if let Ok(mut list) = send_sink.lock() {
                list.push(event);
            }
        };
        let active = || true;
        let transfer = Transfer {
            settings: send_settings,
            cache,
            active: &active,
            emit: &emit,
        };
        let authorized = || true;
        let send_result = transfer.send(sender_stream, item, &authorized);
        let receive_result = match recv_handle.join() {
            Ok(result) => result,
            Err(_) => panic!("receiver thread panicked"),
        };
        (send_result, receive_result)
    });
    RoundOutcome {
        send: send_result,
        receive: receive_result,
        applied: applied.lock().map(|list| list.clone()).unwrap_or_default(),
        send_events: send_events.lock().map(|list| list.clone()).unwrap_or_default(),
        recv_events: recv_events.lock().map(|list| list.clone()).unwrap_or_default(),
    }
}

fn run_duplex<F>(
    send_settings: &ClipboardSettings,
    recv_settings: &ClipboardSettings,
    cache: &Path,
    item: Option<&Content>,
    apply: F,
) -> RoundOutcome
where
    F: FnMut(Content) -> Result<(), BtError> + Send,
{
    let (mut sender, mut receiver) = pipe_pair();
    run_round_on(
        &mut sender,
        &mut receiver,
        send_settings,
        recv_settings,
        cache,
        item,
        apply,
    )
}

fn write_source(path: &Path, bytes: &[u8]) -> PathBuf {
    fs::write(path, bytes).unwrap();
    path.to_path_buf()
}

fn clip_dirs(cache: &Path) -> Vec<PathBuf> {
    fs::read_dir(cache)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("clip-"))
        })
        .collect()
}
