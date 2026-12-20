use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

#[cfg(any(target_os = "linux", windows))]
use std::cell::Cell;

use crossbeam_channel::{unbounded, Receiver, TryRecvError};

#[derive(Debug)]
pub struct InputLine {
    pub seq: u64,
    pub text: String,
}

impl Drop for InputLine {
    fn drop(&mut self) {
        scrub_secret(&mut self.text);
    }
}

/// 覆写并清空可能包含 PIN 或提示应答的字符串，避免原文留在堆内存或错误路径中。
pub(crate) fn scrub_secret(text: &mut String) {
    if text.is_empty() {
        return;
    }
    // 安全性：把原 UTF-8 字节全部覆写为零字节（合法 UTF-8）后再清空。
    unsafe {
        text.as_bytes_mut().fill(0);
    }
    text.clear();
}

pub enum LineStatus {
    Line(std::io::Result<InputLine>),
    Empty,
    Closed,
}

struct RawLine {
    seq: u64,
    result: std::io::Result<String>,
}

impl RawLine {
    fn into_result(self) -> std::io::Result<InputLine> {
        self.result.map(|text| InputLine { seq: self.seq, text })
    }

    fn discard(self) {
        if let Ok(mut text) = self.result {
            scrub_secret(&mut text);
        }
    }
}

#[derive(Default)]
struct PendingLine {
    bytes: Vec<u8>,
    started_in_prompt: bool,
    tainted: bool,
}

impl PendingLine {
    fn scrub(&mut self) {
        scrub_bytes(&mut self.bytes);
        self.started_in_prompt = false;
        self.tainted = false;
    }

    /// 只清零已暂存的字节，保留当前污点逻辑行尚未闭合的状态。
    fn scrub_keeping_taint(&mut self) {
        scrub_bytes(&mut self.bytes);
        self.started_in_prompt = false;
    }
}

#[derive(Default)]
struct PromptAssembly {
    active_prompts: u64,
    line: PendingLine,
    last_prompt_opened_at: Option<Instant>,
    last_prompt_closed_at: Option<Instant>,
}

impl PromptAssembly {
    /// 读取线程拿到锁后按 read() 返回时刻判定字节归属：提示期间或租约已关闭的迟到读取绝不得成为新 REPL 命令。
    fn ingest_read(&mut self, bytes: &[u8], read_returned_at: Instant, next_seq: &AtomicU64) -> Vec<RawLine> {
        let mut outputs = Vec::new();
        if bytes.is_empty() {
            return outputs;
        }
        let read_before_close = self
            .last_prompt_closed_at
            .is_some_and(|closed| read_returned_at <= closed);
        let prompt_active = self.active_prompts > 0;
        let read_before_open = prompt_active
            && self
                .last_prompt_opened_at
                .is_some_and(|opened| read_returned_at < opened);
        if read_before_close || read_before_open {
            // 整块都属于迟到的提示期读取：清零暂存字节，但不把未遇到 '\n' 的逻辑行误判为已结束。
            self.line.scrub_keeping_taint();
            self.line.tainted = !bytes.ends_with(b"\n");
            return outputs;
        }
        if self.line.tainted {
            // 污点逻辑行的缓冲字节已清零，后续残余字节不再入缓冲，只等待终止 '\n'。
            self.line.scrub_keeping_taint();
        }
        for &byte in bytes {
            if self.line.tainted {
                if byte == b'\n' {
                    self.line.scrub();
                }
                continue;
            }
            if self.line.bytes.is_empty() {
                self.line.started_in_prompt = prompt_active;
            }
            self.line.bytes.push(byte);
            if byte == b'\n' {
                if let Some(raw) = self.finish_line(next_seq) {
                    outputs.push(raw);
                }
            }
        }
        outputs
    }

    fn finish_line(&mut self, next_seq: &AtomicU64) -> Option<RawLine> {
        let discard = self.line.tainted || (self.line.started_in_prompt && self.active_prompts == 0);
        if discard {
            self.line.scrub();
            return None;
        }
        let bytes = std::mem::take(&mut self.line.bytes);
        self.line.started_in_prompt = false;
        self.line.tainted = false;
        match String::from_utf8(bytes) {
            Ok(text) => {
                let seq = next_seq.fetch_add(1, Ordering::SeqCst);
                Some(RawLine { seq, result: Ok(text) })
            }
            Err(error) => {
                let mut bytes = error.into_bytes();
                scrub_bytes(&mut bytes);
                let seq = next_seq.fetch_add(1, Ordering::SeqCst);
                Some(RawLine {
                    seq,
                    result: Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "stream did not contain valid UTF-8",
                    )),
                })
            }
        }
    }
}

