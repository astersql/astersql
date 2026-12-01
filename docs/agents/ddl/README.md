# DDL Execution: Read-First Index

TiDB DDL is **job-based** and **owner-driven**: a SQL DDL statement is converted into a persistent DDL *job*, then the **DDL owner** schedules and runs the job on workers, gradually changing schema states and waiting for schema version synchronization across TiDB nodes.

The most common mistake is to implement “DDL behavior” directly in `pkg/executor/` (SQL executor layer). That usually bypasses:

- Job persistence / owner failover (resumability).
- Schema state machine (`delete only` → `write only` → `reorg` → `public`).
- Schema version + diff update, and cluster-wide schema sync.
- MDL / lease based safety mechanisms.

This doc set is meant to be **the first thing to read** before touching DDL-related code.

## Caveat (debugging and drift)

- Debugging: You may use these docs as a starting point, but you **MUST** validate conclusions against code/tests. Treat unverified statements as hypotheses (avoid hallucination/outdated assumptions).
- Drift: If implementation and `docs/agents/ddl/*` diverge during design/development, you **MUST** update the docs to match reality and call it out in the PR/issue.

## Agent preflight (questions)

Before touching `pkg/ddl/`, answer these explicitly (write them down in the PR/issue if possible):

1. Is it **job-based** (persist/resume/failover) or a **metadata-only fast path**?
2. Does it require **schema state transitions** (and which ones), or can it stay `public` throughout?
3. Does it require a **reorg/backfill scan** (read/write workload), and what is the checkpoint/persistence point?
4. What are the **cancel/rollback** semantics? Which step(s) are reversible, and which need delete-range GC?
5. How does it affect **schema version + schema diff** and follower schema sync?
6. What are the **system tables** / durable metadata involved (`mysql.tidb_ddl_job`, `mysql.tidb_ddl_reorg`, ...)? Which fields must be backward compatible?
7. What is the **expected online behavior** (MDL / blocking, write conflicts, phase boundaries)?
8. What is the **minimal regression test** (unit/integration), and which failpoints can make it deterministic?


## Index (by task)

- Understand end-to-end call chain: `docs/agents/ddl/01-execution-flow.md`
- Job state machine / schema state machine / schema sync: `docs/agents/ddl/02-job-lifecycle.md`
- Any reorg/backfill (ingest, checkpoint, distributed backfill): `docs/agents/ddl/03-reorg-backfill.md`
- Where-to-change + test patterns: `docs/agents/ddl/04-dev-checklist.md`
- “Where is this implemented?” file map: `docs/agents/ddl/05-file-map.md`
- Add-index behavior (fast reorg, ingest, backfill-merge): `docs/agents/ddl/06-add-index.md`
- Modify-column behavior (reorg types, null/not-null, type change): `docs/agents/ddl/07-modify-column.md`
- Partition DDL (add/drop/truncate/reorganize/exchange): `docs/agents/ddl/08-partition-ddl.md`

## Operation index (jump table)

### Column DDL

- Modify column / change column: `model.ActionModifyColumn` → `docs/agents/ddl/07-modify-column.md`

### Index DDL

- Add index / add primary key: `model.ActionAddIndex`, `model.ActionAddPrimaryKey` → `docs/agents/ddl/06-add-index.md`

### Partition DDL

- Add/drop/truncate partition: `model.ActionAddTablePartition`, `model.ActionDropTablePartition`, `model.ActionTruncateTablePartition` → `docs/agents/ddl/08-partition-ddl.md`
- Reorganize / exchange partition: `model.ActionReorganizePartition`, `model.ActionExchangeTablePartition` → `docs/agents/ddl/08-partition-ddl.md`

## Mental model (one-minute skim)

1. `pkg/executor/ddl.go` (`DDLExec`) receives a DDL AST node and calls into the DDL module.
2. `pkg/ddl/executor.go` converts the statement to a `model.Job` (or multiple jobs), then **submits** it via `JobSubmitter`.
3. `JobSubmitter` allocates IDs, writes the job into `mysql.tidb_ddl_job`, and notifies the owner-side scheduler.
4. Only the **DDL owner** runs `jobScheduler`, which dispatches jobs into worker pools.
5. Workers run the job **step-by-step** (meta changes + schema state transitions), update global schema version, then wait for followers to sync.
6. When done, the job is moved to history; the submitting session is unblocked and returns success/failure.

