// Copyright 2026 AsterSQL.

// 多文件排序 Writer 的单元测试。
//
// 验证 flush 时按键排序写出、`DuplicateMode::Remove` 丢弃整组重复键，
// 以及 `DuplicateMode::Error` 在关闭时返回重复键错误。
// Writer：内存缓冲 KV，超限或关闭时排序并写入数据文件与统计文件。

const AUTO_RANDOM_PREFIX: &[u8] = b"x\0\0\x01t\x80\0\0\0\0\0\0\x17_r";

fn auto_random_keys(handles: &[u64]) -> Vec<Vec<u8>> {
    handles
        .iter()
        .map(|handle| [AUTO_RANDOM_PREFIX, &handle.to_be_bytes()].concat())
        .collect()
}

fn key_hint_builder() -> super::WriterBuilder {
    let mut builder = super::WriterBuilder::new();
    builder.set_block_size(4096).set_memory_size_limit(4096);
    builder
}

#[test]
fn TestWriterKeyHints() {
    use super::{CondensedLocation, DuplicateMode, MemoryStorage};

    assert_eq!(std::mem::size_of::<CondensedLocation>(), 16);
    assert_eq!(std::mem::align_of::<CondensedLocation>(), 8);

    struct Case {
        name: &'static str,
        keys: Vec<Vec<u8>>,
        prefix: &'static [u8],
        exact: bool,
        mode: DuplicateMode,
    }
    let bytes = |keys: &[&[u8]]| keys.iter().map(|key| key.to_vec()).collect();
    let cases = [
        Case {
            name: "no-common-prefix",
            keys: bytes(&[b"z", b"a", b"m"]),
            prefix: b"",
            exact: true,
            mode: DuplicateMode::Error,
        },
        Case {
            name: "empty-key",
            keys: bytes(&[b"b", b"", b"a"]),
            prefix: b"",
            exact: false,
            mode: DuplicateMode::Error,
        },
        Case {
            name: "short-suffixes-trailing-zero",
            keys: bytes(&[
                b"prefix/x\0",
                b"prefix/x",
                b"prefix/x\0\0",
                b"prefix/x\0\0\0\0\0\0\0\0a",
            ]),
            prefix: b"prefix/x",
            exact: false,
            mode: DuplicateMode::Error,
        },
        Case {
            name: "eight-byte-hint-collisions",
            keys: bytes(&[
                b"prefix/01234567z",
                b"prefix/01234567a",
                b"prefix/z",
                b"prefix/01234567m",
            ]),
            prefix: b"prefix/",
            exact: false,
            mode: DuplicateMode::Error,
        },
        Case {
            name: "auto-random-int-handles",
            keys: auto_random_keys(&[
                0x80400000_05f5e0e4,
                0xffc00000_00000001,
                0x80400000_00000002,
                0xc0000000_00000010,
                0x80400000_000001d5,
            ]),
            prefix: AUTO_RANDOM_PREFIX,
            exact: true,
            mode: DuplicateMode::Error,
        },
        Case {
            name: "exact-hint-duplicates-ignore",
            keys: auto_random_keys(&[
                0x80400000_00000003,
                0x80400000_00000001,
                0x80400000_00000001,
                0xffc00000_00000002,
            ]),
            prefix: AUTO_RANDOM_PREFIX,
            exact: true,
            mode: DuplicateMode::Ignore,
        },
    ];

    for Case {
        name,
        keys,
        prefix,
        exact,
        mode,
    } in cases
    {
        let storage = MemoryStorage::default();
        let mut writer =
            key_hint_builder()
                .set_on_duplicate(mode)
                .build(storage.clone(), "key-hints", name);
        let mut rows: Vec<_> = keys
            .into_iter()
            .map(|key| {
                let value = [b"value:", key.as_slice()].concat();
                (key, value)
            })
            .collect();
        for _ in 0..2 {
            for (key, value) in &rows {
                writer.write_row(key, value).unwrap();
            }
            assert_eq!(writer.common_prefix(), prefix, "{name}");
            assert_eq!(writer.update_key_hints(), exact, "{name}");
            writer.flush(false).unwrap();
            assert!(writer.common_prefix.is_none(), "{name}");
        }
        let expected_size = 2 * rows
            .iter()
            .map(|(k, v)| (k.len() + v.len()) as u64)
            .sum::<u64>();
        let summary = writer.close().unwrap();
        assert_eq!(summary.TotalSize, expected_size, "{name}");
        assert_eq!(writer.written_bytes(), expected_size as i64, "{name}");
        assert_eq!(summary.KVFileCount, 2, "{name}");
        rows.sort();
        let expected: Vec<_> = rows.iter().chain(&rows).cloned().collect();
        assert_eq!(read_writer_rows(&storage, &summary), expected, "{name}");
    }
}

