use std::fs;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Instant;

use bt_api::clipboard::{Content, Kind, Snapshot, PLATFORM_UNSUPPORTED_PREFIX};
use bt_transport::mock::{pipe_pair, MockStream, MockTransport, PipeStream};
use bt_transport::{
    AcceptHandler, DiscoveredDevice, Discovery, Pairing, PromptHandler, RfcommConnector, RfcommService, TransportResult,
};

use super::session::{ActorBudget, PairState};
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
    read_error: Mutex<Option<BtError>>,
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

    fn fail_reads(&self, error: BtError) {
        if let Ok(mut slot) = self.read_error.lock() {
            *slot = Some(error);
        }
    }
}

impl Clipboard for Desktop {
    fn revision(&self) -> Option<u64> {
        Some(self.revision.load(Ordering::SeqCst))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.read_error.lock().ok().and_then(|slot| slot.clone()) {
            return Err(error);
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        self.copy(content);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

struct NoRevision(Arc<Desktop>);

impl Clipboard for NoRevision {
    fn read(&self) -> Result<Option<Content>, BtError> {
        self.0.read()
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        self.0.write(content)
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

struct NoInterruptLink(Link);

impl Read for NoInterruptLink {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(bytes)
    }
}

impl Write for NoInterruptLink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl TransportStream for NoInterruptLink {
    fn set_timeouts(&mut self, read: Option<Duration>, write: Option<Duration>) -> Result<(), BtError> {
        self.0.set_timeouts(read, write)
    }

    fn peer(&self) -> Option<DeviceId> {
        self.0.peer()
    }

    fn close_stream(&mut self) -> Result<(), BtError> {
        self.0.close_stream()
    }

    fn interrupt_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        None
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

    fn interrupt_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.0.interrupt_handle()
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

fn endpoint(peer: DeviceId, board: Arc<dyn Clipboard>, root: &Scratch) -> (Worker, Sharing) {
    let (events, rx, event_queue) = event_channel();
    let (wake, stop) = bounded(1);
    let active = Arc::new(AtomicBool::new(true));
    let interrupt = Arc::new(Mutex::new(None));
    let worker = Worker {
        settings: ClipboardSettings {
            enabled: true,
            peer: Some(peer),
            ..Default::default()
        },
        peer,
        cache: root.0.join(peer.to_hex()),
        events,
        active: active.clone(),
        stop,
        interrupt: interrupt.clone(),
        logger: None,
        log_dir: root.0.join("clipboard-logs"),
        factory: Arc::new(|| Err(BtError::unsupported("测试未配置传输工厂"))),
        actors: ClipboardActorPool::new(board, Arc::new(ActorBudget::new())),
    };
    (
        worker,
        Sharing {
            events: rx,
            active,
            wake,
            interrupt,
            worker: None,
            event_queue: Some(event_queue),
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

fn wait_any(share: &Sharing, accept: impl Fn(&ShareEvent) -> bool) -> ShareEvent {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let event = share.events.recv_deadline(deadline).expect("没有收到预期的共享事件");
        if accept(&event) {
            return event;
        }
    }
}

fn next_event(share: &Sharing) -> ShareEvent {
    share
        .events
        .recv_timeout(Duration::from_secs(3))
        .expect("等待下一个共享事件超时")
}

fn expect_no_event(share: &Sharing, window: Duration) {
    match share.events.recv_timeout(window) {
        Err(crossbeam_channel::RecvTimeoutError::Timeout) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {}
        Ok(event) => panic!("意外事件：{event:?}"),
    }
}

fn issue_of(share: &Sharing) -> String {
    match share
        .events
        .recv_timeout(Duration::from_secs(2))
        .expect("未收到连接问题事件")
    {
        ShareEvent::ConnectionIssue(reason) => reason,
        other => panic!("应为 ConnectionIssue，实际 {other:?}"),
    }
}

fn assert_no_event(share: &Sharing) {
    if let Some(event) = share.events.try_iter().next() {
        panic!("意外事件：{event:?}");
    }
}

fn wait_listening(transport: &MockTransport) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !transport.is_listening() {
        assert!(Instant::now() < deadline, "监听未启动");
        thread::yield_now();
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
    let current_selection = cache::CurrentClipboard::from_read(board.read());
    cache::prune_paths(&root.0, &current_selection);
    assert!(expired.is_dir());
    cache::prune_paths_at(
        &root.0,
        &current_selection,
        std::time::SystemTime::now() + Duration::from_secs(90000),
    );
    assert!(!expired.exists());
    assert!(current.join("a.txt").exists());
    assert!(unrelated.join("a.txt").exists());
}

#[test]
fn relative_cache_root_preserves_current_batch_against_absolute_clipboard_paths() {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let relative_root = PathBuf::from(format!(
        "bt-relative-cache-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let cache = relative_root.join("clipboard");
    let expired = cache.join("clip-1765812345678-1-1");
    let current = cache.join("clip-1765812345679-1-2");
    for dir in [&expired, &current] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("a.txt"), b"keep").unwrap();
    }
    let absolute_current = std::fs::canonicalize(current.join("a.txt")).unwrap();
    let board = Desktop::default();
    board.copy(Content::Files(vec![absolute_current]));
    assert!(
        !cache.is_absolute() || relative_root.is_relative(),
        "测试应覆盖相对缓存根路径"
    );
    let current_selection = cache::CurrentClipboard::from_read(board.read());
    cache::prune_paths_at(
        &cache,
        &current_selection,
        std::time::SystemTime::now() + Duration::from_secs(90000),
    );
    assert!(!expired.exists(), "过期批次应被清理");
    assert!(
        current.join("a.txt").exists(),
        "绝对化后的在用批次不得因相对根路径比较不一致被误删"
    );
    let _ = fs::remove_dir_all(&relative_root);
}

#[cfg(unix)]
#[test]
fn expired_cache_symlink_to_outside_directory_is_not_followed() {
    let root = Scratch::new();
    let cache_root = root.0.join("cache");
    let outside = root.0.join("outside");
    fs::create_dir(&cache_root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"safe").unwrap();
    let link = cache_root.join("clip-1765812345678-1-1");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let board = Desktop::default();
    board.copy(Content::Files(vec![root.0.join("current.txt")]));
    let current_selection = cache::CurrentClipboard::from_read(board.read());
    cache::prune_paths_at(
        &cache_root,
        &current_selection,
        std::time::SystemTime::now() + Duration::from_secs(90000),
    );
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"safe");
    assert!(fs::symlink_metadata(&link).is_err(), "过期 clip-* 符号链接自身应被清理");

    let swapped = cache_root.join("clip-1765812345679-1-2");
    fs::create_dir(&swapped).unwrap();
    fs::write(swapped.join("inner.txt"), b"x").unwrap();
    let canonical_root = fs::canonicalize(&cache_root).unwrap();
    fs::remove_dir_all(&swapped).unwrap();
    std::os::unix::fs::symlink(&outside, &swapped).unwrap();
    cache::delete_expired_entry(&canonical_root, &swapped, &[]);
    assert_eq!(
        fs::read(outside.join("keep.txt")).unwrap(),
        b"safe",
        "删除阶段替换为符号链接时不得跟随删除缓存根之外的目录"
    );
}

#[test]
fn listener_ignores_others_and_rebaselines_on_the_next_connection() {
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
        peer.write_all(&[8, 0, 0, 0, 0x43, 1, 3]).unwrap();
        let mut response = vec![];
        peer.read_to_end(&mut response).unwrap();
        assert!(
            response.is_empty() || response == [8, 0, 0, 0, 0x43, 1, 11, 1],
            "撤权后应立即关闭流或发送取消中止，且不得发送数据：{response:?}"
        );
        assert!(
            response.len() < 7 || response[6] != 8,
            "撤权后不得发送 Data 帧：{response:?}"
        );
    });
}

fn expect_issue(share: &Sharing, parts: &[&str]) -> String {
    let issue = issue_of(share);
    for part in parts {
        assert!(issue.contains(part), "{issue} 缺少 {part}");
    }
    assert_no_event(share);
    issue
}

#[derive(Default)]
struct Probe {
    local: Option<DeviceId>,
    paired: bool,
    paired_results: Mutex<std::collections::VecDeque<Result<bool, BtError>>>,
    paired_queries: AtomicUsize,
    listening: AtomicBool,
    attempts: AtomicUsize,
    connect_error: Option<BtError>,
    // 持有接受回调以保持其事件通道存活。
    handler: Mutex<Option<AcceptHandler>>,
}

impl Discovery for Probe {
    fn start_scan(&self, _: Option<Duration>) -> TransportResult<()> {
        Ok(())
    }

    fn cancel_scan(&self) -> TransportResult<()> {
        Ok(())
    }

    fn devices(&self) -> Vec<DiscoveredDevice> {
        Vec::new()
    }

    fn local_address(&self) -> Option<DeviceId> {
        self.local
    }

    fn query_paired(&self, _: &DeviceId) -> TransportResult<bool> {
        self.paired_queries.fetch_add(1, Ordering::SeqCst);
        if let Some(result) = self.paired_results.lock().ok().and_then(|mut queue| queue.pop_front()) {
            return result;
        }
        Ok(self.paired)
    }
}

impl Pairing for Probe {
    fn pair(&self, _: &DeviceId) -> TransportResult<()> {
        Err(BtError::unsupported("测试"))
    }

    fn answer(&self, _: bool) -> TransportResult<()> {
        Ok(())
    }

    fn unpair(&self, _: &DeviceId) -> TransportResult<()> {
        Ok(())
    }

    fn set_prompt_handler(&self, _: Option<PromptHandler>) {}
}

impl RfcommConnector for Probe {
    fn connect_channel(&self, _: &DeviceId, _: u8) -> TransportResult<Box<dyn TransportStream>> {
        Err(BtError::unsupported("测试"))
    }

    fn connect_service(&self, _: &DeviceId, _: &str) -> TransportResult<Box<dyn TransportStream>> {
        Err(self.connect_error.clone().unwrap_or_else(|| BtError::not_found("测试")))
    }

    fn find_service(&self, _: &DeviceId, _: &str) -> TransportResult<Option<u8>> {
        Ok(None)
    }
}

impl RfcommService for Probe {
    fn start(&self, _: &str, _: AcceptHandler) -> TransportResult<u8> {
        Err(BtError::unsupported("测试"))
    }

    fn start_with_diagnostics(
        &self,
        _: &str,
        handler: AcceptHandler,
        on_error: Arc<dyn Fn(BtError) + Send + Sync>,
    ) -> TransportResult<u8> {
        if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(BtError::timeout("首次监听失败"));
        }
        self.listening.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = self.handler.lock() {
            *slot = Some(handler);
        }
        on_error(BtError::permission(
            "WinRT 剪贴板接受失败：身份无法确认（HRESULT 0x80070005）",
        ));
        Ok(3)
    }

    fn stop(&self) -> TransportResult<()> {
        self.listening.store(false, Ordering::SeqCst);
        if let Ok(mut slot) = self.handler.lock() {
            *slot = None;
        }
        Ok(())
    }

    fn is_listening(&self) -> bool {
        self.listening.load(Ordering::SeqCst)
    }

    fn channel(&self) -> Option<u8> {
        self.is_listening().then_some(3)
    }
}

fn handshake_issue(
    worker: &Worker,
    share: &Sharing,
    peer: DeviceId,
    stream: MockStream,
    initiator: bool,
    step: &str,
    reason: &str,
) {
    worker.handle(&transport(peer), Box::new(stream), initiator);
    expect_issue(share, &[if initiator { "主动连接：" } else { "监听：" }, step, reason]);
}

#[test]
fn handshake_failures_before_online_report_issues_without_disconnect() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (dialer, dialer_events) = endpoint(B, board.clone(), &root);
    let (listener, listener_events) = endpoint(A, board.clone(), &root);

    handshake_issue(
        &dialer,
        &dialer_events,
        B,
        MockStream::new(Some(B), Vec::new()),
        true,
        "等待握手应答失败",
        "连接提前关闭",
    );
    let stalled = MockStream::new(Some(B), Vec::new());
    stalled.set_stall(true);
    handshake_issue(&dialer, &dialer_events, B, stalled, true, "等待握手应答失败", "超时");
    handshake_issue(
        &dialer,
        &dialer_events,
        B,
        MockStream::new(Some(B), b"rejected".to_vec()),
        true,
        "等待握手应答失败",
        "协议",
    );
    let mut closed = MockStream::new(Some(B), Vec::new());
    closed.close_stream().unwrap();
    handshake_issue(&dialer, &dialer_events, B, closed, true, "写握手请求失败", "连接被重置");

    handshake_issue(
        &listener,
        &listener_events,
        A,
        MockStream::new(Some(A), Vec::new()),
        false,
        "等待握手请求失败",
        "连接提前关闭",
    );
    let stalled = MockStream::new(Some(A), Vec::new());
    stalled.set_stall(true);
    handshake_issue(
        &listener,
        &listener_events,
        A,
        stalled,
        false,
        "等待握手请求失败",
        "超时",
    );
    handshake_issue(
        &listener,
        &listener_events,
        A,
        MockStream::new(Some(A), b"BADPROTO".to_vec()),
        false,
        "等待握手请求失败",
        "协议",
    );
    let mut closed = MockStream::new(Some(A), b"BTCLIP\x01?".to_vec());
    closed.close_stream().unwrap();
    handshake_issue(
        &listener,
        &listener_events,
        A,
        closed,
        false,
        "写握手应答失败",
        "连接被重置",
    );
    assert_eq!(board.reads.load(Ordering::SeqCst), 0);
}

#[test]
fn pre_online_identity_pairing_and_baseline_failures_are_sanitized() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(B, board.clone(), &root);
    worker.handle(&transport(B), Box::new(MockStream::new(Some(THIRD), Vec::new())), true);
    expect_issue(&share, &["主动连接：", "核对对端身份失败", "对端身份不匹配"]);
    worker.handle(&transport(B), Box::new(MockStream::new(None, Vec::new())), true);
    expect_issue(&share, &["主动连接：", "核对对端身份失败", "无法确认对端身份"]);
    worker.handle(
        &MockTransport::default(),
        Box::new(MockStream::new(Some(B), Vec::new())),
        true,
    );
    expect_issue(&share, &["主动连接：", "核对配对状态失败"]);
    worker.handle(&transport(B), Box::new(MockStream::new(Some(THIRD), Vec::new())), false);
    expect_issue(&share, &["监听：", "核对对端身份失败", "对端身份不匹配"]);

    let plain = Arc::new(Desktop::default());
    plain.fail_reads(BtError::new(
        BtErrorKind::Io,
        "读取失败 AA:BB:CC:DD:EE:FF /secret/clip.txt 0x80070490",
    ));
    let watch = super::session::Watch::baseline(Arc::new(NoRevision(plain))).unwrap();
    assert!(
        watch.baseline_snapshot.is_none(),
        "初读失败不得设成 Other 基线或把旧内容当作新复制"
    );
}

#[test]
fn listener_rejects_unknown_peers_and_honors_stop() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(A, board, &root);
    let radio = transport(A);
    radio.set_local_address(Some(B));
    thread::scope(|scope| {
        let worker_thread = scope.spawn(|| worker.serve(&radio).unwrap());
        wait_listening(&radio);
        assert_eq!(
            share.events.recv_timeout(Duration::from_secs(2)).unwrap(),
            ShareEvent::Waiting
        );
        assert_eq!(radio.service_uuid().as_deref(), Some(CLIPBOARD_UUID));
        assert!(radio.deliver(Box::new(MockStream::new(None, Vec::new()))));
        expect_issue(
            &share,
            &["监听：", "核对对端身份失败", "无法确认对端身份", "已拒绝连接"],
        );
        let wrong = MockStream::new(Some(THIRD), Vec::new());
        assert!(radio.deliver(Box::new(wrong.clone())));
        expect_issue(&share, &["监听：", "对端身份不匹配", "已拒绝连接"]);
        assert!(wrong.is_closed());

        for _ in 0..128 {
            worker.emit(ShareEvent::Waiting);
        }
        assert!(radio.deliver(Box::new(MockStream::new(None, Vec::new()))));
        while share.events.try_recv().is_ok() {}
        let stopped = share.events.clone();
        drop(share);
        let _ = radio.deliver(Box::new(MockStream::new(None, Vec::new())));
        worker_thread.join().unwrap();
        assert!(stopped.try_iter().next().is_none(), "停止后不应再发事件");
    });
}