## Execution flow diagram

```mermaid
sequenceDiagram
  participant S as Session
  participant X as DDLExec (pkg/executor/ddl.go)
  participant E as DDL executor (pkg/ddl/executor.go)
  participant J as JobSubmitter (pkg/ddl/job_submitter.go)
  participant T as mysql.tidb_ddl_job
  participant O as DDL Owner (jobScheduler)
  participant W as ddl workers
  participant V as Syncer (pkg/ddl/schemaver/syncer.go)

  S->>X: Execute DDL statement (AST)
  X->>E: ddl.Executor.*(stmt)
  E->>J: deliver job(s) via limit channel
  J->>T: allocate IDs + insert job record
  J-->>O: notifyNewJobSubmitted()
  O->>W: schedule & run job steps
  W->>V: OwnerUpdateGlobalVersion + WaitVersionSynced
  W->>T: move to history + delete from queue
  W-->>E: close jobDone channel / notify
  E-->>S: return result
```

## Database read-only restore exception

Ordinary SQL and unauthenticated internal sessions do not gain a read-only write
bypass from SUPER or from internal-SQL execution. An explicit
`RESTRICTED_REPLICA_WRITER_ADMIN` grant permits ordinary writes.

Trusted BR restore is a separate exception: SQL RESTORE first uses its existing
SUPER/RESTORE_ADMIN authorization, while standalone BR uses its trusted restore
entrypoint. Restore can recreate tables, replay incremental DDL, and restore
sequence state after the source database's ReadOnly flag has been restored.
Incremental DDL authorization covers its recorded write dependencies; other
restore operations authorize their current target database. The previous session
state is restored before return or reuse, without granting later SQL writes.
Releasing existing table locks is exempt from the read-only job check; acquiring
new locks retains that check.

The contract is implemented by `pkg/privilege/privilege.go`,
`pkg/executor/brie_utils.go`, and
`br/pkg/restore/internal/prealloc_db/db.go`. Boundary coverage lives in
`TestBRIECreateTable/TrustedRestoreReadOnlyBoundary` and
`TestCreateTablesWithPlanPreservesSourceMetadata`. Incremental DDL replay and
cross-database authorization boundaries are covered by `TestDB_ExecDDL2`.

## Diagnostic schema loading

Diagnostic mode continues to use the ordinary Etcd schema syncer. The Domain
schema-sync loop and InfoSchema reloads remain active so a diagnostic instance
can load the existing schema, while MDL checking is skipped. Diagnostic startup
requires an already bootstrapped keyspace and reads persisted startup settings
without writing them back.

`serverinfo.Syncer` does not register or refresh server and topology records in
diagnostic mode; the independent Domain server-ID lease remains active. Its
server-info sync loop returns immediately, also skipping that loop's
min-start-ts reporting.

Diagnostic session bootstrap calls `Domain.StartDiagnostic` instead of
`Domain.Start`, bypassing `DDL.Start` and its execution resources. `DDL.Start`,
`EnableDDL`, and `DisableDDL` themselves have no diagnostic-mode guard;
`SwitchMDL` returns `diagnosticmode.ErrDDLNotAllowed`. Cross-keyspace runtimes
skip server-info, MDL, and min-job-ID refresher background loops in diagnostic
mode.

## Code map (where to look first)

### Front-end (SQL executor layer)

- `pkg/executor/ddl.go`: `type DDLExec`, `(*DDLExec).Next` dispatches AST → DDL module; handles transaction boundary and converts schema-outdated errors.

### DDL module (job-based execution)

- `pkg/ddl/ddl.go`: `NewDDL` wires everything; `(*ddl).Start` starts submit loop and campaigns owner.
- `pkg/ddl/executor.go`: `type Executor` (called by SQL layer); converts statements → jobs; `DoDDLJobWrapper` waits for job completion.
- `pkg/ddl/job_submitter.go`: `type JobSubmitter` batches submission, allocates IDs, inserts into job table, and notifies scheduler.
- `pkg/ddl/job_scheduler.go`: owner-only scheduler; `ownerListener.OnBecomeOwner` starts `jobScheduler` and worker pools.
- `pkg/ddl/job_worker.go`: worker logic; `transitOneJobStep` / `runOneJobStep` drive state transitions and meta updates.
- `pkg/ddl/schema_version.go` + `pkg/ddl/job_worker.go:updateGlobalVersionAndWaitSynced`: global schema version update + `WaitVersionSynced`.
- `pkg/ddl/schemaver/syncer.go`: `type Syncer` implements schema version synchronization (etcd-based).
- `pkg/ddl/systable/manager.go`: storage access for job/MDL related system tables.

