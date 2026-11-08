import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.Statement;
import java.sql.Types;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;
import java.util.Properties;
import org.postgresql.core.BaseConnection;
import org.postgresql.core.TransactionState;

class JdbcIndexes {
    private static final String DB = "cat14_56_catalog";
    private static final String OWNER = "cat14_56_owner";
    private static final String READER = "cat14_56_reader";
    private static final String PROBE = "jdbc_probe";
    private static final String CREATE_PROBE = "CREATE TABLE public.jdbc_probe (id integer PRIMARY KEY,"
        + " b integer, a integer, label varchar(7) DEFAULT 'x', CONSTRAINT jdbc_probe_fk"
        + " FOREIGN KEY (b,a) REFERENCES public.jdbc_parent (b,a) ON UPDATE CASCADE ON DELETE SET NULL)";
    private static final String[] LABELS = {
        "TABLE_CAT", "TABLE_SCHEM", "TABLE_NAME", "NON_UNIQUE", "INDEX_QUALIFIER", "INDEX_NAME",
        "TYPE", "ORDINAL_POSITION", "COLUMN_NAME", "ASC_OR_DESC", "CARDINALITY", "PAGES",
        "FILTER_CONDITION", "REMARKS"
    };
    private static final String[] SERVER_TYPES = {
        "name", "name", "name", "bool", "text", "name", "int4", "int4", "text", "text",
        "float4", "int4", "text", "text"
    };
    private static final String[] LOCAL_TYPES = {
        "varchar", "varchar", "int4", "bool", "varchar", "varchar", "int2", "int2",
        "varchar", "varchar", "int8", "int8", "varchar", "varchar"
    };
    private static final int[] SERVER_JDBC = {
        Types.VARCHAR, Types.VARCHAR, Types.VARCHAR, Types.BIT, Types.VARCHAR, Types.VARCHAR,
        Types.INTEGER, Types.INTEGER, Types.VARCHAR, Types.VARCHAR, Types.REAL, Types.INTEGER,
        Types.VARCHAR, Types.VARCHAR
    };
    private static final int[] LOCAL_JDBC = {
        Types.VARCHAR, Types.VARCHAR, Types.INTEGER, Types.BIT, Types.VARCHAR, Types.VARCHAR,
        Types.SMALLINT, Types.SMALLINT, Types.VARCHAR, Types.VARCHAR, Types.BIGINT, Types.BIGINT,
        Types.VARCHAR, Types.VARCHAR
    };
    private static final Key PRIMARY = new Key("jdbc_probe_pkey", 1, "id", false);
    private static final Key UNIQUE_B = new Key("jdbc_probe_unique", 1, "b", false);
    private static final Key UNIQUE_A = new Key("jdbc_probe_unique", 2, "a", false);
    private static final Key LABEL = new Key("jdbc_probe_label_idx", 1, "label", true);
    private static final List<Key> ALL = List.of(PRIMARY, UNIQUE_B, UNIQUE_A, LABEL);
    private static final List<Key> UNIQUE = List.of(PRIMARY, UNIQUE_B, UNIQUE_A);

    private final String host;
    private final String port;
    private final boolean reference;

    private record Key(String name, int position, String column, boolean nonUnique,
                       String direction, String predicate) {
        Key(String name, int position, String column, boolean nonUnique) {
            this(name, position, column, nonUnique, "A", null);
        }
    }

    private JdbcIndexes(String host, String port, boolean reference) {
        this.host = host;
        this.port = port;
        this.reference = reference;
    }

    private Connection connect(String db, String role, boolean hide) throws SQLException {
        Properties props = new Properties();
        props.setProperty("user", role);
        props.setProperty("sslmode", "disable");
        props.setProperty("socketTimeout", "15");
        props.setProperty("prepareThreshold", "1");
        props.setProperty("hideUnprivilegedObjects", Boolean.toString(hide));
        return DriverManager.getConnection("jdbc:postgresql://" + host + ":" + port + "/" + db, props);
    }