#[test]
fn winrt_errors_keep_code_without_exposing_raw_text() {
    let error = BtError::new(
        BtErrorKind::Io,
        "WinRT 连接失败：服务枚举（RfcommDeviceServicesResult.GetAt，HRESULT 0x80070005）。",
    );
    let issue = session::error_issue(Role::Initiator, "查找或连接对端服务失败", &error);
    assert!(issue.contains("查找或连接对端服务失败"));
    assert!(issue.contains("服务枚举失败"));
    assert!(issue.contains("0x80070005"));
    assert!(!issue.contains("RfcommDeviceServicesResult"));
    let path = BtError::new(BtErrorKind::Io, "读取失败 AA:BB:CC:DD:EE:FF /secret 0x80070490");
    assert!(!session::error_issue(Role::Initiator, "查找或连接对端服务失败", &path).contains("0x80070490"));
    let protection = BtError::permission("剪贴板通道未能建立认证加密连接（实际保护级别 明文）");
    let issue = session::error_issue(Role::Initiator, "查找或连接对端服务失败", &protection);
    assert!(issue.contains("认证加密"));
    assert!(issue.contains("系统蓝牙设置"));
    assert!(issue.contains("重新配对"));
    assert!(!issue.contains("权限不足"));
    let pairing = BtError::permission("剪贴板通道要求设备已在系统中配对");
    assert!(session::error_issue(Role::Initiator, "查找或连接对端服务失败", &pairing).contains("配对"));
    let missing = BtError::not_found("设备 AA:BB:CC:DD:EE:FF 未声明服务");
    let issue = session::error_issue(Role::Initiator, "查找或连接对端服务失败", &missing);
    assert!(issue.contains("服务不存在"));
    assert!(!issue.contains("AA:BB"));
    let protection_stage = BtError::new(
        BtErrorKind::Io,
        "WinRT 连接失败：保护校验（StreamSocket.Information，HRESULT 0x8007000D）",
    );
    let issue = session::error_issue(Role::Initiator, "查找或连接对端服务失败", &protection_stage);
    assert!(issue.contains("保护校验失败"));
    assert!(issue.contains("0x8007000D"));
    assert!(!issue.contains("StreamSocket.Information"));
    let diagnostic = BtError::permission("监听连接被拒绝：未满足认证加密或系统配对要求（WinRT HRESULT 0x80070005）");
    assert_eq!(
        session::listener_diagnostic_issue(&diagnostic),
        "监听连接被拒绝：未满足认证加密或系统配对要求（WinRT HRESULT 0x80070005）"
    );
}

#[test]
fn dialer_retries_after_failures_and_recovers_after_disconnect() {
    let root = Scratch::new();
    let (worker, share) = endpoint(B, Arc::new(Desktop::default()), &root);
    let radio = transport(B);
    radio.script_failure();
    radio.script_connect(b"BTCLIP\x01!".to_vec());
    radio.script_connect(b"BTCLIP\x01!".to_vec());
    thread::scope(|scope| {
        let worker_thread = scope.spawn(|| worker.connect(&radio).unwrap());
        let issue = issue_of(&share);
        assert!(issue.contains("主动连接：查找或连接对端服务失败：超时"), "{issue}");
        wait_any(&share, |event| *event == ShareEvent::Connected);
        wait_any(&share, |event| *event == ShareEvent::Disconnected);
        wait_any(&share, |event| *event == ShareEvent::Connected);
        drop(share);
        worker_thread.join().unwrap();
    });
}

#[test]
fn connect_not_found_reports_sanitized_issue() {
    let root = Scratch::new();
    let (worker, share) = endpoint(B, Arc::new(Desktop::default()), &root);
    let probe = Probe {
        local: Some(A),
        paired: true,
        connect_error: Some(BtError::not_found("设备 AA:BB:CC:DD:EE:FF 未声明服务")),
        ..Probe::default()
    };
    thread::scope(|scope| {
        let worker_thread = scope.spawn(|| worker.connect(&probe).unwrap());
        let issue = issue_of(&share);
        assert!(
            issue.contains("主动连接：查找或连接对端服务失败：对端服务不存在"),
            "{issue}"
        );
        assert!(!issue.contains("AA:BB"));
        drop(share);
        worker_thread.join().unwrap();
    });
}

#[test]
fn listener_recovery_waits_and_preserves_synchronous_rejection() {
    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(Desktop::default()), &root);
    let probe = Probe {
        local: Some(B),
        paired: true,
        ..Probe::default()
    };
    let failure = worker.serve(&probe).unwrap_err();
    assert!(failure.contains("监听：启动监听服务失败：超时"), "{failure}");
    worker.report_issue(failure);
    expect_issue(&share, &["监听：启动监听服务失败", "超时"]);
    thread::scope(|scope| {
        let worker_thread = scope.spawn(|| worker.serve(&probe).unwrap());
        assert_eq!(
            wait_any(&share, |event| *event == ShareEvent::Waiting),
            ShareEvent::Waiting
        );
        expect_issue(&share, &["监听：WinRT 剪贴板接受失败", "身份无法确认", "0x80070005"]);
        drop(share);
        worker_thread.join().unwrap();
    });
}

#[test]
fn invalid_peer_during_online_session_does_not_drop_existing_connection() {
    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(Desktop::default()), &root);
    let radio = transport(A);
    radio.set_local_address(Some(B));
    let events = share.events.clone();
    thread::scope(|scope| {
        let worker_thread = scope.spawn(|| worker.serve(&radio).unwrap());
        wait_listening(&radio);
        let (mut peer, server) = pipe_pair();
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
        assert!(radio.deliver(Box::new(Link(server, A))));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0; 8];
        peer.read_exact(&mut ack).unwrap();
        wait_any(&share, |event| *event == ShareEvent::Connected);

        let wrong = MockStream::new(Some(THIRD), Vec::new());
        assert!(radio.deliver(Box::new(wrong.clone())));
        expect_issue(&share, &["监听：", "对端身份不匹配"]);
        assert!(wrong.is_closed());

        let empty = [7, 0, 0, 0, 0x43, 1, 1];
        peer.write_all(&empty).unwrap();
        let mut response = [0; 7];
        peer.read_exact(&mut response).unwrap();
        assert_eq!(response, empty);
        assert_no_event(&share);

        drop(share);
        peer.close_stream().unwrap();
        worker_thread.join().unwrap();
        assert!(events.try_iter().next().is_none(), "停用后不应再发事件");
    });
}

#[test]
fn pairing_query_unknown_retries_until_recovered_and_unpaired_aborts_immediately() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(B, board.clone(), &root);
    let radio = transport(B);
    radio.set_paired_unknown("查询失败 AA:BB:CC:DD:EE:FF /secret");
    let (mut peer, server) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_millis(30)), None).unwrap();
    let errors: Vec<_> = radio.devices();
    assert!(!errors.is_empty());
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(server, B)), true));
        let mut probe = [0u8; 8];
        let error = peer.read(&mut probe).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "未知配对状态时不得提前握手"
        );
        radio.set_paired_result(Some(Ok(true)));
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
        let mut hello = [0u8; 8];
        peer.read_exact(&mut hello).unwrap();
        assert_eq!(&hello, b"BTCLIP\x01?");
        peer.write_all(b"BTCLIP\x01!").unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        drop(share);
    });
    let _ = errors;
    assert_eq!(board.writes.load(Ordering::SeqCst), 0);

    let root = Scratch::new();
    let (worker, share) = endpoint(B, Arc::new(Desktop::default()), &root);
    let radio = transport(B);
    radio.set_paired_result(Some(Ok(false)));
    let started = Instant::now();
    worker.handle(&radio, Box::new(MockStream::new(Some(B), Vec::new())), true);
    assert!(started.elapsed() < Duration::from_millis(150), "明确撤权必须立即中止");
    expect_issue(&share, &["主动连接：", "核对配对状态失败", "已取消配对"]);
}

#[test]
fn pairing_query_unknown_times_out_without_handshake() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(B, board.clone(), &root);
    let radio = transport(B);
    radio.set_paired_unknown("查询失败 AA:BB:CC:DD:EE:FF /secret");
    let stream = MockStream::new(Some(B), Vec::new());
    worker.handle(&radio, Box::new(stream.clone()), true);
    assert!(stream.written().is_empty(), "未知超时前不得写握手");
    expect_issue(&share, &["主动连接：", "核对配对状态失败", "配对状态无法确认"]);
    assert_eq!(board.writes.load(Ordering::SeqCst), 0);
}

#[test]
fn pairing_query_unknown_blocks_offer_and_writeback_until_resolved() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    radio.set_paired_unknown("查询失败");
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        // 握手前的强制查询未知：暂停重试，期间不返回握手应答。
        peer.set_timeouts(Some(Duration::from_millis(30)), None).unwrap();
        assert!(peer.read_exact(&mut ack).is_err());
        radio.set_paired_result(Some(Ok(true)));
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
        peer.read_exact(&mut ack).unwrap();
        assert_eq!(&ack, b"BTCLIP\x01!");
        wait(&share, |event| *event == ShareEvent::Connected);
        board.text("本机复制");
        peer.write_all(&[7, 0, 0, 0, 0x43, 1, 1]).unwrap();
        let offer = read_wire_frame(&mut peer);
        assert_eq!(offer.0, 2, "Offer 帧");
        radio.set_paired_unknown("查询失败");
        // Allow 之后未知：发送端暂停，不继续发送数据。
        peer.write_all(&[7, 0, 0, 0, 0x43, 1, 3]).unwrap();
        peer.set_timeouts(Some(Duration::from_millis(40)), None).unwrap();
        let mut probe = [0u8; 1];
        assert!(peer.read(&mut probe).is_err());
        drop(share);
    });
}

#[test]
fn sharing_stop_interrupts_blocked_stream_and_joins_before_restart() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(A, board, &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    let worker_thread = thread::spawn(move || {
        worker.handle(&radio, Box::new(Link(stream, A)), false);
    });
    peer.write_all(b"BTCLIP\x01?").unwrap();
    let mut ack = [0u8; 8];
    peer.read_exact(&mut ack).unwrap();
    let started = Instant::now();
    drop(share);
    worker_thread.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(1), "停止应中断阻塞读并快速退出");
    let _ = peer.close_stream();

    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let first = Arc::new(transport(A));
    first.set_local_address(Some(B));
    let calls = Arc::new(AtomicUsize::new(0));
    let order = Arc::new(Mutex::new(Vec::new()));
    let factory = {
        let first = first.clone();
        let calls = calls.clone();
        let order = order.clone();
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            order.lock().unwrap().push("start");
            Ok(first.clone() as Arc<dyn BluetoothTransport>)
        })
    };
    let sharing = start_with_factory(&paths, settings.clone(), Arc::new(Desktop::default()), factory).unwrap();
    wait_listening(&first);
    assert!(first.is_listening());
    drop(sharing);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let second = Arc::new(transport(A));
    second.set_local_address(Some(B));
    let factory2 = {
        let second = second.clone();
        Arc::new(move || Ok(second.clone() as Arc<dyn BluetoothTransport>))
    };
    let sharing2 = start_with_factory(&paths, settings, Arc::new(Desktop::default()), factory2).unwrap();
    wait_listening(&second);
    assert!(!first.is_listening(), "旧代完成注销后新代才注册监听");
    assert!(second.is_listening(), "最新一代应成功注册监听");
    drop(sharing2);
    let deadline = Instant::now() + Duration::from_secs(1);
    while second.is_listening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!second.is_listening());
}

#[test]
fn mid_long_transfer_unknown_pauses_at_chunk_boundary_and_resumes() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    let text = "共享剪贴板暂停测试".repeat(7000);
    let total = text.len() as u64;
    let (tx, rx) = crossbeam_channel::unbounded();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);

        let mut offer = vec![0u8];
        offer.extend_from_slice(&total.to_le_bytes());
        offer.extend_from_slice(&0u32.to_le_bytes());
        peer.write_all(&frame(2, &offer)).unwrap();
        let (allow, payload) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3);
        assert!(payload.is_empty());

        tx.send(Instant::now()).unwrap();
        let bytes = text.as_bytes();
        let first = 30_000.min(bytes.len());
        peer.write_all(&frame(8, &bytes[..first])).unwrap();
        radio.set_paired_unknown("查询失败 AA:BB:CC:DD:EE:FF /secret");
        for chunk in bytes[first..].chunks(30_000) {
            peer.write_all(&frame(8, chunk)).unwrap();
        }
        peer.write_all(&frame(9, &total.to_le_bytes())).unwrap();
        assert!(
            rx.recv_timeout(Duration::from_secs(1)).is_ok(),
            "发送线程必须完成入队，说明暂停发生在数据块边界"
        );
        thread::sleep(Duration::from_millis(80));
        assert_eq!(board.writes.load(Ordering::SeqCst), 0, "未知期间不得写回剪贴板");
        peer.set_timeouts(Some(Duration::from_millis(40)), None).unwrap();
        let mut probe = [0u8; 1];
        assert!(
            peer.read(&mut probe).is_err(),
            "未知期间不得发送 Complete 或继续推进到对端"
        );
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();

        radio.set_paired_result(Some(Ok(true)));
        let (complete, payload) = read_wire_frame(&mut peer);
        assert_eq!(complete, 10);
        assert_eq!(payload, vec![0, 0]);
        wait(&share, |event| {
            matches!(
                event,
                ShareEvent::Completed {
                    sending: false,
                    kind: Kind::Text,
                    ..
                }
            )
        });
        assert_eq!(board.read().unwrap(), Some(Content::Text(text)));
        assert_eq!(board.writes.load(Ordering::SeqCst), 1);
        drop(share);
    });
}

#[test]
fn mid_transfer_revocation_latches_and_aborts_at_next_chunk_boundary() {
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(NoInterruptLink(Link(stream, A))), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);

        let total = 9u64;
        let mut offer = vec![0u8];
        offer.extend_from_slice(&total.to_le_bytes());
        offer.extend_from_slice(&0u32.to_le_bytes());
        peer.write_all(&frame(2, &offer)).unwrap();
        let (allow, _) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3);
        peer.write_all(&frame(8, b"abc")).unwrap();

        let before = radio.paired_queries();
        radio.set_paired_result(Some(Ok(false)));
        let deadline = Instant::now() + Duration::from_secs(1);
        while radio.paired_queries() == before {
            assert!(Instant::now() < deadline, "监控应查询到撤权");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        peer.write_all(&frame(8, b"def")).unwrap();
        peer.write_all(&frame(9, &total.to_le_bytes())).unwrap();
        let mut buffer = [0u8; 32];
        match peer.read(&mut buffer) {
            Ok(read) => {
                assert!(read >= 7, "应收到中止帧");
                assert_eq!(&buffer[..7], &frame(11, &[1])[..7], "撤权后应发送取消中止");
            }
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                ),
                "撤权后连接应立即中止：{error}"
            ),
        }
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "撤权后必须立即中止而非等待空闲超时"
        );
        assert_eq!(board.writes.load(Ordering::SeqCst), 0, "撤权后不得完成写回");
        wait_any(&share, |event| {
            matches!(event, ShareEvent::Disconnected | ShareEvent::Error(_))
        });
        assert!(
            !share
                .events
                .try_iter()
                .any(|event| matches!(event, ShareEvent::Completed { .. })),
            "撤权后不得发出 Completed"
        );
        drop(share);
    });
}

#[test]
fn shutdown_during_slow_pair_query_is_bounded() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(B),
        ..Default::default()
    };
    let radio = Arc::new(transport(B));
    radio.set_local_address(Some(A));
    let gate = radio.gate_next_paired_query();
    let factory_radio = radio.clone();
    let factory: TransportFactory = Arc::new(move || Ok(factory_radio.clone() as Arc<dyn BluetoothTransport>));
    let sharing = start_with_factory(&paths, settings, Arc::new(Desktop::default()), factory).unwrap();
    assert!(gate.wait_entered(Duration::from_secs(1)), "工作线程应进入慢配对查询");
    let started = Instant::now();
    drop(sharing);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "停止不得同步等待慢配对查询"
    );
    gate.release();
    let deadline = Instant::now() + Duration::from_secs(1);
    while radio.paired_queries() < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(20));
}

#[test]
fn shutdown_during_slow_dial_is_bounded_and_releases_worker() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(B),
        ..Default::default()
    };
    let radio = Arc::new(transport(B));
    radio.set_local_address(Some(A));
    let gate = radio.gate_next_connect();
    let factory_radio = radio.clone();
    let factory: TransportFactory = Arc::new(move || Ok(factory_radio.clone() as Arc<dyn BluetoothTransport>));
    let sharing = start_with_factory(&paths, settings.clone(), Arc::new(Desktop::default()), factory).unwrap();
    assert!(gate.wait_entered(Duration::from_secs(1)), "工作线程应进入慢拨号");
    let started = Instant::now();
    drop(sharing);
    assert!(started.elapsed() < Duration::from_millis(500), "停止不得同步等待慢拨号");
    gate.release();

    let listener_settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let fresh = Arc::new(transport(A));
    fresh.set_local_address(Some(B));
    let factory_fresh = {
        let fresh = fresh.clone();
        Arc::new(move || Ok(fresh.clone() as Arc<dyn BluetoothTransport>))
    };
    let restarted = start_with_factory(&paths, listener_settings, Arc::new(Desktop::default()), factory_fresh).unwrap();
    wait_listening(&fresh);
    assert!(fresh.is_listening(), "慢拨号旧线程脱离后新实例仍可独立监听");
    drop(restarted);
}

#[test]
fn full_event_queue_never_blocks_worker_shutdown() {
    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(Desktop::default()), &root);
    let started = Instant::now();
    for _ in 0..256 {
        worker.emit(ShareEvent::ConnectionIssue("监听：测试".to_string()));
    }
    worker.emit(ShareEvent::Completed {
        sending: true,
        kind: Kind::Text,
        size: 1,
    });
    assert!(started.elapsed() < Duration::from_millis(100), "关键事件发送不得阻塞");
    let events: Vec<ShareEvent> = share.events.try_iter().collect();
    assert!(
        events.iter().any(|event| matches!(
            event,
            ShareEvent::Completed {
                sending: true,
                kind: Kind::Text,
                size: 1
            }
        )),
        "满队列后终态事件仍必须到达"
    );

    let started = Instant::now();
    for _ in 0..256 {
        worker.emit(ShareEvent::Progress {
            sending: true,
            kind: Kind::Text,
            bytes: 1,
            total: 10,
        });
    }
    worker.emit(ShareEvent::Disconnected);
    assert!(started.elapsed() < Duration::from_millis(100), "进度与终态事件不得阻塞");
    let events: Vec<ShareEvent> = share.events.try_iter().collect();
    assert!(
        events
            .iter()
            .filter(|event| matches!(event, ShareEvent::Progress { .. }))
            .count()
            <= 16,
        "进度事件必须可丢弃且受限"
    );
    assert!(
        events.iter().any(|event| matches!(event, ShareEvent::Disconnected)),
        "关键终态事件不得被进度丢弃"
    );
    drop(share);
}

