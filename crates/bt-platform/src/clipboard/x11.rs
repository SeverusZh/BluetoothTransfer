use std::cell::RefCell;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, SelectionNotifyEvent, WindowClass,
    SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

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

/// 查询 CLIPBOARD 选区当前公布的 TARGETS 列表；无所有者返回空列表。
pub fn clipboard_targets() -> Result<Vec<String>, ()> {
    let (connection, screen) = x11rb::connect(None).map_err(|_| ())?;
    let root = connection.setup().roots.get(screen).ok_or(())?.root;
    let clipboard = intern(&connection, b"CLIPBOARD")?;
    let owner = connection
        .get_selection_owner(clipboard)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?
        .owner;
    if owner == x11rb::NONE {
        return Ok(Vec::new());
    }
    let targets = intern(&connection, b"TARGETS")?;
    let property = intern(&connection, b"BT_CLIPBOARD_TARGETS")?;
    let window = connection.generate_id().map_err(|_| ())?;
    connection
        .create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .map_err(|_| ())?
        .check()
        .map_err(|_| ())?;
    let result = query_targets(&connection, window, clipboard, targets, property);
    let _ = connection.destroy_window(window);
    let _ = connection.flush();
    result
}

fn intern(connection: &RustConnection, name: &[u8]) -> Result<u32, ()> {
    Ok(connection
        .intern_atom(false, name)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?
        .atom)
}

fn query_targets(
    connection: &RustConnection,
    window: u32,
    clipboard: u32,
    targets: u32,
    property: u32,
) -> Result<Vec<String>, ()> {
    connection
        .convert_selection(window, clipboard, targets, property, x11rb::CURRENT_TIME)
        .map_err(|_| ())?
        .check()
        .map_err(|_| ())?;
    connection.flush().map_err(|_| ())?;
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut notified = None;
    loop {
        while let Some(event) = connection.poll_for_event().map_err(|_| ())? {
            if let Event::SelectionNotify(event) = event {
                if event.requestor == window && event.selection == clipboard && event.target == targets {
                    notified = Some(event.property);
                    break;
                }
            }
        }
        if notified.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let notified = notified.ok_or(())?;
    if notified == x11rb::NONE {
        return Err(());
    }
    let reply = connection
        .get_property(false, window, notified, AtomEnum::ATOM, 0, 4096)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?;
    let Some(atoms) = reply.value32() else {
        return Err(());
    };
    let mut names = Vec::new();
    for atom in atoms {
        let name = connection
            .get_atom_name(atom)
            .map_err(|_| ())?
            .reply()
            .map_err(|_| ())?
            .name;
        names.push(String::from_utf8(name).map_err(|_| ())?);
    }
    Ok(names)
}

/// 在独立 X11 连接上设置文件列表选区并服务 TARGETS、text/uri-list 与 gnome-copied-files 请求。
pub fn set_file_list(uri_list: Vec<u8>, gnome: Vec<u8>) -> Result<(), ()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("bt-x11-file-clipboard".into())
        .spawn(move || {
            if run_file_list_owner(&uri_list, &gnome, &ready_tx).is_err() {
                let _ = ready_tx.try_send(Err(()));
            }
        })
        .map_err(|_| ())?;
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(result) => result,
        Err(_) => Err(()),
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_file_list(
    connection: &RustConnection,
    window: u32,
    clipboard: u32,
    targets: u32,
    timestamp: u32,
    uri_list_atom: u32,
    gnome_atom: u32,
    uri_list: &[u8],
    gnome: &[u8],
) -> Result<(), ()> {
    loop {
        let event = connection.wait_for_event().map_err(|_| ())?;
        match event {
            Event::SelectionRequest(request) if request.selection == clipboard => {
                let property = if request.property == x11rb::NONE {
                    request.target
                } else {
                    request.property
                };
                let changed = if request.target == targets {
                    connection
                        .change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::ATOM,
                            &[targets, timestamp, uri_list_atom, gnome_atom],
                        )
                        .is_ok_and(|cookie| cookie.check().is_ok())
                } else if request.target == timestamp {
                    connection
                        .change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::INTEGER,
                            &[request.time],
                        )
                        .is_ok_and(|cookie| cookie.check().is_ok())
                } else if request.target == uri_list_atom {
                    connection
                        .change_property8(PropMode::REPLACE, request.requestor, property, uri_list_atom, uri_list)
                        .is_ok_and(|cookie| cookie.check().is_ok())
                } else if request.target == gnome_atom {
                    connection
                        .change_property8(PropMode::REPLACE, request.requestor, property, gnome_atom, gnome)
                        .is_ok_and(|cookie| cookie.check().is_ok())
                } else {
                    false
                };
                let reply_property = if changed { property } else { x11rb::NONE };
                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property: reply_property,
                };
                let _ = connection.send_event(false, request.requestor, EventMask::NO_EVENT, notify);
                let _ = connection.flush();
            }
            Event::SelectionClear(clear) if clear.owner == window && clear.selection == clipboard => return Ok(()),
            _ => {}
        }
    }
}

fn run_file_list_owner(
    uri_list: &[u8],
    gnome: &[u8],
    ready: &std::sync::mpsc::SyncSender<Result<(), ()>>,
) -> Result<(), ()> {
    let (connection, screen) = x11rb::connect(None).map_err(|_| ())?;
    let root = connection.setup().roots.get(screen).ok_or(())?.root;
    let clipboard = intern(&connection, b"CLIPBOARD")?;
    let targets = intern(&connection, b"TARGETS")?;
    let timestamp = intern(&connection, b"TIMESTAMP")?;
    let uri_list_atom = intern(&connection, b"text/uri-list")?;
    let gnome_atom = intern(&connection, b"x-special/gnome-copied-files")?;
    let window = connection.generate_id().map_err(|_| ())?;
    connection
        .create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new(),
        )
        .map_err(|_| ())?
        .check()
        .map_err(|_| ())?;
    if connection
        .set_selection_owner(window, clipboard, x11rb::CURRENT_TIME)
        .map_err(|_| ())?
        .check()
        .is_err()
    {
        let _ = connection.destroy_window(window);
        let _ = connection.flush();
        return Err(());
    }
    connection.flush().map_err(|_| ())?;
    let owner = connection
        .get_selection_owner(clipboard)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?
        .owner;
    if owner != window {
        let _ = connection.destroy_window(window);
        let _ = connection.flush();
        return Err(());
    }
    let _ = ready.send(Ok(()));
    let result = serve_file_list(
        &connection,
        window,
        clipboard,
        targets,
        timestamp,
        uri_list_atom,
        gnome_atom,
        uri_list,
        gnome,
    );
    let _ = connection.destroy_window(window);
    let _ = connection.flush();
    result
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
