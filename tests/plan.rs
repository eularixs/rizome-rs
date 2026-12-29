//! Planner integration tests on real Postgres (Docker), ports of
//! adapters/postgres/plan_test.go plus acme changeset reproductions. Run with:
//!   cargo test -- --ignored --test-threads=1

use rizome::fsys::DirFs;
use rizome::model::{errors_string, Schema};
use rizome::postgres::{self, Plan, Scratch, TempDB};
use std::collections::BTreeSet;
use std::path::Path;

fn majors() -> Vec<i32> {
    match std::env::var("RIZOME_TEST_PG") {
        Ok(v) => v.split(',').map(|s| s.trim().parse().unwrap()).collect(),
        Err(_) => vec![14, 18],
    }
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn acme() -> Schema {
    postgres::parse_dir(&DirFs::new(root().join("testdata/acme-db")), "schema").unwrap()
}

fn schema_of(src: &str) -> Schema {
    let (stmts, errs) = postgres::parse_file("a.sql", src);
    assert!(errs.is_empty(), "{}", errors_string(&errs));
    let mut s = Schema::default();
    for st in stmts {
        s.add(st).unwrap();
    }
    s
}

async fn built(s: &Scratch, sch: &Schema) -> TempDB {
    let db = s.create().await.unwrap();
    let errs = postgres::build(&db.db, sch).await;
    assert!(errs.is_empty(), "{}", errors_string(&errs));
    db
}

async fn plan(from: TempDB, to: TempDB, sch: &[&Schema], online: &BTreeSet<String>) -> Plan {
    let declared = |id: &str| sch.iter().any(|s| s.nodes.contains_key(id));
    let p = postgres::make_plan(&from, &to, Some(&declared), online, &Default::default(), &Default::default()).await;
    from.drop_db().await;
    to.drop_db().await;
    match p {
        Ok(p) => p,
        Err(errs) => panic!("{}", errors_string(&errs)),
    }
}

const ACCOUNT_TEXT: &str = "CREATE TABLE account (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  org text,
  email text
);
-- @rizome:online
CREATE INDEX account_org_email ON account (org, email);
CREATE VIEW account_view AS SELECT id, org, email FROM account;";

/// The PRD's running example: email text -> citext under a view and an
/// online index. The view is dropped and recreated in the transaction, the
/// index rebuilt CONCURRENTLY afterwards.
#[tokio::test]
#[ignore]
async fn plan_alter_with_dependents() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let before = schema_of(ACCOUNT_TEXT);
        let after = schema_of(&format!("CREATE EXTENSION citext;\n{}", ACCOUNT_TEXT.replacen("email text", "email citext", 1)));
        let online = BTreeSet::from(["index:public.account_org_email".to_string()]);
        let p = plan(built(&s, &before).await, built(&s, &after).await, &[&before, &after], &online).await;
        let hz: Vec<&str> = p.hazards.iter().map(|h| h.typ.as_str()).collect();
        let got = format!("{}-- cost: {}\n-- hazards: {}\n-- recreated: {}\n", p.sql(), p.cost, hz.join(", "), p.dropped.join(", "));
        let want = std::fs::read_to_string(root().join(format!("testdata/golden/plan-citext-pg{major}.txt"))).unwrap();
        assert_eq!(got, want, "pg{major}");
        assert!(p.steps.len() == 2 && p.steps[1].online && p.steps[1].statements[0].contains("CONCURRENTLY"), "want a transaction and an online step:\n{got}");
    }
}

#[tokio::test]
#[ignore]
async fn plan_no_change() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let sch = acme();
        let p = plan(built(&s, &sch).await, built(&s, &sch).await, &[&sch], &BTreeSet::new()).await;
        assert!(p.empty(), "pg{major}: plan for identical schemas:\n{}", p.sql());
    }
}

