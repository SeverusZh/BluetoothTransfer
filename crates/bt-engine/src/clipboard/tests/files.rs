use std::sync::atomic::{AtomicBool, Ordering};

use bt_api::clipboard::Kind;
use bt_core::BtErrorKind;

use super::super::files::{FileStamp, MAX_FILES};
use super::super::wire::{ABORT_PROTOCOL, CHUNK_SIZE, REJECT_INVALID};
use super::*;

#[test]
fn files_round_trip_streams_multi_file_preserves_cache_and_permissions() {
    let dir = TestDir::new("files");
    let cache = dir.cache();
    fs::write(cache.join("keep.txt"), b"old").unwrap();
    let source_dir = dir.source_dir();
    let first = vec![b'h', b'e', b'l', b'l', b'o'];
    let second = vec![7u8; CHUNK_SIZE];
    let third: Vec<u8> = (0..CHUNK_SIZE + 1).map(|index| (index % 251) as u8).collect();
    let fourth = b"new".to_vec();
    let paths = vec![
        write_source(&source_dir.join("一.txt"), &first),
        write_source(&source_dir.join("b.bin"), &second),
        write_source(&source_dir.join("c.bin"), &third),
        write_source(&source_dir.join("keep.txt"), &fourth),
    ];
    let expected = [first.clone(), second.clone(), third.clone(), fourth.clone()];
    let total = expected.iter().map(|bytes| bytes.len() as u64).sum::<u64>();
    let item = Content::Files(paths.clone());
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &cache, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert_eq!(outcome.applied.len(), 1);
    let Content::Files(received) = &outcome.applied[0] else {
        panic!("接收内容应为文件列表");
    };
    let names: Vec<&str> = received
        .iter()
        .map(|path| path.file_name().and_then(|name| name.to_str()).unwrap())
        .collect();
    assert_eq!(names, vec!["一.txt", "b.bin", "c.bin", "keep.txt"]);
    let batch = received[0].parent().unwrap();
    assert!(received.iter().all(|path| path.parent() == Some(batch)));
    assert_eq!(batch.parent(), Some(cache.as_path()));
    assert!(batch
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap()
        .starts_with("clip-"));
    assert!(batch.is_dir());
    for (path, bytes) in received.iter().zip(expected.iter()) {
        assert_eq!(&fs::read(path).unwrap(), bytes);
    }
    assert_eq!(fs::read(cache.join("keep.txt")).unwrap(), b"old");
    assert_eq!(fs::read(&paths[3]).unwrap(), b"new");
    assert!(paths.iter().all(|path| path.exists()));
    assert_eq!(
        outcome.send_events.last(),
        Some(&ShareEvent::Completed {
            sending: true,
            kind: Kind::Files,
            size: total
        })
    );
    assert_eq!(
        outcome.recv_events.last(),
        Some(&ShareEvent::Completed {
            sending: false,
            kind: Kind::Files,
            size: total
        })
    );
    let last_sent_bytes = outcome
        .send_events
        .iter()
        .filter_map(|event| match event {
            ShareEvent::Progress { bytes, .. } => Some(*bytes),
            _ => None,
        })
        .next_back();
    assert_eq!(last_sent_bytes, Some(total));
    assert!(error_texts(&outcome.send_events).is_empty());
    assert!(error_texts(&outcome.recv_events).is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(batch).unwrap().permissions().mode() & 0o777, 0o700);
        for path in received {
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}

#[test]
fn empty_files_and_all_empty_batches_are_supported() {
    let dir = TestDir::new("empty-files");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let empty_a = write_source(&source_dir.join("empty.txt"), b"");
    let empty_b = write_source(&source_dir.join("空.bin"), b"");
    let all_empty = Content::Files(vec![empty_a.clone(), empty_b.clone()]);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &cache, Some(&all_empty), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    let Content::Files(received) = &outcome.applied[0] else {
        panic!("接收内容应为文件列表");
    };
    assert_eq!(received.len(), 2);
    let names: Vec<&str> = received
        .iter()
        .map(|path| path.file_name().and_then(|name| name.to_str()).unwrap())
        .collect();
    assert_eq!(names, vec!["empty.txt", "空.bin"]);
    assert!(received.iter().all(|path| fs::metadata(path).unwrap().len() == 0));
    assert_eq!(
        outcome.send_events,
        vec![ShareEvent::Completed {
            sending: true,
            kind: Kind::Files,
            size: 0
        }]
    );
    assert_eq!(
        outcome.recv_events,
        vec![ShareEvent::Completed {
            sending: false,
            kind: Kind::Files,
            size: 0
        }]
    );

    let data = write_source(&source_dir.join("data.bin"), b"abc");
    let mixed = Content::Files(vec![empty_a, data]);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &cache, Some(&mixed), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    let Content::Files(received) = &outcome.applied[0] else {
        panic!("接收内容应为文件列表");
    };
    assert_eq!(fs::read(&received[0]).unwrap(), b"");
    assert_eq!(fs::read(&received[1]).unwrap(), b"abc");
    assert_eq!(
        outcome.send_events.last(),
        Some(&ShareEvent::Completed {
            sending: true,
            kind: Kind::Files,
            size: 3
        })
    );
}

#[test]
fn same_basename_files_are_safely_renamed_before_sending() {
    let dir = TestDir::new("rename");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let one_dir = source_dir.join("one");
    let two_dir = source_dir.join("two");
    let three_dir = source_dir.join("three");
    fs::create_dir_all(&one_dir).unwrap();
    fs::create_dir_all(&two_dir).unwrap();
    fs::create_dir_all(&three_dir).unwrap();
    let first = write_source(&one_dir.join("note.txt"), b"one");
    let second = write_source(&two_dir.join("note.txt"), b"two");
    let third = write_source(&three_dir.join("note (2).txt"), b"three");
    let item = Content::Files(vec![first, second, third]);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &cache, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(error_texts(&outcome.send_events).is_empty());
    let Content::Files(received) = &outcome.applied[0] else {
        panic!("接收内容应为文件列表");
    };
    assert_eq!(received.len(), 3);
    let names: Vec<String> = received
        .iter()
        .map(|path| path.file_name().and_then(|name| name.to_str()).unwrap().to_string())
        .collect();
    assert_eq!(names[0], "note.txt");
    let mut lowered: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
    lowered.sort();
    lowered.dedup();
    assert_eq!(lowered.len(), 3);
    assert_eq!(fs::read(&received[0]).unwrap(), b"one");
    assert_eq!(fs::read(&received[1]).unwrap(), b"two");
    assert_eq!(fs::read(&received[2]).unwrap(), b"three");
}

#[test]
fn file_count_limit_is_enforced_and_maximum_batch_round_trips() {
    let dir = TestDir::new("count");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let mut paths = Vec::new();
    for index in 0..MAX_FILES {
        let path = source_dir.join(format!("f{index:03}.txt"));
        fs::write(&path, [index as u8]).unwrap();
        paths.push(path);
    }
    let item = Content::Files(paths);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &cache, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    let Content::Files(received) = &outcome.applied[0] else {
        panic!("接收内容应为文件列表");
    };
    assert_eq!(received.len(), MAX_FILES);
    for (index, path) in received.iter().enumerate() {
        assert_eq!(fs::read(path).unwrap(), vec![index as u8]);
    }
    assert_eq!(
        outcome.send_events.last(),
        Some(&ShareEvent::Completed {
            sending: true,
            kind: Kind::Files,
            size: MAX_FILES as u64
        })
    );

    let too_many = vec![received[0].clone(); MAX_FILES + 1];
    let over = Content::Files(too_many);
    let run = run_send(&settings(1, 1), Vec::new(), Some(&over));
    assert!(run.result.is_ok());
    assert_eq!(
        run.outbound,
        vec![WireFrame {
            kind: WireKind::Empty,
            payload: Vec::new()
        }]
    );
    assert_eq!(
        run.events,
        vec![ShareEvent::TooManyFiles {
            count: MAX_FILES + 1,
            limit: MAX_FILES
        }]
    );

    let empty = Content::Files(Vec::new());
    let run = run_send(&settings(1, 1), Vec::new(), Some(&empty));
    assert!(run.result.is_ok());
    assert_eq!(run.outbound[0].kind, WireKind::Empty);
    assert_eq!(run.events, vec![ShareEvent::Error("文件列表为空".to_string())]);
}

#[test]
fn sender_local_invalid_sources_emit_safe_errors_and_empty_round() {
    let dir = TestDir::new("invalid-source");
    let settings = settings(1, 1);
    let source_dir = dir.source_dir();
    let empty = write_source(&source_dir.join("empty.txt"), b"");
    let folder = source_dir.join("folder");
    fs::create_dir_all(&folder).unwrap();
    let missing = source_dir.join("missing.txt");

    let cases: Vec<(Content, &'static str, String)> = vec![
        (Content::Files(vec![folder]), "仅支持普通文件", "folder".to_string()),
        (Content::Files(vec![missing]), "源文件不可用", "missing.txt".to_string()),
    ];
    #[cfg(unix)]
    let cases = {
        let mut cases = cases;
        let good = write_source(&source_dir.join("good.txt"), b"ok");
        let link = source_dir.join("link.txt");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        cases.push((Content::Files(vec![link]), "不支持符号链接", "link.txt".to_string()));
        let colon = write_source(&source_dir.join("bad:name.txt"), b"x");
        cases.push((
            Content::Files(vec![colon]),
            "文件名包含非法字符",
            "bad:name.txt".to_string(),
        ));
        let device = write_source(&source_dir.join("CON"), b"x");
        cases.push((
            Content::Files(vec![device]),
            "文件名为系统保留设备名",
            "CON".to_string(),
        ));
        cases
    };
    for (item, expected, forbidden) in cases {
        let run = run_send(&settings, Vec::new(), Some(&item));
        assert!(run.result.is_ok());
        assert_eq!(
            run.outbound,
            vec![WireFrame {
                kind: WireKind::Empty,
                payload: Vec::new()
            }]
        );
        let messages = error_texts(&run.events);
        assert_eq!(messages, vec![expected]);
        assert!(!messages[0].contains(&forbidden));
    }
    let single = Content::Files(vec![empty]);
    let run = run_duplex(&settings, &settings, &dir.cache(), Some(&single), |_| Ok(()));
    assert!(run.send.is_ok());
    assert!(run.receive.is_ok());
    assert!(error_texts(&run.send_events).is_empty());
}

fn manifest_rejection_case(cache: &Path, offer_total: u64, offer_count: u32, manifest: Vec<u8>, forbidden: &str) {
    let st = settings(1, 1);
    let inbound = encode_all(&[
        (WireKind::Offer, offer_payload(1, offer_total, offer_count)),
        (WireKind::Manifest, manifest),
    ]);
    let run = run_receive(&st, cache, inbound);
    assert!(run.result.is_ok(), "接收应拒绝清单并保持连接: {:?}", run.result);
    assert!(run.applied.is_empty());
    assert_eq!(
        run.outbound,
        vec![
            WireFrame {
                kind: WireKind::Allow,
                payload: Vec::new()
            },
            WireFrame {
                kind: WireKind::Reject,
                payload: vec![REJECT_INVALID]
            }
        ]
    );
    let messages = error_texts(&run.events);
    assert!(!messages.is_empty());
    for message in messages {
        assert!(!message.contains(forbidden), "错误事件不能泄露名称或路径: {message}");
    }
    assert!(clip_dirs(cache).is_empty());
    assert!(fs::read_dir(cache).unwrap().next().is_none());
}

#[test]
fn receiver_rejects_unsafe_duplicate_and_mismatched_manifests() {
    let dir = TestDir::new("manifest-reject");
    let cache = dir.cache();
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"../evil", 3)]), "../evil");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"dir/file", 3)]), "dir/file");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"dir\\file", 3)]), "dir\\file");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"C:evil", 3)]), "C:evil");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"/etc/passwd", 3)]), "/etc/passwd");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b".", 3)]), ".");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"..", 3)]), "..");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"name.", 3)]), "name.");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"name ", 3)]), "name ");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"bad\nname", 3)]), "bad\nname");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"bad:name", 3)]), "bad:name");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"bad*name", 3)]), "bad*name");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"bad?name", 3)]), "bad?name");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"bad\"name", 3)]), "bad\"name");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"<bad", 3)]), "<bad");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"bad>", 3)]), "bad>");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"bad|", 3)]), "bad|");
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"", 3)]), "secret-token");
    for reserved in ["CON", "con.txt", "NUL", "COM1", "LPT9", "aux.dat", "PRN", "CLOCK$"] {
        manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(reserved.as_bytes(), 3)]), reserved);
    }
    let long_name = vec![b'a'; 256];
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(&long_name, 3)]), "aaaa");
    let mut malicious_len = 1u32.to_le_bytes().to_vec();
    malicious_len.extend_from_slice(&300u16.to_le_bytes());
    malicious_len.extend_from_slice(b"abc");
    manifest_rejection_case(&cache, 3, 1, malicious_len, "abc");
    manifest_rejection_case(&cache, 4, 2, manifest_payload(&[(b"a.txt", 2), (b"A.TXT", 2)]), "A.TXT");
    manifest_rejection_case(&cache, 5, 1, manifest_payload(&[(b"a.txt", 4)]), "a.txt");
    manifest_rejection_case(
        &cache,
        10,
        2,
        manifest_payload(&[(b"a", u64::MAX), (b"b", 1)]),
        "secret",
    );
    manifest_rejection_case(&cache, 3, 1, manifest_payload(&[(b"a", 1), (b"b", 2)]), "secret");
    manifest_rejection_case(&cache, 3, 1, u32::MAX.to_le_bytes().to_vec(), "secret");
}

