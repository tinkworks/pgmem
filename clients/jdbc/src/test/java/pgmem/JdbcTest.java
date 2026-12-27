package pgmem;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.StringReader;
import java.io.StringWriter;
import java.math.BigDecimal;
import java.sql.Array;
import java.sql.BatchUpdateException;
import java.sql.CallableStatement;
import java.sql.Connection;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.SQLWarning;
import java.sql.Savepoint;
import java.sql.Statement;
import java.sql.Types;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.List;
import java.util.UUID;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import org.postgresql.PGConnection;
import org.postgresql.PGNotification;
import org.postgresql.PGStatement;
import org.postgresql.copy.CopyManager;
import org.postgresql.util.PGInterval;
import org.postgresql.util.PGobject;
import org.postgresql.util.PSQLException;
import org.postgresql.util.ServerErrorMessage;

/**
 * pgjdbc: server-side prepared statements after prepareThreshold, binary and text transfer, batches,
 * generated keys, COPY, transactions and savepoints, cursors, function calls and errors.
 */
class JdbcTest {
  private Db db;
  private Connection c;

  @BeforeEach
  void open() throws Exception {
    db = Db.start();
    c = db.connect();
    Db.exec(c, "CREATE TABLE t (id serial PRIMARY KEY, name text NOT NULL UNIQUE, n int)");
  }

  @AfterEach
  void close() throws Exception {
    try (Db d = db) {
      if (c != null) c.close();
    }
  }

  private static PGobject json(String type, String value) throws SQLException {
    PGobject o = new PGobject();
    o.setType(type);
    o.setValue(value);
    return o;
  }

  @Test
  void serverPreparesAtTheThreshold() throws Exception {
    String named = "SELECT statement, parameter_types::text FROM pg_prepared_statements";
    try (Connection p = db.connect("prepareThreshold", "3");
        PreparedStatement s = p.prepareStatement("SELECT ?::int + 1")) {
      for (int i = 1; i <= 5; i++) {
        s.setInt(1, i);
        // whether this execution is going to use a server-side statement
        assertEquals(i >= 3, s.unwrap(PGStatement.class).isUseServerPrepare(), "execution " + i);
        try (ResultSet rs = s.executeQuery()) {
          assertTrue(rs.next());
          assertEquals(i + 1, rs.getInt(1));
        }
        assertEquals(
            i >= 3 ? List.of("SELECT $1::int + 1|{integer}") : List.of(), Db.query(p, named));
      }
      // another parameter type: pgjdbc prepares the statement again
      s.setLong(1, 41);
      try (ResultSet rs = s.executeQuery()) {
        assertTrue(rs.next());
        assertEquals(42, rs.getInt(1));
      }
      assertEquals(List.of("SELECT $1::int + 1|{bigint}"), Db.query(p, named));
    }
  }

  @Test
  void preparedStatementSurvivesDdlAndDeallocate() throws Exception {
    try (Connection p = db.connect("prepareThreshold", "1", "autosave", "conservative");
        PreparedStatement s = p.prepareStatement("SELECT * FROM t WHERE id > ?")) {
      s.setInt(1, 0);
      s.executeQuery().close();
      Db.exec(p, "INSERT INTO t (name, n) VALUES ('a', 1)", "ALTER TABLE t ADD COLUMN extra text");
      // 0A000 "cached plan must not change result type": with autosave pgjdbc prepares again
      p.setAutoCommit(false);
      try (ResultSet rs = s.executeQuery()) {
        assertEquals(4, rs.getMetaData().getColumnCount());
        assertEquals(List.of("1|a|1|null"), Db.rows(rs));
      }
      p.commit();
      Db.exec(p, "DEALLOCATE ALL");
      try (ResultSet rs = s.executeQuery()) {
        assertEquals(List.of("1|a|1|null"), Db.rows(rs));
      }
      p.commit();
    }
    // without autosave the error reaches the caller
    try (Connection p = db.connect("prepareThreshold", "1", "autosave", "never")) {
      p.setAutoCommit(false);
      try (PreparedStatement s = p.prepareStatement("SELECT * FROM t WHERE id > ?")) {
        s.setInt(1, 0);
        s.executeQuery().close();
        p.commit();
        // from another session: pgjdbc forgets its statements after DDL of its own
        Db.exec(c, "ALTER TABLE t DROP COLUMN extra");
        PSQLException e = assertThrows(PSQLException.class, s::executeQuery);
        assertEquals("0A000", e.getSQLState());
        assertEquals(
            "cached plan must not change result type", e.getServerErrorMessage().getMessage());
        p.rollback();
      }
    }
  }