fn scrub_bytes(bytes: &mut Vec<u8>) {
    if !bytes.is_empty() {
        bytes.fill(0);
    }
    bytes.clear();
}

struct SharedInputInner {
    reader: Mutex<Option<Box<dyn Read + Send>>>,
    lines: OnceLock<Receiver<RawLine>>,
    next_seq: Arc<AtomicU64>,
    staged: Mutex<VecDeque<RawLine>>,
    retired: Mutex<Vec<(u64, u64)>>,
    assembly: Arc<Mutex<PromptAssembly>>,
    prompts_started: AtomicU64,
}

impl SharedInputInner {
    fn lock_assembly(&self) -> MutexGuard<'_, PromptAssembly> {
        self.assembly.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

/// 终端输入的唯一读取者；REPL 与交互配对共享同一行通道，非交互路径按需启动。
#[derive(Clone)]
pub struct SharedInput {
    inner: Arc<SharedInputInner>,
}

impl SharedInput {
    pub fn from_reader<R: Read + Send + 'static>(reader: R) -> Self {
        Self {
            inner: Arc::new(SharedInputInner {
                reader: Mutex::new(Some(Box::new(reader))),
                lines: OnceLock::new(),
                next_seq: Arc::new(AtomicU64::new(1)),
                staged: Mutex::new(VecDeque::new()),
                retired: Mutex::new(Vec::new()),
                assembly: Arc::new(Mutex::new(PromptAssembly::default())),
                prompts_started: AtomicU64::new(0),
            }),
        }
    }

    pub fn stdin() -> Self {
        static STDIN: OnceLock<SharedInput> = OnceLock::new();
        STDIN.get_or_init(|| Self::from_reader(std::io::stdin())).clone()
    }

    fn lines(&self) -> &Receiver<RawLine> {
        self.inner.lines.get_or_init(|| {
            let (tx, rx) = unbounded();
            let reader = self.inner.reader.lock().ok().and_then(|mut slot| slot.take());
            if let Some(reader) = reader {
                let next_seq = self.inner.next_seq.clone();
                let assembly = self.inner.assembly.clone();
                let _ = std::thread::Builder::new().name("bt-input".into()).spawn(move || {
                    let mut reader = reader;
                    let mut chunk = [0u8; 64];
                    loop {
                        let read_result = reader.read(&mut chunk);
                        let read_returned_at = Instant::now();
                        match read_result {
                            Ok(0) => {
                                let finished = {
                                    let mut state = assembly.lock().unwrap_or_else(|poison| poison.into_inner());
                                    if state.line.tainted || state.line.started_in_prompt || state.active_prompts > 0 {
                                        state.line.scrub();
                                        None
                                    } else if state.line.bytes.is_empty() {
                                        None
                                    } else {
                                        state.finish_line(&next_seq)
                                    }
                                };
                                if let Some(raw) = finished {
                                    let _ = tx.send(raw);
                                }
                                break;
                            }
                            Ok(count) => {
                                let outputs = {
                                    let mut state = assembly.lock().unwrap_or_else(|poison| poison.into_inner());
                                    state.ingest_read(&chunk[..count], read_returned_at, &next_seq)
                                };
                                chunk[..count].fill(0);
                                for raw in outputs {
                                    if tx.send(raw).is_err() {
                                        return;
                                    }
                                }
                            }
                            Err(error) => {
                                {
                                    let mut state = assembly.lock().unwrap_or_else(|poison| poison.into_inner());
                                    state.line.scrub();
                                }
                                let seq = next_seq.fetch_add(1, Ordering::SeqCst);
                                let _ = tx.send(RawLine {
                                    seq,
                                    result: Err(error),
                                });
                                break;
                            }
                        }
                    }
                });
            }
            rx
        })
    }

    pub fn is_started(&self) -> bool {
        self.inner.lines.get().is_some()
    }

    /// 在打印配对提示之前捕获输入归属边界：此前从输入流读出的行属于 REPL。
    pub fn begin_prompt(&self) -> PromptInputLease {
        self.inner.prompts_started.fetch_add(1, Ordering::SeqCst);
        let floor = {
            let mut assembly = self.inner.lock_assembly();
            assembly.active_prompts = assembly.active_prompts.saturating_add(1);
            assembly.last_prompt_opened_at = Some(Instant::now());
            if !assembly.line.bytes.is_empty() {
                assembly.line.tainted = true;
            }
            self.inner.next_seq.load(Ordering::SeqCst)
        };
        PromptInputLease {
            input: self.clone(),
            floor,
            echo: None,
        }
    }