#[test]
fn TestWriterKeyHints_duplicate_modes() {
    use super::{DuplicateMode, Error, MemoryStorage};

    let exact_keys = auto_random_keys(&[0xffc00000_00000009, 0x80400000_00000005]);
    let fallback_keys = [
        b"prefix/01234567z".to_vec(),
        b"prefix/01234567a".to_vec(),
        b"prefix/z".to_vec(),
    ];
    for (name, keys, exact) in [
        ("exact-hint-duplicate-modes", exact_keys.as_slice(), true),
        (
            "fallback-hint-collision-duplicate-modes",
            fallback_keys.as_slice(),
            false,
        ),
    ] {
        let rows: Vec<_> = keys
            .iter()
            .map(|key| (key.clone(), [b"v:", key.as_slice()].concat()))
            .collect();
        let dup = &rows[1];
        for mode in [
            DuplicateMode::Ignore,
            DuplicateMode::Remove,
            DuplicateMode::Record,
            DuplicateMode::Error,
        ] {
            let storage = MemoryStorage::default();
            let mut writer =
                key_hint_builder()
                    .set_on_duplicate(mode)
                    .build(storage.clone(), "dup-hints", name);
            for (key, value) in rows.iter().chain([dup]) {
                writer.write_row(key, value).unwrap();
            }
            let extra_dup = (dup.0.clone(), b"third duplicate".to_vec());
            if mode == DuplicateMode::Record {
                writer.write_row(&extra_dup.0, &extra_dup.1).unwrap();
            }
            assert_eq!(writer.update_key_hints(), exact, "{name} {mode:?}");

            if mode == DuplicateMode::Error {
                let expected = Error::DuplicateKey {
                    key: dup.0.clone(),
                    value: dup.1.clone(),
                };
                assert_eq!(writer.flush(false), Err(expected.clone()));
                assert_eq!(writer.close().unwrap_err(), expected);
                assert!(storage.list().unwrap().is_empty());
                continue;
            }

            let summary = writer.close().unwrap();
            let mut expected = rows.clone();
            if mode == DuplicateMode::Remove {
                expected.retain(|row| row.0 != dup.0);
            } else {
                expected.push(dup.clone());
            }
            expected.sort_by(|left, right| left.0.cmp(&right.0));
            assert_eq!(summary.TotalCnt as usize, expected.len());
            assert_eq!(summary.Min, expected.first().unwrap().0);
            assert_eq!(summary.Max, expected.last().unwrap().0);
            assert_eq!(
                read_writer_rows(&storage, &summary),
                expected,
                "{name} {mode:?}"
            );
            if mode == DuplicateMode::Record {
                assert_eq!(summary.ConflictInfo.Count, 1);
                assert_eq!(summary.ConflictInfo.Files.len(), 1);
                let mut reader = crate::kv_reader::KVReader::from_storage(
                    &storage,
                    &summary.ConflictInfo.Files[0],
                    0,
                    7,
                )
                .unwrap();
                assert_eq!(reader.next_kv().unwrap(), extra_dup);
                assert!(reader.next_kv().unwrap_err().is_eof());
            } else {
                assert_eq!(summary.ConflictInfo, super::ConflictInfo::default());
            }
        }
    }
}

