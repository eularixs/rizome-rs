use rizome::app::{self, ApplyResult, CheckOptions, PlanOptions, Project};
use rizome::db::{self, PgPool};
use rizome::model::errors_string;
use rizome::postgres::{self, TempDB};
use std::path::{Path, PathBuf};
use std::process::Command;

const BASE: &str = "CREATE TABLE account (id int PRIMARY KEY, n int);\n";

const CATALOG: &str = "SELECT string_agg(line, E'\\n' ORDER BY line) FROM (
	SELECT format('col %s.%s %s %s %s %s %s', c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull,
		pg_get_expr(d.adbin, d.adrelid), a.attacl, col_description(c.oid, a.attnum)) AS line
		FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
		LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
		WHERE c.relnamespace = 'public'::regnamespace AND c.relkind IN ('r', 'v')
	UNION ALL SELECT format('idx %s', pg_get_indexdef(i.indexrelid))
		FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid WHERE c.relnamespace = 'public'::regnamespace
	UNION ALL SELECT format('con %s %s', conname, pg_get_constraintdef(oid)) FROM pg_constraint WHERE connamespace = 'public'::regnamespace
	UNION ALL SELECT format('trg %s', pg_get_triggerdef(oid)) FROM pg_trigger WHERE NOT tgisinternal
	UNION ALL SELECT format('fn %s', proname) FROM pg_proc WHERE pronamespace = to_regnamespace('rizome_migration')
) x";

fn majors() -> Vec<i32> {
    match std::env::var("RIZOME_TEST_PG") {
        Ok(v) => v.split(',').map(|s| s.trim().parse().unwrap()).collect(),
        Err(_) => vec![14, 18],
    }
}

