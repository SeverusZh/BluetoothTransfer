//! 验证取消发送时 GUI 不删除仍被 journal 引用的自产 zip。

use std::sync::Arc;
use std::time::{Duration, Instant};

use bt_api::{JobState, SharedBackend};
use bt_app::AppPaths;
use bt_gui::state::UiState;
use bt_transport::mock::MockTransport;

fn temp_root(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "bt-gui-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    ))
}

fn wait_until(mut predicate: impl FnMut() -> bool, message: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{message}");
}

#[test]
fn canceled_zip_job_keeps_payload_for_resume() {
    let root = temp_root("zip-cancel");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let paths = AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let source = root.join("gui-zip-source.txt");
    std::fs::write(&source, b"gui zip resume").unwrap();

    let transport = Arc::new(MockTransport::new(Vec::new()));
    let backend: SharedBackend = Arc::new(
        bt_app::RealBackend::open_with_transport_options(paths.clone(), Some(transport.clone()), false).unwrap(),
    );
    let config = backend.config();
    let mut state = UiState::new(
        backend.clone(),
        Some(root.clone()),
        Some(paths.clone()),
        config,
        bt_platform::SendRequest::default(),
    );
    state.add_files(vec![source.clone()]);
    state.send.zip_single = true;
    state.send.selected_device = Some(bt_core::DeviceId::parse("AA:BB:CC:00:00:21").unwrap());

    let gate = transport.gate_next_connect();
    state.send_pending();
    wait_until(
        || {
            state.poll();
            bt_app::list_resume(&paths)
                .map(|entries| entries.iter().any(|entry| entry.state == "sending"))
                .unwrap_or(false)
        },
        "GUI zip 发送未写入 journal",
    );
    let job = backend
        .jobs()
        .into_iter()
        .find(|job| !job.state.is_terminal())
        .map(|job| job.id)
        .expect("存在进行中的 zip 任务");
    state.cancel_job(job);
    gate.release();
    wait_until(
        || {
            state.poll();
            backend
                .jobs()
                .iter()
                .any(|snapshot| snapshot.id == job && snapshot.state == JobState::Canceled)
        },
        "GUI zip 任务未进入取消终态",
    );
    state.poll();

    let entries = bt_app::list_resume(&paths).unwrap();
    assert_eq!(entries.len(), 1, "取消后 journal 条目必须保留");
    assert_eq!(entries[0].state, "paused");
    assert!(
        entries[0].payload.is_file(),
        "GUI 不得删除 paused 载荷：{}",
        entries[0].payload.display()
    );
    assert!(state.zip_payloads.is_empty(), "GUI 已收尾该载荷");
    assert!(source.is_file(), "用户源文件不受影响");

    state.backend().shutdown();
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pending_source_is_rejected_before_packing() {
    let root = temp_root("pending-source");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let paths = AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let source = paths.pending_dir.join("user-source.txt");
    std::fs::write(&source, b"user data").unwrap();

    let backend: SharedBackend = Arc::new(bt_app::mock_backend(&paths).unwrap());
    let config = backend.config();
    let mut state = UiState::new(
        backend.clone(),
        Some(root.clone()),
        Some(paths.clone()),
        config,
        bt_platform::SendRequest::default(),
    );
    state.add_files(vec![source.clone()]);
    state.send.zip_single = true;
    state.send.selected_device = Some(bt_core::DeviceId::parse("AA:BB:CC:00:00:21").unwrap());
    state.send_pending();

    assert!(!state.send.busy, "拒绝时不得进入后台打包");
    assert!(backend.jobs().is_empty(), "拒绝时不得入队");
    let notice = state.notice.as_ref().expect("必须给出拒绝提示").text.clone();
    assert!(notice.contains("pending"), "{notice}");
    assert!(notice.contains("移出"), "{notice}");
    assert!(source.is_file(), "源文件不得被删除");
    let entries = std::fs::read_dir(&paths.pending_dir).unwrap().count();
    assert_eq!(entries, 1, "不得在 pending 生成新的打包产物");
    let _ = std::fs::remove_dir_all(&root);
}

fn zip_entry_names(bytes: &[u8]) -> Vec<String> {
    let mut names = Vec::new();
    let mut pos = 0usize;
    while pos + 30 <= bytes.len() {
        let signature = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
        if signature != 0x0403_4b50 {
            break;
        }
        let compressed = u32::from_le_bytes(bytes[pos + 18..pos + 22].try_into().unwrap()) as usize;
        let name_len = u16::from_le_bytes(bytes[pos + 26..pos + 28].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(bytes[pos + 28..pos + 30].try_into().unwrap()) as usize;
        let name_start = pos + 30;
        let data_start = name_start + name_len + extra_len;
        names.push(String::from_utf8(bytes[name_start..name_start + name_len].to_vec()).unwrap());
        pos = data_start + compressed;
    }
    names
}

#[test]
fn batch_zip_enqueues_single_produced_item_and_tracks_payload() {
    let root = temp_root("batch-zip");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let paths = AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let inputs = root.join("inputs");
    std::fs::create_dir_all(inputs.join("folder/sub")).unwrap();
    std::fs::write(inputs.join("one.txt"), b"one").unwrap();
    std::fs::write(inputs.join("two.txt"), b"two").unwrap();
    std::fs::write(inputs.join("folder/sub/three.txt"), b"three").unwrap();

    let transport = Arc::new(MockTransport::new(Vec::new()));
    let backend: SharedBackend = Arc::new(
        bt_app::RealBackend::open_with_transport_options(paths.clone(), Some(transport.clone()), false).unwrap(),
    );
    let config = backend.config();
    let mut state = UiState::new(
        backend.clone(),
        Some(root.clone()),
        Some(paths.clone()),
        config,
        bt_platform::SendRequest::default(),
    );
    state.add_files(vec![inputs.join("one.txt"), inputs.join("two.txt")]);
    state.add_folder(inputs.join("folder"));
    state.send.selected_device = Some(bt_core::DeviceId::parse("AA:BB:CC:00:00:31").unwrap());

    let gate = transport.gate_next_connect();
    state.send_pending_as_zip();
    wait_until(
        || {
            state.poll();
            !state.send.busy
        },
        "批量打包未结束",
    );
    state.poll();

    let jobs = backend.jobs();
    assert_eq!(jobs.len(), 1, "批量 zip 必须只产生一个任务");
    let job = jobs[0].clone();
    assert!(job.item.produced, "自产 zip 必须标记 produced");
    assert!(
        job.item.display_name.starts_with("待发送内容-") && job.item.display_name.ends_with(".zip"),
        "默认文件名应带时间戳：{}",
        job.item.display_name
    );
    assert_ne!(job.item.display_name, "待发送内容.zip");
    let bt_core::SendSource::File(payload) = &job.item.source else {
        panic!("批量 zip 任务应携带文件来源");
    };
    assert!(payload.starts_with(&paths.pending_dir), "产物应位于 pending");
    assert!(payload.is_file(), "产物应存在：{}", payload.display());
    assert_eq!(Some(std::fs::metadata(payload).unwrap().len()), job.item.total_bytes);
    assert!(
        state.zip_payloads.get(&job.id).is_some_and(|path| path == payload),
        "zip_payloads 必须登记该 JobId"
    );
    assert!(state.send.items.is_empty(), "入队后待发送列表应清空");
    let notice = state.notice.as_ref().expect("成功提示").text.clone();
    assert!(notice.contains("已打包 3 项为 zip 并加入队列"), "{notice}");
    assert_eq!(
        zip_entry_names(&std::fs::read(payload).unwrap()),
        vec!["one.txt", "two.txt", "folder/sub/three.txt"]
    );

    state.cancel_job(job.id);
    gate.release();
    wait_until(
        || {
            state.poll();
            backend
                .jobs()
                .iter()
                .any(|snapshot| snapshot.id == job.id && snapshot.state == JobState::Canceled)
        },
        "批量 zip 任务未进入取消终态",
    );
    state.poll();
    state.backend().shutdown();
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn custom_batch_zip_name_is_used_for_all_listed_files() {
    let root = temp_root("custom-batch-zip");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let paths = AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let inputs = root.join("inputs");
    std::fs::create_dir_all(&inputs).unwrap();
    std::fs::write(inputs.join("first.txt"), b"first").unwrap();
    std::fs::write(inputs.join("second.txt"), b"second").unwrap();

    let transport = Arc::new(MockTransport::new(Vec::new()));
    let backend: SharedBackend = Arc::new(
        bt_app::RealBackend::open_with_transport_options(paths.clone(), Some(transport.clone()), false).unwrap(),
    );
    let config = backend.config();
    let mut state = UiState::new(
        backend.clone(),
        Some(root.clone()),
        Some(paths.clone()),
        config,
        bt_platform::SendRequest::default(),
    );
    state.add_files(vec![inputs.join("first.txt"), inputs.join("second.txt")]);
    state.send.selected_device = Some(bt_core::DeviceId::parse("AA:BB:CC:00:00:32").unwrap());
    state.send.batch_zip_name = "  项目交付  ".to_string();

    let gate = transport.gate_next_connect();
    state.send_pending_as_zip();
    wait_until(
        || {
            state.poll();
            !state.send.busy
        },
        "自定义名称批量打包未结束",
    );
    state.poll();

    let jobs = backend.jobs();
    assert_eq!(jobs.len(), 1, "自定义名称批量 zip 应只产生一个任务");
    let job = jobs[0].clone();
    assert_eq!(job.item.display_name, "项目交付.zip");
    let bt_core::SendSource::File(payload) = &job.item.source else {
        panic!("批量 zip 任务应携带文件来源");
    };
    assert_eq!(
        zip_entry_names(&std::fs::read(payload).unwrap()),
        vec!["first.txt", "second.txt"],
        "自定义压缩包名不得改变待发送列表的归档内容"
    );
    assert!(state.send.items.is_empty(), "入队后待发送列表应清空");
    assert!(state.send.batch_zip_name.is_empty(), "成功后应恢复默认名称输入");

    state.cancel_job(job.id);
    gate.release();
    wait_until(
        || {
            state.poll();
            backend
                .jobs()
                .iter()
                .any(|snapshot| snapshot.id == job.id && snapshot.state == JobState::Canceled)
        },
        "自定义名称批量 zip 任务未进入取消终态",
    );
    state.poll();
    state.backend().shutdown();
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn real_backend_preserves_zip_suffix_for_reserved_and_existing_extension_names() {
    let root = temp_root("reserved-batch-zip");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let paths = AppPaths::under(&root);
    paths.create_dirs().unwrap();
    let inputs = root.join("inputs");
    std::fs::create_dir_all(&inputs).unwrap();
    let first = inputs.join("first.txt");
    let second = inputs.join("second.txt");
    std::fs::write(&first, b"first").unwrap();
    std::fs::write(&second, b"second").unwrap();

    let transport = Arc::new(MockTransport::new(Vec::new()));
    let backend: SharedBackend = Arc::new(
        bt_app::RealBackend::open_with_transport_options(paths.clone(), Some(transport.clone()), false).unwrap(),
    );
    let config = backend.config();
    let mut state = UiState::new(
        backend.clone(),
        Some(root.clone()),
        Some(paths.clone()),
        config,
        bt_platform::SendRequest::default(),
    );
    let device = bt_core::DeviceId::parse("AA:BB:CC:00:00:33").unwrap();

    for (input, expected) in [
        ("CON.zip", "CON_.zip"),
        ("COM1.report", "COM1_.report.zip"),
        ("FOO.ZIP", "FOO.zip"),
    ] {
        state.add_files(vec![first.clone(), second.clone()]);
        state.send.selected_device = Some(device);
        state.send.batch_zip_name = input.to_string();
        let existing: Vec<_> = backend.jobs().into_iter().map(|job| job.id).collect();
        let gate = transport.gate_next_connect();
        state.send_pending_as_zip();
        wait_until(
            || {
                state.poll();
                !state.send.busy
            },
            "保留名称批量打包未结束",
        );
        state.poll();

        let jobs = backend.jobs();
        let job = jobs
            .iter()
            .find(|job| !existing.contains(&job.id))
            .cloned()
            .unwrap_or_else(|| panic!("输入 {input} 后未产生新任务"));
        assert_eq!(job.item.display_name, expected, "输入 {input}");
        assert!(job.item.display_name.ends_with(".zip"), "{}", job.item.display_name);
        assert!(job.item.produced, "{}", job.item.display_name);
        let bt_core::SendSource::File(payload) = &job.item.source else {
            panic!("批量 zip 任务应携带文件来源");
        };
        assert_eq!(
            zip_entry_names(&std::fs::read(payload).unwrap()),
            vec!["first.txt", "second.txt"],
            "输入 {input} 时归档内容应完整"
        );
        assert!(state.send.batch_zip_name.is_empty(), "输入 {input} 成功后应清空");

        state.cancel_job(job.id);
        gate.release();
        wait_until(
            || {
                state.poll();
                backend
                    .jobs()
                    .iter()
                    .any(|snapshot| snapshot.id == job.id && snapshot.state == JobState::Canceled)
            },
            "保留名称批量 zip 任务未进入取消终态",
        );
        state.poll();
    }

    state.backend().shutdown();
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}
