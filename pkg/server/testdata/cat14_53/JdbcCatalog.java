// Copyright 2026 AsterSQL.
import java.sql.*;
import java.util.*;
import org.postgresql.core.BaseConnection;
import org.postgresql.core.Field;
import org.postgresql.core.TransactionState;
import org.postgresql.jdbc.PgResultSet;
import org.postgresql.PGResultSetMetaData;
import java.util.logging.*;

class JdbcCatalog {
    static final String NONE = "cat14_53_none";
    static final java.lang.reflect.Field RESULT_FIELDS = resultFields();

    static java.lang.reflect.Field resultFields() {
        try {
            java.lang.reflect.Field fields = PgResultSet.class.getDeclaredField("fields");
            fields.setAccessible(true);
            return fields;
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    static void evidence(String value) { System.out.println("EVIDENCE " + value); }
    static final String DB = "cat14_53_catalog";
    static final String OWNER = "cat14_53_owner";
    static final String READER = "cat14_53_reader";
    static String host, port, bootstrap;

    static void sql(Connection c, String s) throws SQLException {
        try (Statement st = c.createStatement()) { st.execute(s); }
    }
    static Connection connect(String db, String user, boolean hide, boolean simple) throws SQLException {
        Properties p = new Properties();
        p.setProperty("user", user);
        p.setProperty("password", "");
        p.setProperty("sslmode", "disable");
        p.setProperty("prepareThreshold", "1");
        if (simple) p.setProperty("preferQueryMode", "simple");
        p.setProperty("hideUnprivilegedObjects", Boolean.toString(hide));
        return DriverManager.getConnection("jdbc:postgresql://" + host + ":" + port + "/" + db, p);
    }
    interface Call { ResultSet run() throws SQLException; }
    static void capture(String label, Call call) throws SQLException {
        evidence("CALL " + label);
        try (ResultSet rows = call.run()) {
            ResultSetMetaData md = rows.getMetaData();
            var pg = md.unwrap(PGResultSetMetaData.class);
            Field[] fields;
            try {
                fields = (Field[]) RESULT_FIELDS.get(rows.unwrap(PgResultSet.class));
            } catch (IllegalAccessException e) {
                throw new AssertionError(e);
            }
            if (fields.length != md.getColumnCount()) throw new AssertionError(label);
            for (int i = 1; i <= fields.length; i++) {
                Field field = fields[i - 1];
                evidence(String.format("COLUMN %d %s jdbc=%d/%s pg=%d/%d/%d source=%d/%d format=%d base=%s.%s.%s",
                    i, md.getColumnLabel(i), md.getColumnType(i), md.getColumnTypeName(i),
                    field.getOID(), field.getLength(), field.getMod(), field.getTableOid(),
                    field.getPositionInTable(), field.getFormat(),
                    pg.getBaseSchemaName(i), pg.getBaseTableName(i), pg.getBaseColumnName(i)));
            }
            int count = 0;
            while (rows.next()) {
                count++;
                for (int i = 1; i <= fields.length; i++) {
                    Object obj = rows.getObject(i);
                    boolean objNull = rows.wasNull();
                    String str = rows.getString(i);
                    boolean strNull = rows.wasNull();
                    if (objNull != (obj == null) || strNull != (str == null)) throw new AssertionError(label);
                    evidence(String.format("VALUE %d %s %s %s %s", i,
                        obj == null ? "NULL" : obj.getClass().getName() + "=[" + obj + "]", objNull,
                        str == null ? "NULL" : "[" + str + "]", strNull));
                }
            }
            evidence("ROWS " + count);
        }
    }

    interface Action { void run() throws SQLException; }

    static void expectState(String label, String state, Action action) throws SQLException {
        try {
            action.run();
        } catch (SQLException e) {
            if (!state.equals(e.getSQLState())) throw e;
            evidence("SQLSTATE " + label + " " + state);
            return;
        }
        throw new AssertionError(label + " did not fail with " + state);
    }

    static void ready(Connection c, TransactionState expected) throws SQLException {
        TransactionState actual = c.unwrap(BaseConnection.class).getTransactionState();
        if (actual != expected) throw new AssertionError("expected " + expected + ", got " + actual);
        evidence("TRANSACTION " + actual);
    }

    static void recover(Connection c) throws SQLException {
        try (Statement st = c.createStatement(); ResultSet rs = st.executeQuery("SELECT 1")) {
            if (!rs.next() || rs.getInt(1) != 1 || rs.next()) throw new AssertionError("recovery");
            evidence("RECOVERY 1");
        }
    }
    static void trace() {
        Logger logger = Logger.getLogger("org.postgresql");
        logger.setUseParentHandlers(false);
        logger.setLevel(Level.FINEST);
        logger.addHandler(new Handler() {
            final java.util.logging.Formatter formatter = new SimpleFormatter();
            public void publish(LogRecord record) {
                String msg = record.getMessage();
                if (msg.contains("FE=> SimpleQuery(") || msg.contains("FE=> Parse(") || msg.contains("FE=> Bind(") ||
                    msg.contains("FE=> Describe(") || msg.contains("FE=> Execute(") ||
                    msg.contains("<=BE RowDescription(") || msg.contains("<=BE ReadyForQuery(") ||
                    msg.contains("<=BE ParseComplete") || msg.contains("<=BE ParameterDescription(") || msg.startsWith("Field(")) {
                    System.out.println("WIRE " + formatter.formatMessage(record));
                }
            }
            public void flush() {}
            public void close() {}
        });
    }
    static void matrix(String user, boolean hide, String phase, boolean full) throws SQLException {
        try (Connection c = connect(DB, user, hide, false)) {
            sql(c, "SET search_path TO public,pg_catalog");
            DatabaseMetaData md = c.getMetaData();
            if (!md.getDriverVersion().equals("42.7.8")) throw new AssertionError(md.getDriverVersion());
            System.out.println("RUNTIME driver=" + md.getDriverVersion() + " server="
                + md.getDatabaseProductVersion() + " java=" + System.getProperty("java.runtime.version"));
            evidence("PHASE " + phase + " " + user + " hide=" + hide);
            String esc = md.getSearchStringEscape();
            if (phase.equals("empty")) {
                try (Statement st = c.createStatement()) {
                    capture("isolated:current_schemas", () -> st.executeQuery(
                        "SELECT (pg_catalog.current_schemas(true))[1] FROM pg_catalog.pg_namespace WHERE nspname = 'public'"));
                }
            }
            capture("schemas:baseline", () -> md.getSchemas(DB, "public"));
            capture("tables:baseline", () -> md.getTables(DB, "public", "jdbc_probe", new String[]{"TABLE"}));
            if (phase.equals("no grants") && hide) {
                try (Statement st = c.createStatement()) {
                    capture("isolated:system-table-acl", () -> st.executeQuery(
                        "SELECT has_table_privilege(1259::oid, 'SELECT, INSERT, UPDATE, DELETE, REFERENCES, TRIGGER')"));
                }
                capture("system schema", () -> md.getSchemas(DB, "pg_catalog"));
                capture("system table", () -> md.getTables(DB, "pg_catalog", "pg_class", new String[]{"SYSTEM TABLE"}));
            }
            if (!full) return;
            for (String catalog : new String[]{null, "", "other"}) {
                capture("schemas:catalog=[" + catalog + "]", () -> md.getSchemas(catalog, "public"));
                capture("tables:catalog=[" + catalog + "]", () -> md.getTables(catalog, "public", "jdbc_probe", new String[]{"TABLE"}));
            }
            for (String pattern : new String[]{null, "", "%", "jdbc_%", "jdbc" + esc + "_%","jdbcX%"}) {
                capture("schemas:pattern=[" + pattern + "]", () -> md.getSchemas(DB, pattern));
                capture("tables:schema-pattern=[" + pattern + "]", () -> md.getTables(DB, pattern, "jdbc_probe", new String[]{"TABLE"}));
            }
            for (String pattern : new String[]{null, "", "%", "jdbc_%", "jdbc" + esc + "_%", "Jdbc" + esc + "_Case", "Jdbc" + esc + "%Literal", "Jdbc.Dot"}) {
                capture("tables:name-pattern=[" + pattern + "]", () -> md.getTables(DB, "public", pattern, new String[]{"TABLE"}));
            }
            if (user.equals(OWNER)) {
                capture("unreached incomplete escape", () -> md.getSchemas(DB, "public" + esc));
                expectState("invalid pattern in idle", "22025", () -> {
                    try (var ignored = md.getSchemas(DB, "publi" + esc)) {}
                });
                ready(c, TransactionState.IDLE);
                recover(c);
                c.setAutoCommit(false);
                recover(c);
                ready(c, TransactionState.OPEN);
                expectState("invalid pattern in transaction", "22025", () -> {
                    try (var ignored = md.getSchemas(DB, "publi" + esc)) {}
                });
                ready(c, TransactionState.FAILED);
                expectState("failed transaction", "25P02", () -> recover(c));
                c.rollback();
                c.setAutoCommit(true);
                ready(c, TransactionState.IDLE);
                recover(c);
                try (PreparedStatement path = c.prepareStatement(
                    "SELECT (pg_catalog.current_schemas(true))[1] AS first_schema "
                    + "FROM pg_catalog.pg_namespace WHERE nspname = 'public'")) {
                    capture("prepared path public", path::executeQuery);
                    sql(c, "SET search_path TO pg_catalog,public");
                    capture("prepared path pg_catalog", path::executeQuery);
                    sql(c, "SET search_path TO public,pg_catalog");
                }
            }
            for (String[] types : new String[][]{null, {}, {"TABLE"}, {"VIEW"}}) {
                capture("tables:types=" + Arrays.toString(types), () -> md.getTables(DB, "public", "jdbc_%", types));
            }
        }
    }
    public static void main(String[] args) throws Exception {
        host = args[0];
        port = args[1];
        bootstrap = args[2];
        var jar = java.nio.file.Path.of(org.postgresql.Driver.class.getProtectionDomain()
            .getCodeSource().getLocation().toURI());
        var sha256 = HexFormat.of().formatHex(java.security.MessageDigest.getInstance("SHA-256")
            .digest(java.nio.file.Files.readAllBytes(jar)));
        if (!sha256.equals("2a32a9dcbc42d67a50ad3a0de5efd102c8d2be46720045f2cbd6689f160ab7c7")) {
            throw new AssertionError("unexpected JDBC driver SHA-256 " + sha256);
        }
        System.out.println("JDBC SHA-256 " + sha256);
        if (args[3].equals("setup")) {
            try (Connection admin = connect(bootstrap, "root", false, true)) {
                sql(admin, "CREATE ROLE " + OWNER + " LOGIN");
                sql(admin, "CREATE ROLE " + READER + " LOGIN");
                sql(admin, "CREATE ROLE " + NONE + " LOGIN");
                sql(admin, "CREATE DATABASE " + DB);
                sql(admin, "ALTER DATABASE " + DB + " OWNER TO " + OWNER);
            }
            try (Connection c = connect(DB, "root", false, true)) {
                sql(c, "ALTER SCHEMA public OWNER TO root");
                sql(c, "REVOKE CONNECT ON DATABASE " + DB + " FROM PUBLIC");
                sql(c, "GRANT CONNECT ON DATABASE " + DB + " TO " + READER);
                sql(c, "REVOKE USAGE ON SCHEMA public FROM PUBLIC");
                sql(c, "GRANT USAGE, CREATE ON SCHEMA public TO " + OWNER);
            }
            return;
        }
        try (Connection owner = connect(DB, OWNER, false, true)) {
            trace();
            expectState("CONNECT", "42501", () -> {
                try (var ignored = connect(DB, NONE, false, false)) {}
            });
            matrix(OWNER, false, "empty", false);
            sql(owner, "CREATE TABLE public.jdbc_probe (id integer)");
            sql(owner, "CREATE TABLE public.\"Jdbc_Case\" (id integer)");
            sql(owner, "CREATE TABLE public.\"Jdbc.Dot\" (id integer)");
            sql(owner, "CREATE TABLE public.\"Jdbc%Literal\" (id integer)");
            sql(owner, "CREATE TABLE public.jdbcXprobe (id integer)");
            sql(owner, "CREATE VIEW public.jdbc_view AS SELECT id FROM public.jdbc_probe");
            sql(owner, "CREATE SCHEMA jdbc_probe_schema");
            sql(owner, "CREATE SCHEMA jdbcXprobe_schema");
            sql(owner, "COMMENT ON TABLE public.\"Jdbc_Case\" IS 'metadata table'");
            matrix(OWNER, false, "created", true);
            matrix(READER, false, "no grants", false);
            matrix(READER, true, "no grants", true);
            try (Connection admin = connect(DB, "root", false, true)) {
                sql(admin, "GRANT USAGE ON SCHEMA public TO " + READER);
            }
            matrix(READER, true, "usage", false);
            sql(owner, "GRANT SELECT ON public.jdbc_probe TO " + READER);
            matrix(READER, true, "select", false);
            sql(owner, "REVOKE SELECT ON public.jdbc_probe FROM " + READER);
            matrix(READER, true, "revoke select", false);
            sql(owner, "ALTER TABLE public.jdbc_probe ADD COLUMN extra integer");
            matrix(OWNER, false, "altered", false);
            sql(owner, "DROP VIEW public.jdbc_view");
            sql(owner, "DROP TABLE public.jdbc_probe");
            matrix(OWNER, false, "dropped", false);
            sql(owner, "CREATE TABLE public.jdbc_probe (id integer)");
            matrix(OWNER, false, "recreated", false);
        }
        try (Connection admin = connect(DB, "root", false, true);
             Connection reader = connect(DB, READER, true, false);
             Connection visible = connect(DB, READER, false, false)) {
            evidence("PHASE system table ACL");
            sql(admin, "REVOKE SELECT ON TABLE pg_catalog.pg_am FROM PUBLIC");
            expectState("system table SELECT revoked", "42501", () -> {
                try (Statement st = reader.createStatement();
                     var ignored = st.executeQuery("SELECT oid FROM pg_catalog.pg_am")) {}
            });
            recover(reader);
            capture("system table revoked hidden", () -> reader.getMetaData().getTables(DB, "pg_catalog", "pg_am", new String[]{"SYSTEM TABLE"}));
            capture("system table revoked visible", () -> visible.getMetaData().getTables(DB, "pg_catalog", "pg_am", new String[]{"SYSTEM TABLE"}));
            sql(admin, "GRANT SELECT ON TABLE pg_catalog.pg_am TO PUBLIC");
            capture("system table regranted", () -> reader.getMetaData().getTables(DB, "pg_catalog", "pg_am", new String[]{"SYSTEM TABLE"}));
        }
        evidence("COMPLETE");
    }
}
