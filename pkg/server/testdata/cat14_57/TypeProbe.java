import java.sql.*;
import java.util.*;
import org.postgresql.core.BaseConnection;

class TypeProbe {
    static final String DB = "cat14_57_catalog", READER = "cat14_57_reader";
    static final String[] LABELS = {
        "TYPE_NAME","DATA_TYPE","PRECISION","LITERAL_PREFIX","LITERAL_SUFFIX","CREATE_PARAMS",
        "NULLABLE","CASE_SENSITIVE","SEARCHABLE","UNSIGNED_ATTRIBUTE","FIXED_PREC_SCALE",
        "AUTO_INCREMENT","LOCAL_TYPE_NAME","MINIMUM_SCALE","MAXIMUM_SCALE","SQL_DATA_TYPE",
        "SQL_DATETIME_SUB","NUM_PREC_RADIX"
    };
    static final String[] TYPES = {
        "varchar","int2","int4","varchar","varchar","varchar","int2","bool","int2","bool",
        "bool","bool","varchar","int2","int2","int4","int4","int4"
    };
    static final int[] JDBC = {12,5,4,12,12,12,5,-7,5,-7,-7,-7,12,5,5,4,4,4};
    static String host, port;
    static int failures;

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

    static void check(boolean good, String detail) {
        if (!good) {
            failures++;
            System.out.println("ASSERT " + detail);
        }
    }

