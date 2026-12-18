//! 共享剪贴板契约到系统剪贴板的适配：文件优先，不读取图片。

use std::sync::Arc;

use bt_api::clipboard::{Clipboard, Content, PreparedWrite, Snapshot, WriteCancelCheck};
use bt_core::BtError;
use bt_platform::clipboard::ClipboardSnapshot;
use bt_platform::{Clipboard as PlatformClipboard, ClipboardContent};

/// 系统剪贴板适配器，复用 bt-platform 的常驻对象与选区所有权。
pub struct SystemClipboard;

impl Clipboard for SystemClipboard {
    fn capability(&self) -> Result<(), BtError> {
        bt_platform::clipboard::warmup()
    }

    fn read(&self) -> Result<Option<Content>, BtError> {
        read_platform(&bt_platform::clipboard::SystemClipboard)
    }

    fn write(&self, content: Content) -> Result<(), BtError> {
        write_platform(&bt_platform::clipboard::SystemClipboard, content)
    }

    fn write_checked(&self, content: Content, check: &dyn Fn() -> Result<(), BtError>) -> Result<(), BtError> {
        bt_platform::clipboard::SystemClipboard.set_checked(platform_content(content), check)
    }

    fn snapshot(&self) -> Result<Snapshot, BtError> {
        map_platform_snapshot_result(bt_platform::clipboard::SystemClipboard.snapshot())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn PreparedWrite + '_>, BtError> {
        let prepared = bt_platform::clipboard::SystemClipboard.prepare_write(platform_content(content))?;
        Ok(Box::new(PreparedSystemClipboard(prepared)))
    }

    fn write_checked_with_snapshot(
        &self,
        content: Content,
        snapshot_needed: bool,
        check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        let mut prepared = bt_platform::clipboard::SystemClipboard.prepare_write(platform_content(content))?;
        prepared.commit(snapshot_needed, &|snapshot| {
            let mapped = map_commit_snapshot(snapshot_needed, snapshot)?;
            check(&mapped)
        })
    }

    fn revision(&self) -> Option<u64> {
        bt_platform::clipboard::revision()
    }
}

struct PreparedSystemClipboard(bt_platform::clipboard::PreparedClipboardWrite);

impl PreparedWrite for PreparedSystemClipboard {
    fn content(&self) -> Result<Content, BtError> {
        content_from_platform(self.0.content().clone())
    }

    fn commit(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
    ) -> Result<(), BtError> {
        self.commit_cancellable(snapshot_needed, check, None)
    }

    fn commit_cancellable(
        &mut self,
        snapshot_needed: bool,
        check: &dyn Fn(&Snapshot) -> Result<(), BtError>,
        cancel: Option<&WriteCancelCheck>,
    ) -> Result<(), BtError> {
        self.0.commit_cancellable(
            snapshot_needed,
            &|snapshot| {
                let mapped = map_commit_snapshot(snapshot_needed, snapshot)?;
                check(&mapped)
            },
            cancel,
        )
    }
}

fn map_commit_snapshot(snapshot_needed: bool, snapshot: Option<&ClipboardSnapshot>) -> Result<Snapshot, BtError> {
    match (snapshot_needed, snapshot) {
        (false, None) => Ok(Snapshot::Empty),
        (true, None) => Err(BtError::internal("剪贴板写入前缺少平台快照")),
        (_, Some(snapshot)) => Ok(snapshot_from_platform(snapshot)),
    }
}

fn map_platform_snapshot_result(result: Result<ClipboardSnapshot, BtError>) -> Result<Snapshot, BtError> {
    result.map(|snapshot| snapshot_from_platform(&snapshot))
}

fn snapshot_from_platform(snapshot: &ClipboardSnapshot) -> Snapshot {
    match snapshot {
        ClipboardSnapshot::Empty => Snapshot::Empty,
        ClipboardSnapshot::Text(text) => Snapshot::Text(text.clone()),
        ClipboardSnapshot::Paths(paths) => Snapshot::Files(paths.clone()),
        ClipboardSnapshot::Other => Snapshot::Other,
    }
}