    private static void equal(Object expected, Object actual, String label) {
        if (!Objects.equals(expected, actual)) {
            throw new AssertionError(label + " expected " + expected + " got " + actual);
        }
    }

    private static void sql(Connection connection, String query) throws SQLException {
        try (Statement statement = connection.createStatement()) {
            statement.execute(query);
        }
    }

    private static void ready(Connection connection, TransactionState expected) throws SQLException {
        equal(expected, connection.unwrap(BaseConnection.class).getQueryExecutor().getTransactionState(), "ReadyForQuery");
    }

    @FunctionalInterface
    private interface SqlAction {
        void run() throws SQLException;
    }

    private static void reject(String state, SqlAction action) throws SQLException {
        try {
            action.run();
        } catch (SQLException error) {
            equal(state, error.getSQLState(), error.getMessage());
            System.out.println("REJECT " + state + " " + error.getMessage());
            return;
        }
        throw new AssertionError("expected SQLSTATE " + state);
    }

    private static void readTable(Connection connection) throws SQLException {
        try (Statement statement = connection.createStatement();
             ResultSet rows = statement.executeQuery("SELECT id FROM public.jdbc_probe ORDER BY id")) {
            equal(true, rows.next(), "granted table SELECT");
            equal(1, rows.getInt(1), "first id");
        }
    }

    private void index(Connection connection, String label, String catalog, String schema, String table,
                       boolean unique, boolean approximate, boolean analyzed, List<Key> expected)
        throws SQLException {
        System.out.printf("CALL %s unique=%s approximate=%s%n", label, unique, approximate);
        try (ResultSet rows = connection.getMetaData().getIndexInfo(catalog, schema, table, unique, approximate)) {
            ResultSetMetaData metadata = rows.getMetaData();
            boolean local = catalog != null && !DB.equals(catalog);
            String[] types = local ? LOCAL_TYPES : SERVER_TYPES;
            int[] jdbc = local ? LOCAL_JDBC : SERVER_JDBC;
            equal(LABELS.length, metadata.getColumnCount(), label);
            for (int i = 0; i < LABELS.length; i++) {
                equal(LABELS[i], metadata.getColumnLabel(i + 1), label);
                equal(types[i], metadata.getColumnTypeName(i + 1), LABELS[i]);
                equal(jdbc[i], metadata.getColumnType(i + 1), LABELS[i]);
                System.out.printf("COLUMN %d %s %s %d%n", i + 1, LABELS[i], types[i], jdbc[i]);
            }
            for (Key key : expected) {
                equal(true, rows.next(), label + " " + key);
                Object[] values = {DB, "public", table, key.nonUnique(), null, key.name(), 3,
                    key.position(), key.column(), key.direction(), null, null, key.predicate(), null};
                for (int i = 0; i < values.length; i++) {
                    Object value = rows.getObject(i + 1);
                    boolean objectNull = rows.wasNull();
                    String string = rows.getString(i + 1);
                    boolean stringNull = rows.wasNull();
                    equal(value == null, objectNull, LABELS[i]);
                    equal(string == null, stringNull, LABELS[i]);
                    String field = label + " " + key.name() + " " + LABELS[i];
                    if (i == 10 && analyzed && (reference || !key.equals(PRIMARY))) {
                        equal(2.0f, value, field);
                        equal(2.0f, Float.valueOf(string), field);
                    } else if (reference && (i == 10 || i == 11)) {
                        // PostgreSQL publishes its own estimates, including physical pages.
                        equal(i == 10 ? Float.class : Integer.class, value.getClass(), field);
                    } else {
                        equal(values[i], value, field);
                        String expectedString = values[i] instanceof Boolean flag
                            ? (flag ? "t" : "f") : Objects.toString(values[i], null);
                        equal(expectedString, string, field);
                    }
                    System.out.printf("VALUE %d %s %s %s %s%n", i + 1, value, objectNull, string, stringNull);
                }
            }
            equal(false, rows.next(), label + " unexpected trailing row");
        }
    }

