// Copyright 2026 AsterSQL.

package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"runtime"
	"runtime/debug"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/stdlib"
	"gorm.io/driver/postgres"
	"gorm.io/gorm"
	"gorm.io/gorm/logger"
)

const (
	expectedGormVersion     = "v1.25.12"
	expectedPostgresVersion = "v1.5.9"
	expectedPgxVersion      = "v5.5.5"
	expectedRefPGPrefix     = "18.6"
	poolMaxOpenConns        = 2
	poolMaxIdleConns        = 1
)

// Pg19Model is the minimal ORM model for PG19 GORM workflow verification:
// explicit non-autoIncrement primary key, nullable text pointer, no timestamps,
// no soft-delete, and no hooks.
type Pg19Model struct {
	ID int32   `gorm:"column:id;primaryKey;autoIncrement:false"`
	V  *string `gorm:"column:v"`
}

type pg19Config struct {
	Backend               string  `json:"backend"`
	ClientFamily          string  `json:"client_family"`
	CaseSlug              string  `json:"case_slug"`
	CaseID                string  `json:"case_id"`
	ReferenceDSN          string  `json:"reference_dsn"`
	AsterDSN              string  `json:"aster_dsn"`
	MysqlHost             string  `json:"mysql_host"`
	MysqlPort             int     `json:"mysql_port"`
	MysqlDatabase         string  `json:"mysql_database"`
	ClientPath            *string `json:"client_path"`
	DriverPath            *string `json:"driver_path"`
	RuntimePath           *string `json:"runtime_path"`
	EvidenceDir           string  `json:"evidence_dir"`
	RunID                 string  `json:"run_id"`
	TimeoutSeconds        int     `json:"timeout_seconds"`
	CleanupTimeoutSeconds int     `json:"cleanup_timeout_seconds"`
	Storage               string  `json:"storage"`
	Authentication        string  `json:"authentication"`
}

type provenanceInfo struct {
	GoRuntimeVersion string            `json:"go_runtime_version"`
	MainModule       string            `json:"main_module"`
	LockedVersions   map[string]string `json:"locked_versions"`
	LoadedVersions   map[string]string `json:"loaded_versions"`
	FileSHA256       map[string]string `json:"file_sha256"`
}

type endpointEnvInfo struct {
	Endpoint             string `json:"endpoint"`
	RedactedDSN          string `json:"redacted_dsn"`
	ServerVersion        string `json:"server_version"`
	FullVersion          string `json:"full_version"`
	ClientEncoding       string `json:"client_encoding"`
	TimeZone             string `json:"time_zone"`
	SearchPath           string `json:"search_path"`
	TransactionIsolation string `json:"transaction_isolation"`
	AdminBackendPID      int32  `json:"admin_backend_pid"`
	TableOID             string `json:"table_oid,omitempty"`
}

type environmentEvidence struct {
	CaseID         string                     `json:"case_id"`
	CaseSlug       string                     `json:"case_slug"`
	Backend        string                     `json:"backend"`
	RunID          string                     `json:"run_id"`
	Storage        string                     `json:"storage"`
	Authentication string                     `json:"authentication"`
	TableSchema    string                     `json:"table_schema"`
	TableIdent     string                     `json:"table_ident"`
	QualifiedTable string                     `json:"qualified_table"`
	Timeouts       map[string]int             `json:"timeouts"`
	GormConfig     map[string]any             `json:"gorm_config"`
	PoolConfig     map[string]int             `json:"pool_config"`
	Provenance     provenanceInfo             `json:"provenance"`
	Endpoints      map[string]endpointEnvInfo `json:"endpoints"`
	TimestampUTC   string                     `json:"timestamp_utc"`
}

type traceRecord struct {
	Seq          int     `json:"seq"`
	Endpoint     string  `json:"endpoint"`
	TimestampUTC string  `json:"timestamp_utc"`
	Level        string  `json:"level"`
	ElapsedMs    float64 `json:"elapsed_ms"`
	RowsAffected int64   `json:"rows_affected"`
	SQL          string  `json:"sql"`
	Error        string  `json:"error,omitempty"`
	SQLState     string  `json:"sqlstate,omitempty"`
	Message      string  `json:"message,omitempty"`
}

type bindingRecord struct {
	Index  int    `json:"index"`
	GoType string `json:"go_type"`
	IsNull bool   `json:"is_null"`
	Value  string `json:"value,omitempty"`
}

type pgErrorRecord struct {
	Severity       string `json:"severity"`
	Code           string `json:"code"`
	SQLState       string `json:"sqlstate"`
	Message        string `json:"message"`
	Detail         string `json:"detail,omitempty"`
	Hint           string `json:"hint,omitempty"`
	SchemaName     string `json:"schema_name,omitempty"`
	TableName      string `json:"table_name,omitempty"`
	ColumnName     string `json:"column_name,omitempty"`
	ConstraintName string `json:"constraint_name,omitempty"`
}

type observedRow struct {
	ID     int32   `json:"id"`
	IsNull bool    `json:"is_null"`
	Value  *string `json:"value"`
}

type columnMetaRecord struct {
	Name         string `json:"name"`
	DatabaseType string `json:"database_type"`
	Nullable     *bool  `json:"nullable,omitempty"`
}

type poolStatsRecord struct {
	MaxOpenConnections int   `json:"max_open_connections"`
	OpenConnections    int   `json:"open_connections"`
	InUse              int   `json:"in_use"`
	Idle               int   `json:"idle"`
	WaitCount          int64 `json:"wait_count"`
	WaitDurationMs     int64 `json:"wait_duration_ms"`
	MaxIdleClosed      int64 `json:"max_idle_closed"`
	MaxLifetimeClosed  int64 `json:"max_lifetime_closed"`
}

type stepRecord struct {
	Seq          int                `json:"seq"`
	Endpoint     string             `json:"endpoint"`
	CaseSlug     string             `json:"case_slug"`
	Step         string             `json:"step"`
	Operation    string             `json:"operation"`
	RawSQL       string             `json:"raw_sql,omitempty"`
	Bindings     []bindingRecord    `json:"bindings,omitempty"`
	RowsAffected *int64             `json:"rows_affected,omitempty"`
	ReturnPath   string             `json:"return_path,omitempty"`
	BackendPID   *int32             `json:"backend_pid,omitempty"`
	TxBoundary   string             `json:"tx_boundary,omitempty"`
	TxStatus     string             `json:"tx_status,omitempty"`
	ErrorChain   []string           `json:"error_chain,omitempty"`
	SQLState     string             `json:"sqlstate,omitempty"`
	PgError      *pgErrorRecord     `json:"pg_error,omitempty"`
	ObservedRows []observedRow      `json:"observed_rows,omitempty"`
	ColumnMeta   []columnMetaRecord `json:"column_meta,omitempty"`
	PoolStats    *poolStatsRecord   `json:"pool_stats,omitempty"`
	Assertions   int                `json:"assertions"`
	Passed       bool               `json:"passed"`
	Details      map[string]any     `json:"details,omitempty"`
	Traces       []traceRecord      `json:"traces,omitempty"`
	TimestampUTC string             `json:"timestamp_utc"`
}

type endpointCleanupRecord struct {
	Endpoint            string           `json:"endpoint"`
	QualifiedTable      string           `json:"qualified_table"`
	ActiveTxRolledBack  bool             `json:"active_tx_rolled_back"`
	PoolClosed          bool             `json:"pool_closed"`
	PoolStatsAfterClose *poolStatsRecord `json:"pool_stats_after_close,omitempty"`
	TableDropped        bool             `json:"table_dropped"`
	TableAbsentVerified bool             `json:"table_absent_verified"`
	AdminConnClosed     bool             `json:"admin_conn_closed"`
	CleanupOK           bool             `json:"cleanup_ok"`
	Error               string           `json:"error,omitempty"`
}

type cleanupEvidence struct {
	CaseID         string                           `json:"case_id"`
	RunID          string                           `json:"run_id"`
	QualifiedTable string                           `json:"qualified_table"`
	Endpoints      map[string]endpointCleanupRecord `json:"endpoints"`
	CleanupOK      bool                             `json:"cleanup_ok"`
	CleanupError   string                           `json:"cleanup_error,omitempty"`
	TimestampUTC   string                           `json:"timestamp_utc"`
}

type summaryEvidence struct {
	CaseID        string            `json:"case_id"`
	CaseSlug      string            `json:"case_slug"`
	ClientFamily  string            `json:"client_family"`
	Backend       string            `json:"backend"`
	RunID         string            `json:"run_id"`
	QualifiedTable string           `json:"qualified_table"`
	Passed        bool              `json:"passed"`
	CleanupOK     bool              `json:"cleanup_ok"`
	Discovered    int               `json:"discovered"`
	Executed      int               `json:"executed"`
	Effective     int               `json:"effective"`
	Failed        int               `json:"failed"`
	Exceptions    int               `json:"exceptions"`
	Timeouts      int               `json:"timeouts"`
	Skipped       int               `json:"skipped"`
	Assertions    int               `json:"assertions"`
	PrimaryError  string            `json:"primary_error,omitempty"`
	CleanupError  string            `json:"cleanup_error,omitempty"`
	EvidenceFiles map[string]string `json:"evidence_files"`
	TimestampUTC  string            `json:"timestamp_utc"`
}

// gormCaptureLogger captures executed GORM SQL traces without ever writing DSNs or stdout noise.
type gormCaptureLogger struct {
	mu       sync.Mutex
	endpoint string
	level    logger.LogLevel
	seq      int
	records  []traceRecord
}