#[test]
fn worker_diagnostics_are_sanitized_and_isolated() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let factory = Arc::new(|| {
        Err(BtError::new(
            BtErrorKind::Io,
            "AA:BB:CC:DD:EE:FF /secret/clip.txt password=hunter2 raw-error",
        ))
    });
    let sharing = start_with_factory(&paths, settings, Arc::new(Desktop::default()), factory).unwrap();
    let log_path = paths.clipboard_log_dir.join("clipboard.log");
    let deadline = Instant::now() + Duration::from_secs(2);
    while !log_path.is_file() || std::fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0) == 0 {
        assert!(Instant::now() < deadline, "未写入诊断日志");
        thread::sleep(Duration::from_millis(5));
    }
    drop(sharing);
    let text = track_text(&paths);
    assert!(text.contains("role=service"), "{text}");
    assert!(text.contains("stage=lifecycle"), "{text}");
    assert!(text.contains("stage=transport"), "{text}");
    for forbidden in ["AA:BB", "/secret", "hunter2", "raw-error", "clip.txt"] {
        assert!(!text.contains(forbidden), "诊断日志泄露 {forbidden}：{text}");
    }
    assert!(!paths.log_dir.join("clipboard.log").exists());
}

fn track_text(paths: &AppPaths) -> String {
    crate::clipboard::read_diagnostics(paths).unwrap()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TestWriteMode {
    Normal,
    PrewriteFail,
    VerifyFail,
    Unsupported,
}

struct TestClipboard {
    value: Mutex<Option<Content>>,
    read_gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
    snapshot_override: Mutex<Option<bt_api::clipboard::Snapshot>>,
    snapshot_error: Mutex<Option<BtError>>,
    mode: Mutex<TestWriteMode>,
    writes: AtomicUsize,
    revision_enabled: AtomicBool,
    revision: AtomicU64,
}

impl TestClipboard {
    fn new() -> Self {
        Self {
            value: Mutex::new(None),
            read_gate: Mutex::new(None),
            snapshot_override: Mutex::new(None),
            snapshot_error: Mutex::new(None),
            mode: Mutex::new(TestWriteMode::Normal),
            writes: AtomicUsize::new(0),
            revision_enabled: AtomicBool::new(false),
            revision: AtomicU64::new(0),
        }
    }

    fn set_mode(&self, mode: TestWriteMode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn set_revision_mode(&self, enabled: bool) {
        self.revision_enabled.store(enabled, Ordering::SeqCst);
    }

    fn set_snapshot_override(&self, snapshot: Option<bt_api::clipboard::Snapshot>) {
        *self.snapshot_override.lock().unwrap() = snapshot;
    }

    fn set_snapshot_error(&self, error: Option<BtError>) {
        *self.snapshot_error.lock().unwrap() = error;
    }

    fn external_copy(&self, content: Content) {
        *self.value.lock().unwrap() = Some(content);
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    fn gate_next_read(&self) -> Arc<bt_transport::mock::ConnectGate> {
        let gate = Arc::new(bt_transport::mock::ConnectGate::default());
        *self.read_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn write_raw(&self, content: Content) {
        *self.value.lock().unwrap() = Some(content);
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
    }
}

impl Clipboard for TestClipboard {
    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }

    fn snapshot(&self) -> Result<bt_api::clipboard::Snapshot, BtError> {
        if let Some(error) = self.snapshot_error.lock().unwrap().clone() {
            return Err(error);
        }
        if let Some(snapshot) = self.snapshot_override.lock().unwrap().clone() {
            return Ok(snapshot);
        }
        Ok(bt_api::clipboard::Snapshot::from_content(self.read()?.as_ref()))
    }

    fn revision(&self) -> Option<u64> {
        self.revision_enabled
            .load(Ordering::SeqCst)
            .then(|| self.revision.load(Ordering::SeqCst))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        let gate = self.read_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.wait();
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        self.write_raw(content);
        Ok(())
    }

    fn write_checked(&self, content: Content, check: &dyn Fn() -> Result<(), BtError>) -> Result<(), BtError> {
        match *self.mode.lock().unwrap() {
            TestWriteMode::Normal => {
                check()?;
                self.write_raw(content);
                Ok(())
            }
            TestWriteMode::PrewriteFail => {
                check()?;
                Err(BtError::busy("本机有更新的复制，已保留本机剪贴板"))
            }
            TestWriteMode::VerifyFail => {
                check()?;
                self.write_raw(content);
                Err(BtError::busy("剪贴板占用复核失败").with_maybe_applied())
            }
            TestWriteMode::Unsupported => {
                check()?;
                Err(BtError::unsupported(
                    "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
                ))
            }
        }
    }
}

fn offer_text(total: u64) -> Vec<u8> {
    let mut offer = vec![0u8];
    offer.extend_from_slice(&total.to_le_bytes());
    offer.extend_from_slice(&0u32.to_le_bytes());
    frame(2, &offer)
}

fn files_offer(name: &str, content: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let total = content.len() as u64;
    let mut offer = vec![1u8];
    offer.extend_from_slice(&total.to_le_bytes());
    offer.extend_from_slice(&1u32.to_le_bytes());
    let mut manifest = 1u32.to_le_bytes().to_vec();
    manifest.extend_from_slice(&(name.len() as u16).to_le_bytes());
    manifest.extend_from_slice(name.as_bytes());
    manifest.extend_from_slice(&total.to_le_bytes());
    (frame(2, &offer), frame(6, &manifest), frame(8, content))
}

fn clip_batch_count(cache: &std::path::Path) -> usize {
    let Ok(entries) = fs::read_dir(cache) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("clip-"))
        .count()
}

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let total = 7 + payload.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.push(0x43);
    out.push(1);
    out.push(kind);
    out.extend_from_slice(payload);
    out
}

fn read_wire_frame(stream: &mut PipeStream) -> (u8, Vec<u8>) {
    let mut header = [0u8; 7];
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match stream.read(&mut header) {
            Ok(7) => break,
            Ok(_) => assert!(Instant::now() < deadline),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                assert!(Instant::now() < deadline, "等待帧头超时");
            }
            Err(error) => panic!("读取帧头失败：{error}"),
        }
    }
    let total = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let payload_len = total - 7;
    let mut payload = vec![0u8; payload_len];
    let mut offset = 0;
    while offset < payload_len {
        match stream.read(&mut payload[offset..]) {
            Ok(0) => panic!("流提前关闭"),
            Ok(count) => offset += count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                assert!(Instant::now() < deadline, "等待帧载荷超时");
            }
            Err(error) => panic!("读取帧载荷失败：{error}"),
        }
    }
    (header[6], payload)
}

type TimeoutLog = Arc<Mutex<Vec<(Option<Duration>, Option<Duration>)>>>;

struct RecordingStream {
    inner: PipeStream,
    peer: DeviceId,
    recorded: TimeoutLog,
}

impl Read for RecordingStream {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(bytes)
    }
}

impl Write for RecordingStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl TransportStream for RecordingStream {
    fn set_timeouts(&mut self, read: Option<Duration>, write: Option<Duration>) -> Result<(), BtError> {
        self.recorded.lock().unwrap().push((read, write));
        self.inner.set_timeouts(read, write)
    }

    fn peer(&self) -> Option<DeviceId> {
        Some(self.peer)
    }

    fn close_stream(&mut self) -> Result<(), BtError> {
        self.inner.close_stream()
    }

    fn interrupt_handle(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.inner.interrupt_handle()
    }
}

#[test]
fn session_applies_split_timeout_budgets() {
    assert_eq!(super::session::DIAL_TIMEOUT, Duration::from_secs(8));
    let root = Scratch::new();
    let board = Arc::new(Desktop::default());
    let (worker, share) = endpoint(B, board, &root);
    let radio = transport(B);
    let (client, mut peer) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let stream = RecordingStream {
        inner: client,
        peer: B,
        recorded: recorded.clone(),
    };
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(stream), true));
        let mut hello = [0u8; 8];
        peer.read_exact(&mut hello).unwrap();
        peer.write_all(b"BTCLIP\x01!").unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        drop(share);
    });
    let recorded = recorded.lock().unwrap().clone();
    let handshake: Vec<_> = recorded
        .iter()
        .filter(|(read, write)| *read == *write && read.is_some_and(|value| value <= Duration::from_secs(10)))
        .collect();
    assert!(
        handshake
            .first()
            .is_some_and(|(read, _)| read
                .is_some_and(|value| value <= Duration::from_secs(10) && value > Duration::from_secs(9))),
        "握手阶段应共享 10s 累积截止时间：{recorded:?}"
    );
    assert!(
        recorded.contains(&(Some(Duration::from_secs(20)), Some(Duration::from_secs(15)))),
        "在线阶段应使用 20s 读 / 15s 写超时：{recorded:?}"
    );
    let _ = peer.close_stream();
}

fn assert_aborted_without_publish(peer: &mut PipeStream, board: &TestClipboard) {
    let mut buffer = [0u8; 64];
    match peer.read(&mut buffer) {
        Ok(0) => {}
        Ok(read) => {
            assert!(read >= 8, "应收到中止帧或关闭：{read}");
            assert_eq!(buffer[6], 11, "不得收到成功完成帧：frame={:?}", &buffer[..read]);
            assert_eq!(buffer[7], 1, "应为取消中止");
        }
        Err(error) => assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ),
            "连接应立即中止：{error}"
        ),
    }
    assert_eq!(board.writes.load(Ordering::SeqCst), 0, "不得发布到剪贴板");
}

fn wait_lock_or_read_case(unknown: bool, slow_read: bool) {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        let read_gate = if slow_read { Some(board.gate_next_read()) } else { None };
        let publication_guard = if slow_read {
            None
        } else {
            Some(super::session::PUBLICATION.lock().unwrap())
        };
        peer.write_all(&offer_text(3)).unwrap();
        let (allow, _) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3);
        peer.write_all(&frame(8, b"abc")).unwrap();
        peer.write_all(&frame(9, &3u64.to_le_bytes())).unwrap();
        if let Some(gate) = read_gate.as_ref() {
            assert!(gate.wait_entered(Duration::from_secs(1)), "应阻塞在慢剪贴板读取");
        } else {
            wait(&share, |event| {
                matches!(
                    event,
                    ShareEvent::Progress {
                        sending: false,
                        bytes: 3,
                        total: 3,
                        ..
                    }
                )
            });
            thread::sleep(Duration::from_millis(40));
        }
        let queries_before = radio.paired_queries();
        if unknown {
            radio.set_paired_unknown("查询失败");
        } else {
            radio.set_paired_result(Some(Ok(false)));
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while radio.paired_queries() == queries_before {
            assert!(Instant::now() < deadline, "监控应观察到状态变化");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(10));
        let started = Instant::now();
        if let Some(gate) = read_gate {
            gate.release();
        }
        drop(publication_guard);
        assert_aborted_without_publish(&mut peer, &board);
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "持锁后的快路径复核应立即拒绝，不得阻塞"
        );
        wait_any(&share, |event| {
            matches!(event, ShareEvent::Disconnected | ShareEvent::Error(_))
        });
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        drop(share);
    });
}

#[test]
fn waiting_for_publication_lock_then_unknown_or_revoke_blocks_writeback() {
    wait_lock_or_read_case(true, false);
    wait_lock_or_read_case(false, false);
}

#[test]
fn slow_clipboard_read_then_unknown_or_revoke_blocks_writeback() {
    wait_lock_or_read_case(true, true);
    wait_lock_or_read_case(false, true);
}

#[test]
fn verify_failure_and_unpublished_failure_file_paths_through_session() {
    for (mode, expected_event, expect_retained) in [
        (TestWriteMode::VerifyFail, "剪贴板写入后复核失败", true),
        (TestWriteMode::PrewriteFail, "剪贴板更新冲突", false),
    ] {
        let root = Scratch::new();
        let board = Arc::new(TestClipboard::new());
        board.set_mode(mode);
        let (mut worker, share) = endpoint(A, board.clone(), &root);
        let log_dir = root.0.join("clipboard-logs");
        worker.logger = Some(Arc::new(super::log::ClipboardLog::open(&log_dir)));
        let radio = transport(A);
        let (mut peer, stream) = pipe_pair();
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
        let (offer, manifest, data) = files_offer("report.txt", b"verify-body");
        thread::scope(|scope| {
            scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
            peer.write_all(b"BTCLIP\x01?").unwrap();
            let mut ack = [0u8; 8];
            peer.read_exact(&mut ack).unwrap();
            wait(&share, |event| *event == ShareEvent::Connected);
            peer.write_all(&offer).unwrap();
            let (allow, _) = read_wire_frame(&mut peer);
            assert_eq!(allow, 3);
            peer.write_all(&manifest).unwrap();
            let (manifest_ok, _) = read_wire_frame(&mut peer);
            assert_eq!(manifest_ok, 7);
            peer.write_all(&data).unwrap();
            peer.write_all(&frame(9, &(b"verify-body".len() as u64).to_le_bytes()))
                .unwrap();
            let (complete, payload) = read_wire_frame(&mut peer);
            assert_eq!(complete, 10, "未发布的写回失败也必须回传完成失败帧");
            assert_eq!(payload, vec![1, 1], "复核失败不得误发成功 Complete");
            let error = wait(&share, |event| matches!(event, ShareEvent::Error(_)));
            match error {
                ShareEvent::Error(message) => assert_eq!(message, expected_event),
                other => panic!("应为错误事件：{other:?}"),
            }
            if expect_retained {
                let paths = match board.value.lock().unwrap().clone() {
                    Some(Content::Files(paths)) => paths,
                    other => panic!("剪贴板应保存已提交的文件列表：{other:?}"),
                };
                assert_eq!(fs::read(&paths[0]).unwrap(), b"verify-body");
                let (first_empty, payload) = read_wire_frame(&mut peer);
                assert_eq!(first_empty, 1, "复核失败后本轮不得反向 Offer：{payload:?}");
                peer.write_all(&frame(1, &[])).unwrap();
                let (second_empty, payload) = read_wire_frame(&mut peer);
                assert_eq!(second_empty, 1, "复核失败后的相同内容不得反向 Offer：{payload:?}");
                board.external_copy(Content::Text("新复制".into()));
                peer.write_all(&frame(1, &[])).unwrap();
                let (kind, payload) = read_wire_frame(&mut peer);
                assert_eq!(kind, 2, "不同新复制必须正常 Offer");
                assert_eq!(payload[0], 0);
                assert_eq!(
                    u64::from_le_bytes(payload[1..9].try_into().unwrap()),
                    "新复制".len() as u64
                );
                assert_eq!(board.writes.load(Ordering::SeqCst), 1, "不得重复写入");
            }
            drop(share);
        });
        let cache = root.0.join(A.to_hex());
        let batches = clip_batch_count(&cache);
        if expect_retained {
            assert_eq!(batches, 1, "已提交但复核失败的批次必须保留");
            assert_eq!(board.writes.load(Ordering::SeqCst), 1, "复核失败不得重复写入");
            let diagnostics = super::log::read_text(&log_dir).unwrap();
            assert!(
                diagnostics.contains("stage=writeback") && diagnostics.contains("reason=verify_failed"),
                "诊断日志应反映写后复核失败：{diagnostics}"
            );
        } else {
            assert_eq!(batches, 0, "确定未发布的失败批次必须清理");
            assert_eq!(board.writes.load(Ordering::SeqCst), 0);
            assert!(board.value.lock().unwrap().is_none());
        }
    }
}

#[test]
fn unnumbered_initial_snapshot_failure_only_builds_baseline_on_recovery() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    board.external_copy(Content::Text("离线旧内容".into()));
    board.set_snapshot_error(Some(BtError::new(BtErrorKind::Io, "读取失败")));
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        peer.write_all(&frame(1, &[])).unwrap();
        let (kind, _) = read_wire_frame(&mut peer);
        assert_eq!(kind, 1, "初读失败轮次不得 Offer：{kind}");
        board.set_snapshot_error(None);
        peer.write_all(&frame(1, &[])).unwrap();
        let (kind, _) = read_wire_frame(&mut peer);
        assert_eq!(kind, 1, "首次恢复只建立基线，绝不补发离线旧内容：{kind}");
        board.external_copy(Content::Text("新复制".into()));
        peer.write_all(&frame(1, &[])).unwrap();
        let (kind, payload) = read_wire_frame(&mut peer);
        assert_eq!(kind, 2, "建立基线后的新复制才正常 Offer");
        assert_eq!(payload[0], 0);
        assert_eq!(
            u64::from_le_bytes(payload[1..9].try_into().unwrap()),
            "新复制".len() as u64
        );
        drop(share);
    });
}