    fn is_retired(&self, seq: u64) -> bool {
        self.inner
            .retired
            .lock()
            .map(|ranges| ranges.iter().any(|(start, end)| *start <= seq && seq < *end))
            .unwrap_or(false)
    }

    fn filter_retired(&self, item: RawLine) -> Option<RawLine> {
        if self.is_retired(item.seq) {
            item.discard();
            None
        } else {
            Some(item)
        }
    }

    pub fn next_line(&self) -> Option<std::io::Result<InputLine>> {
        loop {
            let staged = if let Ok(mut staged) = self.inner.staged.lock() {
                staged.pop_front()
            } else {
                None
            };
            let item = match staged {
                Some(item) => item,
                None => self.lines().recv().ok()?,
            };
            if let Some(item) = self.filter_retired(item) {
                return Some(item.into_result());
            }
        }
    }

    pub fn try_next_line(&self) -> LineStatus {
        loop {
            let staged = if let Ok(mut staged) = self.inner.staged.lock() {
                staged.pop_front()
            } else {
                None
            };
            let item = match staged {
                Some(item) => item,
                None => match self.lines().try_recv() {
                    Ok(item) => item,
                    Err(TryRecvError::Empty) => return LineStatus::Empty,
                    Err(TryRecvError::Disconnected) => return LineStatus::Closed,
                },
            };
            if let Some(item) = self.filter_retired(item) {
                return LineStatus::Line(item.into_result());
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn lines_issued(&self) -> u64 {
        self.inner.next_seq.load(Ordering::SeqCst).saturating_sub(1)
    }

    #[cfg(test)]
    pub(crate) fn prompts_started(&self) -> u64 {
        self.inner.prompts_started.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn partial_line_len(&self) -> usize {
        self.inner.lock_assembly().line.bytes.len()
    }
}

/// 配对提示对共享输入流的租约：只消费 floor 之后读到的行，预输入命令原位保留给 REPL。
pub struct PromptInputLease {
    input: SharedInput,
    floor: u64,
    echo: Option<EchoGuard>,
}

impl Drop for PromptInputLease {
    fn drop(&mut self) {
        let end = {
            let mut assembly = self.input.inner.lock_assembly();
            assembly.active_prompts = assembly.active_prompts.saturating_sub(1);
            assembly.last_prompt_closed_at = Some(Instant::now());
            if !assembly.line.bytes.is_empty() {
                assembly.line.tainted = true;
            }
            self.input.inner.next_seq.load(Ordering::SeqCst)
        };
        if self.floor < end {
            if let Ok(mut retired) = self.input.inner.retired.lock() {
                retired.push((self.floor, end));
                retired.sort_by_key(|range| range.0);
                let mut merged: Vec<(u64, u64)> = Vec::new();
                for (start, stop) in retired.drain(..) {
                    if let Some(last) = merged.last_mut() {
                        if start <= last.1 {
                            last.1 = last.1.max(stop);
                            continue;
                        }
                    }
                    merged.push((start, stop));
                }
                *retired = merged;
            }
        }
        let started = self.input.is_started();
        if let Ok(mut staged) = self.input.inner.staged.lock() {
            if started {
                while let Ok(item) = self.input.lines().try_recv() {
                    staged.push_back(item);
                }
            }
            let mut kept = VecDeque::new();
            while let Some(item) = staged.pop_front() {
                if self.input.is_retired(item.seq) {
                    item.discard();
                } else {
                    kept.push_back(item);
                }
            }
            *staged = kept;
        }
    }
}

impl PromptInputLease {
    pub fn try_next_line(&self) -> LineStatus {
        let mut staged = match self.input.inner.staged.lock() {
            Ok(staged) => staged,
            Err(_) => return LineStatus::Closed,
        };
        loop {
            if let Some(index) = staged.iter().position(|line| line.seq >= self.floor) {
                let Some(item) = staged.remove(index) else {
                    return LineStatus::Empty;
                };
                return match item.into_result() {
                    Ok(line) => {
                        self.note_line_consumed();
                        LineStatus::Line(Ok(line))
                    }
                    Err(error) => LineStatus::Line(Err(error)),
                };
            }
            match self.input.lines().try_recv() {
                Ok(item) => staged.push_back(item),
                Err(TryRecvError::Empty) => return LineStatus::Empty,
                Err(TryRecvError::Disconnected) => return LineStatus::Closed,
            }
        }
    }

    fn note_line_consumed(&self) {
        if let Some(echo) = self.echo.as_ref() {
            echo.mark_completed();
        }
    }

    /// 交互式 PIN 输入期间关闭终端回显；租约析构时自动恢复。
    pub fn suppress_echo(&mut self) {
        if self.echo.is_none() {
            self.echo = Some(EchoGuard::suppress());
        }
    }
}

/// 终端回显抑制句柄；Drop 时恢复进入前的终端配置并清空取消后的未读输入。
pub struct EchoGuard {
    #[cfg(target_os = "linux")]
    fd: c_int,
    #[cfg(target_os = "linux")]
    saved: Option<Termios>,
    #[cfg(target_os = "linux")]
    completed: Cell<bool>,
    #[cfg(windows)]
    saved_mode: Option<u32>,
    #[cfg(windows)]
    completed: Cell<bool>,
}

impl EchoGuard {
    pub fn suppress() -> Self {
        #[cfg(target_os = "linux")]
        {
            use std::io::IsTerminal;

            if !std::io::stdin().is_terminal() {
                return Self {
                    fd: STDIN_FILENO,
                    saved: None,
                    completed: Cell::new(false),
                };
            }
            Self::suppress_fd(STDIN_FILENO)
        }
        #[cfg(windows)]
        {
            use std::io::IsTerminal;

            if !std::io::stdin().is_terminal() {
                return Self {
                    saved_mode: None,
                    completed: Cell::new(false),
                };
            }
            Self::suppress_console()
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            Self {}
        }
    }

    #[cfg(target_os = "linux")]
    fn suppress_fd(fd: c_int) -> Self {
        let mut original = unsafe { std::mem::zeroed::<Termios>() };
        // 安全性：fd 为有效终端描述符，original 指向本栈可写 termios。
        if unsafe { tcgetattr(fd, &mut original) } != 0 {
            return Self {
                fd,
                saved: None,
                completed: Cell::new(false),
            };
        }
        let mut muted = original;
        muted.c_lflag &= !ECHO;
        // 安全性：termios 结构在本调用期间保持有效。
        if unsafe { tcsetattr(fd, TCSANOW, &muted) } != 0 {
            return Self {
                fd,
                saved: None,
                completed: Cell::new(false),
            };
        }
        Self {
            fd,
            saved: Some(original),
            completed: Cell::new(false),
        }
    }

    #[cfg(windows)]
    fn suppress_console() -> Self {
        let Some(handle) = stdin_console_handle() else {
            return Self {
                saved_mode: None,
                completed: Cell::new(false),
            };
        };
        let mut mode = 0u32;
        // 安全性：handle 为有效控制台句柄，mode 指向本栈可写 u32。
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return Self {
                saved_mode: None,
                completed: Cell::new(false),
            };
        }
        let muted = mode & !ENABLE_ECHO_INPUT;
        // 安全性：handle 为有效控制台句柄，muted 为有效模式位。
        if unsafe { SetConsoleMode(handle, muted) } == 0 {
            return Self {
                saved_mode: None,
                completed: Cell::new(false),
            };
        }
        Self {
            saved_mode: Some(mode),
            completed: Cell::new(false),
        }
    }

    fn mark_completed(&self) {
        #[cfg(target_os = "linux")]
        self.completed.set(true);
        #[cfg(windows)]
        self.completed.set(true);
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(saved) = self.saved.take() {
            if !self.completed.get() {
                // 安全性：fd 是构造时成功获取 termios 的终端；先清空内核未送达的用户态半行输入，再恢复回显。
                let _ = unsafe { tcflush(self.fd, TCIFLUSH) };
            }
            // 安全性：恢复进入提示前保存的 termios。
            let _ = unsafe { tcsetattr(self.fd, TCSANOW, &saved) };
        }
        #[cfg(windows)]
        if let Some(saved) = self.saved_mode.take() {
            if let Some(handle) = stdin_console_handle() {
                if !self.completed.get() {
                    // 安全性：handle 为有效控制台句柄；取消/超时/异常退出时清空未读控制台输入缓冲。
                    let _ = unsafe { FlushConsoleInputBuffer(handle) };
                }
                // 安全性：恢复进入提示前保存的控制台模式。
                let _ = unsafe { SetConsoleMode(handle, saved) };
            }
        }
    }
}

#[cfg(target_os = "linux")]
use std::os::raw::c_int;

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy)]
struct Termios {
    c_iflag: u32,
    c_oflag: u32,
    c_cflag: u32,
    c_lflag: u32,
    c_line: u8,
    c_cc: [u8; 32],
    c_ispeed: u32,
    c_ospeed: u32,
}

#[cfg(target_os = "linux")]
const STDIN_FILENO: c_int = 0;
#[cfg(target_os = "linux")]
const TCSANOW: c_int = 0;
#[cfg(target_os = "linux")]
const ECHO: u32 = 0o10;
#[cfg(target_os = "linux")]
const TCIFLUSH: c_int = 0;

#[cfg(target_os = "linux")]
extern "C" {
    fn tcgetattr(fd: c_int, termios_p: *mut Termios) -> c_int;
    fn tcsetattr(fd: c_int, optional_actions: c_int, termios_p: *const Termios) -> c_int;
    fn tcflush(fd: c_int, queue_selector: c_int) -> c_int;
}

#[cfg(windows)]
const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
#[cfg(windows)]
const ENABLE_ECHO_INPUT: u32 = 0x0004;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(n_std_handle: u32) -> *mut std::ffi::c_void;
    fn GetConsoleMode(console_handle: *mut std::ffi::c_void, mode: *mut u32) -> i32;
    fn SetConsoleMode(console_handle: *mut std::ffi::c_void, mode: u32) -> i32;
    fn FlushConsoleInputBuffer(console_handle: *mut std::ffi::c_void) -> i32;
}

