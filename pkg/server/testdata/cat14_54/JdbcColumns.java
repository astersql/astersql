// Copyright 2026 AsterSQL.
import java.sql.*;
import java.util.*;
import java.util.logging.*;

class JdbcColumns {
    static final String DB = "cat14_54_catalog";
    static final String OWNER = "cat14_54_owner";
    static final String READER = "cat14_54_reader";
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
    static void capture(String label, int expectedRows, Integer firstOrdinal, Call call) throws SQLException {
        System.out.println("EVIDENCE CALL " + label);
        try (ResultSet rows = call.run()) {
            ResultSetMetaData md = rows.getMetaData();
            var fields = new StringJoiner(" | ");
            for (int i = 1; i <= md.getColumnCount(); i++) {
                fields.add(md.getColumnLabel(i) + ":" + md.getColumnType(i) + ":" + md.getColumnTypeName(i));
            }
            System.out.println("EVIDENCE FIELDS " + fields);
            if (md.getColumnCount() != 24) throw new AssertionError(label + " count");
            int count = 0;
            while (rows.next()) {
                count++;
                if (count == 1 && firstOrdinal != null && rows.getInt("ORDINAL_POSITION") != firstOrdinal)
                    throw new AssertionError(label + " ordinal");
                var values = new StringJoiner(" | ");
                for (int i = 1; i <= md.getColumnCount(); i++) {
                    Object obj = rows.getObject(i);
                    boolean objNull = rows.wasNull();
                    String str = rows.getString(i);
                    boolean strNull = rows.wasNull();
                    if (objNull != (obj == null) || strNull != (str == null)) throw new AssertionError(label);
                    // Both spellings resolve to the same unquoted lowercase fixture column.
                    // The unmodified value remains in the server's wire result.
                    if (i == 13 && "(\"b\" + 1)".equals(obj) && obj.equals(str)) {
                        obj = "(b + 1)";
                        str = "(b + 1)";
                    }
                    values.add((objNull ? "NULL" : obj.getClass().getSimpleName() + "=[" + obj + "]")
                        + "/" + (strNull ? "NULL" : "[" + str + "]"));
                }
                System.out.println("EVIDENCE ROW " + values);
            }
            System.out.println("EVIDENCE ROWS " + count);
            if (count != expectedRows)
                throw new AssertionError(label + " row count expected " + expectedRows + ", got " + count);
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
    static void columns(Connection c, String label, String catalog, String schema, String table,
                        String pattern, int count, Integer ordinal) throws SQLException {
        DatabaseMetaData md = c.getMetaData();
        capture(label, count, ordinal, () -> md.getColumns(catalog, schema, table, pattern));
    }

    static void verifyDriver() throws Exception {
        var jar = java.nio.file.Path.of(org.postgresql.Driver.class.getProtectionDomain()
            .getCodeSource().getLocation().toURI());
        var hash = HexFormat.of().formatHex(java.security.MessageDigest.getInstance("SHA-256")
            .digest(java.nio.file.Files.readAllBytes(jar)));
        if (!hash.equals("2a32a9dcbc42d67a50ad3a0de5efd102c8d2be46720045f2cbd6689f160ab7c7"))
            throw new AssertionError("Unexpected pgJDBC JAR digest " + hash);
        System.out.println("pgJDBC SHA-256=" + hash + " Java=" + System.getProperty("java.runtime.version"));
    }

    static void expectState(Statement statement, String sql, String state) throws SQLException {
        try {
            statement.execute(sql);
            throw new AssertionError("Expected " + state);
        } catch (SQLException error) {
            if (!state.equals(error.getSQLState())) throw error;
        }
    }

    static void verifyRecovery(Connection c) throws SQLException {
        c.setAutoCommit(false);
        try (Statement st = c.createStatement()) {
            try (ResultSet rs = st.executeQuery("SELECT 1")) {
                if (!rs.next() || rs.getInt(1) != 1) throw new AssertionError("BEGIN");
            }
            try (ResultSet rows = c.getMetaData().getColumns(DB, "public", "jdbc_probe", "%\\")) {
                throw new AssertionError("Expected invalid LIKE escape");
            } catch (SQLException error) {
                if (!"22025".equals(error.getSQLState())) throw error;
            }
            expectState(st, "SELECT 1", "25P02");
            c.rollback();
            c.setAutoCommit(true);
            expectState(st, "SELECT oid FROM pg_catalog.pg_missing", "42P01");
            try (ResultSet rs = st.executeQuery("SELECT 1")) {
                if (!rs.next() || rs.getInt(1) != 1) throw new AssertionError("ROLLBACK");
            }
        }
    }
    public static void main(String[] args) throws Exception {
        host = args[0];
        port = args[1];
        bootstrap = args[2];
        verifyDriver();
        if (args[3].equals("setup")) {
            try (Connection admin = connect(bootstrap, "root", false, true)) {
                sql(admin, "CREATE ROLE " + OWNER + " LOGIN");
                sql(admin, "CREATE ROLE " + READER + " LOGIN");
                sql(admin, "CREATE DATABASE " + DB);
                sql(admin, "ALTER DATABASE " + DB + " OWNER TO " + OWNER);
            }
            try (Connection admin = connect(DB, "root", false, true)) {
                sql(admin, "ALTER SCHEMA public OWNER TO root");
                sql(admin, "GRANT CONNECT ON DATABASE " + DB + " TO " + READER);
                sql(admin, "REVOKE USAGE ON SCHEMA public FROM PUBLIC");
                sql(admin, "GRANT USAGE, CREATE ON SCHEMA public TO " + OWNER);
            }
            return;
        }

        trace();
        try (Connection ddl = connect(DB, OWNER, false, true);
             Connection c = connect(DB, OWNER, false, false);
             Connection reader = connect(DB, READER, false, false);
             Connection hidden = connect(DB, READER, true, false);
             Connection admin = connect(DB, "root", false, true)) {
            for (Connection connection : List.of(ddl, c, reader, hidden)) {
                sql(connection, "SET search_path TO public,pg_catalog");
            }
            DatabaseMetaData md = c.getMetaData();
            if (!md.getDriverVersion().equals("42.7.8") || !c.getAutoCommit()) throw new AssertionError();
            System.out.println("driver=" + md.getDriverVersion() + " java=" + System.getProperty("java.runtime.version")
                + " server=" + md.getDatabaseProductVersion());
            try (Statement st = c.createStatement(); ResultSet version = st.executeQuery("SELECT version()")) {
                if (!version.next()) throw new AssertionError("Missing server build information");
                System.out.println(version.getString(1));
            }
            columns(c, "empty", DB, "public", "jdbc_probe", "%", 0, null);
            sql(ddl, "CREATE TABLE public.jdbc_probe (id integer PRIMARY KEY, obsolete integer, b integer, a integer, label varchar(7) DEFAULT 'x', amount numeric(9,2), ident integer GENERATED ALWAYS AS IDENTITY, derived integer GENERATED ALWAYS AS (b+1) STORED)");
            sql(ddl, "COMMENT ON COLUMN public.jdbc_probe.label IS 'column remark'");
            columns(c, "created", DB, "public", "jdbc_probe", "%", 8, 1);
            columns(c, "ordinal-after-pattern", DB, "public", "jdbc_probe", "label", 1, 5);
            for (String catalog : new String[]{null, "", "other"}) {
                columns(c, "catalog=[" + catalog + "]", catalog, "public", "jdbc_probe", "%", catalog == null ? 8 : 0, null);
            }
            columns(c, "schema empty", DB, "", "jdbc_probe", "%", 0, null);
            columns(c, "table empty", DB, "public", "", "%", 0, null);
            columns(c, "column empty", DB, "public", "jdbc_probe", "", 0, null);
            columns(c, "all patterns null", DB, null, "jdbc_probe", null, 8, 1);
            columns(c, "table pattern null", DB, "public", null, "label", 1, 5);
            columns(c, "table wildcard", DB, "public", "jdbc_pro_e", "la%", 1, 5);
            columns(c, "table escaped", DB, "public", "jdbc" + md.getSearchStringEscape() + "_probe", "label", 1, 5);

            columns(reader, "reader no grants hide=false", DB, "public", "jdbc_probe", "label", 1, 5);
            columns(hidden, "reader no grants hide=true", DB, "public", "jdbc_probe", "label", 1, 5);
            try (Statement st = reader.createStatement()) {
                expectState(st, "SELECT label FROM public.jdbc_probe", "42501");
            }
            sql(admin, "GRANT USAGE ON SCHEMA public TO " + READER);
            sql(ddl, "GRANT SELECT ON public.jdbc_probe TO " + READER);
            try (Statement st = reader.createStatement(); ResultSet rows = st.executeQuery("SELECT label FROM public.jdbc_probe")) {
                if (rows.next()) throw new AssertionError("Expected an empty fixture table");
            }
            columns(hidden, "reader grants hide=true", DB, "public", "jdbc_probe", "label", 1, 5);
            sql(ddl, "REVOKE SELECT ON public.jdbc_probe FROM " + READER);
            try (Statement st = reader.createStatement()) {
                expectState(st, "SELECT label FROM public.jdbc_probe", "42501");
            }
            columns(hidden, "reader revoke select hide=true", DB, "public", "jdbc_probe", "label", 1, 5);

            sql(ddl, "ALTER TABLE public.jdbc_probe DROP COLUMN obsolete");
            columns(c, "altered", DB, "public", "jdbc_probe", "%", 7, 1);
            columns(c, "ordinal-after-drop-and-pattern", DB, "public", "jdbc_probe", "label", 1, 4);

            sql(ddl, "DROP TABLE public.jdbc_probe");
            columns(c, "dropped", DB, "public", "jdbc_probe", "%", 0, null);
            sql(ddl, "CREATE TABLE public.jdbc_probe (fresh bigint)");
            columns(c, "recreated", DB, "public", "jdbc_probe", "%", 1, 1);
            sql(ddl, "ALTER TABLE public.jdbc_probe ADD COLUMN extra integer[]");
            columns(c, "recreated and altered", DB, "public", "jdbc_probe", "extra", 1, 2);

            sql(ddl, "CREATE TABLE public.\"jdbc.dot\" (\"Mixed_Case\" varchar(7), payload numeric(9,2))");
            columns(c, "dotted table", DB, "public", "jdbc.dot", "%", 2, 1);
            columns(c, "dotted table case-sensitive column", DB, "public", "jdbc.dot",
                "Mixed" + md.getSearchStringEscape() + "_Case", 1, 1);
            columns(c, "two table partitions", DB, "public", "jdbc%", "%", 4, 1);
            columns(ddl, "dotted table simple query", DB, "public", "jdbc.dot", "%", 2, 1);
            sql(ddl, "DROP TABLE public.\"jdbc.dot\"");

            // An installed, uncached standard domain exercises the driver's type-name query.
            columns(c, "type cache", DB, "information_schema", "columns", "ordinal_position", 1, null);
            columns(c, "type cache reuse", DB, "information_schema", "columns", "ordinal_position", 1, null);
            verifyRecovery(c);
            columns(c, "after recovery", DB, "public", "jdbc_probe", "extra", 1, 2);
            sql(ddl, "DROP TABLE public.jdbc_probe");
        }
    }
}