#[test]
fn unnumbered_temporary_snapshot_failure_preserves_baseline_and_suppression() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    board.external_copy(Content::Text("旧内容".into()));
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        board.set_snapshot_error(Some(BtError::new(BtErrorKind::Io, "临时读取失败")));
        peer.write_all(&frame(1, &[])).unwrap();
        let (kind, _) = read_wire_frame(&mut peer);
        assert_eq!(kind, 1, "临时读取失败不得 Offer");
        board.set_snapshot_error(None);
        peer.write_all(&frame(1, &[])).unwrap();
        let (kind, _) = read_wire_frame(&mut peer);
        assert_eq!(kind, 1, "恢复原可信基线一致时不得反向 Offer 旧内容");
        board.external_copy(Content::Text("新内容".into()));
        peer.write_all(&frame(1, &[])).unwrap();
        let (kind, payload) = read_wire_frame(&mut peer);
        assert_eq!(kind, 2, "用户复制新内容后正常 Offer");
        assert_eq!(payload[0], 0);
        assert_eq!(
            u64::from_le_bytes(payload[1..9].try_into().unwrap()),
            "新内容".len() as u64
        );
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        drop(share);
    });
}

#[test]
fn unnumbered_write_rejects_empty_to_other_and_other_to_other() {
    for baseline_other in [false, true] {
        let root = Scratch::new();
        let board = Arc::new(TestClipboard::new());
        if baseline_other {
            board.set_snapshot_override(Some(Snapshot::Other));
        }
        let (worker, share) = endpoint(A, board.clone(), &root);
        let radio = transport(A);
        let (mut peer, stream) = pipe_pair();
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
            peer.write_all(b"BTCLIP\x01?").unwrap();
            let mut ack = [0u8; 8];
            peer.read_exact(&mut ack).unwrap();
            wait(&share, |event| *event == ShareEvent::Connected);
            if !baseline_other {
                board.set_snapshot_override(Some(Snapshot::Other));
            }
            peer.write_all(&offer_text(3)).unwrap();
            let (allow, _) = read_wire_frame(&mut peer);
            assert_eq!(allow, 3);
            peer.write_all(&frame(8, b"abc")).unwrap();
            peer.write_all(&frame(9, &3u64.to_le_bytes())).unwrap();
            let (complete, payload) = read_wire_frame(&mut peer);
            assert_eq!(complete, 10);
            assert_eq!(payload, vec![1, 1], "不确定快照必须写回失败");
            let error = wait(&share, |event| matches!(event, ShareEvent::Error(_)));
            match error {
                ShareEvent::Error(message) => assert_eq!(message, "剪贴板更新冲突"),
                other => panic!("{other:?}"),
            }
            assert_eq!(board.writes.load(Ordering::SeqCst), 0);
            assert!(board.value.lock().unwrap().is_none());
            drop(share);
        });
    }
}

#[test]
fn embedded_nul_text_from_peer_is_rejected_without_reverse_offer() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        peer.write_all(&offer_text(3)).unwrap();
        let (allow, _) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3);
        peer.write_all(&frame(8, b"a\0b")).unwrap();
        peer.write_all(&frame(9, &3u64.to_le_bytes())).unwrap();
        let (complete, payload) = read_wire_frame(&mut peer);
        assert_eq!(complete, 10);
        assert_eq!(payload, vec![1, 1], "内嵌 NUL 文本必须写前拒绝");
        let error = wait(&share, |event| matches!(event, ShareEvent::Error(_)));
        match error {
            ShareEvent::Error(message) => assert_eq!(message, "剪贴板写入失败"),
            other => panic!("{other:?}"),
        }
        let (next_kind, next_payload) = read_wire_frame(&mut peer);
        assert_eq!(next_kind, 1, "拒绝写入后不得把截断/原内容反向 Offer：{next_payload:?}");
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        assert!(board.value.lock().unwrap().is_none());
        drop(share);
    });
}

#[test]
fn false_to_true_pairing_race_latches_revocation_and_interrupts_session() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        let gate = radio.gate_next_paired_query();
        assert!(gate.wait_entered(Duration::from_secs(1)), "应进入周期配对查询");
        let queries_blocked = radio.paired_queries();
        radio.queue_paired_results([Ok(false), Ok(true)]);
        peer.write_all(&offer_text(3)).unwrap();
        thread::sleep(Duration::from_millis(30));
        let started = Instant::now();
        gate.release();
        let mut buffer = [0u8; 64];
        let read = peer.read(&mut buffer);
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "明确撤权必须立即中断而非等待周期"
        );
        match read {
            Ok(0) => {}
            Ok(read) => {
                assert!(read >= 8 && buffer[6] == 11 && buffer[7] == 1, "撤权中止帧异常");
            }
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                ),
                "撤权应中断流：{error}"
            ),
        }
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            radio.paired_queries(),
            queries_blocked,
            "已锁存撤权不得再执行后续 true 查询覆盖"
        );
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        wait_any(&share, |event| {
            matches!(event, ShareEvent::Disconnected | ShareEvent::Error(_))
        });
        drop(share);
    });
}

#[test]
fn background_generations_are_serialized_and_supersede_queued_ones() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let first = Arc::new(transport(A));
    first.set_local_address(Some(B));
    let factory_first = {
        let first = first.clone();
        Arc::new(move || Ok(first.clone() as Arc<dyn BluetoothTransport>))
    };
    let sharing_first =
        start_with_factory(&paths, settings.clone(), Arc::new(TestClipboard::new()), factory_first).unwrap();
    wait_listening(&first);
    let start_line = "role=service stage=lifecycle reason=start";
    let deadline = Instant::now() + Duration::from_secs(1);
    while !super::log::read_text(&paths.clipboard_log_dir)
        .unwrap_or_default()
        .contains(start_line)
    {
        assert!(Instant::now() < deadline, "首代日志未写入");
        thread::sleep(Duration::from_millis(5));
    }
    let stop_gate = first.gate_next_stop();
    let started = Instant::now();
    drop(sharing_first);
    assert!(started.elapsed() < Duration::from_millis(100), "停止不得同步阻塞调用方");
    assert!(stop_gate.wait_entered(Duration::from_secs(1)), "旧代应进入慢注销");
    assert!(first.is_listening(), "旧代尚未完成注销");

    let second = Arc::new(transport(A));
    second.set_local_address(Some(B));
    let second_calls = Arc::new(AtomicUsize::new(0));
    let factory_second = {
        let second = second.clone();
        let calls = second_calls.clone();
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(second.clone() as Arc<dyn BluetoothTransport>)
        })
    };
    let sharing_second =
        start_with_factory(&paths, settings.clone(), Arc::new(TestClipboard::new()), factory_second).unwrap();

    let third = Arc::new(transport(A));
    third.set_local_address(Some(B));
    let third_calls = Arc::new(AtomicUsize::new(0));
    let factory_third = {
        let third = third.clone();
        let calls = third_calls.clone();
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(third.clone() as Arc<dyn BluetoothTransport>)
        })
    };
    let sharing_third = start_with_factory(&paths, settings, Arc::new(TestClipboard::new()), factory_third).unwrap();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(second_calls.load(Ordering::SeqCst), 0, "旧代未注销前不得启动新代");
    assert_eq!(third_calls.load(Ordering::SeqCst), 0, "旧代未注销前不得启动最新代");
    assert!(first.is_listening());
    assert!(!second.is_listening());
    assert!(!third.is_listening());
    let log_before = super::log::read_text(&paths.clipboard_log_dir).unwrap();
    assert_eq!(
        log_before.matches(start_line).count(),
        1,
        "新代获得租约前不得写入诊断日志：{log_before}"
    );

    stop_gate.release();
    wait_listening(&third);
    assert_eq!(
        second_calls.load(Ordering::SeqCst),
        0,
        "等待期间过时中间代次必须折叠跳过"
    );
    assert_eq!(third_calls.load(Ordering::SeqCst), 1);
    assert!(!first.is_listening());
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let text = super::log::read_text(&paths.clipboard_log_dir).unwrap();
        if text.matches(start_line).count() == 2 {
            assert!(
                text.find("role=service stage=lifecycle reason=stop")
                    .is_some_and(|stop| stop < text.rfind(start_line).unwrap_or(0)),
                "旧代退出完成后新代才写入日志：{text}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "新代日志未写入");
        thread::sleep(Duration::from_millis(5));
    }
    drop(sharing_second);
    drop(sharing_third);
    let deadline = Instant::now() + Duration::from_secs(1);
    while third.is_listening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!third.is_listening());
}

#[test]
fn bounded_event_queue_coalesces_nonterminal_without_dropping_terminal() {
    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(TestClipboard::new()), &root);
    for index in 0..10_000 {
        worker.emit(ShareEvent::ConnectionIssue(format!("监听：错误 {index}")));
    }
    assert_eq!(share.events.len(), 1, "连接问题事件必须合并为最新状态");
    for index in 0..10_000 {
        worker.emit(ShareEvent::Progress {
            sending: true,
            kind: Kind::Text,
            bytes: index,
            total: 10_000,
        });
    }
    assert_eq!(share.events.len(), 2, "进度事件必须合并为最新一项");
    worker.emit(ShareEvent::Completed {
        sending: true,
        kind: Kind::Text,
        size: 10_000,
    });
    assert_eq!(share.events.len(), 3);
    let events: Vec<ShareEvent> = share.events.try_iter().collect();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0], ShareEvent::ConnectionIssue("监听：错误 9999".to_string()));
    assert_eq!(
        events[1],
        ShareEvent::Progress {
            sending: true,
            kind: Kind::Text,
            bytes: 9999,
            total: 10_000
        }
    );
    assert_eq!(
        events[2],
        ShareEvent::Completed {
            sending: true,
            kind: Kind::Text,
            size: 10_000
        }
    );
    drop(share);
}

#[test]
fn full_event_queue_is_nonblocking_bounded_and_keeps_latest_terminal_events() {
    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(TestClipboard::new()), &root);
    let started = Instant::now();
    for index in 0..200usize {
        worker.emit(ShareEvent::Error(format!("终态 {index}")));
    }
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "发送关键事件不得在满队列上阻塞"
    );
    assert_eq!(share.events.len(), EVENT_QUEUE_CAPACITY, "事件队列必须有界");
    let events: Vec<ShareEvent> = share.events.try_iter().collect();
    assert_eq!(events.len(), EVENT_QUEUE_CAPACITY);
    assert_eq!(
        events[0],
        ShareEvent::Error(format!("终态 {}", 200 - EVENT_QUEUE_CAPACITY)),
        "满队列时应淘汰最旧事件并保留最新终态"
    );
    assert_eq!(
        events[EVENT_QUEUE_CAPACITY - 1],
        ShareEvent::Error("终态 199".to_string())
    );

    for index in 0..EVENT_QUEUE_CAPACITY {
        let sending = index % 2 == 0;
        let kind = if (index / 2) % 2 == 0 { Kind::Text } else { Kind::Files };
        worker.emit(ShareEvent::Progress {
            sending,
            kind,
            bytes: index as u64,
            total: 100,
        });
    }
    assert_eq!(share.events.len(), EVENT_QUEUE_CAPACITY);
    worker.emit(ShareEvent::Error("关键终态保留".to_string()));
    assert_eq!(share.events.len(), EVENT_QUEUE_CAPACITY);
    let events: Vec<ShareEvent> = share.events.try_iter().collect();
    assert_eq!(
        events.last(),
        Some(&ShareEvent::Error("关键终态保留".to_string())),
        "满队列时关键终态必须保留"
    );
    assert!(
        events.len() < EVENT_QUEUE_CAPACITY || !matches!(events[0], ShareEvent::Progress { bytes: 0, .. }),
        "应优先淘汰最旧非终态事件"
    );
    drop(share);
}

#[test]
fn progress_events_do_not_cross_round_or_direction_boundary() {
    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(TestClipboard::new()), &root);
    worker.emit(ShareEvent::Progress {
        sending: true,
        kind: Kind::Text,
        bytes: 1,
        total: 10,
    });
    worker.emit(ShareEvent::Completed {
        sending: true,
        kind: Kind::Text,
        size: 10,
    });
    worker.emit(ShareEvent::Progress {
        sending: true,
        kind: Kind::Text,
        bytes: 2,
        total: 20,
    });
    worker.emit(ShareEvent::Progress {
        sending: false,
        kind: Kind::Files,
        bytes: 3,
        total: 30,
    });
    worker.emit(ShareEvent::Progress {
        sending: false,
        kind: Kind::Files,
        bytes: 4,
        total: 30,
    });
    let events: Vec<ShareEvent> = share.events.try_iter().collect();
    assert_eq!(events.len(), 4, "跨轮/不同方向进度不得互相覆盖：{events:?}");
    assert!(matches!(events[0], ShareEvent::Progress { bytes: 1, .. }));
    assert!(matches!(events[1], ShareEvent::Completed { .. }));
    assert!(matches!(events[2], ShareEvent::Progress { bytes: 2, .. }));
    assert!(matches!(
        events[3],
        ShareEvent::Progress {
            sending: false,
            kind: Kind::Files,
            bytes: 4,
            ..
        }
    ));
    drop(share);
}

#[test]
fn failed_complete_is_not_blocked_by_full_event_queue() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    board.set_mode(TestWriteMode::PrewriteFail);
    let (worker, share) = endpoint(A, board, &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    let sink = worker.events.clone();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        for index in 0..EVENT_QUEUE_CAPACITY {
            sink.emit(ShareEvent::Error(format!("满队列 {index}")));
        }
        assert_eq!(share.events.len(), EVENT_QUEUE_CAPACITY);
        peer.write_all(&frame(1, &[])).unwrap();
        let (empty_kind, _) = read_wire_frame(&mut peer);
        assert_eq!(empty_kind, 1, "满队列且无人消费时仍必须推进 Empty 同步");
        peer.write_all(&offer_text(3)).unwrap();
        let (allow, _) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3);
        peer.write_all(&frame(8, b"abc")).unwrap();
        peer.write_all(&frame(9, &3u64.to_le_bytes())).unwrap();
        let (complete, payload) = read_wire_frame(&mut peer);
        assert_eq!(complete, 10, "满队列下失败 Complete 仍必须送达");
        assert_eq!(payload, vec![1, 1]);
        let (next_empty, _) = read_wire_frame(&mut peer);
        assert_eq!(next_empty, 1, "失败 Complete 后仍须继续下一轮同步而不卡死");
        assert_eq!(share.events.len(), EVENT_QUEUE_CAPACITY, "满队列仍保持有界");
        drop(share);
    });
}

#[test]
fn full_queue_without_drop_or_consumer_does_not_block_new_generation_takeover() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let first = Arc::new(transport(A));
    first.set_local_address(Some(B));
    let factory_first = {
        let first = first.clone();
        Arc::new(move || Ok(first.clone() as Arc<dyn BluetoothTransport>))
    };
    let sharing_first =
        start_with_factory(&paths, settings.clone(), Arc::new(TestClipboard::new()), factory_first).unwrap();
    wait_listening(&first);
    let store = sharing_first.event_queue.as_ref().unwrap().store.clone();
    let started = Instant::now();
    for index in 0..(EVENT_QUEUE_CAPACITY + 16) {
        store.submit(ShareEvent::Error(format!("旧代积压 {index}")));
    }
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(
        sharing_first.events.len(),
        EVENT_QUEUE_CAPACITY,
        "旧代事件队列填满且无人消费"
    );

    let second = Arc::new(transport(A));
    second.set_local_address(Some(B));
    let factory_second = {
        let second = second.clone();
        Arc::new(move || Ok(second.clone() as Arc<dyn BluetoothTransport>))
    };
    let sharing_second = start_with_factory(&paths, settings, Arc::new(TestClipboard::new()), factory_second).unwrap();
    wait_listening(&second);
    assert!(!first.is_listening(), "旧代应退出并释放监听");
    assert!(second.is_listening(), "新代应正常启动");
    let mut drained = 0usize;
    loop {
        match sharing_first.events.recv_timeout(Duration::from_millis(300)) {
            Ok(_) => drained += 1,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                panic!("旧代退出后事件接收端必须关闭，已读取 {drained}")
            }
        }
        assert!(drained <= EVENT_QUEUE_CAPACITY + 1);
    }
    assert_eq!(drained, EVENT_QUEUE_CAPACITY);
    drop(sharing_second);
    let deadline = Instant::now() + Duration::from_secs(1);
    while second.is_listening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!second.is_listening());
    drop(sharing_first);
}

#[test]
fn skipped_waiting_generation_closes_its_event_receiver_immediately() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let first = Arc::new(transport(A));
    first.set_local_address(Some(B));
    let factory_first = {
        let first = first.clone();
        Arc::new(move || Ok(first.clone() as Arc<dyn BluetoothTransport>))
    };
    let sharing_first =
        start_with_factory(&paths, settings.clone(), Arc::new(TestClipboard::new()), factory_first).unwrap();
    wait_listening(&first);
    let stop_gate = first.gate_next_stop();
    let second = Arc::new(transport(A));
    second.set_local_address(Some(B));
    let second_started = Arc::new(AtomicBool::new(false));
    let factory_second = {
        let second = second.clone();
        let started = second_started.clone();
        Arc::new(move || {
            started.store(true, Ordering::SeqCst);
            Ok(second.clone() as Arc<dyn BluetoothTransport>)
        })
    };
    let sharing_second =
        start_with_factory(&paths, settings.clone(), Arc::new(TestClipboard::new()), factory_second).unwrap();
    let third = Arc::new(transport(A));
    third.set_local_address(Some(B));
    let factory_third = {
        let third = third.clone();
        Arc::new(move || Ok(third.clone() as Arc<dyn BluetoothTransport>))
    };
    let sharing_third = start_with_factory(&paths, settings, Arc::new(TestClipboard::new()), factory_third).unwrap();
    let result = sharing_second.events.recv_timeout(Duration::from_millis(300));
    assert!(
        matches!(result, Err(crossbeam_channel::RecvTimeoutError::Disconnected)),
        "被最新代抢占跳过的中间代必须立即关闭接收端：{result:?}"
    );
    assert!(!second_started.load(Ordering::SeqCst));
    assert!(!second.is_listening());
    stop_gate.release();
    wait_listening(&third);
    assert!(!first.is_listening());
    drop(sharing_second);
    drop(sharing_third);
    drop(sharing_first);
    let deadline = Instant::now() + Duration::from_secs(1);
    while third.is_listening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!third.is_listening());
}

