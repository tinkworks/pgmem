//! Seeded SQL: SELECT, DML and DDL over a few table shapes. The same seed, case number and
//! server answers always give the same statements; [`crate::differential`] runs them.
//!
//! Every statement must have one right answer, so the generator leaves out what PostgreSQL
//! itself leaves open:
//! - rows are compared in any order unless the ORDER BY is total;
//! - a value equal to another but printed differently (`1.0` and `1.00`, `1 day` and
//!   `24:00:00`) is cast to text before it is grouped, deduplicated or compared by min/max;
//! - at most one expression per statement can fail on some rows only, and never in a condition
//!   or below a LIMIT: which of several failures comes first depends on the plan. For the same
//!   reason it fails in one way only, whatever the row;
//! - in a transaction no index key can fail: PostgreSQL also computes the keys of row versions the
//!   transaction replaced, but not of those it could update in place (HOT), which depends on the
//!   space left in the page.

/// xorshift64*, seeded through splitmix64 so that neighbouring cases have unrelated streams.
pub struct Rng(u64);

impl Rng {
    pub fn for_case(seed: u64, case: u64) -> Rng {
        let mut z = seed ^ case.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Rng((z ^ (z >> 31)).max(1))
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap_or(0)
    }

    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.below(of.len())]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Int,
    Big,
    Num,
    Float,
    Text,
    Bool,
    Date,
    Ts,
    Interval,
    Json,
    IntArr,
}

use Ty::{Big, Bool, Date, Float, Int, IntArr, Interval, Json, Num, Text, Ts};

const ALL: [Ty; 11] = [Int, Big, Num, Float, Text, Bool, Date, Ts, Interval, Json, IntArr];

impl Ty {
    fn sql(self) -> &'static str {
        match self {
            Int => "integer",
            Big => "bigint",
            Num => "numeric",
            Float => "double precision",
            Text => "text",
            Bool => "boolean",
            Date => "date",
            Ts => "timestamp without time zone",
            Interval => "interval",
            Json => "jsonb",
            IntArr => "integer[]",
        }
    }

    /// The type a column's `format_type` names; None for one the generator doesn't write.
    fn from_format(name: &str) -> Option<Ty> {
        let base = name.split('(').next().unwrap_or(name);
        if base == "character varying" {
            return Some(Text);
        }
        ALL.into_iter().find(|t| t.sql() == base)
    }

    /// Whether two equal values can print differently.
    fn ambiguous(self) -> bool {
        matches!(self, Num | Float | Interval | Json)
    }
}

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub ty: Ty,
}

/// A table or view as the reference server describes it, columns in order.
#[derive(Clone, Debug)]
pub struct Relation {
    pub name: String,
    /// `pg_class.relkind`: `r`, `p` or `v`.
    pub kind: String,
    pub columns: Vec<Column>,
}

/// The query whose rows [`schema`] reads: every relation of the case but the partitions.
pub const SCHEMA_SQL: &str = "SELECT c.relname, c.relkind, a.attname, format_type(a.atttypid, a.atttypmod) \
     FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid \
     WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind IN ('r', 'p', 'v') AND NOT c.relispartition \
     AND a.attnum > 0 AND NOT a.attisdropped ORDER BY c.relname, a.attnum";

pub fn schema(rows: &[Vec<String>]) -> Vec<Relation> {
    let mut out: Vec<Relation> = Vec::new();
    for row in rows {
        let [table, kind, column, ty] = row.as_slice() else { continue };
        if out.last().is_none_or(|r| r.name != *table) {
            out.push(Relation { name: table.clone(), kind: kind.clone(), columns: Vec::new() });
        }
        if let (Some(ty), Some(r)) = (Ty::from_format(ty), out.last_mut()) {
            r.columns.push(Column { name: column.clone(), ty });
        }
    }
    out
}

/// A statement, and whether the order of its rows is part of the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    pub ordered: bool,
}

impl Statement {
    fn new(sql: impl Into<String>) -> Statement {
        Statement { sql: sql.into(), ordered: false }
    }
}

/// The columns an expression may use: the text that names each, and its type.
type Scope = Vec<(String, Ty)>;

pub struct Generator {
    rng: Rng,
    /// Probes owed after a change: what the tables or the catalog hold now.
    probes: Vec<Statement>,
    /// Whether this statement may still use an expression that fails on some rows only.
    risk: bool,
    /// Whether the case runs inside one transaction.
    in_transaction: bool,
    /// Whether a statement may have left an old version of a row. `CREATE INDEX` computes its
    /// expressions for those too, as long as some snapshot on the server may still see them.
    old_rows: bool,
    /// Names new columns, constraints, indexes and views.
    named: usize,
}

impl Generator {
    pub fn new(rng: Rng) -> Generator {
        Generator { rng, probes: Vec::new(), risk: false, in_transaction: false, old_rows: false, named: 0 }
    }

    /// Decides whether the case runs inside one transaction. Call it first.
    pub fn begin(&mut self) -> bool {
        self.in_transaction = self.rng.chance(30);
        self.in_transaction
    }

    fn name(&mut self, prefix: &str) -> String {
        self.named += 1;
        format!("{prefix}{}", self.named)
    }

    // ---- table shapes ----

    /// The statements that create and fill the case's tables.
    pub fn setup(&mut self) -> Vec<Statement> {
        let mut out = match self.rng.below(4) {
            0 => self.plain(),
            1 => self.family(),
            2 => self.partitioned(),
            _ => self.generated(),
        };
        out.push(Statement::new("CREATE TABLE u (id int PRIMARY KEY, a int, s text)"));
        out.push(self.fill("u", &[("id", Int), ("a", Int), ("s", Text)], 5));
        out
    }

    /// An INSERT of `rows` rows whose first column counts from 1.
    fn fill(&mut self, table: &str, columns: &[(&str, Ty)], rows: usize) -> Statement {
        let rows: Vec<String> = (1..=rows)
            .map(|i| {
                let rest: Vec<String> = columns[1..].iter().map(|(_, ty)| self.literal(*ty)).collect();
                format!("({i}, {})", rest.join(", "))
            })
            .collect();
        let names: Vec<&str> = columns.iter().map(|(n, _)| *n).collect();
        Statement::new(format!("INSERT INTO {table} ({}) VALUES {}", names.join(", "), rows.join(", ")))
    }