    private void matrix(Connection connection, String stage, boolean analyzed) throws SQLException {
        for (boolean unique : new boolean[]{false, true}) {
            for (boolean approximate : new boolean[]{false, true}) {
                index(connection, stage, DB, "public", PROBE, unique, approximate, analyzed, unique ? UNIQUE : ALL);
            }
        }
        ready(connection, TransactionState.IDLE);
    }

    private void setup(String boot) throws SQLException {
        try (Connection admin = connect(boot, "root", false)) {
            sql(admin, "CREATE ROLE " + OWNER + " LOGIN");
            sql(admin, "CREATE ROLE " + READER + " LOGIN");
            sql(admin, "CREATE DATABASE " + DB);
            sql(admin, "ALTER DATABASE " + DB + " OWNER TO " + OWNER);
            sql(admin, "REVOKE CONNECT ON DATABASE " + DB + " FROM PUBLIC");
        }
        try (Connection admin = connect(DB, "root", false)) {
            sql(admin, "ALTER SCHEMA public OWNER TO root");
            sql(admin, "REVOKE USAGE ON SCHEMA public FROM PUBLIC");
            sql(admin, "GRANT USAGE, CREATE ON SCHEMA public TO " + OWNER);
        }
    }

    private void beforeAnalyze() throws SQLException {
        reject("42501", () -> {
            try (Connection reader = connect(DB, READER, false)) {
                throw new AssertionError("reader connected before CONNECT was granted");
            }
        });
        try (Connection admin = connect(DB, "root", false);
             Connection owner = connect(DB, OWNER, false)) {
            sql(owner, "SET search_path TO public,pg_catalog");
            equal("42.7.8", owner.getMetaData().getDriverVersion(), "pgJDBC version");
            System.out.printf("pgJDBC=%s Java=%s Server=%s%n", owner.getMetaData().getDriverVersion(),
                System.getProperty("java.runtime.version"), owner.getMetaData().getDatabaseProductVersion());
            try (Statement statement = owner.createStatement();
                 ResultSet version = statement.executeQuery("SELECT version()")) {
                equal(true, version.next(), "server build");
                System.out.println(version.getString(1));
            }
            index(owner, "empty database", DB, "public", PROBE, false, false, false, List.of());
            sql(owner, "CREATE TABLE public.jdbc_parent (b integer, a integer, CONSTRAINT jdbc_parent_pk PRIMARY KEY (b,a))");
            sql(owner, CREATE_PROBE);
            sql(owner, "CREATE INDEX jdbc_probe_label_idx ON public.jdbc_probe (label)");
            sql(owner, "CREATE UNIQUE INDEX jdbc_probe_unique ON public.jdbc_probe (b,a)");
            sql(owner, "INSERT INTO public.jdbc_probe (id,label) VALUES (1,'x'),(2,NULL)");
            matrix(owner, "before ANALYZE", false);
            for (String catalog : Arrays.asList(null, "", "other_catalog")) {
                index(owner, "catalog " + catalog, catalog, "public", PROBE,
                    false, false, false, catalog == null ? ALL : List.of());
            }
            index(owner, "schema NULL", DB, null, PROBE, false, false, false, ALL);
            for (String schema : List.of("", "pub%")) {
                index(owner, "exact schema " + schema, DB, schema, PROBE, false, false, false, List.of());
            }
            for (String table : Arrays.asList(null, "", "jdbc%", "jdbc_____","JDBC_PROBE")) {
                index(owner, "exact table " + table, DB, "public", table, false, false, false, List.of());
            }
            sql(owner, "CREATE TABLE public.\"Mix%_.Probe\" (\"MiX Col\" integer)");
            index(owner, "no indexes", DB, "public", "Mix%_.Probe", false, false, false, List.of());
            sql(owner, "CREATE INDEX \"Ix%_Quote\" ON public.\"Mix%_.Probe\" (\"MiX Col\")");
            Key quoted = new Key("Ix%_Quote", 1, "MiX Col", true);
            String descending = "CREATE INDEX \"Ix_desc\" ON public.\"Mix%_.Probe\" (\"MiX Col\" DESC)";
            String partial = "CREATE INDEX \"Ix_part\" ON public.\"Mix%_.Probe\" (\"MiX Col\") WHERE \"MiX Col\" > 0";
            if (reference) {
                sql(owner, descending);
                sql(owner, partial);
                index(owner, "reference descending and partial", DB, "public", "Mix%_.Probe",
                    false, false, false, List.of(quoted,
                        new Key("Ix_desc", 1, "MiX Col", true, "D", null),
                        new Key("Ix_part", 1, "MiX Col", true, "A", "(\"MiX Col\" > 0)")));
            } else {
                reject("0A000", () -> sql(owner, descending));
                reject("0A000", () -> sql(owner, partial));
                ready(owner, TransactionState.IDLE);
                index(owner, "quoted dotted name after rejected DDL", DB, "public", "Mix%_.Probe",
                    false, false, false, List.of(quoted));
            }
            sql(owner, "DROP TABLE public.\"Mix%_.Probe\"");
            sql(admin, "GRANT CONNECT ON DATABASE " + DB + " TO " + READER);
        }
    }

