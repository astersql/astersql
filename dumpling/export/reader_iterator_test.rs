// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc. Licensed under Apache-2.0.

use parquet::file::reader::{FileReader, SerializedFileReader};
use parquet::record::RowAccessor;

use crate::reader_test::{WorkerData, WorkerIter, output, test_writer, text_file, text_meta};
use crate::util_for_test::mockTableIR;
use crate::*;

#[test]
fn TestTableDataReaderBackpressureAndClose() {
    let (ctx, cancel) = tcontext::Background().WithCancel();
    let mut data = WorkerData::new(|_, ctx| {
        WorkerIter::new(
            ctx,
            vec![Some(vec![b'x'; READ_BATCH_BYTES + 1]); READ_BATCH_COUNT + 2],
        )
    });
    data.Start(&ctx, &Conn::new()).unwrap();
    let state = data.attempts[0].clone();
    thread::scope(|scope| {
        let meta = text_meta("bounded");
        let mut reader = TableDataReader::new(scope, ctx, cancel, &meta, &mut data);
        // Inspect the complete queue without returning a batch to the pool.
        for _ in 0..READ_BATCH_COUNT {
            let result = reader
                .results
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let ReadResult::Batch(batch) = result else {
                panic!("expected an oversized row batch")
            };
            assert_eq!(batch.rows, 1);
            assert_eq!(batch.data.len(), READ_BATCH_BYTES + 1);
        }
        assert!(matches!(
            reader
                .results
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_millis(30)),
            Err(RecvTimeoutError::Timeout)
        ));
        assert_eq!(state.index.load(Ordering::SeqCst), READ_BATCH_COUNT as u64);
        reader.Close().unwrap();
        assert!(state.closed.load(Ordering::SeqCst));
        assert!(!state.source_closed.load(Ordering::SeqCst));
    });
    data.Close().unwrap();
    assert!(state.source_closed.load(Ordering::SeqCst));
}

#[test]
fn TestTableDataReaderTerminalErrorAfterBufferedRows() {
    for count in [READ_BATCH_ROWS - 1, READ_BATCH_ROWS, READ_BATCH_ROWS + 1] {
        for fails_in_decode in [true, false] {
            let (ctx, cancel) = tcontext::Background().WithCancel();
            let mut data = WorkerData::new(move |_, ctx| {
                let mut iter = WorkerIter::new(ctx, vec![Some(b"row".to_vec()); count + 1]);
                iter.error_index = count;
                let err = errors_new("terminal source failure");
                if fails_in_decode {
                    iter.decode_error = Some(err);
                } else {
                    iter.read_error = Some(err);
                }
                iter
            });
            data.Start(&ctx, &Conn::new()).unwrap();
            thread::scope(|scope| {
                let meta = text_meta("terminal");
                let mut reader = TableDataReader::new(scope, ctx, cancel, &meta, &mut data);
                reader.load_next();
                let mut row = MakeRowReceiver(&meta.ColumnTypes());
                for _ in 0..count {
                    assert!(reader.HasNext());
                    assert!(reader.Error().is_none());
                    reader.Decode(&mut row).unwrap();
                    assert_eq!(row.rawValues()[0].as_deref(), Some(b"row".as_slice()));
                    reader.Next();
                }
                if fails_in_decode {
                    assert!(reader.HasNext());
                    assert!(reader.Error().is_none());
                    assert_eq!(
                        reader.Decode(&mut row).unwrap_err().to_string(),
                        "terminal source failure"
                    );
                    reader.Next();
                }
                assert!(!reader.HasNext());
                assert_eq!(
                    reader.Error().unwrap().to_string(),
                    "terminal source failure"
                );
                reader.Close().unwrap();
            });
            data.Close().unwrap();
        }
    }
}

#[test]
fn TestWriterTerminalErrorAcrossFileBoundary() {
    for format in [FileFormatSQLTextString, FileFormatCSVString] {
        let (mut writer, store, _) = test_writer(format);
        let token = if format == FileFormatCSVString {
            "\"r\"\n"
        } else {
            "('r')"
        };
        let first_file = text_file(format, "boundary", &vec![token; READ_BATCH_ROWS]);
        let last_file = text_file(format, "boundary", &[token]);
        Arc::get_mut(&mut writer.conf).unwrap().FileSize = first_file.len() as u64;
        let mut data = WorkerData::new(|_, ctx| {
            let mut iter = WorkerIter::new(ctx, vec![Some(b"r".to_vec()); READ_BATCH_ROWS + 2]);
            iter.error_index = READ_BATCH_ROWS + 1;
            iter.read_error = Some(errors_new(
                "source failed after the second file's first row",
            ));
            iter
        });
        let err = writer
            .WriteTableData(&text_meta("boundary"), &mut data, 0)
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "source failed after the second file's first row"
        );
        assert_eq!(output(&store), vec![first_file, last_file]);
        assert!(data.attempts[0].source_closed.load(Ordering::SeqCst));
        assert!(data.attempts[0].closed.load(Ordering::SeqCst));
    }
}

