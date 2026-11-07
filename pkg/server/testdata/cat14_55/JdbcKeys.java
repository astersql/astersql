// Copyright 2026 AsterSQL.
import java.sql.*;
import java.util.*;
import org.postgresql.core.BaseConnection;

class JdbcKeys {
    static final String DB = "cat14_55_catalog", OWNER = "cat14_55_owner", READER = "cat14_55_reader";
    static final String PARENT = "CREATE TABLE public.jdbc_parent (b integer NOT NULL, a integer NOT NULL, CONSTRAINT jdbc_parent_pk PRIMARY KEY (b,a))";
    static final String CHILD = "CREATE TABLE public.jdbc_probe (id integer PRIMARY KEY, b integer, a integer, label varchar(7) DEFAULT 'x', CONSTRAINT jdbc_probe_fk FOREIGN KEY (b,a) REFERENCES public.jdbc_parent (b,a) ON UPDATE CASCADE ON DELETE SET NULL)";
    static String host, port;
    static int failures;
    static final java.lang.reflect.Field RESULT_FIELDS = resultFields();

    static java.lang.reflect.Field resultFields() {
        try {
            var fields = org.postgresql.jdbc.PgResultSet.class.getDeclaredField("fields");
            fields.setAccessible(true);
            return fields;
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    static void evidence(String value) { System.out.println("EVIDENCE " + value); }

    static void verifyDriver() throws Exception {
        var jar = java.nio.file.Path.of(org.postgresql.Driver.class.getProtectionDomain()
            .getCodeSource().getLocation().toURI());
        var hash = HexFormat.of().formatHex(java.security.MessageDigest.getInstance("SHA-256")
            .digest(java.nio.file.Files.readAllBytes(jar)));
        if (!hash.equals("2a32a9dcbc42d67a50ad3a0de5efd102c8d2be46720045f2cbd6689f160ab7c7"))
            throw new AssertionError("Unexpected pgJDBC JAR digest " + hash);
        System.out.println("pgJDBC SHA-256=" + hash + " Java=" + System.getProperty("java.runtime.version"));
    }
    interface Query { ResultSet run() throws SQLException; }

    static Connection connect(String db, String user, boolean hide, boolean simple) throws SQLException {
        Properties p = new Properties();
        p.setProperty("user", user);
        p.setProperty("password", "");
        p.setProperty("sslmode", "disable");
        p.setProperty("prepareThreshold", "1");
        p.setProperty("hideUnprivilegedObjects", Boolean.toString(hide));
        if (simple) p.setProperty("preferQueryMode", "simple");
        return DriverManager.getConnection("jdbc:postgresql://" + host + ":" + port + "/" + db, p);
    }

    static void sql(Connection c, String s) throws SQLException {
        System.out.println("SQL " + s);
        try (Statement st = c.createStatement()) { st.execute(s); }
    }

    static String state(Connection c) throws SQLException {
        return c.unwrap(BaseConnection.class).getQueryExecutor().getTransactionState().toString();
    }

    static void capture(Connection c, String label, int width, String[][] expected, Query query) throws SQLException {
        evidence("CALL " + label);
        try (ResultSet rows = query.run()) {
            ResultSetMetaData m = rows.getMetaData();
            var pg = m.unwrap(org.postgresql.PGResultSetMetaData.class);
            org.postgresql.core.Field[] fields;
            try {
                fields = (org.postgresql.core.Field[]) RESULT_FIELDS.get(rows.unwrap(org.postgresql.jdbc.PgResultSet.class));
            } catch (IllegalAccessException e) {
                throw new AssertionError(e);
            }
            if (fields.length != m.getColumnCount()) throw new AssertionError(label + " field count");
            for (int i = 1; i <= fields.length; i++) {
                var f = fields[i-1];
                evidence(String.format("COLUMN %d %s jdbc=%d/%s pg=%d/%d/%d source=%d/%d format=%d base=%s.%s.%s",
                    i, m.getColumnLabel(i), m.getColumnType(i), m.getColumnTypeName(i), f.getOID(),
                    f.getLength(), f.getMod(), f.getTableOid(), f.getPositionInTable(), f.getFormat(),
                    pg.getBaseSchemaName(i), pg.getBaseTableName(i), pg.getBaseColumnName(i)));
            }
            if (width != 0 && m.getColumnCount() != width) throw new AssertionError(label + " column count");
            int n = 0;
            while (rows.next()) {
                String[] row = new String[m.getColumnCount()];
                for (int i = 1; i <= row.length; i++) {
                    Object obj = rows.getObject(i);
                    boolean on = rows.wasNull();
                    String str = rows.getString(i);
                    boolean sn = rows.wasNull();
                    if (on != (obj == null) || sn != (str == null)) throw new AssertionError(label + " NULL");
                    row[i-1] = str;
                    evidence(String.format("VALUE %d %s %s %s %s", i,
                        obj == null ? "NULL" : obj.getClass().getName() + "=[" + obj + "]", on,
                        str == null ? "NULL" : "[" + str + "]", sn));
                }
                if (expected != null && (n >= expected.length || !Arrays.equals(expected[n], row))) {
                    failures++;
                    System.out.println("ASSERT row mismatch " + label + " " + Arrays.toString(row));
                }
                n++;
            }
            evidence("ROWS " + n + " STATE " + state(c));
            if (expected != null && expected.length != n) {
                failures++;
                System.out.println("ASSERT row count mismatch " + label + " expected " + expected.length);
            }
        } catch (SQLException e) {
            failures++;
            System.out.println("SQLSTATE " + e.getSQLState() + " STATE " + state(c));
            e.printStackTrace(System.out);
            if (state(c).equals("FAILED")) {
                try {
                    sql(c, "SELECT 1");
                    throw new AssertionError("expected failed transaction");
                } catch (SQLException aborted) {
                    if (!"25P02".equals(aborted.getSQLState())) throw aborted;
                    System.out.println("ABORTED SQLSTATE " + aborted.getSQLState() + " STATE " + state(c));
                }
                sql(c, "ROLLBACK");
            }
            try (Statement st = c.createStatement(); ResultSet rs = st.executeQuery("SELECT 1")) {
                if (!rs.next() || rs.getInt(1) != 1 || !state(c).equals("IDLE")) throw new AssertionError("recovery");
                System.out.println("RECOVERY 1 IDLE");
            }
        }
    }

    static void pk(Connection c, String tag, String db, String schema, String name, String[][] expected) throws SQLException {
        capture(c, "PK " + tag, 6, expected, () -> c.getMetaData().getPrimaryKeys(db, schema, name));
    }
    static void fk(Connection c, String tag, String db, String schema, String name, String[][] expected) throws SQLException {
        capture(c, "FK " + tag, 14, expected, () -> c.getMetaData().getImportedKeys(db, schema, name));
    }
    static void verifyRecovery(Connection c) throws SQLException {
        sql(c, "BEGIN");
        if (!state(c).equals("OPEN")) throw new AssertionError(state(c));
        try {
            sql(c, "SELECT oid FROM pg_catalog.pg_missing");
            throw new AssertionError("missing catalog accepted");
        } catch (SQLException e) {
            if (!"42P01".equals(e.getSQLState()) || !state(c).equals("FAILED")) throw e;
            evidence("SQLSTATE 42P01 STATE FAILED");
        }
        try {
            sql(c, "SELECT 1");
            throw new AssertionError("failed transaction accepted query");
        } catch (SQLException e) {
            if (!"25P02".equals(e.getSQLState())) throw e;
            evidence("SQLSTATE 25P02 STATE FAILED");
        }
        sql(c, "ROLLBACK");
        try (Statement st = c.createStatement(); ResultSet rs = st.executeQuery("SELECT 1")) {
            if (!rs.next() || rs.getInt(1) != 1 || !state(c).equals("IDLE")) throw new AssertionError("recovery");
            evidence("RECOVERY 1 IDLE");
        }
    }

    public static void main(String[] args) throws Exception {
        host = args[0];
        port = args[1];
        verifyDriver();
        if (args[3].equals("setup")) {
            try (Connection admin = connect(args[2], "root", false, true)) {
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
        String[][] empty = {};
        String[][] primary = {
            {DB,"public","jdbc_parent","b","1","jdbc_parent_pk"},
            {DB,"public","jdbc_parent","a","2","jdbc_parent_pk"}
        };
        String[][] foreign = {
            {DB,"public","jdbc_parent","b",DB,"public","jdbc_probe","b","1","0","2","jdbc_probe_fk","jdbc_parent_pk","7"},
            {DB,"public","jdbc_parent","a",DB,"public","jdbc_probe","a","2","0","2","jdbc_probe_fk","jdbc_parent_pk","7"}
        };
        try (Connection ddl = connect(DB, OWNER, false, true);
             Connection c = connect(DB, OWNER, false, false);
             Connection reader = connect(DB, READER, false, false);
             Connection hidden = connect(DB, READER, true, false);
             Connection admin = connect(DB, "root", false, true)) {
            for (Connection x : List.of(ddl,c,reader,hidden)) sql(x, "SET search_path TO public,pg_catalog");
            DatabaseMetaData m = c.getMetaData();
            if (!c.getAutoCommit() || !m.getDriverVersion().equals("42.7.8")) throw new AssertionError();
            System.out.printf("driver=%s java=%s server=%s%n", m.getDriverVersion(), System.getProperty("java.runtime.version"), m.getDatabaseProductVersion());
            try (Statement st = c.createStatement(); ResultSet rs = st.executeQuery("SELECT version()")) {
                if (!rs.next()) throw new AssertionError("server build information");
                System.out.println("SERVER " + rs.getString(1));
            }
            pk(c,"empty database",DB,"public","jdbc_parent",empty);
            fk(c,"empty database",DB,"public","jdbc_probe",empty);
            sql(ddl,PARENT);
            sql(ddl,CHILD);
            sql(ddl,"CREATE INDEX jdbc_probe_label_idx ON public.jdbc_probe (label)");
            sql(ddl,"CREATE TABLE public.jdbc_no_keys (v integer)");
            pk(c,"created",DB,"public","jdbc_parent",primary);
            fk(c,"created",DB,"public","jdbc_probe",foreign);
            pk(c,"no keys",DB,"public","jdbc_no_keys",empty);
            fk(c,"no keys",DB,"public","jdbc_no_keys",empty);
            for (String cat : new String[]{null,"","wrong_catalog"}) {
                pk(c,"catalog=[" + cat + "]",cat,"public","jdbc_parent",cat == null ? primary : empty);
                fk(c,"catalog=[" + cat + "]",cat,"public","jdbc_probe",cat == null ? foreign : empty);
            }
            pk(c,"schema NULL",DB,null,"jdbc_parent",primary);
            fk(c,"schema NULL",DB,null,"jdbc_probe",foreign);
            pk(c,"table NULL",DB,"public",null,null);
            fk(c,"table NULL",DB,"public",null,foreign);
            for (String schema : new String[]{"","pub%"}) {
                pk(c,"schema=[" + schema + "]",DB,schema,"jdbc_parent",empty);
                fk(c,"schema=[" + schema + "]",DB,schema,"jdbc_probe",empty);
            }
            for (String name : new String[]{"","jdbc%","jdbc_____","JDBC_PARENT"}) {
                pk(c,"exact=[" + name + "]",DB,"public",name,empty);
                fk(c,"exact=[" + name + "]",DB,"public",name,empty);
            }
            pk(reader,"no grants hide=false",DB,"public","jdbc_parent",primary);
            fk(reader,"no grants hide=false",DB,"public","jdbc_probe",foreign);
            pk(hidden,"no grants hide=true",DB,"public","jdbc_parent",primary);
            fk(hidden,"no grants hide=true",DB,"public","jdbc_probe",foreign);
            sql(admin,"GRANT USAGE ON SCHEMA public TO " + READER);
            sql(ddl,"GRANT SELECT ON public.jdbc_parent TO " + READER);
            sql(ddl,"GRANT SELECT ON public.jdbc_probe TO " + READER);
            pk(hidden,"granted",DB,"public","jdbc_parent",primary);
            fk(hidden,"granted",DB,"public","jdbc_probe",foreign);
            sql(ddl,"REVOKE SELECT ON public.jdbc_parent FROM " + READER);
            sql(ddl,"REVOKE SELECT ON public.jdbc_probe FROM " + READER);
            pk(hidden,"revoked",DB,"public","jdbc_parent",primary);
            fk(hidden,"revoked",DB,"public","jdbc_probe",foreign);
            sql(ddl,"ALTER TABLE public.jdbc_probe ADD COLUMN extra integer");
            fk(c,"altered",DB,"public","jdbc_probe",foreign);
            sql(ddl,"DROP TABLE public.jdbc_probe");
            fk(c,"dropped",DB,"public","jdbc_probe",empty);
            sql(ddl,CHILD);
            fk(c,"recreated",DB,"public","jdbc_probe",foreign);
            sql(ddl,"CREATE TABLE public.\"jdbc.dot\" (\"Mixed_Case\" integer, other integer, CONSTRAINT jdbc_dot_pk PRIMARY KEY(other,\"Mixed_Case\"))");
            pk(c,"dotted table",DB,"public","jdbc.dot",new String[][] {
                {DB,"public","jdbc.dot","other","1","jdbc_dot_pk"},
                {DB,"public","jdbc.dot","Mixed_Case","2","jdbc_dot_pk"}
            });
            fk(c,"dotted table without FK",DB,"public","jdbc.dot",empty);
            sql(ddl,"CREATE TABLE public.\"jdbc.dot.child\" (left_key integer, right_key integer, CONSTRAINT jdbc_dot_fk FOREIGN KEY(right_key,left_key) REFERENCES public.\"jdbc.dot\"(other,\"Mixed_Case\") ON UPDATE RESTRICT ON DELETE CASCADE)");
            fk(c,"dotted composite FK",DB,"public","jdbc.dot.child",new String[][] {
                {DB,"public","jdbc.dot","other",DB,"public","jdbc.dot.child","right_key","1","1","0","jdbc_dot_fk","jdbc_dot_pk","7"},
                {DB,"public","jdbc.dot","Mixed_Case",DB,"public","jdbc.dot.child","left_key","2","1","0","jdbc_dot_fk","jdbc_dot_pk","7"}
            });
            sql(ddl,"DROP TABLE public.\"jdbc.dot.child\"");
            sql(ddl,"DROP TABLE public.\"jdbc.dot\"");
            verifyRecovery(c);
            sql(ddl,"DROP TABLE public.jdbc_probe");
            sql(ddl,"DROP TABLE public.jdbc_parent");
            sql(ddl,"DROP TABLE public.jdbc_no_keys");
        }
        if (failures != 0) throw new AssertionError("metadata failures=" + failures);
    }
}