func newGormCaptureLogger(endpoint string) *gormCaptureLogger {
	return &gormCaptureLogger{
		endpoint: endpoint,
		level:    logger.Info,
	}
}

func (l *gormCaptureLogger) LogMode(level logger.LogLevel) logger.Interface {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.level = level
	return l
}

func (l *gormCaptureLogger) Info(_ context.Context, msg string, data ...interface{}) {
	l.appendMessage("info", fmt.Sprintf(msg, data...))
}

func (l *gormCaptureLogger) Warn(_ context.Context, msg string, data ...interface{}) {
	l.appendMessage("warn", fmt.Sprintf(msg, data...))
}

func (l *gormCaptureLogger) Error(_ context.Context, msg string, data ...interface{}) {
	l.appendMessage("error", fmt.Sprintf(msg, data...))
}

func (l *gormCaptureLogger) appendMessage(level, msg string) {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.seq++
	l.records = append(l.records, traceRecord{
		Seq:          l.seq,
		Endpoint:     l.endpoint,
		TimestampUTC: nowUTC(),
		Level:        level,
		Message:      sanitizeLogText(msg),
	})
}

func (l *gormCaptureLogger) Trace(_ context.Context, begin time.Time, fc func() (string, int64), err error) {
	sqlText, rows := fc()
	elapsedMs := float64(time.Since(begin).Microseconds()) / 1000.0
	rec := traceRecord{
		Endpoint:     l.endpoint,
		TimestampUTC: nowUTC(),
		Level:        "trace",
		ElapsedMs:    elapsedMs,
		RowsAffected: rows,
		SQL:          sanitizeLogText(sqlText),
	}
	if err != nil {
		rec.Error = sanitizeLogText(err.Error())
		if pgErr := extractPgError(err); pgErr != nil {
			rec.SQLState = pgErr.SQLState()
		}
	}
	l.mu.Lock()
	l.seq++
	rec.Seq = l.seq
	l.records = append(l.records, rec)
	l.mu.Unlock()
}

func (l *gormCaptureLogger) drain() []traceRecord {
	l.mu.Lock()
	defer l.mu.Unlock()
	if len(l.records) == 0 {
		return nil
	}
	out := make([]traceRecord, len(l.records))
	copy(out, l.records)
	l.records = l.records[:0]
	return out
}

type endpointRunner struct {
	endpoint       string
	caseSlug       string
	dsn            string
	tableIdent     string
	qualifiedTable string
	cleanupTimeout time.Duration

	logger    *gormCaptureLogger
	db        *gorm.DB
	sqlDB     *sql.DB
	adminDB   *sql.DB
	activeTx  *gorm.DB
	poolClosed bool

	steps      []stepRecord
	assertions int
	envInfo    endpointEnvInfo
}

func main() {
	caseFlag := flag.String("case", "", "GORM workflow case slug: insert_read, update_empty, rollback, error_recovery, pool_cleanup")
	flag.Parse()

	caseSlug := strings.TrimSpace(*caseFlag)
	if !isValidCaseSlug(caseSlug) {
		fmt.Fprintf(os.Stderr, "invalid --case %q; expected one of insert_read, update_empty, rollback, error_recovery, pool_cleanup\n", caseSlug)
		os.Exit(2)
	}

	cfg, err := loadConfig()
	if err != nil {
		fmt.Fprintf(os.Stderr, "failed to load PG19_CONFIG: %v\n", err)
		os.Exit(1)
	}

	if err := os.MkdirAll(cfg.EvidenceDir, 0o755); err != nil {
		fmt.Fprintf(os.Stderr, "failed to create evidence_dir: %v\n", err)
		os.Exit(1)
	}

	caseID := cfg.CaseID
	if caseID == "" {
		caseID = "pg19_gorm_" + caseSlug
	}
	tableIdent := buildTableIdent(caseSlug, cfg.RunID)
	qualifiedTable := "public." + tableIdent

	prov, provErr := verifyAndFreezeProvenance()

	envEv := environmentEvidence{
		CaseID:         caseID,
		CaseSlug:       caseSlug,
		Backend:        cfg.Backend,
		RunID:          cfg.RunID,
		Storage:        cfg.Storage,
		Authentication: cfg.Authentication,
		TableSchema:    "public",
		TableIdent:     tableIdent,
		QualifiedTable: qualifiedTable,
		Timeouts: map[string]int{
			"timeout_seconds":         cfg.TimeoutSeconds,
			"cleanup_timeout_seconds": cfg.CleanupTimeoutSeconds,
		},
		GormConfig: map[string]any{
			"skip_default_transaction":   true,
			"prepare_stmt":               false,
			"disable_nested_transaction": true,
			"prefer_simple_protocol":     false,
			"auto_migrate":               false,
			"model_pk_auto_increment":    false,
		},
		PoolConfig: map[string]int{
			"max_open_conns": poolMaxOpenConns,
			"max_idle_conns": poolMaxIdleConns,
		},
		Provenance:   prov,
		Endpoints:    make(map[string]endpointEnvInfo),
		TimestampUTC: nowUTC(),
	}

	// Freeze initial environment evidence before touching endpoints.
	_ = writeJSONFile(filepath.Join(cfg.EvidenceDir, "environment.json"), envEv)

	var primaryErr error
	var cleanupErrs []string
	timedOut := false
	exceptionCount := 0
	totalAssertions := 0

	cleanupEv := cleanupEvidence{
		CaseID:         caseID,
		RunID:          cfg.RunID,
		QualifiedTable: qualifiedTable,
		Endpoints:      make(map[string]endpointCleanupRecord),
		CleanupOK:      false,
		TimestampUTC:   nowUTC(),
	}

	if provErr != nil {
		primaryErr = provErr
		exceptionCount = 1
	}

	ctx, stopSignals := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stopSignals()
	ctx, cancelTimeout := context.WithTimeout(ctx, time.Duration(cfg.TimeoutSeconds)*time.Second)
	defer cancelTimeout()

	cleanupTimeout := time.Duration(cfg.CleanupTimeoutSeconds) * time.Second
	if cleanupTimeout <= 0 {
		cleanupTimeout = 15 * time.Second
	}

	refRunner := newEndpointRunner("reference", caseSlug, cfg.ReferenceDSN, tableIdent, qualifiedTable, cleanupTimeout)
	asterRunner := newEndpointRunner("aster", caseSlug, cfg.AsterDSN, tableIdent, qualifiedTable, cleanupTimeout)

	if primaryErr == nil {
		if err := refRunner.prepare(ctx, true); err != nil {
			primaryErr = fmt.Errorf("reference endpoint prepare failed: %w", err)
		}
		envEv.Endpoints["reference"] = refRunner.envInfo
	}
	if primaryErr == nil {
		if err := asterRunner.prepare(ctx, false); err != nil {
			primaryErr = fmt.Errorf("aster endpoint prepare failed: %w", err)
		}
		envEv.Endpoints["aster"] = asterRunner.envInfo
	}

	// Update environment.json with probed endpoint server versions and OIDs.
	_ = writeJSONFile(filepath.Join(cfg.EvidenceDir, "environment.json"), envEv)

	if primaryErr == nil {
		if err := refRunner.runCase(ctx); err != nil {
			primaryErr = fmt.Errorf("reference endpoint case %s failed: %w", caseSlug, err)
		}
	}
	if primaryErr == nil {
		if err := asterRunner.runCase(ctx); err != nil {
			primaryErr = fmt.Errorf("aster endpoint case %s failed: %w", caseSlug, err)
		}
	}
	if primaryErr == nil {
		cmpAssertions, err := compareEndpointRuns(refRunner, asterRunner)
		totalAssertions = refRunner.assertions + asterRunner.assertions + cmpAssertions
		if err != nil {
			primaryErr = fmt.Errorf("cross-endpoint parity mismatch: %w", err)
		}
	} else {
		totalAssertions = refRunner.assertions + asterRunner.assertions
	}

	if errors.Is(primaryErr, context.DeadlineExceeded) || errors.Is(ctx.Err(), context.DeadlineExceeded) {
		timedOut = true
	}

	// Always run finally cleanup on both endpoints using independent fresh cleanup contexts.
	refCleanup := refRunner.cleanup()
	cleanupEv.Endpoints["reference"] = refCleanup
	if !refCleanup.CleanupOK {
		cleanupErrs = append(cleanupErrs, fmt.Sprintf("reference: %s", refCleanup.Error))
	}

	asterCleanup := asterRunner.cleanup()
	cleanupEv.Endpoints["aster"] = asterCleanup
	if !asterCleanup.CleanupOK {
		cleanupErrs = append(cleanupErrs, fmt.Sprintf("aster: %s", asterCleanup.Error))
	}

	cleanupEv.CleanupOK = len(cleanupErrs) == 0
	if !cleanupEv.CleanupOK {
		cleanupEv.CleanupError = strings.Join(cleanupErrs, "; ")
	}
	cleanupEv.TimestampUTC = nowUTC()

	// Write JSONL step logs and cleanup evidence before writing summary.json.
	envPath := filepath.Join(cfg.EvidenceDir, "environment.json")
	refLogPath := filepath.Join(cfg.EvidenceDir, "reference.jsonl")
	asterLogPath := filepath.Join(cfg.EvidenceDir, "aster.jsonl")
	cleanupPath := filepath.Join(cfg.EvidenceDir, "cleanup.json")
	summaryPath := filepath.Join(cfg.EvidenceDir, "summary.json")

	_ = writeJSONFile(envPath, envEv)
	_ = writeJSONLFile(refLogPath, refRunner.steps)
	_ = writeJSONLFile(asterLogPath, asterRunner.steps)
	_ = writeJSONFile(cleanupPath, cleanupEv)

	evidenceHashes := map[string]string{
		"environment.json": fileSHA256OrEmpty(envPath),
		"reference.jsonl":  fileSHA256OrEmpty(refLogPath),
		"aster.jsonl":      fileSHA256OrEmpty(asterLogPath),
		"cleanup.json":     fileSHA256OrEmpty(cleanupPath),
	}

	passed := primaryErr == nil && cleanupEv.CleanupOK && totalAssertions > 0
	effective := 0
	failed := 0
	timeouts := 0
	if passed {
		effective = 1
	} else {
		failed = 1
	}
	if timedOut {
		timeouts = 1
	}

	summary := summaryEvidence{
		CaseID:         caseID,
		CaseSlug:       caseSlug,
		ClientFamily:   "gorm",
		Backend:        cfg.Backend,
		RunID:          cfg.RunID,
		QualifiedTable: qualifiedTable,
		Passed:         passed,
		CleanupOK:      cleanupEv.CleanupOK,
		Discovered:     1,
		Executed:       1,
		Effective:      effective,
		Failed:         failed,
		Exceptions:     exceptionCount,
		Timeouts:       timeouts,
		Skipped:        0,
		Assertions:     totalAssertions,
		EvidenceFiles:  evidenceHashes,
		TimestampUTC:   nowUTC(),
	}
	if primaryErr != nil {
		summary.PrimaryError = sanitizeLogText(primaryErr.Error())
	}
	if !cleanupEv.CleanupOK {
		summary.CleanupError = sanitizeLogText(cleanupEv.CleanupError)
	}

	if err := writeJSONFile(summaryPath, summary); err != nil {
		fmt.Fprintf(os.Stderr, "failed to write summary.json: %v\n", err)
		os.Exit(1)
	}

	if !passed {
		if primaryErr != nil {
			fmt.Fprintf(os.Stderr, "primary_error: %s\n", sanitizeLogText(primaryErr.Error()))
		}
		if !cleanupEv.CleanupOK {
			fmt.Fprintf(os.Stderr, "cleanup_error: %s\n", sanitizeLogText(cleanupEv.CleanupError))
		}
		os.Exit(1)
	}
}

