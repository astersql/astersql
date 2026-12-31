// Copyright 2026 AsterSQL.
import java.io.*;
import java.net.URI;
import java.net.URLDecoder;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.sql.*;
import java.util.*;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.logging.*;
import org.postgresql.PGConnection;
import org.postgresql.copy.CopyIn;
import org.postgresql.copy.CopyManager;
import org.postgresql.copy.CopyOut;
import org.postgresql.core.BaseConnection;
import org.postgresql.core.TransactionState;

/**
 * Task 30: Real PostgreSQL JDBC CopyManager bidirectional COPY differential probe.
 *
 * <p>Exercises real {@code org.postgresql.copy.CopyManager} ({@code copyIn} / {@code copyOut}
 * via Reader/Writer, InputStream/OutputStream, and low-level streaming {@code CopyIn}/{@code CopyOut})
 * against both AsterSQL and a fixed PostgreSQL 18 reference instance ({@code PG18_REFERENCE_DSN})
 * across {@code preferQueryMode=extended} and {@code preferQueryMode=simple}.
 */
public class PgCopyProbe {
    static final byte[] PGCOPY_SIGNATURE = new byte[] {
        'P', 'G', 'C', 'O', 'P', 'Y', '\n', (byte) 0xff, '\r', '\n', 0
    };
    static final byte[] PGCOPY_HEADER = buildPgCopyHeader();
    static final byte[] PGCOPY_TRAILER = new byte[] { (byte) 0xff, (byte) 0xff };

    static final List<List<String>> S0_IN_ROWS = Collections.singletonList(
        Arrays.asList("90", "base", "7")
    );
    static final List<List<String>> S0_OUT_ROWS = Arrays.asList(
        Arrays.asList("1", null),
        Arrays.asList("2", ""),
        Arrays.asList("3", "\u00e9"),
        Arrays.asList("4", "a\tb,c\"d\\e\rf\ng"),
        Arrays.asList("5", "\\N")
    );

    static final String[] QUERY_MODES = new String[] { "extended", "simple" };

    static byte[] buildPgCopyHeader() {
        ByteArrayOutputStream out = new ByteArrayOutputStream(19);
        out.write(PGCOPY_SIGNATURE, 0, PGCOPY_SIGNATURE.length);
        // flags (int32 = 0) + header extension length (int32 = 0)
        for (int i = 0; i < 8; i++) {
            out.write(0);
        }
        return out.toByteArray();
    }

    static void check(boolean cond, String message) {
        if (!cond) {
            throw new AssertionError(message);
        }
    }

    static void checkEquals(Object actual, Object expected, String label) {
        if (!Objects.equals(actual, expected)) {
            throw new AssertionError(label + ": expected=" + expected + ", actual=" + actual);
        }
    }

    static void checkBytesEquals(byte[] actual, byte[] expected, String label) {
        if (!Arrays.equals(actual, expected)) {
            throw new AssertionError(
                label
                    + ": byte mismatch (expected len="
                    + (expected == null ? -1 : expected.length)
                    + ", actual len="
                    + (actual == null ? -1 : actual.length)
                    + ")"
            );
        }
    }

    // -------------------------------------------------------------------------
    // Binary, Text, and CSV independent encoders/decoders
    // -------------------------------------------------------------------------

    static final class BinField {
        final String kind; // "int4" or "text"
        final String value; // null for SQL NULL

        BinField(String kind, String value) {
            this.kind = kind;
            this.value = value;
        }

        static BinField int4(Integer v) {
            return new BinField("int4", v == null ? null : Integer.toString(v));
        }

        static BinField text(String v) {
            return new BinField("text", v);
        }
    }

