# PG19 GORM Real-Client Workflow (Tasks 21–25)

本说明记录大计划 19 中 GORM 真实客户端 5 个场景（任务 21–25）的锁定依赖、固定配置、运行命令、`case_id` 映射、脱敏证据索引和当前验证限制。

## 锁定版本与独立测试夹具

独立夹具目录：[pg19_gorm](file:///Users/Shared/work/dir/data/codes/astersql-tidb/pkg/server/testdata/pg19_gorm/)（不引入仓库根 `go.mod` / `go.sum` 依赖漂移）：

- Go 运行时目标版本：`Go 1.25.14`（执行前由 `runtime.Version()` 采集冻结；模块最低声明 `go 1.21`）
- `gorm.io/gorm`: `v1.25.12`
- `gorm.io/driver/postgres`: `v1.5.9`
- `github.com/jackc/pgx/v5`: `v5.5.5`
- 传递锁定依赖见 [go.mod](file:///Users/Shared/work/dir/data/codes/astersql-tidb/pkg/server/testdata/pg19_gorm/go.mod) 与 [go.sum](file:///Users/Shared/work/dir/data/codes/astersql-tidb/pkg/server/testdata/pg19_gorm/go.sum)
- 参考端目标：`PostgreSQL 18.6`（运行时严格校验 `SELECT current_setting('server_version')` 以 `18.6` 开头；不接受 `18.4` 替代）
- 运行期防漂移：`main.go` 通过 `debug.ReadBuildInfo()` 校验实际加载的 `gorm.io/gorm`、`gorm.io/driver/postgres`、`github.com/jackc/pgx/v5` 版本与锁定版本完全一致，漂移即 fail-closed。

## 固定 GORM 与连接池配置

- 模型定义（[main.go](file:///Users/Shared/work/dir/data/codes/astersql-tidb/pkg/server/testdata/pg19_gorm/main.go)）：
  - `ID int32`：`gorm:"column:id;primaryKey;autoIncrement:false"`
  - `V *string`：`gorm:"column:v"`
  - 无时间戳、无软删除、无钩子、不使用 `AutoMigrate`；隔离表 `public.pg19_m_<case>_<run_id>` 由独立管理连接在事务外执行 `CREATE TABLE ... (id integer PRIMARY KEY, v text)` 创建。
- GORM / Dialector 配置：
  - `gorm.Config{SkipDefaultTransaction: true, PrepareStmt: false, DisableNestedTransaction: true, Logger: <captureLogger>}`
  - `postgres.Config{PreferSimpleProtocol: false}`
  - 自定义 `logger.Interface` 仅捕获非敏感 SQL/行数/耗时/SQLSTATE，禁止输出或落盘原始 DSN 与凭据。
- `database/sql` 连接池配置：
  - `SetMaxOpenConns(2)`、`SetMaxIdleConns(1)`
  - `pool_cleanup` 在 `sqlDB.Close()` 后于 `cleanup_timeout_seconds` 内轮询 `sqlDB.Stats()` 验证 `InUse == 0 && OpenConnections == 0`（不以进程退出替代连接池回收证据）。
- 固定会话参数：`client_encoding=UTF8`、`TimeZone=UTC`、`search_path=public`。
- Rust 启动命令：在 `pkg/server/testdata/pg19_gorm` 目录以 `<go_bin> run -mod=readonly . --case <slug>` 启动（优先 `PG19_CONFIG.runtime_path`，否则 `"go"`）。

## Case 映射与精确运行命令

运行前 `PG19_CONFIG` 必须指向本轮私有绝对路径 JSON 配置文件（包含 `reference_dsn`、`evidence_dir`、`run_id`、`timeout_seconds`、`cleanup_timeout_seconds`，`tikv` 模式另需 `aster_dsn`、`mysql_host`、`mysql_port`）。

| 任务 | Case Slug | `case_id` | Rust 测试函数（[pg_client19_gorm_test.rs](file:///Users/Shared/work/dir/data/codes/astersql-tidb/pkg/server/pg_client19_gorm_test.rs)） |
| --- | --- | --- | --- |
| 21 | `insert_read` | `pg19_gorm_insert_read` | `pg_client19_gorm_test::pg19_gorm_insert_read` |
| 22 | `update_empty` | `pg19_gorm_update_empty` | `pg_client19_gorm_test::pg19_gorm_update_empty` |
| 23 | `rollback` | `pg19_gorm_rollback` | `pg_client19_gorm_test::pg19_gorm_rollback` |
| 24 | `error_recovery` | `pg19_gorm_error_recovery` | `pg_client19_gorm_test::pg19_gorm_error_recovery` |
| 25 | `pool_cleanup` | `pg19_gorm_pool_cleanup` | `pg_client19_gorm_test::pg19_gorm_pool_cleanup` |

### Local 模式（`CreateAnalyzeSession` 测试存储 + `InsecureRootOnly`）

```bash
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_insert_read -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_update_empty -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_rollback -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_error_recovery -- --exact --nocapture --test-threads=1
PG19_BACKEND=local cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_pool_cleanup -- --exact --nocapture --test-threads=1
```

### RealTiKV 模式（已授权隔离 RealTiKV 服务，禁止回退 `local`）

```bash
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_insert_read -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_update_empty -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_rollback -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_error_recovery -- --exact --nocapture --test-threads=1
PG19_BACKEND=tikv cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_pool_cleanup -- --exact --nocapture --test-threads=1
```

### 夹具契约与命令构造聚焦单测

```bash
cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_fixture_files_and_locked_versions -- --exact
cargo test --locked -p astersql-server --lib pg_client19_gorm_test::pg19_gorm_command_construction_and_runtime_resolution -- --exact
```

## 脱敏证据目录结构索引

每次运行写入 `<evidence_dir>/<run_id>/<case_id>/`（仅含脱敏 DSN、无凭据明文）：

- `harness-config-redacted.json`：Rust 侧脱敏配置快照（由 [pg_client19_support_test.rs](file:///Users/Shared/work/dir/data/codes/astersql-tidb/pkg/server/pg_client19_support_test.rs) 生成）
- `environment.json`：Go 运行时版本、`debug.ReadBuildInfo()` 依赖版本校验、`go.mod`/`go.sum`/`main.go` SHA-256、GORM 与连接池冻结配置、两端 `server_version`/`version()`/会话参数/独立表 OID 映射
- `reference.jsonl`：PostgreSQL 18.6 参考端逐步记录（原始占位符 SQL、参数类型/NULL 绑定、`RowsAffected`、返回路径、`pg_backend_pid()`、事务边界与 `I/T/E` 状态、错误链与 `*pgconn.PgError`/SQLSTATE、原生 SQL 观测行与列元数据、`sqlDB.Stats()`、logger trace）
- `aster.jsonl`：AsterSQL 端对应逐步记录
- `cleanup.json`：`finally` 清理结果（活跃事务回滚、池关闭与排空、`DROP TABLE` 及 `information_schema.tables` 不存在确认、管理连接关闭）
- `summary.json`：汇总结论与统计（`case_id`、`passed`、`cleanup_ok`、`discovered`、`executed`、`effective`、`failed`、`exceptions`、`timeouts`、`skipped`、`assertions`、各证据文件 SHA-256、分离保留 `primary_error` 与 `cleanup_error`）
- `mysql-health.json`、`child-exit.json`、`rust-cleanup.json`：Rust 侧同 Server MySQL 前/中/后探针、子进程退出状态与本地服务/端口/PG 资源回收证据

## 当前状态与限制

- **验证延迟至统一回归**：按 `do-task-plans-speed` 协议，本批次仅完成代码、夹具与单元测试编写，尚未在本会话中执行 `cargo test`、`go run`、`make lint`、`git diff --check` 或 `local`/`tikv` 实测；未声明任何端到端测试已通过。
- **认证范围**：`local` 模式使用 `CreateAnalyzeSession` 测试存储与 `InsecureRootOnly` 开发认证；生产 TLS/SCRAM 需依赖大计划 15/16 已交付接口与外部受控环境。
- **性能未测**：本工作流仅面向功能正确性、协议/错误语义与资源回收验收，不作性能承诺。
