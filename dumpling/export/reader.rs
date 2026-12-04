// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc. Licensed under Apache-2.0.

use std::ops::Range as ByteRange;
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread::{Scope, ScopedJoinHandle};

const READ_BATCH_COUNT: usize = 3;
const READ_BATCH_ROWS: usize = 256;
const READ_BATCH_BYTES: usize = 1024 * 1024;
const READ_CANCEL_POLL: Duration = Duration::from_millis(10);

#[derive(Default)]
struct ReadBatch {
    data: Vec<u8>,
    cells: Vec<Option<ByteRange<usize>>>,
    rows: usize,
}

impl ReadBatch {
    fn would_overflow(&self, row_bytes: usize) -> bool {
        self.rows > 0 && self.data.len() + row_bytes > READ_BATCH_BYTES
    }

    fn append(&mut self, row: &[Option<Vec<u8>>], row_bytes: usize) {
        if self.data.capacity() == 0 && row_bytes > 0 {
            self.data.reserve(READ_BATCH_BYTES.max(row_bytes));
        }
        for cell in row {
            self.cells.push(cell.as_ref().map(|bytes| {
                let start = self.data.len();
                self.data.extend_from_slice(bytes);
                start..self.data.len()
            }));
        }
        self.rows += 1;
    }

    fn full(&self) -> bool {
        self.rows == READ_BATCH_ROWS || self.data.len() >= READ_BATCH_BYTES
    }

    fn decode(&self, index: usize, args: &mut [RawBytes], row: &mut dyn RowReceiver) {
        let start = index * args.len();
        let cells = &self.cells[start..start + args.len()];
        for (arg, cell) in args.iter_mut().zip(cells) {
            if let Some(range) = cell {
                let bytes = arg.0.get_or_insert_with(Vec::new);
                bytes.clear();
                bytes.extend_from_slice(&self.data[range.clone()]);
            } else {
                arg.0 = None;
            }
        }
        row.BindAddress(args);
    }

    fn reset(&mut self) {
        self.rows = 0;
        self.cells.clear();
        if self.data.capacity() > READ_BATCH_BYTES {
            self.data = Vec::new();
        } else {
            self.data.clear();
        }
    }
}

enum ReadResult {
    Batch(ReadBatch),
    DecodeError(Error),
    End(Option<Error>),
}