func isValidCaseSlug(slug string) bool {
	switch slug {
	case "insert_read", "update_empty", "rollback", "error_recovery", "pool_cleanup":
		return true
	default:
		return false
	}
}

func loadConfig() (*pg19Config, error) {
	cfgPath := strings.TrimSpace(os.Getenv("PG19_CONFIG"))
	if cfgPath == "" {
		return nil, errors.New("PG19_CONFIG environment variable is empty")
	}
	if !filepath.IsAbs(cfgPath) {
		return nil, errors.New("PG19_CONFIG must be an absolute path")
	}
	raw, err := os.ReadFile(cfgPath)
	if err != nil {
		return nil, fmt.Errorf("read PG19_CONFIG file: %w", err)
	}
	var cfg pg19Config
	if err := json.Unmarshal(raw, &cfg); err != nil {
		return nil, fmt.Errorf("parse PG19_CONFIG JSON: %w", err)
	}
	if strings.TrimSpace(cfg.ReferenceDSN) == "" {
		return nil, errors.New("PG19_CONFIG missing non-empty reference_dsn")
	}
	if strings.TrimSpace(cfg.AsterDSN) == "" {
		return nil, errors.New("PG19_CONFIG missing non-empty aster_dsn")
	}
	if strings.TrimSpace(cfg.EvidenceDir) == "" || !filepath.IsAbs(cfg.EvidenceDir) {
		return nil, errors.New("PG19_CONFIG evidence_dir must be an absolute path")
	}
	if strings.TrimSpace(cfg.RunID) == "" {
		return nil, errors.New("PG19_CONFIG missing non-empty run_id")
	}
	if cfg.TimeoutSeconds <= 0 {
		cfg.TimeoutSeconds = 60
	}
	if cfg.CleanupTimeoutSeconds <= 0 {
		cfg.CleanupTimeoutSeconds = 15
	}
	return &cfg, nil
}

func verifyAndFreezeProvenance() (provenanceInfo, error) {
	locked := map[string]string{
		"gorm.io/gorm":            expectedGormVersion,
		"gorm.io/driver/postgres": expectedPostgresVersion,
		"github.com/jackc/pgx/v5": expectedPgxVersion,
	}
	loaded := make(map[string]string)
	info, ok := debug.ReadBuildInfo()
	if !ok || info == nil {
		return provenanceInfo{
			GoRuntimeVersion: runtime.Version(),
			LockedVersions:   locked,
			LoadedVersions:   loaded,
		}, errors.New("debug.ReadBuildInfo unavailable; cannot verify locked GORM/pgx versions")
	}

	for _, dep := range info.Deps {
		if _, wanted := locked[dep.Path]; wanted {
			ver := dep.Version
			if dep.Replace != nil {
				ver = fmt.Sprintf("%s (replaced by %s %s)", dep.Version, dep.Replace.Path, dep.Replace.Version)
			}
			loaded[dep.Path] = ver
		}
	}

	hashes := map[string]string{
		"go.mod":  fileSHA256OrEmpty("go.mod"),
		"go.sum":  fileSHA256OrEmpty("go.sum"),
		"main.go": fileSHA256OrEmpty("main.go"),
	}

	prov := provenanceInfo{
		GoRuntimeVersion: runtime.Version(),
		MainModule:       info.Main.Path,
		LockedVersions:   locked,
		LoadedVersions:   loaded,
		FileSHA256:       hashes,
	}

	for modPath, wantVer := range locked {
		gotVer, found := loaded[modPath]
		if !found {
			return prov, fmt.Errorf("locked dependency %s not present in build info", modPath)
		}
		if gotVer != wantVer {
			return prov, fmt.Errorf("dependency version drift for %s: expected %s, got %s", modPath, wantVer, gotVer)
		}
	}
	return prov, nil
}

func newEndpointRunner(endpoint, caseSlug, dsn, tableIdent, qualifiedTable string, cleanupTimeout time.Duration) *endpointRunner {
	return &endpointRunner{
		endpoint:       endpoint,
		caseSlug:       caseSlug,
		dsn:            withFixedSessionParams(dsn),
		tableIdent:     tableIdent,
		qualifiedTable: qualifiedTable,
		cleanupTimeout: cleanupTimeout,
		logger:         newGormCaptureLogger(endpoint),
		envInfo: endpointEnvInfo{
			Endpoint:    endpoint,
			RedactedDSN: redactDSN(dsn),
		},
	}
}

func (r *endpointRunner) prepare(ctx context.Context, requirePG186 bool) error {
	// 1. Open independent admin native SQL connection via pgx/v5 stdlib.
	pgxCfg, err := pgx.ParseConfig(r.dsn)
	if err != nil {
		return fmt.Errorf("parse DSN config: %w", err)
	}
	r.adminDB = stdlib.OpenDB(*pgxCfg)
	r.adminDB.SetMaxOpenConns(1)
	r.adminDB.SetMaxIdleConns(1)

	if err := r.adminDB.PingContext(ctx); err != nil {
		return fmt.Errorf("admin ping: %w", err)
	}

	if err := r.probeEnvironment(ctx); err != nil {
		return err
	}

	if requirePG186 && !strings.HasPrefix(r.envInfo.ServerVersion, expectedRefPGPrefix) {
		return fmt.Errorf("reference PostgreSQL version mismatch: expected %s*, got %q (full: %q)", expectedRefPGPrefix, r.envInfo.ServerVersion, r.envInfo.FullVersion)
	}

	// 2. Create isolated run table via admin connection OUTSIDE any transaction (no AutoMigrate).
	createSQL := fmt.Sprintf("CREATE TABLE %s (id integer PRIMARY KEY, v text)", r.qualifiedTable)
	if _, err := r.adminDB.ExecContext(ctx, createSQL); err != nil {
		return fmt.Errorf("create isolated table %s: %w", r.qualifiedTable, err)
	}

	// Record dynamic object OID independently per endpoint (never hard-compared across endpoints).
	var oidStr sql.NullString
	if err := r.adminDB.QueryRowContext(ctx, "SELECT to_regclass($1)::oid::text", r.qualifiedTable).Scan(&oidStr); err == nil && oidStr.Valid {
		r.envInfo.TableOID = oidStr.String
	}

	// 3. Open real GORM connection with fixed config.
	dialector := postgres.New(postgres.Config{
		DSN:                  r.dsn,
		PreferSimpleProtocol: false,
	})
	gormDB, err := gorm.Open(dialector, &gorm.Config{
		SkipDefaultTransaction:   true,
		PrepareStmt:              false,
		DisableNestedTransaction: true,
		Logger:                   r.logger,
	})
	if err != nil {
		return fmt.Errorf("gorm.Open: %w", err)
	}
	r.db = gormDB

	sqlDB, err := gormDB.DB()
	if err != nil {
		return fmt.Errorf("gorm.DB(): %w", err)
	}
	r.sqlDB = sqlDB
	r.sqlDB.SetMaxOpenConns(poolMaxOpenConns)
	r.sqlDB.SetMaxIdleConns(poolMaxIdleConns)

	if err := r.sqlDB.PingContext(ctx); err != nil {
		return fmt.Errorf("gorm pool ping: %w", err)
	}
	// Clear startup/ping trace noise so step traces belong strictly to case operations.
	_ = r.logger.drain()
	return nil
}

