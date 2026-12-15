use std::cell::Cell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bt_api::clipboard::{Clipboard, Content, ShareEvent};
use bt_core::BtError;
use bt_engine::clipboard::Transfer;
use bt_transport::{BluetoothTransport, TransportStream};

use super::Worker;

const HELLO: &[u8] = b"BTCLIP\x01?";
const ACCEPT: &[u8] = b"BTCLIP\x01!";
const TIMEOUT: Duration = Duration::from_secs(12);
// 新会话的观察基线必须晚于旧会话已提交给系统的写入。
static PUBLICATION: Mutex<()> = Mutex::new(());
#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_millis(400);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(5);

fn expect(stream: &mut dyn TransportStream, expected: &[u8]) -> Result<(), BtError> {
    let mut data = [0; 8];
    stream.read_exact(&mut data)?;
    if data != expected {
        return Err(BtError::protocol("共享剪贴板版本或握手不匹配"));
    }
    Ok(())
}

fn handshake(stream: &mut dyn TransportStream, initiator: bool) -> Result<(), BtError> {
    stream.set_timeouts(Some(TIMEOUT), Some(TIMEOUT))?;
    if initiator {
        stream.write_all(HELLO)?;
        stream.flush()?;
        expect(stream, ACCEPT)
    } else {
        expect(stream, HELLO)?;
        stream.write_all(ACCEPT)?;
        stream.flush()?;
        Ok(())
    }
}

/// 没有系统变更序号时只保留当前快照，断开后立即释放。
struct Watch<'a> {
    clipboard: &'a dyn Clipboard,
    revision: Option<u64>,
    value: Option<Content>,
    echo: Option<(Content, Instant)>,
}

impl<'a> Watch<'a> {
    fn baseline(clipboard: &'a dyn Clipboard) -> Result<Self, BtError> {
        let _guard = PUBLICATION.lock().map_err(|_| BtError::internal("更新剪贴板失败"))?;
        let revision = clipboard.revision();
        let value = if revision.is_none() { clipboard.read()? } else { None };
        Ok(Self {
            clipboard,
            revision,
            value,
            echo: None,
        })
    }

    fn changed(&self) -> Result<bool, BtError> {
        match self.revision {
            Some(revision) => Ok(self.clipboard.revision() != Some(revision)),
            None => Ok(self.clipboard.read()? != self.value),
        }
    }

    fn next(&mut self) -> Result<Option<Content>, BtError> {
        if self
            .echo
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(1))
        {
            self.echo = None;
        }
        let revision = self.clipboard.revision();
        if revision.is_some() && revision == self.revision {
            return Ok(None);
        }
        if revision.is_some() != self.revision.is_some() {
            *self = Self::baseline(self.clipboard)?;
            return Ok(None);
        }
        let content = self.clipboard.read()?;
        if revision != self.clipboard.revision() {
            return Ok(None);
        }
        if revision.is_none() {
            if content == self.value {
                return Ok(None);
            }
            self.value.clone_from(&content);
        }
        self.revision = revision;
        if self
            .echo
            .take()
            .is_some_and(|(written, _)| Some(&written) == content.as_ref())
        {
            return Ok(None);
        }
        Ok(content)
    }

    fn apply(&mut self, item: Content, active: &dyn Fn() -> bool) -> Result<(), BtError> {
        let _guard = PUBLICATION.lock().map_err(|_| BtError::internal("更新剪贴板失败"))?;
        if self.changed()? {
            return Err(BtError::busy("本机有更新的复制，已保留本机剪贴板"));
        }
        self.clipboard.write_checked(item.clone(), &|| {
            if self.revision.is_some() && self.clipboard.revision() != self.revision {
                return Err(BtError::busy("剪贴板已更新"));
            }
            if !active() {
                return Err(BtError::canceled("已停止共享"));
            }
            Ok(())
        })?;
        if self.revision.is_none() {
            self.value = Some(item);
        } else {
            let revision = self.clipboard.revision();
            if self.clipboard.read().ok().flatten().as_ref() == Some(&item) {
                self.revision = revision;
            }
            self.echo = Some((item, Instant::now()));
        }
        Ok(())
    }
}