#[test]
fn malformed_manifests_and_file_streams_cleanup_only_local_batch() {
    let dir = TestDir::new("malformed-manifest");
    let cache = dir.cache();
    let st = settings(1, 1);
    let mut invalid_utf8 = 1u32.to_le_bytes().to_vec();
    invalid_utf8.extend_from_slice(&2u16.to_le_bytes());
    invalid_utf8.extend_from_slice(&[0xff, 0xfe]);
    invalid_utf8.extend_from_slice(&1u64.to_le_bytes());
    let mut truncated_name = 1u32.to_le_bytes().to_vec();
    truncated_name.extend_from_slice(&200u16.to_le_bytes());
    truncated_name.extend_from_slice(&[b'a'; 5]);
    let mut trailing = 1u32.to_le_bytes().to_vec();
    trailing.extend_from_slice(&1u16.to_le_bytes());
    trailing.push(b'a');
    trailing.extend_from_slice(&1u64.to_le_bytes());
    trailing.push(9);
    let manifest_cases = vec![
        encode_all(&[
            (WireKind::Offer, offer_payload(1, 1, 1)),
            (WireKind::Manifest, invalid_utf8),
        ]),
        encode_all(&[
            (WireKind::Offer, offer_payload(1, 3, 1)),
            (WireKind::Manifest, truncated_name),
        ]),
        encode_all(&[
            (WireKind::Offer, offer_payload(1, 1, 1)),
            (WireKind::Manifest, trailing),
        ]),
        encode_all(&[
            (WireKind::Offer, offer_payload(1, 1, 1)),
            (WireKind::Manifest, vec![1, 0]),
        ]),
    ];
    for inbound in manifest_cases {
        let run = run_receive(&st, &cache, inbound);
        assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Protocol);
        assert!(run.applied.is_empty());
        assert_eq!(run.outbound.len(), 2);
        assert_eq!(run.outbound[0].kind, WireKind::Allow);
        assert_eq!(
            run.outbound[1],
            WireFrame {
                kind: WireKind::Abort,
                payload: vec![ABORT_PROTOCOL]
            }
        );
        assert!(run.events.is_empty());
    }
    assert!(fs::read_dir(&cache).unwrap().next().is_none());

    let text_cases = vec![
        encode_all(&[
            (WireKind::Offer, offer_payload(0, 2, 0)),
            (WireKind::Data, vec![1, 2, 3]),
            (WireKind::End, 3u64.to_le_bytes().to_vec()),
        ]),
        encode_all(&[
            (WireKind::Offer, offer_payload(0, 2, 0)),
            (WireKind::Data, vec![0xff, 0xfe]),
            (WireKind::End, 2u64.to_le_bytes().to_vec()),
        ]),
        encode_all(&[
            (WireKind::Offer, offer_payload(0, 2, 0)),
            (WireKind::Data, b"ab".to_vec()),
            (WireKind::End, 3u64.to_le_bytes().to_vec()),
        ]),
        encode_all(&[
            (WireKind::Offer, offer_payload(0, 1, 0)),
            (WireKind::Manifest, manifest_payload(&[(b"a", 1)])),
        ]),
        encode_all(&[
            (WireKind::Offer, offer_payload(0, 0, 0)),
            (WireKind::Data, Vec::new()),
            (WireKind::End, 0u64.to_le_bytes().to_vec()),
        ]),
    ];
    for inbound in text_cases {
        let run = run_receive(&st, &cache, inbound);
        assert_eq!(run.result.unwrap_err().kind(), BtErrorKind::Protocol);
        assert!(run.applied.is_empty());
        assert_eq!(run.outbound.len(), 2);
        assert_eq!(run.outbound[0].kind, WireKind::Allow);
        assert_eq!(
            run.outbound[1],
            WireFrame {
                kind: WireKind::Abort,
                payload: vec![ABORT_PROTOCOL]
            }
        );
    }

    fs::write(cache.join("keep.txt"), b"old").unwrap();
    fs::create_dir(cache.join("clip-old-batch")).unwrap();
    fs::write(cache.join("clip-old-batch").join("outer.txt"), b"outer").unwrap();
    let file_cases = vec![
        (
            encode_all(&[
                (WireKind::Offer, offer_payload(1, 4, 1)),
                (WireKind::Manifest, manifest_payload(&[(b"a.bin", 4)])),
                (WireKind::Data, vec![1, 2, 3, 4, 5]),
            ]),
            BtErrorKind::Protocol,
        ),
        (
            encode_all(&[
                (WireKind::Offer, offer_payload(1, 4, 1)),
                (WireKind::Manifest, manifest_payload(&[(b"a.bin", 4)])),
                (WireKind::Data, vec![1, 2, 3, 4]),
                (WireKind::End, 3u64.to_le_bytes().to_vec()),
            ]),
            BtErrorKind::Protocol,
        ),
        (
            encode_all(&[
                (WireKind::Offer, offer_payload(1, 4, 1)),
                (WireKind::Manifest, manifest_payload(&[(b"a.bin", 4)])),
                (WireKind::End, 4u64.to_le_bytes().to_vec()),
            ]),
            BtErrorKind::Protocol,
        ),
        (
            encode_all(&[
                (WireKind::Offer, offer_payload(1, 1, 1)),
                (WireKind::Manifest, manifest_payload(&[(b"a.bin", 1)])),
                (WireKind::Data, Vec::new()),
            ]),
            BtErrorKind::Protocol,
        ),
        (
            encode_all(&[
                (WireKind::Offer, offer_payload(1, 4, 1)),
                (WireKind::Manifest, manifest_payload(&[(b"a.bin", 4)])),
                (WireKind::Data, vec![1, 2]),
            ]),
            BtErrorKind::Io,
        ),
    ];
    for (inbound, expected) in file_cases {
        let run = run_receive(&st, &cache, inbound);
        assert_eq!(run.result.unwrap_err().kind(), expected);
        assert!(run.applied.is_empty());
        let mut names: Vec<String> = fs::read_dir(&cache)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["clip-old-batch".to_string(), "keep.txt".to_string()]);
        assert_eq!(fs::read(cache.join("keep.txt")).unwrap(), b"old");
        assert_eq!(
            fs::read(cache.join("clip-old-batch").join("outer.txt")).unwrap(),
            b"outer"
        );
        assert_eq!(run.outbound[0].kind, WireKind::Allow);
        assert_eq!(run.outbound[1].kind, WireKind::ManifestOk);
    }
}