#[test]
fn TestWriterEmptyValuesRemainNonNull() {
    for format in [FileFormatSQLTextString, FileFormatCSVString] {
        let (mut writer, store, _) = test_writer(format);
        let mut data =
            WorkerData::new(|_, ctx| WorkerIter::new(ctx, vec![Some(vec![]); READ_BATCH_ROWS + 1]));
        writer
            .WriteTableData(&text_meta("empty"), &mut data, 0)
            .unwrap();
        let token = if format == FileFormatCSVString {
            "\"\"\n"
        } else {
            "('')"
        };
        assert_eq!(
            output(&store),
            vec![text_file(
                format,
                "empty",
                &vec![token; READ_BATCH_ROWS + 1]
            )]
        );
    }
}

#[test]
fn TestWriterAllGeneratedColumnsAcrossBatches() {
    let count = 2 * READ_BATCH_ROWS + 1;
    for format in [
        FileFormatSQLTextString,
        FileFormatCSVString,
        FileFormatParquetString,
    ] {
        let (mut writer, store, stats) = test_writer(format);
        let mut meta = mockTableIR::with_column_info(
            "test",
            "generated",
            vec![],
            &[],
            vec![ColumnInfo {
                Name: "generated".into(),
                DatabaseTypeName: "INT".into(),
                ..Default::default()
            }],
        );
        meta.selected_field.clear();
        let mut data = WorkerData::new(|_, ctx| {
            let mut iter = WorkerIter::new(ctx, vec![None; count]);
            iter.decode_error = Some(errors_new("generated-only source must not be decoded"));
            iter
        });
        writer.WriteTableData(&meta, &mut data, 0).unwrap();
        assert_eq!(data.attempts[0].index.load(Ordering::SeqCst), count as u64);
        assert!(data.attempts[0].source_closed.load(Ordering::SeqCst));
        assert!(data.attempts[0].closed.load(Ordering::SeqCst));
        assert_eq!(ReadGauge(Some(&stats.finishedRowsGauge)), count as f64);
        let mut files = output(&store);
        assert_eq!(files.len(), 1);
        let file = files.pop().unwrap();
        match format {
            FileFormatSQLTextString => {
                assert_eq!(file, text_file(format, "generated", &vec!["()"; count]))
            }
            FileFormatCSVString => assert_eq!(file, b"\n".repeat(count)),
            _ => {
                let reader = SerializedFileReader::new(bytes::Bytes::from(file)).unwrap();
                assert_eq!(reader.metadata().file_metadata().num_rows(), 0);
            }
        }
    }
}

#[test]
fn TestTableDataReaderMultiQueries() {
    let queries = ["SELECT first", "SELECT empty", "SELECT last"];
    let conn = Conn::new();
    conn.seed_query(
        queries[0],
        vec!["v".into()],
        vec![vec![Some(b"first".to_vec())]],
    );
    conn.seed_query(queries[1], vec!["v".into()], vec![]);
    conn.seed_query(
        queries[2],
        vec!["v".into()],
        vec![vec![Some(b"last".to_vec())]],
    );
    let (ctx, cancel) = tcontext::Background().WithCancel();
    let mut data = newMultiQueriesChunk(queries.map(str::to_owned).to_vec(), 1);
    data.Start(&ctx, &conn).unwrap();
    thread::scope(|scope| {
        let meta = text_meta("queries");
        let mut reader = TableDataReader::new(scope, ctx, cancel, &meta, &mut data);
        reader.load_next();
        let mut row = MakeRowReceiver(&meta.ColumnTypes());
        let mut values = vec![];
        while reader.HasNext() {
            reader.Decode(&mut row).unwrap();
            values.push(row.rawValues()[0].clone().unwrap());
            reader.Next();
        }
        assert!(reader.Error().is_none());
        assert_eq!(values, [b"first".to_vec(), b"last".to_vec()]);
        reader.Close().unwrap();
    });
    data.Close().unwrap();
    assert_eq!(*conn.query_log.lock().unwrap(), queries);
}

#[test]
fn test_parquet_rotation_preserves_buffered_rows() {
    let (mut writer, store, stats) = test_writer(FileFormatParquetString);
    Arc::get_mut(&mut writer.conf).unwrap().FileSize = 1;
    let meta = mockTableIR::with_column_info(
        "test",
        "parquet_rotation",
        vec![],
        &[],
        vec![ColumnInfo {
            Name: "id".into(),
            DatabaseTypeName: "INT".into(),
            ..Default::default()
        }],
    );
    let mut data = WorkerData::new(|_, ctx| {
        WorkerIter::new(ctx, vec![Some(b"1".to_vec()), Some(b"2".to_vec())])
    });

    writer.WriteTableData(&meta, &mut data, 0).unwrap();
    let files = output(&store);
    assert_eq!(files.len(), 2);
    for (index, file) in files.into_iter().enumerate() {
        let reader = SerializedFileReader::new(bytes::Bytes::from(file)).unwrap();
        assert_eq!(reader.metadata().file_metadata().num_rows(), 1);
        let row = reader.get_row_iter(None).unwrap().next().unwrap().unwrap();
        assert_eq!(row.get_int(0).unwrap(), index as i32 + 1);
    }
    assert_eq!(ReadGauge(Some(&stats.finishedRowsGauge)), 2.0);
}
