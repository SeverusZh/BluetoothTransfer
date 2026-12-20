use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bt_core::{BtError, BtErrorKind};
use x11rb::reexports::x11rb_protocol::parse_display::ParsedDisplay;
use x11rb::reexports::x11rb_protocol::xauth::{get_auth, Family};
use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
use x11rb::utils::RawFdContainer;

use super::{x11_map, x11_timeout, x11_unsupported, X11_CONNECT_TIMEOUT, X11_IO_POLL_TIMEOUT};

pub(crate) type X11Connection = RustConnection<BoundedStream>;

fn timeout_io_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "X11 操作超时")
}

fn poll_timeout_ms(remaining: Duration) -> i32 {
    let millis = remaining.as_millis();
    if millis == 0 {
        1
    } else {
        millis.min(i32::MAX as u128) as i32
    }
}

#[derive(Debug)]
pub(crate) struct BoundedStream {
    inner: DefaultStream,
    timeout: Duration,
    operation_deadline: Arc<Mutex<Option<Instant>>>,
}

impl BoundedStream {
    pub(crate) fn new(inner: DefaultStream) -> Self {
        Self {
            inner,
            timeout: X11_IO_POLL_TIMEOUT,
            operation_deadline: Arc::new(Mutex::new(None)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_timeout(inner: DefaultStream, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            operation_deadline: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn set_operation_deadline(&self, deadline: Option<Instant>) {
        if let Ok(mut slot) = self.operation_deadline.lock() {
            *slot = deadline;
        }
    }

    pub(crate) fn operation_deadline(&self) -> Option<Instant> {
        self.operation_deadline.lock().ok().and_then(|slot| *slot)
    }

    pub(crate) fn raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }

    /// 轮询连接可读，同时受显式 deadline 与当前操作截止时间约束。
    pub(crate) fn wait_readable_until(&self, deadline: Instant) -> io::Result<()> {
        loop {
            let now = Instant::now();
            let target = self.operation_deadline().map_or(deadline, |op| op.min(deadline));
            if now >= target {
                return Err(timeout_io_error());
            }
            let remaining = target.saturating_duration_since(now);
            let mut poll_fd = libc::pollfd {
                fd: self.inner.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // 安全性：fd 由存活至调用期间的 BoundedStream 持有，pollfd 为有效栈上结构。
            let ready = unsafe { libc::poll(&mut poll_fd, 1, poll_timeout_ms(remaining)) };
            if ready > 0 {
                if Instant::now() >= target {
                    return Err(timeout_io_error());
                }
                return Ok(());
            }
            if ready == 0 {
                continue;
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
    }

    fn operation_deadline_expired(&self) -> bool {
        self.operation_deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
}

impl AsRawFd for BoundedStream {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

impl Stream for BoundedStream {
    fn poll(&self, mode: PollMode) -> io::Result<()> {
        let fd = self.inner.as_raw_fd();
        let events =
            (if mode.readable() { libc::POLLIN } else { 0 }) | (if mode.writable() { libc::POLLOUT } else { 0 });
        let per_poll_deadline = Instant::now() + self.timeout;
        loop {
            let now = Instant::now();
            let deadline = match self.operation_deadline() {
                Some(operation) => operation.min(per_poll_deadline),
                None => per_poll_deadline,
            };
            if now >= deadline {
                return Err(timeout_io_error());
            }
            let remaining = deadline.saturating_duration_since(now);
            let mut poll_fd = libc::pollfd { fd, events, revents: 0 };
            // 安全性：fd 由存活至调用期间的 BoundedStream 持有，pollfd 为有效栈上结构。
            let ready = unsafe { libc::poll(&mut poll_fd, 1, poll_timeout_ms(remaining)) };
            if ready > 0 {
                if Instant::now() >= deadline {
                    return Err(timeout_io_error());
                }
                return Ok(());
            }
            if ready == 0 {
                return Err(timeout_io_error());
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
    }

    fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        // 截止后将非阻塞读取视为暂不可读，避免 x11rb 读取循环中途报错丢失已解析事件；
        // 阻塞路径由 poll 统一返回超时错误。
        if self.operation_deadline_expired() {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        self.inner.read(buf, fd_storage)
    }

    fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
        if self.operation_deadline_expired() {
            return Err(timeout_io_error());
        }
        self.inner.write(buf, fds)
    }
}

struct OperationDeadlineGuard<'a> {
    stream: &'a BoundedStream,
    previous: Option<Instant>,
}

impl Drop for OperationDeadlineGuard<'_> {
    fn drop(&mut self) {
        self.stream.set_operation_deadline(self.previous);
    }
}

pub(crate) fn with_operation_deadline<T>(
    connection: &X11Connection,
    deadline: Instant,
    operation: impl FnOnce() -> Result<T, BtError>,
) -> Result<T, BtError> {
    let stream = connection.stream();
    let previous = stream.operation_deadline();
    let effective = previous.map_or(deadline, |value| value.min(deadline));
    stream.set_operation_deadline(Some(effective));
    let guard = OperationDeadlineGuard { stream, previous };
    let result = operation();
    drop(guard);
    result
}

pub(crate) fn operation_budget<T>(
    connection: &X11Connection,
    budget: Duration,
    operation: impl FnOnce() -> Result<T, BtError>,
) -> Result<T, BtError> {
    let deadline = Instant::now().checked_add(budget).unwrap_or_else(Instant::now);
    with_operation_deadline(connection, deadline, operation)
}

pub(crate) fn deadline_after(duration: Duration) -> Instant {
    Instant::now().checked_add(duration).unwrap_or_else(Instant::now)
}

pub(crate) type ResolverFn = Arc<dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync>;

#[derive(Clone)]
struct ResolutionOutcome {
    result: Result<Vec<SocketAddr>, (io::ErrorKind, String)>,
}

struct PendingResolution {
    host: String,
    port: u16,
    state: Arc<(Mutex<Option<ResolutionOutcome>>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

pub(crate) struct HostResolver {
    in_flight: Mutex<Option<PendingResolution>>,
}

impl HostResolver {
    pub(crate) const fn new() -> Self {
        Self {
            in_flight: Mutex::new(None),
        }
    }

    fn lock_slot(&self) -> std::sync::MutexGuard<'_, Option<PendingResolution>> {
        self.in_flight.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn resolve(&self, host: &str, port: u16, deadline: Instant, resolver: ResolverFn) -> io::Result<Vec<SocketAddr>> {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(timeout_io_error());
            }
            let waiting_state = {
                let mut slot = self.lock_slot();
                match slot.take() {
                    Some(pending) if pending.host == host && pending.port == port => {
                        let state = pending.state.clone();
                        *slot = Some(pending);
                        Some(state)
                    }
                    Some(pending) => {
                        let finished = pending.state.0.lock().map_or(true, |guard| guard.is_some());
                        if finished {
                            let handle = pending.handle;
                            drop(slot);
                            if let Some(handle) = handle {
                                let _ = handle.join();
                            }
                            continue;
                        }
                        *slot = Some(pending);
                        return Err(timeout_io_error());
                    }
                    None => {
                        let state = Arc::new((Mutex::new(None), Condvar::new()));
                        let state_clone = state.clone();
                        let host_name = host.to_string();
                        let resolver_clone = resolver.clone();
                        let handle = std::thread::Builder::new()
                            .name("bt-x11-resolver".into())
                            .spawn(move || {
                                let result = resolver_clone(&host_name, port);
                                let outcome = ResolutionOutcome {
                                    result: result.map_err(|error| (error.kind(), error.to_string())),
                                };
                                let (lock, condition) = &*state_clone;
                                let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                                *guard = Some(outcome);
                                condition.notify_all();
                            })
                            .map_err(io::Error::other)?;
                        *slot = Some(PendingResolution {
                            host: host.to_string(),
                            port,
                            state,
                            handle: Some(handle),
                        });
                        drop(slot);
                        continue;
                    }
                }
            };
            let Some(state) = waiting_state else {
                return Err(timeout_io_error());
            };
            let (lock, condition) = &*state;
            let outcome = {
                let mut guard = lock.lock().unwrap_or_else(|poison| poison.into_inner());
                loop {
                    if let Some(outcome) = guard.as_ref() {
                        break outcome.clone();
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(timeout_io_error());
                    }
                    let wait = deadline.saturating_duration_since(now);
                    let (new_guard, _timeout) = condition
                        .wait_timeout(guard, wait)
                        .unwrap_or_else(|poison| poison.into_inner());
                    guard = new_guard;
                }
            };
            let handle = {
                let mut slot = self.lock_slot();
                let same = slot.as_ref().is_some_and(|pending| Arc::ptr_eq(&pending.state, &state));
                if same {
                    slot.take().and_then(|pending| pending.handle)
                } else {
                    None
                }
            };
            if let Some(handle) = handle {
                let _ = handle.join();
            }
            return match outcome.result {
                Ok(addresses) => Ok(addresses),
                Err((kind, message)) => Err(io::Error::new(kind, message)),
            };
        }
    }
}

static HOST_RESOLVER: HostResolver = HostResolver::new();

fn system_resolver(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Ok((host, port).to_socket_addrs()?.collect())
}

pub(crate) fn resolve_host_with(
    host: &str,
    port: u16,
    deadline: Instant,
    resolver: &HostResolver,
    dns: ResolverFn,
) -> io::Result<Vec<SocketAddr>> {
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ]);
    }
    let literal = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = literal.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    resolver.resolve(host, port, deadline, dns)
}

fn resolve_host(host: &str, port: u16, deadline: Instant) -> io::Result<Vec<SocketAddr>> {
    let dns: ResolverFn = Arc::new(system_resolver);
    resolve_host_with(host, port, deadline, &HOST_RESOLVER, dns)
}

fn create_nonblocking_socket(domain: libc::c_int) -> io::Result<OwnedFd> {
    // 安全性：socket 只创建新 fd，不借用进程内指针；失败返回 -1 由 last_os_error 读取。
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // 安全性：fd 为新创建且无人持有的有效描述符，交由 OwnedFd 独占并在 Drop 关闭。
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn socket_error(fd: &OwnedFd) -> io::Result<libc::c_int> {
    let mut error: libc::c_int = 0;
    let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // 安全性：error/length 为本函数持有的有效可写栈内存。
    let result = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut error as *mut libc::c_int).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(error)
}

fn wait_socket_connected(fd: &OwnedFd, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_io_error());
        }
        let mut poll_fd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // 安全性：fd 由调用方持有且存活至本次 poll 返回。
        let ready = unsafe { libc::poll(&mut poll_fd, 1, poll_timeout_ms(remaining)) };
        if ready > 0 {
            let error = socket_error(fd)?;
            if error == 0 {
                return Ok(());
            }
            return Err(io::Error::from_raw_os_error(error));
        }
        if ready == 0 {
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
}

fn sockaddr_from_ip(address: &SocketAddr) -> (libc::c_int, libc::sockaddr_storage, libc::socklen_t) {
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match address {
        SocketAddr::V4(address) => {
            let raw = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: address.port().to_be(),
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(address.ip().octets()),
                },
                sin_zero: [0; 8],
            };
            // 安全性：storage 为对齐且未初始化的 sockaddr_storage，可容纳 sockaddr_in。
            unsafe {
                std::ptr::write(
                    (&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in>(),
                    raw,
                );
            }
            (
                libc::AF_INET,
                storage,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        }
        SocketAddr::V6(address) => {
            let raw = libc::sockaddr_in6 {
                sin6_family: libc::AF_INET6 as libc::sa_family_t,
                sin6_port: address.port().to_be(),
                sin6_flowinfo: address.flowinfo(),
                sin6_addr: libc::in6_addr {
                    s6_addr: address.ip().octets(),
                },
                sin6_scope_id: address.scope_id(),
            };
            // 安全性：storage 为对齐且未初始化的 sockaddr_storage，可容纳 sockaddr_in6。
            unsafe {
                std::ptr::write(
                    (&mut storage as *mut libc::sockaddr_storage).cast::<libc::sockaddr_in6>(),
                    raw,
                );
            }
            (
                libc::AF_INET6,
                storage,
                std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
            )
        }
    }
}

pub(crate) fn connect_tcp_address(address: &SocketAddr, deadline: Instant) -> io::Result<OwnedFd> {
    let (domain, storage, length) = sockaddr_from_ip(address);
    let fd = create_nonblocking_socket(domain)?;
    loop {
        if Instant::now() >= deadline {
            return Err(timeout_io_error());
        }
        // 安全性：storage/length 来自有效 sockaddr 构造，fd 为本函数持有的非阻塞套接字。
        let result = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&storage as *const libc::sockaddr_storage).cast(),
                length,
            )
        };
        if result == 0 {
            return Ok(fd);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) | Some(libc::EINPROGRESS) | Some(libc::EAGAIN) => {
                match wait_socket_connected(&fd, deadline) {
                    Ok(()) => return Ok(fd),
                    Err(wait_error) if wait_error.raw_os_error() == Some(libc::EAGAIN) && Instant::now() < deadline => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        std::thread::sleep(Duration::from_millis(1).min(remaining));
                    }
                    Err(wait_error) => return Err(wait_error),
                }
            }
            _ => return Err(error),
        }
    }
}