func (r *endpointRunner) probeEnvironment(ctx context.Context) error {
	queryString := func(q string) (string, error) {
		var s string
		if err := r.adminDB.QueryRowContext(ctx, q).Scan(&s); err != nil {
			return "", fmt.Errorf("%s: %w", q, err)
		}
		return s, nil
	}

	var err error
	if r.envInfo.ServerVersion, err = queryString("SELECT current_setting('server_version')"); err != nil {
		return err
	}
	if r.envInfo.FullVersion, err = queryString("SELECT version()"); err != nil {
		return err
	}
	if r.envInfo.ClientEncoding, err = queryString("SHOW client_encoding"); err != nil {
		return err
	}
	if r.envInfo.TimeZone, err = queryString("SHOW TimeZone"); err != nil {
		return err
	}
	if r.envInfo.SearchPath, err = queryString("SHOW search_path"); err != nil {
		return err
	}
	if r.envInfo.TransactionIsolation, err = queryString("SHOW transaction_isolation"); err != nil {
		return err
	}
	if err := r.adminDB.QueryRowContext(ctx, "SELECT pg_backend_pid()").Scan(&r.envInfo.AdminBackendPID); err != nil {
		return fmt.Errorf("SELECT pg_backend_pid(): %w", err)
	}

	if !strings.EqualFold(r.envInfo.ClientEncoding, "UTF8") {
		return fmt.Errorf("unexpected client_encoding %q (expected UTF8)", r.envInfo.ClientEncoding)
	}
	return nil
}

func (r *endpointRunner) runCase(ctx context.Context) error {
	switch r.caseSlug {
	case "insert_read":
		return r.runInsertRead(ctx)
	case "update_empty":
		return r.runUpdateEmpty(ctx)
	case "rollback":
		return r.runRollback(ctx)
	case "error_recovery":
		return r.runErrorRecovery(ctx)
	case "pool_cleanup":
		return r.runPoolCleanup(ctx)
	default:
		return fmt.Errorf("unsupported case slug %q", r.caseSlug)
	}
}

// Task 21: GORM primary-key insert & model read-back.
func (r *endpointRunner) runInsertRead(ctx context.Context) error {
	db := r.db.WithContext(ctx)

	// 1. Create (1, "base")
	baseVal := "base"
	m1 := Pg19Model{ID: 1, V: &baseVal}
	res1 := db.Table(r.qualifiedTable).Create(&m1)
	if err := r.verifyCreateStep("create_id1_base", res1, &m1, 1, &baseVal); err != nil {
		return err
	}

	// 2. Create (2, nil)
	m2 := Pg19Model{ID: 2, V: nil}
	res2 := db.Table(r.qualifiedTable).Create(&m2)
	if err := r.verifyCreateStep("create_id2_null", res2, &m2, 2, nil); err != nil {
		return err
	}

	// 3. First hit id=1
	var got1 Pg19Model
	q1 := db.Table(r.qualifiedTable).First(&got1, int32(1))
	if err := r.verifyFirstHitStep("first_hit_id1", q1, &got1, 1, &baseVal); err != nil {
		return err
	}

	// 4. First hit id=2 (SQL NULL -> nil pointer)
	var got2 Pg19Model
	q2 := db.Table(r.qualifiedTable).First(&got2, int32(2))
	if err := r.verifyFirstHitStep("first_hit_id2_null", q2, &got2, 2, nil); err != nil {
		return err
	}

	// 5. First miss id=999 -> gorm.ErrRecordNotFound
	var miss Pg19Model
	qMiss := db.Table(r.qualifiedTable).First(&miss, int32(999))
	if err := r.verifyFirstMissStep("first_miss_id999", qMiss, 999); err != nil {
		return err
	}

	// 6. Independent native SQL observer verifies exact rows & SQL NULL.
	return r.observeAndAssertNativeRows(ctx, "native_observe_insert_read", []observedRow{
		{ID: 1, IsNull: false, Value: strPtr("base")},
		{ID: 2, IsNull: true, Value: nil},
	})
}

// Task 22: GORM empty-string update & explicit field selection.
func (r *endpointRunner) runUpdateEmpty(ctx context.Context) error {
	if err := r.runInsertRead(ctx); err != nil {
		return err
	}
	return r.runUpdateEmptyStage(ctx)
}

func (r *endpointRunner) runUpdateEmptyStage(ctx context.Context) error {
	db := r.db.WithContext(ctx)

	// 1. Select("v").Updates id=1 -> "changed"
	changed := "changed"
	u1 := db.Table(r.qualifiedTable).Model(&Pg19Model{ID: 1}).Select("v").Updates(&Pg19Model{V: &changed})
	if err := r.verifyUpdateStep("update_id1_changed", u1, 1, &changed); err != nil {
		return err
	}

	// 2. Select("v").Updates id=2 -> "" (empty string, NOT NULL)
	empty := ""
	u2 := db.Table(r.qualifiedTable).Model(&Pg19Model{ID: 2}).Select("v").Updates(&Pg19Model{V: &empty})
	if err := r.verifyUpdateStep("update_id2_empty_string", u2, 2, &empty); err != nil {
		return err
	}

	// 3. Omitted field check: Updates(&Pg19Model{}) without Select("v") must NOT overwrite id1 or id2.
	omit1 := db.Table(r.qualifiedTable).Model(&Pg19Model{ID: 1}).Updates(&Pg19Model{})
	if err := r.verifyOmittedUpdateStep("update_id1_omitted_noop", omit1, 1); err != nil {
		return err
	}
	omit2 := db.Table(r.qualifiedTable).Model(&Pg19Model{ID: 2}).Updates(&Pg19Model{})
	if err := r.verifyOmittedUpdateStep("update_id2_omitted_noop", omit2, 2); err != nil {
		return err
	}

	// 4. Fresh GORM First queries verify id1 == "changed" and id2 == "" (non-nil pointer).
	var got1 Pg19Model
	q1 := db.Table(r.qualifiedTable).First(&got1, int32(1))
	if err := r.verifyFirstHitStep("first_after_update_id1", q1, &got1, 1, &changed); err != nil {
		return err
	}

	var got2 Pg19Model
	q2 := db.Table(r.qualifiedTable).First(&got2, int32(2))
	if err := r.verifyFirstHitStep("first_after_update_id2_empty", q2, &got2, 2, &empty); err != nil {
		return err
	}

	// 5. Independent native SQL observer confirms non-NULL empty string vs NULL distinction.
	return r.observeAndAssertNativeRows(ctx, "native_observe_update_empty", []observedRow{
		{ID: 1, IsNull: false, Value: strPtr("changed")},
		{ID: 2, IsNull: false, Value: strPtr("")},
	})
}

// Task 23: GORM same-physical-connection explicit transaction rollback.
func (r *endpointRunner) runRollback(ctx context.Context) error {
	if err := r.runUpdateEmpty(ctx); err != nil {
		return err
	}
	return r.runRollbackStage(ctx)
}

func (r *endpointRunner) runRollbackStage(ctx context.Context) error {
	db := r.db.WithContext(ctx)

	// 1. Begin explicit transaction on dedicated physical connection.
	tx := db.Begin()
	if tx.Error != nil {
		r.recordStep(stepRecord{
			Step:       "tx_begin_rollback",
			Operation:  "Begin",
			TxBoundary: "explicit_begin",
			ErrorChain: unwrapErrorChain(tx.Error),
			SQLState:   sqlStateOf(tx.Error),
			PgError:    toPgErrorRecord(extractPgError(tx.Error)),
			Passed:     false,
			Traces:     r.logger.drain(),
		})
		return fmt.Errorf("tx.Begin failed: %w", tx.Error)
	}
	r.activeTx = tx

	pidBegin, err := queryBackendPID(tx)
	if err != nil {
		return fmt.Errorf("pg_backend_pid after Begin: %w", err)
	}
	r.recordStep(stepRecord{
		Step:       "tx_begin_rollback",
		Operation:  "Begin",
		BackendPID: &pidBegin,
		TxBoundary: "explicit_begin",
		TxStatus:   "T",
		Assertions: 2,
		Passed:     true,
		Details: map[string]any{
			"skip_default_transaction":   true,
			"disable_nested_transaction": true,
		},
		Traces: r.logger.drain(),
	})

	// 2. Update id1 -> "temporary" inside explicit tx.
	temporary := "temporary"
	uTx := tx.Table(r.qualifiedTable).Model(&Pg19Model{ID: 1}).Select("v").Updates(&Pg19Model{V: &temporary})
	if err := r.verifyUpdateStepWithPID("tx_update_id1_temporary", uTx, 1, &temporary, &pidBegin, "T"); err != nil {
		return err
	}

	pidAfterUpdate, err := queryBackendPID(tx)
	if err != nil {
		return fmt.Errorf("pg_backend_pid after tx update: %w", err)
	}
	if pidAfterUpdate != pidBegin {
		return fmt.Errorf("physical connection changed during tx update: begin pid=%d, after update pid=%d", pidBegin, pidAfterUpdate)
	}

	// 3. Re-query id1 inside tx to prove write is live on the same physical connection.
	var inTx Pg19Model
	qTx := tx.Table(r.qualifiedTable).First(&inTx, int32(1))
	if err := r.verifyFirstHitStepWithPID("tx_first_id1_temporary", qTx, &inTx, 1, &temporary, &pidAfterUpdate, "T"); err != nil {
		return err
	}

	pidAfterRead, err := queryBackendPID(tx)
	if err != nil {
		return fmt.Errorf("pg_backend_pid after tx read: %w", err)
	}
	if pidAfterRead != pidBegin {
		return fmt.Errorf("physical connection changed during tx read: begin pid=%d, after read pid=%d", pidBegin, pidAfterRead)
	}
	r.recordStep(stepRecord{
		Step:       "tx_same_physical_connection_verified",
		Operation:  "pg_backend_pid",
		BackendPID: &pidAfterRead,
		TxStatus:   "T",
		Assertions: 2,
		Passed:     true,
		Details: map[string]any{
			"pid_begin":        pidBegin,
			"pid_after_update": pidAfterUpdate,
			"pid_after_read":   pidAfterRead,
			"same_connection":  true,
		},
		Traces: r.logger.drain(),
	})

	// 4. Explicit Rollback.
	rb := tx.Rollback()
	r.activeTx = nil
	if rb.Error != nil {
		r.recordStep(stepRecord{
			Step:       "tx_rollback",
			Operation:  "Rollback",
			BackendPID: &pidBegin,
			TxBoundary: "explicit_rollback",
			ErrorChain: unwrapErrorChain(rb.Error),
			SQLState:   sqlStateOf(rb.Error),
			PgError:    toPgErrorRecord(extractPgError(rb.Error)),
			Passed:     false,
			Traces:     r.logger.drain(),
		})
		return fmt.Errorf("tx.Rollback failed: %w", rb.Error)
	}
	r.recordStep(stepRecord{
		Step:       "tx_rollback",
		Operation:  "Rollback",
		BackendPID: &pidBegin,
		TxBoundary: "explicit_rollback",
		TxStatus:   "I",
		Assertions: 1,
		Passed:     true,
		Traces:     r.logger.drain(),
	})

	// 5. Verify via new GORM queries and independent connection that id1=="changed" and id2=="".
	changed := "changed"
	empty := ""
	var got1 Pg19Model
	q1 := db.Table(r.qualifiedTable).First(&got1, int32(1))
	if err := r.verifyFirstHitStep("first_after_rollback_id1", q1, &got1, 1, &changed); err != nil {
		return err
	}

	var got2 Pg19Model
	q2 := db.Table(r.qualifiedTable).First(&got2, int32(2))
	if err := r.verifyFirstHitStep("first_after_rollback_id2", q2, &got2, 2, &empty); err != nil {
		return err
	}

	return r.observeAndAssertNativeRows(ctx, "native_observe_after_rollback", []observedRow{
		{ID: 1, IsNull: false, Value: strPtr("changed")},
		{ID: 2, IsNull: false, Value: strPtr("")},
	})
}