#[tokio::test]
#[ignore]
async fn drops_quote_names() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let sch = schema_of("CREATE TABLE \"Post\" (id int PRIMARY KEY, title text);
CREATE INDEX \"Post_title\" ON \"Post\" (title);
CREATE FUNCTION public.\"rz_access_Post\"(a int) RETURNS text LANGUAGE sql IMMUTABLE AS $$SELECT 'x'::text$$;");
        let t = built(&s, &sch).await;
        let cat = postgres::read_catalog(&t.db, None).await.unwrap();
        for id in ["index:public.Post_title", "function:public.rz_access_Post(integer)"] {
            let sql = cat.drop_sql(id);
            rizome::db::raw_sql(&sql).execute(&t.db).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        t.drop_db().await;
    }
}

/// The nodes, plan, cost and hazards of a changeset file.
fn changeset(slug: &str) -> (BTreeSet<String>, String, String, String) {
    let text = std::fs::read_to_string(root().join(format!("testdata/acme-db/changes/{slug}.change"))).unwrap();
    let nodes = text.lines().filter_map(|l| l.trim().strip_prefix("node \"")).map(|l| l.split('"').next().unwrap().to_string()).collect();
    let field = |k: &str| text.lines().find_map(|l| l.trim().strip_prefix(k)).map(|v| v.trim_start().trim_start_matches("= ").to_string()).unwrap_or_default();
    let sql = text.split_once("plan = <<SQL\n").unwrap().1.split_once("\nSQL\n").unwrap().0.to_string() + "\n";
    (nodes, sql, field("cost "), field("hazards "))
}

fn hcl_hazards(p: &Plan) -> String {
    let hz: Vec<String> = p.hazards.iter().map(|h| format!("\"{}: {}\"", h.typ, h.message)).collect();
    format!("[{}]", hz.join(", "))
}

/// Reproduces a changeset recorded by the Go implementation (reference major 18):
/// to = acme, or acme pruned to the changeset (baseline); from = acme without the changeset's nodes.
async fn reproduce(slug: &str, baseline: bool) {
    let s = postgres::start_scratch("", 18).await.unwrap();
    let sch = acme();
    let online: BTreeSet<String> = sch.nodes.values().filter(|n| n.online).map(|n| n.id.clone()).collect();
    let (nodes, want_sql, want_cost, want_hazards) = changeset(slug);
    let declared = |id: &str| sch.nodes.contains_key(id);
    let (from, to) = if baseline {
        let to = built(&s, &sch).await;
        postgres::prune(&to.db, Some(&declared), &|id| nodes.contains(id)).await.unwrap();
        (s.create().await.unwrap(), to)
    } else {
        let from = built(&s, &sch).await;
        postgres::prune(&from.db, Some(&declared), &|id| !nodes.contains(id)).await.unwrap();
        (from, built(&s, &sch).await)
    };
    let p = plan(from, to, &[&sch], &online).await;
    assert_eq!(p.sql(), want_sql, "{slug}: plan");
    assert_eq!(format!("{:?}", p.cost), want_cost, "{slug}: cost");
    assert_eq!(hcl_hazards(&p), want_hazards, "{slug}: hazards");
}

#[tokio::test]
#[ignore]
async fn plan_init_baseline() {
    reproduce("init-baseline", true).await;
}

#[tokio::test]
#[ignore]
async fn plan_add_document_embeddings() {
    reproduce("add-document-embeddings", false).await;
}

#[tokio::test]
#[ignore]
async fn plan_add_email_audit() {
    reproduce("add-email-audit", false).await;
}

async fn rename_plan(s: &Scratch, from: TempDB, to: &Schema) -> Plan {
    let declared = |id: &str| to.nodes.contains_key(id);
    let b = built(s, to).await;
    let p = postgres::make_plan(&from, &b, Some(&declared), &BTreeSet::new(), &to.renames(), &Default::default()).await;
    from.drop_db().await;
    b.drop_db().await;
    p.unwrap_or_else(|e| panic!("{}", errors_string(&e)))
}

