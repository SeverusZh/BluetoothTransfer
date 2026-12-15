use std::fs;
use std::io::{Read, Write};
use std::sync::atomic::AtomicU64;
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use bt_api::clipboard::{Content, Kind};
use bt_transport::mock::{pipe_pair, MockStream, MockTransport, PipeStream};
use bt_transport::DiscoveredDevice;

use super::*;

const A: DeviceId = DeviceId::from_bytes([1; 6]);
const B: DeviceId = DeviceId::from_bytes([2; 6]);
const THIRD: DeviceId = DeviceId::from_bytes([3; 6]);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "bt-clip-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Desktop {
    value: Mutex<Option<Content>>,
    revision: AtomicU64,
    writes: AtomicU64,
    reads: AtomicU64,
}

impl Desktop {
    fn copy(&self, value: Content) {
        let mut current = self.value.lock().unwrap();
        *current = Some(value);
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    fn text(&self, text: &str) {
        self.copy(Content::Text(text.into()));
    }
}

impl Clipboard for Desktop {
    fn revision(&self) -> Option<u64> {
        Some(self.revision.load(Ordering::SeqCst))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        self.copy(content);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct Link(PipeStream, DeviceId);

impl Read for Link {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(bytes)
    }
}

impl Write for Link {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl TransportStream for Link {
    fn set_timeouts(&mut self, _: Option<Duration>, _: Option<Duration>) -> Result<(), BtError> {
        self.0.set_timeouts(Some(Duration::from_secs(3)), None)
    }

    fn peer(&self) -> Option<DeviceId> {
        Some(self.1)
    }