#[test]
fn TestWriterKeyHints_retry_conflict_file_and_oversized_record() {
    use super::{DuplicateMode, MemoryStorage};

    let storage = MemoryStorage::default();
    storage.fail_next_writes_containing("_dup", 3).unwrap();
    let mut builder = key_hint_builder();
    builder
        .set_block_size(32)
        .set_on_duplicate(DuplicateMode::Record);
    let mut writer = builder.build(storage.clone(), "retry-conflicts", "0");
    let long = vec![13; 64];
    writer.write_row(b"prefix/01234567z", &long).unwrap();
    for value in [b"first".as_slice(), b"second", b"third"] {
        writer.write_row(b"prefix/01234567a", value).unwrap();
    }
    writer.write_row(b"prefix/z", b"v").unwrap();
    assert!(writer.flush(false).is_err());
    assert_eq!(writer.written_bytes(), 0);
    assert_eq!(writer.current_sequence, 0);
    assert_eq!(writer.locations.len(), 5);
    assert_eq!(writer.common_prefix(), b"prefix/");

    let summary = writer.close().unwrap();
    assert_eq!(
        (summary.KVFileCount, summary.TotalCnt, summary.Seq),
        (1, 4, 1)
    );
    assert_eq!(summary.ConflictInfo.Count, 1);
    assert_eq!(storage.list().unwrap().len(), 3);
    assert_eq!(
        read_writer_rows(&storage, &summary),
        [
            (b"prefix/01234567a".to_vec(), b"first".to_vec()),
            (b"prefix/01234567a".to_vec(), b"second".to_vec()),
            (b"prefix/01234567z".to_vec(), long),
            (b"prefix/z".to_vec(), b"v".to_vec()),
        ]
    );
}

/// Go BenchmarkWriterSort workloads and comparison paths. Timings are diagnostic.
#[test]
fn BenchmarkWriterSort() {
    use astersql_lightning_membuf::SliceLocation;
    use std::time::Instant;

    use super::{
        DefaultBlockSize, KV_HEADER_BYTES, MemoryStorage, WriterBuilder, compare_key_suffixes,
        key_end,
    };

    const ROW_COUNT: usize = 2_000_000;
    const ENCODED_SIZE: usize = 128;
    const INDEX_PREFIX: &[u8] = b"x\0\0\x01t\x80\0\0\0\0\0\0\x17_i";
    let statuses = [
        b"STATUS_PENDING_0",
        b"STATUS_PENDING_1",
        b"STATUS_RUNNING_0",
        b"STATUS_RUNNING_1",
        b"STATUS_SUCCESS_0",
        b"STATUS_SUCCESS_1",
        b"STATUS_ABORTED_0",
        b"STATUS_ABORTED_1",
        b"ORDER_CREATED__0",
        b"ORDER_CREATED__1",
        b"ORDER_SHIPPED__0",
        b"ORDER_SHIPPED__1",
        b"ORDER_SETTLED__0",
        b"ORDER_SETTLED__1",
        b"ORDER_CLOSED___0",
        b"ORDER_CLOSED___1",
    ];
    for (workload, name) in [
        "AutoRandomPK_2M",
        "SecondaryIndexHighCard_2M",
        "SecondaryIndexLowCard_2M",
    ]
    .into_iter()
    .enumerate()
    {
        let mut writer = WriterBuilder::new()
            .set_block_size(DefaultBlockSize)
            .set_memory_size_limit(280 * 1024 * 1024)
            .build(MemoryStorage::default(), "bench", name);
        let mut state = 42_u64;
        let mut random = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut key = [0; 64];
        let value = [b'v'; ENCODED_SIZE];
        let prefix = if workload == 0 {
            AUTO_RANDOM_PREFIX
        } else {
            INDEX_PREFIX
        };
        let prefix_len = prefix.len();
        key[..prefix_len].copy_from_slice(prefix);
        for index in 0..ROW_COUNT {
            let mut handle = 0x80000000_00000000 | (index as u64 + 1);
            if workload != 1 {
                handle |= (random() % 32) << 58;
            }
            let handle_offset = prefix_len + if workload == 0 { 0 } else { 16 };
            if workload == 1 {
                key[prefix_len..prefix_len + 8].copy_from_slice(&random().to_be_bytes());
                key[prefix_len + 8..handle_offset].copy_from_slice(&random().to_be_bytes());
            } else if workload == 2 {
                key[prefix_len..handle_offset]
                    .copy_from_slice(statuses[random() as usize % statuses.len()]);
            }
            let key_len = handle_offset + 8;
            key[handle_offset..key_len].copy_from_slice(&handle.to_be_bytes());
            writer
                .write_row(
                    &key[..key_len],
                    &value[..ENCODED_SIZE - KV_HEADER_BYTES - key_len],
                )
                .unwrap();
        }
        assert_eq!(writer.current_sequence, 0);
        assert_eq!(writer.locations.len(), ROW_COUNT);
        assert_eq!(writer.buffered_size, (ROW_COUNT * ENCODED_SIZE) as u64);
        assert_eq!(writer.common_prefix(), prefix);

        let mut baseline: Vec<_> = writer
            .locations
            .iter()
            .map(|location| SliceLocation {
                BufIdx: location.buf_index,
                Offset: location.offset,
                Length: ENCODED_SIZE as i32,
            })
            .collect();
        let read_baseline_key = |location: &SliceLocation| {
            let block = writer
                .kv_buffer
                .blocks
                .GetUnboundedSlice(location.BufIdx, location.Offset);
            let record = &block[..location.Length as usize];
            &record[KV_HEADER_BYTES..key_end(record)]
        };
        let start = Instant::now();
        baseline.sort_by(|left, right| read_baseline_key(left).cmp(read_baseline_key(right)));
        let bytes_time = start.elapsed();
        assert!(
            baseline
                .windows(2)
                .all(|pair| read_baseline_key(&pair[0]) < read_baseline_key(&pair[1]))
        );
        let matches_baseline = |locations: &[super::CondensedLocation]| {
            baseline.iter().zip(locations).all(|(expected, actual)| {
                (expected.BufIdx, expected.Offset) == (actual.buf_index, actual.offset)
            })
        };

        let buffer = &writer.kv_buffer;
        let mut four_byte_hints = writer.locations.clone();
        let start = Instant::now();
        for location in &mut four_byte_hints {
            let head = &buffer.key(location)[prefix_len..prefix_len + 4];
            location.key_hint = u32::from_be_bytes(head.try_into().unwrap()) as u64;
        }
        four_byte_hints
            .sort_by(|left, right| compare_key_suffixes(buffer, prefix_len, left, right));
        let hint32_time = start.elapsed();
        assert!(matches_baseline(&four_byte_hints), "{name} uint32");
        drop(four_byte_hints);

        let start = Instant::now();
        assert_eq!(writer.sort_kvs(), (workload == 0, false), "{name}");
        let hint64_time = start.elapsed();
        assert!(matches_baseline(&writer.locations), "{name} uint64");
        eprintln!("{name} bytes={bytes_time:?} uint32={hint32_time:?} uint64={hint64_time:?}");
    }
}