  /** -1 asks for binary results from the first execution, 0 never prepares and stays with text. */
  @ParameterizedTest
  @ValueSource(strings = {"-1", "0", "1"})
  void valuesRoundTrip(String threshold) throws Exception {
    try (Connection p = db.connect("prepareThreshold", threshold, "binaryTransfer", "true")) {
      Object[][] cases = {
        {"int2", 7, 7},
        {"int4", -42, -42},
        {"int8", 9007199254740993L, 9007199254740993L},
        {"float4", 1.25f, 1.25f},
        {"float8", 1.5, 1.5},
        {"float8", Double.POSITIVE_INFINITY, Double.POSITIVE_INFINITY},
        {"numeric", new BigDecimal("12345.67890"), new BigDecimal("12345.67890")},
        {"numeric", new BigDecimal("-0.000001"), new BigDecimal("-0.000001")},
        {"numeric", new BigDecimal("1e30"), new BigDecimal("1000000000000000000000000000000")},
        {"bool", true, true},
        {"text", "héllo ' \" \\ 日本", "héllo ' \" \\ 日本"},
        {"varchar", "", ""},
        {"uuid", UUID.fromString("550e8400-e29b-41d4-a716-446655440000"), null},
        {"date", LocalDate.of(2024, 3, 5), null},
        {"date", LocalDate.of(1, 1, 1), null},
        {"time", LocalTime.of(4, 5, 6, 500000000), null},
        {"timestamp", LocalDateTime.of(2024, 3, 5, 6, 7, 8, 123456000), null},
        {
          "timestamptz",
          OffsetDateTime.of(2024, 3, 5, 6, 7, 8, 0, ZoneOffset.ofHours(2)),
          OffsetDateTime.of(2024, 3, 5, 4, 7, 8, 0, ZoneOffset.UTC)
        },
        {"interval", new PGInterval("1 mon 2 days 03:04:05.5"), null},
        {"jsonb", json("jsonb", "{\"a\": [1, null]}"), null},
        {"json", json("json", "{\"b\":1,  \"a\":2}"), null},
        {"inet", json("inet", "10.0.0.1/24"), null},
      };
      for (Object[] v : cases) {
        Object want = v[2] == null ? v[1] : v[2];
        try (PreparedStatement s = p.prepareStatement("SELECT ?::" + v[0])) {
          s.setObject(1, v[1]);
          // twice: the second execution of a server-prepared statement reads binary results
          for (int run = 0; run < 2; run++) {
            try (ResultSet rs = s.executeQuery()) {
              assertTrue(rs.next());
              Object got =
                  want instanceof PGobject || want instanceof Integer
                      ? rs.getObject(1)
                      : rs.getObject(1, want.getClass());
              assertEquals(want, got, v[0] + " run " + run);
              assertFalse(rs.wasNull());
            }
          }
          s.setNull(1, Types.NULL);
          try (ResultSet rs = s.executeQuery()) {
            assertTrue(rs.next());
            assertNull(rs.getObject(1), v[0].toString());
            assertTrue(rs.wasNull());
          }
        }
      }
      byte[] bytes = {0, 1, (byte) 0xff, '\\', '\''};
      try (PreparedStatement s = p.prepareStatement("SELECT ?::bytea")) {
        s.setBytes(1, bytes);
        for (int run = 0; run < 2; run++) {
          try (ResultSet rs = s.executeQuery()) {
            assertTrue(rs.next());
            assertArrayEquals(bytes, rs.getBytes(1));
          }
        }
      }
    }
  }

