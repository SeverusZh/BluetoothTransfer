use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::sync::{Arc, Mutex, OnceLock};

use crossbeam_channel::{unbounded, Receiver, TryRecvError};

pub enum LineStatus {
    Line(std::io::Result<String>),
    Empty,
    Closed,
}

struct SharedInputInner {
    reader: Mutex<Option<Box<dyn Read + Send>>>,
    lines: OnceLock<Receiver<std::io::Result<String>>>,
    unread: Mutex<VecDeque<std::io::Result<String>>>,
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
                unread: Mutex::new(VecDeque::new()),
            }),
        }
    }

    pub fn stdin() -> Self {
        static STDIN: OnceLock<SharedInput> = OnceLock::new();
        STDIN.get_or_init(|| Self::from_reader(std::io::stdin())).clone()
    }

    fn lines(&self) -> &Receiver<std::io::Result<String>> {
        self.inner.lines.get_or_init(|| {
            let (tx, rx) = unbounded();
            let reader = self.inner.reader.lock().ok().and_then(|mut slot| slot.take());
            if let Some(reader) = reader {
                let _ = std::thread::Builder::new().name("bt-input".into()).spawn(move || {
                    let mut reader = BufReader::new(reader);
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) => {
                                if tx.send(Ok(line)).is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                let _ = tx.send(Err(error));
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

    pub fn push_back(&self, line: std::io::Result<String>) {
        if let Ok(mut unread) = self.inner.unread.lock() {
            unread.push_front(line);
        }
    }

    fn take_unread(&self) -> Option<std::io::Result<String>> {
        self.inner.unread.lock().ok().and_then(|mut unread| unread.pop_front())
    }

    pub fn next_line(&self) -> Option<std::io::Result<String>> {
        if let Some(line) = self.take_unread() {
            return Some(line);
        }
        self.lines().recv().ok()
    }

    pub fn try_next_line(&self) -> LineStatus {
        if let Some(line) = self.take_unread() {
            return LineStatus::Line(line);
        }
        match self.lines().try_recv() {
            Ok(line) => LineStatus::Line(line),
            Err(TryRecvError::Empty) => LineStatus::Empty,
            Err(TryRecvError::Disconnected) => LineStatus::Closed,
        }
    }
}
