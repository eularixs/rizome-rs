//! Enums, domains, sequences, materialized views and procedures on real
//! Postgres, ports of internal/app/objects_test.go. Run with:
//!   cargo test -- --ignored --test-threads=1

use rizome::app::{self, ApplyResult, PlanOptions, Project};
use rizome::db::{self, PgPool};
use rizome::fsys::{DirFs, MapFs};
use rizome::model::errors_string;
use rizome::postgres::{self, TempDB};
use std::path::{Path, PathBuf};

fn majors() -> Vec<i32> {
    match std::env::var("RIZOME_TEST_PG") {
        Ok(v) => v.split(',').map(|s| s.trim().parse().unwrap()).collect(),
        Err(_) => vec![14, 18],
    }
}

fn objects_sql(replace: &[(&str, &str)]) -> String {
    let mut s = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/objects/schema/objects.sql")).unwrap();
    for (from, to) in replace {
        assert!(s.contains(from), "fixture has no {from:?}");
        s = s.replacen(from, to, 1);
    }
    s
}

async fn temp(major: i32) -> TempDB {
    postgres::start_scratch("", major).await.unwrap().create().await.unwrap()
}

fn project(name: &str, major: i32) -> (PathBuf, Project) {
    let dir = std::env::temp_dir().join(format!("rizome-objects-{name}-{major}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(dir.join("rizome.hcl"), format!("project \"t\" {{\n  postgres = \"{major}\"\n}}\n")).unwrap();
    let p = app::open(&dir, false).unwrap();
    (dir, p)
}

fn write(dir: &Path, sql: &str) {
    std::fs::write(dir.join("schema/objects.sql"), sql).unwrap();
}

fn options(url: &str) -> PlanOptions {
    PlanOptions { db: url.into(), allow_hazards: vec!["all".into()], ..Default::default() }
}

async fn apply_all(p: &Project, url: &str) -> ApplyResult {
    let r = p.apply(options(url), "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    assert!(r.applied, "{}\n{}", errors_string(&r.plan.errors), r.plan.sql);
    let after = p.plan(options(url)).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    assert!(after.errors.is_empty() && after.drift.is_empty() && after.changes.is_empty() && after.plan.as_ref().is_none_or(|p| p.empty()),
        "after apply: {} drift {:?} changes {:?}\n{}", errors_string(&after.errors), after.drift, after.changes, after.sql);
    r
}

fn hazards(r: &ApplyResult) -> Vec<String> {
    r.plan.plan.as_ref().unwrap().hazards.iter().map(|h| h.typ.clone()).collect()
}

async fn exec(db: &PgPool, q: &str) {
    db::raw_sql(q).execute(db).await.unwrap_or_else(|e| panic!("{q}: {e}"));
}

async fn text(db: &PgPool, q: &str) -> String {
    db::query_scalar(q).fetch_one(db).await.unwrap_or_else(|e| panic!("{q}: {e}"))
}

async fn drifted(p: &Project, url: &str) -> Vec<String> {
    p.plan(options(url)).await.unwrap_or_else(|e| panic!("{}", errors_string(&e))).drift.into_iter().map(|d| d.node).collect()
}

const CHANGED: [(&str, &str); 8] = [
    ("('draft', 'paid', 'it''s late')", "('new', 'draft', 'paid', 'void', 'it''s late', 'last')"),
    ("status order_status NOT NULL DEFAULT 'draft',", "status order_status NOT NULL DEFAULT 'void',"),
    ("DEFAULT 'none@example.test'", "DEFAULT 'nobody@example.test'"),
    ("CONSTRAINT email_short CHECK (length(VALUE) < 200);", "CONSTRAINT email_short CHECK (length(VALUE) < 100)\n  CONSTRAINT email_dot CHECK (VALUE ~ '\\.');"),
    ("INCREMENT BY 5", "INCREMENT BY 10"),
    ("CREATE SEQUENCE ticket_no;", "CREATE SEQUENCE ticket_no AS integer;"),
    ("SELECT customer_id, status, sum(total) AS total", "SELECT customer_id, status, sum(total) * 2 AS total"),
    ("AND status = 'paid';", "AND status = 'void';"),
];

const PLAIN: &str = "CREATE TABLE customer (
  id bigserial PRIMARY KEY,
  address text,
  history text[] NOT NULL DEFAULT '{}'
);
CREATE TABLE invoice (
  id bigint PRIMARY KEY,
  customer_id bigint NOT NULL REFERENCES customer (id),
  status text NOT NULL DEFAULT 'draft',
  total numeric(12, 2) NOT NULL
);
";

