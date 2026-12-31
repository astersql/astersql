// Copyright 2026 AsterSQL.
import java.io.IOException;
import java.net.URI;
import java.net.URL;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.security.CodeSource;
import java.security.MessageDigest;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.DriverManager;
import java.sql.JDBCType;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.Statement;
import java.sql.Types;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Properties;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.logging.Handler;
import java.util.logging.Level;
import java.util.logging.LogRecord;
import java.util.logging.Logger;
import java.util.logging.SimpleFormatter;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import org.postgresql.PGResultSetMetaData;
import org.postgresql.PGStatement;
import org.postgresql.core.BaseConnection;
import org.postgresql.core.TransactionState;
import org.postgresql.util.PSQLException;
import org.postgresql.util.ServerErrorMessage;

/**
 * PG19 Real pgJDBC 42.7.13 End-to-End Client Workflow (Tasks 12-17).
 *
 * <p>Single-file Java 17+ source launcher with zero external JSON dependencies:
 * {@code java --class-path <postgresql-42.7.13.jar> Pg19Workflow.java --case <slug>}
 *
 * <p>Supported cases:
 * <ul>
 *   <li>{@code insert_null} (Task 12): typed NULL binding, hit/miss/empty ResultSetMetaData, wasNull</li>
 *   <li>{@code update_delete} (Task 13): keyed UPDATE to non-empty/empty string, DELETE hit/miss, NULL vs ""</li>
 *   <li>{@code commit} (Task 14): setAutoCommit(false), in-tx insert/verify, commit, real I/T/E state</li>
 *   <li>{@code rollback} (Task 15): independent 3-row state, update, rollback restore, implicit tx boundary</li>
 *   <li>{@code error_recovery} (Task 16): duplicate key 23505 chain, aborted tx 25P02, rollback to I, recovery</li>
 *   <li>{@code threshold} (Task 17): prepareThreshold={0,1,5} x binaryTransfer={false,true} matrix + 12-16 closure</li>
 * </ul>
 */
public class Pg19Workflow {
    static final String UNCOLLECTED = "\u672a\u91c7\u96c6";
    static final List<String> VALID_CASES = Arrays.asList(
        "insert_null",
        "update_delete",
        "commit",
        "rollback",
        "error_recovery",
        "threshold"
    );

    // -------------------------------------------------------------------------
    // Minimal self-contained RFC 8259 JSON parser (zero external dependencies)
    // -------------------------------------------------------------------------

    static final class JsonParser {
        private final String src;
        private int pos;

        JsonParser(String src) {
            this.src = src;
            this.pos = 0;
        }

        static Object parse(String text) {
            JsonParser p = new JsonParser(text);
            Object val = p.parseValue();
            p.skipWs();
            if (p.pos != p.src.length()) {
                throw new IllegalArgumentException("trailing JSON characters at offset " + p.pos);
            }
            return val;
        }

        private void skipWs() {
            while (pos < src.length()) {
                char c = src.charAt(pos);
                if (c == ' ' || c == '\t' || c == '\n' || c == '\r') {
                    pos++;
                } else {
                    break;
                }
            }
        }

        private Object parseValue() {
            skipWs();
            if (pos >= src.length()) {
                throw new IllegalArgumentException("unexpected end of JSON");
            }
            char c = src.charAt(pos);
            if (c == '{') return parseObject();
            if (c == '[') return parseArray();
            if (c == '"') return parseString();
            if (c == 't') return parseLiteral("true", Boolean.TRUE);
            if (c == 'f') return parseLiteral("false", Boolean.FALSE);
            if (c == 'n') return parseLiteral("null", null);
            if (c == '-' || (c >= '0' && c <= '9')) return parseNumber();
            throw new IllegalArgumentException("unexpected JSON character '" + c + "' at offset " + pos);
        }

        private Map<String, Object> parseObject() {
            Map<String, Object> map = new LinkedHashMap<>();
            pos++; // '{'
            skipWs();
            if (pos < src.length() && src.charAt(pos) == '}') {
                pos++;
                return map;
            }
            while (true) {
                skipWs();
                if (pos >= src.length() || src.charAt(pos) != '"') {
                    throw new IllegalArgumentException("expected JSON object key at offset " + pos);
                }
                String key = parseString();
                skipWs();
                if (pos >= src.length() || src.charAt(pos) != ':') {
                    throw new IllegalArgumentException("expected ':' after key at offset " + pos);
                }
                pos++;
                Object val = parseValue();
                map.put(key, val);
                skipWs();
                if (pos >= src.length()) {
                    throw new IllegalArgumentException("unterminated JSON object");
                }
                char next = src.charAt(pos++);
                if (next == '}') {
                    return map;
                }
                if (next != ',') {
                    throw new IllegalArgumentException("expected ',' or '}' at offset " + (pos - 1));
                }
            }
        }

        private List<Object> parseArray() {
            List<Object> list = new ArrayList<>();
            pos++; // '['
            skipWs();
            if (pos < src.length() && src.charAt(pos) == ']') {
                pos++;
                return list;
            }
            while (true) {
                list.add(parseValue());
                skipWs();
                if (pos >= src.length()) {
                    throw new IllegalArgumentException("unterminated JSON array");
                }
                char next = src.charAt(pos++);
                if (next == ']') {
                    return list;
                }
                if (next != ',') {
                    throw new IllegalArgumentException("expected ',' or ']' at offset " + (pos - 1));
                }
            }
        }

        private String parseString() {
            pos++; // '"'
            StringBuilder sb = new StringBuilder();
            while (pos < src.length()) {
                char c = src.charAt(pos++);
                if (c == '"') {
                    return sb.toString();
                }
                if (c == '\\') {
                    if (pos >= src.length()) {
                        throw new IllegalArgumentException("unterminated JSON escape");
                    }
                    char esc = src.charAt(pos++);
                    switch (esc) {
                        case '"': sb.append('"'); break;
                        case '\\': sb.append('\\'); break;
                        case '/': sb.append('/'); break;
                        case 'b': sb.append('\b'); break;
                        case 'f': sb.append('\f'); break;
                        case 'n': sb.append('\n'); break;
                        case 'r': sb.append('\r'); break;
                        case 't': sb.append('\t'); break;
                        case 'u':
                            if (pos + 4 > src.length()) {
                                throw new IllegalArgumentException("truncated \\u escape at offset " + pos);
                            }
                            int cp = Integer.parseInt(src.substring(pos, pos + 4), 16);
                            sb.append((char) cp);
                            pos += 4;
                            break;
                        default:
                            throw new IllegalArgumentException("invalid JSON escape \\" + esc);
                    }
                } else {
                    sb.append(c);
                }
            }
            throw new IllegalArgumentException("unterminated JSON string");
        }

        private Object parseLiteral(String lit, Object result) {
            if (!src.startsWith(lit, pos)) {
                throw new IllegalArgumentException("expected " + lit + " at offset " + pos);
            }
            pos += lit.length();
            return result;
        }

        private Number parseNumber() {
            int start = pos;
            if (src.charAt(pos) == '-') pos++;
            while (pos < src.length() && Character.isDigit(src.charAt(pos))) pos++;
            boolean isFloat = false;
            if (pos < src.length() && src.charAt(pos) == '.') {
                isFloat = true;
                pos++;
                while (pos < src.length() && Character.isDigit(src.charAt(pos))) pos++;
            }
            if (pos < src.length() && (src.charAt(pos) == 'e' || src.charAt(pos) == 'E')) {
                isFloat = true;
                pos++;
                if (pos < src.length() && (src.charAt(pos) == '+' || src.charAt(pos) == '-')) pos++;
                while (pos < src.length() && Character.isDigit(src.charAt(pos))) pos++;
            }
            String token = src.substring(start, pos);
            if (isFloat) {
                return Double.parseDouble(token);
            }
            return Long.parseLong(token);
        }
    }

    // -------------------------------------------------------------------------
    // Minimal JSON serializer with mandatory credential/DSN redaction
    // -------------------------------------------------------------------------

    static final class Redactor {
        private final List<String> secrets = new CopyOnWriteArrayList<>();

        void add(String secret) {
            if (secret != null && !secret.isEmpty() && !secrets.contains(secret)) {
                secrets.add(secret);
            }
        }

        String redact(String text) {
            if (text == null) return null;
            String out = text;
            for (String s : secrets) {
                if (!s.isEmpty() && out.contains(s)) {
                    out = out.replace(s, "<redacted>");
                }
            }
            return out;
        }
    }

    static String toPrettyJson(Object value, Redactor redactor) {
        StringBuilder sb = new StringBuilder();
        writeJson(sb, value, redactor, 0, true);
        sb.append('\n');
        return sb.toString();
    }

    static String toCompactJson(Object value, Redactor redactor) {
        StringBuilder sb = new StringBuilder();
        writeJson(sb, value, redactor, 0, false);
        return sb.toString();
    }

    static void writeJson(StringBuilder sb, Object value, Redactor redactor, int indent, boolean pretty) {
        if (value == null) {
            sb.append("null");
        } else if (value instanceof Boolean || value instanceof Number) {
            sb.append(value.toString());
        } else if (value instanceof String) {
            writeJsonString(sb, redactor.redact((String) value));
        } else if (value instanceof Map<?, ?>) {
            Map<?, ?> map = (Map<?, ?>) value;
            if (map.isEmpty()) {
                sb.append("{}");
                return;
            }
            sb.append(pretty ? "{\n" : "{");
            int idx = 0;
            for (Map.Entry<?, ?> entry : map.entrySet()) {
                if (idx++ > 0) sb.append(pretty ? ",\n" : ",");
                if (pretty) appendIndent(sb, indent + 2);
                String k = String.valueOf(entry.getKey());
                writeJsonString(sb, k);
                sb.append(pretty ? ": " : ":");
                if (isSensitiveKey(k)) {
                    writeJsonString(sb, "<redacted>");
                } else {
                    writeJson(sb, entry.getValue(), redactor, indent + 2, pretty);
                }
            }
            if (pretty) {
                sb.append('\n');
                appendIndent(sb, indent);
            }
            sb.append('}');
        } else if (value instanceof Collection<?>) {
            Collection<?> col = (Collection<?>) value;
            if (col.isEmpty()) {
                sb.append("[]");
                return;
            }
            sb.append(pretty ? "[\n" : "[");
            int idx = 0;
            for (Object item : col) {
                if (idx++ > 0) sb.append(pretty ? ",\n" : ",");
                if (pretty) appendIndent(sb, indent + 2);
                writeJson(sb, item, redactor, indent + 2, pretty);
            }
            if (pretty) {
                sb.append('\n');
                appendIndent(sb, indent);
            }
            sb.append(']');
        } else {
            writeJsonString(sb, redactor.redact(value.toString()));
        }
    }