// Task 24: GORM primary-key error (23505), aborted tx boundary (E), rollback, and recovery.
func (r *endpointRunner) runErrorRecovery(ctx context.Context) error {
	if err := r.runRollback(ctx); err != nil {
		return err
	}
	return r.runErrorRecoveryStage(ctx)
}

func (r *endpointRunner) runErrorRecoveryStage(ctx context.Context) error {
	db := r.db.WithContext(ctx)

	// 1. Begin explicit transaction.
	tx := db.Begin()
	if tx.Error != nil {
		return fmt.Errorf("tx.Begin (error_recovery) failed: %w", tx.Error)
	}
	r.activeTx = tx
	pidTx, err := queryBackendPID(tx)
	if err != nil {
		return fmt.Errorf("pg_backend_pid in error_recovery tx: %w", err)
	}
	r.recordStep(stepRecord{
		Step:       "tx_begin_error_recovery",
		Operation:  "Begin",
		BackendPID: &pidTx,
		TxBoundary: "explicit_begin",
		TxStatus:   "T",
		Assertions: 2,
		Passed:     true,
		Traces:     r.logger.drain(),
	})

	// 2. Create id=3 ("discard") inside tx.
	discard := "discard"
	m3 := Pg19Model{ID: 3, V: &discard}
	c3 := tx.Table(r.qualifiedTable).Create(&m3)
	if err := r.verifyCreateStep("tx_create_id3_discard", c3, &m3, 3, &discard); err != nil {
		return err
	}

	// 3. Duplicate primary key Create id=1 inside tx -> must fail with *pgconn.PgError SQLSTATE 23505.
	dupVal := "dup"
	mDup := Pg19Model{ID: 1, V: &dupVal}
	cDup := tx.Table(r.qualifiedTable).Create(&mDup)
	dupRawSQL, dupBindings := extractStatementInfo(cDup)
	dupRows := cDup.RowsAffected
	dupTraces := r.logger.drain()

	if cDup.Error == nil {
		r.recordStep(stepRecord{
			Step:         "tx_duplicate_pk_id1",
			Operation:    "Create",
			RawSQL:       dupRawSQL,
			Bindings:     dupBindings,
			RowsAffected: &dupRows,
			BackendPID:   &pidTx,
			Passed:       false,
			Traces:       dupTraces,
		})
		return errors.New("expected duplicate primary key error on id=1, got nil")
	}

	pgErr := extractPgError(cDup.Error)
	errChain := unwrapErrorChain(cDup.Error)
	if pgErr == nil {
		r.recordStep(stepRecord{
			Step:         "tx_duplicate_pk_id1",
			Operation:    "Create",
			RawSQL:       dupRawSQL,
			Bindings:     dupBindings,
			RowsAffected: &dupRows,
			BackendPID:   &pidTx,
			ErrorChain:   errChain,
			Passed:       false,
			Traces:       dupTraces,
		})
		return fmt.Errorf("duplicate PK error did not unwrap to *pgconn.PgError (network/mapping error rejected): %v", cDup.Error)
	}
	if pgErr.SQLState() != "23505" {
		r.recordStep(stepRecord{
			Step:         "tx_duplicate_pk_id1",
			Operation:    "Create",
			RawSQL:       dupRawSQL,
			Bindings:     dupBindings,
			RowsAffected: &dupRows,
			BackendPID:   &pidTx,
			ErrorChain:   errChain,
			SQLState:     pgErr.SQLState(),
			PgError:      toPgErrorRecord(pgErr),
			Passed:       false,
			Traces:       dupTraces,
		})
		return fmt.Errorf("expected SQLSTATE 23505 for duplicate PK, got %q (%s)", pgErr.SQLState(), pgErr.Message)
	}
	r.recordStep(stepRecord{
		Step:         "tx_duplicate_pk_id1",
		Operation:    "Create",
		RawSQL:       dupRawSQL,
		Bindings:     dupBindings,
		RowsAffected: &dupRows,
		BackendPID:   &pidTx,
		TxStatus:     "E",
		ErrorChain:   errChain,
		SQLState:     pgErr.SQLState(),
		PgError:      toPgErrorRecord(pgErr),
		Assertions:   3,
		Passed:       true,
		Traces:       dupTraces,
	})

	// 4. Probe aborted transaction state (E) before rollback -> must return SQLSTATE 25P02.
	var probeVal int
	probeRes := tx.Raw("SELECT 1").Scan(&probeVal)
	probePgErr := extractPgError(probeRes.Error)
	probeTraces := r.logger.drain()
	if probeRes.Error == nil || probePgErr == nil || probePgErr.SQLState() != "25P02" {
		r.recordStep(stepRecord{
			Step:       "tx_aborted_state_probe",
			Operation:  "Raw",
			RawSQL:     "SELECT 1",
			BackendPID: &pidTx,
			TxStatus:   "E",
			ErrorChain: unwrapErrorChain(probeRes.Error),
			SQLState:   sqlStateOf(probeRes.Error),
			PgError:    toPgErrorRecord(probePgErr),
			Passed:     false,
			Traces:     probeTraces,
		})
		return fmt.Errorf("expected aborted transaction SQLSTATE 25P02 before rollback, got err=%v", probeRes.Error)
	}
	r.recordStep(stepRecord{
		Step:       "tx_aborted_state_probe",
		Operation:  "Raw",
		RawSQL:     "SELECT 1",
		BackendPID: &pidTx,
		TxStatus:   "E",
		ErrorChain: unwrapErrorChain(probeRes.Error),
		SQLState:   probePgErr.SQLState(),
		PgError:    toPgErrorRecord(probePgErr),
		Assertions: 2,
		Passed:     true,
		Traces:     probeTraces,
	})

	// 5. Explicit rollback recovers transaction boundary.
	rb := tx.Rollback()
	r.activeTx = nil
	if rb.Error != nil {
		return fmt.Errorf("tx.Rollback after 23505 failed: %w", rb.Error)
	}
	r.recordStep(stepRecord{
		Step:       "tx_rollback_after_23505",
		Operation:  "Rollback",
		BackendPID: &pidTx,
		TxBoundary: "explicit_rollback_after_error",
		TxStatus:   "I",
		Assertions: 1,
		Passed:     true,
		Traces:     r.logger.drain(),
	})

	// 6. Independent native SQL observer confirms no id3 and original two rows intact.
	if err := r.observeAndAssertNativeRows(ctx, "native_observe_after_error_recovery", []observedRow{
		{ID: 1, IsNull: false, Value: strPtr("changed")},
		{ID: 2, IsNull: false, Value: strPtr("")},
	}); err != nil {
		return err
	}

	// 7. Legitimate GORM First id1 still returns "changed", and First id3 returns ErrRecordNotFound.
	changed := "changed"
	var got1 Pg19Model
	q1 := db.Table(r.qualifiedTable).First(&got1, int32(1))
	if err := r.verifyFirstHitStep("first_recovery_id1", q1, &got1, 1, &changed); err != nil {
		return err
	}

	var miss3 Pg19Model
	q3 := db.Table(r.qualifiedTable).First(&miss3, int32(3))
	return r.verifyFirstMissStep("first_recovery_id3_absent", q3, 3)
}

