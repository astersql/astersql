// Copyright 2026 AsterSQL.

use super::*;

struct Session;
impl QuerySession for Session {
    fn SelectAtSnapshot(
        &self,
        source: &importer::QuerySource,
        statement: &str,
        column_count: usize,
        memory_quota: i64,
    ) -> Result<SelectRows, errors::SharedError> {
        assert_eq!(source.ReadTS, 42);
        assert_eq!(statement, "import into t from select i from s");
        assert_eq!((column_count, memory_quota), (1, 4096));
        Ok(Box::new((0..1025).map(|i| vec![Datum::Int(i)])))
    }
}

fn run(
    context: execute::Context,
    sender: mpsc::SyncSender<importer::QueryChunk>,
) -> Result<(), errors::SharedError> {
    RunImportQuery(
        &Session,
        context,
        Arc::new(importer::QuerySource {
            ReadTS: 42,
            SchemaVersion: 1,
            EncodeTimestamp: 1,
            Tables: vec![],
            SessionStates: Default::default(),
            InMViewMaintenance: true,
        }),
        "import into t from select i from s",
        1,
        4096,
        QueryChunkSender::New(sender, PoolContext::background()),
    )
}

#[test]
fn direct_query_preserves_chunk_offsets_and_closes_output() {
    let (sender, receiver) = mpsc::sync_channel(2);
    run(Default::default(), sender).unwrap();
    let chunks: Vec<_> = receiver.into_iter().collect();
    assert_eq!(chunks.len(), 2);
    assert_eq!((chunks[0].row_id_offset, chunks[0].rows.len()), (0, 1024));
    assert_eq!((chunks[1].row_id_offset, chunks[1].rows.len()), (1024, 1));
    assert!(matches!(chunks[1].rows[0][0], Datum::Int(1024)));
}

#[test]
fn direct_query_reports_cancellation_and_closed_output() {
    let (sender, receiver) = mpsc::sync_channel(2);
    let context = execute::Context::default();
    context.cancel();
    assert!(
        run(context, sender)
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    assert!(receiver.recv().is_err());
    let (sender, receiver) = mpsc::sync_channel(1);
    drop(receiver);
    assert!(
        run(Default::default(), sender)
            .unwrap_err()
            .to_string()
            .contains("closed")
    );
}