#[test]
fn canonical_writer_flushes_sorted_files_and_enforces_duplicate_policy() {
    use crate::kv_reader::KVReader;
    use crate::writer::{DuplicateMode, WriterBuilder};
    use crate::{Error, MemoryStorage};

    let storage = MemoryStorage::default();
    let mut builder = WriterBuilder::new();
    // Remove：同键整组丢弃；小内存上限促使必要时提前 flush。
    builder
        .set_memory_size_limit(1024)
        .set_on_duplicate(DuplicateMode::Remove)
        .set_prop_keys_distance(2);
    let mut writer = builder.build(storage.clone(), "bulk", "w");
    // 乱序写入；重复键 a 整组被移除，最终保留 b、c。
    writer.write_row(b"c", b"3").unwrap();
    writer.write_row(b"a", b"1").unwrap();
    writer.write_row(b"a", b"2").unwrap();
    writer.write_row(b"b", b"4").unwrap();
    let summary = writer.close().unwrap();
    assert_eq!(summary.TotalCnt, 2);
    assert_eq!(
        (summary.Min.as_slice(), summary.Max.as_slice()),
        (&b"b"[..], &b"c"[..])
    );
    assert!(summary.KVFileCount >= 1);

    // 汇总中的 Filenames[0] 为数据文件路径，读回后排序比对内容。
    let mut rows = Vec::new();
    for files in &summary.MultipleFilesStats {
        for pair in &files.Filenames {
            let mut reader = KVReader::from_storage(&storage, &pair[0], 0, 2).unwrap();
            while let Ok(row) = reader.next_kv() {
                rows.push(row);
            }
        }
    }
    rows.sort();
    assert_eq!(
        rows,
        vec![
            (b"b".to_vec(), b"4".to_vec()),
            (b"c".to_vec(), b"3".to_vec())
        ]
    );

    // Error 策略：同键第二次写入后在 close/flush 时返回 DuplicateKey。
    let mut error_builder = WriterBuilder::new();
    error_builder.set_on_duplicate(DuplicateMode::Error);
    let mut error_writer = error_builder.build(storage, "bulk", "error");
    error_writer.write_row(b"x", b"1").unwrap();
    error_writer.write_row(b"x", b"2").unwrap();
    assert!(matches!(
        error_writer.close(),
        Err(Error::DuplicateKey { .. })
    ));
}

