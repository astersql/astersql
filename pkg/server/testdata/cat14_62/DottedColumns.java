// Copyright 2026 AsterSQL.
import java.nio.file.*;
import java.security.MessageDigest;
import java.sql.*;
import java.util.*;
import java.util.logging.*;

class DottedColumns {
    static final String DB = "cat14_62";
    static final String OWNER = "cat14_62_owner";
    static final String READER = "cat14_62_reader";
    static final String TABLE = "Orm.Mixed";

    static Connection connect(String host, String port, String role) throws SQLException {
        Properties properties = new Properties();
        properties.setProperty("user", role);
        properties.setProperty("password", "");
        properties.setProperty("sslmode", "disable");
        properties.setProperty("prepareThreshold", "1");
        return DriverManager.getConnection("jdbc:postgresql://" + host + ":" + port + "/" + DB, properties);
    }

    static void capture(Connection observer, List<String> expectedColumns) throws SQLException {
        try (ResultSet rows = observer.getMetaData().getColumns(DB, "public", TABLE, "%")) {
            ResultSetMetaData meta = rows.getMetaData();
            if (meta.getColumnCount() != 24) throw new AssertionError("expected 24 JDBC fields");
            StringJoiner fields = new StringJoiner(" | ");
            for (int i = 1; i <= 24; i++) {
                fields.add(meta.getColumnLabel(i) + ":" + meta.getColumnType(i) + ":" + meta.getColumnTypeName(i));
            }
            System.out.println("RESULT fields " + fields);
            int ordinal = 0;
            while (rows.next()) {
                if (ordinal >= expectedColumns.size() || !DB.equals(rows.getString("TABLE_CAT"))
                    || !"public".equals(rows.getString("TABLE_SCHEM")) || !TABLE.equals(rows.getString("TABLE_NAME"))
                    || !expectedColumns.get(ordinal).equals(rows.getString("COLUMN_NAME"))
                    || rows.getInt("ORDINAL_POSITION") != ++ordinal) {
                    throw new AssertionError("unexpected dotted-table column or ordinal");
                }
                StringJoiner cells = new StringJoiner(" | ");
                for (int i = 1; i <= 24; i++) {
                    Object obj = rows.getObject(i);
                    boolean objNull = rows.wasNull();
                    String str = rows.getString(i);
                    if (objNull != (obj == null) || rows.wasNull() != (str == null)) {
                        throw new AssertionError("inconsistent SQL NULL");
                    }
                    cells.add(objNull ? "NULL" : obj.getClass().getSimpleName() + "=[" + obj + "]/[" + str + "]");
                }
                System.out.println("RESULT row " + cells);
            }
            if (ordinal != expectedColumns.size()) throw new AssertionError("missing dotted-table columns");
        }
    }

    public static void main(String[] args) throws Exception {
        Path jar = Path.of(org.postgresql.Driver.class.getProtectionDomain().getCodeSource().getLocation().toURI());
        String digest = HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(Files.readAllBytes(jar)));
        if (!digest.equals("2a32a9dcbc42d67a50ad3a0de5efd102c8d2be46720045f2cbd6689f160ab7c7")) {
            throw new AssertionError("unexpected pgJDBC JAR " + digest);
        }
        System.out.println("pgJDBC SHA-256=" + digest + " Java=" + System.getProperty("java.runtime.version"));
        Logger logger = Logger.getLogger("org.postgresql");
        logger.setUseParentHandlers(false);
        logger.setLevel(Level.FINEST);
        logger.addHandler(new Handler() {
            final java.util.logging.Formatter formatter = new SimpleFormatter();
            public void publish(LogRecord record) {
                String message = record.getMessage();
                if (message.contains("FE=> Parse(") || message.contains("FE=> Bind(")
                    || message.contains("FE=> Describe(") || message.contains("FE=> Execute(")
                    || message.contains("<=BE RowDescription(") || message.startsWith("Field(")
                    || message.contains("<=BE ReadyForQuery(") || message.contains("ParameterDescription(")) {
                    System.out.println("WIRE " + formatter.formatMessage(record));
                }
            }
            public void flush() {}
            public void close() {}
        });
        try (Connection observer = connect(args[0], args[1], OWNER);
             Connection reader = connect(args[0], args[1], READER);
             Connection writer = connect(args[0], args[1], OWNER);
             Statement ddl = writer.createStatement()) {
            System.out.println("RESULT scenario owner");
            capture(observer, List.of("Key.ID"));
            System.out.println("RESULT scenario non-owner");
            capture(reader, List.of("Key.ID"));
            ddl.execute("DROP TABLE public.\"Orm.Mixed\"");
            ddl.execute("CREATE TABLE public.\"Orm.Mixed\" (\"Key.ID\" integer PRIMARY KEY, \"New.Note\" varchar(7) DEFAULT 'ready')");
            System.out.println("RESULT scenario owner after recreate");
            capture(observer, List.of("Key.ID", "New.Note"));
        }
    }
}
