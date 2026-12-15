//! 图形助手的共享会话。独立的蓝牙服务和事件通道不接触普通任务与历史库。

mod cache;
mod session;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bt_api::clipboard::{Clipboard, Kind, ShareEvent};
use bt_core::{BtError, ClipboardSettings, DeviceId, ProtectionLevel};
use bt_store::config_file::{load_clipboard, save_clipboard};
use bt_transport::{BluetoothTransport, ServiceOptions, TransportStream, CLIPBOARD_UUID};
use crossbeam_channel::{bounded, Receiver, Sender};

use crate::AppPaths;

const RETRY: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

pub fn load_settings(paths: &AppPaths) -> Result<ClipboardSettings, BtError> {
    load_clipboard(&paths.config_file.with_file_name("clipboard.toml"))
}

pub fn save_settings(paths: &AppPaths, settings: &ClipboardSettings) -> Result<(), BtError> {
    save_clipboard(&paths.config_file.with_file_name("clipboard.toml"), settings)
}

pub struct Sharing {
    pub events: Receiver<ShareEvent>,
    active: Arc<AtomicBool>,
    wake: Sender<()>,
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

pub fn start(paths: &AppPaths, settings: ClipboardSettings, clipboard: Arc<dyn Clipboard>) -> Result<Sharing, BtError> {
    settings.validate()?;
    let peer = settings
        .peer
        .filter(|_| settings.enabled)
        .ok_or_else(|| BtError::invalid("未启用共享剪贴板"))?;
    let (tx, events) = bounded(128);
    let (wake, stop) = bounded(1);
    let active = Arc::new(AtomicBool::new(true));
    let worker = Worker {
        settings,
        peer,
        cache: paths.data_dir.join("clipboard"),
        clipboard,
        events: tx,
        active: active.clone(),
        stop,
    };
    std::thread::Builder::new()
        .name("bt-clipboard".into())
        .spawn(move || worker.run())?;
    Ok(Sharing { events, active, wake })
}

struct Worker {
    settings: ClipboardSettings,
    peer: DeviceId,
    cache: PathBuf,
    clipboard: Arc<dyn Clipboard>,
    events: Sender<ShareEvent>,
    active: Arc<AtomicBool>,
    stop: Receiver<()>,
}

impl Worker {
    fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn emit(&self, event: ShareEvent) {
        if matches!(event, ShareEvent::Progress { .. }) {
            if self.events.len() < 16 {
                let _ = self.events.try_send(event);
            }
        } else {
            let received_files = matches!(
                event,
                ShareEvent::Completed {
                    sending: false,
                    kind: Kind::Files,
                    ..
                }
            );
            let _ = self.events.send(event);
            if received_files {
                cache::prune(&self.cache, &*self.clipboard);
            }
        }
    }

    fn run(&self) {
        self.emit(ShareEvent::Waiting);
        let mut last_error = None;
        while self.active() {
            let result = bt_transport::clipboard_transport().and_then(|transport| self.serve(&*transport));
            if let Err(error) = result {
                if self.active() && last_error.as_ref() != Some(&error) {
                    self.emit(ShareEvent::Error(error.message().to_owned()));
                }
                last_error = Some(error);
            }
            if !self.active() || self.stop.recv_timeout(RETRY).is_ok() {
                break;
            }
        }
    }

    fn serve(&self, transport: &dyn BluetoothTransport) -> Result<(), BtError> {
        let local = transport
            .local_address()
            .filter(|id| id != &self.peer && id.as_bytes() != &[0; 6] && id.as_bytes() != &[255; 6])
            .ok_or_else(|| BtError::permission("请检查本机蓝牙适配器和共享主机地址"))?;
        if !transport.is_paired(&self.peer) {
            return Err(BtError::permission("无法确认共享主机的配对状态，请检查蓝牙配对"));
        }
        if !self.active() {
            return Ok(());
        }
        // 两端独立确定同一个拨号方，一条连接承载双向变化。
        if local < self.peer {
            self.connect(transport)
        } else {
            self.listen(transport)
        }
    }

    fn connect(&self, transport: &dyn BluetoothTransport) -> Result<(), BtError> {
        let options = ServiceOptions {
            protection: ProtectionLevel::Encrypt,
            timeout: Some(CONNECT_TIMEOUT),
        };
        let mut waiting = false;
        while self.active() {
            if !transport.is_paired(&self.peer) {
                return Err(BtError::permission("共享主机未配对"));
            }
            match transport.connect_service_with_options(&self.peer, CLIPBOARD_UUID, options) {
                Ok(stream) => {
                    self.handle(transport, stream, true);
                    waiting = false;
                }
                Err(_) if !waiting => {
                    self.emit(ShareEvent::Waiting);
                    waiting = true;
                }
                Err(_) => {}
            }
            if !self.active() || self.stop.recv_timeout(RETRY).is_ok() {
                break;
            }
        }
        Ok(())
    }

    fn listen(&self, transport: &dyn BluetoothTransport) -> Result<(), BtError> {
        let (tx, rx) = bounded(1);
        let peer = self.peer;
        let active = self.active.clone();
        transport.start(
            CLIPBOARD_UUID,
            Arc::new(move |stream| {
                if active.load(Ordering::Acquire) && stream.peer() == Some(peer) {
                    let _ = tx.try_send(stream);
                }
            }),
        )?;
        while self.active() {
            crossbeam_channel::select! {
                recv(self.stop) -> _ => break,
                recv(rx) -> stream => match stream {
                    Ok(stream) => self.handle(transport, stream, false),
                    Err(_) => break,
                },
                default(RETRY) => {
                    if !transport.is_listening() || !transport.is_paired(&peer) {
                        break;
                    }
                }
            }
        }
        transport.stop()
    }

    fn handle(&self, transport: &dyn BluetoothTransport, mut stream: Box<dyn TransportStream>, initiator: bool) {
        let result = self.session(transport, &mut *stream, initiator);
        let _ = stream.close_stream();
        if self.active() {
            if let Err(err) = result {
                if !matches!(err.kind(), bt_core::BtErrorKind::Io | bt_core::BtErrorKind::Timeout) {
                    self.emit(ShareEvent::Error(err.message().to_owned()));
                }
            }
            self.emit(ShareEvent::Disconnected);
        }
    }
}

#[cfg(test)]
mod tests;
