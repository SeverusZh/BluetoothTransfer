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

/// 剪贴板当前内容快照；无序号平台在写入锁内重读后与基线比对。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Snapshot {
    Empty,
    Text(String),
    Files(Vec<PathBuf>),
    Other,
}

impl Snapshot {
    pub fn from_content(content: Option<&Content>) -> Self {
        match content {
            None => Self::Empty,
            Some(Content::Text(text)) => Self::Text(text.clone()),
            Some(Content::Files(paths)) => Self::Files(paths.clone()),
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

    /// 与 write_checked 相同，但在取得写入锁后提供当前剪贴板快照；无序号平台用它做最后本机变更核对。
    fn write_checked_with_snapshot(
        &self,
        content: Content,
        snapshot_needed: bool,
        check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        let snapshot = if snapshot_needed {
            Snapshot::from_content(self.read()?.as_ref())
        } else {
            Snapshot::Empty
        };
        self.write_checked(content, &|| check(&snapshot))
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