pub(crate) fn connect_unix_name(name: &[u8], abstract_name: bool, deadline: Instant) -> io::Result<OwnedFd> {
    if name.is_empty() || name.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "X11 Unix 套接字路径非法"));
    }
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let capacity = address.sun_path.len();
    let length = if abstract_name {
        if name.len() + 1 > capacity {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "X11 抽象套接字名称过长"));
        }
        for (index, byte) in name.iter().enumerate() {
            address.sun_path[index + 1] = *byte as libc::c_char;
        }
        std::mem::offset_of!(libc::sockaddr_un, sun_path) + 1 + name.len()
    } else {
        if name.len() >= capacity {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "X11 Unix 套接字路径过长"));
        }
        for (index, byte) in name.iter().enumerate() {
            address.sun_path[index] = *byte as libc::c_char;
        }
        std::mem::offset_of!(libc::sockaddr_un, sun_path) + name.len() + 1
    };
    let fd = create_nonblocking_socket(libc::AF_UNIX)?;
    loop {
        if Instant::now() >= deadline {
            return Err(timeout_io_error());
        }
        // 安全性：address/length 为有效 sockaddr_un 构造，fd 为本函数持有的非阻塞套接字。
        let result = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                (&address as *const libc::sockaddr_un).cast(),
                length as libc::socklen_t,
            )
        };
        if result == 0 {
            return Ok(fd);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) | Some(libc::EINPROGRESS) => match wait_socket_connected(&fd, deadline) {
                Ok(()) => return Ok(fd),
                Err(wait_error) if wait_error.raw_os_error() == Some(libc::EAGAIN) && Instant::now() < deadline => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(Duration::from_millis(1).min(remaining));
                }
                Err(wait_error) => return Err(wait_error),
            },
            Some(libc::EAGAIN) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(timeout_io_error());
                }
                let slice = remaining.min(Duration::from_millis(10));
                let mut poll_fd = libc::pollfd {
                    fd: fd.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // 安全性：fd 存活至 poll 调用期间。
                let ready = unsafe { libc::poll(&mut poll_fd, 1, poll_timeout_ms(slice)) };
                if ready > 0 {
                    let so_error = socket_error(&fd)?;
                    if so_error != 0 && so_error != libc::EAGAIN {
                        return Err(io::Error::from_raw_os_error(so_error));
                    }
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(timeout_io_error());
                }
                std::thread::sleep(Duration::from_millis(1).min(remaining));
            }
            _ => return Err(error),
        }
    }
}