    /// One table with a primary key and a column of most types.
    fn plain(&mut self) -> Vec<Statement> {
        let mut columns = vec![("id", Int)];
        for c in [
            ("a", Int),
            ("b", Big),
            ("n", Num),
            ("f", Float),
            ("s", Text),
            ("ok", Bool),
            ("d", Date),
            ("ts", Ts),
            ("iv", Interval),
            ("j", Json),
            ("arr", IntArr),
        ] {
            if self.rng.chance(60) {
                columns.push(c);
            }
        }
        if columns.len() == 1 {
            columns.push(("a", Int));
        }
        let defs: Vec<String> = columns[1..]
            .iter()
            .map(|(n, ty)| {
                let ty = if *ty == Num { "numeric(10,2)" } else { ty.sql() };
                format!("{n} {ty}")
            })
            .collect();
        vec![Statement::new(format!("CREATE TABLE t (id int PRIMARY KEY, {})", defs.join(", "))), self.fill("t", &columns, 8)]
    }

    /// A parent and a child with every kind of constraint.
    fn family(&mut self) -> Vec<Statement> {
        const ACTIONS: [&str; 5] = ["NO ACTION", "RESTRICT", "CASCADE", "SET NULL", "SET DEFAULT"];
        let (delete, update) = (self.rng.pick(&ACTIONS), self.rng.pick(&ACTIONS));
        let children: Vec<String> = (1..=7)
            .map(|i| {
                let parent = if self.rng.chance(15) { "NULL".to_owned() } else { (1 + self.rng.below(5)).to_string() };
                format!("({i}, {parent}, {}, {})", self.rng.below(9), self.rng.pick(&["'x'", "'yy'", "NULL", "''"]))
            })
            .collect();
        vec![
            Statement::new("CREATE TABLE p (id int PRIMARY KEY, name text UNIQUE, amt numeric(8,2) DEFAULT 1.50 CHECK (amt >= 0))"),
            Statement::new(format!(
                "CREATE TABLE c (id int PRIMARY KEY, p_id int DEFAULT 1 REFERENCES p ON DELETE {delete} ON UPDATE {update}, \
                 qty int NOT NULL DEFAULT 1, note varchar(5), CONSTRAINT c_qty CHECK (qty < 100))"
            )),
            Statement::new("INSERT INTO p VALUES (1, 'a', 1), (2, 'b', 2.5), (3, 'c', 0), (4, NULL, NULL), (5, 'E', 10)"),
            Statement::new(format!("INSERT INTO c VALUES {}", children.join(", "))),
        ]
    }

    fn partitioned(&mut self) -> Vec<Statement> {
        let (by, parts): (&str, &[&str]) = match self.rng.below(3) {
            0 => ("RANGE (k)", &["FOR VALUES FROM (MINVALUE) TO (0)", "FOR VALUES FROM (0) TO (10)", "FOR VALUES FROM (10) TO (20)"]),
            1 => ("LIST (k)", &["FOR VALUES IN (1, 2)", "FOR VALUES IN (3, NULL)", "FOR VALUES IN (4, 5, 6)"]),
            _ => (
                "HASH (k)",
                &[
                    "FOR VALUES WITH (MODULUS 3, REMAINDER 0)",
                    "FOR VALUES WITH (MODULUS 3, REMAINDER 1)",
                    "FOR VALUES WITH (MODULUS 3, REMAINDER 2)",
                ],
            ),
        };
        let mut out = vec![Statement::new(format!("CREATE TABLE m (k int, v int, s text) PARTITION BY {by}"))];
        for (i, bound) in parts.iter().enumerate() {
            out.push(Statement::new(format!("CREATE TABLE m{} PARTITION OF m {bound}", i + 1)));
        }
        if !by.starts_with("HASH") && self.rng.chance(50) {
            out.push(Statement::new("CREATE TABLE md PARTITION OF m DEFAULT"));
        }
        out.push(self.fill("m", &[("k", Int), ("v", Int), ("s", Text)], 6));
        out
    }

    /// Identity, generated and defaulted columns.
    fn generated(&mut self) -> Vec<Statement> {
        let identity = self.rng.pick(&["ALWAYS", "BY DEFAULT"]);
        let values: Vec<String> = (0..6).map(|_| format!("({}, {})", self.literal(Int), self.literal(Text))).collect();
        vec![
            Statement::new(format!(
                "CREATE TABLE g (id int GENERATED {identity} AS IDENTITY PRIMARY KEY, a int, s text DEFAULT 'dflt', \
                 twice int GENERATED ALWAYS AS (a * 2) STORED, label text GENERATED ALWAYS AS (upper(s)) STORED)"
            )),
            Statement::new(format!("INSERT INTO g (a, s) VALUES {}", values.join(", "))),
        ]
    }

    // ---- statements ----

    /// The next statement for a database that holds `relations`.
    pub fn statement(&mut self, relations: &[Relation]) -> Statement {
        if let Some(probe) = self.probes.pop() {
            return probe;
        }
        self.risk = self.rng.chance(25);
        let usable: Vec<&Relation> = relations.iter().filter(|r| !r.columns.is_empty()).collect();
        let tables: Vec<&Relation> = usable.iter().copied().filter(|r| r.kind != "v").collect();
        if tables.is_empty() {
            return Statement::new(format!("SELECT {}", self.expr(Int, &Vec::new(), 3)));
        }
        let table = tables[self.rng.below(tables.len())];
        match self.rng.below(100) {
            0..55 => self.select(&usable),
            55..82 => {
                self.probes.push(Statement::new(format!("SELECT * FROM {}", table.name)));
                let change = self.dml(table, &usable);
                // Referential actions only follow one of these.
                self.old_rows |= ["UPDATE ", "DELETE ", "MERGE "].iter().any(|verb| change.sql.contains(verb));
                change
            }
            _ => {
                let sql = self.ddl(table, &usable);
                self.probes.push(Statement::new(format!("SELECT * FROM {}", table.name)));
                let catalog = self.catalog_probe(&table.name);
                self.probes.push(catalog);
                Statement::new(sql)
            }
        }
    }

    fn catalog_probe(&mut self, table: &str) -> Statement {
        let of = format!("(SELECT oid FROM pg_class WHERE relname = '{table}' AND relnamespace = current_schema()::regnamespace)");
        Statement::new(match self.rng.below(3) {
            0 => format!(
                "SELECT a.attnum, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, a.attidentity, a.attgenerated, \
                 pg_get_expr(d.adbin, d.adrelid) FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE a.attnum > 0 AND NOT a.attisdropped AND a.attrelid = {of}"
            ),
            1 => {
                format!("SELECT conname, contype, convalidated, conkey, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = {of}")
            }
            _ => {
                format!("SELECT indexrelid::regclass, indisunique, indkey, pg_get_indexdef(indexrelid) FROM pg_index WHERE indrelid = {of}")
            }
        })
    }