#[test]
fn writer_encodes_keyspace_before_sorting_and_summarizing() {
    use crate::MemoryStorage;
    use crate::kv_reader::KVReader;
    use crate::writer::WriterBuilder;
    let storage = MemoryStorage::default();
    let mut builder = WriterBuilder::new();
    builder.set_key_prefix(vec![0x78, 0, 0, 0, 7]);
    let mut writer = builder.build(storage.clone(), "bulk", "keyspace");
    writer.write_row(b"b", b"2").unwrap();
    writer.write_row(b"a", b"1").unwrap();
    let summary = writer.close().unwrap();
    assert_eq!(summary.Min, vec![0x78, 0, 0, 0, 7, b'a']);
    assert_eq!(summary.Max, vec![0x78, 0, 0, 0, 7, b'b']);
    let data_file = &summary.MultipleFilesStats[0].Filenames[0][0];
    let mut reader = KVReader::from_storage(&storage, data_file, 0, 1).unwrap();
    assert_eq!(reader.next_kv().unwrap().0, vec![0x78, 0, 0, 0, 7, b'a']);
}

#[test]
fn writer_flushes_to_external_object_sink() {
    use crate::writer::{WriterBuilder, WriterSink};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    struct RecordingSink(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);
    impl WriterSink for RecordingSink {
        fn write_file(&self, path: &str, data: &[u8]) -> Result<(), String> {
            self.0.lock().unwrap().insert(path.into(), data.into());
            Ok(())
        }
    }

    let files = Arc::new(Mutex::new(BTreeMap::new()));
    let sink = Arc::new(RecordingSink(files.clone()));
    let mut writer = WriterBuilder::new().build_with_sink(sink, "10/20", "data/worker");
    writer.write_row(b"b", b"2").unwrap();
    writer.write_row(b"a", b"1").unwrap();
    let summary = writer.close().unwrap();
    assert_eq!(summary.KVFileCount, 1);
    let names = &summary.MultipleFilesStats[0].Filenames[0];
    let saved = files.lock().unwrap();
    assert!(saved.contains_key(&names[0]));
    assert!(saved.contains_key(&names[1]));
}

fn read_writer_rows(
    storage: &crate::MemoryStorage,
    summary: &crate::writer::WriterSummary,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut rows = Vec::new();
    for stat in &summary.MultipleFilesStats {
        for pair in &stat.Filenames {
            let mut reader =
                crate::kv_reader::KVReader::from_storage(storage, &pair[0], 0, 7).unwrap();
            loop {
                match reader.next_kv() {
                    Ok(row) => rows.push(row),
                    Err(error) if error.is_eof() => break,
                    Err(error) => panic!("unexpected reader error: {error}"),
                }
            }
        }
    }
    rows
}

/// 对照 Go `TestWriterFlushMultiFileNames`。
#[test]
fn test_writer_flush_multi_file_names() {
    use crate::MemoryStorage;
    use crate::writer::WriterBuilder;

    let storage = MemoryStorage::default();
    let mut builder = WriterBuilder::new();
    builder
        .set_prop_keys_distance(2)
        .set_memory_size_limit(3 * (16 + 20));
    let mut writer = builder.build(storage, "test", "0");
    for index in 0..10_u8 {
        writer.write_row(&[index; 10], &[255 - index; 10]).unwrap();
    }
    // Go `WrittenBytes` only reports raw key/value bytes from successfully
    // flushed batches. Three batches have flushed; the final row is buffered.
    assert_eq!(writer.written_bytes(), 9 * 20);
    let summary = writer.close().unwrap();
    assert_eq!(writer.written_bytes(), 10 * 20);
    assert_eq!(summary.KVFileCount, 4);
    for (index, files) in summary
        .MultipleFilesStats
        .iter()
        .flat_map(|stat| &stat.Filenames)
        .enumerate()
    {
        let data_suffix = format!("/test/0/{index}");
        let stat_suffix = format!("/test/0_stat/{index}");
        assert!(files[0].ends_with(&data_suffix), "{}", files[0]);
        assert!(files[1].ends_with(&stat_suffix), "{}", files[1]);
    }
}