pub(crate) fn connect_unix_target(path: &str, deadline: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_bytes();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    match connect_unix_name(bytes, true, deadline) {
        Ok(fd) => return Ok(UnixStream::from(fd)),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => return Err(error),
        Err(_) => {}
    }
    match connect_unix_name(bytes, false, deadline) {
        Ok(fd) => Ok(UnixStream::from(fd)),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Err(error),
        Err(error) => Err(error),
    }
}

pub(crate) fn connect_tcp_target(host: &str, port: u16, deadline: Instant) -> io::Result<TcpStream> {
    let addresses = resolve_host(host, port, deadline)?;
    let mut last_error = None;
    for address in addresses {
        if Instant::now() >= deadline {
            return Err(timeout_io_error());
        }
        match connect_tcp_address(&address, deadline) {
            Ok(fd) => return Ok(TcpStream::from(fd)),
            Err(error) => {
                if error.kind() == io::ErrorKind::TimedOut {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "无可用地址")))
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum X11Target {
    UnixSocket(String),
    TcpHost(String, u16),
}

fn tcp_port(display: u16) -> Result<u16, BtError> {
    6000u16
        .checked_add(display)
        .ok_or_else(|| x11_unsupported(format!("X11 显示号 {display} 超出 TCP 端口范围")))
}

pub(crate) fn display_targets(parsed: &ParsedDisplay) -> Result<Vec<X11Target>, BtError> {
    let mut targets = Vec::new();
    let protocol = parsed.protocol.as_deref();
    let unix_host = parsed.host.is_empty() || parsed.host == "unix";
    if protocol == Some("unix") || unix_host {
        let path = if parsed.host.starts_with('/') {
            parsed.host.clone()
        } else {
            format!("/tmp/.X11-unix/X{}", parsed.display)
        };
        targets.push(X11Target::UnixSocket(path));
        if protocol.is_none() && parsed.host.is_empty() {
            targets.push(X11Target::TcpHost("localhost".to_string(), tcp_port(parsed.display)?));
        }
    } else {
        targets.push(X11Target::TcpHost(parsed.host.clone(), tcp_port(parsed.display)?));
    }
    Ok(targets)
}

fn connect_target(target: &X11Target, deadline: Instant) -> io::Result<(DefaultStream, Family, Vec<u8>)> {
    match target {
        X11Target::UnixSocket(path) => {
            let stream = connect_unix_target(path, deadline)?;
            let (stream, (family, address)) = DefaultStream::from_unix_stream(stream)?;
            Ok((stream, family, address))
        }
        X11Target::TcpHost(host, port) => {
            let stream = connect_tcp_target(host, *port, deadline)?;
            let (stream, (family, address)) = DefaultStream::from_tcp_stream(stream)?;
            Ok((stream, family, address))
        }
    }
}

const MAX_AUTH_READ_THREADS: usize = 1;

struct AuthReaderPool {
    active: Mutex<usize>,
    released: Condvar,
}

impl AuthReaderPool {
    const fn new() -> Self {
        Self {
            active: Mutex::new(0),
            released: Condvar::new(),
        }
    }
}

static AUTH_READERS: AuthReaderPool = AuthReaderPool::new();

struct AuthReaderSlot;

impl Drop for AuthReaderSlot {
    fn drop(&mut self) {
        let mut active = AUTH_READERS.active.lock().unwrap_or_else(|poison| poison.into_inner());
        *active = active.saturating_sub(1);
        AUTH_READERS.released.notify_all();
    }
}

fn acquire_auth_reader_slot(deadline: Instant) -> Result<AuthReaderSlot, BtError> {
    let mut active = AUTH_READERS.active.lock().unwrap_or_else(|poison| poison.into_inner());
    loop {
        if *active < MAX_AUTH_READ_THREADS {
            *active += 1;
            return Ok(AuthReaderSlot);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(x11_timeout("连接"));
        }
        let remaining = deadline.saturating_duration_since(now);
        let (guard, wait) = AUTH_READERS
            .released
            .wait_timeout(active, remaining)
            .unwrap_or_else(|poison| poison.into_inner());
        active = guard;
        if wait.timed_out() && Instant::now() >= deadline {
            return Err(x11_timeout("连接"));
        }
    }
}

pub(crate) fn load_auth_with(
    getter: impl FnOnce() -> io::Result<Option<(Vec<u8>, Vec<u8>)>> + Send + 'static,
    explicit: bool,
    deadline: Instant,
) -> Result<(Vec<u8>, Vec<u8>), BtError> {
    let slot = acquire_auth_reader_slot(deadline)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        drop(slot);
        return Err(x11_timeout("连接"));
    }
    let (sender, receiver) = sync_channel(1);
    let handle = std::thread::Builder::new()
        .name("bt-x11-auth".into())
        .spawn(move || {
            let _slot = slot;
            let _ = sender.send(getter());
        })
        .map_err(|error| x11_unsupported(format!("启动 X11 认证读取线程失败：{error}")))?;
    let result = match receiver.recv_timeout(remaining) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            drop(handle);
            return Err(x11_timeout("连接"));
        }
        Err(RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            return Err(x11_unsupported("读取 X11 认证信息失败：认证读取线程异常退出"));
        }
    };
    let _ = handle.join();
    match result {
        Ok(Some((name, data))) => Ok((name, data)),
        Ok(None) => Ok((Vec::new(), Vec::new())),
        Err(error) => {
            if !explicit && error.kind() == io::ErrorKind::NotFound {
                Ok((Vec::new(), Vec::new()))
            } else {
                Err(x11_unsupported(format!("读取 X11 认证信息失败：{error}")))
            }
        }
    }
}