#[test]
fn receiver_apply_error_keeps_connection_and_cleans_files() {
    let dir = TestDir::new("apply-error");
    let cache = dir.cache();
    fs::write(cache.join("keep.txt"), b"old").unwrap();
    let source_dir = dir.source_dir();
    let item = Content::Files(vec![write_source(&source_dir.join("a.txt"), b"abc")]);
    let st = settings(1, 1);
    let outcome = run_duplex(&st, &st, &cache, Some(&item), |_| {
        Err(BtError::busy("无法覆盖 /secret/path/a.txt"))
    });
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(outcome.applied.is_empty());
    assert!(!completed(&outcome.send_events, true));
    assert!(!completed(&outcome.recv_events, false));
    assert_eq!(error_texts(&outcome.send_events), vec!["对端写入剪贴板失败"]);
    assert_eq!(error_texts(&outcome.recv_events), vec!["剪贴板更新冲突"]);
    for message in error_texts(&outcome.recv_events) {
        assert!(!message.contains("/secret"));
        assert!(!message.contains("a.txt"));
    }
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);
    assert_eq!(fs::read(cache.join("keep.txt")).unwrap(), b"old");
    assert!(clip_dirs(&cache).is_empty(), "写前确定未发布的失败批次必须清理");

    let outcome = run_duplex(&st, &st, &cache, Some(&item), |_| {
        Err(BtError::busy("剪贴板占用复核失败").with_maybe_applied())
    });
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert_eq!(error_texts(&outcome.send_events), vec!["对端写入剪贴板失败"]);
    assert_eq!(error_texts(&outcome.recv_events), vec!["剪贴板写入后复核失败"]);
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 2);
    assert_eq!(fs::read(cache.join("keep.txt")).unwrap(), b"old");
    let batches = clip_dirs(&cache);
    assert_eq!(batches.len(), 1, "写入已提交但复核失败的批次必须保留");
    assert_eq!(fs::read(batches[0].join("a.txt")).unwrap(), b"abc");

    let outcome = run_duplex(&st, &st, &cache, Some(&item), |_| Err(BtError::canceled("会话取消")));
    assert_eq!(outcome.send.unwrap_err().kind(), BtErrorKind::Canceled);
    assert_eq!(outcome.receive.unwrap_err().kind(), BtErrorKind::Canceled);
    assert!(outcome.applied.is_empty());
    assert!(!completed(&outcome.send_events, true));
    assert!(!completed(&outcome.recv_events, false));
    assert!(error_texts(&outcome.send_events).is_empty());
    assert!(error_texts(&outcome.recv_events).is_empty());
    assert_eq!(fs::read_dir(&cache).unwrap().count(), 2);
    assert_eq!(clip_dirs(&cache).len(), 1, "取消前未发布且仅新增空批次时保持既有缓存");

    let text = Content::Text("secret-body".into());
    let outcome = run_duplex(&st, &st, &cache, Some(&text), |_| {
        Err(BtError::storage("写入失败 /secret/path"))
    });
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(outcome.applied.is_empty());
    assert_eq!(error_texts(&outcome.recv_events), vec!["剪贴板写入失败"]);
    assert_eq!(error_texts(&outcome.send_events), vec!["对端写入剪贴板失败"]);
    for message in error_texts(&outcome.recv_events) {
        assert!(!message.contains("secret-body"));
        assert!(!message.contains("/secret"));
    }
}

