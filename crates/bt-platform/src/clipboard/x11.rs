use std::cell::RefCell;

use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

struct Observer {
    connection: RustConnection,
    clipboard: u32,
    serial: u64,
}

impl Observer {
    fn open() -> Option<Self> {
        let (connection, screen) = x11rb::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        connection.xfixes_query_version(5, 0).ok()?.reply().ok()?;
        let clipboard = connection.intern_atom(false, b"CLIPBOARD").ok()?.reply().ok()?.atom;
        let mask = SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_CLIENT_CLOSE
            | SelectionEventMask::SELECTION_WINDOW_DESTROY;
        connection
            .xfixes_select_selection_input(root, clipboard, mask)
            .ok()?
            .check()
            .ok()?;
        Some(Self {
            connection,
            clipboard,
            serial: 1,
        })
    }

    fn current(&mut self) -> Option<u64> {
        // arboard 的写入只刷新发送缓冲，等待服务器确认选区后才能消费本次变更。
        self.connection.get_selection_owner(self.clipboard).ok()?.reply().ok()?;
        while self.connection.poll_for_event().ok()?.is_some() {
            self.serial = self.serial.wrapping_add(1);
        }
        Some(self.serial)
    }
}

/// 监听 arboard 使用的 CLIPBOARD 选区，观察线程退出时释放 X11 连接。
pub fn revision() -> Option<u64> {
    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = RefCell::new(Observer::open());
    }
    OBSERVER.with(|observer| observer.borrow_mut().as_mut()?.current())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::{Clipboard, ClipboardContent, SystemClipboard};

    #[test]
    #[ignore = "需要专用 Xvfb，测试会修改该虚拟桌面的剪贴板"]
    fn isolated_x11_copy_and_paste() {
        let display = std::env::var("BT_TEST_XVFB").expect("仅在隔离显示器中运行");
        assert_eq!(std::env::var("DISPLAY").as_deref(), Ok(display.as_str()));
        let clipboard = SystemClipboard;
        let mut last = revision().unwrap();
        for _ in 0..12 {
            let text = "重复复制 🖇".to_string();
            clipboard.set(ClipboardContent::Text(text.clone())).unwrap();
            let after_write = revision().unwrap();
            assert_ne!(after_write, last);
            assert!(clipboard.get_paths().unwrap().is_empty());
            assert_eq!(clipboard.get_text().unwrap(), Some(text));
            assert_eq!(revision(), Some(after_write));
            last = after_write;
        }
        let files = vec![std::env::current_exe().unwrap()];
        clipboard.set(ClipboardContent::Paths(files.clone())).unwrap();
        assert_ne!(revision(), Some(last));
        assert_eq!(clipboard.get_paths().unwrap(), files);
    }
}
