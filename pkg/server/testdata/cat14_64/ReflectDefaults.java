// Copyright 2026 AsterSQL.
import java.sql.*;

class ReflectDefaults {
    static final String DB = "cat14_64";
    static final String OWNER = "cat14_64_owner";
    static final String READER = "cat14_64_reader";

    static void columns(Connection connection, String scenario, String table, int count, Integer first) throws SQLException {
        JdbcColumns.columns(connection, scenario, DB, "public", table, "%", count, first);
    }

    public static void main(String[] args) throws Exception {
        JdbcColumns.host = args[0];
        JdbcColumns.port = args[1];
        JdbcColumns.verifyDriver();
        JdbcColumns.trace();
        try (Connection c = JdbcColumns.connect(DB, OWNER, true, false);
             Connection r = JdbcColumns.connect(DB, READER, true, false)) {
            String phase = args[2];
            switch (phase) {
                case "initial" -> {
                    columns(c, "initial", "orm_child", 4, 1);
                    columns(c, "generated", "orm_generated", 3, 1);
                    columns(c, "identity by default", "orm_by_default", 2, 1);
                    columns(c, "dotted", "Orm.Mixed", 2, 1);
                }
                case "ready" -> columns(c, phase, "orm_child", 4, 1);
                case "granted" -> {
                    columns(r, phase, "orm_child", 4, 1);
                    columns(r, "dotted granted", "Orm.Mixed", 2, 1);
                }
                case "revoked" -> {
                    columns(r, phase, "orm_child", 4, 1);
                    columns(r, "dotted revoked", "Orm.Mixed", 2, 1);
                    try (Statement st = r.createStatement()) {
                        JdbcColumns.expectState(st, "SELECT id FROM public.orm_child", "42501");
                        System.out.println("EVIDENCE STATE 42501");
                        try (ResultSet rows = st.executeQuery("SELECT 1")) {
                            if (!rows.next() || rows.getInt(1) != 1 || rows.next()) throw new AssertionError("recovery");
                            System.out.println("EVIDENCE RECOVERY 1");
                        }
                    }
                }
                case "rebuilt" -> columns(c, phase, "orm_child", 1, 1);
                default -> throw new IllegalArgumentException(phase);
            }
        }
    }
}
