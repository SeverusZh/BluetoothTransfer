use std::fmt;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bt_core::{BtError, BtErrorKind};

use crate::clipboard::WriteCancelCheck;

use super::connection::deadline_after;
use super::X11_CLEANUP_WAIT;

const COMMIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const HANDLE_SETTLE_WAIT: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub(crate) struct CancelToken {
    canceled: Arc<AtomicBool>,
    predicate: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancelToken")
            .field("canceled", &self.is_canceled())
            .finish()
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    pub(crate) fn new() -> Self {
        Self {
            canceled: Arc::new(AtomicBool::new(false)),
            predicate: None,
        }
    }

    pub(crate) fn from_check(check: &WriteCancelCheck) -> Self {
        let check = check.clone();
        Self {
            canceled: Arc::new(AtomicBool::new(false)),
            predicate: Some(Arc::new(move || check())),
        }
    }

    fn child(&self) -> Self {
        let parent = self.clone();
        Self {
            canceled: Arc::new(AtomicBool::new(false)),
            predicate: Some(Arc::new(move || parent.is_canceled())),
        }
    }

    pub(crate) fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst) || self.predicate.as_ref().is_some_and(|check| check())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnershipPhase {
    Prepared,
    Sending,
    Owned,
    FailedNotSent,
    FailedMaybeSent,
    CanceledBeforeSend,
}

struct OwnershipState {
    phase: OwnershipPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AbortOutcome {
    BeforeSend,
    AfterSend,
}

/// 提交线性化点：Prepared -> Sending 与取消竞争在同一把锁内原子决出胜负。
pub(crate) struct OwnershipControl {
    state: Mutex<OwnershipState>,
}

impl OwnershipControl {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(OwnershipState {
                phase: OwnershipPhase::Prepared,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn phase(&self) -> OwnershipPhase {
        self.state
            .lock()
            .map_or(OwnershipPhase::FailedMaybeSent, |state| state.phase)
    }

    /// 原子线性化：只有成功转为 `Sending` 才允许发送 `SetSelectionOwner`。
    pub(crate) fn begin_takeover(&self, cancel: &CancelToken) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        if state.phase != OwnershipPhase::Prepared || cancel.is_canceled() {
            if state.phase == OwnershipPhase::Prepared {
                state.phase = OwnershipPhase::CanceledBeforeSend;
            }
            return false;
        }
        state.phase = OwnershipPhase::Sending;
        true
    }

    /// 夺权成功后即使收到取消也不得销毁刚夺得的窗口；继续服务直到选区被替换。
    pub(crate) fn finish_takeover_ok(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        if state.phase == OwnershipPhase::Sending {
            state.phase = OwnershipPhase::Owned;
        }
    }

    pub(crate) fn finish_takeover_error(&self, maybe_applied: bool) {
        let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.phase = if maybe_applied {
            OwnershipPhase::FailedMaybeSent
        } else {
            OwnershipPhase::FailedNotSent
        };
    }

    pub(crate) fn abort_during_commit(&self) -> AbortOutcome {
        let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        match state.phase {
            OwnershipPhase::Prepared => {
                state.phase = OwnershipPhase::CanceledBeforeSend;
                AbortOutcome::BeforeSend
            }
            OwnershipPhase::Sending | OwnershipPhase::Owned | OwnershipPhase::FailedMaybeSent => {
                AbortOutcome::AfterSend
            }
            OwnershipPhase::FailedNotSent | OwnershipPhase::CanceledBeforeSend => AbortOutcome::BeforeSend,
        }
    }
}

pub(crate) fn commit_error(kind: BtErrorKind, maybe_applied: bool) -> BtError {
    let message = match kind {
        BtErrorKind::Canceled => "剪贴板写入已取消",
        BtErrorKind::Timeout => "剪贴板写入超时",
        _ => "剪贴板写入失败",
    };
    let error = BtError::new(kind, message);
    if maybe_applied {
        error.with_maybe_applied()
    } else {
        error
    }
}

fn timestamp_error() -> BtError {
    BtError::new(BtErrorKind::Io, "X11 剪贴板服务器时间戳非法（x11rb::CURRENT_TIME）")
}

pub(crate) trait OwnerSession: Send + 'static {
    fn on_prepared(&mut self) {}

