// Copyright 2026 AsterSQL.
import java.sql.*;
import java.util.*;
import java.util.logging.*;

class ReflectKeys {
    static final String DB = "cat14_63";
    static final String OWNER = "cat14_63_owner";
    static final String READER = "cat14_63_reader";

    public static void main(String[] args) throws Exception {
        JdbcKeys.host = args[0];
        JdbcKeys.port = args[1];
        JdbcKeys.verifyDriver();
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

        String phase = args[2];
        boolean dotted = phase.startsWith("dotted");
        boolean reader = phase.equals("dotted-reader");
        try (Connection observer = JdbcKeys.connect(DB, reader ? READER : OWNER, false, false)) {
            if (!observer.getAutoCommit() || !observer.getMetaData().getDriverVersion().equals("42.7.8"))
                throw new AssertionError("unexpected JDBC settings");
            JdbcKeys.sql(observer, "SET search_path TO public,pg_catalog");
            String table = dotted ? "Orm.Mixed" : "orm_child";
            String[][] primary = switch (phase) {
                case "dotted-rebuilt" -> new String[][] {{DB, "public", table, "New.ID", "1", "Orm.Mixed_pkey"}};
                case "dotted", "dotted-reader" -> new String[][] {{DB, "public", table, "Key.ID", "1", "Orm.Mixed_pkey"}};
                case "live" -> new String[][] {{DB, "public", table, "id", "1", "orm_child_pkey"}};
                case "empty", "rebuilt", "dotted-dropped" -> new String[0][];
                default -> throw new IllegalArgumentException(phase);
            };
            String[][] foreign = phase.equals("live") ? new String[][] {
                {DB, "public", "orm_parent", "b", DB, "public", table, "b", "1", "3", "3", "orm_fk", "orm_parent_pkey", "7"},
                {DB, "public", "orm_parent", "a", DB, "public", table, "a", "2", "3", "3", "orm_fk", "orm_parent_pkey", "7"},
            } : new String[0][];
            JdbcKeys.pk(observer, phase, DB, "public", table, primary);
            JdbcKeys.fk(observer, phase, DB, "public", table, foreign);
            if (phase.equals("live")) JdbcKeys.verifyRecovery(observer);
            if (!JdbcKeys.state(observer).equals("IDLE") || JdbcKeys.failures != 0)
                throw new AssertionError("JDBC phase failed " + phase);
        }
    }
}