// Task 25: Full continuous model lifecycle (Tasks 21-24) plus database/sql pool close & Stats drain.
func (r *endpointRunner) runPoolCleanup(ctx context.Context) error {
	baselineStats := snapshotPoolStats(r.sqlDB.Stats())
	if baselineStats.MaxOpenConnections != poolMaxOpenConns {
		return fmt.Errorf("expected MaxOpenConnections=%d, got %d", poolMaxOpenConns, baselineStats.MaxOpenConnections)
	}
	r.recordStep(stepRecord{
		Step:       "pool_baseline_stats",
		Operation:  "DB.Stats",
		PoolStats:  &baselineStats,
		Assertions: 1,
		Passed:     true,
		Details: map[string]any{
			"configured_max_open_conns": poolMaxOpenConns,
			"configured_max_idle_conns": poolMaxIdleConns,
		},
	})

	// Execute continuous lifecycle reusing Tasks 21 -> 22 -> 23 -> 24 on the same model & pool.
	if err := r.runInsertRead(ctx); err != nil {
		return err
	}
	if err := r.runUpdateEmptyStage(ctx); err != nil {
		return err
	}
	if err := r.runRollbackStage(ctx); err != nil {
		return err
	}
	if err := r.runErrorRecoveryStage(ctx); err != nil {
		return err
	}

	preCloseStats := snapshotPoolStats(r.sqlDB.Stats())
	if preCloseStats.InUse != 0 {
		return fmt.Errorf("pool still has InUse=%d connections before Close (leaked tx/rows)", preCloseStats.InUse)
	}
	r.recordStep(stepRecord{
		Step:       "pool_pre_close_stats",
		Operation:  "DB.Stats",
		PoolStats:  &preCloseStats,
		Assertions: 1,
		Passed:     true,
	})

	// Explicitly close the database/sql pool and poll Stats() within cleanup_timeout_seconds.
	closeStart := time.Now()
	if err := r.sqlDB.Close(); err != nil {
		return fmt.Errorf("sqlDB.Close failed: %w", err)
	}
	r.poolClosed = true

	deadline := time.Now().Add(r.cleanupTimeout)
	var drainedStats poolStatsRecord
	for {
		drainedStats = snapshotPoolStats(r.sqlDB.Stats())
		if drainedStats.InUse == 0 && drainedStats.OpenConnections == 0 {
			break
		}
		if time.Now().After(deadline) {
			r.recordStep(stepRecord{
				Step:      "pool_close_and_drain",
				Operation: "DB.Close+Stats",
				PoolStats: &drainedStats,
				Passed:    false,
				Details: map[string]any{
					"drain_elapsed_ms": time.Since(closeStart).Milliseconds(),
					"timeout_seconds":  int(r.cleanupTimeout.Seconds()),
				},
			})
			return fmt.Errorf("pool did not drain within %s: InUse=%d OpenConnections=%d", r.cleanupTimeout, drainedStats.InUse, drainedStats.OpenConnections)
		}
		time.Sleep(20 * time.Millisecond)
	}

	r.recordStep(stepRecord{
		Step:       "pool_close_and_drain",
		Operation:  "DB.Close+Stats",
		PoolStats:  &drainedStats,
		Assertions: 3,
		Passed:     true,
		Details: map[string]any{
			"drain_elapsed_ms": time.Since(closeStart).Milliseconds(),
			"in_use_zero":      drainedStats.InUse == 0,
			"open_conns_zero":  drainedStats.OpenConnections == 0,
		},
	})

	return nil
}

func (r *endpointRunner) verifyCreateStep(stepName string, res *gorm.DB, model *Pg19Model, wantID int32, wantV *string) error {
	rawSQL, bindings := extractStatementInfo(res)
	rows := res.RowsAffected
	retPath := "exec"
	if strings.Contains(strings.ToUpper(rawSQL), "RETURNING") {
		retPath = "returning"
	}
	traces := r.logger.drain()

	if res.Error != nil {
		r.recordStep(stepRecord{
			Step:         stepName,
			Operation:    "Create",
			RawSQL:       rawSQL,
			Bindings:     bindings,
			RowsAffected: &rows,
			ReturnPath:   retPath,
			ErrorChain:   unwrapErrorChain(res.Error),
			SQLState:     sqlStateOf(res.Error),
			PgError:      toPgErrorRecord(extractPgError(res.Error)),
			Passed:       false,
			Traces:       traces,
		})
		return fmt.Errorf("%s Create error: %w", stepName, res.Error)
	}
	if res.RowsAffected != 1 {
		return fmt.Errorf("%s expected RowsAffected=1, got %d", stepName, res.RowsAffected)
	}
	if model.ID != wantID {
		return fmt.Errorf("%s expected model.ID=%d, got %d", stepName, wantID, model.ID)
	}
	if !equalStringPtr(model.V, wantV) {
		return fmt.Errorf("%s expected model.V=%s, got %s", stepName, formatStringPtr(wantV), formatStringPtr(model.V))
	}

	r.recordStep(stepRecord{
		Step:         stepName,
		Operation:    "Create",
		RawSQL:       rawSQL,
		Bindings:     bindings,
		RowsAffected: &rows,
		ReturnPath:   retPath,
		Assertions:   4,
		Passed:       true,
		Details: map[string]any{
			"returned_id": model.ID,
			"is_null":     model.V == nil,
		},
		Traces: traces,
	})
	return nil
}

func (r *endpointRunner) verifyFirstHitStep(stepName string, res *gorm.DB, got *Pg19Model, wantID int32, wantV *string) error {
	return r.verifyFirstHitStepWithPID(stepName, res, got, wantID, wantV, nil, "I")
}

func (r *endpointRunner) verifyFirstHitStepWithPID(stepName string, res *gorm.DB, got *Pg19Model, wantID int32, wantV *string, pid *int32, txStatus string) error {
	rawSQL, bindings := extractStatementInfo(res)
	rows := res.RowsAffected
	traces := r.logger.drain()

	if res.Error != nil {
		r.recordStep(stepRecord{
			Step:         stepName,
			Operation:    "First",
			RawSQL:       rawSQL,
			Bindings:     bindings,
			RowsAffected: &rows,
			BackendPID:   pid,
			TxStatus:     txStatus,
			ErrorChain:   unwrapErrorChain(res.Error),
			SQLState:     sqlStateOf(res.Error),
			PgError:      toPgErrorRecord(extractPgError(res.Error)),
			Passed:       false,
			Traces:       traces,
		})
		return fmt.Errorf("%s First error: %w", stepName, res.Error)
	}
	if res.RowsAffected != 1 {
		return fmt.Errorf("%s expected RowsAffected=1, got %d", stepName, res.RowsAffected)
	}
	if got.ID != wantID {
		return fmt.Errorf("%s expected got.ID=%d, got %d", stepName, wantID, got.ID)
	}
	if !equalStringPtr(got.V, wantV) {
		return fmt.Errorf("%s expected got.V=%s, got %s", stepName, formatStringPtr(wantV), formatStringPtr(got.V))
	}

	r.recordStep(stepRecord{
		Step:         stepName,
		Operation:    "First",
		RawSQL:       rawSQL,
		Bindings:     bindings,
		RowsAffected: &rows,
		BackendPID:   pid,
		TxStatus:     txStatus,
		ObservedRows: []observedRow{
			{ID: got.ID, IsNull: got.V == nil, Value: cloneStringPtr(got.V)},
		},
		Assertions: 4,
		Passed:     true,
		Traces:     traces,
	})
	return nil
}

func (r *endpointRunner) verifyFirstMissStep(stepName string, res *gorm.DB, queryID int32) error {
	rawSQL, bindings := extractStatementInfo(res)
	rows := res.RowsAffected
	traces := r.logger.drain()

	if !errors.Is(res.Error, gorm.ErrRecordNotFound) {
		r.recordStep(stepRecord{
			Step:         stepName,
			Operation:    "First",
			RawSQL:       rawSQL,
			Bindings:     bindings,
			RowsAffected: &rows,
			ErrorChain:   unwrapErrorChain(res.Error),
			Passed:       false,
			Traces:       traces,
		})
		return fmt.Errorf("%s expected gorm.ErrRecordNotFound for id=%d, got %v", stepName, queryID, res.Error)
	}
	if res.RowsAffected != 0 {
		return fmt.Errorf("%s expected RowsAffected=0 for miss, got %d", stepName, res.RowsAffected)
	}

	r.recordStep(stepRecord{
		Step:         stepName,
		Operation:    "First",
		RawSQL:       rawSQL,
		Bindings:     bindings,
		RowsAffected: &rows,
		ErrorChain:   unwrapErrorChain(res.Error),
		Assertions:   2,
		Passed:       true,
		Details: map[string]any{
			"query_id":                queryID,
			"is_err_record_not_found": true,
		},
		Traces: traces,
	})
	return nil
}

func (r *endpointRunner) verifyUpdateStep(stepName string, res *gorm.DB, targetID int32, wantV *string) error {
	return r.verifyUpdateStepWithPID(stepName, res, targetID, wantV, nil, "I")
}