  @ParameterizedTest
  @ValueSource(strings = {"-1", "0"})
  void arrays(String threshold) throws Exception {
    try (Connection p = db.connect("prepareThreshold", threshold)) {
      Object[][] cases = {
        {"int4", new Integer[] {1, null, 3}},
        {"int8", new Long[] {1L, 1L << 40}},
        {"text", new String[] {"a", "b,c", null, "d\"e", "", "NULL"}},
        {"float8", new Double[] {1.5, -2.5}},
        {"bool", new Boolean[] {true, false, null}},
        {"numeric", new BigDecimal[] {new BigDecimal("1.50")}},
        {"uuid", new UUID[] {new UUID(1, 2)}},
        {"int4", new Integer[][] {{1, 2}, {3, 4}}},
        {"int4", new Integer[] {}},
      };
      for (Object[] v : cases) {
        Array in = p.createArrayOf((String) v[0], (Object[]) v[1]);
        try (PreparedStatement s = p.prepareStatement("SELECT ?::" + v[0] + "[]")) {
          s.setArray(1, in);
          try (ResultSet rs = s.executeQuery()) {
            assertTrue(rs.next());
            Array out = rs.getArray(1);
            assertEquals(v[0], out.getBaseTypeName());
            assertArrayEquals((Object[]) v[1], (Object[]) out.getArray());
          }
        }
      }
      try (PreparedStatement s =
          p.prepareStatement("SELECT x FROM generate_series(1, 5) x WHERE x = ANY (?)")) {
        s.setObject(1, new int[] {2, 4, 9});
        assertEquals(List.of("2", "4"), Db.rows(s.executeQuery()));
      }
    }
  }

  @ParameterizedTest
  @ValueSource(strings = {"simple", "extended", "extendedForPrepared", "extendedCacheEverything"})
  void queryModes(String mode) throws Exception {
    try (Connection p = db.connect("preferQueryMode", mode, "prepareThreshold", "1")) {
      try (PreparedStatement s = p.prepareStatement("INSERT INTO t (name, n) VALUES (?, ?)")) {
        for (int i = 0; i < 3; i++) {
          s.setString(1, "it's " + i);
          if (i == 2) s.setNull(2, Types.INTEGER);
          else s.setInt(2, -i);
          assertEquals(1, s.executeUpdate());
        }
      }
      assertEquals(
          List.of("it's 0|0", "it's 1|-1", "it's 2|null"),
          Db.query(p, "SELECT name, n FROM t ORDER BY id"));
      // several statements in one string: a result each
      try (Statement s = p.createStatement()) {
        assertTrue(s.execute("SELECT 1; UPDATE t SET n = 5; SELECT 'x;y'"));
        assertEquals(List.of("1"), Db.rows(s.getResultSet()));
        assertFalse(s.getMoreResults());
        assertEquals(3, s.getUpdateCount());
        assertTrue(s.getMoreResults());
        assertEquals(List.of("x;y"), Db.rows(s.getResultSet()));
        assertFalse(s.getMoreResults());
        assertEquals(-1, s.getUpdateCount());
      }
    }
  }

  @ParameterizedTest
  @ValueSource(booleans = {false, true})
  void batches(boolean rewrite) throws Exception {
    try (Connection p = db.connect("reWriteBatchedInserts", String.valueOf(rewrite))) {
      p.setAutoCommit(false);
      try (PreparedStatement s = p.prepareStatement("INSERT INTO t (name, n) VALUES (?, ?)")) {
        for (int i = 0; i < 300; i++) {
          s.setString(1, "b" + i);
          s.setInt(2, i);
          s.addBatch();
        }
        int[] counts = s.executeBatch();
        assertEquals(300, counts.length);
        for (int n : counts) assertEquals(rewrite ? Statement.SUCCESS_NO_INFO : 1, n);
      }
      p.commit();
      assertEquals(List.of("300|44850"), Db.query(p, "SELECT count(*), sum(n) FROM t"));
      p.commit();

      try (Statement s = p.createStatement()) {
        s.addBatch("UPDATE t SET n = 0 WHERE n < 10");
        s.addBatch("DELETE FROM t WHERE n >= 100");
        s.addBatch("CREATE TABLE u (x int)");
        assertArrayEquals(new int[] {10, 200, 0}, s.executeBatch());
      }
      p.commit();

      try (PreparedStatement s = p.prepareStatement("INSERT INTO t (name) VALUES (?)")) {
        for (String name : new String[] {"new", "b1", "newer"}) {
          s.setString(1, name);
          s.addBatch();
        }
        BatchUpdateException e = assertThrows(BatchUpdateException.class, s::executeBatch);
        assertEquals("23505", e.getSQLState());
      }
      p.rollback();
      assertEquals(List.of("0"), Db.query(p, "SELECT count(*) FROM t WHERE name LIKE 'new%'"));
      p.rollback();
    }
  }

