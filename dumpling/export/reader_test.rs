// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc. Licensed under Apache-2.0.

use std::sync::mpsc::{Receiver, Sender, channel};

use crate::main_test::default_config_for_test;
use crate::util_for_test::mockTableIR;
use crate::*;

const SIGNAL_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn text_meta(table: &str) -> mockTableIR {
    mockTableIR::new("test", table, vec![], &[], &["TEXT"])
}

pub(super) fn test_writer(format: &str) -> (Writer, Arc<MemStorage>, metrics) {
    let mut conf = default_config_for_test();
    conf.FileType = format.into();
    conf.StatementSize = UnspecifiedSize;
    conf.NoHeader = true;
    conf.CsvDelimiter = "\"".into();
    conf.CsvLineTerminator = "\n".into();
    conf.Consistency = ConsistencyTypeAuto.into();
    let store = Arc::new(MemStorage::new("memory"));
    let stats = newMetrics(&DefaultFactory, &Labels::default());
    let writer = NewWriter(
        tcontext::Background(),
        0,
        Arc::new(conf),
        DB::new().Conn().unwrap(),
        store.clone(),
        Some(&stats),
    );
    (writer, store, stats)
}

pub(super) fn output(store: &MemStorage) -> Vec<Vec<u8>> {
    let files = store.files.lock().unwrap();
    let mut paths: Vec<_> = files.keys().collect();
    paths.sort();
    paths.into_iter().map(|name| files[name].clone()).collect()
}

pub(super) fn text_file(format: &str, table: &str, tokens: &[&str]) -> Vec<u8> {
    if format == FileFormatCSVString {
        tokens.concat().into_bytes()
    } else {
        format!("INSERT INTO `{table}` VALUES\n{};\n", tokens.join(",\n")).into_bytes()
    }
}

pub(super) struct WorkerData<F> {
    new_iter: F,
    iter: Option<WorkerIter>,
    pub(super) attempts: Vec<Arc<IterState>>,
}

impl<F: FnMut(usize, tcontext::Context) -> WorkerIter + Send> WorkerData<F> {
    pub(super) fn new(new_iter: F) -> Self {
        Self {
            new_iter,
            iter: None,
            attempts: vec![],
        }
    }
}

impl<F: FnMut(usize, tcontext::Context) -> WorkerIter + Send> TableDataIR for WorkerData<F> {
    fn Start(&mut self, ctx: &tcontext::Context, _: &Conn) -> Result<()> {
        let iter = (self.new_iter)(self.attempts.len() + 1, ctx.clone());
        self.attempts.push(iter.state.clone());
        self.iter = Some(iter);
        Ok(())
    }

    fn Rows(&mut self) -> Box<dyn SQLRowIter> {
        Box::new(self.iter.take().unwrap())
    }

    fn Close(&mut self) -> Result<()> {
        if let Some(mut iter) = self.iter.take() {
            iter.Close()?;
        }
        self.attempts
            .last()
            .unwrap()
            .source_closed
            .store(true, Ordering::SeqCst);
        Ok(())
    }

    fn RawRows(&mut self) -> Option<&mut Rows> {
        None
    }
}

#[derive(Default)]
pub(super) struct IterState {
    pub(super) index: AtomicU64,
    pub(super) closed: AtomicBool,
    pub(super) source_closed: AtomicBool,
}

pub(super) struct WorkerIter {
    ctx: tcontext::Context,
    values: Vec<Option<Vec<u8>>>,
    index: usize,
    args: [RawBytes; 1],
    pub(super) state: Arc<IterState>,
    pub(super) error_index: usize,
    pub(super) decode_error: Option<Error>,
    pub(super) read_error: Option<Error>,
    on_advance: Option<Advance>,
    current_error: Option<Error>,
}

type Advance = Box<dyn FnMut(usize, &tcontext::Context) -> Result<()> + Send>;

impl WorkerIter {
    pub(super) fn new(ctx: tcontext::Context, values: Vec<Option<Vec<u8>>>) -> Self {
        Self {
            ctx,
            values,
            index: 0,
            args: [RawBytes(None)],
            state: Arc::default(),
            error_index: 0,
            decode_error: None,
            read_error: None,
            on_advance: None,
            current_error: None,
        }
    }
}