    static byte[] buildPgCopyBinary(List<List<BinField>> rows) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        DataOutputStream dos = new DataOutputStream(out);
        dos.write(PGCOPY_HEADER);
        for (List<BinField> row : rows) {
            dos.writeShort(row.size());
            for (BinField field : row) {
                if (field.value == null) {
                    dos.writeInt(-1);
                } else if ("int4".equals(field.kind)) {
                    dos.writeInt(4);
                    dos.writeInt(Integer.parseInt(field.value));
                } else if ("text".equals(field.kind)) {
                    byte[] raw = field.value.getBytes(StandardCharsets.UTF_8);
                    dos.writeInt(raw.length);
                    dos.write(raw);
                } else {
                    throw new IllegalArgumentException("unsupported binary kind: " + field.kind);
                }
            }
        }
        dos.write(PGCOPY_TRAILER);
        dos.flush();
        return out.toByteArray();
    }

    static List<List<String>> parsePgCopyBinary(byte[] payload, List<String> colKinds) {
        check(payload.length >= 21, "binary COPY payload too short: " + payload.length);
        for (int i = 0; i < PGCOPY_SIGNATURE.length; i++) {
            check(payload[i] == PGCOPY_SIGNATURE[i], "bad PGCOPY signature at byte " + i);
        }
        ByteBuffer buf = ByteBuffer.wrap(payload).order(ByteOrder.BIG_ENDIAN);
        buf.position(11);
        int flags = buf.getInt();
        int extLen = buf.getInt();
        check(flags == 0, "unexpected binary COPY flags: " + flags);
        check(extLen == 0, "unexpected binary COPY extension length: " + extLen);

        List<List<String>> rows = new ArrayList<>();
        while (true) {
            check(buf.remaining() >= 2, "truncated binary tuple header");
            short ncols = buf.getShort();
            if (ncols == -1) {
                check(buf.remaining() == 0, "unexpected trailing bytes after binary COPY trailer: " + buf.remaining());
                return rows;
            }
            check(
                ncols == colKinds.size(),
                "binary tuple column count mismatch: got=" + ncols + ", expected=" + colKinds.size()
            );
            List<String> row = new ArrayList<>(ncols);
            for (String kind : colKinds) {
                check(buf.remaining() >= 4, "truncated binary field length");
                int flen = buf.getInt();
                if (flen == -1) {
                    row.add(null);
                    continue;
                }
                check(flen >= 0 && buf.remaining() >= flen, "invalid binary field length: " + flen);
                byte[] raw = new byte[flen];
                buf.get(raw);
                if ("int4".equals(kind)) {
                    check(flen == 4, "int4 binary field must be 4 bytes, got " + flen);
                    int ival = ByteBuffer.wrap(raw).order(ByteOrder.BIG_ENDIAN).getInt();
                    row.add(Integer.toString(ival));
                } else if ("text".equals(kind)) {
                    row.add(new String(raw, StandardCharsets.UTF_8));
                } else {
                    throw new IllegalArgumentException("unsupported binary kind: " + kind);
                }
            }
            rows.add(row);
        }
    }

    static List<List<String>> parsePgCopyText(byte[] payload, char delimiter, String nullStr) {
        String text = new String(payload, StandardCharsets.UTF_8);
        if (text.isEmpty()) {
            return Collections.emptyList();
        }
        check(text.endsWith("\n"), "COPY text payload did not end with newline");
        String body = text.substring(0, text.length() - 1);
        String[] lines = body.split("\n", -1);
        List<List<String>> rows = new ArrayList<>(lines.length);
        for (String line : lines) {
            List<String> rawFields = splitChar(line, delimiter);
            List<String> row = new ArrayList<>(rawFields.size());
            for (String rawField : rawFields) {
                if (rawField.equals(nullStr)) {
                    row.add(null);
                    continue;
                }
                StringBuilder sb = new StringBuilder(rawField.length());
                for (int i = 0; i < rawField.length(); i++) {
                    char ch = rawField.charAt(i);
                    if (ch == '\\' && i + 1 < rawField.length()) {
                        char nxt = rawField.charAt(++i);
                        switch (nxt) {
                            case 't': sb.append('\t'); break;
                            case 'n': sb.append('\n'); break;
                            case 'r': sb.append('\r'); break;
                            case 'b': sb.append('\b'); break;
                            case 'f': sb.append('\f'); break;
                            case 'v': sb.append((char) 0x0b); break;
                            case '\\': sb.append('\\'); break;
                            default: sb.append(nxt); break;
                        }
                    } else {
                        sb.append(ch);
                    }
                }
                row.add(sb.toString());
            }
            rows.add(row);
        }
        return rows;
    }

    static List<String> splitChar(String s, char sep) {
        List<String> parts = new ArrayList<>();
        int start = 0;
        for (int i = 0; i < s.length(); i++) {
            if (s.charAt(i) == sep) {
                parts.add(s.substring(start, i));
                start = i + 1;
            }
        }
        parts.add(s.substring(start));
        return parts;
    }

    static final class CsvDecoded {
        final List<String> header;
        final List<List<String>> rows;

        CsvDecoded(List<String> header, List<List<String>> rows) {
            this.header = header;
            this.rows = rows;
        }
    }

    static CsvDecoded parsePgCopyCsv(byte[] payload, boolean hasHeader) {
        String text = new String(payload, StandardCharsets.UTF_8);
        if (text.isEmpty()) {
            return new CsvDecoded(null, Collections.emptyList());
        }
        List<List<String>> rows = new ArrayList<>();
        List<String> row = new ArrayList<>();
        StringBuilder field = new StringBuilder();
        boolean inQuotes = false;
        boolean wasQuoted = false;
        int i = 0;
        int n = text.length();
        while (i < n) {
            char ch = text.charAt(i);
            if (inQuotes) {
                if (ch == '"') {
                    if (i + 1 < n && text.charAt(i + 1) == '"') {
                        field.append('"');
                        i += 2;
                    } else {
                        inQuotes = false;
                        i++;
                    }
                } else {
                    field.append(ch);
                    i++;
                }
            } else {
                if (ch == '"' && field.length() == 0 && !wasQuoted) {
                    inQuotes = true;
                    wasQuoted = true;
                    i++;
                } else if (ch == ',') {
                    String val = field.toString();
                    row.add((!wasQuoted && val.isEmpty()) ? null : val);
                    field.setLength(0);
                    wasQuoted = false;
                    i++;
                } else if (ch == '\r' || ch == '\n') {
                    if (ch == '\r' && i + 1 < n && text.charAt(i + 1) == '\n') {
                        i += 2;
                    } else {
                        i++;
                    }
                    String val = field.toString();
                    row.add((!wasQuoted && val.isEmpty()) ? null : val);
                    rows.add(row);
                    row = new ArrayList<>();
                    field.setLength(0);
                    wasQuoted = false;
                } else {
                    field.append(ch);
                    i++;
                }
            }
        }
        check(!inQuotes, "unclosed quote in CSV COPY OUT payload");
        check(row.isEmpty() && field.length() == 0, "trailing unterminated row in CSV COPY OUT payload");
        if (hasHeader) {
            check(!rows.isEmpty(), "expected CSV header row");
            List<String> header = rows.get(0);
            List<List<String>> data = new ArrayList<>(rows.subList(1, rows.size()));
            return new CsvDecoded(header, data);
        }
        return new CsvDecoded(null, rows);
    }

    static List<List<String>> sortRows(List<List<String>> rows) {
        List<List<String>> copy = new ArrayList<>(rows);
        copy.sort((a, b) -> {
            int len = Math.min(a.size(), b.size());
            for (int i = 0; i < len; i++) {
                String va = a.get(i);
                String vb = b.get(i);
                if (va == null && vb == null) continue;
                if (va == null) return -1;
                if (vb == null) return 1;
                int cmp = va.compareTo(vb);
                if (cmp != 0) return cmp;
            }
            return Integer.compare(a.size(), b.size());
        });
        return copy;
    }

    // -------------------------------------------------------------------------
    // libpq DSN -> JDBC URL + Properties parser
    // -------------------------------------------------------------------------

    static final class JdbcTarget {
        final String url;
        final Properties props;
        final List<String> redactions;

        JdbcTarget(String url, Properties props, List<String> redactions) {
            this.url = url;
            this.props = props;
            this.redactions = redactions;
        }
    }

    static JdbcTarget parseLibpqDsnToJdbc(String rawDsn) {
        check(rawDsn != null && !rawDsn.trim().isEmpty(), "PG18_REFERENCE_DSN is empty");
        String trimmed = rawDsn.trim();
        Properties props = new Properties();
        List<String> redactions = new ArrayList<>();
        redactions.add(trimmed);

        String host = "127.0.0.1";
        String port = "5432";
        String dbname = "postgres";

        if (trimmed.startsWith("postgresql://") || trimmed.startsWith("postgres://")) {
            URI uri = URI.create(trimmed);
            if (uri.getHost() != null && !uri.getHost().isEmpty()) {
                host = uri.getHost();
            }
            if (uri.getPort() > 0) {
                port = Integer.toString(uri.getPort());
            }
            String path = uri.getPath();
            if (path != null && path.length() > 1) {
                dbname = urlDecode(path.substring(1));
            }
            String userInfo = uri.getRawUserInfo();
            if (userInfo != null && !userInfo.isEmpty()) {
                int colon = userInfo.indexOf(':');
                if (colon >= 0) {
                    String user = urlDecode(userInfo.substring(0, colon));
                    String pass = urlDecode(userInfo.substring(colon + 1));
                    props.setProperty("user", user);
                    props.setProperty("password", pass);
                    if (!pass.isEmpty()) redactions.add(pass);
                } else {
                    props.setProperty("user", urlDecode(userInfo));
                }
            }
            String query = uri.getRawQuery();
            if (query != null && !query.isEmpty()) {
                for (String pair : query.split("&")) {
                    if (pair.isEmpty()) continue;
                    int eq = pair.indexOf('=');
                    String k = eq >= 0 ? urlDecode(pair.substring(0, eq)) : urlDecode(pair);
                    String v = eq >= 0 ? urlDecode(pair.substring(eq + 1)) : "";
                    applyDsnParam(k, v, props, redactions);
                }
            }
        } else {
            Map<String, String> kv = parseLibpqKeywords(trimmed);
            for (Map.Entry<String, String> e : kv.entrySet()) {
                String k = e.getKey();
                String v = e.getValue();
                if ("host".equals(k) || "hostaddr".equals(k)) {
                    if (!v.isEmpty()) host = v;
                } else if ("port".equals(k)) {
                    if (!v.isEmpty()) port = v;
                } else if ("dbname".equals(k)) {
                    if (!v.isEmpty()) dbname = v;
                } else {
                    applyDsnParam(k, v, props, redactions);
                }
            }
        }
        check(
            !host.startsWith("/"),
            "pgjdbc requires a TCP host in PG18_REFERENCE_DSN (got Unix socket path: " + host + ")"
        );
        if (!props.containsKey("user")) {
            String envUser = System.getenv("PGUSER");
            if (envUser != null && !envUser.isEmpty()) {
                props.setProperty("user", envUser);
            } else {
                String osUser = System.getProperty("user.name");
                if (osUser != null && !osUser.isEmpty()) {
                    props.setProperty("user", osUser);
                }
            }
        }
        String url = "jdbc:postgresql://" + host + ":" + port + "/" + dbname;
        return new JdbcTarget(url, props, redactions);
    }

    static void applyDsnParam(String key, String value, Properties props, List<String> redactions) {
        switch (key) {
            case "user":
                props.setProperty("user", value);
                break;
            case "password":
                props.setProperty("password", value);
                if (!value.isEmpty()) redactions.add(value);
                break;
            case "sslmode":
                props.setProperty("sslmode", value);
                break;
            case "gssencmode":
                props.setProperty("gssEncMode", value);
                break;
            case "application_name":
                props.setProperty("ApplicationName", value);
                break;
            case "connect_timeout":
                props.setProperty("connectTimeout", value);
                break;
            default:
                break;
        }
    }

    static Map<String, String> parseLibpqKeywords(String dsn) {
        Map<String, String> out = new LinkedHashMap<>();
        int i = 0;
        int n = dsn.length();
        while (i < n) {
            while (i < n && Character.isWhitespace(dsn.charAt(i))) i++;
            if (i >= n) break;
            int keyStart = i;
            while (i < n && dsn.charAt(i) != '=' && !Character.isWhitespace(dsn.charAt(i))) i++;
            String key = dsn.substring(keyStart, i);
            while (i < n && Character.isWhitespace(dsn.charAt(i))) i++;
            check(i < n && dsn.charAt(i) == '=', "malformed libpq DSN near key: " + key);
            i++; // skip '='
            while (i < n && Character.isWhitespace(dsn.charAt(i))) i++;
            StringBuilder val = new StringBuilder();
            if (i < n && dsn.charAt(i) == '\'') {
                i++;
                while (i < n) {
                    char ch = dsn.charAt(i++);
                    if (ch == '\\' && i < n) {
                        val.append(dsn.charAt(i++));
                    } else if (ch == '\'') {
                        break;
                    } else {
                        val.append(ch);
                    }
                }
            } else {
                while (i < n && !Character.isWhitespace(dsn.charAt(i))) {
                    char ch = dsn.charAt(i++);
                    if (ch == '\\' && i < n) {
                        val.append(dsn.charAt(i++));
                    } else {
                        val.append(ch);
                    }
                }
            }
            out.put(key, val.toString());
        }
        return out;
    }

    static String urlDecode(String s) {
        return URLDecoder.decode(s, StandardCharsets.UTF_8);
    }

    // -------------------------------------------------------------------------
    // Minimal JSON serializer with secret redaction
    // -------------------------------------------------------------------------

    static String toJson(Object value, List<String> redactions) {
        StringBuilder sb = new StringBuilder();
        writeJson(sb, value, redactions, 0);
        sb.append('\n');
        return sb.toString();
    }

    static void writeJson(StringBuilder sb, Object value, List<String> redactions, int indent) {
        if (value == null) {
            sb.append("null");
        } else if (value instanceof Boolean || value instanceof Number) {
            sb.append(value.toString());
        } else if (value instanceof String) {
            String sanitized = redact((String) value, redactions);
            writeJsonString(sb, sanitized);
        } else if (value instanceof Map<?, ?>) {
            Map<?, ?> map = (Map<?, ?>) value;
            if (map.isEmpty()) {
                sb.append("{}");
                return;
            }
            sb.append("{\n");
            int idx = 0;
            for (Map.Entry<?, ?> entry : map.entrySet()) {
                if (idx++ > 0) sb.append(",\n");
                appendIndent(sb, indent + 2);
                String k = String.valueOf(entry.getKey());
                writeJsonString(sb, k);
                sb.append(": ");
                if (isSensitiveKey(k)) {
                    writeJsonString(sb, "<redacted>");
                } else {
                    writeJson(sb, entry.getValue(), redactions, indent + 2);
                }
            }
            sb.append('\n');
            appendIndent(sb, indent);
            sb.append('}');
        } else if (value instanceof Collection<?>) {
            Collection<?> col = (Collection<?>) value;
            if (col.isEmpty()) {
                sb.append("[]");
                return;
            }
            sb.append("[\n");
            int idx = 0;
            for (Object item : col) {
                if (idx++ > 0) sb.append(",\n");
                appendIndent(sb, indent + 2);
                writeJson(sb, item, redactions, indent + 2);
            }
            sb.append('\n');
            appendIndent(sb, indent);
            sb.append(']');
        } else {
            writeJsonString(sb, redact(value.toString(), redactions));
        }
    }

    static boolean isSensitiveKey(String key) {
        String low = key.toLowerCase(Locale.ROOT);
        return low.contains("password")
            || low.contains("secret")
            || low.contains("cancel_key")
            || low.contains("dsn")
            || low.contains("scram");
    }

    static String redact(String s, List<String> redactions) {
        String out = s;
        for (String r : redactions) {
            if (r != null && !r.isEmpty() && out.contains(r)) {
                out = out.replace(r, "<redacted>");
            }
        }
        return out;
    }

    static void appendIndent(StringBuilder sb, int count) {
        for (int i = 0; i < count; i++) sb.append(' ');
    }

    static void writeJsonString(StringBuilder sb, String s) {
        sb.append('"');
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"': sb.append("\\\""); break;
                case '\\': sb.append("\\\\"); break;
                case '\b': sb.append("\\b"); break;
                case '\f': sb.append("\\f"); break;
                case '\n': sb.append("\\n"); break;
                case '\r': sb.append("\\r"); break;
                case '\t': sb.append("\\t"); break;
                default:
                    if (c < 0x20) {
                        sb.append(String.format("\\u%04x", (int) c));
                    } else {
                        sb.append(c);
                    }
                    break;
            }
        }
        sb.append('"');
    }

    static String sha256Hex(Path path) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        byte[] data = Files.readAllBytes(path);
        byte[] digest = md.digest(data);
        StringBuilder sb = new StringBuilder(digest.length * 2);
        for (byte b : digest) {
            sb.append(String.format("%02x", b & 0xff));
        }
        return sb.toString();
    }

    // -------------------------------------------------------------------------
    // Wire-level org.postgresql logger observer
    // -------------------------------------------------------------------------

    static final class WireCounters {
        final AtomicInteger copyInResponses = new AtomicInteger();
        final AtomicInteger copyOutResponses = new AtomicInteger();
        final AtomicInteger copyDataMessages = new AtomicInteger();
        final AtomicInteger copyDoneMessages = new AtomicInteger();
        final AtomicInteger copyFailMessages = new AtomicInteger();
        final AtomicInteger parseMessages = new AtomicInteger();
        final AtomicInteger simpleQueryMessages = new AtomicInteger();
        @SuppressWarnings("unused")
        Logger pgLogger;

        void install() {
            Logger logger = Logger.getLogger("org.postgresql");
            this.pgLogger = logger;
            logger.setUseParentHandlers(false);
            logger.setLevel(Level.FINEST);
            logger.addHandler(new Handler() {
                @Override
                public void publish(LogRecord record) {
                    if (record == null || record.getMessage() == null) return;
                    String msg = record.getMessage();
                    if (msg.contains("CopyInResponse")) copyInResponses.incrementAndGet();
                    if (msg.contains("CopyOutResponse")) copyOutResponses.incrementAndGet();
                    if (msg.contains("CopyData")) copyDataMessages.incrementAndGet();
                    if (msg.contains("CopyDone")) copyDoneMessages.incrementAndGet();
                    if (msg.contains("CopyFail")) copyFailMessages.incrementAndGet();
                    if (msg.contains("FE=> Parse(")) parseMessages.incrementAndGet();
                    if (msg.contains("FE=> SimpleQuery(")) simpleQueryMessages.incrementAndGet();
                }

                @Override
                public void flush() {}

                @Override
                public void close() {}
            });
        }

        Map<String, Object> snapshot() {
            Map<String, Object> m = new LinkedHashMap<>();
            m.put("copy_in_responses", copyInResponses.get());
            m.put("copy_out_responses", copyOutResponses.get());
            m.put("copy_data_messages", copyDataMessages.get());
            m.put("copy_done_messages", copyDoneMessages.get());
            m.put("copy_fail_messages", copyFailMessages.get());
            m.put("parse_messages", parseMessages.get());
            m.put("simple_query_messages", simpleQueryMessages.get());
            return m;
        }
    }

    // -------------------------------------------------------------------------
    // Probe harness
    // -------------------------------------------------------------------------

    static final class Harness {
        final int pgPort;
        final String database;
        final Path evidenceDir;
        final String inTable;
        final String outTable;
        final String mirrorTable;
        final Path driverJar;
        final JdbcTarget refTarget;
        final List<String> redactions = new ArrayList<>();
        final BufferedReader stdinReader = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        final List<Map<String, Object>> scenarios = new ArrayList<>();
        final List<String> checkpoints = new ArrayList<>();
        final List<String> cleanupErrors = new ArrayList<>();
        final WireCounters wire = new WireCounters();
        int copyInCalls = 0;
        int copyOutCalls = 0;

        Harness(
            int pgPort,
            String database,
            Path evidenceDir,
            String inTable,
            String outTable,
            String mirrorTable,
            Path driverJar
        ) {
            this.pgPort = pgPort;
            this.database = database;
            this.evidenceDir = evidenceDir;
            this.inTable = inTable;
            this.outTable = outTable;
            this.mirrorTable = mirrorTable;
            this.driverJar = driverJar;
            String rawRef = System.getenv("PG18_REFERENCE_DSN");
            check(rawRef != null && !rawRef.trim().isEmpty(), "PG18_REFERENCE_DSN is required (no skip)");
            this.refTarget = parseLibpqDsnToJdbc(rawRef);
            this.redactions.addAll(this.refTarget.redactions);
        }

        Connection connectNative(String queryMode) throws SQLException {
            Properties props = new Properties();
            props.setProperty("user", "root");
            props.setProperty("password", "");
            props.setProperty("sslmode", "disable");
            props.setProperty("gssEncMode", "disable");
            props.setProperty("prepareThreshold", "1");
            props.setProperty("connectTimeout", "10");
            props.setProperty("socketTimeout", "30");
            props.setProperty("preferQueryMode", queryMode);
            String url = "jdbc:postgresql://127.0.0.1:" + pgPort + "/" + database;
            return DriverManager.getConnection(url, props);
        }

        Connection connectReference(String queryMode) throws SQLException {
            Properties props = new Properties();
            for (String name : refTarget.props.stringPropertyNames()) {
                props.setProperty(name, refTarget.props.getProperty(name));
            }
            props.putIfAbsent("connectTimeout", "10");
            props.putIfAbsent("socketTimeout", "30");
            props.setProperty("prepareThreshold", "1");
            props.setProperty("preferQueryMode", queryMode);
            return DriverManager.getConnection(refTarget.url, props);
        }

        CopyManager copyManager(Connection c) throws SQLException {
            return c.unwrap(PGConnection.class).getCopyAPI();
        }

        TransactionState txState(Connection c) throws SQLException {
            return c.unwrap(BaseConnection.class).getTransactionState();
        }

        void execDdlOrDml(Connection c, String sql) throws SQLException {
            try (Statement st = c.createStatement()) {
                st.execute(sql);
            }
        }

        String queryScalar(Connection c, String sql) throws SQLException {
            try (Statement st = c.createStatement(); ResultSet rs = st.executeQuery(sql)) {
                check(rs.next(), "expected 1 row from: " + sql);
                String v = rs.getString(1);
                check(!rs.next(), "expected only 1 row from: " + sql);
                return v;
            }
        }

        List<List<String>> queryRows(Connection c, String sql, int expectedCols) throws SQLException {
            List<List<String>> rows = new ArrayList<>();
            try (Statement st = c.createStatement(); ResultSet rs = st.executeQuery(sql)) {
                ResultSetMetaData md = rs.getMetaData();
                checkEquals(md.getColumnCount(), expectedCols, "column count for " + sql);
                while (rs.next()) {
                    List<String> row = new ArrayList<>(expectedCols);
                    for (int i = 1; i <= expectedCols; i++) {
                        String val = rs.getString(i);
                        boolean wasNull = rs.wasNull();
                        check(wasNull == (val == null), "wasNull mismatch on col " + i);
                        row.add(val);
                    }
                    rows.add(row);
                }
            }
            return rows;
        }

        List<String> queryColumnTypes(Connection c, String sql) throws SQLException {
            try (Statement st = c.createStatement(); ResultSet rs = st.executeQuery(sql)) {
                ResultSetMetaData md = rs.getMetaData();
                List<String> types = new ArrayList<>(md.getColumnCount());
                for (int i = 1; i <= md.getColumnCount(); i++) {
                    types.add(md.getColumnType(i) + ":" + md.getColumnTypeName(i));
                }
                return types;
            }
        }

        List<List<String>> queryInTable(Connection c) throws SQLException {
            return queryRows(c, "SELECT id, v, n FROM public." + inTable + " ORDER BY id", 3);
        }

        List<List<String>> queryOutTable(Connection c) throws SQLException {
            return queryRows(c, "SELECT id, v FROM public." + outTable + " ORDER BY id", 2);
        }

        List<List<String>> queryMirrorTable(Connection c) throws SQLException {
            return queryRows(c, "SELECT id, v FROM public." + mirrorTable + " ORDER BY id", 2);
        }

        void setupFixtures(Connection nat, Connection ref) throws SQLException {
            String[] ddls = new String[] {
                "DROP TABLE IF EXISTS public." + inTable,
                "DROP TABLE IF EXISTS public." + outTable,
                "DROP TABLE IF EXISTS public." + mirrorTable,
                "CREATE TABLE public." + inTable
                    + " (id integer PRIMARY KEY, v text, n integer NOT NULL DEFAULT 7 CHECK (n > 0))",
                "INSERT INTO public." + inTable + " VALUES (90, 'base', 7)",
                "CREATE TABLE public." + outTable + " (id integer PRIMARY KEY, v text)",
                "CREATE TABLE public." + mirrorTable + " (id integer PRIMARY KEY, v text)"
            };
            String insertOut = "INSERT INTO public." + outTable + " VALUES (?, ?)";
            for (Connection c : new Connection[] { nat, ref }) {
                for (String ddl : ddls) {
                    execDdlOrDml(c, ddl);
                }
                try (PreparedStatement ps = c.prepareStatement(insertOut)) {
                    for (List<String> row : S0_OUT_ROWS) {
                        ps.setInt(1, Integer.parseInt(row.get(0)));
                        if (row.get(1) == null) {
                            ps.setNull(2, Types.VARCHAR);
                        } else {
                            ps.setString(2, row.get(1));
                        }
                        checkEquals(ps.executeUpdate(), 1, "seed out_table row " + row.get(0));
                    }
                }
                checkEquals(txState(c), TransactionState.IDLE, "post-setup tx state");
            }
        }

        void resetInTableS0(Connection nat, Connection ref) throws SQLException {
            for (Connection c : new Connection[] { nat, ref }) {
                execDdlOrDml(c, "DELETE FROM public." + inTable + " WHERE id <> 90");
                execDdlOrDml(c, "UPDATE public." + inTable + " SET v = 'base', n = 7 WHERE id = 90");
            }
        }

        void assertInTableEqual(
            Connection aNat,
            Connection bNat,
            Connection aRef,
            Connection bRef,
            List<List<String>> expected,
            String label
        ) throws SQLException {
            checkEquals(queryInTable(aNat), expected, label + " A/native");
            checkEquals(queryInTable(bNat), expected, label + " B/native");
            checkEquals(queryInTable(aRef), expected, label + " A/ref");
            checkEquals(queryInTable(bRef), expected, label + " B/ref");
        }

        void assertOutTableS0(Connection bNat, Connection bRef, String label) throws SQLException {
            checkEquals(queryOutTable(bNat), S0_OUT_ROWS, label + " B/native out_table");
            checkEquals(queryOutTable(bRef), S0_OUT_ROWS, label + " B/ref out_table");
        }

        void assertSelectOne(Connection c, String label) throws SQLException {
            checkEquals(queryScalar(c, "SELECT 1::int4"), "1", label + " recovery SELECT 1");
            checkEquals(txState(c), TransactionState.IDLE, label + " recovery IDLE");
        }

        void mysqlCheckpoint(String name) throws IOException {
            checkpoints.add(name);
            System.out.println("PG_COPY_CHECKPOINT " + name);
            System.out.flush();
            String ack = stdinReader.readLine();
            check(ack != null && "continue".equals(ack.trim()), "unexpected checkpoint ack for " + name + ": " + ack);
        }

        void recordScenario(String id, Map<String, Object> details) {
            Map<String, Object> entry = new LinkedHashMap<>();
            entry.put("id", id);
            entry.putAll(details);
            scenarios.add(entry);
        }

        long copyInReader(Connection c, String sql, String data) throws SQLException, IOException {
            copyInCalls++;
            return copyManager(c).copyIn(sql, new StringReader(data));
        }

        long copyInStream(Connection c, String sql, byte[] data) throws SQLException, IOException {
            copyInCalls++;
            return copyManager(c).copyIn(sql, new ByteArrayInputStream(data));
        }

        long copyInChunked(
            Connection c,
            String sql,
            List<byte[]> chunks,
            int expectedFormat,
            int expectedFieldCount,
            boolean flushMidway,
            String label
        ) throws SQLException {
            copyInCalls++;
            CopyIn cp = copyManager(c).copyIn(sql);
            try {
                check(cp.isActive(), label + " copyIn active");
                checkEquals(cp.getFormat(), expectedFormat, label + " copyIn format");
                checkEquals(cp.getFieldCount(), expectedFieldCount, label + " copyIn fieldCount");
                for (int i = 0; i < expectedFieldCount; i++) {
                    checkEquals(cp.getFieldFormat(i), expectedFormat, label + " copyIn fieldFormat[" + i + "]");
                }
                int mid = chunks.size() / 2;
                for (int i = 0; i < chunks.size(); i++) {
                    byte[] chunk = chunks.get(i);
                    cp.writeToCopy(chunk, 0, chunk.length);
                    if (flushMidway && i == mid) {
                        cp.flushCopy();
                    }
                }
                long count = cp.endCopy();
                check(!cp.isActive(), label + " copyIn inactive after endCopy");
                checkEquals(cp.getHandledRowCount(), count, label + " handledRowCount == endCopy()");
                return count;
            } finally {
                if (cp.isActive()) {
                    try {
                        cp.cancelCopy();
                    } catch (SQLException ignored) {
                        // best-effort cleanup
                    }
                }
            }
        }

        static final class CopyOutResult {
            final long count;
            final byte[] payload;
            final int format;
            final int fieldCount;
            final int[] fieldFormats;
            final int chunkCount;

            CopyOutResult(long count, byte[] payload, int format, int fieldCount, int[] fieldFormats, int chunkCount) {
                this.count = count;
                this.payload = payload;
                this.format = format;
                this.fieldCount = fieldCount;
                this.fieldFormats = fieldFormats;
                this.chunkCount = chunkCount;
            }
        }

        CopyOutResult copyOutWriter(Connection c, String sql) throws SQLException, IOException {
            copyOutCalls++;
            StringWriter sw = new StringWriter();
            long count = copyManager(c).copyOut(sql, sw);
            return new CopyOutResult(count, sw.toString().getBytes(StandardCharsets.UTF_8), 0, -1, null, -1);
        }

        CopyOutResult copyOutStream(Connection c, String sql) throws SQLException, IOException {
            copyOutCalls++;
            ByteArrayOutputStream baos = new ByteArrayOutputStream();
            long count = copyManager(c).copyOut(sql, baos);
            return new CopyOutResult(count, baos.toByteArray(), -1, -1, null, -1);
        }

        CopyOutResult copyOutLowLevel(
            Connection c,
            String sql,
            int expectedFormat,
            int expectedFieldCount,
            String label
        ) throws SQLException, IOException {
            copyOutCalls++;
            CopyOut out = copyManager(c).copyOut(sql);
            ByteArrayOutputStream baos = new ByteArrayOutputStream();
            int chunkCount = 0;
            int fmt;
            int fields;
            int[] fieldFormats;
            try {
                check(out.isActive(), label + " copyOut active");
                fmt = out.getFormat();
                fields = out.getFieldCount();
                fieldFormats = new int[fields];
                checkEquals(fmt, expectedFormat, label + " copyOut format");
                checkEquals(fields, expectedFieldCount, label + " copyOut fieldCount");
                for (int i = 0; i < fields; i++) {
                    fieldFormats[i] = out.getFieldFormat(i);
                    checkEquals(fieldFormats[i], expectedFormat, label + " copyOut fieldFormat[" + i + "]");
                }
                byte[] chunk;
                while ((chunk = out.readFromCopy()) != null) {
                    baos.write(chunk);
                    chunkCount++;
                }
                check(!out.isActive(), label + " copyOut inactive after EOF");
                return new CopyOutResult(out.getHandledRowCount(), baos.toByteArray(), fmt, fields, fieldFormats, chunkCount);
            } finally {
                if (out.isActive()) {
                    try {
                        out.cancelCopy();
                    } catch (SQLException ignored) {
                        // best-effort cleanup
                    }
                }
            }
        }

        void safeDropAndClose(Connection c, boolean dropTables) {
            if (c == null) return;
            try {
                if (!c.isClosed()) {
                    try {
                        if (!c.getAutoCommit()) {
                            c.rollback();
                            c.setAutoCommit(true);
                        }
                    } catch (SQLException e) {
                        cleanupErrors.add("rollback before cleanup: " + e.getSQLState() + " " + e.getMessage());
                    }
                    if (dropTables) {
                        for (String tbl : new String[] { inTable, outTable, mirrorTable }) {
                            try {
                                execDdlOrDml(c, "DROP TABLE IF EXISTS public." + tbl);
                            } catch (SQLException e) {
                                cleanupErrors.add("DROP TABLE " + tbl + ": " + e.getSQLState() + " " + e.getMessage());
                            }
                        }
                    }
                    c.close();
                    check(c.isClosed(), "connection did not report isClosed() after close()");
                }
            } catch (SQLException e) {
                cleanupErrors.add("close connection: " + e.getSQLState() + " " + e.getMessage());
            }
        }

        Map<String, Object> collectVersions(Connection nat, Connection ref) throws Exception {
            DatabaseMetaData natMd = nat.getMetaData();
            DatabaseMetaData refMd = ref.getMetaData();

            String natVer = queryScalar(nat, "SHOW server_version");
            int natVerNum = Integer.parseInt(queryScalar(nat, "SHOW server_version_num").trim());
            String refVer = queryScalar(ref, "SHOW server_version");
            int refVerNum = Integer.parseInt(queryScalar(ref, "SHOW server_version_num").trim());
            check(
                refVerNum >= 180000 && refVerNum < 190000,
                "PG18_REFERENCE_DSN must be PostgreSQL 18.x, got server_version_num=" + refVerNum + " (" + refVer + ")"
            );

            int refMajor = refVerNum / 10000;
            int refMinor = refVerNum % 100;
            boolean is184 = (refVerNum == 180004);
            boolean is186 = (refVerNum == 180006);
            List<String> unverified = new ArrayList<>();
            if (!is186) {
                unverified.add(
                    "exact PG 18.6 reference build not present (differential ran against PG "
                        + refMajor + "." + refMinor + ")"
                );
            }
            // Note: pgjdbc 42.7.x speaks PostgreSQL wire protocol 3.0; protocol 3.2 is
            // covered by libpq/psql Tasks 28/29 and server wire tests.
            unverified.add(
                "pgjdbc " + natMd.getDriverVersion() + " uses wire protocol 3.0 (protocol 3.2 verified by Tasks 28/29)"
            );

            Map<String, Object> versions = new LinkedHashMap<>();
            versions.put("jdbc_driver_name", natMd.getDriverName());
            versions.put("jdbc_driver_version", natMd.getDriverVersion());
            versions.put("jdbc_driver_major", natMd.getDriverMajorVersion());
            versions.put("jdbc_driver_minor", natMd.getDriverMinorVersion());
            versions.put("jdbc_driver_jar", driverJar.toAbsolutePath().normalize().toString());
            versions.put("jdbc_driver_jar_sha256", sha256Hex(driverJar));
            versions.put("java_version", System.getProperty("java.version"));
            versions.put("java_vendor", System.getProperty("java.vendor"));
            versions.put("java_home", System.getProperty("java.home"));
            versions.put("native_server_version", natVer);
            versions.put("native_server_version_num", natVerNum);
            versions.put("native_product_version", natMd.getDatabaseProductVersion());
            versions.put("reference_server_version", refVer);
            versions.put("reference_server_version_num", refVerNum);
            versions.put("reference_product_version", refMd.getDatabaseProductVersion());
            versions.put("reference_is_18_4", is184);
            versions.put("reference_is_18_6", is186);
            versions.put("unverified_items", unverified);
            return versions;
        }

        void runMode(String mode) throws Exception {
            Connection aNat = null;
            Connection bNat = null;
            Connection aRef = null;
            Connection bRef = null;
            boolean tablesDropped = false;
            try {
                aNat = connectNative(mode);
                bNat = connectNative(mode);
                aRef = connectReference(mode);
                bRef = connectReference(mode);

                // --------------------------------------------------------------
                // 1. S0 baseline & metadata parity
                // --------------------------------------------------------------
                setupFixtures(aNat, aRef);
                assertInTableEqual(aNat, bNat, aRef, bRef, S0_IN_ROWS, mode + "/s0_in");
                assertOutTableS0(bNat, bRef, mode + "/s0_out");
                List<String> inTypesNat = queryColumnTypes(aNat, "SELECT id, v, n FROM public." + inTable + " ORDER BY id");
                List<String> inTypesRef = queryColumnTypes(aRef, "SELECT id, v, n FROM public." + inTable + " ORDER BY id");
                checkEquals(inTypesNat, inTypesRef, mode + "/in_table column metadata");
                List<String> outTypesNat = queryColumnTypes(aNat, "SELECT id, v FROM public." + outTable + " ORDER BY id");
                List<String> outTypesRef = queryColumnTypes(aRef, "SELECT id, v FROM public." + outTable + " ORDER BY id");
                checkEquals(outTypesNat, outTypesRef, mode + "/out_table column metadata");
                mysqlCheckpoint("baseline_" + mode);
                Map<String, Object> s0Details = new LinkedHashMap<>();
                s0Details.put("query_mode", mode);
                s0Details.put("in_types", inTypesNat);
                s0Details.put("out_types", outTypesNat);
                recordScenario(mode + "/s0_baseline_and_metadata", s0Details);

                // --------------------------------------------------------------
                // 2. COPY IN text: Reader + low-level streaming CopyIn (mid-UTF8
                //    chunk split, empty chunk, flushCopy, column subset DEFAULT)
                // --------------------------------------------------------------
                String sqlInText = "COPY public." + inTable + " (id, v, n) FROM STDIN WITH (FORMAT text)";
                String textPayload = "1\t\\N\t10\n2\t\t20\n3\t\u00e9\t30\n";
                long natTextCount = copyInReader(aNat, sqlInText, textPayload);
                long refTextCount = copyInReader(aRef, sqlInText, textPayload);
                checkEquals(natTextCount, 3L, mode + "/in_text nat count");
                checkEquals(refTextCount, 3L, mode + "/in_text ref count");
                checkEquals(txState(aNat), TransactionState.IDLE, mode + "/in_text nat tx");
                checkEquals(txState(aRef), TransactionState.IDLE, mode + "/in_text ref tx");

                String sqlInDefault = "COPY public." + inTable + " (id, v) FROM STDIN WITH (FORMAT text)";
                // Split multi-byte UTF-8 "h\u00e9llo" (0x68, 0xC3, 0xA9, 0x6C, 0x6C, 0x6F) across chunks!
                byte[] utf8Row = "4\th\u00e9llo\n".getBytes(StandardCharsets.UTF_8);
                List<byte[]> splitTextChunks = Arrays.asList(
                    Arrays.copyOfRange(utf8Row, 0, 4), // ends right after 0xC3!
                    new byte[0],                       // empty CopyData frame
                    Arrays.copyOfRange(utf8Row, 4, utf8Row.length)
                );
                long natDefCount = copyInChunked(aNat, sqlInDefault, splitTextChunks, 0, 2, true, mode + "/in_text_def_nat");
                long refDefCount = copyInChunked(aRef, sqlInDefault, splitTextChunks, 0, 2, true, mode + "/in_text_def_ref");
                checkEquals(natDefCount, 1L, mode + "/in_text_def nat count");
                checkEquals(refDefCount, 1L, mode + "/in_text_def ref count");

                List<List<String>> afterTextExpected = Arrays.asList(
                    Arrays.asList("1", null, "10"),
                    Arrays.asList("2", "", "20"),
                    Arrays.asList("3", "\u00e9", "30"),
                    Arrays.asList("4", "h\u00e9llo", "7"),
                    Arrays.asList("90", "base", "7")
                );
                assertInTableEqual(aNat, bNat, aRef, bRef, afterTextExpected, mode + "/after_in_text");
                mysqlCheckpoint("after_copy_in_text_" + mode);
                resetInTableS0(aNat, aRef);
                Map<String, Object> textDetails = new LinkedHashMap<>();
                textDetails.put("query_mode", mode);
                textDetails.put("reader_rows", natTextCount);
                textDetails.put("stream_default_rows", natDefCount);
                recordScenario(mode + "/copy_in_text_reader_and_stream", textDetails);

                // --------------------------------------------------------------
                // 3. COPY IN CSV: HEADER true (quoted comma/quote/multiline/NULL/
                //    empty) + HEADER match via InputStream
                // --------------------------------------------------------------
                String sqlInCsv = "COPY public." + inTable + " (id, v, n) FROM STDIN WITH (FORMAT csv, HEADER true)";
                String csvPayload = "x,y,z\n1,,10\n2,\"\",20\n3,\"\u00e9\",30\n5,\"a,b\"\"c\nd\",50\n";
                long natCsvCount = copyInReader(aNat, sqlInCsv, csvPayload);
                long refCsvCount = copyInReader(aRef, sqlInCsv, csvPayload);
                checkEquals(natCsvCount, 4L, mode + "/in_csv nat count");
                checkEquals(refCsvCount, 4L, mode + "/in_csv ref count");

                String sqlInCsvMatch = "COPY public." + inTable + " (id, v, n) FROM STDIN WITH (FORMAT csv, HEADER match)";
                byte[] csvMatchBytes = "id,v,n\n6,matched,60\n".getBytes(StandardCharsets.UTF_8);
                long natCsvMatch = copyInStream(aNat, sqlInCsvMatch, csvMatchBytes);
                long refCsvMatch = copyInStream(aRef, sqlInCsvMatch, csvMatchBytes);
                checkEquals(natCsvMatch, 1L, mode + "/in_csv_match nat count");
                checkEquals(refCsvMatch, 1L, mode + "/in_csv_match ref count");

                List<List<String>> afterCsvExpected = Arrays.asList(
                    Arrays.asList("1", null, "10"),
                    Arrays.asList("2", "", "20"),
                    Arrays.asList("3", "\u00e9", "30"),
                    Arrays.asList("5", "a,b\"c\nd", "50"),
                    Arrays.asList("6", "matched", "60"),
                    Arrays.asList("90", "base", "7")
                );
                assertInTableEqual(aNat, bNat, aRef, bRef, afterCsvExpected, mode + "/after_in_csv");
                mysqlCheckpoint("after_copy_in_csv_" + mode);
                resetInTableS0(aNat, aRef);
                Map<String, Object> csvDetails = new LinkedHashMap<>();
                csvDetails.put("query_mode", mode);
                csvDetails.put("header_true_rows", natCsvCount);
                csvDetails.put("header_match_rows", natCsvMatch);
                recordScenario(mode + "/copy_in_csv_header_and_match", csvDetails);

                // --------------------------------------------------------------
                // 4. COPY IN binary: 7-byte chunked low-level CopyIn + InputStream
                //    column subset DEFAULT
                // --------------------------------------------------------------
                String sqlInBin = "COPY public." + inTable + " (id, v, n) FROM STDIN WITH (FORMAT binary)";
                byte[] binPayload3 = buildPgCopyBinary(Arrays.asList(
                    Arrays.asList(BinField.int4(1), BinField.text(null), BinField.int4(10)),
                    Arrays.asList(BinField.int4(2), BinField.text(""), BinField.int4(20)),
                    Arrays.asList(BinField.int4(3), BinField.text("\u00e9"), BinField.int4(30))
                ));
                List<byte[]> binChunks7 = splitFixedChunks(binPayload3, 7);
                long natBinCount = copyInChunked(aNat, sqlInBin, binChunks7, 1, 3, true, mode + "/in_bin_nat");
                long refBinCount = copyInChunked(aRef, sqlInBin, binChunks7, 1, 3, true, mode + "/in_bin_ref");
                checkEquals(natBinCount, 3L, mode + "/in_bin nat count");
                checkEquals(refBinCount, 3L, mode + "/in_bin ref count");

                String sqlInBinDef = "COPY public." + inTable + " (id, v) FROM STDIN WITH (FORMAT binary)";
                byte[] binPayloadDef = buildPgCopyBinary(Collections.singletonList(
                    Arrays.asList(BinField.int4(4), BinField.text("h\u00e9llo"))
                ));
                long natBinDef = copyInStream(aNat, sqlInBinDef, binPayloadDef);
                long refBinDef = copyInStream(aRef, sqlInBinDef, binPayloadDef);
                checkEquals(natBinDef, 1L, mode + "/in_bin_def nat count");
                checkEquals(refBinDef, 1L, mode + "/in_bin_def ref count");

                assertInTableEqual(aNat, bNat, aRef, bRef, afterTextExpected, mode + "/after_in_bin");
                mysqlCheckpoint("after_copy_in_binary_" + mode);
                resetInTableS0(aNat, aRef);
                Map<String, Object> binDetails = new LinkedHashMap<>();
                binDetails.put("query_mode", mode);
                binDetails.put("chunked_chunks", binChunks7.size());
                binDetails.put("chunked_rows", natBinCount);
                binDetails.put("default_rows", natBinDef);
                recordScenario(mode + "/copy_in_binary_chunked_and_default", binDetails);

                // --------------------------------------------------------------
                // 5. Zero-row COPY IN across text, csv, csv+HEADER, binary
                // --------------------------------------------------------------
                byte[] emptyBinary = buildPgCopyBinary(Collections.emptyList());
                checkEquals(copyInReader(aNat, sqlInText, ""), 0L, mode + "/zero_text nat");
                checkEquals(copyInReader(aRef, sqlInText, ""), 0L, mode + "/zero_text ref");
                String sqlInCsvNoHdr = "COPY public." + inTable + " (id, v, n) FROM STDIN WITH (FORMAT csv)";
                checkEquals(copyInReader(aNat, sqlInCsvNoHdr, ""), 0L, mode + "/zero_csv nat");
                checkEquals(copyInReader(aRef, sqlInCsvNoHdr, ""), 0L, mode + "/zero_csv ref");
                checkEquals(copyInReader(aNat, sqlInCsv, "id,v,n\n"), 0L, mode + "/zero_csv_hdr nat");
                checkEquals(copyInReader(aRef, sqlInCsv, "id,v,n\n"), 0L, mode + "/zero_csv_hdr ref");
                checkEquals(copyInStream(aNat, sqlInBin, emptyBinary), 0L, mode + "/zero_bin nat");
                checkEquals(copyInStream(aRef, sqlInBin, emptyBinary), 0L, mode + "/zero_bin ref");
                assertInTableEqual(aNat, bNat, aRef, bRef, S0_IN_ROWS, mode + "/zero_in_s0");
                Map<String, Object> zeroInDetails = new LinkedHashMap<>();
                zeroInDetails.put("query_mode", mode);
                zeroInDetails.put("formats", Arrays.asList("text", "csv", "csv_header", "binary"));
                recordScenario(mode + "/copy_in_zero_rows_all_formats", zeroInDetails);

                // --------------------------------------------------------------
                // 6. Explicit transaction (setAutoCommit(false)): ROLLBACK & COMMIT
                //    isolation observed by connection A, fresh-snapshot B, & MySQL
                // --------------------------------------------------------------
                aNat.setAutoCommit(false);
                aRef.setAutoCommit(false);
                try {
                    String rbText = "21\ttx_rb_1\t21\n22\t\\N\t22\n";
                    checkEquals(copyInReader(aNat, sqlInText, rbText), 2L, mode + "/tx_rb nat count");
                    checkEquals(copyInReader(aRef, sqlInText, rbText), 2L, mode + "/tx_rb ref count");
                    checkEquals(txState(aNat), TransactionState.OPEN, mode + "/tx_rb nat OPEN");
                    checkEquals(txState(aRef), TransactionState.OPEN, mode + "/tx_rb ref OPEN");
                    List<List<String>> expectedDuringRb = Arrays.asList(
                        Arrays.asList("21", "tx_rb_1", "21"),
                        Arrays.asList("22", null, "22"),
                        Arrays.asList("90", "base", "7")
                    );
                    checkEquals(queryInTable(aNat), expectedDuringRb, mode + "/tx_rb A/nat sees staged");
                    checkEquals(queryInTable(aRef), expectedDuringRb, mode + "/tx_rb A/ref sees staged");
                    // Independent connection B must STILL see only S0!
                    checkEquals(queryInTable(bNat), S0_IN_ROWS, mode + "/tx_rb B/nat isolated");
                    checkEquals(queryInTable(bRef), S0_IN_ROWS, mode + "/tx_rb B/ref isolated");

                    aNat.rollback();
                    aRef.rollback();
                    checkEquals(txState(aNat), TransactionState.IDLE, mode + "/tx_rb nat IDLE");
                    checkEquals(txState(aRef), TransactionState.IDLE, mode + "/tx_rb ref IDLE");
                    assertInTableEqual(aNat, bNat, aRef, bRef, S0_IN_ROWS, mode + "/after_tx_rb");

                    // Now binary COPY IN inside explicit transaction -> COMMIT
                    byte[] commitBin = buildPgCopyBinary(Arrays.asList(
                        Arrays.asList(BinField.int4(31), BinField.text("tx_commit_1"), BinField.int4(31)),
                        Arrays.asList(BinField.int4(32), BinField.text(null), BinField.int4(32))
                    ));
                    checkEquals(copyInStream(aNat, sqlInBin, commitBin), 2L, mode + "/tx_commit nat count");
                    checkEquals(copyInStream(aRef, sqlInBin, commitBin), 2L, mode + "/tx_commit ref count");
                    checkEquals(txState(aNat), TransactionState.OPEN, mode + "/tx_commit nat OPEN");
                    checkEquals(txState(aRef), TransactionState.OPEN, mode + "/tx_commit ref OPEN");
                    checkEquals(queryInTable(bNat), S0_IN_ROWS, mode + "/tx_commit B/nat before commit");
                    checkEquals(queryInTable(bRef), S0_IN_ROWS, mode + "/tx_commit B/ref before commit");

                    aNat.commit();
                    aRef.commit();
                    checkEquals(txState(aNat), TransactionState.IDLE, mode + "/tx_commit nat IDLE");
                    checkEquals(txState(aRef), TransactionState.IDLE, mode + "/tx_commit ref IDLE");
                } finally {
                    aNat.setAutoCommit(true);
                    aRef.setAutoCommit(true);
                }
                List<List<String>> afterTxCommitExpected = Arrays.asList(
                    Arrays.asList("31", "tx_commit_1", "31"),
                    Arrays.asList("32", null, "32"),
                    Arrays.asList("90", "base", "7")
                );
                assertInTableEqual(aNat, bNat, aRef, bRef, afterTxCommitExpected, mode + "/after_tx_commit");
                mysqlCheckpoint("after_copy_in_tx_commit_" + mode);
                resetInTableS0(aNat, aRef);
                Map<String, Object> txDetails = new LinkedHashMap<>();
                txDetails.put("query_mode", mode);
                txDetails.put("rollback_isolated", true);
                txDetails.put("commit_visible_to_b_and_mysql", true);
                recordScenario(mode + "/copy_in_tx_rollback_and_commit_isolation", txDetails);

                // --------------------------------------------------------------
                // 7. COPY OUT: all 3 formats (text, custom text, CSV, CSV+HEADER+
                //    FORCE_QUOTE, binary streaming), full table, reordered subset,
                //    filtered query, zero-row streams, & tx snapshot visibility
                // --------------------------------------------------------------
                String orderedQ = "SELECT id, v FROM public." + outTable + " ORDER BY id";
                Map<String, Object> outByteSizes = new LinkedHashMap<>();

                // 7a. text via Writer
                String outTextSql = "COPY (" + orderedQ + ") TO STDOUT WITH (FORMAT text)";
                CopyOutResult outTextNat = copyOutWriter(aNat, outTextSql);
                CopyOutResult outTextRef = copyOutWriter(aRef, outTextSql);
                checkEquals(outTextNat.count, 5L, mode + "/out_text nat count");
                checkEquals(outTextRef.count, 5L, mode + "/out_text ref count");
                checkBytesEquals(outTextNat.payload, outTextRef.payload, mode + "/out_text bytes");
                checkEquals(parsePgCopyText(outTextNat.payload, '\t', "\\N"), S0_OUT_ROWS, mode + "/out_text decoded");
                outByteSizes.put("text", outTextNat.payload.length);

                // 7b. custom text delimiter/NULL/encoding via OutputStream
                String outCustomSql = "COPY (" + orderedQ
                    + ") TO STDOUT WITH (FORMAT text, DELIMITER '|', NULL '<nil>', ENCODING 'UTF8')";
                CopyOutResult outCustomNat = copyOutStream(aNat, outCustomSql);
                CopyOutResult outCustomRef = copyOutStream(aRef, outCustomSql);
                checkEquals(outCustomNat.count, 5L, mode + "/out_custom nat count");
                checkEquals(outCustomRef.count, 5L, mode + "/out_custom ref count");
                checkBytesEquals(outCustomNat.payload, outCustomRef.payload, mode + "/out_custom bytes");
                checkEquals(parsePgCopyText(outCustomNat.payload, '|', "<nil>"), S0_OUT_ROWS, mode + "/out_custom decoded");
                outByteSizes.put("text_custom", outCustomNat.payload.length);

                // 7c. CSV default via OutputStream
                String outCsvSql = "COPY (" + orderedQ + ") TO STDOUT WITH (FORMAT csv)";
                CopyOutResult outCsvNat = copyOutStream(aNat, outCsvSql);
                CopyOutResult outCsvRef = copyOutStream(aRef, outCsvSql);
                checkEquals(outCsvNat.count, 5L, mode + "/out_csv nat count");
                checkEquals(outCsvRef.count, 5L, mode + "/out_csv ref count");
                checkBytesEquals(outCsvNat.payload, outCsvRef.payload, mode + "/out_csv bytes");
                checkEquals(parsePgCopyCsv(outCsvNat.payload, false).rows, S0_OUT_ROWS, mode + "/out_csv decoded");
                outByteSizes.put("csv", outCsvNat.payload.length);

                // 7d. CSV HEADER + FORCE_QUOTE (v) via OutputStream
                String outCsvHdrSql = "COPY (" + orderedQ + ") TO STDOUT WITH (FORMAT csv, HEADER true, FORCE_QUOTE (v))";
                CopyOutResult outCsvHdrNat = copyOutStream(aNat, outCsvHdrSql);
                CopyOutResult outCsvHdrRef = copyOutStream(aRef, outCsvHdrSql);
                checkEquals(outCsvHdrNat.count, 5L, mode + "/out_csv_hdr nat count");
                checkEquals(outCsvHdrRef.count, 5L, mode + "/out_csv_hdr ref count");
                checkBytesEquals(outCsvHdrNat.payload, outCsvHdrRef.payload, mode + "/out_csv_hdr bytes");
                CsvDecoded csvHdrDec = parsePgCopyCsv(outCsvHdrNat.payload, true);
                checkEquals(csvHdrDec.header, Arrays.asList("id", "v"), mode + "/out_csv_hdr header");
                checkEquals(csvHdrDec.rows, S0_OUT_ROWS, mode + "/out_csv_hdr rows");
                outByteSizes.put("csv_header_force_quote", outCsvHdrNat.payload.length);

                // 7e. Binary via low-level streaming CopyOut
                String outBinSql = "COPY (" + orderedQ + ") TO STDOUT WITH (FORMAT binary)";
                CopyOutResult outBinNat = copyOutLowLevel(aNat, outBinSql, 1, 2, mode + "/out_bin_nat");
                CopyOutResult outBinRef = copyOutLowLevel(aRef, outBinSql, 1, 2, mode + "/out_bin_ref");
                checkEquals(outBinNat.count, 5L, mode + "/out_bin nat count");
                checkEquals(outBinRef.count, 5L, mode + "/out_bin ref count");
                checkBytesEquals(outBinNat.payload, outBinRef.payload, mode + "/out_bin bytes");
                checkEquals(
                    parsePgCopyBinary(outBinNat.payload, Arrays.asList("int4", "text")),
                    S0_OUT_ROWS,
                    mode + "/out_bin decoded"
                );
                outByteSizes.put("binary", outBinNat.payload.length);

                // 7f. Full table & reordered column subset (v, id) across all 3 formats
                List<List<String>> expectedReordered = new ArrayList<>();
                for (List<String> row : S0_OUT_ROWS) {
                    expectedReordered.add(Arrays.asList(row.get(1), row.get(0)));
                }
                List<List<String>> sortedS0Out = sortRows(S0_OUT_ROWS);
                List<List<String>> sortedReordered = sortRows(expectedReordered);

                for (String fmt : new String[] { "text", "csv", "binary" }) {
                    int expFmt = "binary".equals(fmt) ? 1 : 0;
                    String fullSql = "COPY public." + outTable + " TO STDOUT WITH (FORMAT " + fmt + ")";
                    CopyOutResult fNat = copyOutLowLevel(aNat, fullSql, expFmt, 2, mode + "/full_" + fmt + "_nat");
                    CopyOutResult fRef = copyOutLowLevel(aRef, fullSql, expFmt, 2, mode + "/full_" + fmt + "_ref");
                    checkEquals(fNat.count, 5L, mode + "/full_" + fmt + " nat count");
                    checkEquals(fRef.count, 5L, mode + "/full_" + fmt + " ref count");
                    List<List<String>> decNat = decodeOutByFormat(fmt, fNat.payload, Arrays.asList("int4", "text"));
                    List<List<String>> decRef = decodeOutByFormat(fmt, fRef.payload, Arrays.asList("int4", "text"));
                    checkEquals(sortRows(decNat), sortedS0Out, mode + "/full_" + fmt + " nat multiset");
                    checkEquals(sortRows(decRef), sortedS0Out, mode + "/full_" + fmt + " ref multiset");

                    String reordSql = "COPY public." + outTable + " (v, id) TO STDOUT WITH (FORMAT " + fmt + ")";
                    CopyOutResult rNat = copyOutLowLevel(aNat, reordSql, expFmt, 2, mode + "/reord_" + fmt + "_nat");
                    CopyOutResult rRef = copyOutLowLevel(aRef, reordSql, expFmt, 2, mode + "/reord_" + fmt + "_ref");
                    checkEquals(rNat.count, 5L, mode + "/reord_" + fmt + " nat count");
                    checkEquals(rRef.count, 5L, mode + "/reord_" + fmt + " ref count");
                    List<List<String>> rDecNat = decodeOutByFormat(fmt, rNat.payload, Arrays.asList("text", "int4"));
                    List<List<String>> rDecRef = decodeOutByFormat(fmt, rRef.payload, Arrays.asList("text", "int4"));
                    checkEquals(sortRows(rDecNat), sortedReordered, mode + "/reord_" + fmt + " nat multiset");
                    checkEquals(sortRows(rDecRef), sortedReordered, mode + "/reord_" + fmt + " ref multiset");
                }

                // 7g. Filtered query (COPY 4)
                String filteredSql = "COPY (SELECT id, v FROM public." + outTable
                    + " WHERE id > 1 ORDER BY id) TO STDOUT WITH (FORMAT text)";
                CopyOutResult filtNat = copyOutStream(aNat, filteredSql);
                CopyOutResult filtRef = copyOutStream(aRef, filteredSql);
                checkEquals(filtNat.count, 4L, mode + "/filtered nat count");
                checkEquals(filtRef.count, 4L, mode + "/filtered ref count");
                checkBytesEquals(filtNat.payload, filtRef.payload, mode + "/filtered bytes");
                checkEquals(
                    parsePgCopyText(filtNat.payload, '\t', "\\N"),
                    S0_OUT_ROWS.subList(1, S0_OUT_ROWS.size()),
                    mode + "/filtered decoded"
                );

                // 7h. Zero-row COPY OUT across text, csv, csv+HEADER, binary
                String emptyQ = "SELECT id, v FROM public." + outTable + " WHERE id < 0";
                String[][] zeroOutCases = new String[][] {
                    { "text", "COPY (" + emptyQ + ") TO STDOUT WITH (FORMAT text)" },
                    { "csv", "COPY (" + emptyQ + ") TO STDOUT WITH (FORMAT csv)" },
                    { "csv_header", "COPY (" + emptyQ + ") TO STDOUT WITH (FORMAT csv, HEADER true)" },
                    { "binary", "COPY (" + emptyQ + ") TO STDOUT WITH (FORMAT binary)" }
                };
                for (String[] zc : zeroOutCases) {
                    String zLabel = zc[0];
                    String zSql = zc[1];
                    CopyOutResult zn = copyOutStream(aNat, zSql);
                    CopyOutResult zr = copyOutStream(aRef, zSql);
                    checkEquals(zn.count, 0L, mode + "/zero_out_" + zLabel + " nat count");
                    checkEquals(zr.count, 0L, mode + "/zero_out_" + zLabel + " ref count");
                    checkBytesEquals(zn.payload, zr.payload, mode + "/zero_out_" + zLabel + " bytes");
                    if ("text".equals(zLabel) || "csv".equals(zLabel)) {
                        checkEquals(zn.payload.length, 0, mode + "/zero_out_" + zLabel + " empty");
                    } else if ("csv_header".equals(zLabel)) {
                        checkEquals(new String(zn.payload, StandardCharsets.UTF_8), "id,v\n", mode + "/zero_out_csv_hdr");
                    } else {
                        checkBytesEquals(zn.payload, emptyBinary, mode + "/zero_out_binary header+trailer");
                    }
                }

                // 7i. Transactional snapshot visibility on COPY OUT
                aNat.setAutoCommit(false);
                aRef.setAutoCommit(false);
                try {
                    execDdlOrDml(aNat, "UPDATE public." + outTable + " SET v = 'jdbc_tx_only_a' WHERE id = 2");
                    execDdlOrDml(aRef, "UPDATE public." + outTable + " SET v = 'jdbc_tx_only_a' WHERE id = 2");
                    CopyOutResult txANat = copyOutStream(aNat, outTextSql);
                    CopyOutResult txARef = copyOutStream(aRef, outTextSql);
                    checkEquals(txANat.count, 5L, mode + "/out_tx_a nat count");
                    checkEquals(txARef.count, 5L, mode + "/out_tx_a ref count");
                    checkBytesEquals(txANat.payload, txARef.payload, mode + "/out_tx_a bytes");
                    check(
                        new String(txANat.payload, StandardCharsets.UTF_8).contains("jdbc_tx_only_a"),
                        mode + "/out_tx_a must see own UPDATE"
                    );
                    checkEquals(txState(aNat), TransactionState.OPEN, mode + "/out_tx_a nat OPEN");
                    checkEquals(txState(aRef), TransactionState.OPEN, mode + "/out_tx_a ref OPEN");

                    CopyOutResult txBNat = copyOutStream(bNat, outTextSql);
                    CopyOutResult txBRef = copyOutStream(bRef, outTextSql);
                    checkEquals(txBNat.count, 5L, mode + "/out_tx_b nat count");
                    checkEquals(txBRef.count, 5L, mode + "/out_tx_b ref count");
                    checkBytesEquals(txBNat.payload, txBRef.payload, mode + "/out_tx_b bytes");
                    check(
                        !new String(txBNat.payload, StandardCharsets.UTF_8).contains("jdbc_tx_only_a"),
                        mode + "/out_tx_b must NOT see A's uncommitted UPDATE"
                    );

                    aNat.rollback();
                    aRef.rollback();
                } finally {
                    aNat.setAutoCommit(true);
                    aRef.setAutoCommit(true);
                }
                assertOutTableS0(bNat, bRef, mode + "/after_out_tx_rb");
                mysqlCheckpoint("after_copy_out_" + mode);
                Map<String, Object> outDetails = new LinkedHashMap<>();
                outDetails.put("query_mode", mode);
                outDetails.put("ordered_byte_sizes", outByteSizes);
                outDetails.put("filtered_bytes", filtNat.payload.length);
                outDetails.put("snapshot_isolation_verified", true);
                recordScenario(mode + "/copy_out_all_formats_table_columns_query_and_zero", outDetails);

                // --------------------------------------------------------------
                // 8. Bidirectional COPY OUT -> COPY IN roundtrip across all 3
                //    formats using CopyManager
                // --------------------------------------------------------------
                for (String fmt : new String[] { "text", "csv", "binary" }) {
                    String rtOutSql = "COPY (" + orderedQ + ") TO STDOUT WITH (FORMAT " + fmt + ")";
                    String rtInSql = "COPY public." + mirrorTable + " (id, v) FROM STDIN WITH (FORMAT " + fmt + ")";
                    CopyOutResult oNat = copyOutStream(aNat, rtOutSql);
                    CopyOutResult oRef = copyOutStream(aRef, rtOutSql);
                    checkEquals(oNat.count, 5L, mode + "/rt_out_" + fmt + " nat count");
                    checkEquals(oRef.count, 5L, mode + "/rt_out_" + fmt + " ref count");
                    checkBytesEquals(oNat.payload, oRef.payload, mode + "/rt_out_" + fmt + " bytes");

                    long iNat = copyInStream(aNat, rtInSql, oNat.payload);
                    long iRef = copyInStream(aRef, rtInSql, oRef.payload);
                    checkEquals(iNat, 5L, mode + "/rt_in_" + fmt + " nat count");
                    checkEquals(iRef, 5L, mode + "/rt_in_" + fmt + " ref count");

                    checkEquals(queryMirrorTable(aNat), S0_OUT_ROWS, mode + "/rt_" + fmt + " A/nat mirror");
                    checkEquals(queryMirrorTable(bNat), S0_OUT_ROWS, mode + "/rt_" + fmt + " B/nat mirror");
                    checkEquals(queryMirrorTable(aRef), S0_OUT_ROWS, mode + "/rt_" + fmt + " A/ref mirror");
                    checkEquals(queryMirrorTable(bRef), S0_OUT_ROWS, mode + "/rt_" + fmt + " B/ref mirror");
                    execDdlOrDml(aNat, "DELETE FROM public." + mirrorTable);
                    execDdlOrDml(aRef, "DELETE FROM public." + mirrorTable);
                }
                Map<String, Object> rtDetails = new LinkedHashMap<>();
                rtDetails.put("query_mode", mode);
                rtDetails.put("formats", Arrays.asList("text", "csv", "binary"));
                recordScenario(mode + "/copy_roundtrip_out_to_in_all_formats", rtDetails);

                // --------------------------------------------------------------
                // 9. Explicit CopyIn.cancelCopy() (autocommit & explicit tx) +
                //    mid-stream InputStream IOException recovery
                // --------------------------------------------------------------
                runCancelCopyIn(aNat, sqlInText, false, mode + "/cancel_auto_nat");
                runCancelCopyIn(aRef, sqlInText, false, mode + "/cancel_auto_ref");
                assertInTableEqual(aNat, bNat, aRef, bRef, S0_IN_ROWS, mode + "/after_cancel_auto");
                assertSelectOne(aNat, mode + "/after_cancel_auto_nat");
                assertSelectOne(aRef, mode + "/after_cancel_auto_ref");

                runCancelCopyIn(aNat, sqlInText, true, mode + "/cancel_tx_nat");
                runCancelCopyIn(aRef, sqlInText, true, mode + "/cancel_tx_ref");
                assertInTableEqual(aNat, bNat, aRef, bRef, S0_IN_ROWS, mode + "/after_cancel_tx");
                assertSelectOne(aNat, mode + "/after_cancel_tx_nat");
                assertSelectOne(aRef, mode + "/after_cancel_tx_ref");

                runFailingInputStreamCopyIn(aNat, sqlInText, mode + "/io_err_nat");
                runFailingInputStreamCopyIn(aRef, sqlInText, mode + "/io_err_ref");
                assertInTableEqual(aNat, bNat, aRef, bRef, S0_IN_ROWS, mode + "/after_io_err");
                assertSelectOne(aNat, mode + "/after_io_err_nat");
                assertSelectOne(aRef, mode + "/after_io_err_ref");

                Map<String, Object> cancelDetails = new LinkedHashMap<>();
                cancelDetails.put("query_mode", mode);
                cancelDetails.put("cancel_copy_auto_recovered", true);
                cancelDetails.put("cancel_copy_tx_25P02_and_rollback", true);
                cancelDetails.put("io_exception_abort_recovered", true);
                recordScenario(mode + "/copy_in_cancel_and_io_error_recovery", cancelDetails);

                // --------------------------------------------------------------
                // 10. COPY IN data, constraint, & format errors (each preceded by
                //     a valid prefix row -> zero partial commit + exact SQLSTATE
                //     match with PG18 + clean connection recovery)
                // --------------------------------------------------------------
                byte[] validBinRow = buildSingleValidBinRow(50, "prefix", 50);
                byte[] badBinColCount = buildBadBinColCount(validBinRow);
                byte[] badBinIntLen = buildBadBinInt4Len(validBinRow);

                List<ErrorCase> errCases = Arrays.asList(
                    new ErrorCase("bad_int_text_auto", sqlInText,
                        Arrays.asList(
                            "50\tprefix\t50\n".getBytes(StandardCharsets.UTF_8),
                            "not_int\tbad\t10\n".getBytes(StandardCharsets.UTF_8),
                            "51\tafter_bad\t51\n".getBytes(StandardCharsets.UTF_8)
                        ), "22P02", false, 0, 3),
                    new ErrorCase("bad_int_text_tx", sqlInText,
                        Arrays.asList(
                            "50\tprefix\t50\n".getBytes(StandardCharsets.UTF_8),
                            "not_int\tbad\t10\n".getBytes(StandardCharsets.UTF_8)
                        ), "22P02", true, 0, 3),
                    new ErrorCase("bad_int_csv", sqlInCsvNoHdr,
                        Collections.singletonList("50,prefix,50\nbad_int,x,10\n".getBytes(StandardCharsets.UTF_8)),
                        "22P02", false, 0, 3),
                    new ErrorCase("dup_pk", sqlInText,
                        Collections.singletonList("50\tprefix\t50\n90\tdup\t10\n".getBytes(StandardCharsets.UTF_8)),
                        "23505", false, 0, 3),
                    new ErrorCase("not_null", sqlInText,
                        Collections.singletonList("50\tprefix\t50\n51\tbad_null\t\\N\n".getBytes(StandardCharsets.UTF_8)),
                        "23502", false, 0, 3),
                    new ErrorCase("check_violation", sqlInText,
                        Collections.singletonList("50\tprefix\t50\n51\tbad_chk\t-1\n".getBytes(StandardCharsets.UTF_8)),
                        "23514", false, 0, 3),
                    new ErrorCase("text_too_few_cols", sqlInText,
                        Collections.singletonList("50\tprefix\t50\n51\tonly_two\n".getBytes(StandardCharsets.UTF_8)),
                        "22P04", false, 0, 3),
                    new ErrorCase("text_too_many_cols", sqlInText,
                        Collections.singletonList("50\tprefix\t50\n51\ta\t10\tbonus\n".getBytes(StandardCharsets.UTF_8)),
                        "22P04", false, 0, 3),
                    new ErrorCase("csv_unclosed_quote", sqlInCsvNoHdr,
                        Collections.singletonList("50,prefix,50\n51,\"unclosed,10\n".getBytes(StandardCharsets.UTF_8)),
                        "22P04", false, 0, 3),
                    new ErrorCase("bin_bad_signature", sqlInBin,
                        Collections.singletonList("BADSIGNATUR1234567890".getBytes(StandardCharsets.UTF_8)),
                        "22P04", false, 1, 3),
                    new ErrorCase("bin_truncated_header", sqlInBin,
                        Collections.singletonList(new byte[] { 'P', 'G', 'C', 'O', 'P', 'Y', '\n', (byte) 0xff }),
                        "22P04", false, 1, 3),
                    new ErrorCase("bin_wrong_colcount", sqlInBin,
                        Collections.singletonList(badBinColCount),
                        "22P04", false, 1, 3),
                    new ErrorCase("bin_bad_int4_len", sqlInBin,
                        Collections.singletonList(badBinIntLen),
                        "22P03", false, 1, 3)
                );

                Map<String, Object> recordedErrorStates = new LinkedHashMap<>();
                for (ErrorCase ec : errCases) {
                    String natState = expectCopyInError(aNat, ec, mode + "/err_" + ec.label + "_nat");
                    String refState = expectCopyInError(aRef, ec, mode + "/err_" + ec.label + "_ref");
                    checkEquals(natState, ec.expectedSqlState, mode + "/err_" + ec.label + " nat SQLSTATE");
                    checkEquals(refState, ec.expectedSqlState, mode + "/err_" + ec.label + " ref SQLSTATE");
                    recordedErrorStates.put(ec.label, natState);

                    assertInTableEqual(aNat, bNat, aRef, bRef, S0_IN_ROWS, mode + "/err_" + ec.label + "_s0");
                    assertSelectOne(aNat, mode + "/err_" + ec.label + "_nat");
                    assertSelectOne(aRef, mode + "/err_" + ec.label + "_ref");
                }

                // Fresh valid COPY IN on the SAME recovered connection A
                checkEquals(copyInReader(aNat, sqlInText, "60\trecovered\t60\n"), 1L, mode + "/recovered_copy nat");
                checkEquals(copyInReader(aRef, sqlInText, "60\trecovered\t60\n"), 1L, mode + "/recovered_copy ref");
                List<List<String>> afterRecovered = Arrays.asList(
                    Arrays.asList("60", "recovered", "60"),
                    Arrays.asList("90", "base", "7")
                );
                assertInTableEqual(aNat, bNat, aRef, bRef, afterRecovered, mode + "/after_recovered_copy");
                resetInTableS0(aNat, aRef);

                Map<String, Object> errDetails = new LinkedHashMap<>();
                errDetails.put("query_mode", mode);
                errDetails.put("error_sqlstates", recordedErrorStates);
                errDetails.put("recovered_copy_ok", true);
                recordScenario(mode + "/copy_in_data_constraint_and_format_errors_with_recovery", errDetails);

                // --------------------------------------------------------------
                // 11. Pre-response differential errors & AsterSQL security bounds
                // --------------------------------------------------------------
                String[][] preDiffCases = new String[][] {
                    { "unknown_table_in", "in", "COPY public.no_such_copy_tbl_30 FROM STDIN", "42P01" },
                    { "unknown_table_out", "out", "COPY public.no_such_copy_tbl_30 TO STDOUT", "42P01" },
                    { "unknown_col_in", "in", "COPY public." + inTable + " (no_such_col) FROM STDIN", "42703" },
                    { "unknown_col_out", "out", "COPY public." + outTable + " (no_such_col) TO STDOUT", "42703" },
                    { "div_zero_out", "out", "COPY (SELECT 1::int4 / 0::int4) TO STDOUT", "22012" }
                };
                Map<String, Object> preStates = new LinkedHashMap<>();
                for (String[] pc : preDiffCases) {
                    String pLabel = pc[0];
                    boolean isIn = "in".equals(pc[1]);
                    String pSql = pc[2];
                    String expState = pc[3];
                    String ns = expectPreCopyError(aNat, pSql, isIn, mode + "/pre_" + pLabel + "_nat");
                    String rs = expectPreCopyError(aRef, pSql, isIn, mode + "/pre_" + pLabel + "_ref");
                    checkEquals(ns, expState, mode + "/pre_" + pLabel + " nat SQLSTATE");
                    checkEquals(rs, expState, mode + "/pre_" + pLabel + " ref SQLSTATE");
                    preStates.put(pLabel, ns);
                    assertSelectOne(aNat, mode + "/pre_" + pLabel + "_nat");
                    assertSelectOne(aRef, mode + "/pre_" + pLabel + "_ref");
                }

                // AsterSQL-only capability rejection boundaries (never run on reference superuser)
                Path forbiddenFile = Path.of("/tmp/astersql_pg_copy_30_forbidden_" + ProcessHandle.current().pid() + ".txt");
                check(!Files.exists(forbiddenFile), "forbidden file unexpectedly exists before test");
                String[][] asterBoundaries = new String[][] {
                    { "file_out", "out", "COPY public." + outTable + " TO '" + forbiddenFile + "'" },
                    { "program_out", "out", "COPY public." + outTable + " TO PROGRAM 'true'" },
                    { "file_in", "in", "COPY public." + inTable + " FROM '" + forbiddenFile + "'" },
                    { "program_in", "in", "COPY public." + inTable + " FROM PROGRAM 'true'" },
                    { "where_in", "in", "COPY public." + inTable + " FROM STDIN WHERE id > 0" }
                };
                Map<String, Object> boundaryStates = new LinkedHashMap<>();
                for (String[] bc : asterBoundaries) {
                    String bLabel = bc[0];
                    boolean isIn = "in".equals(bc[1]);
                    String bSql = bc[2];
                    String ns = expectPreCopyError(aNat, bSql, isIn, mode + "/bound_" + bLabel + "_nat");
                    checkEquals(ns, "0A000", mode + "/bound_" + bLabel + " SQLSTATE");
                    boundaryStates.put(bLabel, ns);
                    assertSelectOne(aNat, mode + "/bound_" + bLabel + "_nat");
                }
                check(!Files.exists(forbiddenFile), "forbidden COPY TO file was created!");
                assertOutTableS0(bNat, bRef, mode + "/after_errors_out_s0");
                mysqlCheckpoint("after_copy_errors_" + mode);

                Map<String, Object> preDetails = new LinkedHashMap<>();
                preDetails.put("query_mode", mode);
                preDetails.put("differential_pre_errors", preStates);
                preDetails.put("astersql_boundaries", boundaryStates);
                recordScenario(mode + "/copy_pre_response_and_security_rejections", preDetails);

                // --------------------------------------------------------------
                // 12. Fresh connection A2 after closing A
                // --------------------------------------------------------------
                safeDropAndClose(aNat, false);
                aNat = null;
                safeDropAndClose(aRef, false);
                aRef = null;

                Connection a2Nat = null;
                Connection a2Ref = null;
                try {
                    a2Nat = connectNative(mode);
                    a2Ref = connectReference(mode);

                    CopyOutResult a2OutNat = copyOutLowLevel(a2Nat, outBinSql, 1, 2, mode + "/a2_out_nat");
                    CopyOutResult a2OutRef = copyOutLowLevel(a2Ref, outBinSql, 1, 2, mode + "/a2_out_ref");
                    checkEquals(a2OutNat.count, 5L, mode + "/a2_out nat count");
                    checkEquals(a2OutRef.count, 5L, mode + "/a2_out ref count");
                    checkBytesEquals(a2OutNat.payload, a2OutRef.payload, mode + "/a2_out bytes");

                    checkEquals(copyInReader(a2Nat, sqlInText, "61\tfrom_a2\t61\n"), 1L, mode + "/a2_in nat");
                    checkEquals(copyInReader(a2Ref, sqlInText, "61\tfrom_a2\t61\n"), 1L, mode + "/a2_in ref");
                    List<List<String>> expectedA2 = Arrays.asList(
                        Arrays.asList("61", "from_a2", "61"),
                        Arrays.asList("90", "base", "7")
                    );
                    assertInTableEqual(a2Nat, bNat, a2Ref, bRef, expectedA2, mode + "/after_a2_in");
                    resetInTableS0(a2Nat, a2Ref);
                } finally {
                    safeDropAndClose(a2Nat, true);
                    safeDropAndClose(a2Ref, true);
                    tablesDropped = true;
                }

                Map<String, Object> a2Details = new LinkedHashMap<>();
                a2Details.put("query_mode", mode);
                a2Details.put("a2_copy_out_and_in_ok", true);
                recordScenario(mode + "/fresh_connection_a2_after_close_and_reuse", a2Details);
            } finally {
                safeDropAndClose(aNat, false);
                safeDropAndClose(aRef, false);
                safeDropAndClose(bNat, !tablesDropped);
                safeDropAndClose(bRef, !tablesDropped);
            }
        }

        void runCancelCopyIn(Connection c, String sql, boolean inTx, String label) throws SQLException {
            if (inTx) {
                c.setAutoCommit(false);
            }
            try {
                copyInCalls++;
                CopyIn cp = copyManager(c).copyIn(sql);
                byte[] prefix = "50\tcancel_prefix\t50\n".getBytes(StandardCharsets.UTF_8);
                cp.writeToCopy(prefix, 0, prefix.length);
                cp.flushCopy();
                try {
                    cp.cancelCopy();
                } catch (SQLException e) {
                    // Some pgjdbc configurations rethrow 57014 from cancelCopy; accept 57014 only.
                    checkEquals(e.getSQLState(), "57014", label + " cancelCopy SQLSTATE");
                }
                check(!cp.isActive(), label + " copyIn inactive after cancelCopy");
                if (inTx) {
                    checkEquals(txState(c), TransactionState.FAILED, label + " tx FAILED after cancelCopy");
                    try {
                        queryScalar(c, "SELECT 1::int4");
                        throw new AssertionError(label + " expected 25P02 in aborted transaction");
                    } catch (SQLException aborted) {
                        checkEquals(aborted.getSQLState(), "25P02", label + " aborted tx SQLSTATE");
                    }
                    c.rollback();
                    checkEquals(txState(c), TransactionState.IDLE, label + " tx IDLE after rollback");
                } else {
                    checkEquals(txState(c), TransactionState.IDLE, label + " tx IDLE after cancelCopy");
                }
            } finally {
                if (inTx) {
                    try {
                        if (txState(c) != TransactionState.IDLE) {
                            c.rollback();
                        }
                    } finally {
                        c.setAutoCommit(true);
                    }
                }
            }
        }

        void runFailingInputStreamCopyIn(Connection c, String sql, String label) throws SQLException {
            copyInCalls++;
            final byte[] prefix = "50\tio_prefix\t50\n".getBytes(StandardCharsets.UTF_8);
            InputStream failing = new InputStream() {
                int step = 0;

                @Override
                public int read() throws IOException {
                    byte[] b = new byte[1];
                    int n = read(b, 0, 1);
                    return n < 0 ? -1 : (b[0] & 0xff);
                }

                @Override
                public int read(byte[] b, int off, int len) throws IOException {
                    if (step == 0) {
                        step = 1;
                        int count = Math.min(len, prefix.length);
                        System.arraycopy(prefix, 0, b, off, count);
                        return count;
                    }
                    throw new IOException("simulated client input stream failure");
                }
            };
            boolean caughtIo = false;
            try {
                copyManager(c).copyIn(sql, failing);
            } catch (IOException expected) {
                caughtIo = true;
            }
            check(caughtIo, label + " expected IOException from failing InputStream");
            checkEquals(txState(c), TransactionState.IDLE, label + " tx IDLE after IOException abort");
        }

        static final class ErrorCase {
            final String label;
            final String sql;
            final List<byte[]> chunks;
            final String expectedSqlState;
            final boolean inTx;
            final int format;
            final int fieldCount;

            ErrorCase(
                String label,
                String sql,
                List<byte[]> chunks,
                String expectedSqlState,
                boolean inTx,
                int format,
                int fieldCount
            ) {
                this.label = label;
                this.sql = sql;
                this.chunks = chunks;
                this.expectedSqlState = expectedSqlState;
                this.inTx = inTx;
                this.format = format;
                this.fieldCount = fieldCount;
            }
        }

        String expectCopyInError(Connection c, ErrorCase ec, String label) throws SQLException {
            if (ec.inTx) {
                c.setAutoCommit(false);
            }
            String observedSqlState = null;
            try {
                copyInCalls++;
                CopyIn cp = copyManager(c).copyIn(ec.sql);
                try {
                    checkEquals(cp.getFormat(), ec.format, label + " format");
                    checkEquals(cp.getFieldCount(), ec.fieldCount, label + " fieldCount");
                    for (int i = 0; i < ec.chunks.size(); i++) {
                        byte[] chunk = ec.chunks.get(i);
                        cp.writeToCopy(chunk, 0, chunk.length);
                        if (i == 0 && ec.chunks.size() > 1) {
                            cp.flushCopy();
                        }
                    }
                    cp.endCopy();
                    throw new AssertionError(label + " unexpectedly succeeded; expected " + ec.expectedSqlState);
                } catch (SQLException e) {
                    observedSqlState = e.getSQLState();
                } finally {
                    if (cp.isActive()) {
                        try {
                            cp.cancelCopy();
                        } catch (SQLException ignored) {
                            // already errored
                        }
                    }
                }
                if (ec.inTx) {
                    checkEquals(txState(c), TransactionState.FAILED, label + " tx FAILED");
                    try {
                        queryScalar(c, "SELECT 1::int4");
                        throw new AssertionError(label + " expected 25P02 in aborted tx");
                    } catch (SQLException aborted) {
                        checkEquals(aborted.getSQLState(), "25P02", label + " aborted 25P02");
                    }
                    c.rollback();
                    checkEquals(txState(c), TransactionState.IDLE, label + " tx IDLE after rollback");
                } else {
                    checkEquals(txState(c), TransactionState.IDLE, label + " tx IDLE after error");
                }
                return observedSqlState;
            } finally {
                if (ec.inTx) {
                    try {
                        if (txState(c) != TransactionState.IDLE) {
                            c.rollback();
                        }
                    } finally {
                        c.setAutoCommit(true);
                    }
                }
            }
        }

        String expectPreCopyError(Connection c, String sql, boolean isIn, String label) throws SQLException {
            try {
                if (isIn) {
                    copyInCalls++;
                    CopyIn cp = copyManager(c).copyIn(sql);
                    if (cp.isActive()) {
                        cp.cancelCopy();
                    }
                } else {
                    copyOutCalls++;
                    ByteArrayOutputStream baos = new ByteArrayOutputStream();
                    copyManager(c).copyOut(sql, baos);
                }
                throw new AssertionError(label + " unexpectedly succeeded");
            } catch (IOException ioe) {
                throw new AssertionError(label + " unexpected IOException: " + ioe, ioe);
            } catch (SQLException e) {
                checkEquals(txState(c), TransactionState.IDLE, label + " tx IDLE after pre-error");
                return e.getSQLState();
            }
        }

        List<List<String>> decodeOutByFormat(String fmt, byte[] payload, List<String> binKinds) {
            if ("text".equals(fmt)) {
                return parsePgCopyText(payload, '\t', "\\N");
            }
            if ("csv".equals(fmt)) {
                return parsePgCopyCsv(payload, false).rows;
            }
            if ("binary".equals(fmt)) {
                return parsePgCopyBinary(payload, binKinds);
            }
            throw new IllegalArgumentException("unknown format: " + fmt);
        }

        void runAll() throws Exception {
            wire.install();
            Files.createDirectories(evidenceDir);

            Map<String, Object> versions;
            try (Connection nat = connectNative("extended"); Connection ref = connectReference("extended")) {
                versions = collectVersions(nat, ref);
            }

            for (String mode : QUERY_MODES) {
                runMode(mode);
            }

            Set<String> uniqueIds = new LinkedHashSet<>();
            for (Map<String, Object> sc : scenarios) {
                uniqueIds.add(String.valueOf(sc.get("id")));
            }
            checkEquals(uniqueIds.size(), scenarios.size(), "duplicate scenario id detected");
            check(cleanupErrors.isEmpty(), "cleanup errors encountered: " + cleanupErrors);
            check(copyInCalls > 0, "expected real CopyManager.copyIn calls > 0");
            check(copyOutCalls > 0, "expected real CopyManager.copyOut calls > 0");

            Map<String, Object> copyCalls = new LinkedHashMap<>();
            copyCalls.put("copy_in_count", copyInCalls);
            copyCalls.put("copy_out_count", copyOutCalls);

            Map<String, Object> summary = new LinkedHashMap<>();
            summary.put("task", "pg_copy_30");
            summary.put("passed", scenarios.size());
            summary.put("unique", uniqueIds.size());
            summary.put("query_modes", Arrays.asList(QUERY_MODES));
            summary.put("checkpoints", checkpoints);
            summary.put("versions", versions);
            summary.put("copy_manager_calls", copyCalls);
            summary.put("wire_trace_counts", wire.snapshot());
            summary.put("cleanup_errors", cleanupErrors);

            Files.writeString(
                evidenceDir.resolve("summary.json"),
                toJson(summary, redactions),
                StandardCharsets.UTF_8
            );
            Files.writeString(
                evidenceDir.resolve("scenarios.json"),
                toJson(scenarios, redactions),
                StandardCharsets.UTF_8
            );

            System.out.println(
                "PgCopyProbe PASSED scenarios=" + scenarios.size()
                    + " driver=" + versions.get("jdbc_driver_version")
                    + " java=" + versions.get("java_version")
                    + " ref_pg=" + versions.get("reference_server_version")
                    + " copy_in=" + copyInCalls
                    + " copy_out=" + copyOutCalls
            );
        }
    }

    static List<byte[]> splitFixedChunks(byte[] data, int chunkSize) {
        List<byte[]> chunks = new ArrayList<>();
        for (int off = 0; off < data.length; off += chunkSize) {
            int end = Math.min(data.length, off + chunkSize);
            chunks.add(Arrays.copyOfRange(data, off, end));
        }
        return chunks;
    }

    static byte[] buildSingleValidBinRow(int id, String v, int n) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        DataOutputStream dos = new DataOutputStream(out);
        dos.writeShort(3);
        dos.writeInt(4);
        dos.writeInt(id);
        byte[] vb = v.getBytes(StandardCharsets.UTF_8);
        dos.writeInt(vb.length);
        dos.write(vb);
        dos.writeInt(4);
        dos.writeInt(n);
        dos.flush();
        return out.toByteArray();
    }

    static byte[] buildBadBinColCount(byte[] validRow) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        DataOutputStream dos = new DataOutputStream(out);
        dos.write(PGCOPY_HEADER);
        dos.write(validRow);
        dos.writeShort(2); // wrong column count (expected 3)
        dos.writeInt(4);
        dos.writeInt(51);
        dos.writeInt(1);
        dos.write('x');
        dos.write(PGCOPY_TRAILER);
        dos.flush();
        return out.toByteArray();
    }

    static byte[] buildBadBinInt4Len(byte[] validRow) throws IOException {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        DataOutputStream dos = new DataOutputStream(out);
        dos.write(PGCOPY_HEADER);
        dos.write(validRow);
        dos.writeShort(3);
        dos.writeInt(2); // invalid int4 length (must be 4)
        dos.write(new byte[] { 0x00, 0x01 });
        dos.writeInt(1);
        dos.write('x');
        dos.writeInt(4);
        dos.writeInt(51);
        dos.write(PGCOPY_TRAILER);
        dos.flush();
        return out.toByteArray();
    }

    // -------------------------------------------------------------------------
    // Offline --self-test (verifies real pgjdbc CopyManager class loading & codecs)
    // -------------------------------------------------------------------------

    static void runSelfTest() throws Exception {
        // 1. Verify real PostgreSQL JDBC driver and CopyManager API are present on classpath.
        org.postgresql.Driver drv = new org.postgresql.Driver();
        check(drv.getMajorVersion() >= 42, "expected PostgreSQL JDBC driver >= 42, got " + drv.getMajorVersion());
        check(CopyManager.class.getMethod("copyIn", String.class, Reader.class) != null, "CopyManager.copyIn(Reader)");
        check(CopyManager.class.getMethod("copyIn", String.class, InputStream.class) != null, "CopyManager.copyIn(InputStream)");
        check(CopyManager.class.getMethod("copyIn", String.class) != null, "CopyManager.copyIn(String)");
        check(CopyManager.class.getMethod("copyOut", String.class, Writer.class) != null, "CopyManager.copyOut(Writer)");
        check(CopyManager.class.getMethod("copyOut", String.class, OutputStream.class) != null, "CopyManager.copyOut(OutputStream)");
        check(CopyManager.class.getMethod("copyOut", String.class) != null, "CopyManager.copyOut(String)");

        // 2. Verify binary COPY encode/decode roundtrip (including NULL, empty, UTF-8, special chars).
        List<List<BinField>> sample = Arrays.asList(
            Arrays.asList(BinField.int4(1), BinField.text(null)),
            Arrays.asList(BinField.int4(2), BinField.text("")),
            Arrays.asList(BinField.int4(3), BinField.text("\u00e9")),
            Arrays.asList(BinField.int4(4), BinField.text("a\tb,c\"d\\e\rf\ng")),
            Arrays.asList(BinField.int4(5), BinField.text("\\N"))
        );
        byte[] bin = buildPgCopyBinary(sample);
        checkEquals(parsePgCopyBinary(bin, Arrays.asList("int4", "text")), S0_OUT_ROWS, "self-test binary roundtrip");

        byte[] emptyBin = buildPgCopyBinary(Collections.emptyList());
        checkEquals(emptyBin.length, 21, "self-test empty binary length");
        checkEquals(parsePgCopyBinary(emptyBin, Arrays.asList("int4", "text")), Collections.emptyList(), "self-test empty binary");

        // 3. Verify text COPY decoder (NULL, escapes, custom delimiter/NULL).
        byte[] textSample = "1\t\\N\n2\t\n3\t\u00e9\n4\ta\\tb,c\"d\\\\e\\rf\\ng\n5\t\\\\N\n".getBytes(StandardCharsets.UTF_8);
        checkEquals(parsePgCopyText(textSample, '\t', "\\N"), S0_OUT_ROWS, "self-test text decode");
        byte[] customSample = "1|<nil>\n2|\n".getBytes(StandardCharsets.UTF_8);
        checkEquals(
            parsePgCopyText(customSample, '|', "<nil>"),
            Arrays.asList(Arrays.asList("1", null), Arrays.asList("2", "")),
            "self-test custom text decode"
        );

        // 4. Verify CSV decoder (unquoted empty == NULL vs quoted "" == "", embedded newline/quote, header).
        byte[] csvSample = "id,v\n1,\n2,\"\"\n3,\u00e9\n4,\"a\tb,c\"\"d\\e\rf\ng\"\n5,\\N\n".getBytes(StandardCharsets.UTF_8);
        CsvDecoded dec = parsePgCopyCsv(csvSample, true);
        checkEquals(dec.header, Arrays.asList("id", "v"), "self-test csv header");
        checkEquals(dec.rows, S0_OUT_ROWS, "self-test csv rows");

        // 5. Verify libpq DSN parser for both URI and keyword=value forms + secret redaction.
        JdbcTarget uriTarget = parseLibpqDsnToJdbc("postgresql://pguser:s3cr3t@127.0.0.1:5433/refdb?sslmode=disable");
        checkEquals(uriTarget.url, "jdbc:postgresql://127.0.0.1:5433/refdb", "self-test URI url");
        checkEquals(uriTarget.props.getProperty("user"), "pguser", "self-test URI user");
        checkEquals(uriTarget.props.getProperty("password"), "s3cr3t", "self-test URI pass");
        checkEquals(uriTarget.props.getProperty("sslmode"), "disable", "self-test URI sslmode");

        JdbcTarget kvTarget = parseLibpqDsnToJdbc("host=127.0.0.1 port=5434 dbname='my_db' user=alice password='p\\'w' sslmode=prefer");
        checkEquals(kvTarget.url, "jdbc:postgresql://127.0.0.1:5434/my_db", "self-test KV url");
        checkEquals(kvTarget.props.getProperty("user"), "alice", "self-test KV user");
        checkEquals(kvTarget.props.getProperty("password"), "p'w", "self-test KV pass");
        checkEquals(kvTarget.props.getProperty("sslmode"), "prefer", "self-test KV sslmode");

        Map<String, Object> redactTest = new LinkedHashMap<>();
        redactTest.put("password", "s3cr3t");
        redactTest.put("note", "contains s3cr3t value");
        String jsonOut = toJson(redactTest, uriTarget.redactions);
        check(!jsonOut.contains("s3cr3t"), "self-test redaction failed: " + jsonOut);

        System.out.println(
            "PgCopyProbe self-test OK driver="
                + drv.getMajorVersion() + "." + drv.getMinorVersion()
                + " java=" + System.getProperty("java.version")
        );
    }

    public static void main(String[] args) throws Exception {
        if (args.length == 1 && "--self-test".equals(args[0])) {
            runSelfTest();
            return;
        }
        check(
            args.length == 7,
            "usage: PgCopyProbe <pg_port> <database> <evidence_dir> <in_table> <out_table> <mirror_table> <driver_jar>"
        );
        int pgPort = Integer.parseInt(args[0]);
        String database = args[1];
        Path evidenceDir = Path.of(args[2]);
        String inTable = args[3];
        String outTable = args[4];
        String mirrorTable = args[5];
        Path driverJar = Path.of(args[6]);

        Harness harness = new Harness(pgPort, database, evidenceDir, inTable, outTable, mirrorTable, driverJar);
        harness.runAll();
    }
}