impl Worker {
    pub(super) fn session(
        &self,
        transport: &dyn BluetoothTransport,
        stream: &mut dyn TransportStream,
        initiator: bool,
    ) -> Result<(), BtError> {
        if !self.active() || stream.peer() != Some(self.peer) || !transport.is_paired(&self.peer) {
            return Err(BtError::permission("共享主机身份或配对状态不匹配"));
        }
        handshake(stream, initiator)?;
        if !self.active() {
            return Ok(());
        }
        let mut watch = Watch::baseline(self.clipboard.as_ref())?;
        let checked = Cell::new(Instant::now());
        let authorize_now = || {
            if !self.active() || !transport.is_paired(&self.peer) {
                return false;
            }
            checked.set(Instant::now());
            self.active()
        };
        let active = || self.active() && (checked.get().elapsed() < Duration::from_secs(1) || authorize_now());
        let transfer = Transfer {
            cache: &self.cache,
            settings: &self.settings,
            active: &active,
            emit: &|event| self.emit(event),
        };
        self.emit(ShareEvent::Connected);
        let mut read_failed = false;
        let mut sending = initiator;
        while self.active() {
            if sending {
                let item = match watch.next() {
                    Ok(item) => {
                        read_failed = false;
                        item
                    }
                    Err(_) => {
                        if !read_failed {
                            self.emit(ShareEvent::Error("暂时无法读取剪贴板，将自动重试".into()));
                            read_failed = true;
                        }
                        None
                    }
                };
                transfer.send(stream, item.as_ref(), &authorize_now)?;
            } else {
                transfer.receive(stream, &mut |item| {
                    if !authorize_now() {
                        return Err(BtError::canceled("共享主机已取消配对"));
                    }
                    watch.apply(item, &|| self.active())
                })?;
                if initiator && self.stop.recv_timeout(POLL_INTERVAL).is_ok() {
                    break;
                }
            }
            sending = !sending;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[derive(Default)]
    struct Board {
        value: Mutex<Option<Content>>,
        serial: AtomicU64,
        before: AtomicBool,
        after: AtomicBool,
    }

    impl Clipboard for Board {
        fn revision(&self) -> Option<u64> {
            Some(self.serial.load(Ordering::SeqCst))
        }

        fn read(&self) -> Result<Option<Content>, BtError> {
            Ok(self.value.lock().unwrap().clone())
        }

        fn write(&self, content: Content) -> Result<(), BtError> {
            *self.value.lock().unwrap() = Some(content);
            self.serial.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn write_checked(&self, content: Content, check: &dyn Fn() -> Result<(), BtError>) -> Result<(), BtError> {
            if self.before.swap(false, Ordering::SeqCst) {
                self.write(Content::Text("本地抢先".into()))?;
            }
            check()?;
            self.write(content)?;
            if self.after.swap(false, Ordering::SeqCst) {
                self.write(Content::Text("本地紧随".into()))?;
            }
            Ok(())
        }
    }

    #[test]
    fn pending_or_concurrent_local_copies_survive_remote_publication() {
        let board = Board::default();
        let mut watch = Watch::baseline(&board).unwrap();
        let remote = Content::Text("远端".into());
        board.before.store(true, Ordering::SeqCst);
        assert!(watch.apply(remote.clone(), &|| true).is_err());
        assert_eq!(watch.next().unwrap(), Some(Content::Text("本地抢先".into())));
        board.after.store(true, Ordering::SeqCst);
        watch.apply(remote.clone(), &|| true).unwrap();
        assert_eq!(watch.next().unwrap(), Some(Content::Text("本地紧随".into())));
        assert!(watch.apply(remote, &|| false).is_err());
        assert_eq!(board.read().unwrap(), Some(Content::Text("本地紧随".into())));
    }

    #[test]
    fn delayed_notification_is_not_forwarded_and_user_can_copy_again() {
        let board = Board::default();
        let value = Content::Text("x".into());
        let mut watch = Watch::baseline(&board).unwrap();
        watch.apply(value.clone(), &|| true).unwrap();
        board.serial.fetch_add(1, Ordering::SeqCst);
        assert_eq!(watch.next().unwrap(), None);
        board.write(value.clone()).unwrap();
        assert_eq!(watch.next().unwrap(), Some(value));
        assert_eq!(watch.next().unwrap(), None);
    }
}