/// Go marks a writer closed before its final flush, even when that flush fails.
#[test]
fn close_failure_still_closes_writer() {
    use crate::writer::WriterBuilder;
    use crate::{Error, MemoryStorage};

    let storage = MemoryStorage::default();
    storage
        .fail_next_writes_containing("close-failure", 3)
        .unwrap();
    let mut writer = WriterBuilder::new().build(storage, "close-failure", "0");
    writer.write_row(b"key", b"value").unwrap();

    assert!(writer.close().is_err());
    assert_eq!(writer.close().unwrap_err(), Error::Closed);
}

#[test]
fn TestWriterKeyHints_reenter_flush_after_flush_error() {
    use crate::MemoryStorage;
    use crate::writer::{DuplicateMode, WriterBuilder};

    let storage = MemoryStorage::default();
    storage.fail_next_writes_containing("_stat", 3).unwrap();
    let mut builder = WriterBuilder::new();
    builder
        .set_block_size(64)
        .set_memory_size_limit(190)
        .set_on_duplicate(DuplicateMode::Error);
    let mut writer = builder.build(storage.clone(), "reenter-flush", "0");
    let keys = [
        "prefix/01234567z",
        "prefix/01234567a",
        "prefix/z",
        "prefix/01234567m",
    ];
    for key in keys {
        writer
            .write_row(key.as_bytes(), format!("v:{key}").as_bytes())
            .unwrap();
    }

    let error = writer.write_row(b"next", &[0; 64]).unwrap_err();
    assert!(matches!(error, crate::Error::Io(..)));
    assert_eq!(storage.write_attempts_containing("_stat").unwrap(), 3);
    assert_eq!(writer.written_bytes(), 0);

    let summary = writer.close().unwrap();
    assert_eq!(storage.write_attempts_containing("_stat").unwrap(), 4);
    assert_eq!(
        (summary.TotalCnt, summary.KVFileCount, summary.Seq),
        (4, 1, 1)
    );
    let mut expected = keys.map(|key| (key.as_bytes().to_vec(), format!("v:{key}").into_bytes()));
    expected.sort();
    assert_eq!(read_writer_rows(&storage, &summary), expected);
}

/// 对照 Go `TestWriterDuplicateDetect`。
#[test]
fn test_writer_duplicate_detect() {
    use crate::MemoryStorage;
    use crate::writer::{DuplicateMode, WriterBuilder};

    let mut builder = WriterBuilder::new();
    builder.set_on_duplicate(DuplicateMode::Error);
    let mut writer = builder.build(MemoryStorage::default(), "duplicate", "0");
    for value in [0_u8, 1, 2, 2, 3] {
        writer.write_row(&[value], &[value]).unwrap();
    }
    assert!(writer.close().is_err());
}

/// 对照 Go `TestMultiFileStat`。
#[test]
fn test_multi_file_stat() {
    use crate::writer::MultipleFilesStat;

    let mut stat = MultipleFilesStat {
        Filenames: vec![
            ["3".into(), "5".into()],
            ["1".into(), "3".into()],
            ["2".into(), "4".into()],
        ],
        ..MultipleFilesStat::default()
    };
    stat.build(&[vec![3], vec![1], vec![2]], &[vec![5], vec![3], vec![4]])
        .unwrap();
    assert_eq!(stat.MinKey, vec![1]);
    assert_eq!(stat.MaxKey, vec![5]);
    assert_eq!(stat.MaxOverlappingNum, 3);
    assert_eq!(
        stat.Filenames,
        vec![
            [String::from("1"), String::from("3")],
            [String::from("2"), String::from("4")],
            [String::from("3"), String::from("5")]
        ]
    );
}