### Cluster integration

- `pkg/domain/domain.go`: creates DDL via `ddl.NewDDL(...)`; initializes infosync + schema syncer, and orchestrates startup order.

## Reading order

1. `docs/agents/ddl/01-execution-flow.md` — end-to-end call chain and responsibilities.
2. `docs/agents/ddl/02-job-lifecycle.md` — job/version/state machines, schema sync, owner/failover.
3. `docs/agents/ddl/03-reorg-backfill.md` — reorg/backfill and distributed backfill overview.
4. `docs/agents/ddl/04-dev-checklist.md` — where-to-change, testing, and common pitfalls.
5. `docs/agents/ddl/05-file-map.md` — quick “where is this implemented?” map inside `pkg/ddl/`.
6. `docs/agents/ddl/06-add-index.md` — add-index deep dive (fast reorg, ingest, backfill-merge).
7. `docs/agents/ddl/07-modify-column.md` — modify-column deep dive (reorg types, state machine).
8. `docs/agents/ddl/08-partition-ddl.md` — partition DDL deep dive (state machine, reorg, GC).

## Related design docs (deep dives)

- Distributed DDL reorg: `docs/design/2022-09-19-distributed-ddl-reorg.md`
- Add index acceleration / ingest: `docs/design/2022-06-07-adding-index-acceleration.md`
- Multi-schema change: `docs/design/2022-04-15-multi-schema-change.md`
- Pause/Resume DDL: `docs/design/2023-04-15-ddl-pause-resume.md`
- Pause user DDL while upgrading: `docs/design/2023-04-11-pause-user-ddl-when-upgrading.md`
- Dist task framework: `docs/design/2023-04-11-dist-task.md`

## Rust internal transactional CREATE TABLE prototype

The Go owner/worker flow above remains the normal DDL contract. The Rust
PostgreSQL public entry still rejects transaction-block DDL. Internal
`ConcreteSession` execution supports ordinary persistent CREATE TABLE on its
existing user transaction: `DdlMetadataService::stage_create_table` writes the
canonical table metadata and schema version without committing, and the session
writes the durable DDL history entry on that same transaction. A private schema
allows the creator's subsequent DML to resolve the table. Other sessions continue
to use committed metadata. User COMMIT publishes the schema after KV commit;
ROLLBACK discards metadata, history and rows together. Ordinary persistent PG
CREATE also captures the session PG XID in `TableInfo.PostgreSQLCatalogRowVersions`
for independently identified relation, attribute, index-relation and constraint
rows. These initial generation/XID facts share the same metadata write and are
discarded on rollback or disconnect; legacy rows stay unknown. Ordinary PG table
grants rewrite only the known relation version, including
repeated same-value grants. Column rename updates only the known target attribute
version in the canonical write. Synchronous ADD INDEX certifies its independent
initial relation version after backfill, retaining it on completion retries.
Catalog wire projection remains a separate follow-up step.
Existing transaction MDL
is retained until the user transaction ends. MySQL keeps its implicit DDL commit.

The creator's INFORMATION_SCHEMA table, column and constraint reads use the
same private schema. For PostgreSQL default-namespace ordinary tables those
three views expose `public` rather than the storage database name, and integer
columns report `integer`. PG catalog providers request the session snapshot
through its worker, so `pg_class` joins also see the creator's pending table.
Other connections read committed metadata; rollback removes the private
snapshot and permits immediate name reuse. The focused visibility tests cover
both the internal session and the existing server catalog provider.

This internal path excludes temporary tables, partitioning, foreign keys,
identity sequences, TTL, explicit region splitting, placement and external
storage attributes. It does not enlist general DDL owner jobs into user
transactions. Its focused regression tests live in
`pkg/session/runtime/pg12_ddl_probe_test.rs`; the real PostgreSQL reference is
collected independently by `pkg/server/testdata/pg12_transaction_libpq.py`.

## Rust PostgreSQL relation ownership