fn content_from_platform(content: ClipboardContent) -> Result<Content, BtError> {
    match content {
        ClipboardContent::Text(text) => Ok(Content::Text(text)),
        ClipboardContent::Paths(paths) => Ok(Content::Files(paths)),
        ClipboardContent::Image(_) => Err(bt_core::BtError::unsupported("共享剪贴板不支持图片")),
    }
}

pub fn system_clipboard() -> Arc<dyn Clipboard> {
    Arc::new(SystemClipboard)
}

/// 不访问系统剪贴板的空实现，用于模拟模式与自检。
struct InertClipboard;

impl Clipboard for InertClipboard {
    fn read(&self) -> Result<Option<Content>, BtError> {
        Ok(None)
    }

    fn write(&self, _content: Content) -> Result<(), BtError> {
        Ok(())
    }

    fn prepare_write(&self, content: Content) -> Result<Box<dyn PreparedWrite + '_>, BtError> {
        Ok(bt_api::clipboard::legacy_prepared(self, content))
    }
}

pub(crate) fn inert_clipboard() -> Arc<dyn Clipboard> {
    Arc::new(InertClipboard)
}

fn read_platform(clipboard: &impl PlatformClipboard) -> Result<Option<Content>, BtError> {
    let paths = clipboard.get_paths()?;
    if !paths.is_empty() {
        return Ok(Some(Content::Files(paths)));
    }
    match clipboard.get_text()? {
        Some(text) => Ok(Some(Content::Text(text))),
        None => Ok(None),
    }
}

fn write_platform(clipboard: &impl PlatformClipboard, content: Content) -> Result<(), BtError> {
    clipboard.set(platform_content(content))
}

