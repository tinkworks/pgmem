package pgmem;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.DriverManager;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.concurrent.atomic.AtomicInteger;

/**
 * Test database: a pgmem server of its own (the {@code pgmem} binary: PGMEM_BIN or
 * target/release/pgmem), or, with PGMEM_CLIENT_DSN set to a PostgreSQL URL
 * (postgres://postgres@127.0.0.1:5432/postgres), a new database on that server.
 */
final class Db implements AutoCloseable {
  private static final AtomicInteger COUNTER = new AtomicInteger();

  private final Process child;
  private final Url url;
  private final Url admin;

  /** The parts of a postgres:// URL. pgjdbc takes the user as a property, not before the host. */
  private record Url(String user, String password, String hostPort, String database) {
    static Url parse(String dsn) {
      java.net.URI u = java.net.URI.create(dsn);
      String[] login = (u.getUserInfo() == null ? "postgres" : u.getUserInfo()).split(":", 2);
      int port = u.getPort() < 0 ? 5432 : u.getPort();
      return new Url(
          login[0],
          login.length > 1 ? login[1] : null,
          u.getHost() + ":" + port,
          u.getPath().substring(1));
    }

    Url withDatabase(String name) {
      return new Url(user, password, hostPort, name);
    }

    Connection connect(String... options) throws SQLException {
      Properties p = new Properties();
      p.setProperty("user", user);
      if (password != null) p.setProperty("password", password);
      for (int i = 0; i < options.length; i += 2) p.setProperty(options[i], options[i + 1]);
      return DriverManager.getConnection("jdbc:postgresql://" + hostPort + "/" + database, p);
    }
  }

  private Db(Process child, Url url, Url admin) {
    this.child = child;
    this.url = url;
    this.admin = admin;
  }

  static Db start() throws IOException, SQLException {
    String dsn = System.getenv("PGMEM_CLIENT_DSN");
    if (dsn != null && !dsn.isEmpty()) {
      Url admin = Url.parse(dsn);
      String name =
          "pgmem_client_" + ProcessHandle.current().pid() + "_" + COUNTER.getAndIncrement();
      try (Connection c = admin.connect()) {
        exec(c, "CREATE DATABASE " + name);
      }
      return new Db(null, admin.withDatabase(name), admin);
    }
    Process p =
        new ProcessBuilder(binary(), "--port", "0")
            .redirectError(ProcessBuilder.Redirect.INHERIT)
            .start();
    String line =
        new BufferedReader(new InputStreamReader(p.getInputStream(), StandardCharsets.UTF_8))
            .readLine();
    if (line == null) throw new IOException("pgmem exited early");
    return new Db(p, Url.parse(line.trim()), null);
  }

  private static String binary() {
    String bin = System.getenv("PGMEM_BIN");
    if (bin != null && !bin.isEmpty()) return bin;
    for (Path d = Path.of("").toAbsolutePath(); d != null; d = d.getParent()) {
      Path candidate = d.resolve("target/release/pgmem");
      if (Files.exists(candidate)) return candidate.toString();
    }
    return "pgmem";
  }

  /** A new connection; {@code options} are pgjdbc connection properties: name, value, ... */
  Connection connect(String... options) throws SQLException {
    return url.connect(options);
  }

  String name() {
    return url.database();
  }

  @Override
  public void close() throws SQLException {
    if (child != null) {
      child.destroyForcibly();
      return;
    }
    try (Connection c = admin.connect()) {
      exec(c, "DROP DATABASE IF EXISTS " + url.database() + " WITH (FORCE)");
    }
  }

  static void exec(Connection c, String... statements) throws SQLException {
    try (Statement s = c.createStatement()) {
      for (String sql : statements) s.execute(sql);
    }
  }

  /** Every row of the query, its columns as text joined with "|". */
  static List<String> query(Connection c, String sql) throws SQLException {
    try (Statement s = c.createStatement();
        ResultSet rs = s.executeQuery(sql)) {
      return rows(rs);
    }
  }

  /** The rest of {@code rs} as text joined with "|": the named columns, or all of them. */
  static List<String> rows(ResultSet rs, String... columns) throws SQLException {
    ResultSetMetaData md = rs.getMetaData();
    List<String> out = new ArrayList<>();
    while (rs.next()) {
      List<String> row = new ArrayList<>();
      if (columns.length == 0) {
        for (int i = 1; i <= md.getColumnCount(); i++) row.add(rs.getString(i));
      } else {
        for (String name : columns) row.add(rs.getString(name));
      }
      out.add(String.join("|", row.stream().map(String::valueOf).toList()));
    }
    return out;
  }
}