  @Test
  void generatedKeysAndReturning() throws Exception {
    try (PreparedStatement s =
        c.prepareStatement(
            "INSERT INTO t (name, n) VALUES (?, 1), (?, 2)", Statement.RETURN_GENERATED_KEYS)) {
      s.setString(1, "a");
      s.setString(2, "b");
      assertEquals(2, s.executeUpdate());
      assertEquals(List.of("1|a|1", "2|b|2"), Db.rows(s.getGeneratedKeys()));
    }
    try (PreparedStatement s =
        c.prepareStatement("INSERT INTO t (name) VALUES (?)", new String[] {"id"})) {
      for (String name : new String[] {"c", "d"}) {
        s.setString(1, name);
        s.addBatch();
      }
      assertArrayEquals(new int[] {1, 1}, s.executeBatch());
      assertEquals(List.of("3", "4"), Db.rows(s.getGeneratedKeys()));
    }
    assertEquals(List.of("4"), Db.query(c, "DELETE FROM t WHERE name = 'd' RETURNING id"));
  }

  @Test
  void resultSetMetaData() throws Exception {
    Db.exec(c, "CREATE TABLE m (id bigint PRIMARY KEY, v varchar(20) NOT NULL, d numeric(10,2))");
    try (PreparedStatement s =
        c.prepareStatement("SELECT id, v AS label, d, count(*) OVER () FROM m WHERE id = ?")) {
      assertEquals(1, s.getParameterMetaData().getParameterCount());
      assertEquals("int8", s.getParameterMetaData().getParameterTypeName(1));
      ResultSetMetaData md = s.getMetaData(); // Describe, without executing
      assertEquals(4, md.getColumnCount());
      assertEquals("label", md.getColumnLabel(2));
      assertEquals("v", ((org.postgresql.PGResultSetMetaData) md).getBaseColumnName(2));
      assertEquals("m", md.getTableName(2));
      assertEquals("public", ((org.postgresql.PGResultSetMetaData) md).getBaseSchemaName(2));
      assertEquals(Types.VARCHAR, md.getColumnType(2));
      assertEquals(20, md.getPrecision(2));
      assertEquals(10, md.getPrecision(3));
      assertEquals(2, md.getScale(3));
      assertEquals(ResultSetMetaData.columnNoNulls, md.isNullable(2));
      assertEquals(ResultSetMetaData.columnNullable, md.isNullable(3));
      assertEquals(ResultSetMetaData.columnNullableUnknown, md.isNullable(4));
      assertFalse(md.isAutoIncrement(1));
      assertEquals("", md.getTableName(4));
    }
    try (Statement s = c.createStatement();
        ResultSet rs = s.executeQuery("SELECT id FROM t")) {
      assertTrue(rs.getMetaData().isAutoIncrement(1));
      assertEquals("serial", rs.getMetaData().getColumnTypeName(1));
    }
  }

  @Test
  void transactionsAndSavepoints() throws Exception {
    c.setAutoCommit(false);
    Db.exec(c, "INSERT INTO t (name) VALUES ('x')");
    try (Connection other = db.connect()) {
      assertEquals(List.of("0"), Db.query(other, "SELECT count(*) FROM t"));
      c.commit();
      assertEquals(List.of("1"), Db.query(other, "SELECT count(*) FROM t"));
    }
    Savepoint sp = c.setSavepoint("sp 1");
    assertThrows(SQLException.class, () -> Db.exec(c, "INSERT INTO t (name) VALUES ('x')"));
    PSQLException aborted = assertThrows(PSQLException.class, () -> Db.query(c, "SELECT 1"));
    assertEquals("25P02", aborted.getSQLState());
    c.rollback(sp);
    Db.exec(c, "INSERT INTO t (name) VALUES ('y')");
    c.releaseSavepoint(sp);
    c.commit();
    assertEquals(List.of("x", "y"), Db.query(c, "SELECT name FROM t ORDER BY name"));
    c.rollback();

    c.setTransactionIsolation(Connection.TRANSACTION_SERIALIZABLE);
    assertEquals(Connection.TRANSACTION_SERIALIZABLE, c.getTransactionIsolation());
    assertEquals(List.of("serializable"), Db.query(c, "SHOW transaction_isolation"));
    c.commit();
    c.setReadOnly(true);
    PSQLException ro = assertThrows(PSQLException.class, () -> Db.exec(c, "DELETE FROM t"));
    assertEquals("25006", ro.getSQLState());
    c.rollback();
    c.setReadOnly(false);
    c.setAutoCommit(true);
  }

