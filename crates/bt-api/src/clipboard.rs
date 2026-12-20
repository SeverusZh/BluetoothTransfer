//! 共享会话有独立的事件流，公开事件不携带剪贴板正文或路径。

use std::path::PathBuf;
use std::sync::Arc;

use bt_core::BtError;

/// 平台不支持错误消息的共享前缀；GUI 与适配层据此区分平台终态与普通单次错误。
pub const PLATFORM_UNSUPPORTED_PREFIX: &str = "平台不支持：";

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
///
/// `Other` 表示存在图片、富文本、未识别格式或读取失败，不确定即拒写，
/// 因此它不与任何快照相等（包括另一个 `Other`）。
#[derive(Clone, Debug)]
pub enum Snapshot {
    Empty,
    Text(String),
    Files(Vec<PathBuf>),
    Other,
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::Text(left), Self::Text(right)) => left == right,
            (Self::Files(left), Self::Files(right)) => left == right,
            (Self::Other, _) | (_, Self::Other) => false,
            _ => false,
        }
    }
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

impl Content {
    /// 写回前校验：拒绝内嵌 NUL，避免 Win32 截断后把前缀当作新内容回传。
    pub fn validate_write(&self) -> Result<(), BtError> {
        match self {
            Self::Text(text) if text.contains('\0') => Err(BtError::invalid("文本包含 NUL 字符")),
            Self::Files(paths) if paths.is_empty() => Err(BtError::invalid("待复制文件列表为空")),
            Self::Files(paths) if paths.iter().any(|path| path_contains_nul(path)) => {
                Err(BtError::invalid("文件路径包含 NUL 字符"))
            }
            _ => Ok(()),
        }
    }
}

fn path_contains_nul(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().contains(&0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().any(|unit| unit == 0)
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().contains('\0')
    }
}

/// 写入取消检查：返回 true 表示已撤权或停机，提交阶段不得继续夺权或发布。
pub type WriteCancelCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// 已在写锁外完成慢准备（规范化路径、校验、平台负载预分配）的写入尝试。
pub trait PreparedWrite {
    /// 准备阶段规范化后的内容，用于更新观察基线、echo 与抑制状态。
    fn content(&self) -> Result<Content, BtError>;

    /// 在平台写锁内完成最终本机变更核对、快路径授权和提交；不得再执行慢准备。
    fn commit(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
    ) -> Result<(), BtError>;

    /// 带撤权/停机取消检查的提交；未覆写的平台按原提交语义执行。
    fn commit_cancellable(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
    ) -> Result<(), BtError> {
        let _ = cancel;
        self.commit(snapshot_needed, check)
    }
}

pub struct LegacyPreparedWrite<'a, C: Clipboard> {
    clipboard: &'a C,
    content: Content,
}

impl<C: Clipboard> PreparedWrite for LegacyPreparedWrite<'_, C> {
    fn content(&self) -> Result<Content, BtError> {
        Ok(self.content.clone())
    }

    fn commit(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        self.clipboard
            .write_checked_with_snapshot(self.content.clone(), snapshot_needed, check)
    }
}

/// 为不覆写 `prepare_write` 的测试/内存实现构造旧协议写入包装。
pub fn legacy_prepared<C: Clipboard>(clipboard: &C, content: Content) -> Box<dyn PreparedWrite + '_> {
    Box::new(LegacyPreparedWrite { clipboard, content })
}

pub trait Clipboard: Send + Sync {
    /// 轻量平台能力检查：仅检查环境与平台可用性，不得读取剪贴板内容或建立选区。
    fn capability(&self) -> Result<(), BtError> {
        Ok(())
    }

    /// 在同一观察线程中标识复制操作，允许识别再次复制的相同内容。
    fn revision(&self) -> Option<u64> {
        None
    }

    fn read(&self) -> Result<Option<Content>, BtError>;

    /// 严格读取当前剪贴板快照；存在图片/其他格式或读取失败时返回 `Snapshot::Other`。
    fn snapshot(&self) -> Result<Snapshot, BtError> {
        Ok(Snapshot::from_content(self.read()?.as_ref()))
    }

    fn write(&self, content: Content) -> Result<(), BtError>;

    /// 在写锁外完成慢准备，返回可在平台锁内提交的写入对象。
    fn prepare_write(&self, content: Content) -> Result<Box<dyn PreparedWrite + '_>, BtError>;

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
            self.snapshot()?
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
