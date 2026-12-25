package pgmem;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.SQLException;
import java.util.List;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/** The catalog queries behind pgjdbc's DatabaseMetaData, which Hibernate, Flyway and jOOQ call. */
class MetaDataTest {
  private Db db;
  private Connection c;
  private DatabaseMetaData md;

  @BeforeEach
  void open() throws Exception {
    db = Db.start();
    c = db.connect();
    Db.exec(
        c,
        "CREATE SCHEMA app",
        "CREATE TYPE app.mood AS ENUM ('sad', 'ok')",
        "CREATE DOMAIN app.posint AS int NOT NULL CHECK (VALUE > 0)",
        "CREATE TYPE app.pair AS (a int, b text)",
        "CREATE TABLE app.author (id serial PRIMARY KEY, email varchar(80) NOT NULL UNIQUE,"
            + " bio text DEFAULT 'none', born date, score numeric(8,3), m app.mood, p app.posint,"
            + " tags text[], big bigint GENERATED ALWAYS AS IDENTITY,"
            + " twice int GENERATED ALWAYS AS (1 + 1) STORED)",
        "COMMENT ON TABLE app.author IS 'who writes'",
        "COMMENT ON COLUMN app.author.email IS 'login'",
        "CREATE TABLE app.book (author_id int, no int, title text, editor_id int,"
            + " CONSTRAINT book_pk PRIMARY KEY (author_id, no),"
            + " CONSTRAINT book_author_fk FOREIGN KEY (author_id) REFERENCES app.author"
            + " ON DELETE CASCADE,"
            + " CONSTRAINT book_editor_fk FOREIGN KEY (editor_id) REFERENCES app.author (id)"
            + " ON DELETE SET NULL ON UPDATE RESTRICT DEFERRABLE INITIALLY DEFERRED)",
        "CREATE INDEX book_title ON app.book (lower(title), no DESC) WHERE no > 0",
        "CREATE VIEW app.titles AS SELECT title FROM app.book",
        "CREATE MATERIALIZED VIEW app.counts AS SELECT count(*) AS n FROM app.book",
        "CREATE SEQUENCE app.counter",
        "CREATE FUNCTION app.add(a int, b int DEFAULT 1) RETURNS int LANGUAGE sql"
            + " AS 'SELECT a + b'",
        "CREATE FUNCTION app.list(k int) RETURNS TABLE (x int, y text) LANGUAGE sql"
            + " AS 'SELECT k, ''y'''",
        "CREATE PROCEDURE app.act(v text) LANGUAGE plpgsql AS 'BEGIN END'",
        "COMMENT ON FUNCTION app.add(int, int) IS 'adds'");
    md = c.getMetaData();
  }

  @AfterEach
  void close() throws SQLException {
    try (Db d = db) {
      if (c != null) c.close();
    }
  }

  @Test
  void product() throws Exception {
    assertEquals("PostgreSQL", md.getDatabaseProductName());
    assertEquals(
        List.of(md.getDatabaseProductVersion()), Db.query(c, "SHOW server_version"));
    assertEquals(63, md.getMaxColumnNameLength());
    assertEquals(32, md.getMaxColumnsInIndex());
    assertEquals(List.of(md.getUserName()), Db.query(c, "SELECT current_user"));
    assertTrue(md.getSQLKeywords().contains("ilike"));
  }

  @Test
  void schemasAndCatalogs() throws Exception {
    assertEquals(
        List.of("app", "information_schema", "pg_catalog", "public"),
        Db.rows(md.getSchemas(), "TABLE_SCHEM").stream()
            .filter(s -> !s.startsWith("pg_toast") && !s.startsWith("pg_temp"))
            .toList());
    assertEquals(List.of("app"), Db.rows(md.getSchemas(null, "a%"), "TABLE_SCHEM"));
    assertTrue(Db.rows(md.getCatalogs()).contains(db.name()));
  }