pub(crate) fn load_auth(
    family: Family,
    address: &[u8],
    display: u16,
    deadline: Instant,
) -> Result<(Vec<u8>, Vec<u8>), BtError> {
    let explicit = std::env::var_os("XAUTHORITY").is_some();
    let address = address.to_vec();
    load_auth_with(move || get_auth(family, &address, display), explicit, deadline)
}

pub(crate) fn connect_parsed_with_budget(
    parsed: &ParsedDisplay,
    budget: Duration,
) -> Result<(X11Connection, usize), BtError> {
    let screen = usize::from(parsed.screen);
    let deadline = deadline_after(budget);
    let targets = display_targets(parsed)?;
    let mut last_error = None;
    for target in targets {
        let connected = match connect_target(&target, deadline) {
            Ok(value) => value,
            Err(error) => {
                let mapped = x11_map("连接", error);
                if mapped.kind() == BtErrorKind::Timeout {
                    return Err(mapped);
                }
                last_error = Some(mapped.message().to_string());
                continue;
            }
        };
        let (stream, family, address) = connected;
        if Instant::now() >= deadline {
            return Err(x11_timeout("连接"));
        }
        let (auth_name, auth_data) = load_auth(family, &address, parsed.display, deadline)?;
        if Instant::now() >= deadline {
            return Err(x11_timeout("连接"));
        }
        let bounded = BoundedStream::new(stream);
        let operation = deadline;
        bounded.set_operation_deadline(Some(operation));
        match X11Connection::connect_to_stream_with_auth_info(bounded, screen, auth_name, auth_data) {
            Ok(connection) => {
                connection.stream().set_operation_deadline(None);
                return Ok((connection, screen));
            }
            Err(error) => {
                let mapped = x11_map("连接", error);
                if mapped.kind() == BtErrorKind::Timeout {
                    return Err(mapped);
                }
                last_error = Some(mapped.message().to_string());
            }
        }
    }
    Err(x11_unsupported(format!(
        "无法连接 X11：{}",
        last_error.unwrap_or_else(|| "无可用地址".to_string())
    )))
}

pub(crate) fn connect_parsed(parsed: &ParsedDisplay) -> Result<(X11Connection, usize), BtError> {
    connect_parsed_with_budget(parsed, X11_CONNECT_TIMEOUT)
}

/// 用纯语法解析结果构造连接目标，支持 `unix:0`/`unix:0.0` 且不进行任何文件系统探测。
pub(crate) fn parse_x11_display(display: &str) -> Result<ParsedDisplay, BtError> {
    let parsed = crate::clipboard::parse_linux_display(display)
        .ok_or_else(|| x11_unsupported(format!("无法解析 DISPLAY：{display}")))?;
    Ok(ParsedDisplay {
        host: parsed.host,
        protocol: parsed.protocol,
        display: parsed.display,
        screen: parsed.screen,
    })
}

pub(crate) fn connect_x11() -> Result<(X11Connection, usize), BtError> {
    let display = std::env::var("DISPLAY").map_err(|error| x11_unsupported(format!("无法解析 DISPLAY：{error}")))?;
    let parsed = parse_x11_display(&display)?;
    connect_parsed(&parsed)
}