    fn scope(alias: &str, relation: &Relation) -> Scope {
        relation.columns.iter().map(|c| (format!("{alias}.{}", c.name), c.ty)).collect()
    }

    fn bare(relation: &Relation) -> Scope {
        relation.columns.iter().map(|c| (c.name.clone(), c.ty)).collect()
    }

    fn any_type(&mut self) -> Ty {
        ALL[self.rng.below(ALL.len())]
    }

    /// The type of one of the scope's columns, most of the time.
    fn likely_type(&mut self, scope: &Scope) -> Ty {
        if scope.is_empty() || self.rng.chance(25) { self.any_type() } else { scope[self.rng.below(scope.len())].1 }
    }

    /// FROM items, joined, and the columns they bring.
    fn from(&mut self, relations: &[&Relation]) -> (String, Scope) {
        let first = relations[self.rng.below(relations.len())];
        let mut sql = format!("{} x", first.name);
        let mut scope = Self::scope("x", first);
        let joins = [0, 0, 0, 1, 1, 2][self.rng.below(6)];
        for alias in ["y", "z"].into_iter().take(joins) {
            let next = relations[self.rng.below(relations.len())];
            let right = Self::scope(alias, next);
            let kind = self.rng.pick(&["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "CROSS JOIN"]);
            sql = format!("{sql} {kind} {} {alias}", next.name);
            let left = scope.clone();
            scope.extend(right.iter().cloned());
            if kind != "CROSS JOIN" {
                let pairs: Vec<(String, String)> = left
                    .iter()
                    .flat_map(|(l, lt)| right.iter().filter(move |(_, rt)| rt == lt).map(move |(r, _)| (l.clone(), r.clone())))
                    .collect();
                let on = if pairs.is_empty() {
                    "true".to_owned()
                } else {
                    let (l, r) = &pairs[self.rng.below(pairs.len())];
                    format!("{l} = {r}")
                };
                // A FULL JOIN takes only conditions it can merge or hash.
                let extra =
                    if kind != "FULL JOIN" && self.rng.chance(30) { format!(" AND {}", self.condition(&scope, 1)) } else { String::new() };
                sql = format!("{sql} ON {on}{extra}");
            }
        }
        if joins == 0 && self.rng.chance(12) {
            sql.push_str(", LATERAL (SELECT x.*::text AS whole) l");
            scope.push(("l.whole".to_owned(), Text));
        }
        (sql, scope)
    }

    fn select(&mut self, relations: &[&Relation]) -> Statement {
        match self.rng.below(10) {
            0..5 => self.rows_query(relations),
            5 | 6 => self.grouped(relations),
            7 => self.set_operation(relations),
            8 => self.windowed(relations),
            _ => self.nested(relations),
        }
    }

    /// A list of expressions, each with its type.
    fn targets(&mut self, scope: &Scope, depth: usize) -> Vec<(String, Ty)> {
        (0..1 + self.rng.below(4))
            .map(|_| {
                let ty = self.likely_type(scope);
                (self.expr(ty, scope, depth), ty)
            })
            .collect()
    }

    fn rows_query(&mut self, relations: &[&Relation]) -> Statement {
        let (from, scope) = self.from(relations);
        let limit = self.rng.chance(25);
        if limit {
            self.risk = false;
        }
        let distinct = self.rng.chance(12);
        let mut targets = self.targets(&scope, 3);
        if distinct {
            for t in &mut targets {
                self.settle(t);
            }
        }
        let list: Vec<String> = targets
            .iter()
            .enumerate()
            .map(|(i, (e, _))| if self.rng.chance(50) { format!("{e} AS c{}", i + 1) } else { e.clone() })
            .collect();
        let mut sql = format!("SELECT {}{} FROM {from}", if distinct { "DISTINCT " } else { "" }, list.join(", "));
        if self.rng.chance(60) {
            sql = format!("{sql} WHERE {}", self.condition(&scope, 2));
        }
        let ordered = limit || self.rng.chance(35);
        if ordered {
            sql = format!("{sql} ORDER BY {}", self.total_order(&targets));
        }
        if limit {
            sql = format!("{sql} LIMIT {}", self.rng.below(6));
            if self.rng.chance(40) {
                sql = format!("{sql} OFFSET {}", self.rng.below(4));
            }
        }
        Statement { sql, ordered }
    }

    /// Every output column, then the text of those whose equal values print differently.
    fn total_order(&mut self, targets: &[(String, Ty)]) -> String {
        let mut keys: Vec<String> = (1..=targets.len())
            .map(|i| format!("{i}{}{}", self.rng.pick(&["", " ASC", " DESC"]), self.rng.pick(&["", "", " NULLS FIRST", " NULLS LAST"])))
            .collect();
        keys.extend(targets.iter().filter(|(_, ty)| ty.ambiguous()).map(|(e, _)| format!("({e})::text")));
        keys.join(", ")
    }

    /// Makes equal values identical, by casting the ambiguous types to text.
    fn settle(&mut self, target: &mut (String, Ty)) {
        if target.1.ambiguous() {
            *target = (format!("({})::text", target.0), Text);
        }
    }

    fn aggregate(&mut self, scope: &Scope) -> String {
        let filter = if self.rng.chance(20) { format!(" FILTER (WHERE {})", self.condition(scope, 1)) } else { String::new() };
        let distinct = if self.rng.chance(20) { "DISTINCT " } else { "" };
        let call = match self.rng.below(9) {
            0 => "count(*)".to_owned(),
            1 => {
                let ty = self.likely_type(scope);
                format!("count({distinct}{})", self.expr(ty, scope, 1))
            }
            2 | 3 => {
                let ty = [Int, Big, Num][self.rng.below(3)];
                format!("{}({distinct}{})", self.rng.pick(&["sum", "avg"]), self.expr(ty, scope, 1))
            }
            4 | 5 => {
                let ty = [Int, Num, Text, Date, Ts, Interval][self.rng.below(6)];
                let mut arg = (self.expr(ty, scope, 1), ty);
                self.settle(&mut arg);
                format!("{}({})", self.rng.pick(&["min", "max"]), arg.0)
            }
            6 => format!("{}({})", self.rng.pick(&["bool_and", "bool_or", "every"]), self.expr(Bool, scope, 1)),
            7 => {
                let e = self.expr(Text, scope, 1);
                format!("string_agg({distinct}{e}, ',' ORDER BY {e})")
            }
            _ => {
                let e = self.expr(Int, scope, 1);
                format!("array_agg({distinct}{e} ORDER BY {e})")
            }
        };
        format!("{call}{filter}")
    }

    fn grouped(&mut self, relations: &[&Relation]) -> Statement {
        self.risk = false;
        let (from, scope) = self.from(relations);
        let mut keys: Vec<(String, Ty)> = (0..self.rng.below(3)).map(|_| scope[self.rng.below(scope.len())].clone()).collect();
        for k in &mut keys {
            self.settle(k);
        }
        let mut list: Vec<String> = keys.iter().map(|k| k.0.clone()).collect();
        for _ in 0..1 + self.rng.below(3) {
            let a = self.aggregate(&scope);
            list.push(a);
        }
        let mut sql = format!("SELECT {} FROM {from}", list.join(", "));
        if self.rng.chance(40) {
            sql = format!("{sql} WHERE {}", self.condition(&scope, 1));
        }
        if !keys.is_empty() {
            let names: Vec<&str> = keys.iter().map(|k| k.0.as_str()).collect();
            let by = names.join(", ");
            sql = match self.rng.below(6) {
                0 => format!("{sql} GROUP BY ROLLUP ({by})"),
                1 => format!("{sql} GROUP BY CUBE ({by})"),
                2 => format!("{sql} GROUP BY GROUPING SETS (({by}), ())"),
                _ => format!("{sql} GROUP BY {by}"),
            };
        }
        if self.rng.chance(25) {
            sql = format!("{sql} HAVING count(*) {} {}", self.rng.pick(&[">", "<", "=", "<>"]), self.rng.below(4));
        }
        Statement::new(sql)
    }

    fn set_operation(&mut self, relations: &[&Relation]) -> Statement {
        self.risk = false;
        let types: Vec<Ty> = (0..1 + self.rng.below(3)).map(|_| [Int, Big, Text, Bool, Date, Ts, IntArr][self.rng.below(7)]).collect();
        let arms: Vec<String> = (0..2 + self.rng.below(2))
            .map(|_| {
                let (from, scope) = self.from(relations);
                let list: Vec<String> = types.iter().map(|t| self.expr(*t, &scope, 1)).collect();
                format!("SELECT {} FROM {from}", list.join(", "))
            })
            .collect();
        let mut sql = arms[0].clone();
        for arm in &arms[1..] {
            sql = format!("{sql} {} {arm}", self.rng.pick(&["UNION", "UNION ALL", "INTERSECT", "EXCEPT", "EXCEPT ALL", "INTERSECT ALL"]));
        }
        let ordered = self.rng.chance(40);
        if ordered {
            let keys: Vec<String> = (1..=types.len()).map(|i| i.to_string()).collect();
            sql = format!("{sql} ORDER BY {}", keys.join(", "));
        }
        Statement { sql, ordered }
    }

    /// Window functions over a total order, so that every row has one answer.
    fn windowed(&mut self, relations: &[&Relation]) -> Statement {
        self.risk = false;
        let relation = relations[self.rng.below(relations.len())];
        let scope = Self::scope("x", relation);
        let order: Vec<String> =
            scope.iter().flat_map(|(c, ty)| if ty.ambiguous() { vec![c.clone(), format!("{c}::text")] } else { vec![c.clone()] }).collect();
        let partition = if self.rng.chance(50) { format!("PARTITION BY {} ", scope[self.rng.below(scope.len())].0) } else { String::new() };
        let frame =
            self.rng.pick(&["", "", " ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING", " ROWS UNBOUNDED PRECEDING", " GROUPS 1 PRECEDING"]);
        let arg = self.expr(Int, &scope, 1);
        let call = match self.rng.below(8) {
            0 => "row_number()".to_owned(),
            1 => "rank()".to_owned(),
            2 => "dense_rank()".to_owned(),
            3 => format!("ntile({})", 1 + self.rng.below(4)),
            4 => format!("{}({arg}, {})", self.rng.pick(&["lag", "lead"]), self.rng.below(3)),
            5 => format!("{}({arg})", self.rng.pick(&["first_value", "last_value"])),
            6 => format!("nth_value({arg}, {})", 1 + self.rng.below(3)),
            _ => format!("{}({arg})", self.rng.pick(&["sum", "avg", "count", "min", "max"])),
        };
        let shown = &scope[self.rng.below(scope.len())].0;
        Statement::new(format!("SELECT {shown}, {call} OVER ({partition}ORDER BY {}{frame}) FROM {} x", order.join(", "), relation.name))
    }

    /// A CTE or a derived table, queried again.
    fn nested(&mut self, relations: &[&Relation]) -> Statement {
        self.risk = false;
        let (from, scope) = self.from(relations);
        let inner = self.targets(&scope, 2);
        let list: Vec<String> = inner.iter().enumerate().map(|(i, (e, _))| format!("{e} AS c{}", i + 1)).collect();
        let body = format!("SELECT {} FROM {from}", list.join(", "));
        let outer: Scope = inner.iter().enumerate().map(|(i, (_, ty))| (format!("q.c{}", i + 1), *ty)).collect();
        let list: Vec<String> = self.targets(&outer, 1).into_iter().map(|t| t.0).collect();
        let list = list.join(", ");
        let condition = self.condition(&outer, 1);
        Statement::new(if self.rng.chance(50) {
            let materialized = self.rng.pick(&["", "MATERIALIZED ", "NOT MATERIALIZED "]);
            format!("WITH q AS {materialized}({body}) SELECT {list} FROM q WHERE {condition}")
        } else {
            format!("SELECT {list} FROM ({body}) q WHERE {condition}")
        })
    }

    fn returning(&mut self, table: &Relation) -> String {
        match self.rng.below(4) {
            0 => " RETURNING *".to_owned(),
            1 => {
                let column = &table.columns[self.rng.below(table.columns.len())].name;
                format!(" RETURNING {}.{column}, {}.{column}", self.rng.pick(&["old", "new"]), table.name)
            }
            _ => String::new(),
        }
    }

    /// `SET column = value` items over distinct columns.
    fn assignments(&mut self, table: &Relation, scope: &Scope) -> String {
        let first = self.rng.below(table.columns.len());
        let count = 1 + self.rng.below(2.min(table.columns.len()));
        let items: Vec<String> = (0..count)
            .map(|i| {
                let c = &table.columns[(first + i) % table.columns.len()];
                let value = if self.rng.chance(10) { "DEFAULT".to_owned() } else { self.expr(c.ty, scope, 1) };
                format!("{} = {value}", c.name)
            })
            .collect();
        items.join(", ")
    }

    fn dml(&mut self, table: &Relation, relations: &[&Relation]) -> Statement {
        let name = &table.name;
        let scope = Self::bare(table);
        Statement::new(match self.rng.below(10) {
            0..4 => {
                let columns: Vec<&Column> = table.columns.iter().filter(|_| self.rng.chance(80)).collect();
                if columns.is_empty() {
                    return Statement::new(format!("INSERT INTO {name} DEFAULT VALUES{}", self.returning(table)));
                }
                let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
                let source = if self.rng.chance(25) {
                    let relation = relations[self.rng.below(relations.len())];
                    let from = Self::scope("x", relation);
                    let list: Vec<String> = columns.iter().map(|c| self.expr(c.ty, &from, 1)).collect();
                    format!("SELECT {} FROM {} x WHERE {}", list.join(", "), relation.name, self.condition(&from, 1))
                } else {
                    let rows: Vec<String> = (0..1 + self.rng.below(2))
                        .map(|_| {
                            let values: Vec<String> = columns
                                .iter()
                                .enumerate()
                                .map(|(i, c)| match self.rng.below(12) {
                                    0 => "DEFAULT".to_owned(),
                                    1..9 if i == 0 && c.ty == Int => (1 + self.rng.below(30)).to_string(),
                                    _ => self.expr(c.ty, &Vec::new(), 1),
                                })
                                .collect();
                            format!("({})", values.join(", "))
                        })
                        .collect();
                    format!("VALUES {}", rows.join(", "))
                };
                let conflict = match self.rng.below(5) {
                    0 => " ON CONFLICT DO NOTHING".to_owned(),
                    1 => {
                        let c = &table.columns[1 % table.columns.len()].name;
                        format!(" ON CONFLICT ({}) DO UPDATE SET {c} = excluded.{c}", table.columns[0].name)
                    }
                    _ => String::new(),
                };
                format!("INSERT INTO {name} ({}) {source}{conflict}{}", names.join(", "), self.returning(table))
            }
            4..7 => {
                let set = self.assignments(table, &scope);
                format!("UPDATE {name} SET {set} WHERE {}{}", self.condition(&scope, 1), self.returning(table))
            }
            7 | 8 => format!("DELETE FROM {name} WHERE {}{}", self.condition(&scope, 1), self.returning(table)),
            _ => {
                // u.id is unique, so each target row matches at most one source row.
                let Some(key) = table.columns.iter().find(|c| c.ty == Int).filter(|_| relations.iter().any(|r| r.name == "u")) else {
                    return Statement::new(format!("DELETE FROM {name} WHERE {}", self.condition(&scope, 1)));
                };
                let own = Self::scope(name, table);
                let set = self.assignments(table, &own);
                let key = &key.name;
                match self.rng.below(3) {
                    0 => format!("UPDATE {name} SET {set} FROM u src WHERE {name}.{key} = src.id"),
                    1 => format!("DELETE FROM {name} USING u src WHERE {name}.{key} = src.id AND {}", self.condition(&own, 1)),
                    _ => format!(
                        "MERGE INTO {name} USING u src ON {name}.{key} = src.id WHEN MATCHED AND {} THEN DELETE \
                         WHEN MATCHED THEN UPDATE SET {set} WHEN NOT MATCHED THEN INSERT ({key}) VALUES (src.id + 40)",
                        self.condition(&own, 1)
                    ),
                }
            }
        })
    }

    fn ddl(&mut self, table: &Relation, relations: &[&Relation]) -> String {
        let name = &table.name;
        let scope = Self::bare(table);
        let (column, ty) = scope[self.rng.below(scope.len())].clone();
        match self.rng.below(16) {
            0 | 1 => {
                let new = self.name("add");
                let ty = self.any_type();
                let rest = match self.rng.below(4) {
                    0 => format!(" DEFAULT {}", self.literal(ty)),
                    1 => format!(" NOT NULL DEFAULT {}", self.literal(ty)),
                    2 => " NOT NULL".to_owned(),
                    _ => String::new(),
                };
                format!("ALTER TABLE {name} ADD COLUMN {new} {}{rest}", ty.sql())
            }
            2 => format!("ALTER TABLE {name} DROP COLUMN {column}{}", self.rng.pick(&["", " CASCADE"])),
            3 => {
                let to = self.any_type();
                format!("ALTER TABLE {name} ALTER COLUMN {column} TYPE {}", to.sql())
            }
            4 => format!("ALTER TABLE {name} ALTER COLUMN {column} {} NOT NULL", self.rng.pick(&["SET", "DROP"])),
            5 => format!("ALTER TABLE {name} ALTER COLUMN {column} SET DEFAULT {}", self.expr(ty, &Vec::new(), 1)),
            6 => {
                let constraint = self.name("chk");
                format!("ALTER TABLE {name} ADD CONSTRAINT {constraint} CHECK ({})", self.condition(&scope, 1))
            }
            7 => {
                let constraint = self.name("uq");
                format!("ALTER TABLE {name} ADD CONSTRAINT {constraint} UNIQUE ({column})")
            }
            8 => {
                let new = self.name("ren");
                format!("ALTER TABLE {name} RENAME COLUMN {column} TO {new}")
            }
            9..12 => {
                self.risk &= !self.in_transaction && !self.old_rows;
                let index = self.name("idx");
                let unique = self.rng.pick(&["", "", "UNIQUE "]);
                let key = if self.rng.chance(35) { format!("({})", self.expr(ty, &scope, 1)) } else { column };
                let sort = self.rng.pick(&["", " DESC", " NULLS FIRST", " DESC NULLS LAST"]);
                let partial = if self.rng.chance(30) { format!(" WHERE {}", self.condition(&scope, 1)) } else { String::new() };
                format!("CREATE {unique}INDEX {index} ON {name} ({key}{sort}){partial}")
            }
            12 => {
                let key = self.name("fk");
                format!("ALTER TABLE {name} ADD CONSTRAINT {key} FOREIGN KEY ({column}) REFERENCES u (id)")
            }
            13 => format!("TRUNCATE {name}{}", self.rng.pick(&["", " CASCADE", " RESTART IDENTITY"])),
            14 => format!("ALTER TABLE {name} DROP CONSTRAINT {name}_pkey"),
            _ => {
                self.risk = false;
                let view = self.name("v");
                let (from, scope) = self.from(relations);
                let list: Vec<String> =
                    self.targets(&scope, 1).iter().enumerate().map(|(i, (e, _))| format!("{e} AS c{}", i + 1)).collect();
                self.probes.push(Statement::new(format!("SELECT pg_get_viewdef('{view}'::regclass)")));
                format!("CREATE VIEW {view} AS SELECT {} FROM {from} WHERE {}", list.join(", "), self.condition(&scope, 1))
            }
        }
    }

    // ---- expressions ----

    fn literal(&mut self, ty: Ty) -> String {
        if self.rng.chance(10) {
            return "NULL".to_owned();
        }
        let pick = |rng: &mut Rng, of: &[&str]| rng.pick(of).to_owned();
        let r = &mut self.rng;
        match ty {
            Int => match r.below(4) {
                0 => pick(r, &["0", "1", "-1", "2", "10"]),
                _ => (r.below(24) as i64 - 4).to_string(),
            },
            Big => pick(r, &["0", "7", "-3", "5000000000", "-9000000000", "42"]),
            Num => pick(r, &["0", "0.00", "1.5", "-2.25", "10.10", "1234.56", "0.005", "99.995"]),
            Float => pick(r, &["'0'", "'1.5'", "'-0.25'", "'1e10'", "'NaN'", "'Infinity'", "'0.1'"]),
            Text => pick(r, &["'a'", "'b'", "'abc'", "''", "'A b'", "'é'", "'it''s'", "'10'", "'x_%y'", "' pad '"]),
            Bool => pick(r, &["true", "false"]),
            // The values most functions treat specially are rare: each ends many a case early.
            Date if r.chance(8) => pick(r, &["'infinity'", "'-infinity'", "'0044-03-15 BC'"]),
            Date => pick(r, &["'2024-02-29'", "'1999-12-31'", "'2024-01-01'", "'2023-06-15'"]),
            Ts if r.chance(8) => pick(r, &["'infinity'", "'-infinity'"]),
            Ts => pick(r, &["'2024-02-29 23:59:59.999999'", "'2024-01-01'", "'1999-12-31 12:00'", "'2023-06-15 08:30:00.5'"]),
            Interval => pick(r, &["'1 day'", "'24:00:00'", "'1 mon -1 day'", "'-00:00:01.5'", "'1 year 2 mons 3 days 04:05:06'", "'0'"]),
            Json => pick(
                r,
                &["'{\"a\": 1, \"b\": [1, 2]}'", "'[]'", "'{}'", "'null'", "'1.50'", "'\"a\"'", "'[1, {\"a\": null}]'", "'{\"a\": \"x\"}'"],
            ),
            IntArr if r.chance(8) => pick(r, &["'{{1,2},{3,4}}'", "'[0:1]={5,6}'"]),
            IntArr => pick(r, &["'{1,2,3}'", "'{}'", "'{NULL,1}'", "'{3}'"]),
        }
    }

    /// A column of the type, or else a literal, typed unless its context gives it the type.
    fn leaf(&mut self, ty: Ty, scope: &Scope) -> String {
        let columns: Vec<&String> = scope.iter().filter(|(_, t)| *t == ty).map(|(c, _)| c).collect();
        if !columns.is_empty() && self.rng.chance(75) {
            return columns[self.rng.below(columns.len())].clone();
        }
        let literal = self.literal(ty);
        let plain = matches!(ty, Int | Num | Bool) && literal != "NULL";
        if plain { if literal.starts_with('-') { format!("({literal})") } else { literal } } else { format!("{literal}::{}", ty.sql()) }
    }

    /// A leaf for a function that refuses zero, negative and large numbers with different errors:
    /// a column is made positive or zero, and kept below `limit`.
    fn unsigned_leaf(&mut self, ty: Ty, scope: &Scope, limit: Option<u32>) -> String {
        let leaf = self.leaf(ty, scope);
        if !scope.iter().any(|(column, _)| *column == leaf) {
            return leaf;
        }
        // The remainder first: abs() fails for the smallest integer.
        limit.map_or_else(|| format!("abs({leaf})"), |limit| format!("abs({leaf} % {limit})"))
    }

    /// An expression that fails on some values: used once per statement at most.
    fn risky(&mut self, ty: Ty, scope: &Scope) -> Option<String> {
        let e = match ty {
            Int => match self.rng.below(5) {
                0 => format!("({} / {})", self.leaf(Int, scope), self.leaf(Int, scope)),
                1 => format!("({} % {})", self.leaf(Int, scope), self.leaf(Int, scope)),
                2 => format!("({} + 2147483647)", self.leaf(Int, scope)),
                3 => format!("({})::integer", self.leaf(Big, scope)),
                _ => format!("{}::integer", self.rng.pick(&["'abc'", "' 12 '", "'0x1F'", "'1_000'", "'99999999999'", "''"])),
            },
            Num => match self.rng.below(4) {
                0 => format!("({} / {})", self.leaf(Num, scope), self.leaf(Num, scope)),
                1 => format!("sqrt({})", self.leaf(Num, scope)),
                2 => format!("ln({})", self.unsigned_leaf(Num, scope, None)),
                _ => format!("({})::numeric(4,2)", self.leaf(Num, scope)),
            },
            Text => match self.rng.below(3) {
                0 => format!("substring({}, {}, {})", self.leaf(Text, scope), self.leaf(Int, scope), self.leaf(Int, scope)),
                1 => format!("split_part({}, 'b', {})", self.leaf(Text, scope), self.leaf(Int, scope)),
                _ => format!("chr({})", self.unsigned_leaf(Int, scope, Some(1000))),
            },
            Date => format!("{}::date", self.rng.pick(&["'2023-02-29'", "'junk'", "'Jan 5 2024'", "'20240105'", "'2024-13-01'"])),
            Json => format!("{}::jsonb", self.rng.pick(&["'{a}'", "'[1,'", "'1 2'", "''", "'{\"a\":1,\"a\":2}'"])),
            IntArr => format!("{}::integer[]", self.rng.pick(&["'{1,'", "'1,2'", "'{a}'", "'{{1},{2,3}}'", "'{ 1 , 2 }'"])),
            _ => return None,
        };
        Some(e)
    }

    /// An expression of type `ty` over the scope's columns.
    fn expr(&mut self, ty: Ty, scope: &Scope, depth: usize) -> String {
        if self.risk && self.rng.chance(30) {
            // Spent even when the type has none, so the count stays at most one.
            self.risk = false;
            if let Some(e) = self.risky(ty, scope) {
                return e;
            }
        }
        if depth == 0 || self.rng.chance(30) {
            return self.leaf(ty, scope);
        }
        let d = depth - 1;
        // Forms every type has.
        match self.rng.below(14) {
            0 => {
                let (when, then, other) = (self.condition(scope, d), self.expr(ty, scope, d), self.expr(ty, scope, d));
                return format!("CASE WHEN {when} THEN {then} ELSE {other} END");
            }
            1 => return format!("COALESCE({}, {})", self.expr(ty, scope, d), self.expr(ty, scope, d)),
            2 if !ty.ambiguous() => return format!("NULLIF({}, {})", self.expr(ty, scope, d), self.expr(ty, scope, d)),
            3 if !ty.ambiguous() && ty != IntArr => {
                return format!("{}({}, {})", self.rng.pick(&["greatest", "least"]), self.expr(ty, scope, d), self.expr(ty, scope, d));
            }
            _ => {}
        }
        let e = |g: &mut Generator, ty| g.expr(ty, scope, d);
        match ty {
            Int => match self.rng.below(9) {
                0 => format!("({} + {})", e(self, Int), e(self, Int)),
                1 => format!("({} - {})", e(self, Int), e(self, Int)),
                2 => format!("({} * {})", self.leaf(Int, scope), self.rng.below(5)),
                3 => format!("length({})", e(self, Text)),
                4 => format!("abs({})", e(self, Int)),
                5 => format!("array_length({}, 1)", e(self, IntArr)),
                6 => format!("cardinality({})", e(self, IntArr)),
                7 => format!("position({} in {})", e(self, Text), e(self, Text)),
                _ => format!("({})[{}]", e(self, IntArr), 1 + self.rng.below(3)),
            },
            Big => match self.rng.below(4) {
                0 => format!("({} + {})", e(self, Big), e(self, Int)),
                1 => format!("({} - {})", e(self, Int), e(self, Big)),
                2 => format!("({})::bigint", e(self, Int)),
                _ => format!("abs({})", e(self, Big)),
            },
            Num => match self.rng.below(8) {
                0 => format!("({} + {})", e(self, Num), e(self, Num)),
                1 => format!("({} * {})", e(self, Num), e(self, Int)),
                2 => format!("({} - {})", e(self, Int), e(self, Num)),
                3 => format!("round({}, {})", e(self, Num), self.rng.below(4)),
                4 => format!("{}({})", self.rng.pick(&["trunc", "ceil", "floor", "abs", "sign"]), e(self, Num)),
                5 => format!("({})::numeric", e(self, Int)),
                6 => format!("({} / {})", e(self, Num), 1 + self.rng.below(9)),
                _ => {
                    format!("extract({} from {})", self.rng.pick(&["year", "month", "dow", "doy", "epoch", "week", "quarter"]), e(self, Ts))
                }
            },
            Float => match self.rng.below(4) {
                0 => format!("({} + {})", e(self, Float), e(self, Int)),
                1 => format!("({} * 2)", e(self, Float)),
                2 => format!("({})::double precision", e(self, Int)),
                _ => format!("{}({})", self.rng.pick(&["abs", "floor", "ceil", "round", "trunc"]), e(self, Float)),
            },
            Text => match self.rng.below(12) {
                0 => format!("({} || {})", e(self, Text), e(self, Text)),
                1 => format!("({} || {})", e(self, Text), e(self, Int)),
                2 => format!("{}({})", self.rng.pick(&["upper", "lower", "initcap", "reverse", "trim", "ltrim", "md5"]), e(self, Text)),
                3 => format!("{}({}, {})", self.rng.pick(&["left", "right", "repeat"]), e(self, Text), self.rng.below(5)),
                4 => format!("replace({}, {}, {})", e(self, Text), e(self, Text), e(self, Text)),
                5 => format!("concat({}, {}, {})", e(self, Text), e(self, Int), e(self, Bool)),
                6 => format!("{}({}, {}, '*')", self.rng.pick(&["lpad", "rpad"]), e(self, Text), self.rng.below(8)),
                7 => format!("({} ->> {})", e(self, Json), self.rng.pick(&["'a'", "0", "'zz'"])),
                8 => format!(
                    "to_char({}, {})",
                    e(self, Ts),
                    self.rng.pick(&["'YYYY-MM-DD HH24:MI:SS'", "'Day, DD Mon'", "'IYYY-IW'", "'FMMonth FMDD'"])
                ),
                9 => format!("to_char({}, {})", e(self, Num), self.rng.pick(&["'999.99'", "'FM0000.0'", "'S99,999'", "'9.9EEEE'"])),
                10 => format!("quote_{}({})", self.rng.pick(&["literal", "ident", "nullable"]), e(self, Text)),
                _ => {
                    let from = [Int, Big, Num, Float, Bool, Date, Ts, Interval, Json, IntArr][self.rng.below(10)];
                    format!("({})::text", e(self, from))
                }
            },
            Bool => self.condition(scope, d),
            Date => match self.rng.below(3) {
                0 => format!("({} + {})", e(self, Date), e(self, Int)),
                1 => format!("({} - {})", e(self, Date), self.rng.below(400)),
                _ => format!("({})::date", e(self, Ts)),
            },
            Ts => match self.rng.below(4) {
                0 => format!("({} + {})", e(self, Ts), e(self, Interval)),
                1 => format!("({} - {})", e(self, Date), e(self, Interval)),
                2 => format!("date_trunc({}, {})", self.rng.pick(&["'month'", "'week'", "'hour'", "'quarter'", "'century'"]), e(self, Ts)),
                _ => format!("({})::timestamp", e(self, Date)),
            },
            Interval => match self.rng.below(5) {
                0 => format!("({} + {})", e(self, Interval), e(self, Interval)),
                1 => format!("({} * {})", e(self, Interval), self.rng.below(5)),
                2 => format!("justify_{}({})", self.rng.pick(&["days", "hours", "interval"]), e(self, Interval)),
                3 => format!("make_interval(days => {})", e(self, Int)),
                _ => format!("(-{})", e(self, Interval)),
            },
            Json => match self.rng.below(7) {
                0 => format!("({} -> {})", e(self, Json), self.rng.pick(&["'a'", "'b'", "0", "-1"])),
                1 => format!("jsonb_build_object('k', {}, 'l', {})", e(self, Int), e(self, Text)),
                2 => format!("to_jsonb({})", {
                    let from = [Int, Text, Bool, Num, Date, IntArr][self.rng.below(6)];
                    e(self, from)
                }),
                3 => format!("jsonb_build_array({}, {})", e(self, Text), e(self, Bool)),
                4 => format!("jsonb_strip_nulls({})", e(self, Json)),
                5 => format!("({} #> '{{b,0}}')", e(self, Json)),
                _ => format!("jsonb_set(jsonb_build_object('a', {}), '{{a}}', '1')", e(self, Text)),
            },
            IntArr => match self.rng.below(6) {
                0 => format!("ARRAY[{}, {}]", e(self, Int), e(self, Int)),
                1 => format!("array_append(ARRAY[{}], {})", e(self, Int), e(self, Int)),
                2 => format!("array_remove(ARRAY[{}, 1], {})", e(self, Int), e(self, Int)),
                3 => format!("({})[1:2]", e(self, IntArr)),
                4 => format!("array_replace({}, {}, {})", e(self, IntArr), e(self, Int), e(self, Int)),
                _ => format!("(ARRAY[{}] || {})", e(self, Int), e(self, Int)),
            },
        }
    }

    /// A boolean expression. It never fails: PostgreSQL evaluates the parts of a condition in
    /// an order of its own.
    fn condition(&mut self, scope: &Scope, depth: usize) -> String {
        let risk = std::mem::replace(&mut self.risk, false);
        let sql = self.condition_inner(scope, depth);
        self.risk = risk;
        sql
    }

    fn condition_inner(&mut self, scope: &Scope, depth: usize) -> String {
        if depth > 0 && self.rng.chance(35) {
            let (a, b) = (self.condition(scope, depth - 1), self.condition(scope, depth - 1));
            return match self.rng.below(3) {
                0 => format!("({a} AND {b})"),
                1 => format!("({a} OR {b})"),
                _ => format!("(NOT {a})"),
            };
        }
        let d = depth.min(1);
        let ty = self.likely_type(scope);
        let op = self.rng.pick(&["=", "<>", "<", "<=", ">", ">="]);
        match self.rng.below(12) {
            0 => format!("({} IS {}NULL)", self.leaf(ty, scope), self.rng.pick(&["", "NOT "])),
            1 => format!("({} IS {}DISTINCT FROM {})", self.leaf(ty, scope), self.rng.pick(&["", "NOT "]), self.leaf(ty, scope)),
            2 => {
                let items: Vec<String> = (0..1 + self.rng.below(3)).map(|_| self.leaf(ty, scope)).collect();
                format!("({} {}IN ({}))", self.leaf(ty, scope), self.rng.pick(&["", "NOT "]), items.join(", "))
            }
            3 => {
                let not = self.rng.pick(&["", "NOT "]);
                format!("({} {not}BETWEEN {} AND {})", self.leaf(ty, scope), self.leaf(ty, scope), self.leaf(ty, scope))
            }
            4 => {
                let how = self.rng.pick(&["LIKE", "NOT LIKE", "ILIKE", "~", "!~*"]);
                format!("({} {how} {})", self.expr(Text, scope, d), self.rng.pick(&["'a%'", "'%b%'", "'_'", "'x\\_%'", "'^a'", "''"]))
            }
            5 => format!("({} IS {}TRUE)", self.leaf(Bool, scope), self.rng.pick(&["", "NOT "])),
            6 => format!("({} {op} ANY ({}))", self.leaf(Int, scope), self.leaf(IntArr, scope)),
            7 => format!("({} {} {})", self.leaf(Json, scope), self.rng.pick(&["@>", "<@"]), self.leaf(Json, scope)),
            8 => format!("({} {} {})", self.leaf(IntArr, scope), self.rng.pick(&["@>", "<@", "&&"]), self.leaf(IntArr, scope)),
            // The right side is an untyped literal, which takes the left side's type.
            9 => format!("({} {op} {})", self.leaf(ty, scope), self.literal(ty)),
            _ => format!("({} {op} {})", self.expr(ty, scope, d), self.expr(ty, scope, d)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relations() -> Vec<Relation> {
        let row = |t: &str, k: &str, c: &str, ty: &str| [t, k, c, ty].map(str::to_owned).to_vec();
        schema(&[
            row("t", "r", "id", "integer"),
            row("t", "r", "n", "numeric(10,2)"),
            row("t", "r", "note", "character varying(5)"),
            row("t", "r", "other", "tsvector"),
            row("u", "r", "id", "integer"),
            row("v1", "v", "c1", "jsonb"),
        ])
    }

    fn statements(seed: u64, case: u64) -> Vec<Statement> {
        let mut g = Generator::new(Rng::for_case(seed, case));
        let mut out = g.setup();
        let relations = relations();
        out.extend((0..20).map(|_| g.statement(&relations)));
        out
    }

    #[test]
    fn the_schema_keeps_the_columns_it_can_write() {
        let r = relations();
        assert_eq!(r.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["t", "u", "v1"]);
        assert_eq!(r[0].columns.iter().map(|c| c.ty).collect::<Vec<_>>(), [Int, Num, Text]);
    }

    #[test]
    fn a_seed_and_case_repeat_and_others_differ() {
        assert_eq!(statements(1, 5), statements(1, 5));
        assert_ne!(statements(1, 5), statements(1, 6));
        assert_ne!(statements(1, 5), statements(2, 5));
    }

    /// PostgreSQL's answer would depend on the other snapshots of the server (#926).
    #[test]
    fn an_index_after_a_change_of_rows_has_no_expression_that_can_fail() {
        let relations = relations();
        let (mut before, mut after) = (0, 0);
        for case in 0..3000 {
            let mut g = Generator::new(Rng::for_case(1, case));
            g.setup();
            let mut changed = false;
            for _ in 0..20 {
                let sql = g.statement(&relations).sql;
                changed |= ["UPDATE ", "DELETE ", "MERGE "].iter().any(|verb| sql.contains(verb));
                // Only `risky` writes these.
                if sql.contains("INDEX") && ["split_part(", "chr(", "sqrt(", " + 2147483647)"].iter().any(|call| sql.contains(call)) {
                    *(if changed { &mut after } else { &mut before }) += 1;
                }
            }
        }
        assert!(before > 0, "no index has an expression that can fail");
        assert_eq!(after, 0);
    }

    #[test]
    fn every_kind_of_statement_comes_up() {
        let all: Vec<Statement> = (0..200).flat_map(|case| statements(1, case)).collect();
        for part in [
            "INSERT INTO",
            "ON CONFLICT",
            "UPDATE ",
            "DELETE FROM",
            "MERGE INTO",
            "RETURNING",
            "ALTER TABLE",
            "CREATE INDEX",
            "CREATE VIEW",
            "TRUNCATE",
            "PARTITION OF",
            "GENERATED ",
            "REFERENCES",
            " JOIN ",
            "GROUP BY",
            "GROUPING SETS",
            "UNION",
            " OVER (",
            "WITH q AS",
            "LIMIT",
            "LATERAL",
            "pg_get_constraintdef",
            "pg_get_indexdef",
            "pg_get_viewdef",
        ] {
            assert!(all.iter().any(|s| s.sql.contains(part)), "no statement has {part}");
        }
        // A LIMIT keeps rows by their order, so it must have one.
        assert!(all.iter().filter(|s| s.sql.contains(" LIMIT ")).all(|s| s.ordered && s.sql.contains(" ORDER BY ")));
    }
}