#[cfg(windows)]
fn stdin_console_handle() -> Option<*mut std::ffi::c_void> {
    // 安全性：GetStdHandle 无指针参数，返回当前进程标准输入句柄。
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle as isize == -1 {
        None
    } else {
        Some(handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct ChannelReader {
        rx: crossbeam_channel::Receiver<String>,
        pending: Vec<u8>,
    }

    impl Read for ChannelReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.pending.is_empty() {
                match self.rx.recv() {
                    Ok(line) => self.pending = line.into_bytes(),
                    Err(_) => return Ok(0),
                }
            }
            let count = buffer.len().min(self.pending.len());
            buffer[..count].copy_from_slice(&self.pending[..count]);
            self.pending.drain(..count);
            Ok(count)
        }
    }

    fn scripted() -> (crossbeam_channel::Sender<String>, SharedInput) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let input = SharedInput::from_reader(ChannelReader {
            rx,
            pending: Vec::new(),
        });
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
        (tx, input)
    }

    fn wait_issued(input: &SharedInput, count: u64) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while input.lines_issued() < count {
            assert!(Instant::now() < deadline, "输入线程未读取预期行数");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_partial(input: &SharedInput, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while input.partial_line_len() != count {
            assert!(Instant::now() < deadline, "输入线程未读取半行字节");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn line_sequence_is_monotonic_and_shared_input_consumes_in_order() {
        let (tx, input) = scripted();
        tx.send("first\n".into()).unwrap();
        tx.send("second\n".into()).unwrap();
        wait_issued(&input, 2);
        let first = input.next_line().unwrap().unwrap();
        assert_eq!((first.seq, first.text.trim()), (1, "first"));
        let second = input.next_line().unwrap().unwrap();
        assert_eq!((second.seq, second.text.trim()), (2, "second"));
    }

    #[test]
    fn prompt_lease_preserves_preprompt_lines_and_consumes_only_new_lines() {
        let (tx, input) = scripted();
        tx.send("devices list --sort name\n".into()).unwrap();
        wait_issued(&input, 1);
        let lease = input.begin_prompt();
        tx.send("1234\n".into()).unwrap();
        wait_issued(&input, 2);
        match lease.try_next_line() {
            LineStatus::Line(Ok(line)) => {
                assert_eq!(line.seq, 2);
                assert_eq!(line.text.trim(), "1234");
            }
            _ => panic!("提示租约应消费 floor 之后的新行"),
        }
        assert_eq!(
            input.next_line().unwrap().unwrap().text.trim(),
            "devices list --sort name",
            "floor 之前的预输入行必须保留给 REPL"
        );
    }

    #[test]
    fn prompt_lease_never_consumes_preprompt_line_even_when_it_is_only_input() {
        let (tx, input) = scripted();
        tx.send("devices list\n".into()).unwrap();
        wait_issued(&input, 1);
        let lease = input.begin_prompt();
        assert!(matches!(lease.try_next_line(), LineStatus::Empty));
        drop(lease);
        assert_eq!(input.next_line().unwrap().unwrap().text.trim(), "devices list");
    }

    #[test]
    fn consumed_prompt_line_is_permanently_dropped_and_scrubbed() {
        let (tx, input) = scripted();
        let lease = input.begin_prompt();
        tx.send("135790\n".into()).unwrap();
        wait_issued(&input, 1);
        let line = match lease.try_next_line() {
            LineStatus::Line(Ok(line)) => line,
            _ => panic!("提示租约应读到新行"),
        };
        assert_eq!(line.text.trim(), "135790");
        drop(line);
        drop(lease);
        tx.send("next\n".into()).unwrap();
        wait_issued(&input, 2);
        assert_eq!(input.next_line().unwrap().unwrap().text.trim(), "next");

        let mut secret = String::from("246813");
        scrub_secret(&mut secret);
        assert!(secret.is_empty());
    }

    #[test]
    fn prompt_lease_drops_consumed_lines_when_closed_and_keeps_preprompt_line() {
        let (tx, input) = scripted();
        tx.send("early\n".into()).unwrap();
        wait_issued(&input, 1);
        let lease = input.begin_prompt();
        tx.send("9999\n".into()).unwrap();
        wait_issued(&input, 2);
        let consumed = match lease.try_next_line() {
            LineStatus::Line(Ok(line)) => line,
            _ => panic!("应读到提示行"),
        };
        assert_eq!(consumed.text.trim(), "9999");
        drop(consumed);
        drop(lease);
        assert_eq!(input.next_line().unwrap().unwrap().text.trim(), "early");
    }
    #[test]
    fn half_line_started_during_prompt_is_discarded_after_lease_close() {
        let (tx, input) = scripted();
        tx.send("status\n".into()).unwrap();
        wait_issued(&input, 1);
        let lease = input.begin_prompt();
        tx.send("123".into()).unwrap();
        wait_partial(&input, 3);
        drop(lease);
        tx.send("456\n".into()).unwrap();
        tx.send("help\n".into()).unwrap();
        wait_issued(&input, 2);
        assert_eq!(input.lines_issued(), 2, "废弃半行不得分配有效 seq");
        let status = input.next_line().unwrap().unwrap();
        assert_eq!((status.seq, status.text.trim()), (1, "status"));
        let help = input.next_line().unwrap().unwrap();
        assert_eq!((help.seq, help.text.trim()), (2, "help"));
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
    }

    #[test]
    fn prompt_close_without_partial_input_keeps_fresh_help_command() {
        let (tx, input) = scripted();
        let lease = input.begin_prompt();
        drop(lease);
        tx.send("help\n".into()).unwrap();
        wait_issued(&input, 1);
        let line = input.next_line().unwrap().unwrap();
        assert_eq!((line.seq, line.text.trim()), (1, "help"));
    }

    #[test]
    fn partial_line_started_before_prompt_is_tainted() {
        let (tx, input) = scripted();
        tx.send("sta".into()).unwrap();
        wait_partial(&input, 3);
        let lease = input.begin_prompt();
        tx.send("tus\n".into()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while input.partial_line_len() != 0 {
            assert!(Instant::now() < deadline, "跨提示半行未被丢弃");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(input.lines_issued(), 0, "跨越提示边界的半行不得分配 seq");
        drop(lease);
        tx.send("help\n".into()).unwrap();
        wait_issued(&input, 1);
        let help = input.next_line().unwrap().unwrap();
        assert_eq!((help.seq, help.text.trim()), (1, "help"));
    }

    #[test]
    fn late_cross_chunk_unterminated_block_keeps_taint_and_tail_never_reaches_repl() {
        let (tx, input) = scripted();
        let lease = input.begin_prompt();
        let read_returned_at = Instant::now();
        drop(lease);
        let first_chunk = [b'a'; 64];
        {
            let mut state = input.inner.lock_assembly();
            let outputs = state.ingest_read(&first_chunk, read_returned_at, &input.inner.next_seq);
            assert!(outputs.is_empty(), "迟到块不得分配 REPL 序号");
            assert!(state.line.bytes.is_empty(), "迟到块暂存字节必须清零");
            assert!(state.line.tainted, "迟到无换行块必须保持污点");
        }
        tx.send("status\n".into()).unwrap();
        tx.send("help\n".into()).unwrap();
        wait_issued(&input, 1);
        assert_eq!(input.lines_issued(), 1, "跨块尾段 status 不得进入 REPL");
        let help = input.next_line().unwrap().unwrap();
        assert_eq!((help.seq, help.text.trim()), (1, "help"));
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
    }

    #[test]
    fn late_cross_chunk_tail_is_not_confirmation_for_new_prompt() {
        let (tx, input) = scripted();
        let lease1 = input.begin_prompt();
        let read_returned_at = Instant::now();
        drop(lease1);
        let first_chunk = [b'x'; 64];
        {
            let mut state = input.inner.lock_assembly();
            let outputs = state.ingest_read(&first_chunk, read_returned_at, &input.inner.next_seq);
            assert!(outputs.is_empty());
            assert!(state.line.tainted, "迟到无换行块必须保持污点");
        }
        let lease2 = input.begin_prompt();
        tx.send("y\n".into()).unwrap();
        tx.send("n\n".into()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let line = loop {
            match lease2.try_next_line() {
                LineStatus::Empty => {
                    assert!(Instant::now() < deadline, "新提示未收到真实确认");
                    std::thread::sleep(Duration::from_millis(2));
                }
                LineStatus::Line(Ok(line)) => break line,
                LineStatus::Line(Err(error)) => panic!("读取确认失败：{error}"),
                LineStatus::Closed => panic!("确认通道意外关闭"),
            }
        };
        assert_eq!(line.text.trim(), "n", "污点尾段 y 绝不得作为新提示的确认");
        assert_eq!(input.lines_issued(), 1);
        drop(lease2);
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
    }

    #[test]
    fn long_preprompt_command_over_64_bytes_is_preserved_without_blocking() {
        let (tx, input) = scripted();
        let command = format!("status {}", "a".repeat(80));
        tx.send(format!("{command}\n")).unwrap();
        wait_issued(&input, 1);
        let lease = input.begin_prompt();
        assert!(matches!(lease.try_next_line(), LineStatus::Empty));
        drop(lease);
        let line = input.next_line().unwrap().unwrap();
        assert_eq!((line.seq, line.text.trim()), (1, command.as_str()));
        assert!(matches!(input.try_next_line(), LineStatus::Empty));
    }

    #[test]
    fn late_chunk_ending_with_newline_clears_taint_for_followup_command() {
        let (tx, input) = scripted();
        let lease = input.begin_prompt();
        let read_returned_at = Instant::now();
        drop(lease);
        {
            let mut state = input.inner.lock_assembly();
            let outputs = state.ingest_read(b"late-partial\n", read_returned_at, &input.inner.next_seq);
            assert!(outputs.is_empty());
            assert!(state.line.bytes.is_empty());
            assert!(!state.line.tainted, "迟到块以换行结束必须闭合污点逻辑行");
        }
        tx.send("help\n".into()).unwrap();
        wait_issued(&input, 1);
        let help = input.next_line().unwrap().unwrap();
        assert_eq!((help.seq, help.text.trim()), (1, "help"));
    }

    #[test]
    fn partial_line_scrubbed_when_discarded_at_eof() {
        let (tx, input) = scripted();
        let lease = input.begin_prompt();
        tx.send("123".into()).unwrap();
        wait_partial(&input, 3);
        drop(lease);
        drop(tx);
        assert!(input.next_line().is_none(), "EOF 结束的废弃半行必须静默丢弃");
        assert_eq!(input.lines_issued(), 0);
    }

    #[test]
    fn read_returned_before_prompt_lease_close_is_scrubbed_and_never_reaches_repl() {
        let (tx, input) = scripted();
        let lease = input.begin_prompt();
        let read_returned_at = Instant::now();
        drop(lease);
        let outputs = {
            let mut state = input.inner.lock_assembly();
            let outputs = state.ingest_read(b"1234\n", read_returned_at, &input.inner.next_seq);
            assert!(state.line.bytes.is_empty(), "竞态读入的 PIN 半行必须清零丢弃");
            outputs
        };
        assert!(outputs.is_empty(), "租约关闭前已返回的 PIN 不得分配 REPL 序号");
        assert_eq!(input.lines_issued(), 0, "竞态 PIN 绝不得进入 REPL 管线");
        tx.send("help\n".into()).unwrap();
        wait_issued(&input, 1);
        let line = input.next_line().unwrap().unwrap();
        assert_eq!((line.seq, line.text.trim()), (1, "help"));
    }

    #[test]
    fn prompt_eof_half_line_is_scrubbed_and_never_submitted() {
        let (tx, input) = scripted();
        let lease = input.begin_prompt();
        tx.send("1234".into()).unwrap();
        wait_partial(&input, 4);
        drop(tx);
        let deadline = Instant::now() + Duration::from_secs(1);
        let status = loop {
            match lease.try_next_line() {
                LineStatus::Empty => {
                    assert!(Instant::now() < deadline, "提示内 EOF 半行未结束等待");
                    std::thread::sleep(Duration::from_millis(2));
                }
                status => break status,
            }
        };
        assert!(
            matches!(status, LineStatus::Closed),
            "提示内无换行半行紧跟 EOF 必须返回 EOF/取消而非提交"
        );
        assert_eq!(input.lines_issued(), 0, "EOF 半行绝不得分配序号");
        assert_eq!(input.partial_line_len(), 0, "EOF 半行缓冲必须清零");
        assert!(input.next_line().is_none(), "EOF 半行绝不得回流 REPL");
    }
    #[cfg(target_os = "linux")]
    mod pty_tests {
        use super::*;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::raw::{c_char, c_int, c_void};

        const O_RDWR: c_int = 2;
        const O_NOCTTY: c_int = 0o400;

        extern "C" {
            fn posix_openpt(flags: c_int) -> c_int;
            fn grantpt(fd: c_int) -> c_int;
            fn unlockpt(fd: c_int) -> c_int;
            fn ptsname_r(fd: c_int, buffer: *mut c_char, length: usize) -> c_int;
            fn open(path: *const c_char, flags: c_int, ...) -> c_int;
            fn read(fd: c_int, buffer: *mut c_void, count: usize) -> isize;
            fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize;
        }

        fn open_pty_pair() -> Option<(OwnedFd, OwnedFd)> {
            let master = unsafe { posix_openpt(O_RDWR | O_NOCTTY) };
            if master < 0 {
                return None;
            }
            let master = unsafe { OwnedFd::from_raw_fd(master) };
            if unsafe { grantpt(master.as_raw_fd()) } != 0 || unsafe { unlockpt(master.as_raw_fd()) } != 0 {
                return None;
            }
            let mut name = [0 as c_char; 128];
            if unsafe { ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) } != 0 {
                return None;
            }
            let slave = unsafe { open(name.as_ptr(), O_RDWR | O_NOCTTY) };
            if slave < 0 {
                return None;
            }
            Some((master, unsafe { OwnedFd::from_raw_fd(slave) }))
        }

        fn read_termios(fd: c_int) -> Termios {
            let mut termios = unsafe { std::mem::zeroed::<Termios>() };
            assert_eq!(unsafe { tcgetattr(fd, &mut termios) }, 0);
            termios
        }

        fn write_all(fd: c_int, bytes: &[u8]) {
            let written = unsafe { write(fd, bytes.as_ptr() as *const c_void, bytes.len()) };
            assert_eq!(written, bytes.len() as isize);
        }

        #[test]
        fn echo_guard_flushes_cancelled_half_line_and_restores_echo() {
            let Some((master, slave)) = open_pty_pair() else {
                eprintln!("跳过：当前环境不支持伪终端");
                return;
            };
            let original = read_termios(slave.as_raw_fd());
            assert_ne!(original.c_lflag & ECHO, 0, "伪终端默认应开启回显");
            let guard = EchoGuard::suppress_fd(slave.as_raw_fd());
            let muted = read_termios(slave.as_raw_fd());
            assert_eq!(muted.c_lflag & ECHO, 0, "提示期间必须关闭回显");
            write_all(master.as_raw_fd(), b"123");
            std::thread::sleep(Duration::from_millis(20));
            drop(guard);
            let restored = read_termios(slave.as_raw_fd());
            assert_ne!(restored.c_lflag & ECHO, 0, "取消后必须恢复回显");
            write_all(master.as_raw_fd(), b"help\n");
            let mut buffer = [0u8; 64];
            let count = unsafe { read(slave.as_raw_fd(), buffer.as_mut_ptr() as *mut c_void, buffer.len()) };
            assert!(count > 0, "恢复后应能读取新命令");
            let text = std::str::from_utf8(&buffer[..count as usize]).unwrap();
            assert_eq!(text, "help\n", "取消的提示必须先清空内核半行输入缓冲");
        }

        #[test]
        fn echo_guard_restores_echo_when_prompt_panics() {
            let Some((_master, slave)) = open_pty_pair() else {
                eprintln!("跳过：当前环境不支持伪终端");
                return;
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = EchoGuard::suppress_fd(slave.as_raw_fd());
                assert_eq!(read_termios(slave.as_raw_fd()).c_lflag & ECHO, 0);
                panic!("模拟提示异常早退");
            }));
            assert!(result.is_err());
            assert_ne!(
                read_termios(slave.as_raw_fd()).c_lflag & ECHO,
                0,
                "panic 路径必须恢复终端回显"
            );
        }
    }
}