    fn before_takeover(&mut self) {}

    fn prepared_timestamp(&self) -> u32;

    fn take_ownership(&mut self, timestamp: u32) -> Result<(), BtError>;

    fn serve(self);

    fn destroy(self);
}

enum OwnerCommand {
    Commit {
        cancel: CancelToken,
        control: Arc<OwnershipControl>,
        result: SyncSender<Result<(), BtError>>,
    },
}

pub(crate) struct PreparedOwner<S: OwnerSession> {
    command_tx: Option<Sender<OwnerCommand>>,
    handle: Option<JoinHandle<()>>,
    marker: PhantomData<S>,
}

impl<S: OwnerSession> PreparedOwner<S> {
    pub(crate) fn spawn(session: S) -> Result<Self, BtError> {
        let (command_tx, command_rx) = channel();
        let handle = std::thread::Builder::new()
            .name("bt-x11-clipboard".into())
            .spawn(move || owner_worker(session, command_rx))
            .map_err(|error| BtError::new(BtErrorKind::Io, format!("X11 提交线程启动失败：{error}")))?;
        Ok(Self {
            command_tx: Some(command_tx),
            handle: Some(handle),
            marker: PhantomData,
        })
    }

    pub(crate) fn discard(mut self) {
        self.command_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    pub(crate) fn commit(mut self, cancel: &CancelToken, timeout: Duration) -> Result<(), BtError> {
        if cancel.is_canceled() {
            self.discard();
            return Err(commit_error(BtErrorKind::Canceled, false));
        }
        let effective = cancel.child();
        let control = Arc::new(OwnershipControl::new());
        let (result_tx, result_rx) = sync_channel(1);
        let Some(command_tx) = self.command_tx.take() else {
            self.discard();
            return Err(commit_error(BtErrorKind::Io, false));
        };
        let handle = self.handle.take();
        if command_tx
            .send(OwnerCommand::Commit {
                cancel: effective.clone(),
                control: control.clone(),
                result: result_tx,
            })
            .is_err()
        {
            settle_handle(handle, HANDLE_SETTLE_WAIT);
            return Err(commit_error(BtErrorKind::Io, false));
        }
        drop(command_tx);
        let deadline = deadline_after(timeout);
        loop {
            if effective.is_canceled() {
                return resolve_abort(&control, &result_rx, handle, AbortReason::Canceled);
            }
            let now = Instant::now();
            if now >= deadline {
                effective.cancel();
                return resolve_abort(&control, &result_rx, handle, AbortReason::Timeout);
            }
            let wait = (deadline - now).min(COMMIT_POLL_INTERVAL);
            match result_rx.recv_timeout(wait) {
                Ok(result) => {
                    settle_after_result(handle, &result);
                    return result;
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    let outcome = control.abort_during_commit();
                    let maybe_applied = outcome == AbortOutcome::AfterSend;
                    settle_handle(handle, HANDLE_SETTLE_WAIT);
                    return Err(commit_error(BtErrorKind::Io, maybe_applied));
                }
            }
        }
    }
}

impl<S: OwnerSession> Drop for PreparedOwner<S> {
    fn drop(&mut self) {
        self.command_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbortReason {
    Canceled,
    Timeout,
}

impl AbortReason {
    fn error_kind(self) -> BtErrorKind {
        match self {
            Self::Canceled => BtErrorKind::Canceled,
            Self::Timeout => BtErrorKind::Timeout,
        }
    }
}

fn normalize_abort_result(result: Result<(), BtError>, reason: AbortReason) -> Result<(), BtError> {
    match result {
        Ok(()) => Ok(()),
        Err(error) => {
            if reason == AbortReason::Timeout && error.kind() == BtErrorKind::Canceled {
                Err(commit_error(BtErrorKind::Timeout, error.maybe_applied()))
            } else {
                Err(error)
            }
        }
    }
}

fn resolve_abort(
    control: &OwnershipControl,
    result_rx: &Receiver<Result<(), BtError>>,
    handle: Option<JoinHandle<()>>,
    reason: AbortReason,
) -> Result<(), BtError> {
    if let Ok(result) = result_rx.try_recv() {
        settle_after_result(handle, &result);
        return normalize_abort_result(result, reason);
    }
    match control.abort_during_commit() {
        AbortOutcome::AfterSend => {
            if let Ok(result) = result_rx.try_recv() {
                settle_after_result(handle, &result);
                return normalize_abort_result(result, reason);
            }
            detach_or_reap(handle);
            Err(commit_error(reason.error_kind(), true))
        }
        AbortOutcome::BeforeSend => match result_rx.recv_timeout(X11_CLEANUP_WAIT) {
            Ok(result) => {
                settle_after_result(handle, &result);
                normalize_abort_result(result, reason)
            }
            Err(_) => {
                settle_handle(handle, HANDLE_SETTLE_WAIT);
                Err(commit_error(reason.error_kind(), false))
            }
        },
    }
}

fn settle_after_result(handle: Option<JoinHandle<()>>, result: &Result<(), BtError>) {
    match result {
        Ok(()) => detach_or_reap(handle),
        Err(_) => settle_handle(handle, HANDLE_SETTLE_WAIT),
    }
}

fn detach_or_reap(handle: Option<JoinHandle<()>>) {
    let Some(handle) = handle else {
        return;
    };
    if handle.is_finished() {
        let _ = handle.join();
    } else {
        register_detached(handle);
    }
}

fn settle_handle(handle: Option<JoinHandle<()>>, wait: Duration) {
    let Some(handle) = handle else {
        return;
    };
    let deadline = deadline_after(wait);
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    detach_or_reap(Some(handle));
}

fn register_detached(handle: JoinHandle<()>) {
    static DETACHED: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());
    let mut handles = DETACHED.lock().unwrap_or_else(|poison| poison.into_inner());
    let existing = std::mem::take(&mut *handles);
    for pending in existing {
        if pending.is_finished() {
            let _ = pending.join();
        } else {
            handles.push(pending);
        }
    }
    handles.push(handle);
}

fn owner_worker<S: OwnerSession>(mut session: S, command_rx: Receiver<OwnerCommand>) {
    session.on_prepared();
    match command_rx.recv() {
        Ok(OwnerCommand::Commit {
            cancel,
            control,
            result,
        }) => run_owner_session(session, control, cancel, result),
        Err(_) => session.destroy(),
    }
}

fn run_owner_session<S: OwnerSession>(
    mut session: S,
    control: Arc<OwnershipControl>,
    cancel: CancelToken,
    result_tx: SyncSender<Result<(), BtError>>,
) {
    let timestamp = session.prepared_timestamp();
    session.before_takeover();
    if timestamp == x11rb::CURRENT_TIME {
        control.finish_takeover_error(false);
        session.destroy();
        let _ = result_tx.send(Err(timestamp_error()));
        return;
    }
    if !control.begin_takeover(&cancel) {
        session.destroy();
        let _ = result_tx.send(Err(commit_error(BtErrorKind::Canceled, false)));
        return;
    }
    match session.take_ownership(timestamp) {
        Ok(()) => {
            control.finish_takeover_ok();
            let _ = result_tx.send(Ok(()));
            session.serve();
        }
        Err(error) => {
            let maybe_applied = error.maybe_applied();
            control.finish_takeover_error(maybe_applied);
            session.destroy();
            let _ = result_tx.send(Err(error));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeLog {
        prepared: Mutex<usize>,
        takeovers: Mutex<usize>,
        destroyed: Mutex<usize>,
        served: Mutex<usize>,
        takeover_timestamp: Mutex<Option<u32>>,
    }

    struct FakeSession {
        log: Arc<FakeLog>,
        owner: Option<Arc<Mutex<Option<u8>>>>,
        prepared_tx: Option<Sender<()>>,
        before_tx: Option<Sender<()>>,
        before_release: Option<Receiver<()>>,
        before_action: Option<Box<dyn FnOnce() + Send>>,
        ownership_entered_tx: Option<Sender<()>>,
        ownership_gate: Option<Receiver<()>>,
        started_tx: Option<Sender<()>>,
        release: Option<Receiver<()>>,
        timestamp: u32,
        foreign_owner: Option<u8>,
        result: Option<Result<(), BtError>>,
    }

    impl FakeSession {
        fn new(log: Arc<FakeLog>) -> Self {
            Self {
                log,
                owner: None,
                prepared_tx: None,
                before_tx: None,
                before_release: None,
                before_action: None,
                ownership_entered_tx: None,
                ownership_gate: None,
                started_tx: None,
                release: None,
                timestamp: 0x1234_5678,
                foreign_owner: None,
                result: Some(Ok(())),
            }
        }
    }

    impl OwnerSession for FakeSession {
        fn on_prepared(&mut self) {
            *self.log.prepared.lock().unwrap() += 1;
            if let Some(tx) = self.prepared_tx.take() {
                let _ = tx.send(());
            }
        }

        fn before_takeover(&mut self) {
            if let Some(tx) = self.before_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.before_release.take() {
                let _ = rx.recv();
            }
            if let Some(action) = self.before_action.take() {
                action();
            }
        }

        fn prepared_timestamp(&self) -> u32 {
            self.timestamp
        }

        fn take_ownership(&mut self, timestamp: u32) -> Result<(), BtError> {
            if let Some(tx) = self.ownership_entered_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.ownership_gate.take() {
                let _ = rx.recv();
            }
            *self.log.takeover_timestamp.lock().unwrap() = Some(timestamp);
            *self.log.takeovers.lock().unwrap() += 1;
            if let Some(owner) = self.owner.as_ref() {
                *owner.lock().unwrap() = Some(self.foreign_owner.unwrap_or(1));
            }
            if self.foreign_owner.is_some() {
                return Err(BtError::busy("剪贴板已更新"));
            }
            if let Some(tx) = self.started_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.take() {
                let _ = rx.recv();
            }
            self.result.take().unwrap_or(Ok(()))
        }

        fn serve(self) {
            *self.log.served.lock().unwrap() += 1;
        }

        fn destroy(self) {
            *self.log.destroyed.lock().unwrap() += 1;
            if let Some(owner) = self.owner.as_ref() {
                let mut state = owner.lock().unwrap();
                if *state == Some(1) {
                    *state = None;
                }
            }
        }
    }

    fn commit_session(session: FakeSession, cancel: &CancelToken, timeout: Duration) -> Result<(), BtError> {
        let owner = PreparedOwner::spawn(session)?;
        owner.commit(cancel, timeout)
    }

    fn wait_for(log: &Arc<FakeLog>, counter: fn(&FakeLog) -> &Mutex<usize>, min: usize) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while *counter(log).lock().unwrap() < min {
            assert!(Instant::now() < deadline, "等待状态计数超时");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn prepared_worker_starts_before_commit_and_discard_destroys_owned_window() {
        let log = Arc::new(FakeLog::default());
        let (prepared_tx, prepared_rx) = channel();
        let session = FakeSession {
            prepared_tx: Some(prepared_tx),
            ..FakeSession::new(log.clone())
        };
        let owner = PreparedOwner::spawn(session).unwrap();
        prepared_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("工作线程必须在最终核对前完成准备并等待提交");
        assert_eq!(*log.prepared.lock().unwrap(), 1);
        assert_eq!(*log.destroyed.lock().unwrap(), 0);
        owner.discard();
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
    }

    #[test]
    fn canceled_before_takeover_never_sends_selection_owner() {
        let log = Arc::new(FakeLog::default());
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = commit_session(FakeSession::new(log.clone()), &cancel, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
        assert_eq!(*log.destroyed.lock().unwrap(), 1);

        let control = OwnershipControl::new();
        assert_eq!(control.abort_during_commit(), AbortOutcome::BeforeSend);
        assert!(!control.begin_takeover(&CancelToken::new()));
        assert_eq!(control.phase(), OwnershipPhase::CanceledBeforeSend);
    }

    #[test]
    fn live_cancel_predicate_blocks_takeover_at_commit_point() {
        let log = Arc::new(FakeLog::default());
        let armed = Arc::new(AtomicBool::new(false));
        let check = {
            let armed = armed.clone();
            Arc::new(move || armed.load(Ordering::SeqCst)) as WriteCancelCheck
        };
        let cancel = CancelToken::from_check(&check);
        armed.store(true, Ordering::SeqCst);
        let error = commit_session(FakeSession::new(log.clone()), &cancel, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
    }

    #[test]
    fn cancel_before_linearization_blocks_selection_owner_and_is_unapplied() {
        let log = Arc::new(FakeLog::default());
        let armed = Arc::new(AtomicBool::new(false));
        let check = {
            let armed = armed.clone();
            Arc::new(move || armed.load(Ordering::SeqCst)) as WriteCancelCheck
        };
        let action_armed = armed.clone();
        let session = FakeSession {
            before_action: Some(Box::new(move || action_armed.store(true, Ordering::SeqCst))),
            ..FakeSession::new(log.clone())
        };
        let error = commit_session(session, &CancelToken::from_check(&check), Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(
            *log.takeovers.lock().unwrap(),
            0,
            "夺权点前取消不得发送 SetSelectionOwner"
        );
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
    }

    #[test]
    fn cancel_while_waiting_before_takeover_waits_for_destroy_and_prevents_late_grab() {
        let log = Arc::new(FakeLog::default());
        let (before_tx, before_rx) = channel();
        let (release_tx, release_rx) = channel();
        let (done_tx, done_rx) = channel();
        let session = FakeSession {
            before_tx: Some(before_tx),
            before_release: Some(release_rx),
            ..FakeSession::new(log.clone())
        };
        let cancel = CancelToken::new();
        let cancel_thread = cancel.clone();
        let commit_thread = std::thread::spawn(move || {
            let started = Instant::now();
            let result = commit_session(session, &cancel, Duration::from_secs(2));
            let _ = done_tx.send(());
            (started.elapsed(), result)
        });
        before_rx.recv().unwrap();
        cancel_thread.cancel();
        assert!(
            done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "取消路径必须等待工作线程销毁自有窗口后才能返回"
        );
        let _ = release_tx.send(());
        let (elapsed, result) = commit_thread.join().unwrap();
        let error = result.unwrap_err();
        assert!(elapsed < Duration::from_secs(1));
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(!error.maybe_applied());
        assert_eq!(*log.destroyed.lock().unwrap(), 1, "返回结果前必须已销毁窗口");
        assert_eq!(*log.takeovers.lock().unwrap(), 0, "取消后不得迟到夺权");
    }

    #[test]
    fn cancel_after_linearization_keeps_serving_owned_selection() {
        let log = Arc::new(FakeLog::default());
        let owner_state = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = channel();
        let (gate_tx, gate_rx) = channel();
        let session = FakeSession {
            owner: Some(owner_state.clone()),
            ownership_entered_tx: Some(entered_tx),
            ownership_gate: Some(gate_rx),
            ..FakeSession::new(log.clone())
        };
        let cancel = CancelToken::new();
        let cancel_clone = cancel.clone();
        let commit_thread = std::thread::spawn(move || {
            let started = Instant::now();
            let result = commit_session(session, &cancel, Duration::from_secs(2));
            (started.elapsed(), result)
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        cancel_clone.cancel();
        let (elapsed, result) = commit_thread.join().unwrap();
        let error = result.unwrap_err();
        assert!(elapsed < Duration::from_millis(500), "已线性化的取消必须立即返回");
        assert_eq!(error.kind(), BtErrorKind::Canceled);
        assert!(
            error.maybe_applied(),
            "已进入 Sending 后取消必须标记可能已生效，绝不能返回未生效"
        );
        let _ = gate_tx.send(());
        wait_for(&log, |log| &log.served, 1);
        assert_eq!(*log.takeovers.lock().unwrap(), 1);
        assert_eq!(*log.destroyed.lock().unwrap(), 0, "夺权后取消不得销毁自有窗口");
        assert_eq!(*owner_state.lock().unwrap(), Some(1), "选区必须继续由服务线程持有");
    }

    #[test]
    fn timeout_after_linearization_keeps_serving_owned_selection() {
        let log = Arc::new(FakeLog::default());
        let owner_state = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = channel();
        let (gate_tx, gate_rx) = channel();
        let session = FakeSession {
            owner: Some(owner_state.clone()),
            ownership_entered_tx: Some(entered_tx),
            ownership_gate: Some(gate_rx),
            ..FakeSession::new(log.clone())
        };
        let started = Instant::now();
        let error = commit_session(session, &CancelToken::new(), Duration::from_millis(80)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(error.maybe_applied(), "已发出夺权后的不确定超时必须标记 maybe_applied");
        assert!(entered_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        let _ = gate_tx.send(());
        wait_for(&log, |log| &log.served, 1);
        assert_eq!(*log.takeovers.lock().unwrap(), 1);
        assert_eq!(*log.destroyed.lock().unwrap(), 0);
        assert_eq!(*owner_state.lock().unwrap(), Some(1));
    }

    #[test]
    fn timeout_before_linearization_reports_timeout_not_worker_canceled() {
        let log = Arc::new(FakeLog::default());
        let (before_tx, before_rx) = channel();
        let (release_tx, release_rx) = channel();
        let session = FakeSession {
            before_tx: Some(before_tx),
            before_release: Some(release_rx),
            ..FakeSession::new(log.clone())
        };
        let commit_thread = std::thread::spawn(move || {
            let started = Instant::now();
            let result = commit_session(session, &CancelToken::new(), Duration::from_millis(60));
            (started.elapsed(), result)
        });
        before_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(120));
        let _ = release_tx.send(());
        let (elapsed, result) = commit_thread.join().unwrap();
        let error = result.unwrap_err();
        assert!(elapsed < Duration::from_millis(800));
        assert_eq!(
            error.kind(),
            BtErrorKind::Timeout,
            "父线程超时类别不得被 worker 的 Canceled 覆盖"
        );
        assert!(!error.maybe_applied());
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
    }

    #[test]
    fn timeout_before_linearization_with_pending_worker_registers_thread() {
        let log = Arc::new(FakeLog::default());
        let (before_tx, before_rx) = channel();
        let (release_tx, release_rx) = channel();
        let session = FakeSession {
            before_tx: Some(before_tx),
            before_release: Some(release_rx),
            ..FakeSession::new(log.clone())
        };
        let commit_thread = std::thread::spawn(move || {
            let started = Instant::now();
            let result = commit_session(session, &CancelToken::new(), Duration::from_millis(40));
            (started.elapsed(), result)
        });
        before_rx.recv().unwrap();
        let (elapsed, result) = commit_thread.join().unwrap();
        let error = result.unwrap_err();
        assert!(elapsed < Duration::from_millis(1600), "清理等待必须有界：{elapsed:?}");
        assert_eq!(error.kind(), BtErrorKind::Timeout);
        assert!(!error.maybe_applied());
        let _ = release_tx.send(());
        wait_for(&log, |log| &log.destroyed, 1);
        assert_eq!(*log.takeovers.lock().unwrap(), 0);
    }

    #[test]
    fn server_time_zero_is_rejected_before_takeover() {
        let log = Arc::new(FakeLog::default());
        let session = FakeSession {
            timestamp: x11rb::CURRENT_TIME,
            ..FakeSession::new(log.clone())
        };
        let error = commit_session(session, &CancelToken::new(), Duration::from_secs(1)).unwrap_err();
        assert_ne!(error.kind(), BtErrorKind::Canceled);
        assert_ne!(error.kind(), BtErrorKind::Timeout);
        assert!(!error.maybe_applied());
        assert_eq!(
            *log.takeovers.lock().unwrap(),
            0,
            "不得以 x11rb::CURRENT_TIME 调用 SetSelectionOwner"
        );
        assert_eq!(*log.destroyed.lock().unwrap(), 1);
    }

    #[test]
    fn takeover_uses_prepared_server_timestamp_not_current_time() {
        let log = Arc::new(FakeLog::default());
        let session = FakeSession {
            timestamp: 0x0BAD_5EED,
            ..FakeSession::new(log.clone())
        };
        commit_session(session, &CancelToken::new(), Duration::from_secs(1)).unwrap();
        assert_eq!(*log.takeover_timestamp.lock().unwrap(), Some(0x0BAD_5EED));
        assert_ne!(*log.takeover_timestamp.lock().unwrap(), Some(x11rb::CURRENT_TIME));
    }

    #[test]
    fn ownership_mismatch_is_unapplied_failure_and_destroy_finishes_before_result() {
        let log = Arc::new(FakeLog::default());
        let owner_state = Arc::new(Mutex::new(None));
        let session = FakeSession {
            owner: Some(owner_state.clone()),
            foreign_owner: Some(2),
            ..FakeSession::new(log.clone())
        };
        let error = commit_session(session, &CancelToken::new(), Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), BtErrorKind::Busy);
        assert!(error.message().contains("剪贴板已更新"));
        assert!(!error.maybe_applied(), "未成为所有者不得标记可能已生效");
        assert_eq!(*log.destroyed.lock().unwrap(), 1, "返回结果前必须已销毁自有窗口");
        assert_eq!(
            *owner_state.lock().unwrap(),
            Some(2),
            "外部占有的新选区不得被清理动作清除"
        );
    }

    #[test]
    fn ownership_control_distinguishes_before_send_and_uncertain_after_send() {
        let control = OwnershipControl::new();
        let canceled = CancelToken::new();
        canceled.cancel();
        assert!(!control.begin_takeover(&canceled));
        assert_eq!(control.abort_during_commit(), AbortOutcome::BeforeSend);

        let control = OwnershipControl::new();
        assert!(control.begin_takeover(&CancelToken::new()));
        control.finish_takeover_error(false);
        assert_eq!(control.abort_during_commit(), AbortOutcome::BeforeSend);

        let control = OwnershipControl::new();
        assert!(control.begin_takeover(&CancelToken::new()));
        control.finish_takeover_error(true);
        assert_eq!(control.abort_during_commit(), AbortOutcome::AfterSend);

        let control = OwnershipControl::new();
        assert!(control.begin_takeover(&CancelToken::new()));
        assert_eq!(control.abort_during_commit(), AbortOutcome::AfterSend);
        control.finish_takeover_ok();
        assert_eq!(control.phase(), OwnershipPhase::Owned, "已发送后取消也不得回退为未生效");
    }

    #[test]
    fn successful_commit_takes_ownership_once_and_serves() {
        let log = Arc::new(FakeLog::default());
        commit_session(
            FakeSession::new(log.clone()),
            &CancelToken::new(),
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(*log.takeovers.lock().unwrap(), 1);
        wait_for(&log, |log| &log.served, 1);
    }
}