async fn run(db: &TempDB, statements: &[impl AsRef<str>]) {
    for q in statements {
        rizome::db::raw_sql(q.as_ref()).execute(&db.db).await.unwrap_or_else(|e| panic!("{}: {e}", q.as_ref()));
    }
}

async fn number(db: &TempDB, q: &str) -> i64 {
    rizome::db::query_scalar(q).fetch_one(&db.db).await.unwrap()
}

const RENAME_BEFORE: &str = "CREATE TABLE author (id bigint PRIMARY KEY);
CREATE TABLE post (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  author_id bigint REFERENCES author (id),
  title text UNIQUE,
  CONSTRAINT title_len CHECK (length(title) < 100),
  UNIQUE (author_id, title)
);
CREATE INDEX post_by_author ON post (author_id, title);
CREATE VIEW post_view AS SELECT id, title FROM post;";

const RENAME_AFTER: &str = "CREATE TABLE author (id bigint PRIMARY KEY);
-- @rizome:renamed-from table:public.post
CREATE TABLE article (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  -- @rizome:renamed-from column:public.post.author_id
  writer_id bigint REFERENCES author (id),
  -- @rizome:renamed-from column:public.post.title
  headline text UNIQUE,
  CONSTRAINT title_len CHECK (length(headline) < 100),
  UNIQUE (writer_id, headline)
);
CREATE INDEX post_by_author ON article (writer_id, headline);
CREATE VIEW post_view AS SELECT id, headline FROM article;";

#[tokio::test]
#[ignore]
async fn plan_rename_keeps_rows() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let (before, after) = (schema_of(RENAME_BEFORE), schema_of(RENAME_AFTER));
        let live = built(&s, &before).await;
        run(&live, &["INSERT INTO author VALUES (1); INSERT INTO post (author_id, title) VALUES (1, 'a'), (1, 'b')"]).await;
        let p = rename_plan(&s, built(&s, &before).await, &after).await;
        let sql = p.sql();
        println!("pg{major}:\n{sql}");
        assert_eq!(&p.steps[0].statements[..7], [
            r#"ALTER TABLE "public"."post" RENAME TO "article""#,
            r#"ALTER TABLE "public"."article" RENAME COLUMN "title" TO "headline""#,
            r#"ALTER TABLE "public"."article" RENAME COLUMN "author_id" TO "writer_id""#,
            r#"ALTER TABLE "public"."article" RENAME CONSTRAINT "post_author_id_fkey" TO "article_writer_id_fkey""#,
            r#"ALTER TABLE "public"."article" RENAME CONSTRAINT "post_author_id_title_key" TO "article_writer_id_headline_key""#,
            r#"ALTER TABLE "public"."article" RENAME CONSTRAINT "post_pkey" TO "article_pkey""#,
            r#"ALTER TABLE "public"."article" RENAME CONSTRAINT "post_title_key" TO "article_headline_key""#,
        ], "pg{major}");
        assert!(p.hazards.iter().all(|h| h.typ != "DELETES_DATA"), "pg{major}: {:?}", p.hazards);
        for bad in ["SEQUENCE", "DROP TABLE", "DROP COLUMN", "PRIMARY KEY", "DROP CONSTRAINT", "CREATE INDEX"] {
            assert!(!sql.contains(bad), "pg{major} has {bad}:\n{sql}");
        }
        run(&live, &p.steps[0].statements).await;
        assert_eq!(number(&live, "SELECT count(*) FROM post_view v JOIN article a USING (id, headline)").await, 2);
        run(&live, &["INSERT INTO article (writer_id, headline) VALUES (1, 'c')"]).await;
        let again = rename_plan(&s, live, &after).await;
        assert!(again.empty(), "pg{major} second plan:\n{}", again.sql());
        let empty = rename_plan(&s, built(&s, &Schema::default()).await, &after).await;
        assert!(!empty.sql().contains("RENAME"), "pg{major} empty database:\n{}", empty.sql());
    }
}