struct SlowRecordingStream {
    peer: DeviceId,
    recorded: Arc<Mutex<Vec<Duration>>>,
}

impl Read for SlowRecordingStream {
    fn read(&mut self, _bytes: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "模拟超时"))
    }
}

impl Write for SlowRecordingStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        thread::sleep(Duration::from_millis(80));
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        thread::sleep(Duration::from_millis(80));
        Ok(())
    }
}

impl TransportStream for SlowRecordingStream {
    fn set_timeouts(&mut self, read: Option<Duration>, _write: Option<Duration>) -> Result<(), BtError> {
        self.recorded.lock().unwrap().push(read.unwrap_or(Duration::ZERO));
        Ok(())
    }

    fn peer(&self) -> Option<DeviceId> {
        Some(self.peer)
    }

    fn close_stream(&mut self) -> Result<(), BtError> {
        Ok(())
    }
}

#[test]
fn handshake_timeout_budget_decreases_across_production_steps() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    let (worker, share) = endpoint(B, board, &root);
    let radio = transport(B);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let stream = SlowRecordingStream {
        peer: B,
        recorded: recorded.clone(),
    };
    let started = Instant::now();
    worker.handle(&radio, Box::new(stream), true);
    let issue = expect_issue(&share, &["主动连接：", "等待握手应答失败", "超时"]);
    assert!(issue.contains("超时"));
    assert!(started.elapsed() < Duration::from_secs(2));
    let recorded = recorded.lock().unwrap().clone();
    assert!(recorded.len() >= 3, "握手应多次布防截止时间：{recorded:?}");
    assert!(recorded[0] <= Duration::from_secs(10));
    assert!(
        recorded[1] + Duration::from_millis(50) <= recorded[0],
        "第二次收发必须复用累计截止时间：{recorded:?}"
    );
    assert!(
        recorded[2] + Duration::from_millis(50) <= recorded[1],
        "读取步骤必须复用累计截止时间：{recorded:?}"
    );
}

#[test]
fn slow_authorization_blocks_on_unknown_outside_publication_lock_without_writing() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        wait(&share, |event| *event == ShareEvent::Connected);
        peer.write_all(&offer_text(3)).unwrap();
        let (allow, _) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3);
        let publication_guard = super::session::PUBLICATION.lock().unwrap();
        let gate = radio.gate_next_paired_query();
        assert!(gate.wait_entered(Duration::from_secs(1)), "慢查询应被闸门拦下");
        peer.write_all(&frame(8, b"abc")).unwrap();
        peer.write_all(&frame(9, &3u64.to_le_bytes())).unwrap();
        wait(&share, |event| {
            matches!(
                event,
                ShareEvent::Progress {
                    sending: false,
                    bytes: 3,
                    total: 3,
                    ..
                }
            )
        });
        radio.set_paired_unknown("查询失败");
        let started = Instant::now();
        gate.release();
        let (wrong_kind, payload) = read_wire_frame(&mut peer);
        assert_eq!(wrong_kind, 11, "慢授权 Unknown 应在不获取发布锁的情况下中止");
        assert_eq!(payload, vec![1]);
        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "Unknown 慢授权必须按截止时间暂停重试"
        );
        drop(publication_guard);
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        wait_any(&share, |event| {
            matches!(event, ShareEvent::Disconnected | ShareEvent::Error(_))
        });
        drop(share);
    });
}

#[test]
fn external_clipboard_update_during_slow_authorization_blocks_overwrite() {
    for revision_mode in [false, true] {
        let root = Scratch::new();
        let board = Arc::new(TestClipboard::new());
        board.set_revision_mode(revision_mode);
        let (worker, share) = endpoint(A, board.clone(), &root);
        let radio = transport(A);
        let (mut peer, stream) = pipe_pair();
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
            peer.write_all(b"BTCLIP\x01?").unwrap();
            let mut ack = [0u8; 8];
            peer.read_exact(&mut ack).unwrap();
            wait(&share, |event| *event == ShareEvent::Connected);
            peer.write_all(&offer_text(3)).unwrap();
            let (allow, _) = read_wire_frame(&mut peer);
            assert_eq!(allow, 3);
            let gate = radio.gate_next_paired_query();
            assert!(gate.wait_entered(Duration::from_secs(1)));
            peer.write_all(&frame(8, b"abc")).unwrap();
            peer.write_all(&frame(9, &3u64.to_le_bytes())).unwrap();
            wait(&share, |event| {
                matches!(
                    event,
                    ShareEvent::Progress {
                        sending: false,
                        bytes: 3,
                        total: 3,
                        ..
                    }
                )
            });
            thread::sleep(Duration::from_millis(20));
            board.external_copy(Content::Text("外部新复制".into()));
            gate.release();
            let (complete, payload) = read_wire_frame(&mut peer);
            assert_eq!(complete, 10);
            assert_eq!(payload, vec![1, 1], "外部更新后必须回传完成失败");
            let error = wait(&share, |event| matches!(event, ShareEvent::Error(_)));
            match error {
                ShareEvent::Error(message) => assert_eq!(message, "剪贴板更新冲突"),
                other => panic!("{other:?}"),
            }
            assert_eq!(board.writes.load(Ordering::SeqCst), 0);
            assert_eq!(
                board.value.lock().unwrap().clone(),
                Some(Content::Text("外部新复制".into()))
            );
            drop(share);
        });
    }
}

#[test]
fn lock_wait_external_update_caught_by_final_revision_or_snapshot_check() {
    for revision_mode in [false, true] {
        let root = Scratch::new();
        let board = Arc::new(TestClipboard::new());
        board.set_revision_mode(revision_mode);
        let (worker, share) = endpoint(A, board.clone(), &root);
        let radio = transport(A);
        let (mut peer, stream) = pipe_pair();
        peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
            peer.write_all(b"BTCLIP\x01?").unwrap();
            let mut ack = [0u8; 8];
            peer.read_exact(&mut ack).unwrap();
            wait(&share, |event| *event == ShareEvent::Connected);
            let publication_guard = super::session::PUBLICATION.lock().unwrap();
            peer.write_all(&offer_text(3)).unwrap();
            let (allow, _) = read_wire_frame(&mut peer);
            assert_eq!(allow, 3);
            peer.write_all(&frame(8, b"abc")).unwrap();
            peer.write_all(&frame(9, &3u64.to_le_bytes())).unwrap();
            wait(&share, |event| {
                matches!(
                    event,
                    ShareEvent::Progress {
                        sending: false,
                        bytes: 3,
                        total: 3,
                        ..
                    }
                )
            });
            thread::sleep(Duration::from_millis(40));
            board.external_copy(Content::Text("等待锁期间的新复制".into()));
            drop(publication_guard);
            let (complete, payload) = read_wire_frame(&mut peer);
            assert_eq!(complete, 10);
            assert_eq!(payload, vec![1, 1], "锁内最终核对必须拒绝覆盖外部新复制");
            let error = wait(&share, |event| matches!(event, ShareEvent::Error(_)));
            match error {
                ShareEvent::Error(message) => assert_eq!(message, "剪贴板更新冲突"),
                other => panic!("{other:?}"),
            }
            assert_eq!(board.writes.load(Ordering::SeqCst), 0);
            assert_eq!(
                board.value.lock().unwrap().clone(),
                Some(Content::Text("等待锁期间的新复制".into()))
            );
            drop(share);
        });
    }
}

struct UnsupportedClipboard;

impl Clipboard for UnsupportedClipboard {
    fn snapshot(&self) -> Result<Snapshot, BtError> {
        Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ))
    }

    fn write(&self, _content: Content) -> Result<(), BtError> {
        Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ))
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

#[derive(Default)]
struct TrackingClipboard {
    capability_error: Mutex<Option<BtError>>,
    capability_calls: AtomicUsize,
    snapshot_calls: AtomicUsize,
    read_calls: AtomicUsize,
    write_calls: AtomicUsize,
}

impl TrackingClipboard {
    fn fail_capability(&self, error: BtError) {
        *self.capability_error.lock().unwrap() = Some(error);
    }
}

impl Clipboard for TrackingClipboard {
    fn capability(&self) -> Result<(), BtError> {
        self.capability_calls.fetch_add(1, Ordering::SeqCst);
        match self.capability_error.lock().unwrap().clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }

    fn snapshot(&self) -> Result<Snapshot, BtError> {
        self.snapshot_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Snapshot::Empty)
    }

    fn write(&self, _content: Content) -> Result<(), BtError> {
        self.write_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

fn counting_factory(calls: Arc<AtomicUsize>) -> TransportFactory {
    Arc::new(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        Err(BtError::unsupported("测试不应启动传输"))
    })
}

#[test]
fn startup_capability_check_has_no_clipboard_side_effects() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let factory_calls = Arc::new(AtomicUsize::new(0));

    let failed_board = Arc::new(TrackingClipboard::default());
    failed_board.fail_capability(BtError::unsupported(
        "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
    ));
    let error = match start_with_factory(
        &paths,
        settings.clone(),
        failed_board.clone(),
        counting_factory(factory_calls.clone()),
    ) {
        Ok(_) => panic!("能力检查 Unsupported 不得启动共享会话"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), BtErrorKind::Unsupported);
    assert_eq!(failed_board.capability_calls.load(Ordering::SeqCst), 1);
    assert_eq!(failed_board.snapshot_calls.load(Ordering::SeqCst), 0);
    assert_eq!(failed_board.read_calls.load(Ordering::SeqCst), 0);
    assert_eq!(failed_board.write_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        factory_calls.load(Ordering::SeqCst),
        0,
        "能力失败不得调用 transport 工厂"
    );
    assert!(
        !paths.clipboard_log_dir.join("clipboard.log").exists(),
        "能力失败不得打开诊断日志"
    );

    let success_root = Scratch::new();
    let success_paths = AppPaths::under(&success_root.0);
    let board = Arc::new(TrackingClipboard::default());
    let sharing = start_with_factory(
        &success_paths,
        settings.clone(),
        board.clone(),
        counting_factory(factory_calls.clone()),
    )
    .unwrap();
    assert_eq!(board.capability_calls.load(Ordering::SeqCst), 1);
    assert_eq!(board.snapshot_calls.load(Ordering::SeqCst), 0);
    assert_eq!(board.read_calls.load(Ordering::SeqCst), 0);
    assert_eq!(board.write_calls.load(Ordering::SeqCst), 0);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(board.snapshot_calls.load(Ordering::SeqCst), 0, "启动不得读取剪贴板快照");
    assert_eq!(board.read_calls.load(Ordering::SeqCst), 0, "启动不得读取剪贴板正文");
    assert_eq!(board.write_calls.load(Ordering::SeqCst), 0, "启动不得写入剪贴板");
    drop(sharing);

    let disabled_board = Arc::new(TrackingClipboard::default());
    let mut disabled = settings.clone();
    disabled.enabled = false;
    let error = match start_with_factory(
        &paths,
        disabled,
        disabled_board.clone(),
        counting_factory(factory_calls.clone()),
    ) {
        Ok(_) => panic!("未启用不得启动"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
    assert_eq!(disabled_board.capability_calls.load(Ordering::SeqCst), 0);
    assert_eq!(disabled_board.snapshot_calls.load(Ordering::SeqCst), 0);
    assert_eq!(disabled_board.read_calls.load(Ordering::SeqCst), 0);
    assert_eq!(disabled_board.write_calls.load(Ordering::SeqCst), 0);

    let no_peer_board = Arc::new(TrackingClipboard::default());
    let mut no_peer = settings.clone();
    no_peer.peer = None;
    let error = match start_with_factory(
        &paths,
        no_peer,
        no_peer_board.clone(),
        counting_factory(factory_calls.clone()),
    ) {
        Ok(_) => panic!("未选择共享主机不得启动"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
    assert_eq!(no_peer_board.capability_calls.load(Ordering::SeqCst), 0);
    assert_eq!(no_peer_board.snapshot_calls.load(Ordering::SeqCst), 0);
    assert_eq!(no_peer_board.read_calls.load(Ordering::SeqCst), 0);
    assert_eq!(no_peer_board.write_calls.load(Ordering::SeqCst), 0);

    let invalid_board = Arc::new(TrackingClipboard::default());
    let mut invalid = settings;
    invalid.text_mib = 0;
    let error = match start_with_factory(
        &paths,
        invalid,
        invalid_board.clone(),
        counting_factory(factory_calls.clone()),
    ) {
        Ok(_) => panic!("配置校验失败不得启动"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), BtErrorKind::InvalidArgument);
    assert_eq!(
        invalid_board.capability_calls.load(Ordering::SeqCst),
        0,
        "配置校验必须先于能力检查"
    );
    assert_eq!(invalid_board.snapshot_calls.load(Ordering::SeqCst), 0);
    assert_eq!(invalid_board.read_calls.load(Ordering::SeqCst), 0);
    assert_eq!(invalid_board.write_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn failed_capability_start_keeps_running_generation() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let radio = Arc::new(transport(A));
    radio.set_local_address(Some(B));
    let factory_radio = radio.clone();
    let factory: TransportFactory = Arc::new(move || Ok(factory_radio.clone() as Arc<dyn BluetoothTransport>));
    let sharing = start_with_factory(
        &paths,
        settings.clone(),
        Arc::new(TrackingClipboard::default()),
        factory,
    )
    .unwrap();
    wait_listening(&radio);
    let failing = Arc::new(TrackingClipboard::default());
    failing.fail_capability(BtError::unsupported(
        "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
    ));
    let error = match start_with_factory(
        &paths,
        settings,
        failing,
        Arc::new(|| Err(BtError::unsupported("能力失败不得调用工厂"))),
    ) {
        Ok(_) => panic!("能力失败不得启动新代"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), BtErrorKind::Unsupported);
    assert!(radio.is_listening(), "能力失败不得取消正在运行的旧代");
    assert!(sharing.active.load(Ordering::SeqCst));
    drop(sharing);
    let deadline = Instant::now() + Duration::from_secs(1);
    while radio.is_listening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn baseline_unsupported_emits_single_platform_error_without_connecting() {
    let root = Scratch::new();
    let board = Arc::new(UnsupportedClipboard);
    let (mut worker, share) = endpoint(A, board, &root);
    let log_dir = root.0.join("clipboard-logs");
    worker.logger = Some(Arc::new(super::log::ClipboardLog::open(&log_dir)));
    let stream = MockStream::new(Some(A), b"BTCLIP\x01?".to_vec());
    worker.handle(&transport(A), Box::new(stream), false);
    match next_event(&share) {
        ShareEvent::Error(message) => {
            assert!(message.starts_with(PLATFORM_UNSUPPORTED_PREFIX), "{message}");
            assert!(message.contains("X11/XWayland"), "{message}");
        }
        other => panic!("上线前 Unsupported 应只发出 Error，实际 {other:?}"),
    }
    assert!(!share.active.load(Ordering::SeqCst), "Unsupported 必须立即停用会话");
    expect_no_event(&share, Duration::from_millis(120));
    let text = super::log::read_text(&log_dir).unwrap_or_default();
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("stage=session reason=unsupported"))
            .count(),
        1,
        "同一 Unsupported 只能记录一条诊断日志：{text}"
    );
    assert!(!text.contains("reason=before_online"), "{text}");
    drop(share);
}

struct LateSnapshotUnsupported {
    snapshot_calls: AtomicUsize,
}

impl Clipboard for LateSnapshotUnsupported {
    fn snapshot(&self) -> Result<Snapshot, BtError> {
        if self.snapshot_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(Snapshot::Empty);
        }
        Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ))
    }

    fn write(&self, _content: Content) -> Result<(), BtError> {
        Err(BtError::unsupported(
            "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
        ))
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

#[test]
fn sender_after_online_unsupported_emits_connected_then_single_platform_error() {
    let root = Scratch::new();
    let board = Arc::new(LateSnapshotUnsupported {
        snapshot_calls: AtomicUsize::new(0),
    });
    let (worker, share) = endpoint(B, board, &root);
    let stream = MockStream::new(Some(B), b"BTCLIP\x01!".to_vec());
    worker.handle(&transport(B), Box::new(stream), true);
    assert_eq!(next_event(&share), ShareEvent::Connected);
    match next_event(&share) {
        ShareEvent::Error(message) => {
            assert!(message.starts_with(PLATFORM_UNSUPPORTED_PREFIX), "{message}");
            assert!(message.contains("X11/XWayland"), "{message}");
        }
        other => panic!("上线后 Unsupported 应发出平台 Error，实际 {other:?}"),
    }
    assert!(!share.active.load(Ordering::SeqCst), "Unsupported 必须立即停用会话");
    expect_no_event(&share, Duration::from_millis(120));
    drop(share);
}

#[test]
fn sender_runtime_unsupported_never_reconnects_transport() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(B),
        ..Default::default()
    };
    let board = Arc::new(LateSnapshotUnsupported {
        snapshot_calls: AtomicUsize::new(0),
    });
    let radio = Arc::new(transport(B));
    radio.set_local_address(Some(A));
    radio.script_connect(b"BTCLIP\x01!".to_vec());
    let calls = Arc::new(AtomicUsize::new(0));
    let factory: TransportFactory = {
        let calls = calls.clone();
        let radio = radio.clone();
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(radio.clone() as Arc<dyn BluetoothTransport>)
        })
    };
    let sharing = start_with_factory(&paths, settings, board, factory).unwrap();
    assert_eq!(next_event(&sharing), ShareEvent::Connected);
    match next_event(&sharing) {
        ShareEvent::Error(message) => {
            assert!(message.starts_with(PLATFORM_UNSUPPORTED_PREFIX), "{message}");
        }
        other => panic!("运行期 Unsupported 应发出平台 Error，实际 {other:?}"),
    }
    assert!(!sharing.active.load(Ordering::SeqCst));
    thread::sleep(Duration::from_millis(120));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "Unsupported 终态不得重连传输工厂");
    expect_no_event(&sharing, Duration::from_millis(80));
    drop(sharing);
}

