use std::io::{BufRead, BufReader, Read};
use std::sync::OnceLock;

use crossbeam_channel::{unbounded, Receiver, TryRecvError};

pub enum LineStatus {
    Line(std::io::Result<String>),
    Empty,
    Closed,
}

/// 终端输入的唯一读取者；REPL 与交互配对共享同一行通道。
#[derive(Clone)]
pub struct SharedInput {
    lines: Receiver<std::io::Result<String>>,
}

impl SharedInput {
    pub fn from_reader<R: Read + Send + 'static>(reader: R) -> Self {
        let (tx, rx) = unbounded();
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
        Self { lines: rx }
    }

    pub fn stdin() -> Self {
        static STDIN: OnceLock<SharedInput> = OnceLock::new();
        STDIN.get_or_init(|| Self::from_reader(std::io::stdin())).clone()
    }

    pub fn next_line(&self) -> Option<std::io::Result<String>> {
        self.lines.recv().ok()
    }

    pub fn try_next_line(&self) -> LineStatus {
        match self.lines.try_recv() {
            Ok(line) => LineStatus::Line(line),
            Err(TryRecvError::Empty) => LineStatus::Empty,
            Err(TryRecvError::Disconnected) => LineStatus::Closed,
        }
    }
}
