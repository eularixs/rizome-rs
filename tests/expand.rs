use rizome::app::{self, ApplyResult, CheckOptions, PlanOptions, Project};
use rizome::db::{self, PgPool};
use rizome::model::errors_string;
use rizome::postgres::{self, TempDB};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
        exec(&c.t.db, &format!("CREATE ROLE {role} LOGIN PASSWORD 'x'; GRANT CREATE, CONNECT, TEMPORARY ON DATABASE {database} TO {role}; ALTER SCHEMA public OWNER TO {role}")).await;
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
        for (what, o) in [("contract", c.contract()), ("abort", c.abort())] {
            not_allowed(u.apply(o, "test").await, what);
        }
        exec(&c.t.db, "DELETE FROM rizome_migration.expand").await;
        for (what, o) in [("contract", c.contract()), ("abort", c.abort())] {
            not_allowed(u.apply(o, "test").await, what);
        }
        c.end().await;
    }
}

const DUMP: &str = "SELECT string_agg(line, E'\\n' ORDER BY line) FROM (
	SELECT format('col %s.%s %s %s %s %s %s', c.relname, a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull,
		pg_get_expr(d.adbin, d.adrelid), a.attacl, col_description(c.oid, a.attnum)) AS line
		FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
		LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
		WHERE c.relnamespace = 'public'::regnamespace AND c.relkind IN ('r', 'v')
	UNION ALL SELECT format('idx %s %s', pg_get_indexdef(i.indexrelid), obj_description(i.indexrelid, 'pg_class'))
		FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid WHERE c.relnamespace = 'public'::regnamespace
	UNION ALL SELECT format('con %s %s %s %s', conname, pg_get_constraintdef(oid), convalidated, obj_description(oid, 'pg_constraint'))
		FROM pg_constraint WHERE connamespace = 'public'::regnamespace
	UNION ALL SELECT format('trg %s', pg_get_triggerdef(oid)) FROM pg_trigger WHERE NOT tgisinternal
	UNION ALL SELECT format('pol %s %s %s', polname, pg_get_expr(polqual, polrelid), pg_get_expr(polwithcheck, polrelid)) FROM pg_policy
	UNION ALL SELECT format('view %s %s %s %s', relname, pg_get_viewdef(oid), relacl, obj_description(oid, 'pg_class'))
		FROM pg_class WHERE relkind = 'v' AND relnamespace = 'public'::regnamespace
	UNION ALL SELECT format('seq %s %s %s', c.relname, s.seqtypid::regtype, (SELECT a.attname FROM pg_depend d JOIN pg_attribute a
			ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid WHERE d.objid = c.oid AND d.deptype = 'a'))
		FROM pg_sequence s JOIN pg_class c ON c.oid = s.seqrelid WHERE c.relnamespace = 'public'::regnamespace
	UNION ALL SELECT format('fn %s', proname) FROM pg_proc WHERE pronamespace = to_regnamespace('rizome_migration')
) x";

const N_TYPE: &str = "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'account'::regclass AND attname = 'n'";
const LEFTOVER: &str = "SELECT count(*)::text FROM pg_attribute WHERE attrelid = 'account'::regclass AND attname LIKE '\\_\\_rz\\_%' AND NOT attisdropped";
const RESUME_BEFORE: &str = "CREATE TABLE account (\n  id int PRIMARY KEY,\n  n int NOT NULL,\n  CONSTRAINT n_positive CHECK (n > 0)\n);\n\
    CREATE INDEX account_n_idx ON account (n);\nCREATE TABLE other (id int PRIMARY KEY);\n";
const RESUME_SEED: &str = "INSERT INTO account SELECT g, g FROM generate_series(1, 250) g";
const RESUME_VALUES: &str = "SELECT count(*) FROM account WHERE n IS DISTINCT FROM CASE WHEN id <= 10 THEN id + 1000 ELSE id END";
const RESUME_WRITE: &str = "UPDATE account SET n = n + 1000 WHERE id <= 10; INSERT INTO account (id, n) VALUES (900, 900); DELETE FROM account WHERE id = 20";
const POINTS: [&str; 4] = ["prepared", "backfilled", "ready", "swapped"];

fn resume_after() -> String {
    RESUME_BEFORE.replace("  n int NOT NULL", "  -- @rizome:expand from integer\n  n bigint NOT NULL")
}

fn blocking<T: Send + 'static, F>(run: impl FnOnce() -> F + Send + 'static) -> T
where F: std::future::Future<Output = T> {
    std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(run())).join().unwrap()
}

fn sql(url: &str, q: &str) -> Result<(), String> {
    let (url, q) = (url.to_string(), q.to_string());
    blocking(move || async move {
        let mut c = db::connect(&url).await.map_err(|e| e.to_string())?;
        let out = db::raw_sql(&q).execute(&mut c).await.map(|_| ()).map_err(|e| e.to_string());
        db::close(c).await;
        out
    })
}

fn hook(f: impl Fn(&str) + Send + Sync + 'static) -> Option<postgres::Hook> {
    Some(postgres::Hook(Arc::new(f)))
}

fn as_role(url: &str, role: &str) -> String {
    format!("postgres://{role}:x@{}", url.split_once('@').unwrap().1)
}

async fn int(db: &PgPool, q: &str) -> i64 {
    db::query_scalar(q).fetch_one(db).await.unwrap()
}

fn contract(url: &str) -> PlanOptions {
    PlanOptions { db: url.into(), phase: "contract".into(), ..Default::default() }
}

fn abort(url: &str) -> PlanOptions {
    PlanOptions { db: url.into(), abort: true, ..Default::default() }
}

impl Case {
    async fn seeded(name: &str, major: i32, before: &str, seed: &str) -> Case {
        let c = Case::new(name, major, before).await;
        if !seed.is_empty() {
            exec(&c.t.db, seed).await;
        }
        c
    }

    fn expand(&self) -> PlanOptions {
        PlanOptions { batch_size: 100, ..self.options() }
    }

    fn contract(&self) -> PlanOptions {
        contract(&self.t.url)
    }

    fn abort(&self) -> PlanOptions {
        abort(&self.t.url)
    }

    async fn int(&self, q: &str) -> i64 {
        int(&self.t.db, q).await
    }

    async fn text(&self, q: &str) -> String {
        text(&self.t.db, q).await
    }

    async fn role(&self, prefix: &str) -> String {
        format!("{prefix}{}", self.text("SELECT current_database()::text").await.trim_start_matches("rizome_"))
    }

    async fn drop_role(&self, role: &str) {
        exec(&self.t.db, &format!("DROP OWNED BY {role}; DROP ROLE {role}")).await;
    }

    async fn clean(&self) {
        self.clean_as(&self.t.url).await;
    }

    async fn clean_as(&self, url: &str) {
        let st = self.p.status(url, "").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(st.drift.is_empty() && st.pending.is_empty(), "status: {st:?}");
        let r = self.p.plan(PlanOptions { db: url.into(), ..Default::default() }).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(r.errors.is_empty() && r.plan.as_ref().unwrap().empty() && r.changes.is_empty() && r.expand.is_empty(),
            "plan after swap: {}\n{}", errors_string(&r.errors), r.sql);
        let p = self.p.pull(url, true).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(p.written.is_empty() && p.changed.is_empty(), "pull: {p:?}");
    }

    fn stop(&self, url: &str, point: &str) {
        self.stop_with(PlanOptions { db: url.into(), ..self.expand() }, point);
    }

    fn stop_with(&self, mut o: PlanOptions, point: &str) {
        let (dir, at) = (self.dir.clone(), point.to_string());
        o.hook = hook(move |p| assert!(p != at, "stop here"));
        let stopped = std::thread::spawn(move || {
            let p = app::open(&dir, false).unwrap();
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(p.apply(o, "test")).map(|r| (r.applied, errors_string(&r.plan.errors)))
        })
        .join();
        assert!(stopped.is_err(), "not stopped at {point}: {:?}", stopped.map(|r| r.map_err(|e| errors_string(&e))));
    }