The Rust PostgreSQL catalog stores a creating role ID on table, view and sequence
metadata. Legacy native relations have no implicit PG owner; an administrator
can adopt one with `ALTER TABLE ... OWNER TO ...`. This is a metadata-only change
through `DdlMetadataService::set_postgresql_owner` and the normal Domain metadata
publication path, preserving relation and index IDs and requiring no backfill.
The public PostgreSQL entry still rejects this DDL inside a transaction block.
Native physical partitions do not establish PG partitioned-relation semantics;
PG `PARTITION BY` / `PARTITION OF` DDL is rejected before native parsing or writes,
and a native partition's `pg_class.relkind` projection is rejected rather than
reported as `p` or `I`. Ordinary identities and unrelated relations remain readable.

## Rust PostgreSQL column nullability

The PostgreSQL listener translates `ALTER COLUMN ... DROP NOT NULL` to an
explicit `NULL` column option. An empty option list has a different purpose:
a type-only ALTER preserves the existing constraints. The runtime PostgreSQL
MODIFY COLUMN path scans the shared stored rows before strengthening a nullable
column to NOT NULL and returns SQLSTATE `23502` before metadata publication if
any value is NULL. Published column flags remain the source of
`pg_attribute.attnotnull`; catalog reads do not infer constraints from samples.
Focused coverage is in `pg13_010_contract`, `pg13_010_differential`, and
`pg13_010_not_null_rejects_existing_null_before_publication`.

## Rust PostgreSQL synchronous index publication

The native ADD INDEX path can publish StatePublic before relational backfill.
PostgreSQL catalog valid/ready fields therefore also require the persisted
IndexInfo.PostgreSQLBuildComplete fact. PG empty-table creation records it in
the atomic table publication; PG ADD INDEX records it through
Domain::ddl_complete_postgresql_index only after backfill_relational_index
succeeds. Legacy indexes without that evidence refuse related PG projections;
reads never migrate metadata. Backfill-merge and transitional native states do
not establish PostgreSQL concurrent-index semantics. The focused catalog and
libpq coverage is pg13_017_contract / pg13_017_differential.

## Rust PostgreSQL CHECK and NOT NULL catalog facts

PG CREATE TABLE captures supported CHECK syntax directly from the parser AST in
`TableInfo.PostgreSQLChecks`, with persistent column IDs rather than name tokens.
The catalog and PG write validation render that same bound syntax against the
current table metadata, so column rename preserves both dependency identity and
execution. Unsupported syntax is rejected before publication; legacy native
CHECK strings are not treated as bound PostgreSQL expressions. `conbin` has
pg_node_tree metadata but refuses CHECK values until a genuine PG node-tree
conversion exists. This does not prevent reconstructable CHECK definitions.

`ColumnInfo.PostgreSQLNotNull` stores the declaration name and generation, retained
when DROP NOT NULL clears the column flag. SET NOT NULL validates existing rows
and advances the generation before metadata publication. PG18 `contype=n` rows
use this durable identity and the existing attribute-slot mapping; legacy flags
alone do not establish PG constraint identities. CHECK, NOT NULL, FK and handle
primary identities occupy disjoint local-ID classes. Focused tests are
`pg13_020_contract` and `pg13_020_differential` in the server test modules.

## Rust PostgreSQL generated expression provenance

PG CREATE TABLE admits a bounded generated expression: a plain `integer` column
plus an `integer` constant, with an `integer` result, in STORED or VIRTUAL mode.
It captures the declaration in `ColumnInfo.PostgreSQLGenerated` using the existing
`PostgreSQLCheckExpression` representation and stable column IDs. Other syntax is
rejected before metadata publication. Legacy native expression strings are not
converted during catalog reads.

The existing default identity allocator also assigns generated definitions a
persistent `PostgreSQLDefaultID`. A column rename preserves that identity and
regenerates the native expression and dependency names from the bound definition
in the same metadata publication. INSERT, UPDATE and VIRTUAL reads continue to
use the existing generated column evaluator. PG VIRTUAL values are omitted from
physical rows; their integer range conversion is checked when the generated
column is consumed, so an unused VIRTUAL value cannot reject a base-column read.
The PG catalog emits VAR/OPEXPR
nodes using persistent attribute slots; deparsing requires the matching current
relation and bound definition. Focused tests are `pg13_024_contract` and
`pg13_024_differential` in the existing server test modules.