fn receive_read_result<T>(ctx: &tcontext::Context, rx: &Receiver<T>) -> Option<T> {
    // Dumpling's Rust context provides a cancellation flag, so wait with a bounded timeout.
    while !ctx.Done() {
        match rx.recv_timeout(READ_CANCEL_POLL) {
            Ok(value) => return Some(value),
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    None
}

fn publish_read_result(
    ctx: &tcontext::Context,
    results: &SyncSender<ReadResult>,
    result: ReadResult,
) -> bool {
    !ctx.Done() && results.send(result).is_ok()
}

fn produce_read_batches(
    ctx: &tcontext::Context,
    iter: &mut dyn SQLRowIter,
    cols: usize,
    decode: bool,
    pool: Receiver<ReadBatch>,
    results: SyncSender<ReadResult>,
) {
    let mut row = RowReceiverArr {
        bound: false,
        data: vec![None; cols],
    };
    let mut pending: Option<ReadBatch> = None;
    let end = loop {
        if ctx.Done() {
            return;
        }
        if !iter.HasNext() {
            break ReadResult::End(iter.Error());
        }
        let Some(mut batch) = pending.take().or_else(|| receive_read_result(ctx, &pool)) else {
            return;
        };
        if decode && let Err(error) = iter.Decode(&mut row) {
            pending = Some(batch);
            break ReadResult::DecodeError(error);
        }
        let values = if decode { row.rawValues() } else { &[] };
        let row_bytes = values.iter().flatten().map(Vec::len).sum();
        if batch.would_overflow(row_bytes) {
            if !publish_read_result(ctx, &results, ReadResult::Batch(batch)) {
                return;
            }
            let Some(empty) = receive_read_result(ctx, &pool) else {
                return;
            };
            batch = empty;
        }
        batch.append(values, row_bytes);
        iter.Next();
        if batch.full() {
            if !publish_read_result(ctx, &results, ReadResult::Batch(batch)) {
                return;
            }
        } else {
            pending = Some(batch);
        }
    };
    if let Some(batch) = pending
        && batch.rows > 0
        && !publish_read_result(ctx, &results, ReadResult::Batch(batch))
    {
        return;
    }
    publish_read_result(ctx, &results, end);
}

// One producer owns the source iterator. The consumer recycles each batch only after
// its final row, and carries the same cursor across output files.
struct TableDataReader<'scope> {
    ctx: tcontext::Context,
    cancel: tcontext::CancelFunc,
    pool: Option<SyncSender<ReadBatch>>,
    results: Option<Receiver<ReadResult>>,
    producer: Option<ScopedJoinHandle<'scope, Result<()>>>,
    current: Option<ReadResult>,
    row_index: usize,
    args: Vec<RawBytes>,
}

impl<'scope> TableDataReader<'scope> {
    fn new<'env>(
        scope: &'scope Scope<'scope, 'env>,
        ctx: tcontext::Context,
        cancel: tcontext::CancelFunc,
        meta: &dyn TableMeta,
        ir: &'scope mut dyn TableDataIR,
    ) -> Self {
        let (pool_tx, pool_rx) = sync_channel(READ_BATCH_COUNT);
        let (result_tx, result_rx) = sync_channel(READ_BATCH_COUNT);
        for _ in 0..READ_BATCH_COUNT {
            pool_tx.send(ReadBatch::default()).unwrap();
        }
        let is_selected = !meta.SelectedField().is_empty();
        let cols = if is_selected {
            meta.ColumnTypes().len()
        } else {
            0
        };
        let source_ctx = ctx.clone();
        let producer = scope.spawn(move || {
            if source_ctx.Done() {
                return Ok(());
            }
            let mut iter = ir.Rows();
            produce_read_batches(
                &source_ctx,
                iter.as_mut(),
                cols,
                is_selected,
                pool_rx,
                result_tx,
            );
            iter.Close()
        });
        Self {
            ctx,
            cancel,
            pool: Some(pool_tx),
            results: Some(result_rx),
            producer: Some(producer),
            current: None,
            row_index: 0,
            args: vec![RawBytes(None); cols],
        }
    }

    fn load_next(&mut self) {
        self.row_index = 0;
        self.current = self
            .results
            .as_ref()
            .and_then(|rx| receive_read_result(&self.ctx, rx));
    }
}

impl SQLRowIter for TableDataReader<'_> {
    fn HasNext(&self) -> bool {
        !self.ctx.Done()
            && matches!(
                self.current,
                Some(ReadResult::Batch(_) | ReadResult::DecodeError(_))
            )
    }

    fn Decode(&mut self, row: &mut dyn RowReceiver) -> Result<()> {
        if let Some(error) = self.Error() {
            return Err(error);
        }
        match &self.current {
            Some(ReadResult::Batch(batch)) => {
                batch.decode(self.row_index, &mut self.args, row);
                Ok(())
            }
            Some(ReadResult::DecodeError(error)) => Err(error.clone()),
            _ => Err(errors_new("buffered row iterator has no current row")),
        }
    }

    fn Next(&mut self) {
        if self.ctx.Done() {
            return;
        }
        match self.current.as_mut() {
            Some(ReadResult::Batch(batch)) => {
                self.row_index += 1;
                if self.row_index == batch.rows {
                    let Some(ReadResult::Batch(mut batch)) = self.current.take() else {
                        unreachable!()
                    };
                    batch.reset();
                    // The pool has room for the batch held by the consumer. The producer
                    // may already have released its end after publishing a terminal result.
                    let _ = self.pool.as_ref().unwrap().send(batch);
                    // Expose terminal errors immediately at a file boundary. A decode
                    // error remains on the next row until it is decoded or advanced.
                    self.load_next();
                }
            }
            Some(ReadResult::DecodeError(error)) => {
                self.current = Some(ReadResult::End(Some(error.clone())));
            }
            _ => {}
        }
    }

    fn Error(&self) -> Option<Error> {
        if let Some(error) = self.ctx.Err() {
            return Some(errors_new(error.to_string()));
        }
        match &self.current {
            Some(ReadResult::End(error)) => error.clone(),
            _ => None,
        }
    }

    fn Close(&mut self) -> Result<()> {
        self.cancel.call();
        self.pool.take();
        self.results.take();
        if let Some(producer) = self.producer.take() {
            producer
                .join()
                .map_err(|_| errors_new("table data producer panicked"))??;
        }
        Ok(())
    }
}

impl Drop for TableDataReader<'_> {
    fn drop(&mut self) {
        let _ = self.Close();
    }
}