#[test]
fn receiver_storage_failure_rejects_and_keeps_protocol() {
    let dir = TestDir::new("storage");
    let blocker = dir.path().join("cache-blocker");
    fs::write(&blocker, b"block").unwrap();
    let source_dir = dir.source_dir();
    let item = Content::Files(vec![write_source(&source_dir.join("a.bin"), b"abc")]);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &blocker, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(outcome.applied.is_empty());
    assert!(!completed(&outcome.send_events, true));
    assert_eq!(error_texts(&outcome.recv_events), vec!["缓存目录不可用"]);
    assert_eq!(error_texts(&outcome.send_events), vec!["对端缓存不可用"]);
    assert_eq!(fs::read(&blocker).unwrap(), b"block");
}

#[test]
fn file_total_limit_boundary_and_local_rejection() {
    let dir = TestDir::new("file-limit");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let limit = 1024 * 1024u64;
    let first = write_source(&source_dir.join("a.bin"), &vec![1u8; 600_000]);
    let second = write_source(&source_dir.join("b.bin"), &vec![2u8; (limit - 600_000) as usize]);
    let item = Content::Files(vec![first.clone(), second]);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &cache, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert_eq!(
        outcome.send_events.last(),
        Some(&ShareEvent::Completed {
            sending: true,
            kind: Kind::Files,
            size: limit
        })
    );
    let Content::Files(received) = &outcome.applied[0] else {
        panic!("接收内容应为文件列表");
    };
    let stored: u64 = received.iter().map(|path| fs::metadata(path).unwrap().len()).sum();
    assert_eq!(stored, limit);
    let over_file = write_source(&source_dir.join("over.bin"), &vec![9u8; (limit - 600_000 + 1) as usize]);
    let over_item = Content::Files(vec![first, over_file]);
    let run = run_send(&settings(1, 1), Vec::new(), Some(&over_item));
    assert!(run.result.is_ok());
    assert_eq!(
        run.outbound,
        vec![WireFrame {
            kind: WireKind::Empty,
            payload: Vec::new()
        }]
    );
    assert_eq!(
        run.events,
        vec![ShareEvent::TooLarge {
            sending: true,
            kind: Kind::Files,
            size: limit + 1,
            limit,
            remote: false
        }]
    );
}