func (r *endpointRunner) verifyUpdateStepWithPID(stepName string, res *gorm.DB, targetID int32, wantV *string, pid *int32, txStatus string) error {
	rawSQL, bindings := extractStatementInfo(res)
	rows := res.RowsAffected
	traces := r.logger.drain()

	if res.Error != nil {
		r.recordStep(stepRecord{
			Step:         stepName,
			Operation:    "Select+Updates",
			RawSQL:       rawSQL,
			Bindings:     bindings,
			RowsAffected: &rows,
			BackendPID:   pid,
			TxStatus:     txStatus,
			ErrorChain:   unwrapErrorChain(res.Error),
			SQLState:     sqlStateOf(res.Error),
			PgError:      toPgErrorRecord(extractPgError(res.Error)),
			Passed:       false,
			Traces:       traces,
		})
		return fmt.Errorf("%s Updates error: %w", stepName, res.Error)
	}
	if res.RowsAffected != 1 {
		return fmt.Errorf("%s expected RowsAffected=1, got %d", stepName, res.RowsAffected)
	}
	upperSQL := strings.ToUpper(rawSQL)
	if !strings.Contains(upperSQL, "UPDATE") || !strings.Contains(strings.ToLower(rawSQL), "\"v\"") {
		return fmt.Errorf("%s generated SQL did not explicitly update column v: %q", stepName, rawSQL)
	}

	r.recordStep(stepRecord{
		Step:         stepName,
		Operation:    "Select+Updates",
		RawSQL:       rawSQL,
		Bindings:     bindings,
		RowsAffected: &rows,
		BackendPID:   pid,
		TxStatus:     txStatus,
		Assertions:   3,
		Passed:       true,
		Details: map[string]any{
			"target_id":       targetID,
			"expected_is_nil": wantV == nil,
			"expected_len":    stringPtrLen(wantV),
		},
		Traces: traces,
	})
	return nil
}

func (r *endpointRunner) verifyOmittedUpdateStep(stepName string, res *gorm.DB, targetID int32) error {
	rawSQL, bindings := extractStatementInfo(res)
	rows := res.RowsAffected
	traces := r.logger.drain()

	if res.Error != nil {
		return fmt.Errorf("%s omitted-field Updates returned unexpected error: %w", stepName, res.Error)
	}
	if res.RowsAffected != 0 {
		return fmt.Errorf("%s omitted-field Updates must not modify rows (got RowsAffected=%d, SQL=%q)", stepName, res.RowsAffected, rawSQL)
	}

	r.recordStep(stepRecord{
		Step:         stepName,
		Operation:    "Updates(omitted)",
		RawSQL:       rawSQL,
		Bindings:     bindings,
		RowsAffected: &rows,
		Assertions:   2,
		Passed:       true,
		Details: map[string]any{
			"target_id":       targetID,
			"omitted_noop_ok": true,
		},
		Traces: traces,
	})
	return nil
}

func (r *endpointRunner) observeAndAssertNativeRows(ctx context.Context, stepName string, expected []observedRow) error {
	query := fmt.Sprintf("SELECT id, v FROM %s ORDER BY id", r.qualifiedTable)
	rows, err := r.adminDB.QueryContext(ctx, query)
	if err != nil {
		return fmt.Errorf("%s native SQL query failed: %w", stepName, err)
	}
	defer func() {
		_ = rows.Close()
	}()

	var colMeta []columnMetaRecord
	if types, err := rows.ColumnTypes(); err == nil {
		for _, ct := range types {
			rec := columnMetaRecord{
				Name:         ct.Name(),
				DatabaseType: ct.DatabaseTypeName(),
			}
			if nullable, ok := ct.Nullable(); ok {
				n := nullable
				rec.Nullable = &n
			}
			colMeta = append(colMeta, rec)
		}
	}

	var got []observedRow
	for rows.Next() {
		var id int32
		var v sql.NullString
		if err := rows.Scan(&id, &v); err != nil {
			return fmt.Errorf("%s native SQL scan failed: %w", stepName, err)
		}
		row := observedRow{ID: id, IsNull: !v.Valid}
		if v.Valid {
			val := v.String
			row.Value = &val
		}
		got = append(got, row)
	}
	if err := rows.Err(); err != nil {
		return fmt.Errorf("%s native SQL rows iteration error: %w", stepName, err)
	}

	if len(got) != len(expected) {
		r.recordStep(stepRecord{
			Step:         stepName,
			Operation:    "NativeSQLObserve",
			RawSQL:       query,
			ObservedRows: got,
			ColumnMeta:   colMeta,
			Passed:       false,
		})
		return fmt.Errorf("%s expected %d rows, got %d (%+v)", stepName, len(expected), len(got), got)
	}
	for i := range expected {
		if got[i].ID != expected[i].ID || got[i].IsNull != expected[i].IsNull || !equalStringPtr(got[i].Value, expected[i].Value) {
			r.recordStep(stepRecord{
				Step:         stepName,
				Operation:    "NativeSQLObserve",
				RawSQL:       query,
				ObservedRows: got,
				ColumnMeta:   colMeta,
				Passed:       false,
			})
			return fmt.Errorf("%s row[%d] mismatch: expected (id=%d, null=%v, v=%s), got (id=%d, null=%v, v=%s)",
				stepName, i,
				expected[i].ID, expected[i].IsNull, formatStringPtr(expected[i].Value),
				got[i].ID, got[i].IsNull, formatStringPtr(got[i].Value),
			)
		}
	}

	r.recordStep(stepRecord{
		Step:         stepName,
		Operation:    "NativeSQLObserve",
		RawSQL:       query,
		ObservedRows: got,
		ColumnMeta:   colMeta,
		Assertions:   1 + len(expected)*2,
		Passed:       true,
	})
	return nil
}

func (r *endpointRunner) recordStep(rec stepRecord) {
	rec.Seq = len(r.steps) + 1
	rec.Endpoint = r.endpoint
	rec.CaseSlug = r.caseSlug
	rec.TimestampUTC = nowUTC()
	r.assertions += rec.Assertions
	r.steps = append(r.steps, rec)
}

// cleanup always runs in the finally path with a fresh bounded context,
// rolling back any active tx, closing the GORM pool, dropping only this run's
// table via the independent admin connection, verifying table absence, and closing adminDB.
func (r *endpointRunner) cleanup() endpointCleanupRecord {
	rec := endpointCleanupRecord{
		Endpoint:       r.endpoint,
		QualifiedTable: r.qualifiedTable,
	}
	var errs []string

	if r.activeTx != nil {
		if rb := r.activeTx.Rollback(); rb.Error != nil && !errors.Is(rb.Error, sql.ErrTxDone) {
			errs = append(errs, fmt.Sprintf("rollback active tx: %v", rb.Error))
		} else {
			rec.ActiveTxRolledBack = true
		}
		r.activeTx = nil
	}

	if r.sqlDB != nil {
		if !r.poolClosed {
			if err := r.sqlDB.Close(); err != nil {
				errs = append(errs, fmt.Sprintf("close gorm sql.DB: %v", err))
			} else {
				r.poolClosed = true
			}
		}
		rec.PoolClosed = r.poolClosed
		stats := snapshotPoolStats(r.sqlDB.Stats())
		rec.PoolStatsAfterClose = &stats
		if stats.InUse != 0 || stats.OpenConnections != 0 {
			errs = append(errs, fmt.Sprintf("gorm pool not drained after Close: InUse=%d OpenConnections=%d", stats.InUse, stats.OpenConnections))
		}
	} else {
		rec.PoolClosed = true
	}

	if r.adminDB != nil {
		cleanupCtx, cancel := context.WithTimeout(context.Background(), r.cleanupTimeout)
		defer cancel()

		dropSQL := fmt.Sprintf("DROP TABLE IF EXISTS %s", r.qualifiedTable)
		if _, err := r.adminDB.ExecContext(cleanupCtx, dropSQL); err != nil {
			errs = append(errs, fmt.Sprintf("drop table %s: %v", r.qualifiedTable, err))
		} else {
			rec.TableDropped = true
			var count int64
			checkSQL := "SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = 'public' AND table_name = $1"
			if err := r.adminDB.QueryRowContext(cleanupCtx, checkSQL, r.tableIdent).Scan(&count); err != nil {
				errs = append(errs, fmt.Sprintf("verify table absence: %v", err))
			} else if count != 0 {
				errs = append(errs, fmt.Sprintf("table %s still present after DROP (count=%d)", r.qualifiedTable, count))
			} else {
				rec.TableAbsentVerified = true
			}
		}

		if err := r.adminDB.Close(); err != nil {
			errs = append(errs, fmt.Sprintf("close admin sql.DB: %v", err))
		} else {
			rec.AdminConnClosed = true
		}
	} else {
		rec.TableDropped = true
		rec.TableAbsentVerified = true
		rec.AdminConnClosed = true
	}

	rec.CleanupOK = len(errs) == 0
	if !rec.CleanupOK {
		rec.Error = strings.Join(errs, "; ")
	}
	return rec
}