    static void recover(Connection c, SQLException e) throws SQLException {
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

    static void typeInfo(Connection c, String label, boolean int4Visible) throws SQLException {
        System.out.println("CALL " + label);
        try (ResultSet rows = c.getMetaData().getTypeInfo()) {
            ResultSetMetaData m = rows.getMetaData();
            if (m.getColumnCount() != LABELS.length) throw new AssertionError("column count");
            for (int i = 1; i <= LABELS.length; i++) {
                String type = m.getColumnTypeName(i);
                int code = m.getColumnType(i);
                System.out.printf("COLUMN %d %s jdbcType=%d typeName=%s%n", i, m.getColumnLabel(i), code, type);
                check(LABELS[i - 1].equals(m.getColumnLabel(i)) && TYPES[i - 1].equals(type)
                    && JDBC[i - 1] == code, label + " column " + i);
            }
            Map<String, String[]> types = new HashMap<>();
            int last = Integer.MIN_VALUE;
            int n = 0;
            while (rows.next()) {
                String[] row = new String[LABELS.length];
                for (int i = 1; i <= row.length; i++) {
                    Object obj = rows.getObject(i);
                    boolean on = rows.wasNull();
                    String str = rows.getString(i);
                    boolean sn = rows.wasNull();
                    if (on != (obj == null) || sn != (str == null)) throw new AssertionError(label + " NULL");
                    row[i - 1] = str;
                    System.out.printf("VALUE %d %s %s %s %s%n", i,
                        obj == null ? "NULL" : obj.getClass().getName() + "=[" + obj + "]", on,
                        str == null ? "NULL" : "[" + str + "]", sn);
                }
                int code = rows.getInt(2);
                check(code >= last, label + " DATA_TYPE order");
                last = code;
                types.put(row[0], row);
                n++;
            }
            System.out.println("ROWS " + n + " STATE " + state(c));
            String[] varchar = types.get("varchar");
            check(varchar != null && "12".equals(varchar[1]) && "10485760".equals(varchar[2])
                && "'".equals(varchar[3]) && "'".equals(varchar[4]), label + " varchar");
            String[] int4 = types.get("int4"), serial = types.get("serial");
            if (int4Visible) {
                check(int4 != null && "4".equals(int4[1]) && "0".equals(int4[2]) && int4[3] == null
                    && int4[4] == null, label + " int4");
                check(serial != null && "4".equals(serial[1]) && "t".equals(serial[11]), label + " serial");
            } else {
                check(int4 == null && serial == null, label + " type privileges");
            }
            String[] expectedVarchar = {"varchar","12","10485760","'","'",null,"1","t","3","t","f","f",null,"0","0",null,null,"10"};
            String[] expectedInt4 = {"int4","4","0",null,null,null,"1","f","3","f","f","f",null,"0","0",null,null,"10"};
            String[] expectedSerial = expectedInt4.clone();
            expectedSerial[0] = "serial";
            expectedSerial[11] = "t";
            check(Arrays.equals(varchar, expectedVarchar), label + " full varchar row");
            if (int4Visible) {
                check(Arrays.equals(int4, expectedInt4), label + " full int4 row");
                check(Arrays.equals(serial, expectedSerial), label + " full serial row");
            }
            for (String[] r : new String[][]{int4, serial, varchar}) {
                if (r != null) System.out.println("CORE " + Arrays.toString(r));
            }
            check(!types.containsKey("jdbc_type_probe"), label + " ordinary table row type");
        } catch (SQLException e) {
            failures++;
            recover(c, e);
        }
    }

    static void inspect(Connection c, String label, String query) throws SQLException {
        inspect(c, label, query, null);
    }

    static void inspect(Connection c, String label, String query, String expectedError) throws SQLException {
        System.out.println("CALL " + label);
        try (Statement st = c.createStatement(); ResultSet r = st.executeQuery(query)) {
            int n = 0;
            while (r.next()) {
                String[] values = new String[r.getMetaData().getColumnCount()];
                for (int i = 0; i < values.length; i++) values[i] = r.getString(i + 1);
                System.out.println("FACT " + Arrays.toString(values));
                n++;
            }
            System.out.println("ROWS " + n + " STATE " + state(c));
            check(expectedError == null, label + " unexpectedly succeeded");
        } catch (SQLException e) {
            check(expectedError != null && expectedError.equals(e.getSQLState()), label + " SQLSTATE");
            recover(c, e);
        }
    }

    public static void main(String[] args) throws Exception {
        host = args[0];
        port = args[1];
        if (args[3].equals("setup")) {
            try (Connection admin = connect(args[2], "root", false, true)) {
                sql(admin, "CREATE ROLE " + READER + " LOGIN");
                sql(admin, "CREATE DATABASE " + DB);
            }
            try (Connection admin = connect(DB, "root", false, true)) {
                sql(admin, "GRANT CONNECT ON DATABASE " + DB + " TO " + READER);
            }
            return;
        }
        try (Connection admin = connect(DB, "root", false, true);
             Connection c = connect(DB, READER, false, false);
             Connection hidden = connect(DB, READER, true, false);
             Connection simple = connect(DB, READER, false, true)) {
            DatabaseMetaData md = c.getMetaData();
            System.out.println("DRIVER " + md.getDriverVersion() + " JAVA " + System.getProperty("java.runtime.version"));
            if (!md.getDriverVersion().equals("42.7.8")) throw new AssertionError("JDBC version");
            inspect(c, "version", "SELECT version()");
            inspect(c, "type identity", "SELECT t.typname,t.oid,t.typlen,t.typrelid FROM pg_catalog.pg_type t WHERE t.typname IN ('int4','varchar','serial') ORDER BY t.oid");
            typeInfo(c, "empty extended", true);
            typeInfo(c, "empty extended reused", true);
            typeInfo(simple, "empty simple", true);
            typeInfo(hidden, "empty hidden", true);
            sql(admin, "CREATE TABLE public.jdbc_type_probe (label varchar(7))");
            typeInfo(c, "after create", true);
            sql(admin, "ALTER TABLE public.jdbc_type_probe ADD COLUMN extra integer");
            typeInfo(c, "after alter", true);
            sql(admin, "DROP TABLE public.jdbc_type_probe");
            typeInfo(c, "after drop", true);
            sql(admin, "REVOKE USAGE ON TYPE int4 FROM PUBLIC");
            try {
                typeInfo(hidden, "revoked hidden", false);
                typeInfo(c, "revoked unfiltered", true);
                sql(admin, "GRANT USAGE ON TYPE int4 TO " + READER);
                typeInfo(hidden, "granted hidden", true);
                sql(admin, "REVOKE USAGE ON TYPE int4 FROM " + READER);
                typeInfo(hidden, "revoked again hidden", false);
            } finally {
                sql(admin, "GRANT USAGE ON TYPE int4 TO PUBLIC");
            }
            sql(c, "BEGIN");
            typeInfo(c, "transaction", true);
            if (!state(c).equals("IDLE")) sql(c, "ROLLBACK");
            sql(c, "BEGIN");
            inspect(c, "invalid relation", "SELECT * FROM pg_catalog.cat14_57_missing", "42P01");
        }
        if (failures != 0) throw new AssertionError(failures + " JDBC type info failures");
    }
}