## Rust PostgreSQL bound view definitions

PG CREATE VIEW captures a bounded single-table SELECT or literal projection in
`TableInfo.PostgreSQLView`. It reuses `PostgreSQLCheckExpression` for stable column
IDs, records the base relation ID and dependency/output types, and retains
`ViewInfo` source, explicit column names and CHECK OPTION provenance. Creation
uses the existing result-type binder instead of executing the view to infer its
columns. Unsupported replacement definitions are validated before dropping the
old view.

Catalog deparsing and the existing SELECT executor render that same binding
against the current database snapshot. PG output uses logical schema names and
quoted identifiers; native execution uses the existing physical storage names.
Renamed columns preserve their dependency identity. Missing dependencies or
changed types refuse rather than resolving a new object with the old name.
Authenticated view reads and source binding reuse the existing SELECT privilege
check. Legacy/native views retain native execution but do not establish a PG
reconstructable definition. This bounded path does not introduce arbitrary query
conversion, a dependency graph, or CHECK OPTION write enforcement.
The parser retains whether CHECK OPTION was explicitly declared, and the bound
view persists that fact; an omitted native default does not become CASCADED.
Fresh bounded PG view creation also publishes `NoInsteadOfTriggers=Some(true)`;
trigger DDL remains unsupported. Historical definitions without that fact refuse
trigger flag projections rather than infer absence. `information_schema.views`
reuses the bound definition and effective owner roles, while its update/insert
flags analyze the accepted projection grammar. CHECK OPTION reports stored
declaration provenance; this increment adds no view-write enforcement. Focused
binding tests are `pg13_025_contract`, `pg13_025_differential`, and
`pg13_025_view_binding_uses_shared_executor`; standard view coverage is
`pg13_032_contract` and `pg13_032_differential`.


PG view replacement now uses `DdlMetadataService::replace_postgresql_view` in a
single canonical metadata transaction. Existing output columns must keep their
names and types; trailing columns may be appended with new attribute identities.
The relation ID, existing attribute slots, owner and other stored relation facts
remain unchanged. Invalid replacements leave the original definition published.
The native MySQL replacement path retains its existing behavior.

The bounded PG `ALTER VIEW ... RENAME TO` adapter checks the view and owner, then
uses the existing standalone rename publication chain. Exact names and stored
namespace identities survive rename. Catalog queries parsed before a committed
replacement, rename or drop/recreate read current metadata on new Execute; an
already materialized portal keeps its existing snapshot. Focused coverage is
`pg13_026_contract`, `pg13_026_differential`, and the domain test
`pg13_026_view_replacement_is_atomic_and_preserves_attributes`.

## Rust PostgreSQL sequence declarations

The bounded PG sequence adapter carries an explicit smallint/integer/bigint
(or default bigint) declaration into `execute_create_sequence_declared`.
`TableInfo.PostgreSQLSequenceType` and validated parameters are published in the
same existing `ddl_create_table` operation. PG parameter validation admits the
full signed type endpoints; native CREATE SEQUENCE retains Go-compatible native
validation. Both paths reuse the canonical sequence allocator. No read migrates
legacy metadata or infers a declaration from selected min/max values.

`pg_sequence.seqtypid` consumes that fact. Identity sequences instead use the
owning column's declared type through its durable `SequenceID` association in the
same snapshot. Native sequences keep their native bigint contract; historical
PG independent sequences lacking provenance refuse the type projection rather
than silently acquire a declaration. Introspection never allocates values.
Focused coverage is `pg13_027_contract`, `pg13_027_differential`, and the model
serialization test `pg13_027_sequence_declaration_survives_serialization`.

## Rust PostgreSQL sequence ownership

The bounded PG sequence adapter persists `OWNED BY` as a relation ID and column
ID in `TableInfo.PostgreSQLSequenceOwner`. Creation and ownership changes validate
the current target, owner and namespace inside the canonical metadata transaction.
`OWNED BY NONE` clears that association. The catalog maps it to an `a` edge using
the existing stable attribute slots and preserves the independent namespace `n`
edge; namespace identity comes from the sequence's stored namespace.