/// 对照 Go `TestMultiFileStatOverlap`。
#[test]
fn test_multi_file_stat_overlap() {
    use crate::writer::{GetMaxOverlappingTotal, MultipleFilesStat};

    let first = MultipleFilesStat {
        MinKey: vec![1],
        MaxKey: vec![100],
        MaxOverlappingNum: 100,
        ..MultipleFilesStat::default()
    };
    let second = MultipleFilesStat {
        MinKey: vec![5],
        MaxKey: vec![102],
        MaxOverlappingNum: 90,
        ..MultipleFilesStat::default()
    };
    let mut third = MultipleFilesStat {
        MinKey: vec![111],
        MaxKey: vec![200],
        MaxOverlappingNum: 200,
        ..MultipleFilesStat::default()
    };
    assert_eq!(
        GetMaxOverlappingTotal(&[first.clone(), second.clone(), third.clone()]),
        200
    );
    third.MaxOverlappingNum = 70;
    assert_eq!(
        GetMaxOverlappingTotal(&[first.clone(), second.clone(), third.clone()]),
        190
    );
    third.MinKey = vec![0];
    assert_eq!(GetMaxOverlappingTotal(&[first, second, third]), 260);
}

/// 对照 Go `TestWriterMultiFileStat`：分组、文件排序和组内重叠均正确。
#[test]
fn test_writer_multi_file_stat() {
    use std::sync::atomic::Ordering;

    use crate::MemoryStorage;
    use crate::writer::{MultiFileStatNum, WriterBuilder};

    let old = MultiFileStatNum.swap(3, Ordering::AcqRel);
    let storage = MemoryStorage::default();
    let mut builder = WriterBuilder::new();
    builder.set_memory_size_limit(52).set_prop_keys_distance(2);
    let mut writer = builder.build(storage.clone(), "multi", "0");
    let rows = [
        ("key01", "key02"),
        ("key03", "key04"),
        ("key05", "key06"),
        ("key11", "key13"),
        ("key12", "key15"),
        ("key14", "key16"),
        ("key20", "key22"),
        ("key21", "key23"),
        ("key22", "key24"),
    ];
    for (start, end) in rows {
        writer.write_row(start.as_bytes(), b"56789").unwrap();
        writer.write_row(end.as_bytes(), b"56789").unwrap();
    }
    let summary = writer.close().unwrap();
    MultiFileStatNum.store(old, Ordering::Release);
    assert_eq!(summary.KVFileCount, 9);
    assert_eq!(summary.MultipleFilesStats.len(), 3);
    assert_eq!(
        summary
            .MultipleFilesStats
            .iter()
            .map(|stat| stat.MaxOverlappingNum)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        (summary.Min.as_slice(), summary.Max.as_slice()),
        (&b"key01"[..], &b"key24"[..])
    );
    let mut output = read_writer_rows(&storage, &summary);
    output.sort();
    assert_eq!(output.len(), 18);
}

/// 对照 Go `TestWriterSort`；Go 原测试标记为性能测试并跳过。
#[test]
#[ignore = "performance-only parity test, matching the skipped Go test"]
fn test_writer_sort() {
    let mut rows = (0..100_000)
        .map(|index| format!("abcabc{index:08}").into_bytes())
        .rev()
        .collect::<Vec<_>>();
    let mut expected = rows.clone();
    rows.sort_unstable();
    expected.sort();
    assert_eq!(rows, expected);
}

/// 对照 Go `TestFlushKVsRetry`：统计对象首次失败后重试并留下可读属性。
#[test]
fn test_flush_kvs_retry() {
    use crate::MemoryStorage;
    use crate::stat_reader::StatsReader;
    use crate::writer::WriterBuilder;

    let storage = MemoryStorage::default();
    storage.fail_next_writes_containing("_stat", 1).unwrap();
    let mut builder = WriterBuilder::new();
    builder.set_prop_keys_distance(4).set_memory_size_limit(100);
    let mut writer = builder.build(storage.clone(), "retry", "0");
    writer.write_row(b"key1", b"val1").unwrap();
    writer.write_row(b"key3", b"val3").unwrap();
    writer.write_row(b"key2", b"val2").unwrap();
    let summary = writer.close().unwrap();
    assert_eq!(storage.write_attempts_containing("_stat").unwrap(), 2);
    let stat_path = &summary.MultipleFilesStats[0].Filenames[0][1];
    let mut reader = StatsReader::from_storage(&storage, stat_path, 7).unwrap();
    let mut last = Vec::new();
    while let Ok(property) = reader.next_prop() {
        assert!(last < property.FirstKey);
        last = property.FirstKey;
    }
}