#[tokio::test]
#[ignore]
async fn lifecycle() {
    for major in majors() {
        let (t, other) = (temp(major).await, temp(major).await);
        let (dir, p) = project("lifecycle", major);
        write(&dir, &objects_sql(&[]));
        apply_all(&p, &t.url).await;
        exec(&t.db, "INSERT INTO customer (address) VALUES ('a@b.test');
            INSERT INTO invoice (customer_id, total, status) VALUES (1, 2000, 'paid');
            REFRESH MATERIALIZED VIEW customer_total").await;

        write(&dir, &objects_sql(&CHANGED));
        let r = apply_all(&p, &t.url).await;
        let steps = &r.plan.plan.as_ref().unwrap().steps;
        assert!(steps.len() == 2 && steps[0].before && steps[0].node == "enum:public.order_status", "pg{major}:\n{}", r.plan.sql);
        assert!(hazards(&r).contains(&"IMPACTS_DATABASE_PERFORMANCE".into()) && !hazards(&r).contains(&"ENUM_REPLACED".into()), "{:?}", hazards(&r));
        assert_eq!(text(&t.db, "SELECT enum_range(NULL::order_status)::text").await, "{new,draft,paid,void,\"it's late\",last}");
        assert_eq!(text(&t.db, "SELECT total::text FROM customer_total").await, "4000.00");

        for (id, change, undo) in [
            ("domain:public.email", "ALTER DOMAIN email SET DEFAULT 'x@y.z'", "ALTER DOMAIN email SET DEFAULT 'nobody@example.test'"),
            ("sequence:public.ticket_no", "ALTER SEQUENCE ticket_no INCREMENT BY 3", "ALTER SEQUENCE ticket_no INCREMENT BY 1"),
            ("index:public.customer_total_key", "DROP INDEX customer_total_key", "CREATE UNIQUE INDEX customer_total_key ON customer_total (customer_id, status)"),
        ] {
            exec(&t.db, change).await;
            assert_eq!(drifted(&p, &t.url).await, [id], "pg{major}");
            exec(&t.db, undo).await;
        }

        apply_all(&p, &other.url).await;
        for (id, change) in [
            ("enum:public.order_status", "ALTER TYPE order_status ADD VALUE 'hand'"),
            ("procedure:public.archive_invoices(bigint)", "CREATE OR REPLACE PROCEDURE archive_invoices(before_id bigint) LANGUAGE plpgsql AS 'BEGIN NULL; END'"),
            ("matview:public.customer_total", "DROP MATERIALIZED VIEW customer_total CASCADE; CREATE MATERIALIZED VIEW customer_total AS SELECT 1::bigint AS customer_id"),
        ] {
            exec(&other.db, change).await;
            let d = drifted(&p, &other.url).await;
            assert!(d.contains(&id.to_string()), "pg{major}: {id} not in {d:?}");
        }
        let pulled = p.pull(&other.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!pulled.changed.is_empty(), "pg{major}");
        let again = p.pull(&other.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(again.changed.is_empty(), "pg{major}: second pull changed {:?}", again.changed);

        let mut replaced = CHANGED.to_vec();
        replaced[0] = ("('draft', 'paid', 'it''s late')", "('void', 'draft', 'paid')");
        write(&dir, &objects_sql(&replaced));
        exec(&t.db, "INSERT INTO invoice (id, customer_id, total, status) VALUES (7, 1, 1, 'it''s late')").await;
        let fail = p.apply(options(&t.url), "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!fail.applied && fail.plan.errors.len() == 1 && fail.plan.errors[0].msg.contains("it's late"), "pg{major}: {}", errors_string(&fail.plan.errors));
        assert_eq!(text(&t.db, "SELECT enum_range(NULL::order_status)::text").await, "{new,draft,paid,void,\"it's late\",last}");
        exec(&t.db, "DELETE FROM invoice WHERE id = 7").await;
        let r = apply_all(&p, &t.url).await;
        assert!(hazards(&r).contains(&"ENUM_REPLACED".into()), "{:?}\n{}", hazards(&r), r.plan.sql);
        assert_eq!(text(&t.db, "SELECT enum_range(NULL::order_status)::text || ' ' || (SELECT status FROM invoice)").await, "{void,draft,paid} paid");

        write(&dir, PLAIN);
        let r = apply_all(&p, &t.url).await;
        assert!(hazards(&r).contains(&"DELETES_DATA".into()), "{:?}", hazards(&r));
        assert_eq!(text(&t.db, "SELECT count(*)::text FROM (
            SELECT typname FROM pg_type WHERE typtype IN ('e', 'd') AND typnamespace = 'public'::regnamespace
            UNION ALL SELECT relname FROM pg_class WHERE relkind IN ('m', 'v') AND relnamespace = 'public'::regnamespace
            UNION ALL SELECT proname FROM pg_proc WHERE pronamespace = 'public'::regnamespace
            UNION ALL SELECT relname FROM pg_class WHERE relkind = 'S' AND relname IN ('invoice_no', 'ticket_no')) x").await, "0", "pg{major}");

        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
        other.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn pull_round_trip() {
    for major in majors() {
        let t = temp(major).await;
        exec(&t.db, &objects_sql(&[])).await;
        for q in ["CREATE TYPE pair AS (a int, b int)", "CREATE TYPE span AS RANGE (subtype = int4)",
            "CREATE TABLE parts (a int) PARTITION BY RANGE (a)", "CREATE TABLE parts_1 PARTITION OF parts FOR VALUES FROM (0) TO (1)",
            "CREATE POLICY mine ON customer USING (true)", "CREATE RULE keep AS ON DELETE TO customer DO INSTEAD NOTHING",
            "CREATE AGGREGATE total_of (int) (sfunc = int4pl, stype = int)"] {
            exec(&t.db, q).await;
        }
        let (dir, p) = project("pull", major);
        let r = p.pull(&t.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!r.baseline.is_empty());
        let warned: Vec<&str> = r.warnings.iter().filter(|w| w.code == "UNSUPPORTED_OBJECT").map(|w| w.msg.as_str()).collect();
        for want in ["composite type public.pair", "range type public.span",
            "partition public.parts_1", "rule keep", "aggregate total_of"] {
            assert!(warned.iter().any(|w| w.contains(want)), "pg{major}: no warning for {want} in {warned:#?}");
        }
        for f in ["types/order_status.sql", "domains/email.sql", "sequences/invoice_no.sql", "matviews/customer_total.sql",
            "procedures/archive_invoices.sql"] {
            assert!(dir.join("schema").join(f).exists(), "pg{major}: {f}");
        }
        let again = p.pull(&t.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(again.changed.is_empty(), "pg{major}: second pull changed {:?}", again.changed);

        let mut fs = MapFs::default();
        fs.0.insert("schema/objects.sql".into(),
            (objects_sql(&[]) + "CREATE POLICY mine ON customer USING (true);\nCREATE TABLE parts (a int) PARTITION BY RANGE (a);\n").into_bytes());
        let source = postgres::parse_dir(&fs, "schema").unwrap();
        let pulled = postgres::parse_dir(&DirFs::new(&dir), "schema").unwrap_or_else(|e| panic!("{e}"));
        let (a, b) = (temp(major).await, temp(major).await);
        let mut hashes = Vec::new();
        for (db, schema) in [(&a, &source), (&b, &pulled)] {
            let an = postgres::analyze(db, schema).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
            hashes.push(an.hashes.into_iter().map(|(id, h)| (id, h.full)).collect::<Vec<_>>());
        }
        assert_eq!(hashes[0], hashes[1], "pg{major}: pulled files differ from the source");
        let adopt = p.apply(PlanOptions { db: t.url.clone(), ..Default::default() }, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(adopt.plan.errors.is_empty() && adopt.plan.plan.as_ref().is_none_or(|p| p.empty()), "pg{major}: {}\n{}",
            errors_string(&adopt.plan.errors), adopt.plan.sql);

        std::fs::remove_dir_all(&dir).unwrap();
        for db in [t, a, b] {
            db.drop_db().await;
        }
    }
}

#[tokio::test]
#[ignore]
async fn render_show_and_refusals() {
    for major in majors() {
        let (dir, p) = project("render", major);
        write(&dir, &objects_sql(&[]));
        for (format, want) in [("sql", "CREATE MATERIALIZED VIEW customer_total"), ("hcl", "sequence \"public.invoice_no\""),
            ("mermaid-erd", "INVOICE {"), ("mermaid-graph", "enum order_status")] {
            let out = p.render(format, "").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
            assert!(out.contains(want), "pg{major}: render {format}:\n{out}");
        }
        let card = p.show("matview:public.customer_total").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(card.sql.contains("MATERIALIZED"), "{}", card.sql);

        let old = p.load(p.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let domain = ("CREATE DOMAIN positive_amount AS numeric(12, 2)", "CREATE DOMAIN positive_amount AS numeric(14, 2)");
        write(&dir, &objects_sql(&[domain]));
        let cur = p.load(p.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let errs = p.plan_trees(&old.schema, &cur.schema).await.expect_err("domain type change");
        assert!(errs.len() == 1 && errs[0].code == "DOMAIN_TYPE_CHANGED", "{}", errors_string(&errs));

        let over = ("CREATE DOMAIN email AS text", "CREATE DOMAIN paid_status AS order_status;\nCREATE DOMAIN email AS text");
        write(&dir, &objects_sql(&[over]));
        let from = p.load(p.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        write(&dir, &objects_sql(&[over, ("'draft', 'paid', 'it''s late'", "'paid', 'draft'")]));
        let cur = p.load(p.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let errs = p.plan_trees(&from.schema, &cur.schema).await.expect_err("enum in domain");
        assert!(errs.len() == 1 && errs[0].code == "ENUM_IN_DOMAIN", "{}", errors_string(&errs));

        let pruned = temp(major).await;
        exec(&pruned.db, &objects_sql(&[])).await;
        exec(&pruned.db, "CREATE TABLE ticket (id int);
            CREATE FUNCTION positive(v numeric) RETURNS boolean LANGUAGE sql BEGIN ATOMIC SELECT v > 0 FROM ticket; END;
            CREATE DOMAIN checked AS numeric CONSTRAINT checked_positive CHECK (positive(VALUE));
            CREATE TABLE uses_checked (v checked)").await;
        postgres::prune(&pruned.db, None, &|_| false).await.unwrap_or_else(|e| panic!("pg{major}: {e}"));
        let left = postgres::read_catalog(&pruned.db, None).await.unwrap();
        assert!(left.graph.nodes.is_empty(), "pg{major}: {:?}", left.graph.ids());
        pruned.drop_db().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

const BILLING: &str = "CREATE SCHEMA billing;
CREATE TYPE billing.state AS ENUM ('open', 'closed');
CREATE DOMAIN billing.code AS varchar(8) COLLATE \"C\";
CREATE SEQUENCE billing.no;
CREATE TABLE billing.doc (id int PRIMARY KEY DEFAULT nextval('billing.no'), state billing.state NOT NULL DEFAULT 'open', code billing.code,
  CONSTRAINT doc_open CHECK (state <> 'closed' OR code IS NOT NULL));
CREATE INDEX doc_open_code ON billing.doc (code) WHERE state = 'open';
CREATE MATERIALIZED VIEW billing.per_state AS SELECT state, count(*) AS n FROM billing.doc GROUP BY state;
-- @rizome:online
CREATE INDEX per_state_key ON billing.per_state (state);
CREATE PROCEDURE billing.close_all(s billing.state) LANGUAGE sql BEGIN ATOMIC UPDATE billing.doc SET state = s WHERE code IS NOT NULL; END;
";

#[tokio::test]
#[ignore]
async fn in_schema_on_existing_target() {
    for major in majors() {
        let t = temp(major).await;
        let (dir, p) = project("schema", major);
        exec(&t.db, "DO $r$ BEGIN CREATE ROLE app_reader NOLOGIN; EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $r$").await;
        write(&dir, "CREATE TABLE seed (a int);\n");
        apply_all(&p, &t.url).await;
        let mut schema = format!("{BILLING}REVOKE ALL ON PROCEDURE billing.close_all(billing.state) FROM PUBLIC;\nCREATE TABLE seed (a int);\n");
        write(&dir, &schema);
        apply_all(&p, &t.url).await;
        let can_run = "SELECT has_function_privilege('app_reader', 'billing.close_all(billing.state)', 'EXECUTE')::text";
        assert_eq!(text(&t.db, can_run).await, "false", "pg{major}");
        exec(&t.db, "INSERT INTO billing.doc (code) VALUES ('a'); INSERT INTO seed VALUES (1)").await;

        schema = schema.replace("FROM PUBLIC;\n", "FROM PUBLIC;\nGRANT EXECUTE ON ROUTINE billing.close_all(billing.state) TO app_reader;\n")
            .replace("('open', 'closed')", "('closed', 'open', 'void')");
        write(&dir, &schema);
        let r = apply_all(&p, &t.url).await;
        assert!(hazards(&r).contains(&"ENUM_REPLACED".into()) && hazards(&r).contains(&"INDEX_GAP".into()), "{:?}\n{}", hazards(&r), r.plan.sql);
        assert_eq!(text(&t.db, can_run).await + &text(&t.db, "SELECT state::text FROM billing.doc").await, "trueopen", "pg{major}");

        let held = schema.replace("'void')", "'void', 'held')");
        write(&dir, &held.replace("CREATE TABLE seed (a int);", "CREATE TABLE seed (a int, b int NOT NULL);"));
        let failed = p.apply(options(&t.url), "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!failed.applied && failed.plan.errors.len() == 1 && failed.plan.errors[0].msg.contains("enum labels added before it stay"),
            "pg{major}: {}", errors_string(&failed.plan.errors));
        let after = p.plan(options(&t.url)).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(after.errors.is_empty() && after.drift.is_empty(), "pg{major}: {} {:?}", errors_string(&after.errors), after.drift);
        assert!(!after.changes.iter().any(|c| c.id == "enum:billing.state"), "pg{major}: enum step was not recorded: {:?}", after.changes);
        write(&dir, &held);
        apply_all(&p, &t.url).await;

        let (pulled_dir, pulled) = project("schema-pull", major);
        let r = pulled.pull(&t.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!r.baseline.is_empty());
        let again = pulled.pull(&t.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(again.changed.is_empty(), "pg{major}: second pull changed {:?}", again.changed);

        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&pulled_dir).unwrap();
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn version_and_bundle() {
    for major in majors() {
        let dir = std::env::temp_dir().join(format!("rizome-objects-bundle-{major}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(args).current_dir(&dir).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "empty"]);
        let dir = dir.canonicalize().unwrap();
        let p = app::open(&dir, false).unwrap();
        write(&dir, &objects_sql(&[]));
        p.change(&app::ChangeOptions { intent: "objects".into(), reference: "HEAD".into(), ..Default::default() }).await
            .unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let checked = p.check(&app::CheckOptions { reference: "HEAD".into(), ..Default::default() }).await
            .unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(checked.errors.is_empty(), "pg{major}: {}", errors_string(&checked.errors));
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "objects"]);
        p.create_version("base", "1.0.0").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let (key, public) = app::keygen(&dir.join("k").to_string_lossy()).unwrap();
        let bundle = p.bundle(&app::BundleOptions { version: "base/1.0.0".into(), key, ..Default::default() }).await
            .unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        let b = app::open(&bundle, false).unwrap();
        let t = temp(major).await;
        let mut o = options(&t.url);
        o.desired = app::DesiredOptions { bundle: bundle.to_string_lossy().into_owned(), pub_key: public, ..Default::default() };
        let r = b.apply(o, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(r.applied, "pg{major}: {}", errors_string(&r.plan.errors));

        write(&dir, &objects_sql(&[("DELETE FROM invoice WHERE id < before_id", "DELETE FROM invoice WHERE nope < before_id")]));
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "broken"]);
        let errs = p.create_version("base", "1.0.1").await.expect_err("plpgsql_check on a procedure");
        assert!(errs[0].code == app::CODE_VERIFY_FAIL && errs[0].node == "procedure:public.archive_invoices(bigint)", "{}", errors_string(&errs));

        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn plan_edges() {
    let (dir, p) = project("edges", 18);
    for (name, before, after) in [
        ("foreign key between enum columns",
            "CREATE TYPE s AS ENUM ('a', 'b'); CREATE TABLE r (s s PRIMARY KEY); CREATE TABLE t (s s REFERENCES r (s));",
            "CREATE TYPE s AS ENUM ('b', 'a'); CREATE TABLE r (s s PRIMARY KEY); CREATE TABLE t (s s REFERENCES r (s));"),
        ("enum dropped, column becomes text", "CREATE TYPE s AS ENUM ('a'); CREATE TABLE t (s s DEFAULT 'a');", "CREATE TABLE t (s text DEFAULT 'a');"),
        ("labels removed, column becomes text", "CREATE TYPE s AS ENUM ('a', 'b'); CREATE TABLE t (s s);", "CREATE TYPE s AS ENUM ('a'); CREATE TABLE t (s text);"),
        ("enum and domain dropped with their table", "CREATE TYPE s AS ENUM ('a'); CREATE DOMAIN d AS s; CREATE TABLE t (s d);", "CREATE TABLE u (a int);"),
        ("label added to an empty enum", "CREATE TYPE s AS ENUM ();", "CREATE TYPE s AS ENUM ('a', 'b');"),
    ] {
        write(&dir, before);
        let from = p.load(p.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        write(&dir, after);
        let to = p.load(p.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        p.plan_trees(&from.schema, &to.schema).await.unwrap_or_else(|e| panic!("{name}: {}", errors_string(&e)));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