    private void afterAnalyze() throws SQLException {
        try (Connection admin = connect(DB, "root", false);
             Connection owner = connect(DB, OWNER, false);
             Connection reader = connect(DB, READER, false);
             Connection hidden = connect(DB, READER, true)) {
            for (Connection connection : List.of(owner, reader, hidden)) {
                sql(connection, "SET search_path TO public,pg_catalog");
            }
            matrix(owner, "after ANALYZE", true);
            for (Connection other : List.of(reader, hidden)) {
                reject("42501", () -> readTable(other));
                index(other, "without schema USAGE", DB, "public", PROBE, false, true, true, ALL);
            }
            sql(admin, "GRANT USAGE ON SCHEMA public TO " + READER);
            reject("42501", () -> readTable(hidden));
            sql(owner, "GRANT SELECT ON public.jdbc_probe TO " + READER);
            for (Connection other : List.of(reader, hidden)) {
                readTable(other);
                index(other, "granted SELECT", DB, "public", PROBE, false, true, true, ALL);
            }
            sql(owner, "REVOKE SELECT ON public.jdbc_probe FROM " + READER);
            sql(hidden, "BEGIN");
            reject("42501", () -> readTable(hidden));
            ready(hidden, TransactionState.FAILED);
            reject("25P02", () -> sql(hidden, "SELECT 1"));
            sql(hidden, "ROLLBACK");
            ready(hidden, TransactionState.IDLE);
            sql(hidden, "SELECT 1");
            index(hidden, "revoked SELECT and recovered", DB, "public", PROBE, false, true, true, ALL);

            sql(owner, "ALTER TABLE public.jdbc_probe ADD COLUMN extra integer");
            sql(owner, "ALTER TABLE public.jdbc_probe RENAME COLUMN label TO renamed_label");
            index(reader, "after ALTER", DB, "public", PROBE, false, true, true,
                List.of(PRIMARY, UNIQUE_B, UNIQUE_A, new Key(LABEL.name(), 1, "renamed_label", true)));
            sql(owner, "DROP TABLE public.jdbc_probe");
            index(reader, "after DROP", DB, "public", PROBE, false, true, false, List.of());
            sql(owner, CREATE_PROBE);
            index(reader, "after recreate", DB, "public", PROBE, false, true, false, List.of(PRIMARY));
            sql(owner, "DROP TABLE public.jdbc_probe");
            sql(owner, "DROP TABLE public.jdbc_parent");
        }
    }

    public static void main(String[] args) throws SQLException {
        JdbcIndexes probe = new JdbcIndexes(args[0], args[1], args.length > 4);
        switch (args[3]) {
            case "setup" -> probe.setup(args[2]);
            case "before" -> probe.beforeAnalyze();
            case "after" -> probe.afterAnalyze();
            default -> throw new AssertionError("unknown phase " + args[3]);
        }
    }
}