#[cfg(unix)]
#[test]
fn fresh_cache_is_private_and_symlink_cache_is_rejected() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TestDir::new("cache-perm");
    let fresh = dir.path().join("fresh-cache");
    let source_dir = dir.source_dir();
    let item = Content::Files(vec![write_source(&source_dir.join("a.txt"), b"abc")]);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &fresh, Some(&item), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert_eq!(fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o700);
    let Content::Files(received) = &outcome.applied[0] else {
        panic!("接收内容应为文件列表");
    };
    assert_eq!(
        fs::metadata(received[0].parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let target = dir.path().join("user-cache");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    let link = dir.path().join("cache-link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let second = Content::Files(vec![write_source(&source_dir.join("b.txt"), b"xyz")]);
    let outcome = run_duplex(&settings(1, 1), &settings(1, 1), &link, Some(&second), |_| Ok(()));
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(outcome.applied.is_empty());
    assert_eq!(error_texts(&outcome.recv_events), vec!["缓存目录不可用"]);
    assert_eq!(error_texts(&outcome.send_events), vec!["对端缓存不可用"]);
    assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn too_many_files_notifies_even_when_total_size_also_exceeds_limit() {
    let dir = TestDir::new("too-many-size");
    let cache = dir.cache();
    let source_dir = dir.source_dir();
    let big = write_source(&source_dir.join("big.bin"), &vec![1u8; 1024 * 1024 + 1]);
    let paths = vec![big; MAX_FILES + 1];
    let run = run_send(&settings(1, 1), Vec::new(), Some(&Content::Files(paths)));
    assert!(run.result.is_ok());
    assert_eq!(
        run.outbound,
        vec![WireFrame {
            kind: WireKind::Empty,
            payload: Vec::new()
        }]
    );
    assert_eq!(
        run.events,
        vec![ShareEvent::TooManyFiles {
            count: MAX_FILES + 1,
            limit: MAX_FILES
        }]
    );
    assert!(clip_dirs(&cache).is_empty());
}

#[test]
fn file_stamp_compares_modified_and_falls_back_to_size() {
    use std::time::{Duration, UNIX_EPOCH};
    let base = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let stamp = FileStamp {
        size: 10,
        modified: Some(base),
    };
    assert!(stamp.matches_values(10, Some(base)));
    assert!(!stamp.matches_values(10, Some(base + Duration::from_secs(1))));
    assert!(!stamp.matches_values(11, Some(base)));
    assert!(stamp.matches_values(10, None));
    let no_time = FileStamp {
        size: 10,
        modified: None,
    };
    assert!(no_time.matches_values(10, Some(base)));
    assert!(no_time.matches_values(10, None));
    assert!(!no_time.matches_values(11, None));
}

fn run_duplex_hooked<F>(settings: &ClipboardSettings, cache: &Path, item: &Content, hook: F) -> RoundOutcome
where
    F: Fn(&ShareEvent) + Send,
{
    let (mut sender, mut receiver) = pipe_pair();
    let send_events = Arc::new(Mutex::new(Vec::new()));
    let recv_events = Arc::new(Mutex::new(Vec::new()));
    let applied = Arc::new(Mutex::new(Vec::new()));
    let recv_sink = recv_events.clone();
    let applied_sink = applied.clone();
    let send_sink = send_events.clone();
    let cache_ref: &Path = cache;
    let (send_result, receive_result) = thread::scope(|scope| {
        let recv_handle = scope.spawn(move || {
            let emit = |event: ShareEvent| {
                if let Ok(mut list) = recv_sink.lock() {
                    list.push(event);
                }
            };
            let active = || true;
            let transfer = Transfer {
                settings,
                cache: cache_ref,
                active: &active,
                emit: &emit,
            };
            let mut wrapper = |content: Content| {
                if let Ok(mut list) = applied_sink.lock() {
                    list.push(content);
                }
                Ok(())
            };
            transfer.receive(&mut receiver, &mut wrapper)
        });
        let emit = move |event: ShareEvent| {
            hook(&event);
            if let Ok(mut list) = send_sink.lock() {
                list.push(event);
            }
        };
        let active = || true;
        let transfer = Transfer {
            settings,
            cache: cache_ref,
            active: &active,
            emit: &emit,
        };
        let send_result = transfer.send(&mut sender, Some(item), &|| true);
        let receive_result = match recv_handle.join() {
            Ok(result) => result,
            Err(_) => panic!("receiver thread panicked"),
        };
        (send_result, receive_result)
    });
    RoundOutcome {
        send: send_result,
        receive: receive_result,
        applied: applied.lock().map(|list| list.clone()).unwrap_or_default(),
        send_events: send_events.lock().map(|list| list.clone()).unwrap_or_default(),
        recv_events: recv_events.lock().map(|list| list.clone()).unwrap_or_default(),
    }
}

fn assert_source_change_aborted(outcome: &RoundOutcome, cache: &Path) {
    assert!(outcome.send.is_ok());
    assert!(outcome.receive.is_ok());
    assert!(outcome.applied.is_empty());
    assert_eq!(error_texts(&outcome.send_events), vec!["源文件已变化"]);
    assert!(!completed(&outcome.send_events, true));
    assert_eq!(error_texts(&outcome.recv_events), vec!["对端中止传输"]);
    assert!(!completed(&outcome.recv_events, false));
    assert_eq!(fs::read(cache.join("keep.txt")).unwrap(), b"old");
    assert!(clip_dirs(cache).is_empty());
}

#[test]
fn same_length_rewrite_during_send_aborts_whole_batch() {
    let dir = TestDir::new("rewrite");
    let cache = dir.cache();
    fs::write(cache.join("keep.txt"), b"old").unwrap();
    let source_dir = dir.source_dir();
    let path = write_source(&source_dir.join("data.bin"), &vec![1u8; CHUNK_SIZE * 2]);
    let item = Content::Files(vec![path.clone()]);
    let fired = Arc::new(AtomicBool::new(false));
    let flag = fired.clone();
    let target = path.clone();
    let outcome = run_duplex_hooked(&settings(1, 1), &cache, &item, move |event| {
        if matches!(event, ShareEvent::Progress { sending: true, .. }) && !flag.swap(true, Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(20));
            fs::write(&target, vec![9u8; CHUNK_SIZE * 2]).unwrap();
        }
    });
    assert_source_change_aborted(&outcome, &cache);
}

#[test]
fn growth_during_send_aborts_whole_batch() {
    use std::io::Write;
    let dir = TestDir::new("growth");
    let cache = dir.cache();
    fs::write(cache.join("keep.txt"), b"old").unwrap();
    let source_dir = dir.source_dir();
    let path = write_source(&source_dir.join("grow.bin"), &vec![2u8; CHUNK_SIZE]);
    let item = Content::Files(vec![path.clone()]);
    let fired = Arc::new(AtomicBool::new(false));
    let flag = fired.clone();
    let target = path.clone();
    let outcome = run_duplex_hooked(&settings(1, 1), &cache, &item, move |event| {
        if matches!(event, ShareEvent::Progress { sending: true, .. }) && !flag.swap(true, Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut file = fs::OpenOptions::new().append(true).open(&target).unwrap();
            file.write_all(b"extra").unwrap();
        }
    });
    assert_source_change_aborted(&outcome, &cache);
}

#[test]
fn earlier_file_change_during_later_file_aborts_whole_batch() {
    let dir = TestDir::new("earlier-change");
    let cache = dir.cache();
    fs::write(cache.join("keep.txt"), b"old").unwrap();
    let source_dir = dir.source_dir();
    let first = write_source(&source_dir.join("a.txt"), b"a");
    let second = write_source(&source_dir.join("b.bin"), &vec![3u8; CHUNK_SIZE]);
    let item = Content::Files(vec![first.clone(), second]);
    let fired = Arc::new(AtomicBool::new(false));
    let flag = fired.clone();
    let target = first.clone();
    let outcome = run_duplex_hooked(&settings(1, 1), &cache, &item, move |event| {
        if let ShareEvent::Progress {
            sending: true, bytes, ..
        } = event
        {
            if *bytes > 1 && !flag.swap(true, Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
                fs::write(&target, b"z").unwrap();
            }
        }
    });
    assert_source_change_aborted(&outcome, &cache);
    assert_eq!(fs::read(&first).unwrap(), b"z");
}
