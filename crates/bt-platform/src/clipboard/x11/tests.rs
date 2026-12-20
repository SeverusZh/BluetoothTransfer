use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bt_core::BtErrorKind;
use x11rb::protocol::xproto::{BackingStore, EventMask, ImageOrder, Screen, Setup};
use x11rb::rust_connection::{DefaultStream, Stream};

use super::connection::{
    connect_tcp_address, connect_unix_name, connect_unix_target, display_targets, load_auth, load_auth_with,
    parse_x11_display, resolve_host_with, BoundedStream, HostResolver, ResolverFn, X11Target,
};
use super::incr::append_limited;
use super::uri::{parse_file_uri_list, parse_local_file_uri};
use super::*;
use crate::clipboard::{Clipboard, ClipboardContent, SystemClipboard};

const ATOM_CLIPBOARD: u32 = 10;
const ATOM_TARGETS: u32 = 11;
const ATOM_TARGETS_PROPERTY: u32 = 12;
const ATOM_INCR: u32 = 13;
const ATOM_UTF8: u32 = 14;
const ATOM_TIMESTAMP: u32 = 15;
const ATOM_DATA_PROPERTY: u32 = 16;
const ATOM_URI_LIST: u32 = 17;
const ATOM_SERVER_TIME_PROPERTY: u32 = 19;

static AUTH_READ_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn atom_for(name: &[u8]) -> u32 {
    match name {
        b"CLIPBOARD" => ATOM_CLIPBOARD,
        b"TARGETS" => ATOM_TARGETS,
        b"BT_CLIPBOARD_TARGETS" => ATOM_TARGETS_PROPERTY,
        b"INCR" => ATOM_INCR,
        b"UTF8_STRING" => ATOM_UTF8,
        b"TIMESTAMP" => ATOM_TIMESTAMP,
        b"BT_CLIPBOARD_DATA" => ATOM_DATA_PROPERTY,
        b"text/uri-list" => ATOM_URI_LIST,
        b"BT_CLIPBOARD_SERVER_TIME" => ATOM_SERVER_TIME_PROPERTY,
        other => 200 + u32::from(other.first().copied().unwrap_or(0)),
    }
}

struct FakeRequest {
    opcode: u8,
    data: u8,
    sequence: u16,
    bytes: Vec<u8>,
}

impl FakeRequest {
    fn u16_at(&self, offset: usize) -> u16 {
        u16::from_ne_bytes([self.bytes[offset], self.bytes[offset + 1]])
    }

    fn u32_at(&self, offset: usize) -> u32 {
        u32::from_ne_bytes([
            self.bytes[offset],
            self.bytes[offset + 1],
            self.bytes[offset + 2],
            self.bytes[offset + 3],
        ])
    }

    fn intern_name(&self) -> Vec<u8> {
        let length = self.u16_at(4) as usize;
        self.bytes[8..8 + length].to_vec()
    }

    fn send_event_payload(&self) -> [u8; 32] {
        let mut payload = [0u8; 32];
        payload.copy_from_slice(&self.bytes[12..44]);
        payload
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangePropertyRecord {
    window: u32,
    property: u32,
    type_atom: u32,
    format: u8,
    data: Vec<u8>,
}

struct FakeServer {
    stream: TcpStream,
    next_sequence: u16,
    peer_closed: bool,
}

impl FakeServer {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            next_sequence: 1,
            peer_closed: false,
        }
    }

    fn last_sequence(&self) -> u16 {
        self.next_sequence.wrapping_sub(1)
    }

    fn read_request(&mut self) -> io::Result<Option<FakeRequest>> {
        if self.peer_closed {
            return Ok(None);
        }
        let mut header = [0u8; 4];
        match self.stream.read_exact(&mut header) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        let opcode = header[0];
        let data = header[1];
        let length = u16::from_ne_bytes([header[2], header[3]]) as usize;
        let mut bytes = header.to_vec();
        if length == 0 {
            let mut extended = [0u8; 4];
            self.stream.read_exact(&mut extended)?;
            let total = u32::from_ne_bytes(extended) as usize * 4;
            let mut rest = vec![0u8; total.saturating_sub(8)];
            self.stream.read_exact(&mut rest)?;
            bytes.extend_from_slice(&extended);
            bytes.extend_from_slice(&rest);
        } else {
            let mut rest = vec![0u8; length * 4 - 4];
            self.stream.read_exact(&mut rest)?;
            bytes.extend_from_slice(&rest);
        }
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        Ok(Some(FakeRequest {
            opcode,
            data,
            sequence,
            bytes,
        }))
    }

    fn expect(&mut self, opcode: u8) -> FakeRequest {
        let request = self.read_request().unwrap().expect("X11 客户端提前关闭连接");
        assert_eq!(
            request.opcode, opcode,
            "请求 opcode 不符：期望 {opcode} 实际 {}",
            request.opcode
        );
        request
    }

    fn write_packet(&mut self, packet: &[u8]) {
        if self.peer_closed {
            return;
        }
        match self.stream.write_all(packet).and_then(|()| self.stream.flush()) {
            Ok(()) => {}
            Err(error) if matches!(error.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) => {
                // 客户端完成断言后主动关闭连接，夹具据此结束事件循环而不掩盖测试断言。
                self.peer_closed = true;
            }
            Err(error) => panic!("假 X11 服务端写入失败：{error}"),
        }
    }

    fn send_intern_reply(&mut self, request: &FakeRequest, atom: u32) {
        let mut reply = vec![0u8; 32];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        reply[8..12].copy_from_slice(&atom.to_ne_bytes());
        self.write_packet(&reply);
    }

    fn send_get_selection_owner_reply(&mut self, request: &FakeRequest, owner: u32) {
        let mut reply = vec![0u8; 32];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        reply[8..12].copy_from_slice(&owner.to_ne_bytes());
        self.write_packet(&reply);
    }

    fn send_get_atom_name_reply(&mut self, request: &FakeRequest, name: &[u8]) {
        let padded = name.len().div_ceil(4) * 4;
        let mut reply = vec![0u8; 32 + padded];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        reply[4..8].copy_from_slice(&(padded as u32 / 4).to_ne_bytes());
        reply[8..10].copy_from_slice(&(name.len() as u16).to_ne_bytes());
        reply[32..32 + name.len()].copy_from_slice(name);
        self.write_packet(&reply);
    }