#[test]
fn receiver_apply_unsupported_emits_single_platform_error_and_finishes_peer() {
    let root = Scratch::new();
    let board = Arc::new(TestClipboard::new());
    board.set_mode(TestWriteMode::Unsupported);
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), false));
        peer.write_all(b"BTCLIP\x01?").unwrap();
        let mut ack = [0u8; 8];
        peer.read_exact(&mut ack).unwrap();
        assert_eq!(next_event(&share), ShareEvent::Connected);
        peer.write_all(&offer_text(0)).unwrap();
        let (allow, _) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3);
        peer.write_all(&frame(9, &0u64.to_le_bytes())).unwrap();
        let (complete, payload) = read_wire_frame(&mut peer);
        assert_eq!(complete, 10, "平台不支持写回必须完成协议收尾");
        assert_eq!(payload, vec![1, 1], "收尾应为 apply 失败");
        match next_event(&share) {
            ShareEvent::Error(message) => {
                assert!(message.starts_with(PLATFORM_UNSUPPORTED_PREFIX), "{message}");
                assert!(!message.contains("剪贴板写入失败"), "不得发通用写入失败错误：{message}");
            }
            other => panic!("接收端 Unsupported 应发出唯一平台 Error，实际 {other:?}"),
        }
        assert!(
            !share.active.load(Ordering::SeqCst),
            "接收端 Unsupported 必须立即停用会话"
        );
        assert_eq!(board.writes.load(Ordering::SeqCst), 0);
        expect_no_event(&share, Duration::from_millis(120));
        drop(share);
    });
}

#[test]
fn prune_paths_cleans_expired_symlinks_and_handles_text_empty_and_failure() {
    let root = Scratch::new();
    let cache_root = root.0.join("cache");
    let outside = root.0.join("outside");
    fs::create_dir(&cache_root).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"safe").unwrap();
    let expired = cache_root.join("clip-1765812345678-1-1");
    fs::create_dir(&expired).unwrap();
    fs::write(expired.join("old.txt"), b"old").unwrap();
    let future = std::time::SystemTime::now() + Duration::from_secs(90000);
    let text_selection = cache::CurrentClipboard::from_read(Ok(Some(Content::Text("当前文本".into()))));
    cache::prune_paths_at(&cache_root, &text_selection, future);
    assert!(!expired.exists(), "文本剪贴板下过期批次应可清理");
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"safe");

    let expired_empty = cache_root.join("clip-1765812345679-1-2");
    fs::create_dir(&expired_empty).unwrap();
    let empty_selection = cache::CurrentClipboard::from_read(Ok(None));
    cache::prune_paths_at(&cache_root, &empty_selection, future);
    assert!(!expired_empty.exists(), "空剪贴板下过期批次应可清理");

    let kept_on_failure = cache_root.join("clip-1765812345680-1-3");
    fs::create_dir(&kept_on_failure).unwrap();
    let unavailable = cache::CurrentClipboard::from_read(Err(BtError::new(BtErrorKind::Io, "读取失败")));
    cache::prune_paths_at(&cache_root, &unavailable, future);
    assert!(kept_on_failure.exists(), "读取失败必须保守跳过清理");

    #[cfg(unix)]
    {
        let link = cache_root.join("clip-1765812345681-1-4");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let empty_selection = cache::CurrentClipboard::from_read(Ok(None));
        cache::prune_paths_at(&cache_root, &empty_selection, future);
        assert!(fs::symlink_metadata(&link).is_err(), "过期符号链接自身应被移除");
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"safe",
            "清理符号链接不得跟随删除外部目录"
        );
    }
}

#[test]
fn worker_prune_reads_clipboard_on_fixed_actor_thread() {
    struct ThreadRecordingClipboard {
        threads: Mutex<Vec<std::thread::ThreadId>>,
        value: Mutex<Option<Content>>,
    }

    impl Clipboard for ThreadRecordingClipboard {
        fn read(&self) -> Result<Option<Content>, BtError> {
            self.threads.lock().unwrap().push(std::thread::current().id());
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            *self.value.lock().unwrap() = Some(content);
            Ok(())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    let root = Scratch::new();
    fs::create_dir_all(root.0.join(A.to_hex())).unwrap();
    let board = Arc::new(ThreadRecordingClipboard {
        threads: Mutex::new(Vec::new()),
        value: Mutex::new(None),
    });
    let (worker, share) = endpoint(A, board.clone(), &root);
    for _ in 0..2 {
        worker.emit(ShareEvent::Completed {
            sending: false,
            kind: Kind::Files,
            size: 1,
        });
    }
    let threads = board.threads.lock().unwrap().clone();
    assert_eq!(threads.len(), 2, "每次文件接收完成都应经观察线程读取当前剪贴板");
    let caller = std::thread::current().id();
    assert!(
        threads.iter().all(|thread| *thread != caller),
        "不得在调用线程直接读取剪贴板"
    );
    assert!(
        threads.iter().all(|thread| *thread == threads[0]),
        "当前剪贴板读取必须落在同一固定观察线程：{threads:?}"
    );
    drop(share);
    drop(worker);
}

#[test]
fn stuck_generation_releases_lease_after_actor_timeout_and_next_starts() {
    struct StuckReadBoard {
        reads: AtomicUsize,
        gate: Arc<bt_transport::mock::ConnectGate>,
        value: Mutex<Option<Content>>,
    }

    impl Clipboard for StuckReadBoard {
        fn read(&self) -> Result<Option<Content>, BtError> {
            if self.reads.fetch_add(1, Ordering::SeqCst) == 1 {
                self.gate.wait();
            }
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            *self.value.lock().unwrap() = Some(content);
            Ok(())
        }

        fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
            Ok(bt_api::clipboard::legacy_prepared(self, content))
        }
    }

    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let gate = Arc::new(bt_transport::mock::ConnectGate::default());
    let old_board = Arc::new(StuckReadBoard {
        reads: AtomicUsize::new(0),
        gate: gate.clone(),
        value: Mutex::new(None),
    });
    let old_settings = ClipboardSettings {
        enabled: true,
        peer: Some(B),
        ..Default::default()
    };
    let old_radio = Arc::new(transport(B));
    old_radio.set_local_address(Some(A));
    old_radio.script_connect(b"BTCLIP\x01!".to_vec());
    let factory_old: TransportFactory = {
        let radio = old_radio.clone();
        Arc::new(move || Ok(radio.clone() as Arc<dyn BluetoothTransport>))
    };
    let old_sharing = start_with_factory(&paths, old_settings, old_board, factory_old).unwrap();
    assert!(
        gate.wait_entered(Duration::from_secs(1)),
        "旧代应卡在在线后的剪贴板读取"
    );

    let new_settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let new_board = Arc::new(TestClipboard::new());
    let new_radio = Arc::new(transport(A));
    new_radio.set_local_address(Some(B));
    let factory_new: TransportFactory = {
        let radio = new_radio.clone();
        Arc::new(move || Ok(radio.clone() as Arc<dyn BluetoothTransport>))
    };
    let started = Instant::now();
    let new_sharing = start_with_factory(&paths, new_settings, new_board, factory_new).unwrap();
    wait_listening(&new_radio);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "旧代卡在剪贴板读取时必须有界超时并释放代际租约：{:?}",
        started.elapsed()
    );
    gate.release();
    drop(new_sharing);
    drop(old_sharing);
    let deadline = Instant::now() + Duration::from_secs(1);
    while new_radio.is_listening() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}

struct PoolProbeBoard {
    value: Mutex<Option<Content>>,
    serial: AtomicU64,
    gates: Mutex<Vec<Arc<bt_transport::mock::ConnectGate>>>,
    capability_calls: AtomicUsize,
    read_calls: AtomicUsize,
    writes: AtomicUsize,
}

impl PoolProbeBoard {
    fn new(value: Option<Content>) -> Self {
        Self {
            value: Mutex::new(value),
            serial: AtomicU64::new(0),
            gates: Mutex::new(Vec::new()),
            capability_calls: AtomicUsize::new(0),
            read_calls: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        }
    }

    fn external_copy(&self, content: Content) {
        *self.value.lock().unwrap() = Some(content);
        self.serial.fetch_add(1, Ordering::SeqCst);
    }

    fn push_gate(&self) -> Arc<bt_transport::mock::ConnectGate> {
        let gate = Arc::new(bt_transport::mock::ConnectGate::default());
        self.gates.lock().unwrap().push(gate.clone());
        gate
    }
}

impl Clipboard for PoolProbeBoard {
    fn capability(&self) -> Result<(), BtError> {
        self.capability_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn revision(&self) -> Option<u64> {
        Some(self.serial.load(Ordering::SeqCst))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        let gate = {
            let mut gates = self.gates.lock().unwrap();
            if gates.is_empty() {
                None
            } else {
                Some(gates.remove(0))
            }
        };
        if let Some(gate) = gate {
            gate.wait();
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        *self.value.lock().unwrap() = Some(content);
        self.serial.fetch_add(1, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

#[test]
fn faulted_actor_is_replaced_and_restores_baseline_read_write() {
    let root = Scratch::new();
    let board = Arc::new(PoolProbeBoard::new(Some(Content::Text("初始".into()))));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    assert_eq!(worker.actors.detached(), 0);
    board.external_copy(Content::Text("基线".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("基线".into())),
        "先观测一次本地复制，建立可跨线程比较的已知内容锚点"
    );

    let gate = board.push_gate();
    board.external_copy(Content::Text("瞬时".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("瞬时".into())),
        "故障后立即重建新 actor 并对比旧基线，间隙本地新复制必须作为正常变更上报"
    );
    assert!(gate.wait_entered(Duration::from_secs(1)), "旧 actor 应阻塞在读取");
    assert_eq!(worker.actors.detached(), 1, "超时旧 actor 应被摘除并计入 detached");

    let current = worker.current_clipboard().unwrap();
    assert_eq!(current, Some(Content::Text("瞬时".into())));
    assert_eq!(worker.actors.detached(), 1, "旧线程未退出时计数保持有界");

    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "已上报的新基线不得重复重放旧内容"
    );
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    board.external_copy(Content::Text("新内容".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("新内容".into())),
        "重连当前代际后必须恢复读取"
    );

    let radio = transport(A);
    let active = Arc::new(AtomicBool::new(true));
    let mut apply_result = None;
    std::thread::scope(|scope| {
        let monitor = session::PairMonitor::spawn(scope, &radio, A, active.clone(), None, Arc::new(Mutex::new(None)));
        let deadline = Instant::now() + Duration::from_secs(1);
        while monitor.current() != PairState::Paired && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let auth = session::SessionAuth::new(active.clone(), monitor.clone());
        apply_result = Some(worker.clipboard_actor_apply(Content::Text("回写".into()), auth, "listener"));
        monitor.stop();
        active.store(false, Ordering::Release);
    });
    assert!(apply_result.expect("应执行写回").is_ok(), "重建后的 actor 必须恢复写入");
    assert_eq!(board.writes.load(Ordering::SeqCst), 1);
    assert_eq!(board.value.lock().unwrap().clone(), Some(Content::Text("回写".into())));

    gate.release();
    let deadline = Instant::now() + Duration::from_secs(1);
    while worker.actors.detached() > 0 {
        assert!(Instant::now() < deadline, "旧 actor 退出后必须归还 detached 计数");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(worker.actors.detached(), 0);
    drop(share);
    drop(worker);
}

#[test]
fn persistent_actor_hangs_are_bounded_and_recover_after_release() {
    let root = Scratch::new();
    let board = Arc::new(PoolProbeBoard::new(Some(Content::Text("旧".into()))));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    assert_eq!(board.capability_calls.load(Ordering::SeqCst), 1);
    assert_eq!(worker.actors.detached(), 0);
    board.external_copy(Content::Text("基线".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("基线".into())),
        "先观测一次本地复制，建立可跨线程比较的已知内容锚点"
    );

    let gate1 = board.push_gate();
    board.external_copy(Content::Text("一".into()));
    let started = Instant::now();
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("一".into())),
        "第一次超时后立即重建并对比旧基线，间隙本地新内容作为正常变更上报"
    );
    assert!(
        started.elapsed() >= session::ACTOR_NEXT_TIMEOUT && started.elapsed() < Duration::from_secs(2),
        "第一次读取超时必须有界：{:?}",
        started.elapsed()
    );
    assert!(gate1.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);
    assert_eq!(
        board.read_calls.load(Ordering::SeqCst),
        3,
        "基线观测、旧 actor 读取与恢复探针各一次"
    );

    worker.clipboard_actor_reset().unwrap();
    assert_eq!(
        board.capability_calls.load(Ordering::SeqCst),
        3,
        "恢复重建与显式 reset 各检查一次能力"
    );
    assert_eq!(worker.actors.detached(), 1);

    let gate2 = board.push_gate();
    board.external_copy(Content::Text("二".into()));
    let started = Instant::now();
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(
        started.elapsed() >= session::ACTOR_NEXT_TIMEOUT && started.elapsed() < Duration::from_secs(2),
        "第二次读取超时必须有界：{:?}",
        started.elapsed()
    );
    assert!(gate2.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), session::MAX_DETACHED_ACTORS);
    assert_eq!(board.read_calls.load(Ordering::SeqCst), 4);

    let capabilities_before = board.capability_calls.load(Ordering::SeqCst);
    let reads_before = board.read_calls.load(Ordering::SeqCst);
    board.external_copy(Content::Text("三".into()));
    let started = Instant::now();
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "达到 detached 上限必须立即 fail-closed：{:?}",
        started.elapsed()
    );
    assert_eq!(worker.actors.detached(), session::MAX_DETACHED_ACTORS);
    assert_eq!(
        board.capability_calls.load(Ordering::SeqCst),
        capabilities_before,
        "达到 detached 上限不得派生新的 actor 线程"
    );
    assert_eq!(board.read_calls.load(Ordering::SeqCst), reads_before);

    gate1.release();
    gate2.release();
    let deadline = Instant::now() + Duration::from_secs(1);
    while worker.actors.detached() > 0 {
        assert!(Instant::now() < deadline, "挂起线程释放后必须归还 detached 计数");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(worker.actors.detached(), 0);

    worker.clipboard_actor_reset().unwrap();
    assert_eq!(
        board.capability_calls.load(Ordering::SeqCst),
        4,
        "释放后应能自动重建恢复"
    );
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    board.external_copy(Content::Text("四".into()));
    assert_eq!(worker.clipboard_actor_next().unwrap(), Some(Content::Text("四".into())));
    assert_eq!(worker.actors.detached(), 0);
    drop(share);
    drop(worker);
}

struct RefreshUnsupportedBoard {
    value: Mutex<Option<Content>>,
    serial: AtomicU64,
    writes: AtomicUsize,
}

impl RefreshUnsupportedBoard {
    fn new() -> Self {
        Self {
            value: Mutex::new(None),
            serial: AtomicU64::new(0),
            writes: AtomicUsize::new(0),
        }
    }
}

impl Clipboard for RefreshUnsupportedBoard {
    fn revision(&self) -> Option<u64> {
        Some(self.serial.load(Ordering::SeqCst))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        if self.writes.load(Ordering::SeqCst) > 0 {
            return Err(BtError::unsupported(
                "Linux 剪贴板当前需要 X11/XWayland（未检测到 DISPLAY）",
            ));
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        *self.value.lock().unwrap() = Some(content);
        self.serial.fetch_add(1, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

#[test]
fn writeback_refresh_unsupported_terminates_online_session_without_reconnect() {
    let root = Scratch::new();
    let paths = AppPaths::under(&root.0);
    let settings = ClipboardSettings {
        enabled: true,
        peer: Some(A),
        ..Default::default()
    };
    let board = Arc::new(RefreshUnsupportedBoard::new());
    let radio = Arc::new(transport(A));
    radio.set_local_address(Some(B));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory: TransportFactory = {
        let radio = radio.clone();
        let calls = calls.clone();
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(radio.clone() as Arc<dyn BluetoothTransport>)
        })
    };
    let sharing = start_with_factory(&paths, settings, board.clone(), factory).unwrap();
    wait_listening(&radio);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    assert!(radio.deliver(Box::new(Link(stream, A))));
    peer.write_all(b"BTCLIP\x01?").unwrap();
    let mut ack = [0u8; 8];
    peer.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"BTCLIP\x01!");
    assert_eq!(next_event(&sharing), ShareEvent::Waiting);
    assert_eq!(next_event(&sharing), ShareEvent::Connected);
    peer.write_all(&offer_text(0)).unwrap();
    let (allow, _) = read_wire_frame(&mut peer);
    assert_eq!(allow, 3);
    peer.write_all(&frame(9, &0u64.to_le_bytes())).unwrap();
    let (complete, payload) = read_wire_frame(&mut peer);
    assert_eq!(complete, 10, "写后刷新平台不支持也必须完成协议收尾");
    assert_eq!(payload, vec![1, 1], "收尾应为 apply 失败");
    match next_event(&sharing) {
        ShareEvent::Error(message) => {
            assert!(message.starts_with(PLATFORM_UNSUPPORTED_PREFIX), "{message}");
            assert!(message.contains("X11/XWayland"), "{message}");
            assert!(!message.contains("剪贴板写入失败"), "不得降级为普通写入失败：{message}");
        }
        other => panic!("写后刷新 Unsupported 应发出唯一平台 Error，实际 {other:?}"),
    }
    assert!(
        !sharing.active.load(Ordering::SeqCst),
        "写后刷新 Unsupported 必须停用会话"
    );
    assert_eq!(board.writes.load(Ordering::SeqCst), 1, "写回本身已经提交");
    thread::sleep(Duration::from_millis(120));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "Unsupported 终态不得重连传输工厂");
    expect_no_event(&sharing, Duration::from_millis(80));
    drop(sharing);
}

#[test]
fn current_path_preserves_unsupported_and_terminates_with_single_platform_error() {
    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(UnsupportedClipboard), &root);
    let error = worker.current_clipboard().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Unsupported);
    assert!(error.message().contains("X11/XWayland"), "{}", error.message());
    expect_no_event(&share, Duration::from_millis(40));
    drop(worker);
    drop(share);