  @Test
  void tables() throws Exception {
    String[] cols = {"TABLE_CAT", "TABLE_SCHEM", "TABLE_NAME", "TABLE_TYPE", "REMARKS"};
    assertEquals(
        List.of(
            "author|TABLE|who writes",
            "book|TABLE|null",
            "counts|MATERIALIZED VIEW|null",
            "titles|VIEW|null"),
        Db.rows(
            md.getTables(
                null, "app", "%", new String[] {"TABLE", "VIEW", "MATERIALIZED VIEW"}),
            "TABLE_NAME",
            "TABLE_TYPE",
            "REMARKS")
            .stream()
            .sorted()
            .toList());
    assertEquals(
        List.of(db.name() + "|app|author|TABLE|who writes"),
        Db.rows(md.getTables(null, "app", "auth%", null), cols).stream()
            .filter(r -> r.contains("|TABLE|"))
            .toList());
    assertEquals(
        List.of("author_big_seq", "author_id_seq", "counter"),
        Db.rows(md.getTables(null, "app", null, new String[] {"SEQUENCE"}), "TABLE_NAME"));
    assertEquals(
        List.of("pair"),
        Db.rows(md.getTables(null, "app", null, new String[] {"TYPE"}), "TABLE_NAME"));
    assertTrue(
        Db.rows(md.getTables(null, "pg_catalog", "pg_class", null), "TABLE_TYPE")
            .contains("SYSTEM TABLE"));
    assertTrue(Db.rows(md.getTableTypes()).contains("PARTITIONED TABLE"));
  }

  @Test
  void columns() throws Exception {
    assertEquals(
        List.of(
            "id|4|serial|10|0|0|null|nextval('app.author_id_seq'::regclass)|1|NO|YES|NO",
            "email|12|varchar|80|0|0|login|null|2|NO|NO|NO",
            "bio|12|text|2147483647|0|1|null|'none'::text|3|YES|NO|NO",
            "born|91|date|13|0|1|null|null|4|YES|NO|NO",
            "score|2|numeric|8|3|1|null|null|5|YES|NO|NO",
            "m|12|\"app\".\"mood\"|2147483647|0|1|null|null|6|YES|NO|NO",
            "p|2001|\"app\".\"posint\"|10|0|0|null|null|7|NO|NO|NO",
            "tags|2003|_text|2147483647|0|1|null|null|8|YES|NO|NO",
            "big|-5|int8|19|0|0|null|null|9|NO|YES|NO",
            "twice|4|int4|10|0|1|null|(1 + 1)|10|YES|NO|YES"),
        Db.rows(
            md.getColumns(null, "app", "author", "%"),
            "COLUMN_NAME",
            "DATA_TYPE",
            "TYPE_NAME",
            "COLUMN_SIZE",
            "DECIMAL_DIGITS",
            "NULLABLE",
            "REMARKS",
            "COLUMN_DEF",
            "ORDINAL_POSITION",
            "IS_NULLABLE",
            "IS_AUTOINCREMENT",
            "IS_GENERATEDCOLUMN"));
    assertEquals(
        List.of("titles|title"),
        Db.rows(md.getColumns(null, "app", "tit%", "t%"), "TABLE_NAME", "COLUMN_NAME"));
  }

  @Test
  void keys() throws Exception {
    assertEquals(
        List.of("author_id|1|book_pk", "no|2|book_pk"),
        Db.rows(md.getPrimaryKeys(null, "app", "book"), "COLUMN_NAME", "KEY_SEQ", "PK_NAME"));
    String[] fk = {
      "PKTABLE_NAME", "PKCOLUMN_NAME", "FKTABLE_NAME", "FKCOLUMN_NAME", "KEY_SEQ", "UPDATE_RULE",
      "DELETE_RULE", "FK_NAME", "PK_NAME", "DEFERRABILITY"
    };
    List<String> want =
        List.of(
            "author|id|book|author_id|1|3|0|book_author_fk|author_pkey|7",
            "author|id|book|editor_id|1|1|2|book_editor_fk|author_pkey|5");
    assertEquals(want, Db.rows(md.getImportedKeys(null, "app", "book"), fk));
    assertEquals(want, Db.rows(md.getExportedKeys(null, "app", "author"), fk));
    assertEquals(
        want, Db.rows(md.getCrossReference(null, "app", "author", null, "app", "book"), fk));
    assertEquals(List.of(), Db.rows(md.getImportedKeys(null, "app", "author"), fk));
    assertEquals(
        List.of("author_id|4|int4", "no|4|int4"),
        Db.rows(
            md.getBestRowIdentifier(null, "app", "book", DatabaseMetaData.bestRowSession, true),
            "COLUMN_NAME",
            "DATA_TYPE",
            "TYPE_NAME"));
  }