  @Test
  void autosaveKeepsTheTransaction() throws Exception {
    try (Connection p = db.connect("autosave", "always")) {
      p.setAutoCommit(false);
      Db.exec(p, "INSERT INTO t (name) VALUES ('kept')");
      assertThrows(SQLException.class, () -> Db.exec(p, "INSERT INTO t (name) VALUES ('kept')"));
      Db.exec(p, "INSERT INTO t (name) VALUES ('also')");
      p.commit();
    }
    assertEquals(List.of("also", "kept"), Db.query(c, "SELECT name FROM t ORDER BY name"));
  }

  @Test
  void fetchSizeReadsThroughAPortal() throws Exception {
    c.setAutoCommit(false);
    try (PreparedStatement s = c.prepareStatement("SELECT x FROM generate_series(1, ?) x")) {
      s.setInt(1, 25);
      s.setFetchSize(10);
      try (ResultSet rs = s.executeQuery()) {
        int sum = 0;
        while (rs.next()) {
          sum += rs.getInt(1);
          // another statement between two fetches leaves the portal open
          if (rs.getInt(1) == 5) assertEquals(List.of("1"), Db.query(c, "SELECT 1"));
        }
        assertEquals(325, sum);
      }
      s.setMaxRows(7);
      assertEquals(7, Db.rows(s.executeQuery()).size());
    }
    c.commit();
  }

  @Test
  void scrollableAndUpdatableResultSets() throws Exception {
    Db.exec(c, "INSERT INTO t (name, n) VALUES ('a', 1), ('b', 2), ('c', 3)");
    try (Statement s =
            c.createStatement(ResultSet.TYPE_SCROLL_INSENSITIVE, ResultSet.CONCUR_UPDATABLE);
        ResultSet rs = s.executeQuery("SELECT id, name, n FROM t ORDER BY id")) {
      assertTrue(rs.absolute(2));
      rs.updateInt("n", 20);
      rs.updateRow();
      assertTrue(rs.last());
      rs.deleteRow();
      rs.moveToInsertRow();
      rs.updateString("name", "d");
      rs.insertRow();
      assertTrue(rs.first());
      assertEquals("a", rs.getString("name"));
      rs.refreshRow();
    }
    assertEquals(
        List.of("1|a|1", "2|b|20", "4|d|null"), Db.query(c, "SELECT * FROM t ORDER BY id"));
  }

  @Test
  void copy() throws Exception {
    CopyManager cm = c.unwrap(PGConnection.class).getCopyAPI();
    assertEquals(
        2, cm.copyIn("COPY t (name, n) FROM STDIN", new StringReader("a\t1\nb\\\\\t\\N\n")));
    assertEquals(
        1,
        cm.copyIn(
            "COPY t (name, n) FROM STDIN (FORMAT csv, HEADER)", new StringReader("x,y\n\"c,\",3")));
    StringWriter out = new StringWriter();
    assertEquals(3, cm.copyOut("COPY (SELECT name, n FROM t ORDER BY id) TO STDOUT CSV", out));
    assertEquals("a,1\nb\\,\n\"c,\",3\n", out.toString());
    PSQLException e =
        assertThrows(
            PSQLException.class,
            () -> cm.copyIn("COPY t (name, n) FROM STDIN", new StringReader("d\tnope\n")));
    assertEquals("22P02", e.getSQLState());
    assertEquals("COPY t, line 1, column n: \"nope\"", e.getServerErrorMessage().getWhere());
    assertEquals(List.of("3"), Db.query(c, "SELECT count(*) FROM t"));
  }

  @Test
  void callableStatements() throws Exception {
    Db.exec(
        c,
        "CREATE FUNCTION add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'",
        "CREATE FUNCTION split(v text, OUT l text, OUT r int) LANGUAGE plpgsql AS"
            + " $$ BEGIN l := upper(v); r := length(v); END $$");
    try (CallableStatement s = c.prepareCall("{? = call add(?, ?)}")) {
      s.registerOutParameter(1, Types.INTEGER);
      s.setInt(2, 2);
      s.setInt(3, 40);
      s.execute();
      assertEquals(42, s.getInt(1));
    }
    try (CallableStatement s = c.prepareCall("{call split(?, ?, ?)}")) {
      s.setString(1, "abc");
      s.registerOutParameter(2, Types.VARCHAR);
      s.registerOutParameter(3, Types.INTEGER);
      s.execute();
      assertEquals("ABC", s.getString(2));
      assertEquals(3, s.getInt(3));
    }
    // JDBC escapes
    assertEquals(
        List.of("2024-03-05|ab|3"),
        Db.query(c, "SELECT {d '2024-03-05'}, {fn concat('a', 'b')}, {fn length('abc')}"));
  }