    fn send_get_property_reply(
        &mut self,
        request: &FakeRequest,
        type_atom: u32,
        format: u8,
        value: &[u8],
        bytes_after: u32,
    ) {
        let padded = value.len().div_ceil(4) * 4;
        let mut reply = vec![0u8; 32 + padded];
        reply[0] = 1;
        reply[1] = format;
        reply[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        reply[4..8].copy_from_slice(&(padded as u32 / 4).to_ne_bytes());
        reply[8..12].copy_from_slice(&type_atom.to_ne_bytes());
        reply[12..16].copy_from_slice(&bytes_after.to_ne_bytes());
        let value_len = if format == 32 {
            value.len() as u32 / 4
        } else {
            value.len() as u32
        };
        reply[16..20].copy_from_slice(&value_len.to_ne_bytes());
        reply[32..32 + value.len()].copy_from_slice(value);
        self.write_packet(&reply);
    }

    fn send_get_input_focus_reply(&mut self, request: &FakeRequest) {
        let mut reply = vec![0u8; 32];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        reply[8..12].copy_from_slice(&1u32.to_ne_bytes());
        self.write_packet(&reply);
    }

    fn send_query_extension_reply(&mut self, request: &FakeRequest, major: u8, first_event: u8) {
        let mut reply = vec![0u8; 32];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        reply[8] = 1;
        reply[9] = major;
        reply[10] = first_event;
        reply[11] = first_event;
        self.write_packet(&reply);
    }

    fn send_xfixes_query_version_reply(&mut self, request: &FakeRequest, major: u32, minor: u32) {
        let mut reply = vec![0u8; 32];
        reply[0] = 1;
        reply[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        reply[8..12].copy_from_slice(&major.to_ne_bytes());
        reply[12..16].copy_from_slice(&minor.to_ne_bytes());
        self.write_packet(&reply);
    }

    fn send_error(&mut self, request: &FakeRequest, code: u8, major: u8, minor: u16) {
        let mut packet = vec![0u8; 32];
        packet[1] = code;
        packet[2..4].copy_from_slice(&request.sequence.to_ne_bytes());
        packet[8..10].copy_from_slice(&minor.to_ne_bytes());
        packet[10] = major;
        self.write_packet(&packet);
    }

    fn send_property_notify(&mut self, window: u32, atom: u32, time: u32, state: u8) {
        let mut packet = vec![0u8; 32];
        packet[0] = 28;
        packet[2..4].copy_from_slice(&self.last_sequence().to_ne_bytes());
        packet[4..8].copy_from_slice(&window.to_ne_bytes());
        packet[8..12].copy_from_slice(&atom.to_ne_bytes());
        packet[12..16].copy_from_slice(&time.to_ne_bytes());
        packet[16] = state;
        self.write_packet(&packet);
    }

    fn send_selection_notify(&mut self, time: u32, requestor: u32, selection: u32, target: u32, property: u32) {
        let mut packet = vec![0u8; 32];
        packet[0] = 31;
        packet[2..4].copy_from_slice(&self.last_sequence().to_ne_bytes());
        packet[4..8].copy_from_slice(&time.to_ne_bytes());
        packet[8..12].copy_from_slice(&requestor.to_ne_bytes());
        packet[12..16].copy_from_slice(&selection.to_ne_bytes());
        packet[16..20].copy_from_slice(&target.to_ne_bytes());
        packet[20..24].copy_from_slice(&property.to_ne_bytes());
        self.write_packet(&packet);
    }

    fn send_selection_request(
        &mut self,
        time: u32,
        owner: u32,
        requestor: u32,
        selection: u32,
        target: u32,
        property: u32,
    ) {
        let mut packet = vec![0u8; 32];
        packet[0] = 30;
        packet[2..4].copy_from_slice(&self.last_sequence().to_ne_bytes());
        packet[4..8].copy_from_slice(&time.to_ne_bytes());
        packet[8..12].copy_from_slice(&owner.to_ne_bytes());
        packet[12..16].copy_from_slice(&requestor.to_ne_bytes());
        packet[16..20].copy_from_slice(&selection.to_ne_bytes());
        packet[20..24].copy_from_slice(&target.to_ne_bytes());
        packet[24..28].copy_from_slice(&property.to_ne_bytes());
        self.write_packet(&packet);
    }

    fn send_selection_clear(&mut self, time: u32, owner: u32, selection: u32) {
        let mut packet = vec![0u8; 32];
        packet[0] = 29;
        packet[2..4].copy_from_slice(&self.last_sequence().to_ne_bytes());
        packet[4..8].copy_from_slice(&time.to_ne_bytes());
        packet[8..12].copy_from_slice(&owner.to_ne_bytes());
        packet[12..16].copy_from_slice(&selection.to_ne_bytes());
        self.write_packet(&packet);
    }

    fn send_xfixes_selection_notify(
        &mut self,
        first_event: u8,
        subtype: u8,
        window: u32,
        owner: u32,
        selection: u32,
        timestamp: u32,
    ) {
        let mut packet = vec![0u8; 32];
        packet[0] = first_event;
        packet[1] = subtype;
        packet[2..4].copy_from_slice(&self.last_sequence().to_ne_bytes());
        packet[4..8].copy_from_slice(&window.to_ne_bytes());
        packet[8..12].copy_from_slice(&owner.to_ne_bytes());
        packet[12..16].copy_from_slice(&selection.to_ne_bytes());
        packet[16..20].copy_from_slice(&timestamp.to_ne_bytes());
        packet[20..24].copy_from_slice(&timestamp.to_ne_bytes());
        self.write_packet(&packet);
    }
}

fn fake_setup(maximum_request_length: u16) -> Setup {
    Setup {
        status: 1,
        protocol_major_version: 11,
        protocol_minor_version: 0,
        length: 0,
        release_number: 0,
        resource_id_base: 0x0200_0000,
        resource_id_mask: 0x001f_ffff,
        motion_buffer_size: 0,
        maximum_request_length,
        image_byte_order: ImageOrder::LSB_FIRST,
        bitmap_format_bit_order: ImageOrder::LSB_FIRST,
        bitmap_format_scanline_unit: 32,
        bitmap_format_scanline_pad: 32,
        min_keycode: 8,
        max_keycode: 255,
        vendor: b"test".to_vec(),
        pixmap_formats: Vec::new(),
        roots: vec![Screen {
            root: 1,
            backing_stores: BackingStore::NOT_USEFUL,
            root_depth: 24,
            ..Screen::default()
        }],
    }
}

fn fake_connection(timeout: Duration) -> (X11Connection, FakeServer) {
    fake_connection_with_setup(timeout, 4096)
}

fn fake_connection_with_setup(timeout: Duration, maximum_request_length: u16) -> (X11Connection, FakeServer) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server_stream, _) = listener.accept().unwrap();
    let (stream, _) = DefaultStream::from_tcp_stream(client).unwrap();
    let connection = X11Connection::for_connected_stream(
        BoundedStream::with_timeout(stream, timeout),
        fake_setup(maximum_request_length),
    )
    .unwrap();
    (connection, FakeServer::new(server_stream))
}

fn spawn_fake_server(server: FakeServer, script: impl FnOnce(FakeServer) + Send + 'static) -> JoinHandle<()> {
    std::thread::spawn(move || script(server))
}

fn read_incr_text_server(mut server: FakeServer) {
    let chunks: [&[u8]; 3] = [b"hello ", b"world", b""];
    let total: usize = chunks.iter().map(|chunk| chunk.len()).sum();
    let mut property_index = 0usize;
    while let Some(request) = server.read_request().unwrap() {
        match request.opcode {
            16 => {
                let name = request.intern_name();
                server.send_intern_reply(&request, atom_for(&name));
            }
            1 => {}
            24 => {
                server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                );
            }
            20 => {
                let property = request.u32_at(8);
                assert_eq!(property, ATOM_DATA_PROPERTY);
                if property_index == 0 {
                    server.send_get_property_reply(&request, ATOM_INCR, 32, &(total as u32).to_ne_bytes(), 0);
                } else {
                    let chunk = chunks[property_index - 1];
                    server.send_get_property_reply(&request, ATOM_UTF8, 8, chunk, 0);
                }
                property_index += 1;
            }
            19 => {
                let window = request.u32_at(4);
                let property = request.u32_at(8);
                server.send_property_notify(window, property, 0, 1);
                server.send_property_notify(window, property, 0, 0);
            }
            4 => {}
            43 => server.send_get_input_focus_reply(&request),
            other => panic!("unexpected opcode {other}"),
        }
    }
    assert_eq!(property_index, 4, "应读取 INCR 标记、两块数据与零长度结束块");
}

#[test]
fn incr_receive_ignores_delete_notifications_and_reassembles_chunks() {
    let (connection, server) = fake_connection(Duration::from_millis(200));
    let handle = spawn_fake_server(server, read_incr_text_server);
    let clipboard = X11Clipboard { connection, screen: 0 };
    let text = clipboard.read_text(&["UTF8_STRING".to_string()]).unwrap();
    assert_eq!(text, "hello world");
    drop(clipboard);
    handle.join().unwrap();
}