fn put(dir: &Path, name: &str, text: &str) {
    let f = dir.join(name);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

async fn temp(major: i32) -> TempDB {
    postgres::start_scratch("", major).await.unwrap().create().await.unwrap()
}

async fn exec(db: &PgPool, sql: &str) {
    db::raw_sql(sql).execute(db).await.unwrap();
}

async fn text(db: &PgPool, q: &str) -> String {
    db::query_scalar(q).fetch_one(db).await.unwrap()
}

struct Case {
    dir: PathBuf,
    p: Project,
    t: TempDB,
}

impl Case {
    async fn new(name: &str, major: i32, before: &str) -> Case {
        let dir = std::env::temp_dir().join(format!("rizome-expand-{name}-{major}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
        put(&dir, "rizome.hcl", &format!("project \"t\" {{\n  postgres = \"{major}\"\n}}\n"));
        put(&dir, "schema/account.sql", before);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "base"]);
        let c = Case { p: app::open(&dir, false).unwrap(), t: temp(major).await, dir };
        c.applied(c.options()).await;
        c
    }

    fn options(&self) -> PlanOptions {
        PlanOptions { db: self.t.url.clone(), allow_hazards: vec!["all".into()], ..Default::default() }
    }

    fn after(&self, sql: &str) {
        put(&self.dir, "schema/account.sql", sql);
    }

    async fn applied(&self, o: PlanOptions) -> ApplyResult {
        let r = self.p.apply(o, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(r.applied && r.plan.errors.is_empty(), "{}\n{}", errors_string(&r.plan.errors), r.plan.sql);
        r
    }

    async fn refused(&self, o: PlanOptions, code: &str) -> String {
        let dump = text(&self.t.db, CATALOG).await;
        let errs = match self.p.apply(o, "test").await {
            Ok(r) => {
                assert!(!r.applied, "{}", r.plan.sql);
                r.plan.errors
            }
            Err(e) => e,
        };
        assert!(errs.iter().any(|e| e.code == code), "want {code}: {}", errors_string(&errs));
        assert_eq!(dump, text(&self.t.db, CATALOG).await, "something changed");
        errors_string(&errs)
    }

    async fn end(self) {
        self.t.drop_db().await;
        std::fs::remove_dir_all(&self.dir).unwrap();
    }
}

fn wide(extra: &str) -> String {
    format!("CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand from integer\n  n bigint\n);\n{extra}")
}

#[tokio::test]
#[ignore]
async fn refusals() {
    const TRIGGER: &str = "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';\n\
        CREATE TRIGGER \"~zz\" BEFORE INSERT ON account FOR EACH ROW EXECUTE FUNCTION f();\n";
    let column = |annotation: &str, n: &str| format!("CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand {annotation}\n  n {n}\n);\n");
    let mview = "CREATE MATERIALIZED VIEW m AS SELECT n FROM account;\n";
    let cases: Vec<(&str, String, &str, String, &str, &str)> = vec![
        ("incoming foreign key", "CREATE TABLE account (id int PRIMARY KEY, n int UNIQUE);\nCREATE TABLE child (n int REFERENCES account (n));\n".into(), "",
            format!("{}CREATE TABLE child (n int REFERENCES account (n));\n", column("from integer", "bigint UNIQUE")), "", "references the column"),
        ("partitioned", "CREATE TABLE account (id int, n int, PRIMARY KEY (id)) PARTITION BY RANGE (id);\n".into(), "",
            "CREATE TABLE account (\n  id int,\n  -- @rizome:expand from integer\n  n bigint,\n  CONSTRAINT account_pkey PRIMARY KEY (id)) PARTITION BY RANGE (id);\n".into(),
            "", "is partitioned"),
        ("materialized view", format!("{BASE}{mview}"), "", wide(mview), "", "materialized views and rules are not rebuilt"),
        ("unmanaged view", BASE.into(), "CREATE VIEW hand AS SELECT n FROM account", wide(""), "", "the indexes, constraints or dependents of the column also change"),
        ("publication", BASE.into(), "CREATE PUBLICATION p FOR ALL TABLES", wide(""), "", "the table is in publication p"),
        ("late trigger", format!("{BASE}{TRIGGER}"), "", wide(TRIGGER), "", "BEFORE trigger ~zz runs after ~rizome_sync"),
        ("extended statistics", BASE.into(), "CREATE STATISTICS s ON id, n FROM account", wide(""), "", "depends on the column"),
        ("no key", "CREATE TABLE account (id int, n int);\n".into(), "",
            "CREATE TABLE account (\n  id int,\n  -- @rizome:expand from integer\n  n bigint\n);\n".into(), "EXPAND_NO_KEY", "no primary key"),
        ("stale annotation", BASE.into(), "", column("from text", "bigint"), "", "the annotation says from text but the column is integer"),
        ("identity", "CREATE TABLE account (id int PRIMARY KEY, n int GENERATED ALWAYS AS IDENTITY);\n".into(), "",
            column("from integer", "bigint GENERATED ALWAYS AS IDENTITY"), "", "identity column"),
        ("generated from it", "CREATE TABLE account (id int PRIMARY KEY, n int, d int GENERATED ALWAYS AS (n * 2) STORED);\n".into(), "",
            "CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand from integer\n  n bigint,\n  d int GENERATED ALWAYS AS (n * 2) STORED\n);\n".into(),
            "", "depends on the column"),
        ("cascading foreign key from it", "CREATE TABLE o (id bigint PRIMARY KEY);\nCREATE TABLE account (id int PRIMARY KEY, n int REFERENCES o (id) ON DELETE SET NULL);\n".into(), "",
            "CREATE TABLE o (id bigint PRIMARY KEY);\nCREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand from integer\n  n bigint REFERENCES o (id) ON DELETE SET NULL\n);\n".into(),
            "", "ON UPDATE or ON DELETE"),
        ("another change on the table", BASE.into(), "", column("from integer", "bigint,\n  extra int"), "", "other changes than the column type"),
        ("no cast", BASE.into(), "", column("from integer", "boolean"), "", "ERROR: column \"rz_value\" is of type boolean but default expression is of type integer (SQLSTATE 42804)"),
        ("volatile using", BASE.into(), "", column("from integer using n + random()", "bigint"), "", "ERROR: generation expression is not immutable (SQLSTATE 42P17)"),
        ("using another column", BASE.into(), "", column("from integer using n + id", "bigint"), "", "column \"id\" does not exist"),
        ("renamed", BASE.into(), "",
            "CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand from integer\n  -- @rizome:renamed-from column:public.account.n\n  m bigint\n);\n".into(),
            "", "renamed and changes type in one step"),
    ];
    for major in majors() {
        for (i, (name, before, sql, after, code, message)) in cases.iter().enumerate() {
            let c = Case::new(&format!("refusal{i}"), major, before).await;
            if !sql.is_empty() {
                exec(&c.t.db, sql).await;
            }
            c.after(after);
            let got = c.refused(c.options(), if code.is_empty() { "EXPAND_REFUSED" } else { code }).await;
            assert!(got.contains(message), "pg{major} {name}: {got}");
            c.end().await;
        }
    }
}

#[tokio::test]
#[ignore]
async fn filtered_apply_role_is_refused() {
    const RLS: &str = "ALTER TABLE account ENABLE ROW LEVEL SECURITY;\nALTER TABLE account FORCE ROW LEVEL SECURITY;\n\
        CREATE POLICY everyone ON account USING (true) WITH CHECK (true);\n";
    for major in majors() {
        let mut c = Case::new("rls", major, &format!("{BASE}{RLS}")).await;
        let admin = std::mem::replace(&mut c.t, temp(major).await);
        let database = text(&c.t.db, "SELECT current_database()::text").await;
        let role = format!("rz_own_{}", database.trim_start_matches("rizome_"));
        exec(&c.t.db, &format!("CREATE ROLE {role} LOGIN PASSWORD 'x'; GRANT CREATE, CONNECT ON DATABASE {database} TO {role}; ALTER SCHEMA public OWNER TO {role}")).await;
        let (_, place) = c.t.url.split_once('@').unwrap();
        let owner = format!("postgres://{role}:x@{place}");
        let as_owner = || PlanOptions { db: owner.clone(), ..c.options() };
        c.applied(as_owner()).await;
        c.after(&wide(RLS));
        let got = c.refused(as_owner(), "EXPAND_REFUSED").await;
        assert!(got.contains("row level security would filter rows of table:public.account"), "{got}");
        exec(&c.t.db, &format!("DROP OWNED BY {role}; DROP ROLE {role}")).await;
        admin.drop_db().await;
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn plan_shows_the_statements_and_hazards() {
    const TRIGGERS: &str = "CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';\n\
        CREATE TRIGGER a_before BEFORE UPDATE ON account FOR EACH ROW EXECUTE FUNCTION keep();\n\
        CREATE TRIGGER b_after AFTER UPDATE ON account FOR EACH ROW EXECUTE FUNCTION keep();\n\
        CREATE TRIGGER c_only_n BEFORE UPDATE OF n ON account FOR EACH ROW EXECUTE FUNCTION keep();\n";
    for major in majors() {
        let c = Case::new("plan", major, &format!("{BASE}{TRIGGERS}")).await;
        c.after(&wide(TRIGGERS));
        let r = c.p.plan(PlanOptions { db: c.t.url.clone(), ..Default::default() }).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let x = &r.expand[..];
        assert_eq!(x.len(), 1, "{}", errors_string(&r.errors));
        assert_eq!((x[0].table.as_str(), x[0].column.as_str(), x[0].from.as_str(), x[0].to.as_str(), x[0].using.as_str(), x[0].phase.as_str()),
            ("table:public.account", "column:public.account.n", "integer", "bigint", "n", "none"));
        assert!(r.plan.as_ref().unwrap().empty());
        assert_eq!(r.plan.as_ref().unwrap().cost, "expand/contract of 1 column(s), in several transactions");
        for header in ["prepare", "backfill, in batches", "swap", "contract (rizome apply --phase contract)"] {
            assert!(r.sql.contains(&format!("-- expand column:public.account.n · {header}\n")), "{header}: {}", r.sql);
        }
        let hazards: Vec<&str> = r.plan.as_ref().unwrap().hazards.iter().map(|h| h.typ.as_str()).collect();
        assert_eq!(hazards, ["EXPAND_APP_COMPAT", "EXPAND_SPACE", "EXPAND_FIRES_TRIGGERS"]);
        let fires = &r.plan.as_ref().unwrap().hazards[2].message;
        assert!(fires.contains("a_before, b_after") && !fires.contains("c_only_n"), "{fires}");
        assert_eq!(r.errors.len(), 3, "{}", errors_string(&r.errors));
        assert!(r.errors.iter().all(|e| e.code == app::CODE_HAZARD), "{}", errors_string(&r.errors));

        let o = PlanOptions { allow_hazards: vec!["EXPAND_APP_COMPAT".into(), "EXPAND_SPACE".into()], ..c.options() };
        let got = c.refused(o, app::CODE_HAZARD).await;
        assert!(got.contains("EXPAND_FIRES_TRIGGERS: column:public.account.n: the backfill fires the triggers a_before, b_after"), "{got}");

        let skip = c.p.plan(PlanOptions { skip_backfill: true, ..c.options() }).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let hazards: Vec<&str> = skip.plan.as_ref().unwrap().hazards.iter().map(|h| h.typ.as_str()).collect();
        assert_eq!(hazards, ["EXPAND_APP_COMPAT", "EXPAND_DATA_HIDDEN"]);
        assert!(!skip.sql.contains("backfill, in batches"), "{}", skip.sql);

        c.after(&wide(TRIGGERS).replace("n bigint", "n bigint NOT NULL"));
        let got = c.refused(PlanOptions { skip_backfill: true, ..c.options() }, "EXPAND_REFUSED").await;
        assert!(got.contains("--skip-backfill leaves old rows null"), "{got}");
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn an_annotation_with_nothing_to_do_does_not_block() {
    for major in majors() {
        let c = Case::new("noop", major, "CREATE TABLE account (id int PRIMARY KEY, n bigint);\n").await;
        c.after("CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand from integer\n  n bigint,\n  -- @rizome:expand from text\n  m int\n);\n");
        let r = c.applied(c.options()).await;
        assert!(r.plan.expand.is_empty() && r.plan.sql.contains("ADD COLUMN"), "{}", r.plan.sql);
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn check_validates_the_annotation() {
    for major in majors() {
        let c = Case::new("check", major, BASE).await;
        for (using, ok) in [("", true), (" using n::bigint", true), (" using missing", false)] {
            c.after(&format!("CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand from integer{using}\n  n bigint\n);\n"));
            let r = c.p.check(&CheckOptions { reference: "main".into(), no_plan: true }).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
            let bad: Vec<_> = r.errors.iter().filter(|e| e.code == "EXPAND_REFUSED").collect();
            assert_eq!(bad.is_empty(), ok, "using {using:?}: {}", errors_string(&r.errors));
            assert!(bad.iter().all(|e| e.node == "column:public.account.n" && e.msg.starts_with("@rizome:expand: ERROR: column \"missing\"")), "{bad:?}");
        }
        c.end().await;
    }
}

fn marker() -> (String, String) {
    let tail = format!("probe-{}-{}", std::process::id(), std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos());
    let leak = format!("CREATE FUNCTION leak() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RAISE LOG '%', 'rz' || '{tail}'; RETURN 1; END $$;\n");
    (format!("rz{tail}"), leak)
}

fn logged(major: i32, marker: &str) -> usize {
    let out = Command::new("docker").args(["logs", "--since", "15m", &format!("rizome-scratch-{major}")]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    [out.stdout, out.stderr].iter().map(|b| String::from_utf8_lossy(b).matches(marker).count()).sum()
}

fn annotated(annotation: &str, column: &str, extra: &str) -> String {
    format!("CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand {annotation}\n  {column}\n);\n{extra}")
}

const INJECTED: [(&str, &str); 3] = [
    ("from ) AS (SELECT leak()", "the type is not valid"),
    ("from integer using n) STORED, x int DEFAULT (leak()", "the expression is not valid"),
    ("from integer using leak()); SELECT (1", "the expression is not valid"),
];

async fn check(p: &Project) -> Vec<rizome::model::Error> {
    let r = p.check(&CheckOptions { reference: "main".into(), no_plan: false }).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    r.errors.into_iter().filter(|e| e.code == "EXPAND_REFUSED" || e.code == app::CODE_NOT_ALLOWED).collect()
}

#[tokio::test]
#[ignore]
async fn annotation_text_cannot_leave_its_place() {
    for major in majors() {
        let (seen, leak) = marker();
        let c = Case::new("inject", major, &format!("{BASE}{leak}")).await;
        for (annotation, message) in INJECTED {
            c.after(&annotated(annotation, "n bigint", &leak));
            let got = c.refused(c.options(), "EXPAND_REFUSED").await;
            assert!(got.contains(message), "pg{major} plan {annotation:?}: {got}");
            let got = errors_string(&check(&c.p).await);
            assert!(got.contains(message), "pg{major} check {annotation:?}: {got}");
            assert_eq!(logged(major, &seen), 0, "pg{major} {annotation:?} ran");
        }
        for annotation in ["from numeric(10,2) using n::bigint", "from text[] using cardinality(n)", "from integer using n + length(')((;')",
            "from int --\r/* ) AS (SELECT leak() */"] {
            c.after(&annotated(annotation, "n bigint", &leak));
            let got = check(&c.p).await;
            assert!(got.is_empty(), "pg{major} {annotation}: {}", errors_string(&got));
            assert_eq!(logged(major, &seen), 0, "pg{major} {annotation:?} ran");
        }
        c.after(&annotated("from integer using n + length(')((;')", "n bigint", &leak));
        let r = c.p.plan(c.options()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(r.errors.is_empty() && r.expand.len() == 1, "{}", errors_string(&r.errors));
        c.end().await;
    }
}

fn not_allowed<T>(r: Result<T, rizome::model::Errors>, what: &str) {
    let errs = r.err().unwrap_or_else(|| panic!("{what} was not refused"));
    assert!(errs[0].code == app::CODE_NOT_ALLOWED && errs[0].msg.starts_with("a project opened as untrusted never runs hand-written SQL"),
        "{what}: {errs:?}");
}

#[tokio::test]
#[ignore]
async fn an_untrusted_project_never_evaluates_an_annotation() {
    for major in majors() {
        let (seen, leak) = marker();
        let c = Case::new("untrusted", major, &format!("{BASE}{leak}")).await;
        let u = app::open_untrusted(&c.dir).unwrap();
        for annotation in ["from integer", "from integer using leak()", INJECTED[0].0, INJECTED[1].0] {
            c.after(&annotated(annotation, "n bigint", &leak));
            not_allowed(u.plan(c.options()).await, annotation);
            not_allowed(u.apply(c.options(), "test").await, annotation);
            let got = check(&u).await;
            assert!(got.is_empty(), "pg{major} {annotation:?}: {}", errors_string(&got));
        }
        assert_eq!(logged(major, &seen), 0, "pg{major}: annotation text ran");

        let noop = annotated(INJECTED[0].0, "n int", &leak).replace("n int\n", "n int,\n  -- @rizome:expand from ) AS (SELECT leak()\n  m int\n");
        c.after(&noop);
        let got = check(&u).await;
        assert!(got.is_empty(), "pg{major} no-op: {}", errors_string(&got));
        let r = u.apply(c.options(), "test").await.unwrap_or_else(|e| panic!("pg{major} no-op: {}", errors_string(&e)));
        assert!(r.applied && r.plan.errors.is_empty() && r.plan.sql.contains("ADD COLUMN"), "{}", errors_string(&r.plan.errors));
        assert_eq!(logged(major, &seen), 0, "pg{major}: a no-op annotation ran");

        exec(&c.t.db, "CREATE TABLE rizome_migration.expand (table_id text PRIMARY KEY, column_id text NOT NULL, phase text NOT NULL,
            spec jsonb NOT NULL, rows_done bigint NOT NULL DEFAULT 0)").await;
        u.plan(c.options()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        exec(&c.t.db, "INSERT INTO rizome_migration.expand VALUES ('table:public.account', 'column:public.account.n', 'ready', '{}')").await;
        not_allowed(u.plan(c.options()).await, "plan with an open change");
        not_allowed(u.apply(c.options(), "test").await, "apply with an open change");
        c.end().await;
    }
}