  @Test
  void errors() throws Exception {
    Db.exec(c, "INSERT INTO t (name) VALUES ('dup')");
    PSQLException e =
        assertThrows(
            PSQLException.class, () -> Db.exec(c, "INSERT INTO t (name) VALUES ('dup')"));
    ServerErrorMessage m = e.getServerErrorMessage();
    assertEquals("23505", e.getSQLState());
    assertEquals("ERROR", m.getSeverity());
    assertEquals("duplicate key value violates unique constraint \"t_name_key\"", m.getMessage());
    assertEquals("Key (name)=(dup) already exists.", m.getDetail());
    assertEquals("t_name_key", m.getConstraint());
    assertEquals("public.t", m.getSchema() + "." + m.getTable());

    String[][] cases = {
      {"SELECT 1/0", "22012", "0"},
      {"SELECT * FROM nope", "42P01", "15"},
      {"SELECT nope FROM t", "42703", "8"},
      {"SELECT 'x'::int", "22P02", "8"},
      {"SELEC 1", "42601", "1"},
      {"SELECT nofunc()", "42883", "8"},
      {"INSERT INTO t (name) VALUES (NULL)", "23502", "0"},
    };
    for (String[] k : cases) {
      PSQLException x = assertThrows(PSQLException.class, () -> Db.exec(c, k[0]));
      assertEquals(k[1], x.getSQLState(), k[0]);
      assertEquals(Integer.parseInt(k[2]), x.getServerErrorMessage().getPosition(), k[0]);
    }
    try (PreparedStatement s = c.prepareStatement("SELECT ?::int")) {
      s.setString(1, "abc");
      PSQLException x = assertThrows(PSQLException.class, s::executeQuery);
      assertEquals("22P02", x.getSQLState());
    }
  }

  @Test
  void warnings() throws Exception {
    try (Statement s = c.createStatement()) {
      s.execute("DO $$ BEGIN RAISE NOTICE 'one'; RAISE WARNING 'two'; END $$");
      SQLWarning w = s.getWarnings();
      assertEquals("one", w.getMessage());
      assertEquals("00000", w.getSQLState());
      assertEquals("two", w.getNextWarning().getMessage());
      assertEquals("01000", w.getNextWarning().getSQLState());
    }
  }

  @Test
  void timeoutAndCancel() throws Exception {
    try (Statement s = c.createStatement()) {
      s.setQueryTimeout(1); // pgjdbc sends a cancel request from a timer
      PSQLException e =
          assertThrows(PSQLException.class, () -> s.execute("SELECT pg_sleep(30)"));
      assertEquals("57014", e.getSQLState());
      s.setQueryTimeout(0);
      assertTrue(s.execute("SELECT 1"));
    }
    assertTrue(c.isValid(5));
  }

  @Test
  void notifications() throws Exception {
    PGConnection listener = c.unwrap(PGConnection.class);
    Db.exec(c, "LISTEN chan");
    try (Connection sender = db.connect()) {
      Db.exec(sender, "NOTIFY chan, 'hello'");
    }
    PGNotification[] got = listener.getNotifications(5000);
    assertEquals(1, got.length);
    assertEquals("chan", got[0].getName());
    assertEquals("hello", got[0].getParameter());
  }

  @Test
  void sessionSettings() throws Exception {
    try (Connection p =
        db.connect(
            "currentSchema", "s1,public", "ApplicationName", "suite", "options", "-c work_mem=8MB")) {
      Db.exec(p, "CREATE SCHEMA s1", "CREATE TABLE here (x int)");
      assertEquals("s1", p.getSchema());
      assertEquals(
          List.of("s1|suite|8MB"),
          Db.query(
              p,
              "SELECT (SELECT schemaname FROM pg_tables WHERE tablename = 'here'),"
                  + " current_setting('application_name'), current_setting('work_mem')"));
      p.setSchema("public");
      assertEquals("public", p.getSchema());
      assertEquals(db.name(), p.getCatalog());
      p.setClientInfo("ApplicationName", "renamed");
      assertEquals(List.of("renamed"), Db.query(p, "SHOW application_name"));
    }
  }
}