fn serve_incr_text_with_marker(marker: usize, chunks: Vec<&'static [u8]>) -> (Result<String, bt_core::BtError>, usize) {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let deletes = Arc::new(AtomicUsize::new(0));
    let deletes_server = deletes.clone();
    let handle = std::thread::spawn(move || {
        let mut property_index = 0usize;
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                1 | 4 | 43 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => {
                    if property_index == 0 {
                        server.send_get_property_reply(&request, ATOM_INCR, 32, &(marker as u32).to_ne_bytes(), 0);
                    } else {
                        let chunk = chunks.get(property_index - 1).copied().unwrap_or(&[]);
                        server.send_get_property_reply(&request, ATOM_UTF8, 8, chunk, 0);
                    }
                    property_index += 1;
                }
                19 => {
                    if request.u32_at(8) == ATOM_DATA_PROPERTY {
                        deletes_server.fetch_add(1, Ordering::SeqCst);
                    }
                    let window = request.u32_at(4);
                    let property = request.u32_at(8);
                    server.send_property_notify(window, property, 0, 1);
                    server.send_property_notify(window, property, 0, 0);
                }
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let result = clipboard.read_text(&["UTF8_STRING".to_string()]);
    drop(clipboard);
    handle.join().unwrap();
    (result, deletes.load(Ordering::SeqCst))
}

#[test]
fn incr_receive_enforces_announced_lower_bound_and_cleans_property() {
    let (truncated, deletes) = serve_incr_text_with_marker(10, vec![b"abc", b"de", b""]);
    let error = truncated.unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
    assert!(
        error.message().contains("不完整"),
        "截断 INCR 必须报残缺错误：{}",
        error.message()
    );
    assert!(
        deletes >= 4,
        "截断 INCR 收到结束块后仍必须清理属性，实际删除 {deletes} 次"
    );

    let (exact, deletes) = serve_incr_text_with_marker(5, vec![b"ab", b"cde", b""]);
    assert_eq!(exact.unwrap(), "abcde", "实际字节数等于宣布下界必须通过");
    assert!(deletes >= 4);

    let (longer, _) = serve_incr_text_with_marker(4, vec![b"hello ", b"world", b""]);
    assert_eq!(longer.unwrap(), "hello world", "实际字节数超过宣布下界必须通过");
}

#[test]
fn continuous_unrelated_events_cannot_bypass_absolute_deadline() {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let stop = Arc::new(AtomicBool::new(false));
    let stop_server = stop.clone();
    let sent = Arc::new(AtomicUsize::new(0));
    let sent_server = sent.clone();
    let handle = std::thread::spawn(move || {
        let mut packet = [0u8; 32];
        packet[0] = 28;
        packet[2..4].copy_from_slice(&1u16.to_ne_bytes());
        packet[4..8].copy_from_slice(&4242u32.to_ne_bytes());
        packet[8..12].copy_from_slice(&4243u32.to_ne_bytes());
        while !stop_server.load(Ordering::SeqCst) {
            if server.stream.write_all(&packet).is_err() {
                break;
            }
            sent_server.fetch_add(1, Ordering::SeqCst);
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let started = Instant::now();
    let error = clipboard
        .wait_property_notify(1, 2, Instant::now() + Duration::from_millis(120))
        .unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(elapsed >= Duration::from_millis(100), "应等到截止时间：{elapsed:?}");
    assert!(
        elapsed < Duration::from_millis(700),
        "持续无关事件不得绕过绝对截止：{elapsed:?}"
    );

    let started = Instant::now();
    let error = clipboard
        .wait_selection_notify(1, 2, 3, Instant::now() + Duration::from_millis(80))
        .unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(elapsed < Duration::from_millis(600));
    assert!(sent.load(Ordering::SeqCst) > 0);
    stop.store(true, Ordering::SeqCst);
    drop(clipboard);
    handle.join().unwrap();
}

#[test]
fn x11_read_deadlines_are_bounded() {
    let (connection, _server) = fake_connection(Duration::from_millis(100));
    let clipboard = X11Clipboard { connection, screen: 0 };
    let started = Instant::now();
    let property_error = clipboard
        .wait_property_notify(1, 2, Instant::now() + Duration::from_millis(60))
        .unwrap_err();
    assert_eq!(property_error.kind(), BtErrorKind::Timeout);
    let selection_error = clipboard
        .wait_selection_notify(1, 2, 3, Instant::now() + Duration::from_millis(60))
        .unwrap_err();
    assert_eq!(selection_error.kind(), BtErrorKind::Timeout);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[test]
fn x11_timestamp_wait_deadline_is_bounded() {
    let (connection, mut server) = fake_connection(Duration::from_millis(100));
    let mut intern_reply = [0u8; 32];
    intern_reply[0] = 1;
    intern_reply[2..4].copy_from_slice(&1u16.to_ne_bytes());
    intern_reply[8..12].copy_from_slice(&42u32.to_ne_bytes());
    server.write_packet(&intern_reply);
    let started = Instant::now();
    let error = read_server_timestamp(&connection, 1).unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(
        elapsed >= Duration::from_millis(900),
        "应等待属性通知到截止时间：{elapsed:?}"
    );
    assert!(elapsed < Duration::from_millis(1600), "取时等待必须有界：{elapsed:?}");
}

#[test]
fn server_timestamp_requires_new_value_and_rejects_current_time() {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let clipboard_window = 1u32;
    let handle = std::thread::spawn(move || {
        let intern = server.expect(16);
        assert_eq!(intern.intern_name(), b"BT_CLIPBOARD_SERVER_TIME");
        server.send_intern_reply(&intern, ATOM_SERVER_TIME_PROPERTY);
        let change = server.expect(18);
        let record = ChangePropertyRecord {
            window: change.u32_at(4),
            property: change.u32_at(8),
            type_atom: change.u32_at(12),
            format: change.bytes[16],
            data: change.bytes[24..].to_vec(),
        };
        assert_eq!(record.window, clipboard_window);
        assert_eq!(record.property, ATOM_SERVER_TIME_PROPERTY);
        server.send_property_notify(clipboard_window, ATOM_SERVER_TIME_PROPERTY, 0x1111, 1);
        std::thread::sleep(Duration::from_millis(1150));
    });
    let error = read_server_timestamp(&connection, clipboard_window).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout, "仅 DELETE 通知不得结束取时");
    handle.join().unwrap();

    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let handle = std::thread::spawn(move || {
        let intern = server.expect(16);
        server.send_intern_reply(&intern, ATOM_SERVER_TIME_PROPERTY);
        let _change = server.expect(18);
        server.send_property_notify(clipboard_window, ATOM_SERVER_TIME_PROPERTY, 0, 0);
        let delete = server.expect(19);
        assert_eq!(delete.u32_at(8), ATOM_SERVER_TIME_PROPERTY);
    });
    let error = read_server_timestamp(&connection, clipboard_window).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Io);
    assert!(error.message().contains("CURRENT_TIME"));
    handle.join().unwrap();
}

fn handshake_observer_extension(server: &mut FakeServer) -> FakeRequest {
    let query_extension = server.expect(98);
    assert_eq!(
        &query_extension.bytes[8..8 + query_extension.u16_at(4) as usize],
        b"XFIXES"
    );
    server.send_query_extension_reply(&query_extension, 130, 100);
    let query_version = server.expect(130);
    assert_eq!(query_version.data, 0);
    server.send_xfixes_query_version_reply(&query_version, 5, 0);
    let intern = server.expect(16);
    assert_eq!(intern.intern_name(), b"CLIPBOARD");
    server.send_intern_reply(&intern, ATOM_CLIPBOARD);
    let select = server.expect(130);
    assert_eq!(select.data, 2);
    select
}

#[test]
fn observer_xfixes_select_failure_never_reports_valid_revision() {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let handle = std::thread::spawn(move || {
        let select = handshake_observer_extension(&mut server);
        server.send_error(&select, 8, 130, 2);
        let focus = server.expect(43);
        server.send_get_input_focus_reply(&focus);
    });
    let observer = Observer::open_on(connection, 0);
    assert!(observer.is_none(), "XFixes 注册失败不得伪装为有效观察者");
    handle.join().unwrap();
}

#[test]
fn observer_counts_only_clipboard_xfixes_events_and_rebuilds_after_disconnect() {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let handle = std::thread::spawn(move || {
        let select = handshake_observer_extension(&mut server);
        let focus = server.expect(43);
        server.send_get_input_focus_reply(&focus);
        let _ = select;
        for _ in 0..2 {
            let owner = server.expect(23);
            assert_eq!(owner.u32_at(4), ATOM_CLIPBOARD);
            server.send_xfixes_selection_notify(100, 0, 1, 55, ATOM_CLIPBOARD, 10);
            server.send_xfixes_selection_notify(100, 0, 1, 56, 999, 11);
            server.send_property_notify(1, 123, 12, 0);
            server.send_get_selection_owner_reply(&owner, 0);
        }
        std::thread::sleep(Duration::from_millis(200));
    });
    let mut observer = Observer::open_on(connection, 0).expect("XFixes 注册成功后应返回观察者");
    let first = observer.current().expect("仅统计 CLIPBOARD 的 XFixes 事件");
    let second = observer.current().expect("每次选区变更都应推进序号");
    assert!(first > 0);
    assert!(second > first);
    handle.join().unwrap();

    let mut slot = Some(observer);
    let mut opened = 0usize;
    let revision = refresh_observer(
        || {
            opened += 1;
            None
        },
        &mut slot,
    );
    assert!(revision.is_none());
    assert!(slot.is_none(), "断连后必须清空缓存槽位");
    let _ = refresh_observer(
        || {
            opened += 1;
            None
        },
        &mut slot,
    );
    assert_eq!(opened, 1, "清空后下一次必须允许重建");
}

#[test]
fn observer_revision_stays_monotonic_across_reconnect() {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let handle = std::thread::spawn(move || {
        let _select = handshake_observer_extension(&mut server);
        let focus = server.expect(43);
        server.send_get_input_focus_reply(&focus);
        let owner = server.expect(23);
        assert_eq!(owner.u32_at(4), ATOM_CLIPBOARD);
        server.send_get_selection_owner_reply(&owner, 0);
        let owner = server.expect(23);
        assert_eq!(owner.u32_at(4), ATOM_CLIPBOARD);
        server.send_xfixes_selection_notify(100, 0, 1, 55, ATOM_CLIPBOARD, 10);
        server.send_get_selection_owner_reply(&owner, 0);
        let owner = server.expect(23);
        assert_eq!(owner.u32_at(4), ATOM_CLIPBOARD);
        server.send_error(&owner, 3, 23, 0);
        std::thread::sleep(Duration::from_millis(100));
    });
    let observer = Observer::open_on(connection, 0).expect("XFixes 注册成功后应返回观察者");
    let mut slot = Some(observer);
    let r1 = refresh_observer(|| None, &mut slot).expect("首次观察应返回序号");
    let r2 = refresh_observer(|| None, &mut slot).expect("选区变更后应返回新序号");
    assert!(r1 >= 1);
    assert!(r2 > r1);

    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let rebuild_handle = std::thread::spawn(move || {
        let _select = handshake_observer_extension(&mut server);
        let focus = server.expect(43);
        server.send_get_input_focus_reply(&focus);
        let owner = server.expect(23);
        assert_eq!(owner.u32_at(4), ATOM_CLIPBOARD);
        server.send_get_selection_owner_reply(&owner, 0);
        std::thread::sleep(Duration::from_millis(100));
    });
    assert!(
        refresh_observer(|| None, &mut slot).is_none(),
        "断连失效时必须清空旧观察者"
    );
    assert!(slot.is_none());
    let r3 = refresh_observer(|| Observer::open_on(connection, 0), &mut slot).expect("重建观察者应返回序号");
    assert!(r3 > r2);
    assert!(r3 > r1);
    assert_ne!(r3, 1);
    assert_ne!(r3, r1);
    handle.join().unwrap();
    rebuild_handle.join().unwrap();
}

#[test]
fn targets_via_incr_returns_atom_names() {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let handle = std::thread::spawn(move || {
        let marker_bytes: Vec<u8> = [20u32, 21, 22].iter().flat_map(|atom| atom.to_ne_bytes()).collect();
        let marker_len = marker_bytes.len() as u32;
        let mut property_index = 0usize;
        let names: HashMap<u32, &[u8]> = [
            (20, &b"UTF8_STRING"[..]),
            (21, &b"text/plain"[..]),
            (22, &b"image/png"[..]),
        ]
        .into_iter()
        .collect();
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                23 => server.send_get_selection_owner_reply(&request, 77),
                1 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => {
                    match property_index {
                        0 => server.send_get_property_reply(&request, ATOM_INCR, 32, &marker_len.to_ne_bytes(), 0),
                        1 => server.send_get_property_reply(
                            &request,
                            u32::from(AtomEnum::ATOM),
                            32,
                            &marker_bytes[..8],
                            0,
                        ),
                        2 => server.send_get_property_reply(
                            &request,
                            u32::from(AtomEnum::ATOM),
                            32,
                            &marker_bytes[8..],
                            0,
                        ),
                        _ => server.send_get_property_reply(&request, u32::from(AtomEnum::ATOM), 32, &[], 0),
                    }
                    property_index += 1;
                }
                19 => {
                    let window = request.u32_at(4);
                    let property = request.u32_at(8);
                    server.send_property_notify(window, property, 0, 1);
                    server.send_property_notify(window, property, 0, 0);
                }
                17 => {
                    let atom = request.u32_at(4);
                    let name = names.get(&atom).copied().expect("未知 atom");
                    server.send_get_atom_name_reply(&request, name);
                }
                4 => {}
                43 => server.send_get_input_focus_reply(&request),
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let targets = clipboard.targets().unwrap();
    assert_eq!(targets, vec!["UTF8_STRING", "text/plain", "image/png"]);
    drop(clipboard);
    handle.join().unwrap();
}

#[test]
fn target_expectation_requires_atom_format_and_word_aligned_values() {
    let targets = PropertyExpectation::targets();
    assert!(targets
        .validate_direct(&PropertyValue {
            type_atom: u32::from(AtomEnum::ATOM),
            format: 32,
            value: vec![0; 4],
        })
        .is_ok());
    assert!(targets
        .validate_direct(&PropertyValue {
            type_atom: u32::from(AtomEnum::ATOM),
            format: 32,
            value: vec![0; 2],
        })
        .is_err());
    assert!(targets
        .validate_chunk(&PropertyValue {
            type_atom: ATOM_UTF8,
            format: 32,
            value: vec![0; 4],
        })
        .is_err());
    assert!(targets
        .validate_chunk(&PropertyValue {
            type_atom: u32::from(AtomEnum::ATOM),
            format: 8,
            value: vec![0; 4],
        })
        .is_err());
    let bytes = PropertyExpectation::bytes(ATOM_UTF8, vec![ATOM_UTF8]);
    assert!(bytes
        .validate_direct(&PropertyValue {
            type_atom: ATOM_UTF8,
            format: 8,
            value: vec![1],
        })
        .is_ok());
    assert!(bytes
        .validate_direct(&PropertyValue {
            type_atom: u32::from(AtomEnum::ATOM),
            format: 8,
            value: vec![1],
        })
        .is_err());
    assert!(bytes
        .validate_direct(&PropertyValue {
            type_atom: ATOM_UTF8,
            format: 32,
            value: vec![0; 4],
        })
        .is_err());
}

#[test]
fn incr_chunks_reject_wrong_type_and_format_and_clean_property() {
    for (chunk_type, chunk_format, chunk_value) in [
        (ATOM_UTF8, 32u8, vec![1u8, 0, 0, 0, 2, 0, 0, 0]),
        (u32::from(AtomEnum::ATOM), 8u8, vec![1u8, 0, 0, 0, 2, 0, 0, 0]),
    ] {
        let (connection, mut server) = fake_connection(Duration::from_millis(200));
        let deletes = Arc::new(AtomicUsize::new(0));
        let deletes_server = deletes.clone();
        let handle = std::thread::spawn(move || {
            let mut property_index = 0usize;
            while let Some(request) = server.read_request().unwrap() {
                match request.opcode {
                    16 => {
                        let name = request.intern_name();
                        server.send_intern_reply(&request, atom_for(&name));
                    }
                    23 => server.send_get_selection_owner_reply(&request, 77),
                    1 | 4 | 43 => {}
                    24 => server.send_selection_notify(
                        0,
                        request.u32_at(4),
                        request.u32_at(8),
                        request.u32_at(12),
                        request.u32_at(16),
                    ),
                    20 => {
                        if property_index == 0 {
                            server.send_get_property_reply(&request, ATOM_INCR, 32, &8u32.to_ne_bytes(), 0);
                        } else {
                            server.send_get_property_reply(&request, chunk_type, chunk_format, &chunk_value, 0);
                        }
                        property_index += 1;
                    }
                    19 => {
                        if request.u32_at(8) == ATOM_TARGETS_PROPERTY {
                            deletes_server.fetch_add(1, Ordering::SeqCst);
                        }
                        let window = request.u32_at(4);
                        let property = request.u32_at(8);
                        server.send_property_notify(window, property, 0, 1);
                        server.send_property_notify(window, property, 0, 0);
                    }
                    other => panic!("unexpected opcode {other}"),
                }
            }
        });
        let clipboard = X11Clipboard { connection, screen: 0 };
        let error = clipboard.targets().unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
        drop(clipboard);
        handle.join().unwrap();
        assert!(deletes.load(Ordering::SeqCst) >= 2, "非法 TARGETS 分块后必须清理属性");
    }

    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let deletes = Arc::new(AtomicUsize::new(0));
    let deletes_server = deletes.clone();
    let handle = std::thread::spawn(move || {
        let mut property_index = 0usize;
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                1 | 4 | 43 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => {
                    if property_index == 0 {
                        server.send_get_property_reply(&request, ATOM_INCR, 32, &1u32.to_ne_bytes(), 0);
                    } else {
                        server.send_get_property_reply(&request, u32::from(AtomEnum::ATOM), 8, b"x", 0);
                    }
                    property_index += 1;
                }
                19 => {
                    if request.u32_at(8) == ATOM_DATA_PROPERTY {
                        deletes_server.fetch_add(1, Ordering::SeqCst);
                    }
                    let window = request.u32_at(4);
                    let property = request.u32_at(8);
                    server.send_property_notify(window, property, 0, 1);
                    server.send_property_notify(window, property, 0, 0);
                }
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let error = clipboard.read_text(&["UTF8_STRING".into()]).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
    drop(clipboard);
    handle.join().unwrap();
    assert!(deletes.load(Ordering::SeqCst) >= 2, "非法数据分块后必须清理属性");

    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let deletes = Arc::new(AtomicUsize::new(0));
    let deletes_server = deletes.clone();
    let handle = std::thread::spawn(move || {
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                1 | 4 | 43 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => server.send_get_property_reply(&request, u32::from(AtomEnum::ATOM), 8, b"text", 0),
                19 => {
                    if request.u32_at(8) == ATOM_DATA_PROPERTY {
                        deletes_server.fetch_add(1, Ordering::SeqCst);
                    }
                }
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let error = clipboard.read_text(&["UTF8_STRING".into()]).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Io, "直接属性类型不匹配必须拒绝");
    drop(clipboard);
    handle.join().unwrap();
    assert!(deletes.load(Ordering::SeqCst) >= 1, "非法直接属性也必须清理");
}

#[test]
fn targets_rejects_wrong_type_and_too_many_targets() {
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let handle = std::thread::spawn(move || {
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                23 => server.send_get_selection_owner_reply(&request, 77),
                1 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => {
                    server.send_get_property_reply(&request, ATOM_UTF8, 32, &[7u8; 4], 0);
                }
                19 | 4 | 43 => {}
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let error = clipboard.targets().unwrap_err();
    assert!(error.message().contains("TARGETS 格式非法"));
    drop(clipboard);
    handle.join().unwrap();

    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let too_many = vec![9u8; (MAX_TARGETS + 1) * 4];
    let handle = std::thread::spawn(move || {
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                23 => server.send_get_selection_owner_reply(&request, 77),
                1 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => server.send_get_property_reply(&request, u32::from(AtomEnum::ATOM), 32, &too_many, 0),
                19 | 4 | 43 => {}
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let error = clipboard.targets().unwrap_err();
    assert!(error.message().contains("TARGETS 数量超限"));
    drop(clipboard);
    handle.join().unwrap();
}

#[test]
fn incr_receive_rejects_invalid_marker_chunk_format_and_oversized_marker() {
    for (marker_type, marker_format, marker_value, expected_kind) in [
        (ATOM_INCR, 8u8, vec![1u8, 2, 3, 4], BtErrorKind::InvalidArgument),
        (ATOM_UTF8, 32u8, vec![1u8, 0, 0, 0], BtErrorKind::Io),
    ] {
        let (connection, mut server) = fake_connection(Duration::from_millis(200));
        let handle = std::thread::spawn(move || {
            while let Some(request) = server.read_request().unwrap() {
                match request.opcode {
                    16 => {
                        let name = request.intern_name();
                        server.send_intern_reply(&request, atom_for(&name));
                    }
                    1 => {}
                    24 => server.send_selection_notify(
                        0,
                        request.u32_at(4),
                        request.u32_at(8),
                        request.u32_at(12),
                        request.u32_at(16),
                    ),
                    20 => server.send_get_property_reply(&request, marker_type, marker_format, &marker_value, 0),
                    19 | 4 | 43 => {}
                    other => panic!("unexpected opcode {other}"),
                }
            }
        });
        let clipboard = X11Clipboard { connection, screen: 0 };
        let error = clipboard.read_text(&["UTF8_STRING".into()]).unwrap_err();
        assert_eq!(error.kind(), expected_kind, "非法 INCR/直接属性必须拒绝");
        drop(clipboard);
        handle.join().unwrap();
    }

    // 块 format != 8
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let handle = std::thread::spawn(move || {
        let mut chunk_index = 0usize;
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                1 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => {
                    if chunk_index == 0 {
                        server.send_get_property_reply(&request, ATOM_INCR, 32, &4u32.to_ne_bytes(), 0);
                    } else {
                        server.send_get_property_reply(&request, ATOM_UTF8, 32, &4u32.to_ne_bytes(), 0);
                    }
                    chunk_index += 1;
                }
                19 => {
                    let window = request.u32_at(4);
                    let property = request.u32_at(8);
                    if chunk_index == 1 {
                        server.send_property_notify(window, property, 0, 1);
                        server.send_property_notify(window, property, 0, 0);
                    }
                }
                4 | 43 => {}
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let error = clipboard.read_text(&["UTF8_STRING".into()]).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
    drop(clipboard);
    handle.join().unwrap();

    // INCR 标记下界超过 64MB：直接拒绝，不读取数据块
    let (connection, mut server) = fake_connection(Duration::from_millis(200));
    let huge = (crate::clipboard::CLIPBOARD_MAX_BYTES + 1) as u32;
    let handle = std::thread::spawn(move || {
        while let Some(request) = server.read_request().unwrap() {
            match request.opcode {
                16 => {
                    let name = request.intern_name();
                    server.send_intern_reply(&request, atom_for(&name));
                }
                1 => {}
                24 => server.send_selection_notify(
                    0,
                    request.u32_at(4),
                    request.u32_at(8),
                    request.u32_at(12),
                    request.u32_at(16),
                ),
                20 => server.send_get_property_reply(&request, ATOM_INCR, 32, &huge.to_ne_bytes(), 0),
                19 => assert_eq!(request.u32_at(8), ATOM_DATA_PROPERTY),
                4 | 43 => {}
                other => panic!("unexpected opcode {other}"),
            }
        }
    });
    let clipboard = X11Clipboard { connection, screen: 0 };
    let error = clipboard.read_text(&["UTF8_STRING".into()]).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
    assert!(error.message().contains("64MB"));
    drop(clipboard);
    handle.join().unwrap();
}

#[test]
fn checked_append_limit_is_enforced() {
    let mut data = Vec::new();
    append_limited(&mut data, b"abc", 4, "超限").unwrap();
    assert!(append_limited(&mut data, b"de", 4, "超限").is_err());
    assert_eq!(data, b"abc");
}

#[test]
fn incr_send_streams_chunks_after_delete_and_cleans_event_mask() {
    let data = vec![b'x'; 2500];
    let (connection, mut fake) = fake_connection(Duration::from_millis(200));
    let entries: Vec<(u32, Arc<[u8]>)> = vec![(ATOM_UTF8, Arc::from(data.clone()))];
    let expected_chunks: Vec<Vec<u8>> = vec![
        data[..1000].to_vec(),
        data[1000..2000].to_vec(),
        data[2000..2500].to_vec(),
    ];
    let result = std::thread::scope(|scope| {
        let serve = scope.spawn(|| {
            let server = SelectionServer {
                connection: &connection,
                window: 1,
                clipboard: ATOM_CLIPBOARD,
                targets_atom: ATOM_TARGETS,
                timestamp_atom: ATOM_TIMESTAMP,
                incr_atom: ATOM_INCR,
                server_time: 1234,
                max_request_bytes: 1024,
                entries: &entries,
                drain_batch_timeout: X11_OPERATION_TIMEOUT,
                incr_send_timeout: X11_INCR_SEND_TIMEOUT,
            };
            server.serve()
        });
        fake.send_selection_request(5, 1, 77, ATOM_CLIPBOARD, ATOM_UTF8, 88);
        let mask = fake.expect(2);
        assert_eq!(mask.u32_at(4), 77);
        assert_ne!(mask.u32_at(8) & 0x800, 0);
        assert_eq!(mask.u32_at(12), u32::from(EventMask::PROPERTY_CHANGE));
        let sync = fake.expect(43);
        fake.send_get_input_focus_reply(&sync);
        let marker = fake.expect(18);
        let record = parse_change_property(&marker);
        assert_eq!(record.window, 77);
        assert_eq!(record.property, 88);
        assert_eq!(record.type_atom, ATOM_INCR);
        assert_eq!(record.format, 32);
        assert_eq!(record.data, (2500u32).to_ne_bytes());
        let sync = fake.expect(43);
        fake.send_get_input_focus_reply(&sync);
        let notify = parse_selection_notify_send_event(&fake.expect(25));
        assert_eq!(notify.property, 88);
        assert_eq!(notify.requestor, 77);
        assert_eq!(notify.selection, ATOM_CLIPBOARD);
        assert_eq!(notify.target, ATOM_UTF8);

        // 自身写入产生的 NEW_VALUE 必须被忽略：不删除属性就不应发送下一块
        fake.send_property_notify(77, 88, 0, 0);
        std::thread::sleep(Duration::from_millis(40));
        for chunk in &expected_chunks {
            fake.send_property_notify(77, 88, 0, 1);
            let change = fake.expect(18);
            let record = parse_change_property(&change);
            assert_eq!(record.window, 77);
            assert_eq!(record.property, 88);
            assert_eq!(record.type_atom, ATOM_UTF8);
            assert_eq!(record.format, 8);
            assert_eq!(&record.data, chunk);
            let sync = fake.expect(43);
            fake.send_get_input_focus_reply(&sync);
        }
        fake.send_property_notify(77, 88, 0, 1);
        let end = fake.expect(18);
        let record = parse_change_property(&end);
        assert_eq!(record.type_atom, ATOM_UTF8);
        assert_eq!(record.format, 8);
        assert!(record.data.is_empty(), "末块后必须写零长度属性结束");
        let sync = fake.expect(43);
        fake.send_get_input_focus_reply(&sync);
        let clear_mask = fake.expect(2);
        assert_eq!(clear_mask.u32_at(4), 77);
        assert_ne!(clear_mask.u32_at(8) & 0x800, 0);
        assert_eq!(clear_mask.u32_at(12), u32::from(EventMask::NO_EVENT));
        fake.send_selection_clear(9, 1, ATOM_CLIPBOARD);
        serve.join().unwrap()
    });
    assert!(result.is_ok());
}

#[test]
fn selection_clear_aborts_active_incr_transfer_and_clears_event_mask() {
    let data = vec![b'x'; 2500];
    let (connection, mut fake) = fake_connection(Duration::from_millis(200));
    let entries: Vec<(u32, Arc<[u8]>)> = vec![(ATOM_UTF8, Arc::from(data))];
    let result = std::thread::scope(|scope| {
        let serve = scope.spawn(|| {
            let server = SelectionServer {
                connection: &connection,
                window: 1,
                clipboard: ATOM_CLIPBOARD,
                targets_atom: ATOM_TARGETS,
                timestamp_atom: ATOM_TIMESTAMP,
                incr_atom: ATOM_INCR,
                server_time: 1234,
                max_request_bytes: 1024,
                entries: &entries,
                drain_batch_timeout: X11_OPERATION_TIMEOUT,
                incr_send_timeout: X11_INCR_SEND_TIMEOUT,
            };
            server.serve()
        });
        fake.send_selection_request(5, 1, 77, ATOM_CLIPBOARD, ATOM_UTF8, 88);
        let _mask = fake.expect(2);
        let sync = fake.expect(43);
        fake.send_get_input_focus_reply(&sync);
        let marker = fake.expect(18);
        let record = parse_change_property(&marker);
        assert_eq!(record.type_atom, ATOM_INCR);
        let sync = fake.expect(43);
        fake.send_get_input_focus_reply(&sync);
        let notify = parse_selection_notify_send_event(&fake.expect(25));
        assert_eq!(notify.property, 88);
        fake.send_selection_clear(9, 1, ATOM_CLIPBOARD);
        let clear = fake.expect(2);
        assert_eq!(clear.u32_at(4), 77);
        assert_eq!(clear.u32_at(12), u32::from(EventMask::NO_EVENT));
        serve.join().unwrap()
    });
    assert!(result.is_ok());
}

#[test]
fn selection_server_processes_buffered_events_after_batch_deadline_without_fd_readiness() {
    let (connection, mut fake) = fake_connection(Duration::from_millis(200));
    let entries: Vec<(u32, Arc<[u8]>)> = vec![(ATOM_UTF8, Arc::from(&b"hello"[..]))];
    // 将所有事件合并为单次写入后先消费首包，使 x11rb 内部队列保留剩余事件且 fd 不再可读。
    let mut events = Vec::new();
    for (sequence, window, atom) in [(0u16, 4242u32, 4243u32), (1, 4244, 4245)] {
        let mut packet = vec![0u8; 32];
        packet[0] = 28;
        packet[2..4].copy_from_slice(&sequence.to_ne_bytes());
        packet[4..8].copy_from_slice(&window.to_ne_bytes());
        packet[8..12].copy_from_slice(&atom.to_ne_bytes());
        events.extend_from_slice(&packet);
    }
    let mut request = vec![0u8; 32];
    request[0] = 30;
    request[2..4].copy_from_slice(&2u16.to_ne_bytes());
    request[4..8].copy_from_slice(&5u32.to_ne_bytes());
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    request[12..16].copy_from_slice(&77u32.to_ne_bytes());
    request[16..20].copy_from_slice(&ATOM_CLIPBOARD.to_ne_bytes());
    request[20..24].copy_from_slice(&999u32.to_ne_bytes());
    request[24..28].copy_from_slice(&88u32.to_ne_bytes());
    events.extend_from_slice(&request);
    let mut clear = vec![0u8; 32];
    clear[0] = 29;
    clear[2..4].copy_from_slice(&3u16.to_ne_bytes());
    clear[4..8].copy_from_slice(&9u32.to_ne_bytes());
    clear[8..12].copy_from_slice(&1u32.to_ne_bytes());
    clear[12..16].copy_from_slice(&ATOM_CLIPBOARD.to_ne_bytes());
    events.extend_from_slice(&clear);
    fake.write_packet(&events);
    connection
        .stream()
        .wait_readable_until(Instant::now() + Duration::from_millis(500))
        .unwrap();
    let first = connection.poll_for_event().unwrap().expect("首包应可立即读取");
    assert!(matches!(first, Event::PropertyNotify(_)));
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let server = SelectionServer {
            connection: &connection,
            window: 1,
            clipboard: ATOM_CLIPBOARD,
            targets_atom: ATOM_TARGETS,
            timestamp_atom: ATOM_TIMESTAMP,
            incr_atom: ATOM_INCR,
            server_time: 1234,
            max_request_bytes: 1024,
            entries: &entries,
            drain_batch_timeout: Duration::from_nanos(1),
            incr_send_timeout: X11_INCR_SEND_TIMEOUT,
        };
        let _ = sender.send(server.serve());
    });
    let result = match receiver.recv_timeout(Duration::from_secs(2)) {
        Ok(result) => result,
        Err(_) => {
            drop(fake);
            let _ = handle.join();
            panic!("批次截止后 x11rb 已入队事件被 fd poll 无限搁置");
        }
    };
    handle.join().unwrap();
    assert!(result.is_ok(), "处理完已入队事件后应正常退出");
    let notify = parse_selection_notify_send_event(&fake.expect(25));
    assert_eq!(notify.requestor, 77);
    assert_eq!(notify.selection, ATOM_CLIPBOARD);
    assert_eq!(notify.target, 999);
    assert_eq!(notify.property, 0, "未知 target 被处理并回复 NONE");
}

#[test]
fn selection_server_drain_batch_deadline_bounds_continuous_events_and_incr_timeout() {
    let (connection, mut fake) = fake_connection(Duration::from_millis(200));
    let payload: Arc<[u8]> = Arc::from(vec![b'x'; 2500]);
    let entries: Vec<(u32, Arc<[u8]>)> = vec![(ATOM_UTF8, payload)];
    let (sender, receiver) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let server = SelectionServer {
            connection: &connection,
            window: 1,
            clipboard: ATOM_CLIPBOARD,
            targets_atom: ATOM_TARGETS,
            timestamp_atom: ATOM_TIMESTAMP,
            incr_atom: ATOM_INCR,
            server_time: 1234,
            max_request_bytes: 1024,
            entries: &entries,
            drain_batch_timeout: Duration::from_millis(5),
            incr_send_timeout: Duration::from_millis(80),
        };
        let _ = sender.send(server.serve());
    });
    let started = Instant::now();
    fake.send_selection_request(5, 1, 77, ATOM_CLIPBOARD, ATOM_UTF8, 88);
    loop {
        let request = fake.read_request().unwrap().expect("服务端提前断开");
        match request.opcode {
            2 | 18 => {}
            43 => fake.send_get_input_focus_reply(&request),
            25 => {
                let notify = parse_selection_notify_send_event(&request);
                assert_eq!(notify.property, 88);
                break;
            }
            other => panic!("unexpected opcode {other}"),
        }
    }
    let mut flood = vec![0u8; 32 * 32];
    for packet in flood.as_chunks_mut::<32>().0 {
        packet[0] = 28;
        packet[2..4].copy_from_slice(&1u16.to_ne_bytes());
        packet[4..8].copy_from_slice(&4242u32.to_ne_bytes());
        packet[8..12].copy_from_slice(&4243u32.to_ne_bytes());
    }
    let mut cleared_at = None;
    while cleared_at.is_none() {
        fake.stream.write_all(&flood).unwrap();
        fake.stream.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
        loop {
            let mut probe = [0u8; 1];
            match fake.stream.peek(&mut probe) {
                Ok(0) => panic!("服务端意外断开"),
                Ok(_) => {
                    fake.stream.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                    let request = fake.read_request().unwrap().expect("服务端意外断开");
                    match request.opcode {
                        2 => {
                            if request.u32_at(12) == u32::from(EventMask::NO_EVENT) {
                                cleared_at = Some(Instant::now());
                                break;
                            }
                        }
                        43 => fake.send_get_input_focus_reply(&request),
                        other => panic!("unexpected opcode {other}"),
                    }
                }
                Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => break,
                Err(error) => panic!("peek failed: {error}"),
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "持续事件流下 INCR 排空超时必须受控触发"
        );
    }
    let clear_delay = cleared_at.unwrap().duration_since(started);
    assert!(
        clear_delay >= Duration::from_millis(50),
        "INCR 超时不得过早：{clear_delay:?}"
    );
    assert!(
        clear_delay < Duration::from_millis(1000),
        "持续无关事件不得绕过排空批次 deadline：{clear_delay:?}"
    );
    fake.stream.set_read_timeout(None).unwrap();
    fake.send_selection_clear(9, 1, ATOM_CLIPBOARD);
    let result = receiver
        .recv_timeout(Duration::from_secs(2))
        .expect("持续事件流后服务未能及时响应 SelectionClear 退出");
    handle.join().unwrap();
    assert!(result.is_ok());
}

fn parse_change_property(request: &FakeRequest) -> ChangePropertyRecord {
    assert_eq!(request.opcode, 18);
    let format = request.bytes[16];
    let data_len = request.u32_at(20) as usize;
    let bytes_len = data_len * usize::from(format) / 8;
    ChangePropertyRecord {
        window: request.u32_at(4),
        property: request.u32_at(8),
        type_atom: request.u32_at(12),
        format,
        data: request.bytes[24..24 + bytes_len].to_vec(),
    }
}

struct ParsedSelectionNotify {
    requestor: u32,
    selection: u32,
    target: u32,
    property: u32,
}

fn parse_selection_notify_send_event(request: &FakeRequest) -> ParsedSelectionNotify {
    assert_eq!(request.opcode, 25);
    let event = request.send_event_payload();
    assert_eq!(event[0], 31, "必须发送 SelectionNotify 事件");
    ParsedSelectionNotify {
        requestor: u32::from_ne_bytes(event[8..12].try_into().unwrap()),
        selection: u32::from_ne_bytes(event[12..16].try_into().unwrap()),
        target: u32::from_ne_bytes(event[16..20].try_into().unwrap()),
        property: u32::from_ne_bytes(event[20..24].try_into().unwrap()),
    }
}

#[test]
fn incr_send_protocol_error_never_reports_non_none_property_and_direct_max_request_rejects() {
    let (connection, mut fake) = fake_connection(Duration::from_millis(200));
    let entries: Vec<(u32, Arc<[u8]>)> = vec![(ATOM_UTF8, Arc::from(&b"abc"[..]))];
    let result = std::thread::scope(|scope| {
        let serve = scope.spawn(|| {
            let server = SelectionServer {
                connection: &connection,
                window: 1,
                clipboard: ATOM_CLIPBOARD,
                targets_atom: ATOM_TARGETS,
                timestamp_atom: ATOM_TIMESTAMP,
                incr_atom: ATOM_INCR,
                server_time: 1234,
                max_request_bytes: 1024,
                entries: &entries,
                drain_batch_timeout: X11_OPERATION_TIMEOUT,
                incr_send_timeout: X11_INCR_SEND_TIMEOUT,
            };
            server.serve()
        });
        // 直接写入成功
        fake.send_selection_request(5, 1, 77, ATOM_CLIPBOARD, ATOM_UTF8, 88);
        let change = fake.expect(18);
        let record = parse_change_property(&change);
        assert_eq!(record.type_atom, ATOM_UTF8);
        assert_eq!(record.data, b"abc");
        let sync = fake.expect(43);
        fake.send_get_input_focus_reply(&sync);
        let notify = parse_selection_notify_send_event(&fake.expect(25));
        assert_eq!(notify.property, 88);

        // 协议错误：不得发送非 NONE 的 SelectionNotify
        fake.send_selection_request(6, 1, 78, ATOM_CLIPBOARD, ATOM_UTF8, 89);
        let change = fake.expect(18);
        fake.send_error(&change, 3, 18, 0);
        let focus = fake.read_request().unwrap().expect("check 同步请求");
        assert_eq!(focus.opcode, 43);
        let notify = parse_selection_notify_send_event(&fake.expect(25));
        assert_eq!(notify.property, 0, "ChangeProperty 失败绝不能回复非 NONE 属性");
        fake.send_selection_clear(7, 1, ATOM_CLIPBOARD);
        serve.join().unwrap()
    });
    assert!(result.is_ok());

    // 非 INCR 超 max_request_bytes 校验拒绝（timestamp 4 字节需要 28 > 24）
    let (connection, mut fake) = fake_connection(Duration::from_millis(200));
    let entries: Vec<(u32, Arc<[u8]>)> = vec![(ATOM_UTF8, Arc::from(&b"abc"[..]))];
    let result = std::thread::scope(|scope| {
        let serve = scope.spawn(|| {
            let server = SelectionServer {
                connection: &connection,
                window: 1,
                clipboard: ATOM_CLIPBOARD,
                targets_atom: ATOM_TARGETS,
                timestamp_atom: ATOM_TIMESTAMP,
                incr_atom: ATOM_INCR,
                server_time: 1234,
                max_request_bytes: 24,
                entries: &entries,
                drain_batch_timeout: X11_OPERATION_TIMEOUT,
                incr_send_timeout: X11_INCR_SEND_TIMEOUT,
            };
            server.serve()
        });
        fake.send_selection_request(5, 1, 77, ATOM_CLIPBOARD, ATOM_TIMESTAMP, 88);
        let notify = parse_selection_notify_send_event(&fake.expect(25));
        assert_eq!(notify.property, 0, "超 max_request_bytes 的直接写入必须拒绝");
        fake.send_selection_request(6, 1, 77, ATOM_CLIPBOARD, ATOM_UTF8, 89);
        let notify = parse_selection_notify_send_event(&fake.expect(25));
        assert_eq!(notify.property, 0, "无法分块的 INCR 必须拒绝而非假成功");
        fake.send_selection_clear(7, 1, ATOM_CLIPBOARD);
        serve.join().unwrap()
    });
    assert!(result.is_ok());
}

#[test]
fn bounded_stream_poll_times_out_on_hung_fd_and_respects_operation_deadline() {
    let (client, _server) = UnixStream::pair().unwrap();
    let (stream, _) = DefaultStream::from_unix_stream(client).unwrap();
    let bounded = BoundedStream::with_timeout(stream, Duration::from_millis(60));
    let started = Instant::now();
    let error = bounded.poll(x11rb::rust_connection::PollMode::Readable).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(1));

    let (client, _server) = UnixStream::pair().unwrap();
    let (stream, _) = DefaultStream::from_unix_stream(client).unwrap();
    let bounded = BoundedStream::with_timeout(stream, Duration::from_secs(5));
    bounded.set_operation_deadline(Some(Instant::now() + Duration::from_millis(50)));
    let started = Instant::now();
    let error = bounded.poll(x11rb::rust_connection::PollMode::Readable).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(40));
    assert!(
        elapsed < Duration::from_millis(500),
        "必须遵守操作级绝对截止：{elapsed:?}"
    );
}

#[test]
fn slow_trickle_server_fails_within_absolute_deadline() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let (stream, _) = DefaultStream::from_unix_stream(client).unwrap();
    let bounded = BoundedStream::with_timeout(stream, Duration::from_secs(1));
    let deadline = Instant::now() + Duration::from_millis(350);
    bounded.set_operation_deadline(Some(deadline));
    let trickle = std::thread::spawn(move || {
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            if server.write_all(&[0u8]).is_err() {
                break;
            }
            let _ = server.flush();
        }
    });
    let started = Instant::now();
    let result = X11Connection::connect_to_stream_with_auth_info(bounded, 0, Vec::new(), Vec::new());
    let elapsed = started.elapsed();
    let error = x11_map("连接", result.unwrap_err());
    assert_eq!(
        error.kind(),
        BtErrorKind::Timeout,
        "慢滴流服务器必须在总 deadline 内超时"
    );
    assert!(elapsed >= Duration::from_millis(250));
    assert!(
        elapsed < Duration::from_millis(800),
        "不得被多次 poll 无限延长：{elapsed:?}"
    );
    drop(trickle);
}

#[test]
fn x11_handshake_timeout_is_bounded() {
    let (client, _server) = UnixStream::pair().unwrap();
    let (stream, _) = DefaultStream::from_unix_stream(client).unwrap();
    let bounded = BoundedStream::with_timeout(stream, Duration::from_millis(80));
    let started = Instant::now();
    let result = X11Connection::connect_to_stream_with_auth_info(bounded, 0, Vec::new(), Vec::new());
    let error = x11_map("连接", result.unwrap_err());
    assert_eq!(error.kind(), BtErrorKind::Timeout, "握手超时必须归类超时");
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn nonblocking_unix_and_abstract_sockets_connect_within_deadline() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let dir = std::env::temp_dir().join(format!("bt-x11-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("x.sock");
    let path_text = path.to_str().unwrap().to_string();
    let listener = UnixListener::bind(&path).unwrap();
    let stream = connect_unix_target(&path_text, deadline).unwrap();
    let _ = stream.peer_addr().unwrap();
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);

    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        let abstract_name = format!("bt-x11-test-abstract-{}", std::process::id());
        let address = std::os::unix::net::SocketAddr::from_abstract_name(abstract_name.as_bytes()).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        let fd: OwnedFd = connect_unix_name(abstract_name.as_bytes(), true, deadline).unwrap();
        let stream = UnixStream::from(fd);
        assert!(stream.peer_addr().is_ok());
        drop(listener);
    }

    let expired = Instant::now() - Duration::from_millis(1);
    let error = connect_unix_target("/tmp/bt-x11-never-exists.sock", expired).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);

    let tcp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = tcp_listener.local_addr().unwrap();
    let fd = connect_tcp_address(&address, Instant::now() + Duration::from_secs(1)).unwrap();
    assert!(fd.as_raw_fd() >= 0);
    drop(tcp_listener);
}

#[test]
fn display_parser_normalizes_unix_and_direct_paths_without_filesystem_probe() {
    use x11rb::reexports::x11rb_protocol::parse_display::ParsedDisplay;
    let absent = "/nonexistent/bt-x11-display-check-0";
    let cases = [
        (
            "unix:0",
            ParsedDisplay {
                host: String::new(),
                protocol: Some("unix".to_string()),
                display: 0,
                screen: 0,
            },
        ),
        (
            "unix:0.0",
            ParsedDisplay {
                host: String::new(),
                protocol: Some("unix".to_string()),
                display: 0,
                screen: 0,
            },
        ),
        (
            "unix:7.2",
            ParsedDisplay {
                host: String::new(),
                protocol: Some("unix".to_string()),
                display: 7,
                screen: 2,
            },
        ),
        (
            ":0",
            ParsedDisplay {
                host: String::new(),
                protocol: None,
                display: 0,
                screen: 0,
            },
        ),
        (
            "localhost:10.0",
            ParsedDisplay {
                host: "localhost".to_string(),
                protocol: None,
                display: 10,
                screen: 0,
            },
        ),
        (
            "unix/localhost:0",
            ParsedDisplay {
                host: "localhost".to_string(),
                protocol: Some("unix".to_string()),
                display: 0,
                screen: 0,
            },
        ),
        (
            absent,
            ParsedDisplay {
                host: absent.to_string(),
                protocol: Some("unix".to_string()),
                display: 0,
                screen: 0,
            },
        ),
        (
            "/nonexistent/bt-x11-display-check-0.2",
            ParsedDisplay {
                host: absent.to_string(),
                protocol: Some("unix".to_string()),
                display: 0,
                screen: 2,
            },
        ),
        (
            "unix:/nonexistent/bt-x11-display-check-0.2",
            ParsedDisplay {
                host: absent.to_string(),
                protocol: Some("unix".to_string()),
                display: 0,
                screen: 2,
            },
        ),
        (
            "/tmp/launch-xyz/org.x:0",
            ParsedDisplay {
                host: "/tmp/launch-xyz/org.x:0".to_string(),
                protocol: Some("unix".to_string()),
                display: 0,
                screen: 0,
            },
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_x11_display(input).unwrap(),
            expected,
            "纯语法解析不得 stat 或依赖路径存在：{input}"
        );
    }
    for invalid in [
        "",
        "   ",
        "\t:0",
        ":0\n",
        "bad-display",
        ":65536",
        ":0.65536",
        "unix:",
        "unix:65536",
        "unix:-1",
        "unix:0.",
        "unix:0.1.2",
        "unix:bad",
        "/",
        "unix:/",
        "/nonexistent/bt-x11-display-check-0.99999",
    ] {
        assert!(parse_x11_display(invalid).is_err(), "非法 DISPLAY 必须拒绝：{invalid}");
    }
    assert_eq!(
        display_targets(&parse_x11_display("unix:0").unwrap()).unwrap(),
        vec![X11Target::UnixSocket("/tmp/.X11-unix/X0".to_string())]
    );
    assert_eq!(
        display_targets(&parse_x11_display("unix:0.2").unwrap()).unwrap(),
        vec![X11Target::UnixSocket("/tmp/.X11-unix/X0".to_string())]
    );
    assert_eq!(
        display_targets(&parse_x11_display(":0").unwrap()).unwrap(),
        vec![
            X11Target::UnixSocket("/tmp/.X11-unix/X0".to_string()),
            X11Target::TcpHost("localhost".to_string(), 6000),
        ]
    );
    assert_eq!(
        display_targets(&parse_x11_display("unix:/nonexistent/bt-x11-display-check-0.2").unwrap()).unwrap(),
        vec![X11Target::UnixSocket(absent.to_string())]
    );
}

#[test]
fn hostname_resolution_is_single_flight_and_timeout_bounded() {
    let resolver = HostResolver::new();
    let spawn_count = Arc::new(AtomicUsize::new(0));
    let slow_counter = spawn_count.clone();
    let slow: ResolverFn = Arc::new(move |_host, _port| {
        slow_counter.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        Ok(vec!["127.0.0.1:6000".parse().unwrap()])
    });
    std::env::set_var("XAUTHORITY_UNUSED", "1");
    let started = Instant::now();
    let error = resolve_host_with(
        "slow.example",
        6000,
        Instant::now() + Duration::from_millis(80),
        &resolver,
        slow.clone(),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_millis(250));
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    let started = Instant::now();
    let error = resolve_host_with(
        "other.example",
        6000,
        Instant::now() + Duration::from_millis(80),
        &resolver,
        slow,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        started.elapsed() < Duration::from_millis(60),
        "单飞槽位被占用时不得再启动第二个解析线程"
    );
    assert_eq!(spawn_count.load(Ordering::SeqCst), 1);

    std::thread::sleep(Duration::from_millis(320));
    let fast: ResolverFn = Arc::new(|_host, port| {
        Ok(vec![std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port,
        )])
    });
    let addresses = resolve_host_with(
        "fast.example",
        6000,
        Instant::now() + Duration::from_secs(1),
        &resolver,
        fast.clone(),
    )
    .unwrap();
    assert_eq!(addresses.len(), 1);

    // localhost 与 IP 字面量零 DNS
    let panic_resolver: ResolverFn = Arc::new(|_, _| panic!("localhost 与 IP 字面量不得触发 DNS"));
    for host in ["localhost", "127.0.0.1", "::1", "[::1]"] {
        let addresses = resolve_host_with(
            host,
            6000,
            Instant::now() + Duration::from_millis(20),
            &resolver,
            panic_resolver.clone(),
        )
        .unwrap();
        assert!(!addresses.is_empty());
        assert_eq!(addresses[0].port(), 6000);
    }
}

#[test]
fn explicit_xauthority_read_failure_is_reported() {
    let _guard = AUTH_READ_TEST_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    let missing = std::env::temp_dir().join(format!("bt-x11-missing-xauthority-{}", std::process::id()));
    let previous = std::env::var_os("XAUTHORITY");
    std::env::set_var("XAUTHORITY", &missing);
    let error = load_auth(
        x11rb::reexports::x11rb_protocol::xauth::Family::LOCAL,
        b"localhost",
        0,
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Unsupported);
    assert!(error.message().contains("认证"));
    match previous {
        Some(value) => std::env::set_var("XAUTHORITY", value),
        None => std::env::remove_var("XAUTHORITY"),
    }

    let started = Instant::now();
    let error = load_auth_with(
        || {
            std::thread::sleep(Duration::from_millis(300));
            Ok(None)
        },
        true,
        Instant::now() + Duration::from_millis(60),
    )
    .unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(started.elapsed() < Duration::from_millis(250));
}

#[test]
fn blocked_auth_reader_is_bounded_and_recovers_after_release() {
    let _guard = AUTH_READ_TEST_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    let release = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(AtomicUsize::new(0));
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while started.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < wait_deadline, "等待认证读取槽位超时");
        let release_clone = release.clone();
        let started_clone = started.clone();
        let finished_clone = finished.clone();
        let error = load_auth_with(
            move || {
                started_clone.fetch_add(1, Ordering::SeqCst);
                while !release_clone.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                finished_clone.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            },
            true,
            Instant::now() + Duration::from_millis(25),
        )
        .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
    }
    assert_eq!(started.load(Ordering::SeqCst), 1);

    for _ in 0..3 {
        let started_clone = started.clone();
        let call_started = Instant::now();
        let error = load_auth_with(
            move || {
                started_clone.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            },
            true,
            Instant::now() + Duration::from_millis(30),
        )
        .unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(
            call_started.elapsed() < Duration::from_millis(300),
            "槽位被占用时重试必须在剩余预算内返回"
        );
    }
    assert_eq!(
        started.load(Ordering::SeqCst),
        1,
        "阻塞认证读取占用槽位时不得继续派生新线程"
    );

    release.store(true, Ordering::SeqCst);
    let recover_deadline = Instant::now() + Duration::from_secs(2);
    let mut recovered = false;
    while Instant::now() < recover_deadline {
        let started_clone = started.clone();
        let result = load_auth_with(
            move || {
                started_clone.fetch_add(1, Ordering::SeqCst);
                Ok(Some((b"MIT-MAGIC-COOKIE-1".to_vec(), vec![7, 8, 9])))
            },
            true,
            Instant::now() + Duration::from_millis(100),
        );
        match result {
            Ok((name, data)) => {
                assert_eq!(name, b"MIT-MAGIC-COOKIE-1");
                assert_eq!(data, vec![7, 8, 9]);
                recovered = true;
                break;
            }
            Err(error) => assert_eq!(error.kind(), BtErrorKind::Timeout),
        }
    }
    assert!(recovered, "阻塞线程释放后认证读取必须恢复");
    assert_eq!(finished.load(Ordering::SeqCst), 1);
    assert_eq!(started.load(Ordering::SeqCst), 2);
}

#[test]
fn file_uri_encoding_round_trips_through_strict_local_parser() {
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let paths = vec![
            PathBuf::from("/tmp/空 格/a.txt"),
            PathBuf::from("/tmp/raw"),
            PathBuf::from(OsString::from_vec(b"/tmp/\xFF\xFE#file".to_vec())),
        ];
        let encoded = crate::clipboard::encode_linux_file_payload(&paths).unwrap();
        assert_eq!(parse_file_uri_list(&encoded.uri_list, false).unwrap(), paths);
        assert_eq!(parse_file_uri_list(&encoded.gnome, true).unwrap(), paths);
        for path in &paths {
            let uri = crate::clipboard::file_uri(path).unwrap();
            assert_eq!(parse_local_file_uri(uri.as_bytes()).unwrap(), *path);
        }
        assert!(crate::clipboard::file_uri(Path::new("relative.txt")).is_err());
    }
}

#[test]
fn plain_text_target_selection_never_picks_html() {
    let targets = vec!["text/html".to_string(), "text/plain".to_string()];
    assert_eq!(select_plain_text_mime(&targets), Some("text/plain"));
    assert_eq!(select_plain_text_mime(&["text/html".to_string()]), None);
    assert_eq!(select_plain_text_mime(&["image/png".to_string()]), None);
    assert_eq!(decode_text_bytes("UTF8_STRING", "共享".as_bytes()).unwrap(), "共享");
    assert_eq!(decode_text_bytes("STRING", &[0x41, 0x20, 0xE9]).unwrap(), "A é");
    assert!(decode_text_bytes("UTF8_STRING", &[0xFF]).is_err());
}

#[test]
#[ignore = "需要专用 Xvfb，测试会修改该虚拟桌面的剪贴板"]
fn isolated_x11_copy_and_paste() {
    let display = std::env::var("BT_TEST_XVFB").expect("仅在隔离显示器中运行");
    assert_eq!(std::env::var("DISPLAY").as_deref(), Ok(display.as_str()));
    let clipboard = SystemClipboard;
    let mut last = crate::clipboard::revision().unwrap();
    for _ in 0..12 {
        let text = "重复复制 🖇".to_string();
        clipboard.set(ClipboardContent::Text(text.clone())).unwrap();
        let after_write = crate::clipboard::revision().unwrap();
        assert_ne!(after_write, last);
        assert!(clipboard.get_paths().unwrap().is_empty());
        assert_eq!(clipboard.get_text().unwrap(), Some(text));
        assert_eq!(crate::clipboard::revision(), Some(after_write));
        last = after_write;
    }
    let files = vec![std::env::current_exe().unwrap()];
    clipboard.set(ClipboardContent::Paths(files.clone())).unwrap();
    assert_ne!(crate::clipboard::revision(), Some(last));
    assert_eq!(clipboard.get_paths().unwrap(), files);
}