  @Test
  void indexes() throws Exception {
    String[] cols = {
      "NON_UNIQUE", "INDEX_NAME", "TYPE", "ORDINAL_POSITION", "COLUMN_NAME", "ASC_OR_DESC",
      "FILTER_CONDITION"
    };
    assertEquals(
        List.of(
            "f|book_pk|3|1|author_id|A|null",
            "f|book_pk|3|2|no|A|null",
            "t|book_title|3|1|lower(title)|A|(no > 0)",
            "t|book_title|3|2|no|D|(no > 0)"),
        Db.rows(md.getIndexInfo(null, "app", "book", false, true), cols));
    assertEquals(
        List.of("author_email_key", "author_pkey"),
        Db.rows(md.getIndexInfo(null, "app", "author", true, false), "INDEX_NAME"));
  }

  @Test
  void routines() throws Exception {
    assertEquals(
        List.of("add|adds|1", "list|null|2"),
        Db.rows(
            md.getFunctions(null, "app", "%"), "FUNCTION_NAME", "REMARKS", "FUNCTION_TYPE"));
    assertEquals(
        List.of("act|null|2"),
        Db.rows(
            md.getProcedures(null, "app", "%"), "PROCEDURE_NAME", "REMARKS", "PROCEDURE_TYPE"));
    assertEquals(
        List.of(
            "act|returnValue|4|1111|void",
            "act|v|1|12|text",
            "add|returnValue|4|4|int4",
            "add|a|1|4|int4",
            "add|b|1|4|int4",
            "list|k|1|4|int4",
            "list|x|4|4|int4",
            "list|y|4|12|text"),
        Db.rows(
            md.getFunctionColumns(null, "app", "%", "%"),
            "FUNCTION_NAME",
            "COLUMN_NAME",
            "COLUMN_TYPE",
            "DATA_TYPE",
            "TYPE_NAME"));
    assertEquals(
        List.of("act|returnValue|5|1111|void", "act|v|1|12|text"),
        Db.rows(
            md.getProcedureColumns(null, "app", "act", "v"),
            "PROCEDURE_NAME",
            "COLUMN_NAME",
            "COLUMN_TYPE",
            "DATA_TYPE",
            "TYPE_NAME"));
  }

  @Test
  void typesAndPrivileges() throws Exception {
    List<String> types =
        Db.rows(
            md.getTypeInfo(), "TYPE_NAME", "DATA_TYPE", "PRECISION", "AUTO_INCREMENT", "SEARCHABLE");
    assertTrue(types.contains("int4|4|0|f|3"), types.toString());
    assertTrue(types.contains("numeric|2|1000|f|3"), types.toString());
    assertTrue(types.contains("bigserial|-5|0|t|3"), types.toString());
    assertEquals(
        List.of("posint|2001|4", "pair|2002|null"),
        Db.rows(md.getUDTs(null, "app", "p%", null), "TYPE_NAME", "DATA_TYPE", "BASE_TYPE"));

    Db.exec(c, "GRANT SELECT ON app.book TO PUBLIC", "GRANT UPDATE (title) ON app.book TO PUBLIC");
    List<String> table =
        Db.rows(
            md.getTablePrivileges(null, "app", "book"), "GRANTEE", "PRIVILEGE", "IS_GRANTABLE");
    assertTrue(table.contains("PUBLIC|SELECT|NO"), table.toString());
    assertTrue(table.contains(md.getUserName() + "|INSERT|YES"), table.toString());
    List<String> column =
        Db.rows(
            md.getColumnPrivileges(null, "app", "book", "title"),
            "GRANTEE",
            "PRIVILEGE",
            "IS_GRANTABLE");
    assertTrue(column.contains("PUBLIC|UPDATE|NO"), column.toString());
  }
}