func compareEndpointRuns(ref, aster *endpointRunner) (int, error) {
	if len(ref.steps) != len(aster.steps) {
		return 0, fmt.Errorf("step count mismatch: reference=%d, aster=%d", len(ref.steps), len(aster.steps))
	}
	assertions := 1
	for i := range ref.steps {
		rs := ref.steps[i]
		as := aster.steps[i]
		if rs.Step != as.Step || rs.Operation != as.Operation {
			return assertions, fmt.Errorf("step[%d] mismatch: reference=(%s,%s), aster=(%s,%s)", i, rs.Step, rs.Operation, as.Step, as.Operation)
		}
		if rs.Passed != as.Passed {
			return assertions, fmt.Errorf("step[%d] %s passed mismatch: reference=%v, aster=%v", i, rs.Step, rs.Passed, as.Passed)
		}
		if rs.SQLState != as.SQLState {
			return assertions, fmt.Errorf("step[%d] %s SQLSTATE mismatch: reference=%q, aster=%q", i, rs.Step, rs.SQLState, as.SQLState)
		}
		if rs.ReturnPath != as.ReturnPath {
			return assertions, fmt.Errorf("step[%d] %s return_path mismatch: reference=%q, aster=%q", i, rs.Step, rs.ReturnPath, as.ReturnPath)
		}
		if (rs.RowsAffected == nil) != (as.RowsAffected == nil) || (rs.RowsAffected != nil && *rs.RowsAffected != *as.RowsAffected) {
			return assertions, fmt.Errorf("step[%d] %s rows_affected mismatch", i, rs.Step)
		}
		if len(rs.ObservedRows) != len(as.ObservedRows) {
			return assertions, fmt.Errorf("step[%d] %s observed_rows count mismatch: reference=%d, aster=%d", i, rs.Step, len(rs.ObservedRows), len(as.ObservedRows))
		}
		for j := range rs.ObservedRows {
			rr := rs.ObservedRows[j]
			ar := as.ObservedRows[j]
			if rr.ID != ar.ID || rr.IsNull != ar.IsNull || !equalStringPtr(rr.Value, ar.Value) {
				return assertions, fmt.Errorf("step[%d] %s observed_rows[%d] mismatch: reference=%+v, aster=%+v", i, rs.Step, j, rr, ar)
			}
		}
		assertions += 5
	}
	return assertions, nil
}

func queryBackendPID(db *gorm.DB) (int32, error) {
	var pid int32
	res := db.Raw("SELECT pg_backend_pid()").Scan(&pid)
	if res.Error != nil {
		return 0, res.Error
	}
	if pid <= 0 {
		return 0, fmt.Errorf("unexpected pg_backend_pid=%d", pid)
	}
	return pid, nil
}

func extractStatementInfo(res *gorm.DB) (string, []bindingRecord) {
	if res == nil || res.Statement == nil {
		return "", nil
	}
	rawSQL := res.Statement.SQL.String()
	vars := res.Statement.Vars
	if len(vars) == 0 {
		return rawSQL, nil
	}
	bindings := make([]bindingRecord, 0, len(vars))
	for i, v := range vars {
		rec := bindingRecord{Index: i + 1}
		switch typed := v.(type) {
		case nil:
			rec.GoType = "nil"
			rec.IsNull = true
		case *string:
			rec.GoType = "*string"
			if typed == nil {
				rec.IsNull = true
			} else {
				rec.IsNull = false
				rec.Value = *typed
			}
		case string:
			rec.GoType = "string"
			rec.IsNull = false
			rec.Value = typed
		case int32:
			rec.GoType = "int32"
			rec.Value = fmt.Sprintf("%d", typed)
		case int:
			rec.GoType = "int"
			rec.Value = fmt.Sprintf("%d", typed)
		default:
			rec.GoType = fmt.Sprintf("%T", v)
			rec.Value = sanitizeLogText(fmt.Sprintf("%v", v))
		}
		bindings = append(bindings, rec)
	}
	return rawSQL, bindings
}

func extractPgError(err error) *pgconn.PgError {
	if err == nil {
		return nil
	}
	var pgErr *pgconn.PgError
	if errors.As(err, &pgErr) {
		return pgErr
	}
	return nil
}

func sqlStateOf(err error) string {
	if pgErr := extractPgError(err); pgErr != nil {
		return pgErr.SQLState()
	}
	return ""
}

func toPgErrorRecord(pgErr *pgconn.PgError) *pgErrorRecord {
	if pgErr == nil {
		return nil
	}
	return &pgErrorRecord{
		Severity:       pgErr.Severity,
		Code:           pgErr.Code,
		SQLState:       pgErr.SQLState(),
		Message:        pgErr.Message,
		Detail:         pgErr.Detail,
		Hint:           pgErr.Hint,
		SchemaName:     pgErr.SchemaName,
		TableName:      pgErr.TableName,
		ColumnName:     pgErr.ColumnName,
		ConstraintName: pgErr.ConstraintName,
	}
}

func unwrapErrorChain(err error) []string {
	if err == nil {
		return nil
	}
	var chain []string
	cur := err
	for cur != nil && len(chain) < 16 {
		chain = append(chain, fmt.Sprintf("%T: %s", cur, sanitizeLogText(cur.Error())))
		cur = errors.Unwrap(cur)
	}
	return chain
}

func snapshotPoolStats(s sql.DBStats) poolStatsRecord {
	return poolStatsRecord{
		MaxOpenConnections: s.MaxOpenConnections,
		OpenConnections:    s.OpenConnections,
		InUse:              s.InUse,
		Idle:               s.Idle,
		WaitCount:          s.WaitCount,
		WaitDurationMs:     s.WaitDuration.Milliseconds(),
		MaxIdleClosed:      s.MaxIdleClosed,
		MaxLifetimeClosed:  s.MaxLifetimeClosed,
	}
}

func withFixedSessionParams(dsn string) string {
	trimmed := strings.TrimSpace(dsn)
	if strings.HasPrefix(trimmed, "postgres://") || strings.HasPrefix(trimmed, "postgresql://") {
		parsed, err := url.Parse(trimmed)
		if err != nil {
			return trimmed
		}
		q := parsed.Query()
		q.Set("client_encoding", "UTF8")
		q.Set("TimeZone", "UTC")
		q.Set("search_path", "public")
		parsed.RawQuery = q.Encode()
		return parsed.String()
	}

	lower := strings.ToLower(trimmed)
	var b strings.Builder
	b.WriteString(trimmed)
	if !strings.Contains(lower, "client_encoding=") {
		b.WriteString(" client_encoding=UTF8")
	}
	if !strings.Contains(lower, "timezone=") {
		b.WriteString(" TimeZone=UTC")
	}
	if !strings.Contains(lower, "search_path=") {
		b.WriteString(" search_path=public")
	}
	return b.String()
}

func redactDSN(dsn string) string {
	trimmed := strings.TrimSpace(dsn)
	if strings.HasPrefix(trimmed, "postgres://") || strings.HasPrefix(trimmed, "postgresql://") {
		if idx := strings.Index(trimmed, "://"); idx >= 0 {
			scheme := trimmed[:idx+3]
			rest := trimmed[idx+3:]
			if at := strings.Index(rest, "@"); at >= 0 {
				return scheme + "<redacted>@" + rest[at+1:]
			}
		}
		return trimmed
	}
	fields := strings.Fields(trimmed)
	out := make([]string, 0, len(fields))
	for _, token := range fields {
		parts := strings.SplitN(token, "=", 2)
		if len(parts) == 2 {
			k := strings.ToLower(parts[0])
			if strings.Contains(k, "pass") || strings.Contains(k, "secret") || strings.Contains(k, "token") {
				out = append(out, parts[0]+"=<redacted>")
				continue
			}
		}
		out = append(out, token)
	}
	return strings.Join(out, " ")
}

func sanitizeLogText(s string) string {
	if strings.Contains(s, "postgres://") || strings.Contains(s, "postgresql://") {
		return redactDSN(s)
	}
	lower := strings.ToLower(s)
	if strings.Contains(lower, "password=") || strings.Contains(lower, "secret=") {
		return redactDSN(s)
	}
	return s
}

func buildTableIdent(caseSlug, runID string) string {
	cleanSlug := sanitizeIdent(caseSlug)
	cleanRun := sanitizeIdent(runID)
	ident := "pg19_m_" + cleanSlug + "_" + cleanRun
	if len(ident) <= 60 {
		return ident
	}
	sum := sha256.Sum256([]byte(caseSlug + ":" + runID))
	suffix := hex.EncodeToString(sum[:4])
	prefix := "pg19_m_" + cleanSlug + "_"
	maxRun := 60 - len(prefix) - 1 - len(suffix)
	if maxRun < 1 {
		maxRun = 1
	}
	if len(cleanRun) > maxRun {
		cleanRun = cleanRun[:maxRun]
	}
	return prefix + cleanRun + "_" + suffix
}

func sanitizeIdent(raw string) string {
	var b strings.Builder
	for i := 0; i < len(raw); i++ {
		c := raw[i]
		if (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' {
			b.WriteByte(c)
		} else if c >= 'A' && c <= 'Z' {
			b.WriteByte(c + ('a' - 'A'))
		} else {
			b.WriteByte('_')
		}
	}
	if b.Len() == 0 {
		return "r"
	}
	return b.String()
}

func writeJSONFile(path string, v any) error {
	data, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return err
	}
	data = append(data, '\n')
	return os.WriteFile(path, data, 0o600)
}

func writeJSONLFile(path string, steps []stepRecord) error {
	var b strings.Builder
	for _, s := range steps {
		line, err := json.Marshal(s)
		if err != nil {
			return err
		}
		b.Write(line)
		b.WriteByte('\n')
	}
	return os.WriteFile(path, []byte(b.String()), 0o600)
}

func fileSHA256OrEmpty(path string) string {
	data, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func nowUTC() string {
	return time.Now().UTC().Format(time.RFC3339Nano)
}

func strPtr(s string) *string {
	v := s
	return &v
}

func cloneStringPtr(p *string) *string {
	if p == nil {
		return nil
	}
	v := *p
	return &v
}

func equalStringPtr(a, b *string) bool {
	if a == nil && b == nil {
		return true
	}
	if a == nil || b == nil {
		return false
	}
	return *a == *b
}

func formatStringPtr(p *string) string {
	if p == nil {
		return "<NULL>"
	}
	return fmt.Sprintf("%q", *p)
}

func stringPtrLen(p *string) int {
	if p == nil {
		return -1
	}
	return len(*p)
}