    let root = Scratch::new();
    let (worker, share) = endpoint(A, Arc::new(UnsupportedClipboard), &root);
    worker.emit(ShareEvent::Completed {
        sending: false,
        kind: Kind::Files,
        size: 1,
    });
    assert_eq!(
        next_event(&share),
        ShareEvent::Completed {
            sending: false,
            kind: Kind::Files,
            size: 1
        },
        "前序完成事件不得被吞"
    );
    match next_event(&share) {
        ShareEvent::Error(message) => {
            assert!(message.starts_with(PLATFORM_UNSUPPORTED_PREFIX), "{message}");
            assert!(message.contains("X11/XWayland"), "{message}");
        }
        other => panic!("Current Unsupported 应发出平台 Error，实际 {other:?}"),
    }
    assert!(!share.active.load(Ordering::SeqCst), "Current Unsupported 必须停用会话");
    expect_no_event(&share, Duration::from_millis(80));
    drop(worker);
    drop(share);
}

struct GapBoard {
    value: Mutex<Option<Content>>,
    revision: AtomicU64,
    reads: AtomicUsize,
    writes: AtomicUsize,
    gate_read: AtomicUsize,
    gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
}

impl GapBoard {
    fn new(content: &str) -> Self {
        Self {
            value: Mutex::new(Some(Content::Text(content.into()))),
            revision: AtomicU64::new(0),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            gate_read: AtomicUsize::new(0),
            gate: Mutex::new(None),
        }
    }

    fn arm_read_gate(&self, index: usize) -> Arc<bt_transport::mock::ConnectGate> {
        let gate = Arc::new(bt_transport::mock::ConnectGate::default());
        *self.gate.lock().unwrap() = Some(gate.clone());
        self.gate_read.store(index, Ordering::SeqCst);
        gate
    }

    fn external_copy(&self, content: Content) {
        *self.value.lock().unwrap() = Some(content);
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    fn value(&self) -> Option<Content> {
        self.value.lock().unwrap().clone()
    }
}

impl Clipboard for GapBoard {
    fn read(&self) -> Result<Option<Content>, BtError> {
        let index = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if index == self.gate_read.load(Ordering::SeqCst) {
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.wait();
            }
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        *self.value.lock().unwrap() = Some(content);
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

#[test]
fn next_fault_gap_local_copy_is_not_overwritten_by_following_remote_apply() {
    let root = Scratch::new();
    let board = Arc::new(GapBoard::new("init"));
    let gate = board.arm_read_gate(2);
    let (worker, share) = endpoint(A, board.clone(), &root);
    let radio = transport(A);
    let (mut peer, stream) = pipe_pair();
    peer.set_timeouts(Some(Duration::from_secs(2)), None).unwrap();
    thread::scope(|scope| {
        scope.spawn(|| worker.handle(&radio, Box::new(Link(stream, A)), true));
        let mut hello = [0u8; 8];
        peer.read_exact(&mut hello).unwrap();
        assert_eq!(&hello, b"BTCLIP\x01?");
        peer.write_all(b"BTCLIP\x01!").unwrap();
        assert_eq!(next_event(&share), ShareEvent::Connected);
        assert_eq!(board.reads.load(Ordering::SeqCst), 1, "上线基线只读取一次初始内容");

        assert!(gate.wait_entered(Duration::from_secs(1)), "下一次读取应阻塞在故障闸门");
        let fault = wait(&share, |event| matches!(event, ShareEvent::Error(_)));
        match fault {
            ShareEvent::Error(message) => assert!(message.contains("暂时无法读取剪贴板"), "{message}"),
            other => panic!("故障恢复应先报告暂时读取失败，实际 {other:?}"),
        }
        let (kind, payload) = read_wire_frame(&mut peer);
        assert_eq!(kind, 1, "故障且本地未变化时先发送 Empty");
        assert!(payload.is_empty());

        board.external_copy(Content::Text("local-after-fault".into()));
        let local = b"local-after-fault";
        let stale = b"remote-stale";
        peer.write_all(&offer_text(stale.len() as u64)).unwrap();
        let (allow, payload) = read_wire_frame(&mut peer);
        assert_eq!(allow, 3, "远端文本请求应获 Allow");
        assert!(payload.is_empty());
        peer.write_all(&frame(8, stale)).unwrap();
        peer.write_all(&frame(9, &(stale.len() as u64).to_le_bytes())).unwrap();
        let (complete, payload) = read_wire_frame(&mut peer);
        assert_eq!(complete, 10, "冲突拒绝也必须完成协议收尾");
        assert_eq!(payload, vec![1, 1], "本地新复制优先，远端 Apply 必须失败关闭");
        assert_eq!(
            board.value(),
            Some(Content::Text("local-after-fault".into())),
            "remote-stale 不得覆盖故障间隙的本地新复制"
        );
        assert_eq!(board.writes.load(Ordering::SeqCst), 0, "拒绝冲突时不得触达底层写入");

        let conflict = wait(&share, |event| matches!(event, ShareEvent::Error(_)));
        match conflict {
            ShareEvent::Error(message) => assert!(message.contains("剪贴板更新冲突"), "{message}"),
            other => panic!("远端 Apply 冲突应报告剪贴板更新冲突，实际 {other:?}"),
        }

        let (kind, offer) = read_wire_frame(&mut peer);
        assert_eq!(kind, 2, "下一轮应把间隙本地新复制作为正常 Offer 上报");
        assert_eq!(offer.len(), 13);
        assert_eq!(offer[0], 0, "本地新复制是文本");
        assert_eq!(u64::from_le_bytes(offer[1..9].try_into().unwrap()), local.len() as u64);
        assert_eq!(&offer[9..13], &0u32.to_le_bytes());
        peer.write_all(&frame(3, &[])).unwrap();
        let (kind, data) = read_wire_frame(&mut peer);
        assert_eq!(kind, 8);
        assert_eq!(data, local);
        let (kind, end) = read_wire_frame(&mut peer);
        assert_eq!(kind, 9);
        assert_eq!(end, (local.len() as u64).to_le_bytes());
        peer.write_all(&frame(10, &[0, 0])).unwrap();
        assert_eq!(
            wait(&share, |event| {
                matches!(
                    event,
                    ShareEvent::Completed {
                        sending: true,
                        kind: Kind::Text,
                        ..
                    }
                )
            }),
            ShareEvent::Completed {
                sending: true,
                kind: Kind::Text,
                size: local.len() as u64,
            },
            "会话仍健康并能完成本地新内容同步"
        );

        gate.release();
        drop(share);
        let deadline = Instant::now() + Duration::from_secs(1);
        while worker.actors.detached() > 0 {
            assert!(Instant::now() < deadline, "旧 actor 退出后必须归还 detached 计数");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(worker.actors.detached(), 0);
    });
    drop(worker);
}

struct X11ResetBoard {
    value: Mutex<Option<Content>>,
    generation: AtomicU64,
    writes: AtomicUsize,
    gates: Mutex<Vec<Arc<bt_transport::mock::ConnectGate>>>,
    observers: Mutex<std::collections::HashMap<std::thread::ThreadId, (u64, u64)>>,
}

impl X11ResetBoard {
    fn new(content: &str) -> Self {
        Self {
            value: Mutex::new(Some(Content::Text(content.into()))),
            generation: AtomicU64::new(0),
            writes: AtomicUsize::new(0),
            gates: Mutex::new(Vec::new()),
            observers: Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn external_copy(&self, content: Content) {
        *self.value.lock().unwrap() = Some(content);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn push_gate(&self) -> Arc<bt_transport::mock::ConnectGate> {
        let gate = Arc::new(bt_transport::mock::ConnectGate::default());
        self.gates.lock().unwrap().push(gate.clone());
        gate
    }

    fn value(&self) -> Option<Content> {
        self.value.lock().unwrap().clone()
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }
}

impl Clipboard for X11ResetBoard {
    fn capability(&self) -> Result<(), BtError> {
        Ok(())
    }

    fn revision(&self) -> Option<u64> {
        let generation = self.generation.load(Ordering::SeqCst);
        let thread = std::thread::current().id();
        let mut observers = self.observers.lock().unwrap();
        match observers.entry(thread) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((generation, 1));
                Some(1)
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let (seen, serial) = entry.get_mut();
                if generation > *seen {
                    *serial = serial.saturating_add(generation - *seen);
                    *seen = generation;
                }
                Some(*serial)
            }
        }
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        let gate = {
            let mut gates = self.gates.lock().unwrap();
            if gates.is_empty() {
                None
            } else {
                Some(gates.remove(0))
            }
        };
        if let Some(gate) = gate {
            gate.wait();
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        *self.value.lock().unwrap() = Some(content);
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

fn wait_no_detached(worker: &Worker) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while worker.actors.detached() > 0 {
        assert!(Instant::now() < deadline, "旧 actor 退出后必须归还 detached 计数");
        thread::sleep(Duration::from_millis(5));
    }
}

fn apply_remote_direct(worker: &Worker, content: Content) -> Result<(), BtError> {
    let radio = transport(A);
    let active = Arc::new(AtomicBool::new(true));
    let mut result = None;
    std::thread::scope(|scope| {
        let monitor = session::PairMonitor::spawn(scope, &radio, A, active.clone(), None, Arc::new(Mutex::new(None)));
        let deadline = Instant::now() + Duration::from_secs(1);
        while monitor.current() != PairState::Paired && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let auth = session::SessionAuth::new(active.clone(), monitor.clone());
        result = Some(worker.clipboard_actor_apply(content, auth, "listener"));
        monitor.stop();
        active.store(false, Ordering::Release);
    });
    result.expect("应执行远端写回")
}

fn establish_known_rev1_x11_init(worker: &Worker, board: &Arc<X11ResetBoard>) {
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("init".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("init".into())),
        "同一旧线程先观测一次复制，建立已知内容锚点"
    );
    let gate = board.push_gate();
    board.external_copy(Content::Text("init".into()));
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(gate.wait_entered(Duration::from_secs(1)));
    gate.release();
    wait_no_detached(worker);
}

#[test]
fn x11_revision_reset_recovers_gap_copy_and_rejects_deferred_apply_conflict() {
    let root = Scratch::new();
    let board = Arc::new(X11ResetBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    establish_known_rev1_x11_init(&worker, &board);

    let gate = board.push_gate();
    board.external_copy(Content::Text("gap-local".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("gap-local".into())),
        "旧序号 1 与新线程重置后的序号 1 不得误判未变，必须上报间隙本地新复制"
    );
    assert!(gate.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);
    assert_eq!(worker.clipboard_actor_next().unwrap(), None, "恢复后不得重复重放");
    gate.release();
    wait_no_detached(&worker);
    drop(share);
    drop(worker);

    let root = Scratch::new();
    let board = Arc::new(X11ResetBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    establish_known_rev1_x11_init(&worker, &board);

    let gate1 = board.push_gate();
    board.external_copy(Content::Text("init".into()));
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(gate1.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);

    let gate2 = board.push_gate();
    board.external_copy(Content::Text("init".into()));
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert_eq!(worker.actors.detached(), session::MAX_DETACHED_ACTORS);
    assert!(gate2.wait_entered(Duration::from_secs(1)));

    board.external_copy(Content::Text("gap-local".into()));
    gate1.release();
    gate2.release();
    wait_no_detached(&worker);

    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "延迟重建后 Apply 成为首操作时不得覆写间隙本地复制");
    assert_eq!(board.value(), Some(Content::Text("gap-local".into())));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("gap-local".into()))
    );
    assert_eq!(worker.clipboard_actor_next().unwrap(), None, "间隙复制只上报一次");
    drop(share);
    drop(worker);
}

#[test]
fn x11_revision_reset_does_not_replay_unchanged_content() {
    let root = Scratch::new();
    let board = Arc::new(X11ResetBoard::new("seed"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    for content in ["c1", "c2", "c3", "stable"] {
        board.external_copy(Content::Text(content.into()));
        assert_eq!(
            worker.clipboard_actor_next().unwrap(),
            Some(Content::Text(content.into()))
        );
    }

    let gate = board.push_gate();
    board.external_copy(Content::Text("stable".into()));
    let started = Instant::now();
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(started.elapsed() >= session::ACTOR_NEXT_TIMEOUT);
    assert!(gate.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "旧序号大于 1 而新线程从 1 起算时，未变内容绝不得重复外发"
    );
    assert_eq!(board.writes(), 0);

    board.external_copy(Content::Text("after-recovery".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("after-recovery".into())),
        "重锚新线程后本地新复制继续按新线程序号正常上报"
    );
    gate.release();
    wait_no_detached(&worker);
    drop(share);
    drop(worker);
}

#[test]
fn x11_unknown_startup_anchor_rejects_blind_apply_and_recovers_sync() {
    let root = Scratch::new();
    let board = Arc::new(X11ResetBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();

    let gate1 = board.push_gate();
    board.external_copy(Content::Text("offline-old".into()));
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(gate1.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);
    worker.clipboard_actor_reset().unwrap();

    let gate2 = board.push_gate();
    board.external_copy(Content::Text("offline-old".into()));
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(gate2.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), session::MAX_DETACHED_ACTORS);
    gate1.release();
    gate2.release();
    wait_no_detached(&worker);

    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "未知启动锚点不得盲目覆写");
    assert_eq!(board.value(), Some(Content::Text("offline-old".into())));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "未知启动锚点恢复后不得盲目外发离线旧内容"
    );

    board.external_copy(Content::Text("new-local".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("new-local".into())),
        "拒绝盲目覆写后会话保持健康并恢复同步"
    );
    drop(share);
    drop(worker);
}

#[test]
fn x11_post_recovery_local_copy_is_not_overwritten_by_late_apply() {
    let root = Scratch::new();
    let board = Arc::new(X11ResetBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    establish_known_rev1_x11_init(&worker, &board);

    let gate = board.push_gate();
    board.external_copy(Content::Text("gap-local".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("gap-local".into()))
    );
    assert!(gate.wait_entered(Duration::from_secs(1)));

    board.external_copy(Content::Text("post-recovery-local".into()));
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0);
    assert_eq!(
        board.value(),
        Some(Content::Text("post-recovery-local".into())),
        "恢复探测后的新本地复制不得被远端旧 Apply 覆写"
    );
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("post-recovery-local".into()))
    );
    gate.release();
    wait_no_detached(&worker);
    drop(share);
    drop(worker);
}

struct ObserverFaultBoard {
    value: Mutex<Option<Content>>,
    generation: AtomicU64,
    writes: AtomicUsize,
    reads: AtomicUsize,
    gates: Mutex<Vec<Arc<bt_transport::mock::ConnectGate>>>,
    observers: Mutex<std::collections::HashMap<std::thread::ThreadId, (u64, u64)>>,
    revision_fault: AtomicBool,
    fault_on_snapshot: AtomicBool,
}

impl ObserverFaultBoard {
    fn new(content: &str) -> Self {
        Self {
            value: Mutex::new(Some(Content::Text(content.into()))),
            generation: AtomicU64::new(0),
            writes: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            gates: Mutex::new(Vec::new()),
            observers: Mutex::new(std::collections::HashMap::new()),
            revision_fault: AtomicBool::new(false),
            fault_on_snapshot: AtomicBool::new(false),
        }
    }

    fn external_copy(&self, content: Content) {
        *self.value.lock().unwrap() = Some(content);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn push_gate(&self) -> Arc<bt_transport::mock::ConnectGate> {
        let gate = Arc::new(bt_transport::mock::ConnectGate::default());
        self.gates.lock().unwrap().push(gate.clone());
        gate
    }

    fn value(&self) -> Option<Content> {
        self.value.lock().unwrap().clone()
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn arm_revision_fault(&self) {
        self.revision_fault.store(true, Ordering::SeqCst);
    }

    fn clear_revision_fault(&self) {
        self.revision_fault.store(false, Ordering::SeqCst);
    }

    fn arm_fault_on_next_snapshot(&self) {
        self.fault_on_snapshot.store(true, Ordering::SeqCst);
    }

    fn read_value(&self) -> Result<Option<Content>, BtError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let gate = {
            let mut gates = self.gates.lock().unwrap();
            if gates.is_empty() {
                None
            } else {
                Some(gates.remove(0))
            }
        };
        if let Some(gate) = gate {
            gate.wait();
        }
        Ok(self.value.lock().unwrap().clone())
    }
}

impl Clipboard for ObserverFaultBoard {
    fn capability(&self) -> Result<(), BtError> {
        Ok(())
    }

    fn revision(&self) -> Option<u64> {
        if self.revision_fault.load(Ordering::SeqCst) {
            self.observers.lock().unwrap().remove(&thread::current().id());
            return None;
        }
        let generation = self.generation.load(Ordering::SeqCst);
        let thread = thread::current().id();
        let mut observers = self.observers.lock().unwrap();
        match observers.entry(thread) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((generation, 1));
                Some(1)
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let (seen, serial) = entry.get_mut();
                if generation > *seen {
                    *serial = serial.saturating_add(generation - *seen);
                    *seen = generation;
                }
                Some(*serial)
            }
        }
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        self.read_value()
    }

    fn snapshot(&self) -> Result<Snapshot, BtError> {
        let value = self.read_value()?;
        if self.fault_on_snapshot.swap(false, Ordering::SeqCst) {
            self.revision_fault.store(true, Ordering::SeqCst);
        }
        Ok(Snapshot::from_content(value.as_ref()))
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        *self.value.lock().unwrap() = Some(content);
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

#[test]
fn observer_fault_during_next_recheck_does_not_allow_stale_apply_after_reconnect_to_one() {
    let root = Scratch::new();
    let board = Arc::new(ObserverFaultBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    board.external_copy(Content::Text("gap-local".into()));
    board.arm_fault_on_next_snapshot();
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "复查序号遇 None 时不得带着失效旧序号转发本地复制"
    );
    board.clear_revision_fault();
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "观察者重连回旧序号 1 时 Apply 不得覆盖本地复制");
    assert_eq!(board.value(), Some(Content::Text("gap-local".into())));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("gap-local".into())),
        "本地复制应在重锚后恰好上报一次"
    );
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    drop(share);
    drop(worker);
}

#[test]
fn observer_fault_after_recover_apply_preserves_pending_and_rejects_stale_apply() {
    let root = Scratch::new();
    let board = Arc::new(ObserverFaultBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("init".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("init".into())),
        "先建立已知内容锚点"
    );

    let gate1 = board.push_gate();
    board.external_copy(Content::Text("init".into()));
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(gate1.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);

    let gate2 = board.push_gate();
    board.external_copy(Content::Text("init".into()));
    let error = worker.clipboard_actor_next().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert_eq!(worker.actors.detached(), session::MAX_DETACHED_ACTORS);
    assert!(gate2.wait_entered(Duration::from_secs(1)));

    board.external_copy(Content::Text("gap-local".into()));
    gate1.release();
    gate2.release();
    wait_no_detached(&worker);

    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "RecoverApply 拒写后不得触达底层写入");