fn platform_content(content: Content) -> ClipboardContent {
    match content {
        Content::Text(text) => ClipboardContent::Text(text),
        Content::Files(paths) => ClipboardContent::Paths(paths),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use bt_platform::ClipboardImage;

    use super::*;

    #[test]
    fn missing_platform_snapshot_is_internal_error_only_when_needed() {
        let error = map_commit_snapshot(true, None).unwrap_err();
        assert_eq!(error.kind(), bt_core::BtErrorKind::Internal);
        assert!(matches!(map_commit_snapshot(false, None).unwrap(), Snapshot::Empty));
        let snapshot = ClipboardSnapshot::Text("文本".into());
        assert_eq!(
            map_commit_snapshot(true, Some(&snapshot)).unwrap(),
            Snapshot::Text("文本".into())
        );
    }

    struct FakeClipboard {
        paths: Result<Vec<PathBuf>, BtError>,
        text: Result<Option<String>, BtError>,
        image_reads: AtomicUsize,
        path_reads: AtomicUsize,
        text_reads: AtomicUsize,
        writes: Mutex<Vec<ClipboardContent>>,
    }

    impl FakeClipboard {
        fn new(paths: Vec<PathBuf>, text: Option<&str>) -> Self {
            Self {
                paths: Ok(paths),
                text: Ok(text.map(str::to_string)),
                image_reads: AtomicUsize::new(0),
                path_reads: AtomicUsize::new(0),
                text_reads: AtomicUsize::new(0),
                writes: Mutex::new(Vec::new()),
            }
        }
    }

    impl PlatformClipboard for FakeClipboard {
        fn set(&self, content: ClipboardContent) -> Result<(), BtError> {
            self.writes.lock().expect("写入锁有效").push(content);
            Ok(())
        }

        fn get_text(&self) -> Result<Option<String>, BtError> {
            self.text_reads.fetch_add(1, Ordering::Relaxed);
            self.text.clone()
        }

        fn get_image(&self) -> Result<Option<ClipboardImage>, BtError> {
            self.image_reads.fetch_add(1, Ordering::Relaxed);
            Err(bt_core::BtError::unsupported("测试不应读取图片"))
        }

        fn get_paths(&self) -> Result<Vec<PathBuf>, BtError> {
            self.path_reads.fetch_add(1, Ordering::Relaxed);
            self.paths.clone()
        }
    }

    #[test]
    fn files_take_priority_over_text_without_reading_images() {
        let paths = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        let clipboard = FakeClipboard::new(paths.clone(), Some("文本"));
        let content = read_platform(&clipboard).expect("读取成功");
        assert_eq!(content, Some(Content::Files(paths)));
        assert_eq!(clipboard.image_reads.load(Ordering::Relaxed), 0, "不得读取图片");
        assert_eq!(clipboard.text_reads.load(Ordering::Relaxed), 0, "有文件时不读取文本");
    }

    #[test]
    fn text_is_used_when_no_files_and_images_are_ignored() {
        let clipboard = FakeClipboard::new(Vec::new(), Some("共享文本"));
        let content = read_platform(&clipboard).expect("读取成功");
        assert_eq!(content, Some(Content::Text("共享文本".to_string())));
        assert_eq!(clipboard.image_reads.load(Ordering::Relaxed), 0, "不得读取图片");
        assert_eq!(clipboard.path_reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn empty_clipboard_yields_none() {
        let clipboard = FakeClipboard::new(Vec::new(), None);
        assert_eq!(read_platform(&clipboard).expect("读取成功"), None);
        assert_eq!(clipboard.image_reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn read_errors_propagate() {
        let mut clipboard = FakeClipboard::new(Vec::new(), Some("文本"));
        clipboard.paths = Err(bt_core::BtError::internal("文件列表读取失败"));
        let error = read_platform(&clipboard).expect_err("错误应向上返回");
        assert!(error.message().contains("文件列表读取失败"), "{}", error.message());
        assert_eq!(
            clipboard.text_reads.load(Ordering::Relaxed),
            0,
            "文件列表失败后不得降级读取文本"
        );

        let mut clipboard = FakeClipboard::new(Vec::new(), Some("文本"));
        clipboard.text = Err(bt_core::BtError::internal("文本读取失败"));
        let error = read_platform(&clipboard).expect_err("错误应向上返回");
        assert!(error.message().contains("文本读取失败"), "{}", error.message());
    }

    #[test]
    fn writes_map_text_and_files_to_platform_contents() {
        let clipboard = FakeClipboard::new(Vec::new(), None);
        write_platform(&clipboard, Content::Text("你好".to_string())).expect("写入文本成功");
        let paths = vec![PathBuf::from("/tmp/x.bin")];
        write_platform(&clipboard, Content::Files(paths.clone())).expect("写入文件成功");
        let writes = clipboard.writes.lock().expect("写入锁有效");
        assert_eq!(
            *writes,
            vec![
                ClipboardContent::Text("你好".to_string()),
                ClipboardContent::Paths(paths),
            ]
        );
    }
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn adapter_prepare_resolves_relative_paths_without_touching_clipboard() {
        let prepared = SystemClipboard
            .prepare_write(Content::Files(vec![PathBuf::from("Cargo.toml")]))
            .unwrap();
        let Content::Files(paths) = prepared.content().unwrap() else {
            panic!("应保留文件列表");
        };
        assert!(paths[0].is_absolute(), "GUI 适配层准备阶段必须解析绝对路径");
        assert!(paths[0].ends_with("Cargo.toml"));
    }

    #[test]
    fn platform_snapshot_read_failure_propagates_error() {
        let error = map_platform_snapshot_result(Err(BtError::new(bt_core::BtErrorKind::Io, "读取失败")))
            .expect_err("读取失败不得折叠为空或 Other");
        assert_eq!(error.kind(), bt_core::BtErrorKind::Io);
        let mapped = map_platform_snapshot_result(Ok(ClipboardSnapshot::Other)).unwrap();
        assert!(matches!(mapped, Snapshot::Other));
    }

    #[test]
    fn platform_snapshot_maps_other_strictly() {
        assert_eq!(snapshot_from_platform(&ClipboardSnapshot::Empty), Snapshot::Empty);
        assert_eq!(
            snapshot_from_platform(&ClipboardSnapshot::Text("文本".into())),
            Snapshot::Text("文本".into())
        );
        assert_eq!(
            snapshot_from_platform(&ClipboardSnapshot::Paths(vec![PathBuf::from("/tmp/a")])),
            Snapshot::Files(vec![PathBuf::from("/tmp/a")])
        );
        let other = snapshot_from_platform(&ClipboardSnapshot::Other);
        assert!(matches!(other, Snapshot::Other));
        assert_ne!(Snapshot::Other, Snapshot::Other, "不确定快照不得与任何快照判等");
        assert_ne!(Snapshot::Other, Snapshot::Empty);
    }
}