impl SQLRowIter for WorkerIter {
    fn Decode(&mut self, row: &mut dyn RowReceiver) -> Result<()> {
        if self.ctx.Done() {
            return Err(errors_new("context canceled"));
        }
        if self.index == self.error_index
            && let Some(err) = &self.decode_error
        {
            return Err(err.clone());
        }
        match &self.values[self.index] {
            Some(bytes) => self.args[0]
                .0
                .get_or_insert_with(Vec::new)
                .clone_from(bytes),
            None => self.args[0].0 = None,
        }
        row.BindAddress(&mut self.args);
        Ok(())
    }

    fn Next(&mut self) {
        self.index += 1;
        self.state.index.store(self.index as u64, Ordering::SeqCst);
        if self.index == self.error_index {
            self.current_error = self.read_error.clone();
        }
        if let Some(advance) = &mut self.on_advance
            && let Err(err) = advance(self.index, &self.ctx)
        {
            self.current_error = Some(err);
        }
    }

    fn Error(&self) -> Option<Error> {
        self.current_error.clone()
    }

    fn HasNext(&self) -> bool {
        self.current_error.is_none() && self.index < self.values.len()
    }

    fn Close(&mut self) -> Result<()> {
        self.state.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn run_worker(writer: &mut Writer, meta: mockTableIR, data: Box<dyn TableDataIR>) -> Result<()> {
    let mut task = TaskEnum::TableData(NewTaskTableData(Box::new(meta), data, 0, 1));
    writer.handleTask(&mut task)
}

type FirstWrite = Box<dyn FnOnce() -> Result<()> + Send>;

struct BlockingStorage {
    inner: Arc<MemStorage>,
    first_write: Mutex<Option<FirstWrite>>,
}

impl Storage for BlockingStorage {
    fn WriteFile(&self, name: &str, bytes: &[u8]) -> Result<()> {
        self.inner.WriteFile(name, bytes)
    }

    fn ReadFile(&self, name: &str) -> Result<Vec<u8>> {
        self.inner.ReadFile(name)
    }

    fn Create(&self, name: &str) -> Result<Box<dyn ObjectWriter>> {
        Ok(Box::new(BlockingOutput {
            inner: self.inner.Create(name)?,
            first_write: self.first_write.lock().unwrap().take(),
        }))
    }

    fn FilePath(&self) -> String {
        self.inner.FilePath()
    }
}

struct BlockingOutput {
    inner: Box<dyn ObjectWriter>,
    first_write: Option<FirstWrite>,
}

impl ObjectWriter for BlockingOutput {
    fn Write(&mut self, bytes: &[u8]) -> Result<usize> {
        if let Some(start) = self.first_write.take() {
            start()?;
        }
        self.inner.Write(bytes)
    }

    fn Close(&mut self) -> Result<()> {
        self.inner.Close()
    }
}

fn await_signal(rx: &Receiver<()>, error: &str) -> Result<()> {
    rx.recv_timeout(SIGNAL_TIMEOUT)
        .map_err(|_| errors_new(error))
}

#[test]
fn TestWriterReadsWhileOutputBlocked() {
    for format in [FileFormatSQLTextString, FileFormatCSVString] {
        let (mut writer, store, _) = test_writer(format);
        let (write_started, wait_write) = channel();
        let (source_advanced, wait_source) = channel();
        writer.ext_storage = Arc::new(BlockingStorage {
            inner: store.clone(),
            first_write: Mutex::new(Some(Box::new(move || {
                write_started.send(()).unwrap();
                await_signal(
                    &wait_source,
                    "source did not advance while output was blocked",
                )
            }))),
        });
        let values: Vec<_> = (0..64).map(|i| vec![b'a' + i % 26; 64 * 1024]).collect();
        let tokens: Vec<_> = values
            .iter()
            .map(|value| {
                let value = std::str::from_utf8(value).unwrap();
                if format == FileFormatCSVString {
                    format!("\"{value}\"\n")
                } else {
                    format!("('{value}')")
                }
            })
            .collect();
        let expected = text_file(
            format,
            "overlap",
            &tokens.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let mut advance: Option<Advance> = Some(Box::new(move |index, _| {
            if index == 32 {
                await_signal(&wait_write, "source reached row 32 before output started")?;
                source_advanced.send(()).unwrap();
            }
            Ok(())
        }));
        let mut values = Some(values.into_iter().map(Some).collect());
        let data = WorkerData::new(move |_, ctx| {
            let mut iter = WorkerIter::new(ctx, values.take().unwrap());
            iter.on_advance = advance.take();
            iter
        });
        run_worker(&mut writer, text_meta("overlap"), Box::new(data)).unwrap();
        assert_eq!(output(&store), vec![expected]);
    }
}

#[test]
fn TestWriterCSVReusedRowsAcrossFiles() {
    let (mut writer, store, _) = test_writer(FileFormatCSVString);
    Arc::get_mut(&mut writer.conf).unwrap().FileSize = 1;
    let first_large = "x".repeat(3 * READ_BATCH_BYTES / 4);
    let second_large = "y".repeat(READ_BATCH_BYTES / 2);
    let mut data = WorkerData::new(|_, ctx| {
        WorkerIter::new(
            ctx,
            vec![
                Some(b"first".to_vec()),
                None,
                Some(vec![]),
                Some(first_large.as_bytes().to_vec()),
                Some(second_large.as_bytes().to_vec()),
                Some(b"last".to_vec()),
            ],
        )
    });
    writer
        .WriteTableData(&text_meta("reused"), &mut data, 0)
        .unwrap();
    let expected = [
        "\"first\"\n".into(),
        "\\N\n".into(),
        "\"\"\n".into(),
        format!("\"{first_large}\"\n"),
        format!("\"{second_large}\"\n"),
        "\"last\"\n".into(),
    ]
    .map(String::into_bytes)
    .to_vec();
    assert_eq!(output(&store), expected);
    assert!(data.attempts[0].source_closed.load(Ordering::SeqCst));
    assert!(data.attempts[0].closed.load(Ordering::SeqCst));
}

#[test]
fn TestWriterDecodeErrorAfterFileRotation() {
    for format in [FileFormatSQLTextString, FileFormatCSVString] {
        let (mut writer, store, stats) = test_writer(format);
        Arc::get_mut(&mut writer.conf).unwrap().FileSize = 1;
        let mut data = WorkerData::new(|_, ctx| {
            let mut iter =
                WorkerIter::new(ctx, vec![Some(b"first".to_vec()), Some(b"second".to_vec())]);
            iter.error_index = 1;
            iter.decode_error = Some(errors_new("decode failure in next file"));
            iter
        });
        let err = writer
            .WriteTableData(&text_meta("decode_boundary"), &mut data, 0)
            .unwrap_err();
        assert_eq!(err.to_string(), "decode failure in next file");
        let token = if format == FileFormatCSVString {
            "\"first\"\n"
        } else {
            "('first')"
        };
        let first = text_file(format, "decode_boundary", &[token]);
        assert_eq!(ReadGauge(Some(&stats.finishedRowsGauge)), 1.0);
        assert_eq!(
            ReadGauge(Some(&stats.finishedSizeGauge)),
            first.len() as f64
        );
        assert_eq!(output(&store), vec![first]);
        assert!(data.attempts[0].source_closed.load(Ordering::SeqCst));
        assert!(data.attempts[0].closed.load(Ordering::SeqCst));
    }
}

#[test]
fn TestWriterFailureCancelsBlockedSource() {
    let (mut writer, store, _) = test_writer(FileFormatSQLTextString);
    let (source_blocked, wait_source) = channel();
    let (source_exited, wait_exit) = channel();
    writer.ext_storage = Arc::new(BlockingStorage {
        inner: store,
        first_write: Mutex::new(Some(Box::new(move || {
            await_signal(&wait_source, "source did not enter blocked Next")?;
            Err(errors_new("consumer write failure"))
        }))),
    });
    let mut advance: Option<Advance> = Some(Box::new(move |index, ctx| {
        if index == 32 {
            source_blocked.send(()).unwrap();
            let deadline = Instant::now() + SIGNAL_TIMEOUT;
            while !ctx.Done() {
                if Instant::now() >= deadline {
                    return Err(errors_new("source was not canceled"));
                }
                thread::sleep(Duration::from_millis(1));
            }
            source_exited.send(()).unwrap();
            return Err(errors_new("source canceled"));
        }
        Ok(())
    }));
    let mut data = WorkerData::new(move |_, ctx| {
        let mut iter = WorkerIter::new(ctx, vec![Some(vec![b'x'; 64 * 1024]); 64]);
        iter.on_advance = advance.take();
        iter
    });
    let err = writer
        .WriteTableData(&text_meta("cancel"), &mut data, 0)
        .unwrap_err();
    assert_eq!(err.to_string(), "consumer write failure");
    assert_eq!(wait_exit.try_recv(), Ok(()));
    assert!(data.attempts[0].source_closed.load(Ordering::SeqCst));
    assert!(data.attempts[0].closed.load(Ordering::SeqCst));
    assert!(!writer.tctx.Done());
}

#[test]
fn TestWriterRetryStartsFreshSource() {
    let (mut writer, store, stats) = test_writer(FileFormatSQLTextString);
    Arc::get_mut(&mut writer.conf).unwrap().Consistency = ConsistencyTypeSnapshot.into();
    let replacements = Arc::new(AtomicU64::new(0));
    let old = writer.conn.as_ref().unwrap().clone();
    let replacement = DB::new().Conn().unwrap();
    writer.rebuild_conn = Some(Box::new({
        let replacements = replacements.clone();
        move || {
            replacements.fetch_add(1, Ordering::SeqCst);
            Ok(replacement.clone())
        }
    }));
    let mut data = WorkerData::new(|attempt, ctx| {
        assert!(!ctx.Done());
        if attempt == 1 {
            let mut iter = WorkerIter::new(
                ctx,
                vec![Some(b"stale".to_vec()), Some(b"unreachable".to_vec())],
            );
            iter.error_index = 1;
            iter.decode_error = Some(errors_new("retry source failure"));
            iter
        } else {
            WorkerIter::new(ctx, vec![Some(b"fresh".to_vec()), None, Some(vec![])])
        }
    });
    writer
        .WriteTableData(&text_meta("retry"), &mut data, 0)
        .unwrap();
    assert_eq!(replacements.load(Ordering::SeqCst), 1);
    assert!(old.closed.load(Ordering::SeqCst));
    assert_eq!(data.attempts.len(), 2);
    for attempt in data.attempts {
        assert!(attempt.source_closed.load(Ordering::SeqCst));
        assert!(attempt.closed.load(Ordering::SeqCst));
    }
    assert_eq!(ReadCounter(Some(&stats.errorCount)), 1.0);
    assert_eq!(ReadGauge(Some(&stats.finishedRowsGauge)), 3.0);
    assert_eq!(
        output(&store),
        vec![text_file(
            FileFormatSQLTextString,
            "retry",
            &["('fresh')", "(NULL)", "('')"]
        )]
    );
}

#[test]
fn test_attempt_closes_source_when_sql_metadata_is_unavailable() {
    let (mut writer, store, _) = test_writer(FileFormatSQLTextString);
    Arc::get_mut(&mut writer.conf).unwrap().SQL = "SELECT v".into();
    let mut data =
        WorkerData::new(|_, ctx| WorkerIter::new(ctx, vec![Some(b"unreachable".to_vec())]));
    let error = writer
        .WriteTableData(&text_meta("metadata"), &mut data, 0)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "raw rows unavailable for SQL query metadata"
    );
    assert!(data.attempts[0].source_closed.load(Ordering::SeqCst));
    assert!(data.attempts[0].closed.load(Ordering::SeqCst));
    assert_eq!(data.attempts[0].index.load(Ordering::SeqCst), 0);
    assert!(output(&store).is_empty());
    assert!(!writer.tctx.Done());
}