    static boolean isSensitiveKey(String key) {
        String low = key.toLowerCase(Locale.ROOT);
        if (low.endsWith("_redacted") || low.equals("dsn_redacted")) {
            return false;
        }
        return low.contains("password")
            || low.contains("secret")
            || low.contains("token")
            || low.contains("cancel_key")
            || low.equals("reference_dsn")
            || low.equals("aster_dsn")
            || low.equals("dsn");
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

    // -------------------------------------------------------------------------
    // DSN parsing (libpq keyword=value and postgresql:// URI) -> JDBC target
    // -------------------------------------------------------------------------

    static final class JdbcTarget {
        final String url;
        final Properties props;
        final String redactedDsn;

        JdbcTarget(String url, Properties props, String redactedDsn) {
            this.url = url;
            this.props = props;
            this.redactedDsn = redactedDsn;
        }
    }

    static JdbcTarget parseDsnToJdbc(String rawDsn, Redactor redactor) {
        if (rawDsn == null || rawDsn.trim().isEmpty()) {
            throw new IllegalArgumentException("DSN is empty");
        }
        String trimmed = rawDsn.trim();
        redactor.add(trimmed);
        Properties props = new Properties();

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
                    if (!pass.isEmpty()) redactor.add(pass);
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
                    applyDsnParam(k, v, props, redactor);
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
                    applyDsnParam(k, v, props, redactor);
                }
            }
        }

        if (host.startsWith("/")) {
            throw new IllegalArgumentException(
                "pgJDBC requires a TCP host in DSN (Unix socket path not supported)"
            );
        }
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
        String redacted = "jdbc:postgresql://<redacted>@" + host + ":" + port + "/" + dbname;
        return new JdbcTarget(url, props, redacted);
    }

    static void applyDsnParam(String key, String value, Properties props, Redactor redactor) {
        switch (key) {
            case "user":
                props.setProperty("user", value);
                break;
            case "password":
                props.setProperty("password", value);
                if (!value.isEmpty()) redactor.add(value);
                break;
            case "application_name":
                props.setProperty("ApplicationName", value);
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
            if (i >= n || dsn.charAt(i) != '=') {
                throw new IllegalArgumentException("malformed libpq DSN near key: " + key);
            }
            i++;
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
    // pgJDBC wire protocol logger capture (FINEST) - never guesses missing info
    // -------------------------------------------------------------------------

    static final class WireTrace {
        private static final Pattern STMT_PATTERN = Pattern.compile("stmt=([^,)]+)");
        private static final Pattern PORTAL_PATTERN = Pattern.compile("portal=([^,)]+)");
        private static final Pattern OIDS_PATTERN = Pattern.compile("oids=\\{([^}]*)\\}");
        private static final Pattern CMD_COMPLETE_PATTERN = Pattern.compile("CommandComplete\\(([^)]*)\\)");
        private static final Pattern RFQ_PATTERN = Pattern.compile("ReadyForQuery\\(([ITE])\\)");

        private final List<String> lines = new CopyOnWriteArrayList<>();
        private final SimpleFormatter formatter = new SimpleFormatter();
        private final Redactor redactor;
        private volatile boolean active = false;
        @SuppressWarnings("unused")
        private Logger pgLogger;

        WireTrace(Redactor redactor) {
            this.redactor = redactor;
        }

        void install() {
            Logger logger = Logger.getLogger("org.postgresql");
            this.pgLogger = logger;
            logger.setUseParentHandlers(false);
            logger.setLevel(Level.FINEST);
            logger.addHandler(new Handler() {
                @Override
                public void publish(LogRecord record) {
                    if (!active || record == null || record.getMessage() == null) return;
                    String formatted;
                    try {
                        formatted = formatter.formatMessage(record);
                    } catch (Exception ignored) {
                        formatted = record.getMessage();
                    }
                    if (formatted != null) {
                        String trimmed = formatted.trim();
                        if (trimmed.startsWith("FE=>") || trimmed.startsWith("<=BE")) {
                            lines.add(redactor.redact(trimmed));
                        }
                    }
                }

                @Override
                public void flush() {}

                @Override
                public void close() {}
            });
        }

        void resetStep() {
            lines.clear();
            active = true;
        }

        Map<String, Object> snapshotStep() {
            active = false;
            List<String> captured = new ArrayList<>(lines);
            lines.clear();

            List<String> phases = new ArrayList<>();
            List<String> statements = new ArrayList<>();
            List<String> portals = new ArrayList<>();
            List<String> paramOids = new ArrayList<>();
            List<String> commandTags = new ArrayList<>();
            List<String> readyStates = new ArrayList<>();

            for (String line : captured) {
                if (line.contains("FE=> Parse(")) phases.add("Parse");
                else if (line.contains("FE=> Bind(")) phases.add("Bind");
                else if (line.contains("FE=> Describe(")) phases.add("Describe");
                else if (line.contains("FE=> Execute(")) phases.add("Execute");
                else if (line.contains("FE=> Sync")) phases.add("Sync");
                else if (line.contains("FE=> Flush")) phases.add("Flush");
                else if (line.contains("FE=> SimpleQuery(")) phases.add("SimpleQuery");
                else if (line.contains("<=BE ParseComplete")) phases.add("ParseComplete");
                else if (line.contains("<=BE BindComplete")) phases.add("BindComplete");
                else if (line.contains("<=BE ParameterDescription")) phases.add("ParameterDescription");
                else if (line.contains("<=BE RowDescription")) phases.add("RowDescription");
                else if (line.contains("<=BE NoData")) phases.add("NoData");
                else if (line.contains("<=BE ErrorResponse")) phases.add("ErrorResponse");
                else if (line.contains("<=BE CommandComplete")) phases.add("CommandComplete");
                else if (line.contains("<=BE ReadyForQuery")) phases.add("ReadyForQuery");

                Matcher ms = STMT_PATTERN.matcher(line);
                if (ms.find()) addUnique(statements, ms.group(1));
                Matcher mp = PORTAL_PATTERN.matcher(line);
                if (mp.find()) addUnique(portals, mp.group(1));
                Matcher mo = OIDS_PATTERN.matcher(line);
                if (mo.find()) addUnique(paramOids, mo.group(1));
                Matcher mc = CMD_COMPLETE_PATTERN.matcher(line);
                if (mc.find()) commandTags.add(mc.group(1));
                Matcher mr = RFQ_PATTERN.matcher(line);
                if (mr.find()) readyStates.add(mr.group(1));
            }

            Map<String, Object> out = new LinkedHashMap<>();
            out.put("phases", phases.isEmpty() ? Collections.singletonList(UNCOLLECTED) : phases);
            out.put("statement_names", statements.isEmpty() ? UNCOLLECTED : statements);
            out.put("portal_names", portals.isEmpty() ? UNCOLLECTED : portals);
            out.put("param_oids", paramOids.isEmpty() ? UNCOLLECTED : paramOids);
            out.put("command_tags", commandTags.isEmpty() ? UNCOLLECTED : commandTags);
            out.put("ready_for_query", readyStates.isEmpty() ? UNCOLLECTED : readyStates);
            out.put("captured_message_count", captured.size());
            return out;
        }

        private static void addUnique(List<String> list, String value) {
            if (value != null && !list.contains(value)) {
                list.add(value);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Configuration & Matrix definitions
    // -------------------------------------------------------------------------

    static final class ConfigSpec {
        final String label;
        final int prepareThreshold;
        final boolean binaryTransfer;

        ConfigSpec(String label, int prepareThreshold, boolean binaryTransfer) {
            this.label = label;
            this.prepareThreshold = prepareThreshold;
            this.binaryTransfer = binaryTransfer;
        }

        Map<String, Object> toPropertiesMap(String caseSlug) {
            Map<String, Object> m = new LinkedHashMap<>();
            m.put("preferQueryMode", "extended");
            m.put("stringtype", "unspecified");
            m.put("sslmode", "disable");
            m.put("gssEncMode", "disable");
            m.put("connectTimeout", "5");
            m.put("socketTimeout", "10");
            m.put("prepareThreshold", Integer.toString(prepareThreshold));
            m.put("binaryTransfer", Boolean.toString(binaryTransfer));
            m.put("ApplicationName", "pg19_jdbc_" + caseSlug);
            return m;
        }
    }

    static final class RuntimeConfig {
        final String caseSlug;
        final String caseId;
        final String backend;
        final String runId;
        final Path evidenceDir;
        final String referenceDsn;
        final String asterDsn;
        final String configuredDriverPath;
        final String storage;
        final String authentication;
        final long timeoutSeconds;
        final long cleanupTimeoutSeconds;

        @SuppressWarnings("unchecked")
        RuntimeConfig(String caseSlug, Map<String, Object> root) {
            this.caseSlug = caseSlug;
            this.caseId = optString(root, "case_id", "pg19_jdbc_" + caseSlug);
            this.backend = optString(root, "backend", System.getenv("PG19_BACKEND") != null ? System.getenv("PG19_BACKEND") : "unknown");
            this.runId = reqString(root, "run_id");
            String evDir = reqString(root, "evidence_dir");
            this.evidenceDir = Path.of(evDir);
            if (!this.evidenceDir.isAbsolute()) {
                throw new IllegalArgumentException("PG19_CONFIG evidence_dir must be absolute");
            }
            this.referenceDsn = reqString(root, "reference_dsn");
            this.asterDsn = reqString(root, "aster_dsn");
            this.configuredDriverPath = optString(root, "driver_path", null);
            this.storage = optString(root, "storage", UNCOLLECTED);
            this.authentication = optString(root, "authentication", UNCOLLECTED);
            this.timeoutSeconds = optLong(root, "timeout_seconds", 60L);
            this.cleanupTimeoutSeconds = optLong(root, "cleanup_timeout_seconds", 15L);
        }

        private static String reqString(Map<String, Object> map, String key) {
            Object v = map.get(key);
            if (!(v instanceof String) || ((String) v).trim().isEmpty()) {
                throw new IllegalArgumentException("PG19_CONFIG missing required non-empty string: " + key);
            }
            return ((String) v).trim();
        }

        private static String optString(Map<String, Object> map, String key, String fallback) {
            Object v = map.get(key);
            if (v instanceof String && !((String) v).trim().isEmpty()) {
                return ((String) v).trim();
            }
            return fallback;
        }

        private static long optLong(Map<String, Object> map, String key, long fallback) {
            Object v = map.get(key);
            if (v instanceof Number) {
                return ((Number) v).longValue();
            }
            return fallback;
        }
    }

    // -------------------------------------------------------------------------
    // Decoded row & scenario result holders for differential comparison
    // -------------------------------------------------------------------------

    static final class DecodedRow {
        final int id;
        final String v;
        final boolean idWasNull;
        final boolean vWasNull;

        DecodedRow(int id, String v, boolean idWasNull, boolean vWasNull) {
            this.id = id;
            this.v = v;
            this.idWasNull = idWasNull;
            this.vWasNull = vWasNull;
        }

        Map<String, Object> toMap() {
            Map<String, Object> m = new LinkedHashMap<>();
            m.put("id", id);
            m.put("id_was_null", idWasNull);
            m.put("v", v);
            m.put("v_was_null", vWasNull);
            return m;
        }

        @Override
        public boolean equals(Object o) {
            if (!(o instanceof DecodedRow)) return false;
            DecodedRow other = (DecodedRow) o;
            return id == other.id
                && idWasNull == other.idWasNull
                && vWasNull == other.vWasNull
                && Objects.equals(v, other.v);
        }

        @Override
        public int hashCode() {
            return Objects.hash(id, v, idWasNull, vWasNull);
        }

        @Override
        public String toString() {
            return "(" + id + ", " + (v == null ? "NULL" : "\"" + v + "\"") + ", vWasNull=" + vWasNull + ")";
        }
    }

    static final class EndpointOutcome {
        final String endpoint;
        final Map<String, Object> observations = new LinkedHashMap<>();
        final List<String> createdTables = new ArrayList<>();
        final List<Map<String, Object>> metadataSnapshots = new ArrayList<>();
        final List<Map<String, Object>> thresholdIterations = new ArrayList<>();
        String tableOid = UNCOLLECTED;

        EndpointOutcome(String endpoint) {
            this.endpoint = endpoint;
        }
    }

    // -------------------------------------------------------------------------
    // Main workflow runner
    // -------------------------------------------------------------------------

    static final class Runner {
        final RuntimeConfig cfg;
        final Redactor redactor = new Redactor();
        final JdbcTarget refTarget;
        final JdbcTarget asterTarget;
        final WireTrace wire = new WireTrace(redactor);
        final AtomicInteger assertionCount = new AtomicInteger(0);
        final AtomicInteger refSeq = new AtomicInteger(0);
        final AtomicInteger asterSeq = new AtomicInteger(0);
        final List<Map<String, Object>> refEvents = new ArrayList<>();
        final List<Map<String, Object>> asterEvents = new ArrayList<>();
        final List<Map<String, Object>> cleanupRecords = new ArrayList<>();
        final List<String> cleanupErrors = new ArrayList<>();
        final List<Map<String, Object>> configSummaries = new ArrayList<>();
        final Map<String, Object> environment = new LinkedHashMap<>();
        int discoveredConfigs = 0;
        int executedConfigs = 0;
        int effectiveConfigs = 0;
        int failedConfigs = 0;
        int exceptionCount = 0;
        String primaryError = null;

        Runner(RuntimeConfig cfg) {
            this.cfg = cfg;
            this.refTarget = parseDsnToJdbc(cfg.referenceDsn, redactor);
            this.asterTarget = parseDsnToJdbc(cfg.asterDsn, redactor);
        }

        void check(boolean cond, String message) {
            assertionCount.incrementAndGet();
            if (!cond) {
                throw new AssertionError(redactor.redact(message));
            }
        }

        void checkEquals(Object actual, Object expected, String label) {
            assertionCount.incrementAndGet();
            if (!Objects.equals(actual, expected)) {
                throw new AssertionError(
                    redactor.redact(label + ": expected=" + expected + ", actual=" + actual)
                );
            }
        }

        Connection openConnection(String endpoint, ConfigSpec spec) throws SQLException {
            JdbcTarget target = "reference".equals(endpoint) ? refTarget : asterTarget;
            Properties props = new Properties();
            for (String name : target.props.stringPropertyNames()) {
                props.setProperty(name, target.props.getProperty(name));
            }
            for (Map.Entry<String, Object> entry : spec.toPropertiesMap(cfg.caseSlug).entrySet()) {
                props.setProperty(entry.getKey(), String.valueOf(entry.getValue()));
            }
            Connection conn = DriverManager.getConnection(target.url, props);
            initSession(conn);
            return conn;
        }

        Connection openAdminConnection(String endpoint) throws SQLException {
            ConfigSpec adminSpec = new ConfigSpec("admin_cleanup", 0, false);
            JdbcTarget target = "reference".equals(endpoint) ? refTarget : asterTarget;
            Properties props = new Properties();
            for (String name : target.props.stringPropertyNames()) {
                props.setProperty(name, target.props.getProperty(name));
            }
            for (Map.Entry<String, Object> entry : adminSpec.toPropertiesMap(cfg.caseSlug).entrySet()) {
                props.setProperty(entry.getKey(), String.valueOf(entry.getValue()));
            }
            Connection conn = DriverManager.getConnection(target.url, props);
            conn.setAutoCommit(true);
            return conn;
        }

        void initSession(Connection conn) throws SQLException {
            conn.setAutoCommit(true);
            try (Statement st = conn.createStatement()) {
                st.execute("SET TIME ZONE 'UTC'");
                st.execute("SET search_path TO public");
            }
            checkEquals(txState(conn), "I", "session init txState must be IDLE");
        }

        String txState(Connection conn) throws SQLException {
            TransactionState st = conn.unwrap(BaseConnection.class).getTransactionState();
            if (st == TransactionState.IDLE) return "I";
            if (st == TransactionState.OPEN) return "T";
            if (st == TransactionState.FAILED) return "E";
            return String.valueOf(st);
        }

        String safeTxState(Connection conn) {
            if (conn == null) return UNCOLLECTED;
            try {
                if (conn.isClosed()) return "CLOSED";
                return txState(conn);
            } catch (Exception ignored) {
                return UNCOLLECTED;
            }
        }

        String jdbcTypeName(int sqlType) {
            try {
                return JDBCType.valueOf(sqlType).getName();
            } catch (IllegalArgumentException ignored) {
                return "UNKNOWN(" + sqlType + ")";
            }
        }

        String nullableLabel(int nullable) {
            switch (nullable) {
                case ResultSetMetaData.columnNoNulls: return "columnNoNulls";
                case ResultSetMetaData.columnNullable: return "columnNullable";
                case ResultSetMetaData.columnNullableUnknown: return "columnNullableUnknown";
                default: return "unknown(" + nullable + ")";
            }
        }

        Map<String, Object> collectMetadata(ResultSetMetaData rsmd, String sourceKind) throws SQLException {
            Map<String, Object> out = new LinkedHashMap<>();
            out.put("source", sourceKind);
            if (rsmd == null) {
                out.put("available", false);
                out.put("column_count", 0);
                out.put("columns", Collections.emptyList());
                return out;
            }
            PGResultSetMetaData pgRsmd = null;
            try {
                if (rsmd.isWrapperFor(PGResultSetMetaData.class)) {
                    pgRsmd = rsmd.unwrap(PGResultSetMetaData.class);
                }
            } catch (SQLException ignored) {
                pgRsmd = null;
            }

            int colCount = rsmd.getColumnCount();
            out.put("available", true);
            out.put("column_count", colCount);
            List<Map<String, Object>> cols = new ArrayList<>(colCount);
            for (int i = 1; i <= colCount; i++) {
                Map<String, Object> c = new LinkedHashMap<>();
                c.put("index", i);
                c.put("column_label", rsmd.getColumnLabel(i));
                c.put("column_name", rsmd.getColumnName(i));
                int jdbcCode = rsmd.getColumnType(i);
                c.put("jdbc_type", jdbcCode);
                c.put("jdbc_type_enum", jdbcTypeName(jdbcCode));
                c.put("jdbc_type_name", rsmd.getColumnTypeName(i));
                c.put("column_class_name", rsmd.getColumnClassName(i));
                c.put("precision", rsmd.getPrecision(i));
                c.put("scale", rsmd.getScale(i));
                int nullable = rsmd.isNullable(i);
                c.put("nullable_code", nullable);
                c.put("nullable", nullableLabel(nullable));
                c.put("catalog_name", rsmd.getCatalogName(i));
                c.put("schema_name", rsmd.getSchemaName(i));
                c.put("table_name", rsmd.getTableName(i));
                if (pgRsmd != null) {
                    c.put("base_column_name", safePgMetaString(pgRsmd, i, "col"));
                    c.put("base_schema_name", safePgMetaString(pgRsmd, i, "schema"));
                    c.put("base_table_name", safePgMetaString(pgRsmd, i, "table"));
                    try {
                        int fmt = pgRsmd.getFormat(i);
                        c.put("result_format_code", fmt);
                        c.put("result_format", fmt == 0 ? "text" : (fmt == 1 ? "binary" : UNCOLLECTED));
                    } catch (SQLException ignored) {
                        c.put("result_format_code", UNCOLLECTED);
                        c.put("result_format", UNCOLLECTED);
                    }
                } else {
                    c.put("base_column_name", UNCOLLECTED);
                    c.put("base_schema_name", UNCOLLECTED);
                    c.put("base_table_name", UNCOLLECTED);
                    c.put("result_format_code", UNCOLLECTED);
                    c.put("result_format", UNCOLLECTED);
                }
                // Wire OID & typmod are never substituted with JDBC type code.
                c.put("wire_oid", UNCOLLECTED);
                c.put("wire_typmod", UNCOLLECTED);
                cols.add(c);
            }
            out.put("columns", cols);
            return out;
        }

        private String safePgMetaString(PGResultSetMetaData pgRsmd, int col, String kind) {
            try {
                if ("col".equals(kind)) return pgRsmd.getBaseColumnName(col);
                if ("schema".equals(kind)) return pgRsmd.getBaseSchemaName(col);
                if ("table".equals(kind)) return pgRsmd.getBaseTableName(col);
            } catch (SQLException ignored) {
                return UNCOLLECTED;
            }
            return UNCOLLECTED;
        }

        Object safeIsUseServerPrepare(PreparedStatement ps) {
            try {
                if (ps.isWrapperFor(PGStatement.class)) {
                    return ps.unwrap(PGStatement.class).isUseServerPrepare();
                }
            } catch (SQLException ignored) {
                return UNCOLLECTED;
            }
            return UNCOLLECTED;
        }

        List<Map<String, Object>> extractExceptionChain(SQLException root) {
            List<Map<String, Object>> chain = new ArrayList<>();
            SQLException cur = root;
            int depth = 0;
            while (cur != null && depth < 32) {
                Map<String, Object> item = new LinkedHashMap<>();
                item.put("index", depth);
                item.put("class", cur.getClass().getName());
                item.put("sqlstate", cur.getSQLState());
                item.put("error_code", cur.getErrorCode());
                item.put("message", redactor.redact(cur.getMessage()));
                if (cur instanceof PSQLException) {
                    ServerErrorMessage sem = ((PSQLException) cur).getServerErrorMessage();
                    if (sem != null) {
                        Map<String, Object> semMap = new LinkedHashMap<>();
                        semMap.put("sqlstate", sem.getSQLState());
                        semMap.put("severity", sem.getSeverity());
                        semMap.put("message", redactor.redact(sem.getMessage()));
                        semMap.put("detail", redactor.redact(sem.getDetail()));
                        semMap.put("hint", redactor.redact(sem.getHint()));
                        semMap.put("where", redactor.redact(sem.getWhere()));
                        semMap.put("schema", sem.getSchema());
                        semMap.put("table", sem.getTable());
                        semMap.put("column", sem.getColumn());
                        semMap.put("datatype", sem.getDatatype());
                        semMap.put("constraint", sem.getConstraint());
                        semMap.put("routine", sem.getRoutine());
                        semMap.put("position", sem.getPosition());
                        item.put("server_error", semMap);
                    } else {
                        item.put("server_error", null);
                    }
                } else {
                    item.put("server_error", null);
                }
                chain.add(item);
                cur = cur.getNextException();
                depth++;
            }
            return chain;
        }

        void recordEvent(
            String endpoint,
            String configLabel,
            String step,
            String sql,
            List<Map<String, Object>> params,
            String txBefore,
            String txAfter,
            Boolean autoCommit,
            Object useServerPrepare,
            Integer updateCount,
            List<Map<String, Object>> rows,
            Map<String, Object> preparedMeta,
            Map<String, Object> resultMeta,
            String sqlstate,
            List<Map<String, Object>> exceptionChain,
            Map<String, Object> wireTrace
        ) {
            int seq = "reference".equals(endpoint) ? refSeq.incrementAndGet() : asterSeq.incrementAndGet();
            Map<String, Object> ev = new LinkedHashMap<>();
            ev.put("seq", seq);
            ev.put("endpoint", endpoint);
            ev.put("case_id", cfg.caseId);
            ev.put("case_slug", cfg.caseSlug);
            ev.put("config_label", configLabel);
            ev.put("step", step);
            ev.put("sql", sql);
            ev.put("params", params);
            ev.put("tx_state_before", txBefore);
            ev.put("tx_state_after", txAfter);
            ev.put("auto_commit", autoCommit);
            ev.put("use_server_prepare", useServerPrepare);
            ev.put("update_count", updateCount);
            ev.put("rows", rows);
            ev.put("prepared_metadata", preparedMeta);
            ev.put("result_metadata", resultMeta);
            ev.put("sqlstate", sqlstate);
            ev.put("exception_chain", exceptionChain);
            ev.put("wire", wireTrace);
            if ("reference".equals(endpoint)) {
                refEvents.add(ev);
            } else {
                asterEvents.add(ev);
            }
        }

        Map<String, Object> paramEntry(int index, Object value, boolean isNull, int jdbcType) {
            Map<String, Object> p = new LinkedHashMap<>();
            p.put("index", index);
            p.put("value", value);
            p.put("is_null", isNull);
            p.put("jdbc_type", jdbcType);
            p.put("jdbc_type_name", jdbcTypeName(jdbcType));
            return p;
        }

        String buildTableName(ConfigSpec spec) {
            String casePart = sanitizeIdent(cfg.caseSlug);
            if (casePart.length() > 14) {
                casePart = casePart.substring(0, 14);
            }
            String runPart = sanitizeIdent(cfg.runId);
            String suffix = "";
            if ("threshold".equals(cfg.caseSlug)) {
                suffix = "_p" + spec.prepareThreshold + "_b" + (spec.binaryTransfer ? "1" : "0");
            }
            String base = "pg19_j_" + casePart + "_" + runPart;
            int maxBase = 63 - suffix.length();
            if (base.length() > maxBase) {
                base = base.substring(0, maxBase);
            }
            return base + suffix;
        }

        static String sanitizeIdent(String raw) {
            StringBuilder sb = new StringBuilder(raw.length());
            for (int i = 0; i < raw.length(); i++) {
                char c = Character.toLowerCase(raw.charAt(i));
                if ((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_') {
                    sb.append(c);
                } else {
                    sb.append('_');
                }
            }
            if (sb.length() == 0 || Character.isDigit(sb.charAt(0))) {
                sb.insert(0, 'r');
            }
            return sb.toString();
        }

        String lookupTableOid(Connection conn, String tableName) {
            String sql =
                "SELECT c.oid::text FROM pg_catalog.pg_class c "
                    + "JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
                    + "WHERE n.nspname = 'public' AND c.relname = ?";
            try (PreparedStatement ps = conn.prepareStatement(sql)) {
                ps.setString(1, tableName);
                try (ResultSet rs = ps.executeQuery()) {
                    if (rs.next()) {
                        String oid = rs.getString(1);
                        if (oid != null && !oid.isEmpty()) return oid;
                    }
                }
            } catch (SQLException ignored) {
                return UNCOLLECTED;
            }
            return UNCOLLECTED;
        }

        void createTable(Connection conn, String endpoint, ConfigSpec spec, String tableName, EndpointOutcome out)
            throws SQLException {
            String qualified = "public." + tableName;
            String ddl = "CREATE TABLE " + qualified + " (id integer PRIMARY KEY, v varchar(30))";
            String txBefore = txState(conn);
            wire.resetStep();
            try (Statement st = conn.createStatement()) {
                st.execute(ddl);
                out.createdTables.add(qualified);
            }
            Map<String, Object> wt = wire.snapshotStep();
            String txAfter = txState(conn);
            checkEquals(txBefore, "I", endpoint + " createTable txBefore");
            checkEquals(txAfter, "I", endpoint + " createTable txAfter");
            recordEvent(
                endpoint,
                spec.label,
                "create_table",
                ddl,
                Collections.emptyList(),
                txBefore,
                txAfter,
                conn.getAutoCommit(),
                UNCOLLECTED,
                null,
                Collections.emptyList(),
                null,
                null,
                null,
                Collections.emptyList(),
                wt
            );
            out.tableOid = lookupTableOid(conn, tableName);
        }

        List<DecodedRow> readRowsWithDetailedChecks(
            ResultSet rs,
            List<Map<String, Object>> rowEvidence,
            String contextLabel
        ) throws SQLException {
            List<DecodedRow> rows = new ArrayList<>();
            while (rs.next()) {
                Object obj1 = rs.getObject(1);
                boolean obj1Null = rs.wasNull();
                int int1 = rs.getInt(1);
                boolean int1Null = rs.wasNull();
                String str1 = rs.getString(1);
                boolean str1Null = rs.wasNull();

                check(!obj1Null, contextLabel + " col1 getObject wasNull must be false");
                check(!int1Null, contextLabel + " col1 getInt wasNull must be false");
                check(!str1Null, contextLabel + " col1 getString wasNull must be false");
                check(obj1 instanceof Number, contextLabel + " col1 getObject must be Number, got " + obj1);
                checkEquals(((Number) obj1).intValue(), int1, contextLabel + " col1 getObject == getInt");
                checkEquals(str1, Integer.toString(int1), contextLabel + " col1 getString == int");

                Object obj2 = rs.getObject(2);
                boolean obj2Null = rs.wasNull();
                String str2 = rs.getString(2);
                boolean str2Null = rs.wasNull();

                checkEquals(obj2Null, obj2 == null, contextLabel + " col2 getObject wasNull consistency");
                checkEquals(str2Null, str2 == null, contextLabel + " col2 getString wasNull consistency");
                checkEquals(obj2Null, str2Null, contextLabel + " col2 getObject/getString null agreement");
                if (!str2Null) {
                    checkEquals(obj2, str2, contextLabel + " col2 getObject == getString");
                }

                Map<String, Object> rec = new LinkedHashMap<>();
                rec.put("id_int", int1);
                rec.put("id_object", obj1);
                rec.put("id_object_class", obj1 != null ? obj1.getClass().getName() : null);
                rec.put("id_was_null", int1Null);
                rec.put("v_string", str2);
                rec.put("v_object", obj2);
                rec.put("v_object_class", obj2 != null ? obj2.getClass().getName() : null);
                rec.put("v_was_null", str2Null);
                rowEvidence.add(rec);
                rows.add(new DecodedRow(int1, str2, int1Null, str2Null));
            }
            return rows;
        }

        void assertBaseTableMetadata(Map<String, Object> meta, String label) {
            checkEquals(meta.get("available"), Boolean.TRUE, label + " metadata available");
            checkEquals(meta.get("column_count"), 2, label + " column_count");
            @SuppressWarnings("unchecked")
            List<Map<String, Object>> cols = (List<Map<String, Object>>) meta.get("columns");
            checkEquals(cols.size(), 2, label + " columns size");
            Map<String, Object> c1 = cols.get(0);
            Map<String, Object> c2 = cols.get(1);
            checkEquals(String.valueOf(c1.get("column_label")).toLowerCase(Locale.ROOT), "id", label + " col1 label");
            checkEquals(String.valueOf(c2.get("column_label")).toLowerCase(Locale.ROOT), "v", label + " col2 label");
            checkEquals(c1.get("jdbc_type"), Types.INTEGER, label + " col1 jdbc_type INTEGER");
            checkEquals(c2.get("jdbc_type"), Types.VARCHAR, label + " col2 jdbc_type VARCHAR");
            checkEquals(c1.get("column_class_name"), "java.lang.Integer", label + " col1 class");
            checkEquals(c2.get("column_class_name"), "java.lang.String", label + " col2 class");
        }

        void seedRows(Connection conn, String endpoint, ConfigSpec spec, String qualified, List<DecodedRow> rows)
            throws SQLException {
            String sql = "INSERT INTO " + qualified + " (id, v) VALUES (?, ?)";
            try (PreparedStatement ps = conn.prepareStatement(sql)) {
                for (DecodedRow row : rows) {
                    String txBefore = txState(conn);
                    wire.resetStep();
                    ps.setInt(1, row.id);
                    if (row.v == null) {
                        ps.setNull(2, Types.VARCHAR);
                    } else {
                        ps.setString(2, row.v);
                    }
                    int updated = ps.executeUpdate();
                    Map<String, Object> wt = wire.snapshotStep();
                    String txAfter = txState(conn);
                    checkEquals(updated, 1, endpoint + " seed insert id=" + row.id);
                    recordEvent(
                        endpoint,
                        spec.label,
                        "seed_insert_" + row.id,
                        sql,
                        Arrays.asList(
                            paramEntry(1, row.id, false, Types.INTEGER),
                            paramEntry(2, row.v, row.v == null, Types.VARCHAR)
                        ),
                        txBefore,
                        txAfter,
                        conn.getAutoCommit(),
                        safeIsUseServerPrepare(ps),
                        updated,
                        Collections.emptyList(),
                        null,
                        null,
                        null,
                        Collections.emptyList(),
                        wt
                    );
                }
            }
        }

        List<DecodedRow> selectAllOrdered(
            Connection conn,
            String endpoint,
            ConfigSpec spec,
            String qualified,
            String stepName,
            EndpointOutcome out
        ) throws SQLException {
            String sql = "SELECT id, v FROM " + qualified + " ORDER BY id";
            List<Map<String, Object>> rowEvidence = new ArrayList<>();
            Map<String, Object> prepMeta;
            Map<String, Object> rsMeta;
            List<DecodedRow> rows;
            String txBefore = txState(conn);
            Object useServerPrepare;
            wire.resetStep();
            try (PreparedStatement ps = conn.prepareStatement(sql)) {
                prepMeta = collectMetadata(ps.getMetaData(), "PreparedStatement.getMetaData");
                try (ResultSet rs = ps.executeQuery()) {
                    rsMeta = collectMetadata(rs.getMetaData(), "ResultSet.getMetaData");
                    rows = readRowsWithDetailedChecks(rs, rowEvidence, endpoint + " " + stepName);
                }
                useServerPrepare = safeIsUseServerPrepare(ps);
            }
            Map<String, Object> wt = wire.snapshotStep();
            String txAfter = txState(conn);
            assertBaseTableMetadata(rsMeta, endpoint + " " + stepName + " rsMeta");
            if (Boolean.TRUE.equals(prepMeta.get("available"))) {
                assertBaseTableMetadata(prepMeta, endpoint + " " + stepName + " prepMeta");
            }
            out.metadataSnapshots.add(rsMeta);
            recordEvent(
                endpoint,
                spec.label,
                stepName,
                sql,
                Collections.emptyList(),
                txBefore,
                txAfter,
                conn.getAutoCommit(),
                useServerPrepare,
                null,
                rowEvidence,
                prepMeta,
                rsMeta,
                null,
                Collections.emptyList(),
                wt
            );
            return rows;
        }

        // ---------------------------------------------------------------------
        // Case 12: insert_null
        // ---------------------------------------------------------------------

        void executeInsertNull(Connection conn, String endpoint, ConfigSpec spec, String qualified, EndpointOutcome out)
            throws SQLException {
            // 1. Empty table metadata & 0 rows
            List<DecodedRow> emptyRows = selectAllOrdered(conn, endpoint, spec, qualified, "select_empty_table", out);
            checkEquals(emptyRows.size(), 0, endpoint + " empty table row count");

            // 2. Single PreparedStatement binding (1, "base") and (2, NULL via Types.VARCHAR)
            String insertSql = "INSERT INTO " + qualified + " (id, v) VALUES (?, ?)";
            try (PreparedStatement ps = conn.prepareStatement(insertSql)) {
                String txB1 = txState(conn);
                wire.resetStep();
                ps.setInt(1, 1);
                ps.setString(2, "base");
                int c1 = ps.executeUpdate();
                Map<String, Object> wt1 = wire.snapshotStep();
                String txA1 = txState(conn);
                checkEquals(c1, 1, endpoint + " insert (1, 'base') affected rows");
                recordEvent(
                    endpoint, spec.label, "insert_row_1", insertSql,
                    Arrays.asList(paramEntry(1, 1, false, Types.INTEGER), paramEntry(2, "base", false, Types.VARCHAR)),
                    txB1, txA1, conn.getAutoCommit(), safeIsUseServerPrepare(ps), c1,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt1
                );

                String txB2 = txState(conn);
                wire.resetStep();
                ps.setInt(1, 2);
                ps.setNull(2, Types.VARCHAR);
                int c2 = ps.executeUpdate();
                Map<String, Object> wt2 = wire.snapshotStep();
                String txA2 = txState(conn);
                checkEquals(c2, 1, endpoint + " insert (2, NULL) affected rows");
                recordEvent(
                    endpoint, spec.label, "insert_row_2_null", insertSql,
                    Arrays.asList(paramEntry(1, 2, false, Types.INTEGER), paramEntry(2, null, true, Types.VARCHAR)),
                    txB2, txA2, conn.getAutoCommit(), safeIsUseServerPrepare(ps), c2,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt2
                );
            }

            // 3. Single SELECT PreparedStatement: prep metadata BEFORE execute, then hit(1), hit(2=NULL), miss(999)
            String selectSql = "SELECT id, v FROM " + qualified + " WHERE id = ?";
            try (PreparedStatement ps = conn.prepareStatement(selectSql)) {
                wire.resetStep();
                Map<String, Object> prepMeta = collectMetadata(ps.getMetaData(), "PreparedStatement.getMetaData");
                Map<String, Object> prepWire = wire.snapshotStep();
                if (Boolean.TRUE.equals(prepMeta.get("available"))) {
                    assertBaseTableMetadata(prepMeta, endpoint + " select_by_id prepMeta");
                }
                recordEvent(
                    endpoint, spec.label, "prepare_metadata_select_by_id", selectSql,
                    Collections.emptyList(), txState(conn), txState(conn), conn.getAutoCommit(),
                    safeIsUseServerPrepare(ps), null, Collections.emptyList(), prepMeta, null,
                    null, Collections.emptyList(), prepWire
                );

                // Hit id=1 ("base")
                List<DecodedRow> hit1 = queryById(conn, ps, endpoint, spec, selectSql, 1, "select_hit_1", prepMeta, out);
                checkEquals(hit1, Collections.singletonList(new DecodedRow(1, "base", false, false)), endpoint + " hit id=1");

                // Hit id=2 (NULL)
                List<DecodedRow> hit2 = queryById(conn, ps, endpoint, spec, selectSql, 2, "select_hit_2_null", prepMeta, out);
                checkEquals(hit2, Collections.singletonList(new DecodedRow(2, null, false, true)), endpoint + " hit id=2 NULL");

                // Miss id=999
                List<DecodedRow> miss = queryById(conn, ps, endpoint, spec, selectSql, 999, "select_miss_999", prepMeta, out);
                checkEquals(miss.size(), 0, endpoint + " miss id=999 row count");

                out.observations.put("hit1", rowListToMaps(hit1));
                out.observations.put("hit2", rowListToMaps(hit2));
                out.observations.put("miss_count", miss.size());
                out.observations.put("prep_metadata_available", prepMeta.get("available"));
            }
        }

        List<DecodedRow> queryById(
            Connection conn,
            PreparedStatement ps,
            String endpoint,
            ConfigSpec spec,
            String sql,
            int id,
            String stepName,
            Map<String, Object> prepMeta,
            EndpointOutcome out
        ) throws SQLException {
            String txBefore = txState(conn);
            List<Map<String, Object>> rowEvidence = new ArrayList<>();
            Map<String, Object> rsMeta;
            List<DecodedRow> rows;
            wire.resetStep();
            ps.setInt(1, id);
            try (ResultSet rs = ps.executeQuery()) {
                rsMeta = collectMetadata(rs.getMetaData(), "ResultSet.getMetaData");
                rows = readRowsWithDetailedChecks(rs, rowEvidence, endpoint + " " + stepName);
            }
            Map<String, Object> wt = wire.snapshotStep();
            String txAfter = txState(conn);
            assertBaseTableMetadata(rsMeta, endpoint + " " + stepName + " rsMeta");
            out.metadataSnapshots.add(rsMeta);
            recordEvent(
                endpoint, spec.label, stepName, sql,
                Collections.singletonList(paramEntry(1, id, false, Types.INTEGER)),
                txBefore, txAfter, conn.getAutoCommit(), safeIsUseServerPrepare(ps), null,
                rowEvidence, prepMeta, rsMeta, null, Collections.emptyList(), wt
            );
            return rows;
        }

        // ---------------------------------------------------------------------
        // Case 13: update_delete
        // ---------------------------------------------------------------------

        void executeUpdateDelete(Connection conn, String endpoint, ConfigSpec spec, String qualified, EndpointOutcome out)
            throws SQLException {
            seedRows(
                conn,
                endpoint,
                spec,
                qualified,
                Arrays.asList(
                    new DecodedRow(1, "base", false, false),
                    new DecodedRow(2, null, false, true),
                    new DecodedRow(3, "three", false, false)
                )
            );

            // Confirm id=2 is genuinely SQL NULL before updating it to empty string ""
            List<DecodedRow> beforeRows = selectAllOrdered(conn, endpoint, spec, qualified, "select_before_update", out);
            checkEquals(beforeRows.size(), 3, endpoint + " initial row count");
            check(beforeRows.get(1).v == null && beforeRows.get(1).vWasNull, endpoint + " id=2 must start as SQL NULL");

            // UPDATE id=1 -> "two", id=2 -> ""
            String updateSql = "UPDATE " + qualified + " SET v = ? WHERE id = ?";
            PreparedStatement ups = conn.prepareStatement(updateSql);
            try {
                String txB1 = txState(conn);
                wire.resetStep();
                ups.setString(1, "two");
                ups.setInt(2, 1);
                int u1 = ups.executeUpdate();
                Map<String, Object> wt1 = wire.snapshotStep();
                String txA1 = txState(conn);
                checkEquals(u1, 1, endpoint + " update id=1 -> 'two'");
                recordEvent(
                    endpoint, spec.label, "update_id_1", updateSql,
                    Arrays.asList(paramEntry(1, "two", false, Types.VARCHAR), paramEntry(2, 1, false, Types.INTEGER)),
                    txB1, txA1, conn.getAutoCommit(), safeIsUseServerPrepare(ups), u1,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt1
                );

                String txB2 = txState(conn);
                wire.resetStep();
                ups.setString(1, "");
                ups.setInt(2, 2);
                int u2 = ups.executeUpdate();
                Map<String, Object> wt2 = wire.snapshotStep();
                String txA2 = txState(conn);
                checkEquals(u2, 1, endpoint + " update id=2 -> ''");
                recordEvent(
                    endpoint, spec.label, "update_id_2_empty", updateSql,
                    Arrays.asList(paramEntry(1, "", false, Types.VARCHAR), paramEntry(2, 2, false, Types.INTEGER)),
                    txB2, txA2, conn.getAutoCommit(), safeIsUseServerPrepare(ups), u2,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt2
                );
            } finally {
                ups.close();
            }
            check(ups.isClosed(), endpoint + " update PreparedStatement must be closed");

            // DELETE id=3 (affected=1) and id=999 (affected=0)
            String deleteSql = "DELETE FROM " + qualified + " WHERE id = ?";
            PreparedStatement dps = conn.prepareStatement(deleteSql);
            try {
                String txB1 = txState(conn);
                wire.resetStep();
                dps.setInt(1, 3);
                int d1 = dps.executeUpdate();
                Map<String, Object> wt1 = wire.snapshotStep();
                String txA1 = txState(conn);
                checkEquals(d1, 1, endpoint + " delete id=3");
                recordEvent(
                    endpoint, spec.label, "delete_id_3", deleteSql,
                    Collections.singletonList(paramEntry(1, 3, false, Types.INTEGER)),
                    txB1, txA1, conn.getAutoCommit(), safeIsUseServerPrepare(dps), d1,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt1
                );

                String txB2 = txState(conn);
                wire.resetStep();
                dps.setInt(1, 999);
                int d0 = dps.executeUpdate();
                Map<String, Object> wt2 = wire.snapshotStep();
                String txA2 = txState(conn);
                checkEquals(d0, 0, endpoint + " delete non-existent id=999");
                recordEvent(
                    endpoint, spec.label, "delete_miss_999", deleteSql,
                    Collections.singletonList(paramEntry(1, 999, false, Types.INTEGER)),
                    txB2, txA2, conn.getAutoCommit(), safeIsUseServerPrepare(dps), d0,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt2
                );
            } finally {
                dps.close();
            }
            check(dps.isClosed(), endpoint + " delete PreparedStatement must be closed");

            // Read back and explicitly verify "" vs NULL distinction + metadata + ResultSet closure
            List<DecodedRow> afterRows = selectAllOrdered(conn, endpoint, spec, qualified, "select_after_update_delete", out);
            List<DecodedRow> expected = Arrays.asList(
                new DecodedRow(1, "two", false, false),
                new DecodedRow(2, "", false, false)
            );
            checkEquals(afterRows, expected, endpoint + " rows after update & delete");
            check(!afterRows.get(1).vWasNull && "".equals(afterRows.get(1).v), endpoint + " id=2 must be empty string, not NULL");

            // Verify deleted id=3 returns 0 rows with valid metadata and closed ResultSet/Statement
            String missSql = "SELECT id, v FROM " + qualified + " WHERE id = ?";
            PreparedStatement mps = conn.prepareStatement(missSql);
            ResultSet mrs = null;
            try {
                String txB = txState(conn);
                wire.resetStep();
                mps.setInt(1, 3);
                mrs = mps.executeQuery();
                Map<String, Object> rsMeta = collectMetadata(mrs.getMetaData(), "ResultSet.getMetaData");
                assertBaseTableMetadata(rsMeta, endpoint + " deleted id=3 miss rsMeta");
                check(!mrs.next(), endpoint + " deleted id=3 must not exist");
                Map<String, Object> wt = wire.snapshotStep();
                recordEvent(
                    endpoint, spec.label, "verify_deleted_id_3", missSql,
                    Collections.singletonList(paramEntry(1, 3, false, Types.INTEGER)),
                    txB, txState(conn), conn.getAutoCommit(), safeIsUseServerPrepare(mps), null,
                    Collections.emptyList(), null, rsMeta, null, Collections.emptyList(), wt
                );
            } finally {
                if (mrs != null) mrs.close();
                mps.close();
            }
            check(mrs != null && mrs.isClosed(), endpoint + " miss ResultSet must be closed");
            check(mps.isClosed(), endpoint + " miss PreparedStatement must be closed");

            out.observations.put("after_rows", rowListToMaps(afterRows));
        }

        // ---------------------------------------------------------------------
        // Case 14: commit
        // ---------------------------------------------------------------------

        void executeCommit(Connection conn, String endpoint, ConfigSpec spec, String qualified, EndpointOutcome out)
            throws SQLException {
            seedRows(
                conn,
                endpoint,
                spec,
                qualified,
                Arrays.asList(
                    new DecodedRow(1, "two", false, false),
                    new DecodedRow(2, "", false, false)
                )
            );
            checkEquals(txState(conn), "I", endpoint + " pre-commit txState IDLE");

            conn.setAutoCommit(false);
            // Record real protocol txState without inferring from getAutoCommit()
            String stateAfterSetAutoCommit = txState(conn);
            check(!conn.getAutoCommit(), endpoint + " autoCommit is false");
            checkEquals(stateAfterSetAutoCommit, "I", endpoint + " pgJDBC delays BEGIN until first statement");

            // Insert id=3 inside manual transaction
            String insertSql = "INSERT INTO " + qualified + " (id, v) VALUES (?, ?)";
            try (PreparedStatement ps = conn.prepareStatement(insertSql)) {
                String txBefore = txState(conn);
                wire.resetStep();
                ps.setInt(1, 3);
                ps.setString(2, "committed");
                int inserted = ps.executeUpdate();
                Map<String, Object> wt = wire.snapshotStep();
                String txAfter = txState(conn);
                checkEquals(inserted, 1, endpoint + " tx insert id=3");
                checkEquals(txAfter, "T", endpoint + " txState after insert must be T");
                recordEvent(
                    endpoint, spec.label, "tx_insert_id_3", insertSql,
                    Arrays.asList(paramEntry(1, 3, false, Types.INTEGER), paramEntry(2, "committed", false, Types.VARCHAR)),
                    txBefore, txAfter, conn.getAutoCommit(), safeIsUseServerPrepare(ps), inserted,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt
                );
            }

            // Verify inside transaction before commit
            List<DecodedRow> inTxRows = selectAllOrdered(conn, endpoint, spec, qualified, "select_in_tx_before_commit", out);
            List<DecodedRow> expectedThree = Arrays.asList(
                new DecodedRow(1, "two", false, false),
                new DecodedRow(2, "", false, false),
                new DecodedRow(3, "committed", false, false)
            );
            checkEquals(inTxRows, expectedThree, endpoint + " rows visible inside tx");
            checkEquals(txState(conn), "T", endpoint + " txState still T before commit");

            // Commit
            String txBeforeCommit = txState(conn);
            wire.resetStep();
            conn.commit();
            Map<String, Object> commitWire = wire.snapshotStep();
            String txAfterCommit = txState(conn);
            checkEquals(txAfterCommit, "I", endpoint + " txState must return to I after commit");
            recordEvent(
                endpoint, spec.label, "commit", "COMMIT",
                Collections.emptyList(), txBeforeCommit, txAfterCommit, conn.getAutoCommit(),
                UNCOLLECTED, null, Collections.emptyList(), null, null, null, Collections.emptyList(), commitWire
            );

            // Query on SAME Connection (still autoCommit=false -> starts implicit read txn)
            List<DecodedRow> postCommitRows = selectAllOrdered(conn, endpoint, spec, qualified, "select_after_commit_same_conn", out);
            checkEquals(postCommitRows, expectedThree, endpoint + " rows persisted after commit");
            String stateAfterPostRead = txState(conn);
            checkEquals(stateAfterPostRead, "T", endpoint + " post-commit SELECT under autoCommit=false opens implicit tx T");

            // Explicitly end implicit read transaction before cleanup
            wire.resetStep();
            conn.rollback();
            Map<String, Object> endImplicitWire = wire.snapshotStep();
            String stateAfterEndImplicit = txState(conn);
            checkEquals(stateAfterEndImplicit, "I", endpoint + " implicit read tx ended back to I");
            recordEvent(
                endpoint, spec.label, "end_implicit_read_tx", "ROLLBACK",
                Collections.emptyList(), stateAfterPostRead, stateAfterEndImplicit, conn.getAutoCommit(),
                UNCOLLECTED, null, Collections.emptyList(), null, null, null, Collections.emptyList(), endImplicitWire
            );

            conn.setAutoCommit(true);
            checkEquals(txState(conn), "I", endpoint + " restored autoCommit=true IDLE");

            out.observations.put("state_after_set_autocommit_false", stateAfterSetAutoCommit);
            out.observations.put("state_after_commit", txAfterCommit);
            out.observations.put("state_after_post_read", stateAfterPostRead);
            out.observations.put("post_commit_rows", rowListToMaps(postCommitRows));
        }

        // ---------------------------------------------------------------------
        // Case 15: rollback
        // ---------------------------------------------------------------------

        void executeRollback(Connection conn, String endpoint, ConfigSpec spec, String qualified, EndpointOutcome out)
            throws SQLException {
            List<DecodedRow> initialThree = Arrays.asList(
                new DecodedRow(1, "two", false, false),
                new DecodedRow(2, "", false, false),
                new DecodedRow(3, "committed", false, false)
            );
            seedRows(conn, endpoint, spec, qualified, initialThree);
            checkEquals(txState(conn), "I", endpoint + " pre-rollback txState IDLE");

            conn.setAutoCommit(false);
            checkEquals(txState(conn), "I", endpoint + " txState IDLE before first tx DML");

            // Update id=1 -> "rolled back" inside manual tx
            String updateSql = "UPDATE " + qualified + " SET v = ? WHERE id = ?";
            try (PreparedStatement ps = conn.prepareStatement(updateSql)) {
                String txBefore = txState(conn);
                wire.resetStep();
                ps.setString(1, "rolled back");
                ps.setInt(2, 1);
                int updated = ps.executeUpdate();
                Map<String, Object> wt = wire.snapshotStep();
                String txAfter = txState(conn);
                checkEquals(updated, 1, endpoint + " tx update id=1 -> 'rolled back'");
                checkEquals(txAfter, "T", endpoint + " txState T after update");
                recordEvent(
                    endpoint, spec.label, "tx_update_id_1", updateSql,
                    Arrays.asList(paramEntry(1, "rolled back", false, Types.VARCHAR), paramEntry(2, 1, false, Types.INTEGER)),
                    txBefore, txAfter, conn.getAutoCommit(), safeIsUseServerPrepare(ps), updated,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt
                );
            }

            // Read back inside tx to confirm uncommitted update is visible
            List<DecodedRow> inTxRows = selectAllOrdered(conn, endpoint, spec, qualified, "select_in_tx_before_rollback", out);
            checkEquals(
                inTxRows,
                Arrays.asList(
                    new DecodedRow(1, "rolled back", false, false),
                    new DecodedRow(2, "", false, false),
                    new DecodedRow(3, "committed", false, false)
                ),
                endpoint + " uncommitted update visible inside tx"
            );
            checkEquals(txState(conn), "T", endpoint + " txState T before rollback");

            // Rollback
            String txBeforeRb = txState(conn);
            wire.resetStep();
            conn.rollback();
            Map<String, Object> rbWire = wire.snapshotStep();
            String txAfterRb = txState(conn);
            checkEquals(txAfterRb, "I", endpoint + " txState I after rollback");
            recordEvent(
                endpoint, spec.label, "rollback", "ROLLBACK",
                Collections.emptyList(), txBeforeRb, txAfterRb, conn.getAutoCommit(),
                UNCOLLECTED, null, Collections.emptyList(), null, null, null, Collections.emptyList(), rbWire
            );

            // Verify id=1 restored to "two" and other rows unchanged on same Connection
            List<DecodedRow> postRbRows = selectAllOrdered(conn, endpoint, spec, qualified, "select_after_rollback_same_conn", out);
            checkEquals(postRbRows, initialThree, endpoint + " rows restored after rollback");
            String stateAfterPostRead = txState(conn);
            checkEquals(stateAfterPostRead, "T", endpoint + " post-rollback SELECT opens implicit tx T");

            // Explicitly close implicit read transaction
            wire.resetStep();
            conn.rollback();
            Map<String, Object> endImplicitWire = wire.snapshotStep();
            String stateAfterEndImplicit = txState(conn);
            checkEquals(stateAfterEndImplicit, "I", endpoint + " implicit tx closed back to I");
            recordEvent(
                endpoint, spec.label, "end_implicit_read_tx", "ROLLBACK",
                Collections.emptyList(), stateAfterPostRead, stateAfterEndImplicit, conn.getAutoCommit(),
                UNCOLLECTED, null, Collections.emptyList(), null, null, null, Collections.emptyList(), endImplicitWire
            );

            conn.setAutoCommit(true);
            out.observations.put("post_rollback_rows", rowListToMaps(postRbRows));
            out.observations.put("state_after_rollback", txAfterRb);
            out.observations.put("state_after_post_read", stateAfterPostRead);
        }

        // ---------------------------------------------------------------------
        // Case 16: error_recovery
        // ---------------------------------------------------------------------

        void executeErrorRecovery(Connection conn, String endpoint, ConfigSpec spec, String qualified, EndpointOutcome out)
            throws SQLException {
            List<DecodedRow> initialThree = Arrays.asList(
                new DecodedRow(1, "two", false, false),
                new DecodedRow(2, "", false, false),
                new DecodedRow(3, "committed", false, false)
            );
            seedRows(conn, endpoint, spec, qualified, initialThree);
            checkEquals(txState(conn), "I", endpoint + " pre-error_recovery txState IDLE");

            conn.setAutoCommit(false);

            // 1. Insert id=4 in manual tx (will be rolled back after subsequent error)
            String insertSql = "INSERT INTO " + qualified + " (id, v) VALUES (?, ?)";
            try (PreparedStatement ps = conn.prepareStatement(insertSql)) {
                String txBefore = txState(conn);
                wire.resetStep();
                ps.setInt(1, 4);
                ps.setString(2, "temp_before_dup");
                int inserted = ps.executeUpdate();
                Map<String, Object> wt = wire.snapshotStep();
                String txAfter = txState(conn);
                checkEquals(inserted, 1, endpoint + " tx insert id=4");
                checkEquals(txAfter, "T", endpoint + " txState T after id=4 insert");
                recordEvent(
                    endpoint, spec.label, "tx_insert_id_4", insertSql,
                    Arrays.asList(paramEntry(1, 4, false, Types.INTEGER), paramEntry(2, "temp_before_dup", false, Types.VARCHAR)),
                    txBefore, txAfter, conn.getAutoCommit(), safeIsUseServerPrepare(ps), inserted,
                    Collections.emptyList(), null, null, null, Collections.emptyList(), wt
                );
            }

            // 2. Duplicate primary key insert id=1 -> must throw SQLSTATE 23505 and transition to E
            String dupSqlState = null;
            List<Map<String, Object>> dupChain = Collections.emptyList();
            try (PreparedStatement ps = conn.prepareStatement(insertSql)) {
                String txBefore = txState(conn);
                wire.resetStep();
                try {
                    ps.setInt(1, 1);
                    ps.setString(2, "dup_id_1");
                    ps.executeUpdate();
                    throw new AssertionError(endpoint + " duplicate key insert unexpectedly succeeded");
                } catch (SQLException ex) {
                    dupSqlState = ex.getSQLState();
                    dupChain = extractExceptionChain(ex);
                }
                Map<String, Object> wt = wire.snapshotStep();
                String txAfter = txState(conn);
                checkEquals(dupSqlState, "23505", endpoint + " duplicate key SQLSTATE");
                check(!dupChain.isEmpty(), endpoint + " duplicate key exception chain non-empty");
                checkEquals(txAfter, "E", endpoint + " txState must be E after duplicate key error");
                recordEvent(
                    endpoint, spec.label, "dup_insert_id_1_error", insertSql,
                    Arrays.asList(paramEntry(1, 1, false, Types.INTEGER), paramEntry(2, "dup_id_1", false, Types.VARCHAR)),
                    txBefore, txAfter, conn.getAutoCommit(), safeIsUseServerPrepare(ps), null,
                    Collections.emptyList(), null, null, dupSqlState, dupChain, wt
                );
            }

            // 3. Follow-up query inside failed tx -> must throw SQLSTATE 25P02 and stay E
            String selectSql = "SELECT id, v FROM " + qualified + " WHERE id = ?";
            String abortedSqlState = null;
            List<Map<String, Object>> abortedChain = Collections.emptyList();
            try (PreparedStatement ps = conn.prepareStatement(selectSql)) {
                String txBefore = txState(conn);
                wire.resetStep();
                try {
                    ps.setInt(1, 1);
                    try (ResultSet rs = ps.executeQuery()) {
                        rs.next();
                    }
                    throw new AssertionError(endpoint + " query in failed tx unexpectedly succeeded");
                } catch (SQLException ex) {
                    abortedSqlState = ex.getSQLState();
                    abortedChain = extractExceptionChain(ex);
                }
                Map<String, Object> wt = wire.snapshotStep();
                String txAfter = txState(conn);
                checkEquals(abortedSqlState, "25P02", endpoint + " failed tx follow-up SQLSTATE");
                check(!abortedChain.isEmpty(), endpoint + " 25P02 exception chain non-empty");
                checkEquals(txAfter, "E", endpoint + " txState stays E after 25P02");
                recordEvent(
                    endpoint, spec.label, "aborted_tx_query_25p02", selectSql,
                    Collections.singletonList(paramEntry(1, 1, false, Types.INTEGER)),
                    txBefore, txAfter, conn.getAutoCommit(), safeIsUseServerPrepare(ps), null,
                    Collections.emptyList(), null, null, abortedSqlState, abortedChain, wt
                );
            }

            // 4. Rollback -> returns to I
            String txBeforeRb = txState(conn);
            wire.resetStep();
            conn.rollback();
            Map<String, Object> rbWire = wire.snapshotStep();
            String txAfterRb = txState(conn);
            checkEquals(txAfterRb, "I", endpoint + " txState returns to I after rollback from E");
            recordEvent(
                endpoint, spec.label, "rollback_from_failed_tx", "ROLLBACK",
                Collections.emptyList(), txBeforeRb, txAfterRb, conn.getAutoCommit(),
                UNCOLLECTED, null, Collections.emptyList(), null, null, null, Collections.emptyList(), rbWire
            );

            // 5. Verify no id=4 and original 3 rows intact
            List<DecodedRow> recoveredAll = selectAllOrdered(conn, endpoint, spec, qualified, "select_all_after_recovery", out);
            checkEquals(recoveredAll, initialThree, endpoint + " no id=4 and original 3 rows intact");

            // 6. Follow-up parameterized query for id=1 succeeds ("two")
            try (PreparedStatement ps = conn.prepareStatement(selectSql)) {
                List<DecodedRow> single = queryById(conn, ps, endpoint, spec, selectSql, 1, "select_param_after_recovery", null, out);
                checkEquals(
                    single,
                    Collections.singletonList(new DecodedRow(1, "two", false, false)),
                    endpoint + " parameterized query id=1 after recovery"
                );
            }

            // Explicitly end implicit read transaction & restore autoCommit
            String stateBeforeEnd = txState(conn);
            wire.resetStep();
            conn.rollback();
            Map<String, Object> endWire = wire.snapshotStep();
            String stateAfterEnd = txState(conn);
            checkEquals(stateAfterEnd, "I", endpoint + " implicit read tx closed to I");
            recordEvent(
                endpoint, spec.label, "end_implicit_read_tx", "ROLLBACK",
                Collections.emptyList(), stateBeforeEnd, stateAfterEnd, conn.getAutoCommit(),
                UNCOLLECTED, null, Collections.emptyList(), null, null, null, Collections.emptyList(), endWire
            );
            conn.setAutoCommit(true);

            out.observations.put("dup_sqlstate", dupSqlState);
            out.observations.put("aborted_sqlstate", abortedSqlState);
            out.observations.put("recovered_rows", rowListToMaps(recoveredAll));
        }

        // ---------------------------------------------------------------------
        // Case 17: threshold (matrix + 12-16 single-connection closure)
        // ---------------------------------------------------------------------

        void executeThreshold(Connection conn, String endpoint, ConfigSpec spec, String qualified, EndpointOutcome out)
            throws SQLException, IOException {
            // Part A: Full single-connection CRUD + transaction + error recovery closure reusing 12-16 steps
            // 1. Insert + NULL + hit/miss/empty metadata (Task 12)
            executeInsertNull(conn, endpoint, spec, qualified, out);

            // Reset table contents via DELETE on the SAME connection for clean 13->14->15->16 closure
            try (Statement st = conn.createStatement()) {
                st.executeUpdate("DELETE FROM " + qualified);
            }
            checkEquals(txState(conn), "I", endpoint + " threshold reset DELETE txState IDLE");

            // 2. Update empty string + delete (Task 13)
            executeUpdateDelete(conn, endpoint, spec, qualified, out);

            // 3. Commit (Task 14 - add id=3 in manual tx on top of current (1,'two'),(2,''))
            conn.setAutoCommit(false);
            try (PreparedStatement ps = conn.prepareStatement("INSERT INTO " + qualified + " (id, v) VALUES (?, ?)")) {
                ps.setInt(1, 3);
                ps.setString(2, "committed");
                checkEquals(ps.executeUpdate(), 1, endpoint + " closure commit insert id=3");
            }
            checkEquals(txState(conn), "T", endpoint + " closure commit txState T");
            conn.commit();
            checkEquals(txState(conn), "I", endpoint + " closure commit txState I");

            // 4. Rollback (Task 15 - update id=1 to 'rolled back', rollback to 'two')
            try (PreparedStatement ps = conn.prepareStatement("UPDATE " + qualified + " SET v = ? WHERE id = ?")) {
                ps.setString(1, "rolled back");
                ps.setInt(2, 1);
                checkEquals(ps.executeUpdate(), 1, endpoint + " closure rollback update id=1");
            }
            checkEquals(txState(conn), "T", endpoint + " closure rollback txState T");
            conn.rollback();
            checkEquals(txState(conn), "I", endpoint + " closure rollback txState I");

            // 5. Error recovery (Task 16 - insert id=4, dup id=1 -> 23505, query -> 25P02, rollback -> I)
            try (PreparedStatement ps = conn.prepareStatement("INSERT INTO " + qualified + " (id, v) VALUES (?, ?)")) {
                ps.setInt(1, 4);
                ps.setString(2, "temp_closure");
                checkEquals(ps.executeUpdate(), 1, endpoint + " closure error insert id=4");
                try {
                    ps.setInt(1, 1);
                    ps.setString(2, "dup_closure");
                    ps.executeUpdate();
                    throw new AssertionError(endpoint + " closure dup insert unexpectedly succeeded");
                } catch (SQLException dup) {
                    checkEquals(dup.getSQLState(), "23505", endpoint + " closure dup SQLSTATE 23505");
                }
            }
            checkEquals(txState(conn), "E", endpoint + " closure error txState E");
            try (PreparedStatement ps = conn.prepareStatement("SELECT id, v FROM " + qualified + " WHERE id = ?")) {
                ps.setInt(1, 1);
                try (ResultSet rs = ps.executeQuery()) {
                    rs.next();
                }
                throw new AssertionError(endpoint + " closure 25P02 query unexpectedly succeeded");
            } catch (SQLException aborted) {
                checkEquals(aborted.getSQLState(), "25P02", endpoint + " closure aborted SQLSTATE 25P02");
            }
            conn.rollback();
            checkEquals(txState(conn), "I", endpoint + " closure recovered txState I");
            conn.setAutoCommit(true);

            // Insert a NULL row id=4 cleanly so threshold iterations cover non-null, "", NULL, and miss
            try (PreparedStatement ps = conn.prepareStatement("INSERT INTO " + qualified + " (id, v) VALUES (?, ?)")) {
                ps.setInt(1, 4);
                ps.setNull(2, Types.VARCHAR);
                checkEquals(ps.executeUpdate(), 1, endpoint + " threshold insert id=4 NULL");
            }

            // Part B: Execute the SAME SELECT PreparedStatement 7 times (>= 6 to cross prepareThreshold=5)
            int[] probeIds = new int[] { 1, 2, 4, 999, 1, 4, 2 };
            List<List<DecodedRow>> expectedPerIter = Arrays.asList(
                Collections.singletonList(new DecodedRow(1, "two", false, false)),
                Collections.singletonList(new DecodedRow(2, "", false, false)),
                Collections.singletonList(new DecodedRow(4, null, false, true)),
                Collections.emptyList(),
                Collections.singletonList(new DecodedRow(1, "two", false, false)),
                Collections.singletonList(new DecodedRow(4, null, false, true)),
                Collections.singletonList(new DecodedRow(2, "", false, false))
            );

            String selectSql = "SELECT id, v FROM " + qualified + " WHERE id = ?";
            try (PreparedStatement ps = conn.prepareStatement(selectSql)) {
                for (int iter = 0; iter < probeIds.length; iter++) {
                    int execNum = iter + 1;
                    int targetId = probeIds[iter];
                    Object serverPrepBefore = safeIsUseServerPrepare(ps);
                    String txBefore = txState(conn);
                    List<Map<String, Object>> rowEvidence = new ArrayList<>();
                    Map<String, Object> rsMeta;
                    List<DecodedRow> rows;

                    wire.resetStep();
                    ps.setInt(1, targetId);
                    try (ResultSet rs = ps.executeQuery()) {
                        rsMeta = collectMetadata(rs.getMetaData(), "ResultSet.getMetaData");
                        rows = readRowsWithDetailedChecks(rs, rowEvidence, endpoint + " threshold_iter_" + execNum);
                    }
                    Map<String, Object> wt = wire.snapshotStep();
                    Object serverPrepAfter = safeIsUseServerPrepare(ps);
                    String txAfter = txState(conn);

                    assertBaseTableMetadata(rsMeta, endpoint + " threshold_iter_" + execNum + " rsMeta");
                    checkEquals(rows, expectedPerIter.get(iter), endpoint + " threshold_iter_" + execNum + " rows");

                    // Validate prepareThreshold transition semantics
                    if (spec.prepareThreshold == 0) {
                        checkEquals(serverPrepAfter, Boolean.FALSE, endpoint + " threshold=0 must never use server prepare (iter " + execNum + ")");
                    } else if (spec.prepareThreshold == 1) {
                        checkEquals(serverPrepAfter, Boolean.TRUE, endpoint + " threshold=1 must use server prepare (iter " + execNum + ")");
                    } else if (spec.prepareThreshold == 5) {
                        if (execNum == 1) {
                            checkEquals(serverPrepBefore, Boolean.FALSE, endpoint + " threshold=5 iter 1 before must be false");
                        }
                        if (execNum >= 6) {
                            checkEquals(serverPrepAfter, Boolean.TRUE, endpoint + " threshold=5 iter " + execNum + " must use server prepare");
                        }
                    }

                    @SuppressWarnings("unchecked")
                    List<Map<String, Object>> cols = (List<Map<String, Object>>) rsMeta.get("columns");
                    List<Object> colFormats = Arrays.asList(
                        cols.get(0).get("result_format"),
                        cols.get(1).get("result_format")
                    );

                    Map<String, Object> iterSummary = new LinkedHashMap<>();
                    iterSummary.put("execution", execNum);
                    iterSummary.put("param_id", targetId);
                    iterSummary.put("use_server_prepare_before", serverPrepBefore);
                    iterSummary.put("use_server_prepare_after", serverPrepAfter);
                    iterSummary.put("column_formats", colFormats);
                    iterSummary.put("rows", rowListToMaps(rows));
                    iterSummary.put("wire_statements", wt.get("statement_names"));
                    iterSummary.put("wire_portals", wt.get("portal_names"));
                    out.thresholdIterations.add(iterSummary);

                    recordEvent(
                        endpoint, spec.label, "threshold_select_iter_" + execNum, selectSql,
                        Collections.singletonList(paramEntry(1, targetId, false, Types.INTEGER)),
                        txBefore, txAfter, conn.getAutoCommit(), serverPrepAfter, null,
                        rowEvidence, null, rsMeta, null, Collections.emptyList(), wt
                    );
                }
            }

            // Verify temp directory creation & clean removal
            Path tempProbeDir = Files.createTempDirectory("pg19_jdbc_threshold_" + endpoint + "_");
            Path tempProbeFile = tempProbeDir.resolve("marker.tmp");
            Files.writeString(tempProbeFile, "pg19_ok", StandardCharsets.UTF_8);
            Files.delete(tempProbeFile);
            Files.delete(tempProbeDir);
            check(!Files.exists(tempProbeDir), endpoint + " temporary directory must be cleaned up");

            out.observations.put("threshold_iterations", out.thresholdIterations);
        }

        // ---------------------------------------------------------------------
        // Endpoint execution + finally cleanup (never masks primary errors)
        // ---------------------------------------------------------------------

        EndpointOutcome runOnEndpoint(String endpoint, ConfigSpec spec) {
            EndpointOutcome out = new EndpointOutcome(endpoint);
            String tableName = buildTableName(spec);
            String qualified = "public." + tableName;
            Connection conn = null;
            Throwable runError = null;
            try {
                conn = openConnection(endpoint, spec);
                createTable(conn, endpoint, spec, tableName, out);
                switch (cfg.caseSlug) {
                    case "insert_null":
                        executeInsertNull(conn, endpoint, spec, qualified, out);
                        break;
                    case "update_delete":
                        executeUpdateDelete(conn, endpoint, spec, qualified, out);
                        break;
                    case "commit":
                        executeCommit(conn, endpoint, spec, qualified, out);
                        break;
                    case "rollback":
                        executeRollback(conn, endpoint, spec, qualified, out);
                        break;
                    case "error_recovery":
                        executeErrorRecovery(conn, endpoint, spec, qualified, out);
                        break;
                    case "threshold":
                        executeThreshold(conn, endpoint, spec, qualified, out);
                        break;
                    default:
                        throw new IllegalArgumentException("unknown case slug: " + cfg.caseSlug);
                }
            } catch (Throwable t) {
                runError = t;
            } finally {
                cleanupEndpoint(endpoint, spec.label, conn, out.createdTables);
            }
            if (runError != null) {
                if (runError instanceof RuntimeException) throw (RuntimeException) runError;
                if (runError instanceof Error) throw (Error) runError;
                throw new RuntimeException(runError);
            }
            return out;
        }

        void cleanupEndpoint(String endpoint, String configLabel, Connection conn, List<String> createdTables) {
            Map<String, Object> rec = new LinkedHashMap<>();
            rec.put("endpoint", endpoint);
            rec.put("config_label", configLabel);
            rec.put("tables", new ArrayList<>(createdTables));
            List<String> errs = new ArrayList<>();
            boolean usedAdminFallback = false;
            String stateBeforeCleanup = safeTxState(conn);
            rec.put("tx_state_before_cleanup", stateBeforeCleanup);

            boolean mainConnOpen = false;
            if (conn != null) {
                try {
                    mainConnOpen = !conn.isClosed();
                } catch (Exception ignored) {
                    mainConnOpen = false;
                }
            }
            rec.put("main_connection_open", mainConnOpen);

            if (mainConnOpen) {
                try {
                    String st = txState(conn);
                    if ("T".equals(st) || "E".equals(st)) {
                        conn.rollback();
                    }
                    conn.setAutoCommit(true);
                    dropAndVerifyTables(conn, createdTables, errs);
                    rec.put("tx_state_after_cleanup", txState(conn));
                    rec.put("main_connection_alive", true);
                } catch (Exception ex) {
                    rec.put("main_connection_alive", false);
                    String mainErr = "main cleanup failed: " + redactor.redact(ex.getMessage());
                    rec.put("main_cleanup_error", mainErr);
                    if (createdTables.isEmpty()) {
                        errs.add(mainErr);
                    } else {
                        usedAdminFallback = true;
                    }
                } finally {
                    try {
                        conn.close();
                    } catch (Exception ex) {
                        rec.put("main_close_error", redactor.redact(ex.getMessage()));
                        if (!usedAdminFallback) {
                            errs.add("main conn close failed: " + redactor.redact(ex.getMessage()));
                        }
                    }
                }
            } else {
                rec.put("main_connection_alive", false);
                if (conn != null) {
                    try {
                        conn.close();
                    } catch (Exception ignored) {
                        // already dead
                    }
                }
                if (!createdTables.isEmpty()) {
                    usedAdminFallback = true;
                }
            }

            if (usedAdminFallback && !createdTables.isEmpty()) {
                List<String> adminErrs = new ArrayList<>();
                try (Connection admin = openAdminConnection(endpoint)) {
                    dropAndVerifyTables(admin, createdTables, adminErrs);
                    rec.put("admin_fallback_ok", adminErrs.isEmpty());
                } catch (Exception ex) {
                    adminErrs.add("admin fallback cleanup failed: " + redactor.redact(ex.getMessage()));
                    rec.put("admin_fallback_ok", false);
                }
                errs.addAll(adminErrs);
            }

            rec.put("used_admin_fallback", usedAdminFallback);
            rec.put("cleanup_ok", errs.isEmpty());
            rec.put("errors", errs);
            cleanupRecords.add(rec);
            for (String e : errs) {
                cleanupErrors.add(endpoint + "/" + configLabel + ": " + e);
            }
        }

        void dropAndVerifyTables(Connection conn, List<String> tables, List<String> errs) {
            for (String qualified : tables) {
                try (Statement st = conn.createStatement()) {
                    st.execute("DROP TABLE IF EXISTS " + qualified);
                } catch (SQLException ex) {
                    errs.add("DROP TABLE " + qualified + " failed: " + redactor.redact(ex.getMessage()));
                    continue;
                }
                // Verify table no longer exists
                try (Statement st = conn.createStatement();
                     ResultSet rs = st.executeQuery("SELECT 1 FROM " + qualified + " LIMIT 1")) {
                    rs.next();
                    errs.add("table still exists after DROP: " + qualified);
                } catch (SQLException expected) {
                    String sqlState = expected.getSQLState();
                    if (!"42P01".equals(sqlState)) {
                        errs.add("unexpected SQLSTATE verifying drop of " + qualified + ": " + sqlState);
                    }
                }
            }
        }

        // ---------------------------------------------------------------------
        // Cross-endpoint differential parity checks (Reference PG18.6 vs Aster)
        // ---------------------------------------------------------------------

        void compareEndpoints(ConfigSpec spec, EndpointOutcome refOut, EndpointOutcome asterOut) {
            checkEquals(
                asterOut.metadataSnapshots.size(),
                refOut.metadataSnapshots.size(),
                spec.label + " metadata snapshot count parity"
            );
            for (int i = 0; i < refOut.metadataSnapshots.size(); i++) {
                compareMetadataCore(
                    refOut.metadataSnapshots.get(i),
                    asterOut.metadataSnapshots.get(i),
                    spec.label + " metadata[" + i + "]"
                );
            }
            if ("threshold".equals(cfg.caseSlug)) {
                checkEquals(
                    asterOut.thresholdIterations.size(),
                    refOut.thresholdIterations.size(),
                    spec.label + " threshold iteration count parity"
                );
                for (int i = 0; i < refOut.thresholdIterations.size(); i++) {
                    Map<String, Object> r = refOut.thresholdIterations.get(i);
                    Map<String, Object> a = asterOut.thresholdIterations.get(i);
                    checkEquals(
                        a.get("use_server_prepare_after"),
                        r.get("use_server_prepare_after"),
                        spec.label + " iter " + (i + 1) + " isUseServerPrepare parity"
                    );
                    checkEquals(
                        a.get("column_formats"),
                        r.get("column_formats"),
                        spec.label + " iter " + (i + 1) + " column result_format parity"
                    );
                    checkEquals(
                        a.get("rows"),
                        r.get("rows"),
                        spec.label + " iter " + (i + 1) + " rows parity"
                    );
                }
            } else {
                checkEquals(
                    asterOut.observations,
                    refOut.observations,
                    spec.label + " endpoint observations parity"
                );
            }
        }

        @SuppressWarnings("unchecked")
        void compareMetadataCore(Map<String, Object> refMeta, Map<String, Object> asterMeta, String label) {
            checkEquals(asterMeta.get("column_count"), refMeta.get("column_count"), label + " column_count");
            List<Map<String, Object>> rCols = (List<Map<String, Object>>) refMeta.get("columns");
            List<Map<String, Object>> aCols = (List<Map<String, Object>>) asterMeta.get("columns");
            for (int i = 0; i < rCols.size(); i++) {
                Map<String, Object> rc = rCols.get(i);
                Map<String, Object> ac = aCols.get(i);
                String colLabel = label + ".col" + (i + 1);
                checkEquals(
                    String.valueOf(ac.get("column_label")).toLowerCase(Locale.ROOT),
                    String.valueOf(rc.get("column_label")).toLowerCase(Locale.ROOT),
                    colLabel + " label"
                );
                checkEquals(ac.get("jdbc_type"), rc.get("jdbc_type"), colLabel + " jdbc_type");
                checkEquals(ac.get("column_class_name"), rc.get("column_class_name"), colLabel + " class_name");
                checkEquals(ac.get("scale"), rc.get("scale"), colLabel + " scale");
            }
        }

        // ---------------------------------------------------------------------
        // Environment & provenance freezing
        // ---------------------------------------------------------------------

        void freezeProvenance(List<ConfigSpec> specs) throws Exception {
            Map<String, Object> javaInfo = new LinkedHashMap<>();
            javaInfo.put("java_version", System.getProperty("java.version"));
            javaInfo.put("java_runtime_version", System.getProperty("java.runtime.version"));
            javaInfo.put("java_vm_version", System.getProperty("java.vm.version"));
            javaInfo.put("java_vm_name", System.getProperty("java.vm.name"));
            javaInfo.put("java_vendor", System.getProperty("java.vendor"));
            javaInfo.put("java_runtime_name", System.getProperty("java.runtime.name"));
            javaInfo.put("os_name", System.getProperty("os.name"));
            javaInfo.put("os_arch", System.getProperty("os.arch"));
            javaInfo.put("os_version", System.getProperty("os.version"));

            CodeSource cs = org.postgresql.Driver.class.getProtectionDomain().getCodeSource();
            if (cs == null || cs.getLocation() == null) {
                throw new IllegalStateException("unable to locate loaded pgJDBC jar CodeSource");
            }
            URL jarUrl = cs.getLocation();
            Path loadedJarPath = Path.of(jarUrl.toURI()).toAbsolutePath().normalize();
            if (!Files.isRegularFile(loadedJarPath)) {
                throw new IllegalStateException("loaded pgJDBC path is not a regular jar file: " + loadedJarPath);
            }
            String jarSha256 = sha256Hex(loadedJarPath);

            if (cfg.configuredDriverPath != null) {
                Path configuredReal = Path.of(cfg.configuredDriverPath).toAbsolutePath().normalize().toRealPath();
                Path loadedReal = loadedJarPath.toRealPath();
                checkEquals(loadedReal, configuredReal, "loaded pgJDBC jar must match configured driver_path");
            }

            Map<String, Object> driverInfo = new LinkedHashMap<>();
            driverInfo.put("configured_driver_path", cfg.configuredDriverPath);
            driverInfo.put("loaded_jar_path", loadedJarPath.toString());
            driverInfo.put("jar_sha256", jarSha256);

            Map<String, Object> refEndpointInfo;
            Map<String, Object> asterEndpointInfo;
            ConfigSpec probeSpec = specs.get(0);
            try (Connection refConn = openConnection("reference", probeSpec)) {
                DatabaseMetaData dbmd = refConn.getMetaData();
                driverInfo.put("driver_name", dbmd.getDriverName());
                driverInfo.put("driver_version", dbmd.getDriverVersion());
                driverInfo.put("driver_major_version", dbmd.getDriverMajorVersion());
                driverInfo.put("driver_minor_version", dbmd.getDriverMinorVersion());
                driverInfo.put("jdbc_major_version", dbmd.getJDBCMajorVersion());
                driverInfo.put("jdbc_minor_version", dbmd.getJDBCMinorVersion());
                refEndpointInfo = collectEndpointInfo(refConn, refTarget.redactedDsn);
            }
            try (Connection asterConn = openConnection("aster", probeSpec)) {
                asterEndpointInfo = collectEndpointInfo(asterConn, asterTarget.redactedDsn);
            }

            String refServerVersion = String.valueOf(refEndpointInfo.get("server_version"));
            check(
                refServerVersion.startsWith("18."),
                "PG19 reference endpoint must be PostgreSQL 18.x, got: " + refServerVersion
            );
            refEndpointInfo.put("is_pg18_6", refServerVersion.startsWith("18.6"));

            List<Map<String, Object>> matrixProps = new ArrayList<>();
            for (ConfigSpec s : specs) {
                Map<String, Object> entry = new LinkedHashMap<>();
                entry.put("config_label", s.label);
                entry.put("properties", s.toPropertiesMap(cfg.caseSlug));
                matrixProps.add(entry);
            }

            Map<String, Object> endpointsMap = new LinkedHashMap<>();
            endpointsMap.put("reference", refEndpointInfo);
            endpointsMap.put("aster", asterEndpointInfo);

            environment.put("case_id", cfg.caseId);
            environment.put("case_slug", cfg.caseSlug);
            environment.put("backend", cfg.backend);
            environment.put("run_id", cfg.runId);
            environment.put("storage", cfg.storage);
            environment.put("authentication", cfg.authentication);
            environment.put("timeout_seconds", cfg.timeoutSeconds);
            environment.put("cleanup_timeout_seconds", cfg.cleanupTimeoutSeconds);
            environment.put("java", javaInfo);
            environment.put("driver", driverInfo);
            environment.put("configuration_matrix", matrixProps);
            environment.put("endpoints", endpointsMap);
        }

        Map<String, Object> collectEndpointInfo(Connection conn, String redactedDsn) throws SQLException {
            Map<String, Object> info = new LinkedHashMap<>();
            info.put("dsn_redacted", redactedDsn);
            info.put("server_version", safeScalar(conn, "SHOW server_version"));
            info.put("version", safeScalar(conn, "SELECT version()"));
            info.put("server_encoding", safeScalar(conn, "SHOW server_encoding"));
            info.put("client_encoding", safeScalar(conn, "SHOW client_encoding"));
            info.put("timezone", safeScalar(conn, "SHOW TimeZone"));
            info.put("search_path", safeScalar(conn, "SHOW search_path"));
            info.put("transaction_isolation", safeScalar(conn, "SHOW transaction_isolation"));
            info.put("current_database", safeScalar(conn, "SELECT current_database()"));
            info.put("current_user", safeScalar(conn, "SELECT current_user"));
            return info;
        }

        String safeScalar(Connection conn, String sql) {
            try (Statement st = conn.createStatement(); ResultSet rs = st.executeQuery(sql)) {
                if (rs.next()) {
                    String val = rs.getString(1);
                    return val != null ? redactor.redact(val) : null;
                }
            } catch (SQLException ignored) {
                return UNCOLLECTED;
            }
            return UNCOLLECTED;
        }

        List<ConfigSpec> buildConfigSpecs() {
            if ("threshold".equals(cfg.caseSlug)) {
                return Arrays.asList(
                    new ConfigSpec("matrix_p0_b0", 0, false),
                    new ConfigSpec("matrix_p0_b1", 0, true),
                    new ConfigSpec("matrix_p1_b0", 1, false),
                    new ConfigSpec("matrix_p1_b1", 1, true),
                    new ConfigSpec("matrix_p5_b0", 5, false),
                    new ConfigSpec("matrix_p5_b1", 5, true)
                );
            }
            return Collections.singletonList(new ConfigSpec("baseline_p1_b0", 1, false));
        }

        List<Map<String, Object>> rowListToMaps(List<DecodedRow> rows) {
            List<Map<String, Object>> out = new ArrayList<>(rows.size());
            for (DecodedRow r : rows) {
                out.add(r.toMap());
            }
            return out;
        }

        int execute() throws Exception {
            Files.createDirectories(cfg.evidenceDir);
            wire.install();

            List<ConfigSpec> specs = buildConfigSpecs();
            discoveredConfigs = specs.size();

            Map<String, Object> tableOidMap = new LinkedHashMap<>();
            try {
                freezeProvenance(specs);

                for (ConfigSpec spec : specs) {
                    executedConfigs++;
                    int beforeAssertions = assertionCount.get();
                    Map<String, Object> cfgSummary = new LinkedHashMap<>();
                    cfgSummary.put("config_label", spec.label);
                    cfgSummary.put("prepareThreshold", spec.prepareThreshold);
                    cfgSummary.put("binaryTransfer", spec.binaryTransfer);
                    cfgSummary.put("table_name", "public." + buildTableName(spec));
                    try {
                        EndpointOutcome refOut = runOnEndpoint("reference", spec);
                        EndpointOutcome asterOut = runOnEndpoint("aster", spec);
                        compareEndpoints(spec, refOut, asterOut);

                        Map<String, Object> oidPair = new LinkedHashMap<>();
                        oidPair.put("reference_table_oid", refOut.tableOid);
                        oidPair.put("aster_table_oid", asterOut.tableOid);
                        tableOidMap.put(spec.label, oidPair);

                        int delta = assertionCount.get() - beforeAssertions;
                        cfgSummary.put("assertions", delta);
                        cfgSummary.put("passed", delta > 0);
                        cfgSummary.put("error", null);
                        if (delta > 0) {
                            effectiveConfigs++;
                        } else {
                            failedConfigs++;
                            if (primaryError == null) {
                                primaryError = spec.label + " produced zero assertions";
                            }
                        }
                    } catch (Throwable t) {
                        String msg = redactor.redact(t.getClass().getSimpleName() + ": " + t.getMessage());
                        cfgSummary.put("assertions", assertionCount.get() - beforeAssertions);
                        cfgSummary.put("passed", false);
                        cfgSummary.put("error", msg);
                        if (t instanceof AssertionError) {
                            failedConfigs++;
                        } else {
                            exceptionCount++;
                        }
                        if (primaryError == null) {
                            primaryError = spec.label + " failed: " + msg;
                        }
                    }
                    configSummaries.add(cfgSummary);
                }
            } catch (Throwable t) {
                exceptionCount++;
                if (primaryError == null) {
                    primaryError = redactor.redact(t.getClass().getSimpleName() + ": " + t.getMessage());
                }
            } finally {
                environment.put("dynamic_table_oids", tableOidMap);
                writeAllEvidence();
            }

            boolean passed =
                primaryError == null
                    && cleanupErrors.isEmpty()
                    && failedConfigs == 0
                    && exceptionCount == 0
                    && effectiveConfigs == discoveredConfigs
                    && assertionCount.get() > 0;

            System.out.println(
                "Pg19Workflow "
                    + (passed ? "PASSED" : "FAILED")
                    + " case_id=" + cfg.caseId
                    + " backend=" + cfg.backend
                    + " configs=" + effectiveConfigs + "/" + discoveredConfigs
                    + " assertions=" + assertionCount.get()
                    + " cleanup_ok=" + cleanupErrors.isEmpty()
            );
            if (!passed && primaryError != null) {
                System.err.println("Pg19Workflow primary_error: " + redactor.redact(primaryError));
            }
            if (!cleanupErrors.isEmpty()) {
                System.err.println("Pg19Workflow cleanup_errors: " + redactor.redact(cleanupErrors.toString()));
            }
            return passed ? 0 : 1;
        }

        void writeAllEvidence() throws IOException {
            Files.createDirectories(cfg.evidenceDir);

            Files.writeString(
                cfg.evidenceDir.resolve("environment.json"),
                toPrettyJson(environment, redactor),
                StandardCharsets.UTF_8
            );
            writeJsonl(cfg.evidenceDir.resolve("reference.jsonl"), refEvents);
            writeJsonl(cfg.evidenceDir.resolve("aster.jsonl"), asterEvents);

            Map<String, Object> cleanupDoc = new LinkedHashMap<>();
            cleanupDoc.put("case_id", cfg.caseId);
            cleanupDoc.put("run_id", cfg.runId);
            cleanupDoc.put("cleanup_ok", cleanupErrors.isEmpty());
            cleanupDoc.put("cleanup_errors", cleanupErrors);
            cleanupDoc.put("primary_error_preserved", primaryError);
            cleanupDoc.put("records", cleanupRecords);
            Files.writeString(
                cfg.evidenceDir.resolve("cleanup.json"),
                toPrettyJson(cleanupDoc, redactor),
                StandardCharsets.UTF_8
            );

            boolean cleanupOk = cleanupErrors.isEmpty();
            boolean passed =
                primaryError == null
                    && cleanupOk
                    && failedConfigs == 0
                    && exceptionCount == 0
                    && effectiveConfigs == discoveredConfigs
                    && effectiveConfigs > 0
                    && assertionCount.get() > 0;

            Map<String, Object> evidenceFiles = new LinkedHashMap<>();
            evidenceFiles.put("environment", "environment.json");
            evidenceFiles.put("reference", "reference.jsonl");
            evidenceFiles.put("aster", "aster.jsonl");
            evidenceFiles.put("cleanup", "cleanup.json");
            evidenceFiles.put("summary", "summary.json");

            Map<String, Object> summary = new LinkedHashMap<>();
            summary.put("case_id", cfg.caseId);
            summary.put("case_slug", cfg.caseSlug);
            summary.put("backend", cfg.backend);
            summary.put("run_id", cfg.runId);
            summary.put("passed", passed);
            summary.put("cleanup_ok", cleanupOk);
            summary.put("discovered", discoveredConfigs);
            summary.put("executed", executedConfigs);
            summary.put("effective", effectiveConfigs);
            summary.put("failed", failedConfigs);
            summary.put("exceptions", exceptionCount);
            summary.put("timeouts", 0);
            summary.put("skipped", 0);
            summary.put("assertions", assertionCount.get());
            summary.put("configs", configSummaries);
            summary.put("primary_error", primaryError);
            summary.put("cleanup_errors", cleanupErrors);
            summary.put("evidence_files", evidenceFiles);

            Files.writeString(
                cfg.evidenceDir.resolve("summary.json"),
                toPrettyJson(summary, redactor),
                StandardCharsets.UTF_8
            );
        }

        void writeJsonl(Path path, List<Map<String, Object>> events) throws IOException {
            StringBuilder sb = new StringBuilder();
            for (Map<String, Object> ev : events) {
                sb.append(toCompactJson(ev, redactor)).append('\n');
            }
            Files.writeString(
                path,
                sb.toString(),
                StandardCharsets.UTF_8,
                StandardOpenOption.CREATE,
                StandardOpenOption.TRUNCATE_EXISTING
            );
        }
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

    @SuppressWarnings("unchecked")
    public static void main(String[] args) throws Exception {
        String caseSlug = null;
        for (int i = 0; i < args.length; i++) {
            if ("--case".equals(args[i]) && i + 1 < args.length) {
                caseSlug = args[++i];
            } else {
                System.err.println("usage: Pg19Workflow.java --case {insert_null,update_delete,commit,rollback,error_recovery,threshold}");
                System.exit(2);
                return;
            }
        }
        if (caseSlug == null || !VALID_CASES.contains(caseSlug)) {
            System.err.println("invalid or missing --case: " + caseSlug);
            System.exit(2);
            return;
        }

        String configPathRaw = System.getenv("PG19_CONFIG");
        if (configPathRaw == null || configPathRaw.trim().isEmpty()) {
            System.err.println("PG19_CONFIG environment variable is required");
            System.exit(2);
            return;
        }
        Path configPath = Path.of(configPathRaw.trim());
        if (!configPath.isAbsolute() || !Files.isRegularFile(configPath)) {
            System.err.println("PG19_CONFIG must point to an existing absolute-path JSON file");
            System.exit(2);
            return;
        }

        String rawJson = Files.readString(configPath, StandardCharsets.UTF_8);
        Object parsed = JsonParser.parse(rawJson);
        if (!(parsed instanceof Map<?, ?>)) {
            System.err.println("PG19_CONFIG root must be a JSON object");
            System.exit(2);
            return;
        }

        RuntimeConfig cfg = new RuntimeConfig(caseSlug, (Map<String, Object>) parsed);
        Runner runner = new Runner(cfg);
        int code = runner.execute();
        System.exit(code);
    }
}
