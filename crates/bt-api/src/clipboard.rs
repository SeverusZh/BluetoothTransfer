//! 共享会话有独立的事件流，公开事件不携带剪贴板正文或路径。

use std::path::PathBuf;

use bt_core::BtError;

#[derive(Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Files(Vec<PathBuf>),
}

impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Text(s) => f.debug_struct("Text").field("bytes", &s.len()).finish(),
            Self::Files(paths) => f.debug_struct("Files").field("count", &paths.len()).finish(),
        }
    }
}

pub trait Clipboard: Send + Sync {
    /// 在同一观察线程中标识复制操作，允许识别再次复制的相同内容。
    fn revision(&self) -> Option<u64> {
        None
    }

    fn read(&self) -> Result<Option<Content>, BtError>;
    fn write(&self, content: Content) -> Result<(), BtError>;

    /// 适配器应在取得剪贴板访问权后、实际写入前调用检查函数。
    fn write_checked(&self, content: Content, check: &dyn Fn() -> Result<(), BtError>) -> Result<(), BtError> {
        check()?;
        self.write(content)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Files,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareEvent {
    Waiting,
    Connected,
    Progress {
        sending: bool,
        kind: Kind,
        bytes: u64,
        total: u64,
    },
    TooLarge {
        sending: bool,
        kind: Kind,
        size: u64,
        limit: u64,
        remote: bool,
    },
    TooManyFiles {
        count: usize,
        limit: usize,
    },
    Completed {
        sending: bool,
        kind: Kind,
        size: u64,
    },
    Error(String),
    ConnectionIssue(String),
    Disconnected,
}