#[tokio::test]
#[ignore]
async fn plan_rename_long_names() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let (old, name, col) = ("o".repeat(40), "n".repeat(45), "identifier_of_the_thing_here");
        let before = format!("CREATE TABLE {old} (\n  {col} bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,\n  body text UNIQUE\n);");
        let after = schema_of(&format!("-- @rizome:renamed-from table:public.{old}\n{}", before.replacen(&old, &name, 1)));
        let p = rename_plan(&s, built(&s, &schema_of(&before)).await, &after).await;
        assert!(p.steps[0].statements.len() == 3 && p.steps[0].statements.iter().all(|q| q.contains(" RENAME ")),
            "pg{major}: want table and two constraints:\n{}", p.sql());
    }
}

#[tokio::test]
#[ignore]
async fn plan_rename_serial() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let before = schema_of("CREATE TABLE post (id int PRIMARY KEY, seq bigserial);");
        let after = schema_of("-- @rizome:renamed-from table:public.post\nCREATE TABLE article (\n  id int PRIMARY KEY,\n  -- @rizome:renamed-from column:public.post.seq\n  number bigserial\n);");
        let live = built(&s, &before).await;
        run(&live, &["INSERT INTO post (id) VALUES (1)"]).await;
        let p = rename_plan(&s, built(&s, &before).await, &after).await;
        assert_eq!(p.steps[0].statements, [
            r#"ALTER TABLE "public"."post" RENAME TO "article""#,
            r#"ALTER TABLE "public"."article" RENAME COLUMN "seq" TO "number""#,
            r#"ALTER TABLE "public"."article" RENAME CONSTRAINT "post_pkey" TO "article_pkey""#,
            r#"ALTER SEQUENCE "public"."post_seq_seq" RENAME TO "article_number_seq""#,
        ], "pg{major}");
        run(&live, &p.steps[0].statements).await;
        assert_eq!(number(&live, "INSERT INTO article (id) VALUES (2) RETURNING number").await, 2);
        let again = rename_plan(&s, live, &after).await;
        assert!(again.empty(), "pg{major} second plan:\n{}", again.sql());
    }
}

#[tokio::test]
#[ignore]
async fn plan_rename_column_only() {
    for major in majors() {
        let s = postgres::start_scratch("", major).await.unwrap();
        let before = schema_of("CREATE TABLE t (id int PRIMARY KEY, a serial UNIQUE CHECK (a > 0), b int, CONSTRAINT t_a_b_key UNIQUE (a, b));");
        let after = schema_of("CREATE TABLE t (id int PRIMARY KEY,\n -- @rizome:renamed-from column:public.t.a\n z serial UNIQUE CHECK (z > 0), b int, CONSTRAINT t_a_b_key UNIQUE (z, b));");
        let t = built(&s, &before).await;
        run(&t, &["INSERT INTO t (id, b) VALUES (1, 1)"]).await;
        let p = rename_plan(&s, built(&s, &before).await, &after).await;
        run(&t, &p.steps[0].statements).await;
        assert_eq!(p.steps[0].statements, [
            r#"ALTER TABLE "public"."t" RENAME COLUMN "a" TO "z""#,
            r#"ALTER TABLE "public"."t" RENAME CONSTRAINT "t_a_check" TO "t_z_check""#,
            r#"ALTER TABLE "public"."t" RENAME CONSTRAINT "t_a_key" TO "t_z_key""#,
            r#"ALTER SEQUENCE "public"."t_a_seq" RENAME TO "t_z_seq""#,
        ], "pg{major}");
        assert!(p.hazards.is_empty(), "pg{major}: {:?}", p.hazards);
        assert_eq!(number(&t, "SELECT count(*) FROM t WHERE z = 1").await, 1);
        t.drop_db().await;
    }
}