    board.arm_revision_fault();
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "观察者瞬断时不得通过重置基线丢弃挂起的 pending"
    );
    board.clear_revision_fault();
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "pending 未交付前远端 Apply 必须持续拒写");
    assert_eq!(board.value(), Some(Content::Text("gap-local".into())));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("gap-local".into())),
        "pending 本地复制应保留并成功作为本地变更上报"
    );
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    assert_eq!(board.writes(), 0);
    drop(share);
    drop(worker);
}

#[test]
fn recover_next_samples_stable_revision_after_gap_copy_and_does_not_repeat_offer() {
    let root = Scratch::new();
    let board = Arc::new(ObserverFaultBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("init".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("init".into()))
    );

    let old_gate = board.push_gate();
    let probe_gate = board.push_gate();
    board.external_copy(Content::Text("init".into()));
    let result = thread::scope(|scope| {
        let handle = scope.spawn(|| worker.clipboard_actor_next());
        assert!(
            probe_gate.wait_entered(Duration::from_secs(2)),
            "RecoverNext 应在读取快照时阻塞于恢复探针闸门"
        );
        board.external_copy(Content::Text("gap-local".into()));
        probe_gate.release();
        handle.join().unwrap()
    });
    assert_eq!(
        result.unwrap(),
        Some(Content::Text("gap-local".into())),
        "RecoverNext 应稳定重锚到最新序号并恰好上报一次间隙复制"
    );
    let reads = board.reads();
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "重锚到最新序号后下一轮 Next 不得重复 Offer 同一内容"
    );
    assert_eq!(board.reads(), reads, "序号未变的下一轮 Next 不得读取快照");
    old_gate.release();
    wait_no_detached(&worker);
    drop(share);
    drop(worker);
}

struct BoundaryBoard {
    value: Mutex<Option<Content>>,
    writes: AtomicUsize,
    snapshots: AtomicUsize,
    revision_value: AtomicU64,
    revision_queue: Mutex<std::collections::VecDeque<Option<u64>>>,
    post_write_copy: Mutex<Option<Content>>,
    fail_reads: AtomicBool,
    snapshot_gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
    read_gate: Mutex<Option<Arc<bt_transport::mock::ConnectGate>>>,
}

impl BoundaryBoard {
    fn new(content: &str) -> Self {
        Self {
            value: Mutex::new(Some(Content::Text(content.into()))),
            writes: AtomicUsize::new(0),
            snapshots: AtomicUsize::new(0),
            revision_value: AtomicU64::new(0),
            revision_queue: Mutex::new(std::collections::VecDeque::new()),
            post_write_copy: Mutex::new(None),
            fail_reads: AtomicBool::new(false),
            snapshot_gate: Mutex::new(None),
            read_gate: Mutex::new(None),
        }
    }

    fn gate_next_snapshot(&self) -> Arc<bt_transport::mock::ConnectGate> {
        let gate = Arc::new(bt_transport::mock::ConnectGate::default());
        *self.snapshot_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn gate_next_read(&self) -> Arc<bt_transport::mock::ConnectGate> {
        let gate = Arc::new(bt_transport::mock::ConnectGate::default());
        *self.read_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    fn external_copy(&self, content: Content) {
        *self.value.lock().unwrap() = Some(content);
        self.revision_value.fetch_add(1, Ordering::SeqCst);
    }

    fn set_revision(&self, revision: u64) {
        self.revision_value.store(revision, Ordering::SeqCst);
    }

    fn script_revisions(&self, entries: &[Option<u64>]) {
        let mut queue = self.revision_queue.lock().unwrap();
        queue.clear();
        queue.extend(entries.iter().copied());
    }

    fn arm_post_write_copy(&self, content: Content) {
        *self.post_write_copy.lock().unwrap() = Some(content);
    }

    fn fail_reads(&self) {
        self.fail_reads.store(true, Ordering::SeqCst);
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    fn snapshots(&self) -> usize {
        self.snapshots.load(Ordering::SeqCst)
    }

    fn value(&self) -> Option<Content> {
        self.value.lock().unwrap().clone()
    }
}

impl Clipboard for BoundaryBoard {
    fn revision(&self) -> Option<u64> {
        let mut queue = self.revision_queue.lock().unwrap();
        if let Some(entry) = queue.pop_front() {
            return entry;
        }
        Some(self.revision_value.load(Ordering::SeqCst))
    }

    fn snapshot(&self) -> Result<Snapshot, BtError> {
        let gate = self.snapshot_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.wait();
        }
        self.snapshots.fetch_add(1, Ordering::SeqCst);
        Ok(Snapshot::from_content(self.value.lock().unwrap().as_ref()))
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        let gate = self.read_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.wait();
        }
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(BtError::internal("读取剪贴板失败"));
        }
        if let Some(content) = self.post_write_copy.lock().unwrap().take() {
            *self.value.lock().unwrap() = Some(content.clone());
            return Ok(Some(content));
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        *self.value.lock().unwrap() = Some(content);
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn bt_api::clipboard::PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

#[test]
fn unknown_startup_hanging_local_copy_reports_latest_after_recovery_once() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();

    board.external_copy(Content::Text("B".into()));
    board.script_revisions(&[Some(1), Some(1), None]);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "初始 Unknown 锚点复查遇 ObserverLost 时只挂起 pending，不带着旧序号上报"
    );

    board.external_copy(Content::Text("C".into()));
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "已观测变更挂起时远端 Apply 不得覆写最新复制 C");
    assert_eq!(board.value(), Some(Content::Text("C".into())));

    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("C".into())),
        "恢复后必须把最新本机复制 C 当作启动后变更恰好上报一次"
    );
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None, "C 上报后不得重复发送");
    assert_eq!(board.snapshots(), snapshots, "序号未变时不得重复读取快照");
    assert_eq!(board.value(), Some(Content::Text("C".into())));
    drop(share);
    drop(worker);
}

#[test]
fn unknown_startup_drifting_samples_reports_stable_latest_once() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();

    board.external_copy(Content::Text("C".into()));
    board.set_revision(10);
    board.script_revisions(&[Some(1), Some(2), Some(3), Some(4), Some(5), Some(6), Some(7)]);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "3 次稳定采样持续漂移时返回 Ok(None) 延迟到下一轮"
    );
    assert_eq!(board.snapshots(), 3, "持续漂移必须耗尽 3 次有界采样");

    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "漂移清序号后仍保留已观测变更证据并拒绝远端覆写");
    assert_eq!(board.value(), Some(Content::Text("C".into())));

    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("C".into())),
        "下一轮稳定采样到 C 时必须恰好上报一次"
    );
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None, "C 上报后不得重复发送");
    assert_eq!(board.snapshots(), snapshots);
    drop(share);
    drop(worker);
}

#[test]
fn post_write_revision_none_with_local_copy_invalidates_stale_revision() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("init".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("init".into())),
        "先建立已知内容锚点与序号 1"
    );

    board.arm_post_write_copy(Content::Text("B".into()));
    board.script_revisions(&[Some(1), Some(1), None]);
    apply_remote_direct(&worker, Content::Text("remote-write".into())).unwrap();
    assert_eq!(board.writes(), 1);
    assert_eq!(board.value(), Some(Content::Text("B".into())));

    board.set_revision(1);
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 1, "写后旧序号已作废，重连归 1 也不得覆写本地新复制 B");
    assert_eq!(board.value(), Some(Content::Text("B".into())));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("B".into())),
        "本地新复制 B 必须在重连归 1 后正常上报"
    );
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    assert_eq!(board.snapshots(), snapshots);
    drop(share);
    drop(worker);
}

#[test]
fn post_write_revision_none_with_read_failure_never_echoes_after_echo_window() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("init"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("init".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("init".into()))
    );

    board.fail_reads();
    board.script_revisions(&[Some(1), Some(1), None]);
    apply_remote_direct(&worker, Content::Text("remote-write".into())).unwrap();
    assert_eq!(board.writes(), 1);
    assert_eq!(board.value(), Some(Content::Text("remote-write".into())));

    board.set_revision(2);
    thread::sleep(Duration::from_millis(1100));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "超过 1 秒回声窗口后以更大递增序号重连也不得把刚写入的远端内容反向回传"
    );
    assert_eq!(board.value(), Some(Content::Text("remote-write".into())));
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    assert_eq!(board.snapshots(), snapshots);

    board.external_copy(Content::Text("local-next".into()));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("local-next".into())),
        "随后本地真正复制的新内容应正常上报"
    );
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    drop(share);
    drop(worker);
}

#[test]
fn unknown_apply_revision_bump_then_lock_none_preserves_change_for_latest_c() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    board.set_revision(1);
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("B".into()));
    board.script_revisions(&[Some(2), None]);
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "写前发现序号漂移后锁内失联也不得写入");
    assert_eq!(board.value(), Some(Content::Text("B".into())));

    board.external_copy(Content::Text("C".into()));
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "最新本机复制 C 未被交付前远端 Apply 必须持续拒写");
    assert_eq!(board.value(), Some(Content::Text("C".into())));
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("C".into())),
        "升级为 ChangedUnknown 后恢复稳定时必须恰好上报最新本机复制 C"
    );
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None, "C 上报后不得重复发送");
    assert_eq!(board.snapshots(), snapshots);
    drop(share);
    drop(worker);
}

#[test]
fn unknown_switchback_drift_then_stabilize_reports_latest_c_once() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    board.set_revision(1);
    worker.clipboard_actor_reset().unwrap();
    board.script_revisions(&[None]);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "冷启动遇 None 先作废旧序号并保留 ColdUnknown"
    );

    board.external_copy(Content::Text("C".into()));
    board.set_revision(3);
    board.script_revisions(&[Some(3), Some(2), Some(3), Some(3), Some(3)]);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("C".into())),
        "切回采样首轮 2 -> 3 漂移、次轮 3 -> 3 稳定时必须凭 drifted 升级并直接上报 C"
    );
    assert_eq!(board.snapshots(), 2, "两轮稳定采样各读取一次快照");
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None, "C 上报后不得重复发送");
    assert_eq!(board.snapshots(), snapshots);
    assert_eq!(board.writes(), 0);
    drop(share);
    drop(worker);
}

#[test]
fn cold_start_none_then_switchback_three_drifts_reports_stable_c_once() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    board.set_revision(1);
    worker.clipboard_actor_reset().unwrap();
    board.script_revisions(&[None]);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "冷启动先遇 None 作废旧序号"
    );

    board.external_copy(Content::Text("C".into()));
    board.set_revision(10);
    board.script_revisions(&[Some(1), Some(2), Some(3), Some(4), Some(5), Some(6), Some(7)]);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "切回采样 3 对 Some 持续漂移必须返回 Ok(None) 延迟下一轮"
    );
    assert_eq!(board.snapshots(), 3, "持续漂移必须耗尽 3 次有界采样");
    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "漂移证据升级为 ChangedUnknown 后抢先 Apply 必须拒写");
    assert_eq!(board.value(), Some(Content::Text("C".into())));

    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("C".into())),
        "下轮稳定读到 C 时必须恰好上报一次"
    );
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None, "C 上报后不得重复发送");
    assert_eq!(board.snapshots(), snapshots);
    drop(share);
    drop(worker);
}

#[test]
fn unknown_change_survives_actor_timeout_replacement_and_reports_c_once() {
    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    board.set_revision(1);
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("B".into()));
    board.script_revisions(&[Some(2), Some(2), None]);
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "初始 ColdUnknown 复查遇 ObserverLost 时挂起本机变更并返回 Ok(None)"
    );
    board.external_copy(Content::Text("C".into()));

    let gate = board.gate_next_snapshot();
    let started = Instant::now();
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("C".into())),
        "快照超时换新 actor 线程后 RecoverNext 必须收到 ChangedUnknown 并上报 C"
    );
    assert!(
        started.elapsed() >= session::ACTOR_NEXT_TIMEOUT,
        "旧 actor 必须按超时摘除后再由新 actor 恢复：{:?}",
        started.elapsed()
    );
    assert!(gate.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);
    let snapshots = board.snapshots();
    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        None,
        "换线程恢复后 C 只上报一次"
    );
    assert_eq!(board.snapshots(), snapshots);
    assert_eq!(board.writes(), 0);
    gate.release();
    wait_no_detached(&worker);
    drop(share);
    drop(worker);

    let root = Scratch::new();
    let board = Arc::new(BoundaryBoard::new("offline-old"));
    let (worker, share) = endpoint(A, board.clone(), &root);
    board.set_revision(1);
    worker.clipboard_actor_reset().unwrap();
    board.external_copy(Content::Text("B".into()));
    board.script_revisions(&[Some(2), Some(2), None]);
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    board.external_copy(Content::Text("C".into()));

    let read_gate = board.gate_next_read();
    let started = Instant::now();
    let error = worker.current_clipboard().unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Timeout);
    assert!(
        started.elapsed() >= session::ACTOR_CURRENT_TIMEOUT,
        "旧 actor 读取超时必须有界：{:?}",
        started.elapsed()
    );
    assert!(read_gate.wait_entered(Duration::from_secs(1)));
    assert_eq!(worker.actors.detached(), 1);

    let error = apply_remote_direct(&worker, Content::Text("remote-stale".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "RecoverApply 遇 ChangedUnknown 必须拒写零写入");
    assert_eq!(board.value(), Some(Content::Text("C".into())));
    let error = apply_remote_direct(&worker, Content::Text("remote-again".into())).unwrap_err();
    assert_eq!(error.kind(), BtErrorKind::Busy);
    assert_eq!(error.message(), "剪贴板已更新");
    assert_eq!(board.writes(), 0, "冲突后锚点仍为 ChangedUnknown 并持续保护 pending C");

    assert_eq!(
        worker.clipboard_actor_next().unwrap(),
        Some(Content::Text("C".into())),
        "RecoverApply 挂起的可共享快照 C 必须由后续 Next 恰好上报一次"
    );
    let snapshots = board.snapshots();
    assert_eq!(worker.clipboard_actor_next().unwrap(), None);
    assert_eq!(board.snapshots(), snapshots);
    read_gate.release();
    wait_no_detached(&worker);
    drop(share);
    drop(worker);
}