    async fn after_crash(&self, o: PlanOptions) {
        let start = std::time::Instant::now();
        loop {
            match self.p.apply(o.clone(), "test").await {
                Err(e) if e.iter().any(|e| e.code == app::CODE_LOCKED) && start.elapsed() < Duration::from_secs(60) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                r => {
                    let r = r.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
                    assert!(r.applied && r.plan.errors.is_empty(), "{}", errors_string(&r.plan.errors));
                    return;
                }
            }
        }
    }
}

fn mid_change(dir: PathBuf, url: String, o: PlanOptions) {
    blocking(move || async move {
        let p = app::open(&dir, false).unwrap();
        let st = p.status(&url, "").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(st.drift.is_empty() && st.expand.len() == 1 && st.expand[0].phase == "ready", "status while open: {st:?}");
        let r = p.plan(o.clone()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(r.errors.is_empty() && r.drift.is_empty() && r.expand.len() == 1 && r.plan.as_ref().unwrap().empty(),
            "plan while open: {}\n{}", errors_string(&r.errors), r.sql);
        let pulled = p.pull(&url, true).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!format!("{pulled:?}").contains("__rz_"), "pull while open: {pulled:?}");
        let errs = p.apply(o, "second").await.err().expect("a second apply was not locked out");
        assert!(errs.iter().any(|e| e.code == app::CODE_LOCKED), "{}", errors_string(&errs));
    })
}

const PRESERVE: &str = "CREATE TABLE account (
  id int PRIMARY KEY,
  n int NOT NULL DEFAULT 5 CHECK (n > 0),
  ref int,
  CONSTRAINT account_ref_key UNIQUE (ref),
  CONSTRAINT account_n_small CHECK (n < 100000)
);
CREATE TABLE other (id int PRIMARY KEY);
CREATE TABLE child (id serial PRIMARY KEY, n int CONSTRAINT child_n_fk REFERENCES other (id));
CREATE INDEX account_n_idx ON account ((n + 1)) WHERE n > 2;
CREATE INDEX account_n_hash ON account USING hash (n);
CREATE VIEW account_view AS SELECT id, n FROM account;
CREATE VIEW account_view_view AS SELECT n FROM account_view;
CREATE FUNCTION account_total() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT sum(n) FROM account; END;
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER a_touch BEFORE UPDATE OF n ON account FOR EACH ROW WHEN (NEW.n > 0) EXECUTE FUNCTION touch();
ALTER TABLE account ENABLE ROW LEVEL SECURITY;
CREATE POLICY account_all ON account USING (n > 0) WITH CHECK (n > 0);
";

fn stripped(dump: &str) -> String {
    dump.lines().filter(|l| !l.contains("__rz_") && !l.contains("~rizome") && !l.starts_with("fn "))
        .map(|l| ["account", "account_view", "account_view_view"].iter()
            .fold(l.to_string(), |l, rel| l.replace(&format!("col {rel}.n bigint"), &format!("col {rel}.n integer"))))
        .collect::<Vec<_>>().join("\n")
}