Table/column renames preserve the reference. Exact-ID and native table drops,
and column drops, remove owned sequences in the same metadata publication.
Identity sequences continue to use `ColumnInfo.PostgreSQLIdentity.SequenceID`
and `i` edges; direct sequence drops remain protected. On an identity table,
ordinary PostgreSQL indexes on non-generated columns reuse the synchronous
index publication path. Renaming an ordinary column updates its index and
foreign-key references in the existing metadata publication. SET DEFAULT on
an ordinary column replaces the current default and its catalog identity,
preserving the original default for rows that predate that column. These
operations preserve the owning column ID and its internal sequence.
Implicit PostgreSQL primary-key names are assigned in the same catalog write
as table creation, respecting names in the namespace and surviving rename.

Alongside DROP COLUMN,
the bounded adapter accepts one `ALTER TABLE ... ALTER COLUMN ... SET` identity
option per statement: GENERATED ALWAYS/BY DEFAULT, START, INCREMENT, MINVALUE,
MAXVALUE, CYCLE or NO CYCLE. `alter_postgresql_identity` validates and publishes
the owning column and its real internal sequence atomically. START updates the
declaration without restarting the allocator. Positive increments and CACHE 1
retain the existing allocation boundary; compound changes, RESTART and general
sequence ALTER options retain their capability gates. `information_schema.columns`
resolves fields 34–40 through that same Execute snapshot and durable SequenceID,
never through AUTO_INCREMENT or the current allocation watermark. PostgreSQL 18.6
returns identity_cycle=NO for ordinary columns as well; their other identity
configuration fields are NULL. PG sequence initialization preserves an uncalled
start marker and subsequent allocation advances from the water level, so changing
START does not realign an already used sequence. Native sequence alignment remains
unchanged. Focused task 36
coverage includes `pg13_036_contract`, `pg13_036_differential`,
`pg13_036_identity_alteration_runtime` and `pg13_036_identity_alteration_is_atomic`.
These metadata changes use the current canonical fast path, without a new dependency graph or
backfill. Focused coverage is `pg13_028_contract`, `pg13_028_differential`, and
`pg13_028_sequence_owner_publication_is_atomic`.

## Rust PostgreSQL standard column sizes

`information_schema.columns` derives scalar lengths and precision from the same
PG OID/typmod as `pg_attribute`, including UTF8 octet limits and interval fields.
A bounded view's plain PG column projection now copies the source declaration,
including varchar length, numeric scale and temporal precision, into its existing
stored binding. Literal expressions retain the prior inference rules. The source
column dependency and type checks still apply; this adds no new query grammar or
view-write support. Numeric CREATE TABLE declarations reuse the existing numeric
modifier validator before metadata allocation/publication. Focused coverage is
`pg13_034_contract`, `pg13_034_differential`, and the two `pg13_034` source tests in
`pkg/session/runtime/source_test.rs`. Missing PG column collation identity refuses
only that projection; native collation names are not substituted.

## Rust PostgreSQL standard column definitions

`information_schema.columns` reuses ordinary defaults and bound generated
expressions from the shared column model. Generated expressions appear only in
`generation_expression`; ordinary defaults appear only in `column_default`.
The structural `is_updatable` analysis follows a bound view projection to its
base column and excludes calculated expressions; visibility still uses effective
column privileges independently.
PG CREATE VIEW additionally accepts an integer column plus an integer constant,
using the existing bound expression, evaluator and metadata publication path.
Its stored result declaration is integer; the existing bound column read
conversion enforces int4 range when consuming that projection. Other computed
view grammar retains its existing gate. SET/DROP DEFAULT preserves PG integer declarations without
introducing native display widths, so existing bound views remain valid.
Focused tests are `pg13_035_contract`,
`pg13_035_differential`, and
`pg13_035_computed_view_keeps_bound_integer_projection`.

## 2026-11-06 Rust PostgreSQL referential constraint metadata

`information_schema.referential_constraints` consumes the shared FK's supporting
index identity and referenced relation identity to find the parent primary/unique
constraint. An independent unique index leaves all three parent constraint fields
NULL. The existing authenticated constraint visibility check also applies here.

The existing foreign key engine rejects temporary tables. The PG adapter now
rejects temporary table FK declarations with `0A000` before name binding or
metadata publication, preserving that execution boundary. Explicit FK deferrability
also returns `0A000` before the native parser instead of a syntax error. It does not register
synthetic temporary FK rows. Focused tests are `pg13_039_contract`,
`pg13_039_differential`, and `pg13_039_referential_constraints_upgrade_is_explicit`.