/// 对照 Go `TestGetAdjustedIndexBlockSize`。
#[test]
fn test_get_adjusted_index_block_size() {
    use crate::writer::{DefaultBlockSize, GetAdjustedBlockSize};

    let mib = 1024 * 1024;
    assert_eq!(
        GetAdjustedBlockSize(1 * mib, DefaultBlockSize),
        1 * mib as usize
    );
    assert_eq!(
        GetAdjustedBlockSize(15 * mib, DefaultBlockSize),
        16 * mib as usize
    );
    assert_eq!(
        GetAdjustedBlockSize(16 * mib, DefaultBlockSize),
        16 * mib as usize
    );
    assert_eq!(
        GetAdjustedBlockSize(17 * mib, DefaultBlockSize),
        17 * mib as usize
    );
    assert_eq!(
        GetAdjustedBlockSize(166 * mib, DefaultBlockSize),
        16 * mib as usize
    );
}

/// 对照 Go `TestWriterOnDup`：Record 与 Remove 的汇总及冲突文件内容。
#[test]
fn test_writer_on_dup() {
    use crate::MemoryStorage;
    use crate::writer::{DuplicateMode, WriterBuilder};

    let storage = MemoryStorage::default();
    let mut record_builder = WriterBuilder::new();
    record_builder
        .set_on_duplicate(DuplicateMode::Record)
        .set_memory_size_limit(240);
    let mut record = record_builder.build(storage.clone(), "record", "0");
    for _ in 0..5 {
        record.write_row(b"1111", b"vvvv").unwrap();
    }
    let summary = record.close().unwrap();
    assert_eq!((summary.TotalCnt, summary.ConflictInfo.Count), (2, 3));
    let mut conflict_reader =
        crate::kv_reader::KVReader::from_storage(&storage, &summary.ConflictInfo.Files[0], 0, 5)
            .unwrap();
    let mut conflicts = 0;
    while conflict_reader.next_kv().is_ok() {
        conflicts += 1;
    }
    assert_eq!(conflicts, 3);

    let mut remove_builder = WriterBuilder::new();
    remove_builder.set_on_duplicate(DuplicateMode::Remove);
    let mut remove = remove_builder.build(storage, "remove", "0");
    for key in [b"a", b"a", b"b"] {
        remove.write_row(key, b"v").unwrap();
    }
    let summary = remove.close().unwrap();
    assert_eq!(
        (summary.TotalCnt, summary.Min, summary.Max),
        (1, b"b".to_vec(), b"b".to_vec())
    );
}

/// 对照 Go `TestGetAdjustedMergeSortOverlapThresholdAndMergeSortFileCountStep`。
#[test]
fn test_get_adjusted_merge_sort_thresholds() {
    use crate::writer::{GetAdjustedMergeSortFileCountStep, GetAdjustedMergeSortOverlapThreshold};

    for (concurrency, expected) in [
        (1, 250),
        (2, 500),
        (4, 1000),
        (6, 1500),
        (8, 2000),
        (16, 4000),
        (17, 4000),
        (32, 4000),
    ] {
        assert_eq!(GetAdjustedMergeSortOverlapThreshold(concurrency), expected);
        assert_eq!(
            GetAdjustedMergeSortFileCountStep(concurrency),
            expected as usize
        );
    }
}

/// 对照 Go `TestRandPartitionedPrefix`。
#[test]
fn test_rand_partitioned_prefix() {
    use crate::writer::{IsValidPartition, rand_partitioned_prefix};

    let mut state = 0x1234_5678_9abc_def0;
    for _ in 0..2560 {
        let path = rand_partitioned_prefix("write-prefix", &mut state);
        let (partition, suffix) = path.split_once('/').unwrap();
        assert!(IsValidPartition(partition.as_bytes()));
        assert_eq!(suffix, "write-prefix");
    }
    for invalid in ["aa", "pa", "p1111000a", "pa111000"] {
        assert!(!IsValidPartition(invalid.as_bytes()));
    }
    assert!(IsValidPartition(b"p00000000"));
    assert!(IsValidPartition(b"p11110000"));
}