#[tokio::test]
#[ignore]
async fn expand_preserves_everything() {
    for major in majors() {
        let c = Case::seeded("preserve", major, PRESERVE,
            "INSERT INTO other VALUES (1), (2); INSERT INTO account SELECT g, g, g FROM generate_series(1, 50) g").await;
        let role = c.role("rz_app_").await;
        exec(&c.t.db, &format!("CREATE ROLE {role} LOGIN PASSWORD 'x'; GRANT USAGE ON SCHEMA public TO {role}; GRANT SELECT (n), INSERT (id, n), UPDATE (n) ON account TO {role}; \
            GRANT SELECT (id) ON account TO {role}; GRANT SELECT ON account_view TO {role}; DO $$ BEGIN EXECUTE format('GRANT CONNECT ON DATABASE %I TO {role}', current_database()); END $$; \
            COMMENT ON COLUMN account.n IS 'the n'; COMMENT ON INDEX account_n_hash IS 'h'; COMMENT ON CONSTRAINT account_n_small ON account IS 'small'; \
            COMMENT ON VIEW account_view IS 'view'; ALTER TABLE account ALTER COLUMN n SET STATISTICS 77")).await;
        let before = c.text(DUMP).await;
        c.after(&PRESERVE.replacen("  n int NOT NULL", "  -- @rizome:expand from integer\n  n bigint NOT NULL", 1));
        let (writer, dir, url) = (as_role(&c.t.url, &role), c.dir.clone(), c.t.url.clone());
        let wrote = Arc::new(AtomicUsize::new(0));
        let (count, mid) = (wrote.clone(), c.expand());
        let mut o = c.expand();
        o.hook = hook(move |point| {
            if point == "swap-uncommitted" || point == "batch-uncommitted" {
                return;
            }
            if point == "ready" {
                mid_change(dir.clone(), url.clone(), mid.clone());
            }
            let w = count.fetch_add(1, SeqCst) + 1;
            sql(&writer, &format!("INSERT INTO account (id, n) VALUES ({}, {})", 1000 + w, w + 1)).unwrap_or_else(|e| panic!("{point}: {e}"));
            sql(&writer, &format!("UPDATE account SET n = {} WHERE id = {w}", 500 + w)).unwrap_or_else(|e| panic!("{point}: {e}"));
        });
        c.applied(o).await;
        let w = wrote.load(SeqCst) as i64;
        assert!(w >= 5 && c.int("SELECT count(*) FROM account").await == 50 + w, "writes lost: {w}");
        assert_eq!(c.int(&format!("SELECT count(*) FROM account WHERE (id <= {w} AND n <> 500 + id) OR (id > 1000 AND n <> id - 999) OR (id > {w} AND id <= 50 AND n <> id)")).await, 0);
        c.clean().await;
        assert_eq!(stripped(&before), stripped(&c.text(DUMP).await), "not preserved");
        assert_eq!(c.int("SELECT attstattarget::bigint FROM pg_attribute WHERE attrelid = 'account'::regclass AND attname = 'n'").await, 77);
        c.drop_role(&role).await;
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_long_names_other_changes_and_skip_backfill() {
    for major in majors() {
        let (table, column) = ("t".repeat(63), "c".repeat(63));
        let before = format!("CREATE TABLE o (id bigint PRIMARY KEY);\nCREATE TABLE {table} (\n  id int PRIMARY KEY,\n  {column} int CONSTRAINT long_fk REFERENCES o (id)\n);\nCREATE INDEX long_idx ON {table} ({column});\n");
        let c = Case::seeded("long", major, &before,
            &format!("INSERT INTO o VALUES (1); INSERT INTO {table} SELECT g, 1 FROM generate_series(1, 300) g")).await;
        c.after(&before.replacen(&format!("  {column} int"), &format!("  -- @rizome:expand from integer\n  {column} bigint"), 1));
        c.applied(c.expand()).await;
        c.clean().await;
        assert_eq!(c.int(&format!("SELECT count(*) FROM {table} WHERE {column} = 1 AND pg_typeof({column}) = 'bigint'::regtype")).await, 300);
        assert!(sql(&c.t.url, &format!("INSERT INTO {table} (id, {column}) VALUES (1000, 2)")).is_err(), "the foreign key is gone");
        c.end().await;

        let c = Case::seeded("elsewhere", major, &format!("{BASE}CREATE TABLE o (id int PRIMARY KEY);\n"),
            "INSERT INTO account SELECT g, g FROM generate_series(1, 300) g").await;
        c.after(&wide("CREATE TABLE o (id int PRIMARY KEY, extra text);\n"));
        c.applied(c.expand()).await;
        c.clean().await;
        exec(&c.t.db, "INSERT INTO o (id, extra) VALUES (1, 'x')").await;
        c.end().await;

        let c = Case::seeded("skip", major, BASE, "INSERT INTO account SELECT g, g FROM generate_series(1, 300) g").await;
        c.after(&wide(""));
        let url = c.t.url.clone();
        let o = PlanOptions { skip_backfill: true, hook: hook(move |point| {
            if point == "prepared" {
                sql(&url, "UPDATE account SET n = 7 WHERE id = 1").unwrap();
            }
        }), ..c.expand() };
        c.applied(o).await;
        c.clean().await;
        assert_eq!(c.int("SELECT count(*) FROM account WHERE n IS NULL").await, 299);
        assert_eq!(c.int("SELECT n FROM account WHERE id = 1").await, 7);
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_stops_on_bad_data() {
    for major in majors() {
        for (i, (seed, after, using, want)) in [
            ("INSERT INTO account SELECT g, CASE WHEN g = 731 THEN 'x' ELSE g::text END FROM generate_series(1, 1000) g", "n integer", "n::integer", "(id=731)"),
            ("INSERT INTO account VALUES (1, '1'), (2, '99999')", "n smallint", "n::smallint", "(id=2)"),
            ("INSERT INTO account VALUES (1, 'ab'), (2, 'abc')", "n varchar(2)", "n", "(id=2)"),
            ("INSERT INTO account VALUES (1, '1'), (2, '')", "n integer NOT NULL", "NULLIF(n, '')::integer", "null"),
            ("INSERT INTO account VALUES (1, '1'), (2, '01')", "n integer UNIQUE", "n::integer", "collide"),
        ].into_iter().enumerate() {
            let constraint = if after.contains("NOT NULL") { " NOT NULL" } else if after.contains("UNIQUE") { " UNIQUE" } else { "" };
            let c = Case::seeded(&format!("bad{i}"), major, &format!("CREATE TABLE account (id int PRIMARY KEY, n text{constraint});\n"), seed).await;
            c.after(&annotated(&format!("from text using {using}"), after, ""));
            let got = c.refused(c.expand(), "EXPAND_CONVERSION").await;
            assert!(got.contains(want), "pg{major} {after}: {got}");
            assert_eq!(c.int("SELECT count(*) FROM rizome_migration.node_state WHERE node_id = 'column:public.account.n' AND live_hash = ''").await, 0);
            c.end().await;
        }
    }
}

#[tokio::test]
#[ignore]
async fn a_positional_insert_is_refused_until_contract() {
    const REFUSED: &str = "name the columns in INSERT and COPY";
    for major in majors() {
        for (i, (before, after, seed, positional, full, short, named)) in [
            (BASE.to_string(), wide(""), "INSERT INTO account VALUES (1, 1)", "(2, 2)", "3\\t3\\t3", "7\\t7",
                "INSERT INTO account (id, n) VALUES (4, 4)"),
            ("CREATE TABLE account (id serial PRIMARY KEY, v text);\n".into(),
                "CREATE TABLE account (\n  -- @rizome:expand from integer\n  id bigserial PRIMARY KEY,\n  v text\n);\n".into(),
                "INSERT INTO account (v) VALUES ('a')", "(500, 'x')", "501\\tx\\t501", "7\\t7", "INSERT INTO account (v) VALUES ('b')"),
        ].into_iter().enumerate() {
            let c = Case::seeded(&format!("positional{i}"), major, &before, seed).await;
            c.after(&after);
            c.applied(c.expand()).await;
            let count = c.int("SELECT count(*) FROM account").await;
            let refused = |q: &str, what: &str| {
                let e = sql(&c.t.url, q).err().unwrap_or_else(|| panic!("{what} was stored"));
                assert!(e.contains(REFUSED), "{what}: {e}");
            };
            refused(&format!("INSERT INTO account VALUES {positional}"), "positional insert");
            refused(&format!("COPY account FROM PROGRAM $c$printf '{full}\\n'$c$"), "full copy");
            assert!(sql(&c.t.url, &format!("COPY account FROM PROGRAM $c$printf '{short}\\n'$c$")).is_err(), "short copy was accepted");
            let old = c.text("SELECT attname::text FROM pg_attribute WHERE attrelid = 'account'::regclass AND attname LIKE '\\_\\_rz\\_old\\_%'").await;
            refused(&format!("UPDATE account SET {old} = 99"), "writing the old column");
            assert_eq!(c.int("SELECT count(*) FROM account").await, count, "something was stored");
            exec(&c.t.db, named).await;
            exec(&c.t.db, &format!("UPDATE account SET {old} = NULL; DELETE FROM account WHERE false")).await;
            c.applied(PlanOptions { allow_hazards: vec!["all".into()], force_contract: true, ..c.contract() }).await;
            c.end().await;
        }
    }
}

#[tokio::test]
#[ignore]
async fn a_writer_with_other_output_settings_stores_the_same_text() {
    for major in majors() {
        for (name, kind, value, setting) in [
            ("float8", "double precision", "0.1::float8 + 0.2::float8", "extra_float_digits = 0"),
            ("float4", "real", "1.0000001::real", "extra_float_digits = -3"),
            ("bytea", "bytea", "'\\x0001ff'::bytea", "bytea_output = 'escape'"),
            ("interval", "interval", "'1 year 2 days 03:04:05'::interval", "IntervalStyle = 'iso_8601'"),
        ] {
            if major == 18 && name == "interval" {
                continue;
            }
            let c = Case::seeded(name, major, &format!("CREATE TABLE account (id int PRIMARY KEY, n {kind});\n"),
                &format!("INSERT INTO account SELECT g, {value} FROM generate_series(1, 50) g")).await;
            c.after(&annotated(&format!("from {kind} using n::text"), "n text", ""));
            let wrote = Arc::new(AtomicUsize::new(0));
            let (url, seen) = (c.t.url.clone(), wrote.clone());
            let o = PlanOptions { hook: hook(move |point| {
                if point == "ready" {
                    seen.fetch_add(1, SeqCst);
                    sql(&url, &format!("SET {setting}; INSERT INTO account VALUES (51, {value}); UPDATE account SET n = n WHERE id = 1")).unwrap();
                }
            }), ..c.expand() };
            c.applied(o).await;
            assert_eq!(wrote.load(SeqCst), 1, "no write during the change");
            let texts = c.text("SELECT string_agg(DISTINCT n, ' | ') FROM account").await;
            assert_eq!(c.int("SELECT count(DISTINCT n) FROM account").await, 1, "pg{major} {name}: {texts}");
            c.end().await;
        }
    }
}

#[test]
#[ignore]
fn expand_crash_child() {
    let Ok(dir) = std::env::var("RZ_CRASH_DIR") else { return };
    let at: usize = std::env::var("RZ_CRASH_AT").unwrap().parse().unwrap();
    let calls = AtomicUsize::new(0);
    let mode = std::env::var("RZ_CRASH_MODE").unwrap_or_default();
    let phase = if mode == "contract" { "contract".into() } else { String::new() };
    let o = PlanOptions { db: std::env::var("RZ_CRASH_URL").unwrap(), allow_hazards: vec!["all".into()], batch_size: 100, phase,
        abort: mode == "abort",
        hook: hook(move |point| {
            if calls.fetch_add(1, SeqCst) + 1 == at {
                println!("\nKILL {point}");
                std::process::abort();
            }
        }), ..Default::default() };
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let r = app::open(Path::new(&dir), false).unwrap().apply(o, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(r.applied, "{}", errors_string(&r.plan.errors));
        println!("\nDONE");
    });
}

fn crash(c: &Case, mode: &str, k: usize) -> Option<String> {
    let out = Command::new(std::env::current_exe().unwrap()).args(["expand_crash_child", "--exact", "--ignored", "--nocapture"])
        .env("RZ_CRASH_DIR", &c.dir).env("RZ_CRASH_URL", &c.t.url).env("RZ_CRASH_AT", k.to_string()).env("RZ_CRASH_MODE", mode).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    if let Some((_, point)) = text.split_once("KILL ").filter(|_| !out.status.success()) {
        return Some(point.lines().next().unwrap().to_string());
    }
    assert!(out.status.success() && text.contains("DONE"), "child {k}: {text}\n{}", String::from_utf8_lossy(&out.stderr));
    None
}

#[tokio::test]
#[ignore]
async fn expand_resumes_after_being_killed_at_every_point() {
    for major in majors() {
        for mode in ["expand", "contract", "abort"] {
            let mut points = Vec::new();
            for k in 1.. {
                let c = Case::seeded(&format!("crash-{mode}{k}"), major, RESUME_BEFORE, RESUME_SEED).await;
                let start = c.text(CATALOG).await;
                c.after(&resume_after());
                match mode {
                    "contract" => drop(c.applied(c.expand()).await),
                    "abort" => c.stop(&c.t.url, "ready"),
                    _ => {}
                }
                let Some(point) = crash(&c, mode, k) else {
                    c.end().await;
                    break;
                };
                exec(&c.t.db, RESUME_WRITE).await;
                match mode {
                    "contract" => c.after_crash(c.contract()).await,
                    "abort" => {
                        c.after_crash(c.abort()).await;
                        assert_eq!(c.text(CATALOG).await, start, "killed at {point}: abort left something");
                        c.applied(c.expand()).await;
                        c.applied(c.contract()).await;
                    }
                    _ => {
                        c.after_crash(c.expand()).await;
                        c.applied(c.contract()).await;
                    }
                }
                assert_eq!((c.int(RESUME_VALUES).await, c.int("SELECT count(*) FROM account").await), (0, 250), "killed at {point}");
                assert_eq!(c.text(N_TYPE).await, "bigint", "killed at {point}");
                assert_eq!(c.int("SELECT count(*) FROM rizome_migration.expand").await, 0, "killed at {point}");
                c.clean().await;
                points.push(point);
                c.end().await;
            }
            println!("pg{major} {mode}: killed at {} points: {}", points.len(), points.join(" "));
            assert!(points.len() >= if mode == "expand" { 11 } else { 2 }, "{mode}: {points:?}");
        }
    }
}

#[tokio::test]
#[ignore]
async fn expand_survives_a_terminated_apply() {
    const TERMINATE: &str = "SELECT count(pg_terminate_backend(pid)) FROM pg_locks WHERE locktype = 'advisory' AND granted
		AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
    for major in majors() {
        for during in ["backfill", "index"] {
            let c = Case::seeded(during, major, RESUME_BEFORE, RESUME_SEED).await;
            c.after(&resume_after());
            let url = c.t.url.clone();
            let batches = AtomicUsize::new(0);
            let waiter: Arc<Mutex<Option<std::thread::JoinHandle<bool>>>> = Default::default();
            let started = waiter.clone();
            let o = PlanOptions { hook: hook(move |point| {
                if during == "backfill" && point == "batch-uncommitted" && batches.fetch_add(1, SeqCst) == 1 {
                    let url = url.clone();
                    assert_eq!(blocking(move || async move {
                        let db = db::open_pool(&url).await.unwrap();
                        int(&db, TERMINATE).await
                    }), 1);
                }
                if during != "index" || point != "backfilled" {
                    return;
                }
                let (url, (ready, held)) = (url.clone(), std::sync::mpsc::channel());
                *started.lock().unwrap() = Some(std::thread::spawn(move || blocking(move || async move {
                    let mut hold = db::connect(&url).await.unwrap();
                    db::raw_sql("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").execute(&mut hold).await.unwrap();
                    ready.send(()).unwrap();
                    let db = db::open_pool(&url).await.unwrap();
                    for _ in 0..3000 {
                        let n = int(&db, "SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = current_database()
								AND query LIKE 'CREATE INDEX CONCURRENTLY%' AND wait_event_type = 'Lock'").await;
                        if n == 1 {
                            return true;
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    false
                })));
                held.recv().unwrap();
            }), ..c.expand() };
            let r = c.p.apply(o, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
            assert!(!r.applied, "terminated apply was applied");
            let waited = waiter.lock().unwrap().take();
            if let Some(w) = waited {
                assert!(w.join().unwrap(), "the index build never waited");
                assert_eq!(c.int("SELECT count(*) FROM pg_index WHERE NOT indisvalid").await, 1, "no invalid twin left behind");
            }
            exec(&c.t.db, RESUME_WRITE).await;
            c.after_crash(c.expand()).await;
            c.clean().await;
            assert_eq!((c.int(RESUME_VALUES).await, c.int("SELECT count(*) FROM pg_index WHERE NOT indisvalid").await), (0, 0));
            c.end().await;
        }
    }
}

#[tokio::test]
#[ignore]
async fn expand_retries_a_lock_timeout() {
    for major in majors() {
        let c = Case::seeded("retry", major, RESUME_BEFORE, RESUME_SEED).await;
        c.after(&resume_after());
        let url = c.t.url.clone();
        let retries = Arc::new(AtomicUsize::new(0));
        let release: Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>> = Default::default();
        let stalled: Arc<Mutex<Option<std::thread::JoinHandle<Duration>>>> = Default::default();
        let (seen, holder, query) = (retries.clone(), release.clone(), stalled.clone());
        let o = PlanOptions { hook: hook(move |point| match point {
            "ready" => {
                let (ready, held) = std::sync::mpsc::channel();
                let (done, wait) = std::sync::mpsc::channel::<()>();
                let at = url.clone();
                std::thread::spawn(move || blocking(move || async move {
                    let mut c = db::connect(&at).await.unwrap();
                    db::raw_sql("BEGIN; SELECT count(*) FROM account").execute(&mut c).await.unwrap();
                    ready.send(()).unwrap();
                    let _ = wait.recv();
                    db::raw_sql("ROLLBACK").execute(&mut c).await.unwrap();
                    db::close(c).await;
                }));
                held.recv().unwrap();
                *holder.lock().unwrap() = Some(done);
                let at = url.clone();
                *query.lock().unwrap() = Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    let start = std::time::Instant::now();
                    sql(&at, "SELECT count(*) FROM account").unwrap();
                    start.elapsed()
                }));
            }
            "retry" if seen.fetch_add(1, SeqCst) == 1 => drop(holder.lock().unwrap().take()),
            _ => {}
        }), ..c.expand() };
        c.applied(o).await;
        let waited = stalled.lock().unwrap().take().unwrap().join().unwrap();
        assert!(retries.load(SeqCst) == 2 && waited < Duration::from_secs(3), "{} retries, a query stalled {waited:?}", retries.load(SeqCst));
        c.clean().await;
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_gives_up_after_too_many_lock_timeouts() {
    if std::env::var("RIZOME_SLOW_TESTS").is_err() {
        return;
    }
    let c = Case::seeded("timeout", 18, RESUME_BEFORE, RESUME_SEED).await;
    c.after(&resume_after());
    c.stop(&c.t.url, "ready");
    let mut hold = db::connect(&c.t.url).await.unwrap();
    db::raw_sql("BEGIN; SELECT count(*) FROM account").execute(&mut hold).await.unwrap();
    let r = c.p.apply(c.expand(), "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    assert!(!r.applied && r.plan.errors.iter().any(|e| e.code == "EXPAND_LOCK_TIMEOUT"), "{}", errors_string(&r.plan.errors));
    db::close(hold).await;
    c.after_crash(c.expand()).await;
    c.clean().await;
    c.end().await;
}

#[tokio::test]
#[ignore]
async fn an_open_change_blocks_other_work_on_the_table() {
    for major in majors() {
        let c = Case::seeded("open", major, RESUME_BEFORE, RESUME_SEED).await;
        let start = c.text(CATALOG).await;
        c.applied(c.contract()).await;
        c.applied(c.abort()).await;
        let after = resume_after();
        c.after(&after);
        for point in ["prepared", "batch-uncommitted", "backfilled", "ready"] {
            c.stop(&c.t.url, point);
            c.refused(c.contract(), "EXPAND_IN_PROGRESS").await;
            for changed in [after.replacen("n bigint", "n numeric", 1), after.replacen("from integer", "from integer using n + 1", 1)] {
                c.after(&changed);
                c.refused(c.expand(), "EXPAND_SPEC_CHANGED").await;
            }
            c.after(&after);
            c.applied(c.abort()).await;
            assert_eq!(c.text(CATALOG).await, start, "abort at {point} left something");
            assert_eq!(c.int("SELECT count(*) FROM rizome_migration.expand").await, 0);
        }

        c.stop(&c.t.url, "ready");
        exec(&c.t.db, "ALTER TABLE account DISABLE TRIGGER \"~rizome_sync\"").await;
        c.refused(c.expand(), "EXPAND_STATE_CHANGED").await;
        c.applied(c.abort()).await;

        c.stop(&c.t.url, "ready");
        c.stop_with(c.abort(), "aborting");
        exec(&c.t.db, "INSERT INTO account (id, n) VALUES (600, 600)").await;
        exec(&c.t.db, "UPDATE account SET n = 1 WHERE id = 1").await;
        exec(&c.t.db, "UPDATE account SET n = 1 WHERE id = 1").await;
        exec(&c.t.db, "DELETE FROM account WHERE id = 600").await;
        let got = c.refused(c.expand(), "EXPAND_IN_PROGRESS").await;
        assert!(got.contains("an abort of this change did not finish"), "{got}");
        c.after_crash(c.abort()).await;
        exec(&c.t.db, "UPDATE account SET n = 1 WHERE id = 1").await;

        c.applied(c.expand()).await;
        let st = c.p.status(&c.t.url, "").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(st.expand.len() == 1 && st.expand[0].phase == "swapped", "{st:?}");
        c.refused(c.abort(), "EXPAND_IN_PROGRESS").await;
        c.after(&after.replacen("n bigint", "n numeric", 1));
        c.refused(c.expand(), "EXPAND_SPEC_CHANGED").await;
        c.after(&after.replacen("  id int PRIMARY KEY,\n", "  id int PRIMARY KEY,\n  extra int,\n", 1));
        c.refused(c.expand(), "EXPAND_IN_PROGRESS").await;
        let pr = c.p.plan(PlanOptions { force: true, ..c.expand() }).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(pr.errors.iter().any(|e| e.code == "EXPAND_IN_PROGRESS"), "force: {}", errors_string(&pr.errors));
        c.after(&after.replacen("CREATE TABLE other (id int PRIMARY KEY);", "CREATE TABLE other (id int PRIMARY KEY, note text);", 1));
        c.applied(c.expand()).await;
        exec(&c.t.db, "ALTER TABLE account DISABLE TRIGGER \"~rizome_retire\"").await;
        c.refused(c.contract(), "EXPAND_STATE_CHANGED").await;
        exec(&c.t.db, "ALTER TABLE account ENABLE ALWAYS TRIGGER \"~rizome_retire\"").await;
        assert_eq!(c.int("SELECT count(*) FROM pg_attribute WHERE attrelid = 'account'::regclass AND attname LIKE '\\_\\_rz\\_old%'").await, 1, "old column is gone");
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_needs_the_owner() {
    for major in majors() {
        let mut c = Case::new("owner", major, RESUME_BEFORE).await;
        let admin = std::mem::replace(&mut c.t, temp(major).await);
        let database = c.text("SELECT current_database()::text").await;
        let role = c.role("rz_own_").await;
        exec(&c.t.db, &format!("CREATE ROLE {role} LOGIN PASSWORD 'x'; GRANT CREATE, CONNECT, TEMPORARY ON DATABASE {database} TO {role}; ALTER SCHEMA public OWNER TO {role}")).await;
        let owner = as_role(&c.t.url, &role);
        let as_owner = |c: &Case| PlanOptions { db: owner.clone(), allow_hazards: vec!["all".into()], ..c.expand() };
        c.applied(as_owner(&c)).await;
        sql(&owner, RESUME_SEED).unwrap();
        c.after(&resume_after());
        exec(&c.t.db, &format!("ALTER TABLE account OWNER TO postgres; GRANT SELECT ON account TO {role}")).await;
        c.refused(as_owner(&c), "EXPAND_REFUSED").await;
        exec(&c.t.db, &format!("ALTER TABLE account OWNER TO {role}")).await;
        c.stop(&owner, "ready");
        c.after_crash(abort(&owner)).await;
        c.applied(as_owner(&c)).await;
        c.applied(contract(&owner)).await;
        c.clean_as(&owner).await;
        c.drop_role(&role).await;
        admin.drop_db().await;
        c.end().await;
    }
}

async fn writing(c: &Case, write: impl Fn(&str) + Send + Sync + 'static) -> Arc<dyn Fn(&str) + Send + Sync> {
    let write: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(write);
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let (each, at) = (write.clone(), seen.clone());
    c.applied(PlanOptions { hook: hook(move |point| {
        if POINTS.contains(&point) {
            at.lock().unwrap().push(point.to_string());
            each(point);
        }
    }), ..c.expand() }).await;
    assert_eq!(*seen.lock().unwrap(), POINTS);
    write
}

#[tokio::test]
#[ignore]
async fn expand_keeps_user_triggers() {
    const TRIGGERS: &str = "CREATE FUNCTION positive() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.n := abs(NEW.n); RETURN NEW; END';\n\
        CREATE TRIGGER a_positive BEFORE INSERT OR UPDATE ON account FOR EACH ROW EXECUTE FUNCTION positive();\n\
        CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.touched := OLD.touched + 1; RETURN NEW; END';\n\
        CREATE TRIGGER b_touch BEFORE UPDATE OF n ON account FOR EACH ROW EXECUTE FUNCTION touch();\n";
    let table = |n: &str| format!("CREATE TABLE account (\n  id int PRIMARY KEY,\n{n},\n  touched int NOT NULL DEFAULT 0\n);\n{TRIGGERS}");
    for major in majors() {
        let c = Case::seeded("triggers", major, &table("  n integer"),
            "ALTER TABLE account DISABLE TRIGGER a_positive; INSERT INTO account (id, n) SELECT g, -g FROM generate_series(1, 300) g; \
             ALTER TABLE account ENABLE TRIGGER a_positive").await;
        c.after(&table("  -- @rizome:expand from integer\n  n bigint"));
        let writes = Arc::new(AtomicUsize::new(0));
        let (url, n) = (c.t.url.clone(), writes.clone());
        let write = writing(&c, move |_| {
            let u = n.fetch_add(1, SeqCst) + 1;
            sql(&url, &format!("INSERT INTO account (id, n) VALUES ({0}, -{0})", 1000 + u)).unwrap();
            sql(&url, "UPDATE account SET n = -(abs(n) + 1000) WHERE id = 1").unwrap();
            let (url, want) = (url.clone(), format!("{} {u}", 1 + 1000 * u));
            let got = blocking(move || async move {
                let db = db::open_pool(&url).await.unwrap();
                text(&db, "SELECT n::text || ' ' || touched::text FROM account WHERE id = 1").await
            });
            assert_eq!(got, want);
        }).await;
        write("after apply");
        c.applied(c.contract()).await;
        write("contracted");
        let w = writes.load(SeqCst) as i64;
        assert_eq!(c.text(N_TYPE).await, "bigint");
        assert_eq!(c.text(LEFTOVER).await, "0");
        assert_eq!(c.int("SELECT count(*) FROM account WHERE id <> 1 AND (n <> id OR touched <> 0 OR n IS NULL)").await, 0);
        assert_eq!(c.int("SELECT count(*) FROM account").await, 300 + w);
        c.clean().await;
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_under_forced_row_security_keeps_column_grants() {
    const RLS: &str = "ALTER TABLE account ENABLE ROW LEVEL SECURITY;\nALTER TABLE account FORCE ROW LEVEL SECURITY;\n\
        CREATE POLICY everyone ON account USING (true) WITH CHECK (true);\n";
    for major in majors() {
        let c = Case::seeded("forced", major, &format!("{BASE}{RLS}"), "INSERT INTO account SELECT g, g FROM generate_series(1, 300) g").await;
        let role = c.role("rz_rls_").await;
        exec(&c.t.db, &format!("CREATE ROLE {role} LOGIN PASSWORD 'x'; GRANT USAGE ON SCHEMA public TO {role}; GRANT SELECT (id, n), INSERT (id, n), UPDATE (n) ON account TO {role}; DO $$ BEGIN EXECUTE format('GRANT CONNECT ON DATABASE %I TO {role}', current_database()); END $$")).await;
        let writer = as_role(&c.t.url, &role);
        c.after(&wide(RLS));
        let writes = Arc::new(AtomicUsize::new(0));
        let (url, n) = (writer.clone(), writes.clone());
        let write = writing(&c, move |point| {
            let next = 1001 + n.fetch_add(1, SeqCst);
            for q in [format!("INSERT INTO account (id, n) VALUES ({next}, {next})"), "UPDATE account SET n = n + 1 WHERE id = 1".into()] {
                sql(&url, &q).unwrap_or_else(|e| panic!("writer at {point}: {q}: {e}"));
            }
        }).await;
        write("after apply");
        c.applied(c.contract()).await;
        write("contracted");
        let w = writes.load(SeqCst) as i64;
        assert_eq!(c.text(N_TYPE).await, "bigint");
        assert_eq!(c.int("SELECT count(*) FROM account WHERE id <> 1 AND n IS DISTINCT FROM id").await, 0);
        assert_eq!(c.int("SELECT n FROM account WHERE id = 1").await, 1 + w);
        assert_eq!(c.int("SELECT count(*) FROM account").await, 300 + w);
        assert_eq!(c.text("SELECT relforcerowsecurity::text FROM pg_class WHERE oid = 'account'::regclass").await, "true");
        sql(&writer, "DO $$ BEGIN ASSERT has_column_privilege('account', 'n', 'UPDATE'); END $$").unwrap();
        c.drop_role(&role).await;
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_keeps_replica_role_writes() {
    for major in majors() {
        let c = Case::seeded("replica", major, BASE, "INSERT INTO account SELECT g, g FROM generate_series(1, 300) g").await;
        c.after(&wide(""));
        let writes = Arc::new(AtomicUsize::new(0));
        let (url, n) = (c.t.url.clone(), writes.clone());
        let write = writing(&c, move |point| {
            let next = 1001 + n.fetch_add(1, SeqCst);
            sql(&url, &format!("SET session_replication_role = replica; INSERT INTO account (id, n) VALUES ({next}, {next}); \
                UPDATE account SET n = -id WHERE id = {}", next - 999)).unwrap_or_else(|e| panic!("replica at {point}: {e}"));
            if point == "swapped" {
                let e = sql(&url, "SET session_replication_role = replica; INSERT INTO account VALUES (5000, 1, 1)");
                assert!(e.as_ref().is_err_and(|e| e.contains("name the columns")), "positional insert as replica: {e:?}");
            }
        }).await;
        write("after apply");
        c.applied(c.contract()).await;
        let w = writes.load(SeqCst) as i64;
        assert_eq!(c.text(N_TYPE).await, "bigint");
        assert_eq!(c.int(&format!("SELECT count(*) FROM account WHERE n IS DISTINCT FROM CASE WHEN id BETWEEN 2 AND {} THEN -id ELSE id END", 1 + w)).await, 0);
        assert_eq!(c.int("SELECT count(*) FROM account").await, 300 + w);
        c.clean().await;
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_waits_for_the_trigger_hazard() {
    const TRIGGERS: &str = "CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';\n\
        CREATE TRIGGER a_before BEFORE UPDATE ON account FOR EACH ROW EXECUTE FUNCTION keep();\n\
        CREATE TRIGGER b_after AFTER UPDATE ON account FOR EACH ROW EXECUTE FUNCTION keep();\n";
    for major in majors() {
        let c = Case::seeded("fires", major, &format!("{BASE}{TRIGGERS}"), "INSERT INTO account VALUES (1, 1)").await;
        c.after(&wide(TRIGGERS));
        let o = PlanOptions { allow_hazards: vec!["EXPAND_APP_COMPAT".into(), "EXPAND_SPACE".into()], ..c.expand() };
        c.refused(o, app::CODE_HAZARD).await;
        assert_eq!(c.text(LEFTOVER).await, "0");
        c.applied(c.expand()).await;
        assert_eq!(c.text(N_TYPE).await, "bigint");
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_two_tables_at_once() {
    let schema = |account: &str, ledger: &str, note: &str| format!("CREATE TABLE account (\n  id int PRIMARY KEY,\n{account}\n);\n\
        CREATE TABLE ledger (\n  id int PRIMARY KEY,\n{ledger}\n);\nCREATE TABLE note (\n  id int{note}\n);\n");
    for major in majors() {
        let c = Case::seeded("two", major, &schema("  n integer", "  total integer", ""),
            "INSERT INTO account SELECT g, g FROM generate_series(1, 300) g; INSERT INTO ledger SELECT g, g * 2 FROM generate_series(1, 300) g").await;
        c.after(&schema("  -- @rizome:expand from integer\n  n bigint", "  -- @rizome:expand from integer\n  total numeric", ",\n  body text"));
        let r = c.applied(c.expand()).await;
        assert_eq!(r.plan.expand.len(), 2);
        assert_eq!(c.int("SELECT count(*) FROM rizome_migration.expand").await, 2);
        c.clean().await;
        c.applied(c.contract()).await;
        assert_eq!(c.int("SELECT count(*) FROM rizome_migration.expand").await, 0);
        assert_eq!(c.int("SELECT count(*) FROM information_schema.columns WHERE column_name LIKE '\\_\\_rz\\_%'").await, 0);
        assert_eq!(c.text(N_TYPE).await, "bigint");
        assert_eq!(c.text("SELECT data_type::text FROM information_schema.columns WHERE table_name = 'ledger' AND column_name = 'total'").await, "numeric");
        assert_eq!(c.int("SELECT count(*) FROM information_schema.columns WHERE table_name = 'note' AND column_name = 'body'").await, 1);
        assert_eq!(c.int("SELECT count(*) FROM account a JOIN ledger l USING (id) WHERE a.n = a.id AND l.total = a.id * 2").await, 300);
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_refuses_to_swap_rows_that_stay_different() {
    const SKIP: &str = "CREATE FUNCTION frozen() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END';\n\
        CREATE TRIGGER a_frozen BEFORE UPDATE ON account FOR EACH ROW WHEN (OLD.id = 7) EXECUTE FUNCTION frozen();\n";
    for major in majors() {
        let c = Case::seeded("frozen", major, &format!("{BASE}{SKIP}"), "INSERT INTO account SELECT g, g FROM generate_series(1, 300) g").await;
        let before = c.text(CATALOG).await;
        c.after(&wide(SKIP));
        let r = c.p.apply(c.expand(), "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!r.applied && r.plan.errors.iter().any(|e| e.code == "EXPAND_VERIFY_FAILED"), "{}", errors_string(&r.plan.errors));
        assert_eq!(c.text(N_TYPE).await, "integer");
        assert_eq!(c.int("SELECT count(*) FROM account WHERE n = id").await, 300);
        c.applied(c.abort()).await;
        assert_eq!(c.text(CATALOG).await, before);
        assert_eq!(c.int("SELECT count(*) FROM account WHERE n = id").await, 300);
        c.end().await;
    }
}

const WRITERS: usize = 8;

struct Writers {
    name: &'static str,
    before: &'static str,
    after: &'static str,
    seed: &'static str,
    value: &'static str,
}

const WRITER_CASES: [Writers; 3] = [
    Writers {
        name: "serial",
        before: "CREATE TABLE account (id serial PRIMARY KEY, v text);\nCREATE INDEX account_v_id_idx ON account (v, id);\n",
        after: "CREATE TABLE account (\n  -- @rizome:expand from integer\n  id bigserial PRIMARY KEY,\n  v text\n);\n\
            CREATE INDEX account_v_id_idx ON account (v, id);\n",
        seed: "INSERT INTO account (v) SELECT (g % 100000)::text FROM generate_series(1, 4000) g",
        value: "v",
    },
    Writers {
        name: "textint",
        before: "CREATE TABLE account (id int PRIMARY KEY, age text);\nCREATE INDEX account_age_idx ON account (age);\n",
        after: "CREATE TABLE account (\n  id int PRIMARY KEY,\n  -- @rizome:expand from text using NULLIF(age, '')::integer\n  age integer\n);\n\
            CREATE INDEX account_age_idx ON account (age);\n",
        seed: "INSERT INTO account SELECT g, CASE WHEN g % 11 = 0 THEN '' ELSE (g % 100000)::text END FROM generate_series(1, 4000) g",
        value: "age",
    },
    Writers {
        name: "composite",
        before: "CREATE TABLE account (a int, b text, qty int NOT NULL, CONSTRAINT account_pkey PRIMARY KEY (a, b));\n",
        after: "CREATE TABLE account (\n  a int,\n  b text,\n  -- @rizome:expand from integer\n  qty bigint NOT NULL,\n  \
            CONSTRAINT account_pkey PRIMARY KEY (a, b)\n);\n",
        seed: "INSERT INTO account SELECT g / 10, 'k' || (g % 10), g % 100000 FROM generate_series(1, 4000) g",
        value: "qty",
    },
];

impl Writers {
    fn composite(&self) -> bool {
        self.value == "qty"
    }

    fn matching(&self, key: &str) -> String {
        match key.split_once('|') {
            Some((a, b)) => format!("a = {a} AND b = '{b}'"),
            None => format!("id = {key}"),
        }
    }

    async fn rows(&self, c: &Case) -> BTreeMap<String, String> {
        let key = if self.composite() { "a::text || '|' || b" } else { "id::text" };
        let all = c.text(&format!("SELECT string_agg({key} || '=' || coalesce({}::text, 'NULL'), E'\\n') FROM account", self.value)).await;
        all.lines().map(|l| l.split_once('=').unwrap()).map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    async fn write(&self, url: &str, w: usize, mut truth: BTreeMap<String, String>, stop: &AtomicBool, done: &AtomicUsize)
        -> (BTreeMap<String, String>, Duration) {
        let mut conn = db::connect(url).await.unwrap();
        let mut keys: Vec<String> = truth.keys().cloned().collect();
        let (mut n, mut seed, mut worst) = (0, 0x9e37_79b9_7f4a_7c15u64 + w as u64, Duration::ZERO);
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        while !stop.load(SeqCst) {
            n += 1;
            let number = random(1_000_000);
            let v = match number % 7 {
                0 if self.composite() => "'0'".to_string(),
                0 => "NULL".to_string(),
                _ => format!("'{}'", number % 100_000),
            };
            let stored = v.trim_matches('\'').to_string();
            let next = (w + 1) * 1_000_000 + n;
            let i = if keys.is_empty() { 0 } else { random(keys.len()) };
            let op = if keys.is_empty() { 0 } else { random(10) };
            let k = keys.get(i).cloned().unwrap_or_default();
            let (q, set, gone) = match op {
                0..=2 if self.composite() => (format!("INSERT INTO account (a, b, qty) VALUES ({next}, 'w{w}', {v})"),
                    Some((format!("{next}|w{w}"), stored)), None),
                0..=2 => (format!("INSERT INTO account (id, {}) VALUES ({next}, {v})", self.value), Some((next.to_string(), stored)), None),
                3..=5 => (format!("UPDATE account SET {} = {v} WHERE {}", self.value, self.matching(&k)), Some((k, stored)), None),
                6 => {
                    let q = match k.split_once('|') {
                        Some((a, b)) => format!("INSERT INTO account (a, b, qty) VALUES ({a}, '{b}', {v}) ON CONFLICT (a, b) DO UPDATE SET qty = EXCLUDED.qty"),
                        None => format!("INSERT INTO account (id, {0}) VALUES ({k}, {v}) ON CONFLICT (id) DO UPDATE SET {0} = EXCLUDED.{0}", self.value),
                    };
                    (q, Some((k, stored)), None)
                }
                7 => (format!("DELETE FROM account WHERE {}", self.matching(&k)), None, Some(k)),
                _ => {
                    let (column, moved) = match k.split_once('|') {
                        Some((_, b)) => ("a", format!("{next}|{b}")),
                        None => ("id", next.to_string()),
                    };
                    let q = format!("UPDATE account SET {column} = {next} WHERE {}", self.matching(&k));
                    (q, Some((moved, truth[&k].clone())), Some(k))
                }
            };
            let start = std::time::Instant::now();
            let out = db::affected(&mut conn, &q, &[]).await;
            worst = worst.max(start.elapsed());
            match out {
                Err(e) if db::pg_error(&e).is_some_and(|(code, message)| code == "23505" && message.contains("\"__rz_")) => continue,
                Err(e) => panic!("{q}: {}", postgres::pg_text(&e)),
                Ok(rows) => assert_eq!(rows, 1, "{q}"),
            }
            if let Some(k) = gone {
                truth.remove(&k);
                keys.swap_remove(i);
            }
            if let Some((k, v)) = set {
                if truth.insert(k.clone(), v).is_none() {
                    keys.push(k);
                }
            }
            done.fetch_add(1, SeqCst);
        }
        db::close(conn).await;
        (truth, worst)
    }
}

#[tokio::test]
#[ignore]
async fn expand_with_continuous_writers() {
    for major in majors() {
        for case in &WRITER_CASES {
            let c = Case::seeded(case.name, major, case.before, case.seed).await;
            let mut owned: Vec<BTreeMap<String, String>> = vec![Default::default(); WRITERS];
            let seeded = case.rows(&c).await;
            for (i, (k, v)) in seeded.into_iter().filter(|(k, _)| case.value != "age" || k != "11").enumerate() {
                owned[i % WRITERS].insert(k, if v.is_empty() { "NULL".into() } else { v });
            }
            let stop = Arc::new(AtomicBool::new(false));
            let done: Arc<Vec<AtomicUsize>> = Arc::new((0..WRITERS).map(|_| Default::default()).collect());
            let threads: Vec<_> = owned.into_iter().enumerate().map(|(w, truth)| {
                let (url, stop, done) = (c.t.url.clone(), stop.clone(), done.clone());
                std::thread::spawn(move || blocking(move || async move {
                    case.write(&url, w, truth, &stop, &done[w]).await
                }))
            }).collect();
            let progress = |done: &[AtomicUsize]| {
                for (w, d) in done.iter().enumerate() {
                    let (from, start) = (d.load(SeqCst), std::time::Instant::now());
                    while d.load(SeqCst) < from + 3 {
                        assert!(start.elapsed() < Duration::from_secs(10), "writer {w} is stuck");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            };
            progress(&done);
            let points: Arc<Mutex<Vec<(String, usize)>>> = Default::default();
            let (seen, counts) = (points.clone(), done.clone());
            c.after(case.after);
            let r = c.applied(PlanOptions { batch_delay: Duration::from_millis(20), hook: hook(move |point| {
                if !point.ends_with("-uncommitted") {
                    progress(&counts);
                }
                seen.lock().unwrap().push((point.to_string(), counts.iter().map(|d| d.load(SeqCst)).sum()));
            }), ..c.expand() }).await;
            progress(&done);
            let seen = points.clone();
            let counts = done.clone();
            let mut close = PlanOptions { hook: hook(move |point| {
                if !point.ends_with("-uncommitted") {
                    progress(&counts);
                }
                seen.lock().unwrap().push((point.to_string(), 0));
            }), ..c.contract() };
            if case.value == "age" {
                c.refused(close.clone(), "EXPAND_UNFILLED").await;
                (close.force_contract, close.allow_hazards) = (true, vec!["DELETES_DATA".into()]);
            }
            c.applied(close).await;
            progress(&done);
            stop.store(true, SeqCst);
            let mut truth: BTreeMap<String, String> = Default::default();
            if case.value == "age" {
                truth.insert("11".into(), "NULL".into());
            }
            for (w, t) in threads.into_iter().enumerate() {
                let (rows, worst) = t.join().unwrap_or_else(|_| panic!("writer {w} failed"));
                assert!(worst <= Duration::from_secs(3), "writer {w} waited {worst:?}");
                truth.extend(rows);
            }
            let got = case.rows(&c).await;
            let bad: Vec<_> = truth.iter().filter(|(k, v)| got.get(*k) != Some(v)).take(10).collect();
            assert!(bad.is_empty() && got.len() == truth.len(), "{}: wrong or lost {bad:?}, {} rows, want {}", case.name, got.len(), truth.len());
            let points = points.lock().unwrap().clone();
            let at = |name: &str| points.iter().filter(|p| p.0 == name).map(|p| p.1).collect::<Vec<_>>();
            assert!(r.plan.expand.len() == 1 && at("backfilled").len() == 1 && at("swapped").len() == 1 && at("contracted").len() == 1, "not an expand: {points:?}");
            let during = at("backfilled")[0] - at("prepared")[0];
            assert!(during >= WRITERS * 20, "only {during} writes during the backfill");
            println!("{} pg{major}: {during} writes during the backfill, {} batches", case.name, at("batch-uncommitted").len());
            c.clean().await;
            c.end().await;
        }
    }
}

#[tokio::test]
#[ignore]
async fn expand_contract_refuses_unfilled_rows() {
    for major in majors() {
        let c = Case::seeded("unfilled", major, BASE, "INSERT INTO account SELECT g, g FROM generate_series(1, 30) g").await;
        c.after(&wide(""));
        c.applied(PlanOptions { skip_backfill: true, ..c.expand() }).await;
        for q in ["UPDATE account SET n = 1 WHERE id = 1", "UPDATE account SET n = 2 WHERE id = 2", "UPDATE account SET n = NULL WHERE id = 2"] {
            exec(&c.t.db, q).await;
        }
        let got = c.refused(c.contract(), "EXPAND_UNFILLED").await;
        assert!(got.contains("28 row(s)"), "{got}");
        let mut forced = PlanOptions { force_contract: true, ..c.contract() };
        let errs = c.p.apply(forced.clone(), "test").await.err().expect("force without the hazard");
        assert!(errs.iter().any(|e| e.code == app::CODE_HAZARD), "{}", errors_string(&errs));
        forced.allow_hazards = vec!["DELETES_DATA".into()];
        c.applied(forced).await;
        c.clean().await;
        assert_eq!(c.int("SELECT count(*) FROM rizome_migration.expand").await, 0);
        assert_eq!(c.int("SELECT count(*) FROM rizome_migration.audit WHERE result = 'contracted'").await, 1);
        c.end().await;
    }
}

#[tokio::test]
#[ignore]
async fn expand_is_suggested_for_a_large_table_and_check_validates() {
    let major = *majors().last().unwrap();
    let c = Case::new("suggest", major, BASE).await;
    c.after("CREATE TABLE account (id int PRIMARY KEY, n bigint);\n");
    let suggested = |r: &app::PlanResult| r.warnings.iter().any(|e| e.code == "EXPAND_SUGGESTED");
    let plan = || async { c.p.plan(c.options()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e))) };
    let r = plan().await;
    assert!(!suggested(&r), "suggested for a small table: {}", errors_string(&r.warnings));
    app::EXPAND_SUGGEST_SIZE.store(0, SeqCst);
    let r = plan().await;
    app::EXPAND_SUGGEST_SIZE.store(1 << 30, SeqCst);
    assert!(suggested(&r) && r.errors.is_empty(), "not suggested: {} {}", errors_string(&r.warnings), errors_string(&r.errors));
    c.applied(c.options()).await;
    for (using, ok) in [("", true), (" using n::bigint", true), (" using missing", false)] {
        c.after(&annotated(&format!("from integer{using}"), "n bigint", ""));
        let got = check(&c.p).await;
        assert_eq!(got.is_empty(), ok, "{using:?}: {}", errors_string(&got));
    }
    c.end().await;
}

fn cli(dir: &Path, code: i32, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_rizome")).arg("-C").arg(dir).args(args).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(code), "{args:?}\n{text}");
    text
}

#[tokio::test]
#[ignore]
async fn expand_cli_flags() {
    let major = *majors().last().unwrap();
    let c = Case::seeded("cli", major, BASE, "INSERT INTO account SELECT g, g FROM generate_series(1, 20) g").await;
    c.after(&wide(""));
    let db = c.t.url.as_str();
    let run = |code, args: &[&str]| cli(&c.dir, code, &[&[args[0], "--db", db], &args[1..]].concat());
    let out = run(1, &["plan", "--skip-backfill"]);
    assert!(out.contains("EXPAND_DATA_HIDDEN") && !out.contains("backfill, in batches"), "{out}");
    run(1, &["apply"]);
    run(1, &["apply", "--phase", "expand", "--skip-backfill", "--allow-hazards", "EXPAND_APP_COMPAT"]);
    run(0, &["apply", "--skip-backfill", "--batch-size", "7", "--batch-delay", "1ms", "--allow-hazards", "all"]);
    let out = run(0, &["status", "--json"]);
    assert!(out.replace(": ", ":").contains("\"phase\":\"swapped\""), "{out}");
    for bad in [&["apply", "--phase", "later"][..], &["apply", "--abort", "--phase", "contract"], &["apply", "--force"]] {
        run(2, bad);
    }
    run(1, &["apply", "--abort"]);
    assert!(run(1, &["apply", "--phase", "contract"]).contains("EXPAND_UNFILLED"));
    run(2, &["apply", "--phase", "contract", "--force"]);
    let out = run(0, &["apply", "--phase", "contract", "--force", "--allow-hazards", "DELETES_DATA"]);
    assert!(out.contains("contracted column:public.account.n"), "{out}");
    let out = run(0, &["apply", "--abort"]);
    assert!(out.contains("nothing to do"), "{out}");
    c.end().await;
}

#[tokio::test]
#[ignore]
async fn expand_by_product_install_and_offline_bundle() {
    let c = Case::new("release", *majors().last().unwrap(), BASE).await;
    put(&c.dir, "profiles/main.profile", "profile \"main\" {\n  revision = 1\n  nodes = [\"*\"]\n}\n");
    let out = c.dir.with_extension("release");
    std::fs::create_dir_all(&out).unwrap();
    let (key, public) = app::keygen(&out.join("k").to_string_lossy()).unwrap();
    let mut bundles = Vec::new();
    for (version, schema) in [("1.0.0", BASE.to_string()), ("2.0.0", wide(""))] {
        c.after(&schema);
        git(&c.dir, &["add", "-A"]);
        git(&c.dir, &["commit", "-q", "--allow-empty", "-m", version]);
        let p = app::open(&c.dir, false).unwrap();
        p.create_version("main", version).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let to = out.join("bundles").join(version);
        let bundle = p.bundle(&app::BundleOptions { version: format!("main/{version}"), out: to.to_string_lossy().into_owned(), key: key.clone(),
            ..Default::default() }).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        put(&out, &format!("products/clinic/{version}.hcl"), &format!(
            "product \"clinic\" {{\n  release = \"{version}\"\n\n  database \"main\" {{\n    bundle  = \"../../bundles/{version}/main-{version}.bundle\"\n    version = \"main/{version}\"\n  }}\n}}\n"));
        bundles.push(bundle);
    }
    for major in majors() {
        for offline in [false, true] {
            let t = temp(major).await;
            let ship = |version: usize, hazards: &'static str| {
                let (out, public, url, bundles) = (out.clone(), public.clone(), t.url.clone(), bundles.clone());
                async move {
                    if offline {
                        let dir = bundles[version - 1].clone();
                        let o = PlanOptions { db: url, allow_hazards: hazards.split(',').filter(|h| !h.is_empty()).map(Into::into).collect(),
                            batch_size: 100, desired: app::DesiredOptions { bundle: dir.to_string_lossy().into_owned(), pub_key: public, ..Default::default() },
                            ..Default::default() };
                        let r = app::open(&dir, false).unwrap().apply(o, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
                        r.applied
                    } else {
                        let (release, db) = (format!("clinic/{version}.0.0"), format!("main={url}"));
                        let mut args = vec!["--json", "product", "install", &release, "--pubkey", &public, "--db", &db];
                        if !hazards.is_empty() {
                            args.extend(["--allow-hazards", hazards]);
                        }
                        let o = Command::new(env!("CARGO_BIN_EXE_rizome")).arg("-C").arg(&out).args(args).output().unwrap();
                        let v = String::from_utf8_lossy(&o.stdout).replace(": ", ":");
                        v.contains("\"installed\":true")
                    }
                }
            };
            assert!(ship(1, "all").await, "pg{major} offline={offline}: first install");
            exec(&t.db, "INSERT INTO account SELECT g, g FROM generate_series(1, 300) g").await;
            assert!(!ship(2, "").await, "pg{major} offline={offline}: installed without approval");
            assert_eq!(text(&t.db, N_TYPE).await, "integer");
            assert!(ship(2, "all").await, "pg{major} offline={offline}: expand install");
            assert!(ship(2, "all").await, "pg{major} offline={offline}: again");
            assert_eq!(text(&t.db, N_TYPE).await, "bigint");
            assert_eq!(int(&t.db, "SELECT count(*) FROM rizome_migration.expand").await, 1);
            c.applied(contract(&t.url)).await;
            assert_eq!(int(&t.db, "SELECT count(*) FROM account WHERE n = id").await, 300);
            assert_eq!(text(&t.db, LEFTOVER).await, "0");
            c.clean_as(&t.url).await;
            t.drop_db().await;
        }
    }
    std::fs::remove_dir_all(&out).unwrap();
    c.end().await;
}