    fn close_stream(&mut self) -> Result<(), BtError> {
        self.0.close_stream()
    }
}

fn transport(peer: DeviceId) -> MockTransport {
    MockTransport::new(vec![DiscoveredDevice {
        id: peer,
        name: "test".into(),
        rssi: None,
        paired: true,
        connected: true,
        channels: vec![],
    }])
}

fn endpoint(peer: DeviceId, board: Arc<Desktop>, root: &Scratch) -> (Worker, Sharing) {
    let (events, rx) = bounded(128);
    let (wake, stop) = bounded(1);
    let active = Arc::new(AtomicBool::new(true));
    let worker = Worker {
        settings: ClipboardSettings {
            enabled: true,
            peer: Some(peer),
            ..Default::default()
        },
        peer,
        cache: root.0.join(peer.to_hex()),
        clipboard: board,
        events,
        active: active.clone(),
        stop,
    };
    (
        worker,
        Sharing {
            events: rx,
            active,
            wake,
        },
    )
}

fn wait(share: &Sharing, accept: impl Fn(&ShareEvent) -> bool) -> ShareEvent {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let event = share.events.recv_deadline(deadline).expect("没有收到预期的共享事件");
        assert!(!matches!(event, ShareEvent::Disconnected), "意外断线");
        if accept(&event) {
            return event;
        }
    }
}

fn online(root: &Scratch, a: Arc<Desktop>, b: Arc<Desktop>, run: impl FnOnce(&Sharing, &Sharing)) {
    let (mut client, first) = endpoint(B, a, root);
    client.settings.text_mib = 2;
    let (server, second) = endpoint(A, b, root);
    let (left, right) = pipe_pair();
    thread::scope(|scope| {
        scope.spawn(move || client.handle(&transport(B), Box::new(Link(left, B)), true));
        scope.spawn(move || server.handle(&transport(A), Box::new(Link(right, A)), false));
        wait(&first, |e| e == &ShareEvent::Connected);
        wait(&second, |e| e == &ShareEvent::Connected);
        run(&first, &second);
        drop(first);
        drop(second);
    });
}

#[test]
fn only_mutually_selected_paired_hosts_can_begin_observing() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    board.text("private");
    let (worker, _share) = endpoint(B, board.clone(), &root);
    for (id, radio) in [
        (None, transport(B)),
        (Some(THIRD), transport(B)),
        (Some(B), MockTransport::default()),
    ] {
        let mut stream = MockStream::new(id, b"BTCLIP\x01?".to_vec());
        assert!(worker.session(&radio, &mut stream, false).is_err());
        assert!(stream.written().is_empty());
    }
    let mut stream = MockStream::new(Some(B), b"rejected".to_vec());
    assert!(worker.session(&transport(B), &mut stream, true).is_err());
    assert_eq!(stream.written(), b"BTCLIP\x01?");
    assert_eq!(board.reads.load(Ordering::SeqCst), 0);
    assert_eq!(board.writes.load(Ordering::SeqCst), 0);
}

#[test]
fn new_copies_sync_in_both_directions_without_echo_or_replay() {
    let root = Scratch::new();
    let (a, b) = (Arc::new(Desktop::default()), Arc::new(Desktop::default()));
    for round in 1..=2 {
        a.text("离线 A");
        b.text("离线 B");
        online(&root, a.clone(), b.clone(), |first, second| {
            a.text("离线 A");
            wait(second, |e| matches!(e, ShareEvent::Completed { sending: false, .. }));
            assert_eq!(b.read().unwrap(), Some(Content::Text("离线 A".into())));
            b.text("双向同步 👋");
            wait(first, |e| matches!(e, ShareEvent::Completed { sending: false, .. }));
            assert_eq!(a.read().unwrap(), Some(Content::Text("双向同步 👋".into())));
            assert_eq!(a.writes.load(Ordering::SeqCst), round);
            assert_eq!(b.writes.load(Ordering::SeqCst), round);
        });
    }
}

#[test]
fn peer_limit_rejects_then_files_can_be_pasted_in_the_same_session() {
    let root = Scratch::new();
    let (a, b) = (Arc::new(Desktop::default()), Arc::new(Desktop::default()));
    b.text("keep");
    online(&root, a.clone(), b.clone(), |first, second| {
        a.text(&"中".repeat(350_000));
        wait(first, |e| {
            matches!(
                e,
                ShareEvent::TooLarge {
                    sending: true,
                    remote: true,
                    ..
                }
            )
        });
        wait(second, |e| matches!(e, ShareEvent::TooLarge { sending: false, .. }));
        assert_eq!(b.read().unwrap(), Some(Content::Text("keep".into())));
        let files = [root.0.join("a.txt"), root.0.join("空 文件")];
        fs::write(&files[0], b"paste me").unwrap();
        fs::write(&files[1], []).unwrap();
        a.copy(Content::Files(files.to_vec()));
        wait(second, |e| {
            matches!(
                e,
                ShareEvent::Completed {
                    kind: Kind::Files,
                    sending: false,
                    ..
                }
            )
        });
        let Some(Content::Files(paths)) = b.read().unwrap() else {
            panic!("未收到文件")
        };
        assert_eq!(paths.len(), 2);
        assert_ne!(paths, files);
        assert_eq!(fs::read(&paths[0]).unwrap(), b"paste me");
        assert!(fs::read(&paths[1]).unwrap().is_empty());
        assert_eq!(b.writes.load(Ordering::SeqCst), 1);
        assert_eq!(a.writes.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn independent_settings_fail_closed_and_leave_normal_configuration_intact() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let mut cfg = load_settings(&paths).unwrap();
    assert!(!cfg.enabled);
    assert_eq!((cfg.text_mib, cfg.files_mib), (1, 20));
    cfg.enabled = true;
    assert!(save_settings(&paths, &cfg).is_err());
    cfg.peer = Some(B);
    cfg.files_mib = 40;
    save_settings(&paths, &cfg).unwrap();
    assert!(!paths.config_file.exists());
    assert_eq!(load_settings(&paths).unwrap(), cfg);
    cfg.text_mib = 0;
    assert!(save_settings(&paths, &cfg).is_err());
    assert_eq!(load_settings(&paths).unwrap().text_mib, 1);
    fs::write(
        paths.config_file.with_file_name("clipboard.toml"),
        "enabled=true\npeer='000000000000'\n",
    )
    .unwrap();
    assert!(load_settings(&paths).is_err());
}

#[test]
fn expired_cache_preserves_current_selection_and_unrelated_directories() {
    let root = Scratch::new();
    let board = Desktop::default();
    let expired = root.0.join("clip-1765812345678-1-1");
    let current = root.0.join("clip-1765812345679-1-2");
    let unrelated = root.0.join("clip-not-owned");
    for dir in [&expired, &current, &unrelated] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("a.txt"), b"keep").unwrap();
    }
    board.copy(Content::Files(vec![current.join("a.txt")]));
    cache::prune(&root.0, &board);
    assert!(expired.is_dir());
    cache::prune_at(
        &root.0,
        &board,
        std::time::SystemTime::now() + Duration::from_secs(90000),
    );
    assert!(!expired.exists());
    assert!(current.join("a.txt").exists());
    assert!(unrelated.join("a.txt").exists());
}

#[test]
fn listener_ignores_others_and_rebaselines_on_the_next_connection() {
    use bt_transport::RfcommService;
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    radio.set_local_address(Some(B));
    thread::scope(|scope| {
        scope.spawn(|| worker.serve(&radio).unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !radio.is_listening() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(radio.service_uuid().as_deref(), Some(CLIPBOARD_UUID));
        let wrong = MockStream::new(Some(THIRD), b"BTCLIP\x01?".to_vec());
        assert!(radio.deliver(Box::new(wrong.clone())));
        for copy in ["连接前", "离线时"] {
            board.text(copy);
            let (mut peer, server) = pipe_pair();
            peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
            assert!(radio.deliver(Box::new(Link(server, A))));
            peer.write_all(b"BTCLIP\x01?").unwrap();
            let mut ack = [0; 8];
            peer.read_exact(&mut ack).unwrap();
            assert_eq!(&ack, b"BTCLIP\x01!");
            wait(&share, |e| *e == ShareEvent::Connected);
            let empty = [7, 0, 0, 0, 0x43, 1, 1];
            for _ in 0..3 {
                peer.write_all(&empty).unwrap();
                let mut response = [0; 7];
                peer.read_exact(&mut response).unwrap();
                assert_eq!(response, empty);
            }
            peer.close_stream().unwrap();
            assert_eq!(
                share.events.recv_timeout(Duration::from_secs(2)).unwrap(),
                ShareEvent::Disconnected
            );
        }
        assert!(wrong.written().is_empty());
        assert_eq!(board.reads.load(Ordering::SeqCst), 0);
        drop(share);
    });
    assert!(!radio.is_listening());
}

#[test]
fn unpair_before_end_prevents_publication() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        wait(&share, |e| *e == ShareEvent::Connected);
        let mut ack = [0; 8];
        peer.read_exact(&mut ack).unwrap();
        peer.write_all(&[20, 0, 0, 0, 0x43, 1, 2, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        let mut allow = [0; 7];
        peer.read_exact(&mut allow).unwrap();
        assert_eq!(allow[6], 3);
        radio.set_devices(vec![]);
        peer.write_all(&[8, 0, 0, 0, 0x43, 1, 8, b'x']).unwrap();
        peer.write_all(&[15, 0, 0, 0, 0x43, 1, 9, 1, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
    });
    assert_eq!(board.writes.load(Ordering::SeqCst), 0);
}

#[test]
fn sender_checks_pairing_again_after_remote_accepts() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(B, board.clone(), &root);
    let radio = transport(B);
    let (client, mut peer) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(client, B)), true));
        let mut hello = [0; 8];
        peer.read_exact(&mut hello).unwrap();
        peer.write_all(b"BTCLIP\x01!").unwrap();
        wait(&share, |e| *e == ShareEvent::Connected);
        board.text("不要发送");
        let mut header = [0; 7];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(Instant::now() < deadline, "没有收到传输请求");
            peer.read_exact(&mut header).unwrap();
            if header[6] == 2 {
                break;
            }
            assert_eq!(header[6], 1);
            peer.write_all(&header).unwrap();
        }
        let mut offer = [0; 13];
        peer.read_exact(&mut offer).unwrap();
        radio.set_devices(vec![]);
        peer.write_all(&[7, 0, 0, 0, 0x43, 1, 3]).unwrap();
        let mut response = vec![];
        peer.read_to_end(&mut response).unwrap();
        assert_eq!(response, [8, 0, 0, 0, 0x43, 1, 11, 1]);
    });
}
