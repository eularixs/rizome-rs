use rizome::app::{self, ApplyResult, PlanOptions, Project, CODE_REQUIREMENT};
use rizome::db::{self, PgPool};
use rizome::model::errors_string;
use rizome::postgres::{self, TempDB};
use rizome::tree;
use std::path::{Path, PathBuf};

fn majors() -> Vec<i32> {
    match std::env::var("RIZOME_TEST_PG") {
        Ok(v) => v.split(',').map(|s| s.trim().parse().unwrap()).collect(),
        Err(_) => vec![14, 18],
    }
}

fn security_sql(replace: &[(&str, &str)]) -> String {
    let mut s = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/policies/schema/policies.sql")).unwrap();
    for (from, to) in replace {
        assert!(s.contains(from), "fixture has no {from:?}");
        s = s.replacen(from, to, 1);
    }
    s
}

async fn temp(major: i32) -> TempDB {
    postgres::start_scratch("", major).await.unwrap().create().await.unwrap()
}

fn project_with(name: &str, major: i32, config: &str) -> (PathBuf, Project) {
    let dir = std::env::temp_dir().join(format!("rizome-security-{name}-{major}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(dir.join("rizome.hcl"), format!("project \"t\" {{\n  postgres = \"{major}\"\n}}\n{config}")).unwrap();
    let p = app::open(&dir, false).unwrap();
    (dir, p)
}

fn project(name: &str, major: i32) -> (PathBuf, Project) {
    project_with(name, major, "")
}

fn write(dir: &Path, sql: &str) {
    std::fs::write(dir.join("schema/objects.sql"), sql).unwrap();
}

fn options(url: &str) -> PlanOptions {
    PlanOptions { db: url.into(), allow_hazards: vec!["all".into()], ..Default::default() }
}

async fn applied(p: &Project, o: PlanOptions) -> ApplyResult {
    let r = p.apply(o, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    assert!(r.applied, "{}\n{}", errors_string(&r.plan.errors), r.plan.sql);
    r
}

async fn apply_all(p: &Project, url: &str) -> ApplyResult {
    let r = applied(p, options(url)).await;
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
    p.status(url, "").await.unwrap_or_else(|e| panic!("{}", errors_string(&e))).drift.into_iter().map(|d| d.node).collect()
}

async fn changed(p: &Project, url: &str) -> Vec<String> {
    p.pull(url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e))).changed
}

async fn roles(db: &PgPool) {
    for r in ["rz_user", "rz_admin", "rz_api"] {
        exec(db, &format!("DO $r$ BEGIN CREATE ROLE {r} NOLOGIN; EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $r$")).await;
    }
}

async fn expect(db: &PgPool, role: &str, q: &str, want: &str) {
    let mut conn = db.acquire().await.unwrap();
    let mut tx = db::begin(&mut conn).await.unwrap();
    for set in [format!("SET LOCAL ROLE {role}"), "SELECT set_config('app.user', 'ann', true)".to_string()] {
        db::raw_sql(&set).execute(&mut *tx).await.unwrap();
    }
    let got: Result<String, _> = db::query_scalar(q).fetch_one(&mut *tx).await;
    match got {
        Ok(got) => {
            tx.commit().await.unwrap();
            assert_eq!(got, want, "{role}: {q}");
        }
        Err(e) => {
            tx.rollback().await.unwrap();
            let e = e.to_string() + &db::pg_error(&e).map(|(_, m)| m).unwrap_or_default();
            assert!(want == "denied" && (e.contains("permission denied") || e.contains("row-level security")), "{role}: {q}: {e}");
        }
    }
}

async fn tree_diff(want: &Project, got: &Project) -> Vec<String> {
    let want = want.load(want.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    let got = got.load(got.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    tree::diff(Some(&want.tree), &got.tree).into_iter().map(|c| c.id).collect()
}

const COUNT_NOTES: &str = "SELECT count(*)::text FROM note";

#[tokio::test]
#[ignore]
async fn policies_lifecycle() {
    for major in majors() {
        let (t, fresh) = (temp(major).await, temp(major).await);
        let (dir, p) = project("lifecycle", major);
        roles(&t.db).await;

        write(&dir, &security_sql(&[]));
        let r = apply_all(&p, &t.url).await;
        assert_eq!(r.plan.plan.as_ref().unwrap().steps.len(), 1, "pg{major}:\n{}", r.plan.sql);
        exec(&t.db, "INSERT INTO note (owner, body, secret) VALUES ('bob', 'his', 's'); INSERT INTO billing.invoice VALUES (1, 5);
            REFRESH MATERIALIZED VIEW note_count").await;
        for (role, q, want) in [
            ("rz_user", "INSERT INTO note (owner, body) VALUES ('ann', 'mine') RETURNING owner", "ann"),
            ("rz_user", COUNT_NOTES, "1"),
            ("rz_user", "INSERT INTO note (owner, body) VALUES ('bob', 'x') RETURNING owner", "denied"),
            ("rz_user", "UPDATE note SET body = 'y' RETURNING body", "denied"),
            ("rz_admin", "SELECT count(id)::text FROM note", "2"),
            ("rz_admin", "SELECT max(secret) FROM note", "denied"),
            ("rz_user", "SELECT total::text FROM billing.invoice", "5"),
            ("rz_user", "SELECT max(owner) FROM note_count", "bob"),
            ("rz_user", "SELECT sum(n)::text FROM note_count", "denied"),
            ("rz_user", "SELECT nextval('ticket_no')::text", "1"),
            ("rz_admin", "SELECT nextval('ticket_no')::text", "denied"),
            ("rz_admin", "SELECT total::text FROM billing.invoice", "denied"),
            ("rz_api", COUNT_NOTES, "denied"),
        ] {
            expect(&t.db, role, q, want).await;
        }

        write(&dir, &security_sql(&[
            ("owner text NOT NULL,", "owner varchar(40) NOT NULL,"),
            ("FOR SELECT TO rz_admin USING (true);", "FOR SELECT TO rz_admin USING (kind = 'private');"),
            ("CREATE POLICY no_empty ON note AS RESTRICTIVE FOR INSERT TO rz_user WITH CHECK (body <> '');", ""),
            ("GRANT SELECT, INSERT ON TABLE note TO rz_user;", "GRANT SELECT, INSERT, DELETE ON TABLE note TO rz_user;"),
            ("GRANT SELECT ON billing.invoice TO rz_user;", ""),
        ]));
        let r = apply_all(&p, &t.url).await;
        for h in ["AUTHZ_UPDATE", "POLICY_DROPPED"] {
            assert!(hazards(&r).contains(&h.to_string()), "pg{major}: no {h} in {:?}\n{}", hazards(&r), r.plan.sql);
        }
        let dropped = &r.plan.plan.as_ref().unwrap().dropped;
        assert!(dropped.contains(&"view:public.note_list".into()) && dropped.contains(&"matview:public.note_count".into()),
            "pg{major}: recreated {dropped:?}\n{}", r.plan.sql);
        exec(&t.db, "REFRESH MATERIALIZED VIEW note_count").await;
        for (q, want) in [
            ("SELECT max(owner) FROM note_count", "bob"),
            ("SELECT sum(n)::text FROM note_count", "denied"),
            (COUNT_NOTES, "1"),
            ("SELECT total::text FROM billing.invoice", "denied"),
        ] {
            expect(&t.db, "rz_user", q, want).await;
        }
        assert_eq!(text(&t.db, "SELECT has_table_privilege('rz_user', 'note_list', 'SELECT WITH GRANT OPTION')::text").await, "true");
        expect(&t.db, "rz_user", "WITH d AS (DELETE FROM note RETURNING 1) SELECT count(*)::text FROM d", "1").await;

        for (id, change, undo) in [
            ("policy:public.note.sneaky", "CREATE POLICY sneaky ON note TO rz_api USING (true)", "DROP POLICY sneaky ON note"),
            ("table:public.note", "ALTER TABLE note DISABLE ROW LEVEL SECURITY", "ALTER TABLE note ENABLE ROW LEVEL SECURITY"),
            ("view:public.note_list", "GRANT SELECT ON note_list TO rz_api", "REVOKE SELECT ON note_list FROM rz_api"),
            ("column:public.note.secret", "GRANT SELECT (secret) ON note TO rz_admin", "REVOKE SELECT (secret) ON note FROM rz_admin"),
            ("column:public.note.id", "REVOKE USAGE ON SEQUENCE note_id_seq FROM rz_user", "GRANT USAGE ON SEQUENCE note_id_seq TO rz_user"),
            ("sequence:public.ticket_no", "GRANT SELECT ON SEQUENCE ticket_no TO rz_api", "REVOKE SELECT ON SEQUENCE ticket_no FROM rz_api"),
            ("enum:public.note_kind", "GRANT USAGE ON TYPE note_kind TO PUBLIC", "REVOKE USAGE ON TYPE note_kind FROM PUBLIC"),
            ("domain:public.short_text", "GRANT USAGE ON DOMAIN short_text TO rz_api", "REVOKE USAGE ON DOMAIN short_text FROM rz_api"),
            ("schema:billing", "GRANT CREATE ON SCHEMA billing TO rz_api", "REVOKE CREATE ON SCHEMA billing FROM rz_api"),
            ("policy:public.note.no_empty", "CREATE POLICY no_empty ON note USING (true)", "DROP POLICY no_empty ON note"),
        ] {
            exec(&t.db, change).await;
            assert_eq!(drifted(&p, &t.url).await, [id], "pg{major}: {change}");
            exec(&t.db, undo).await;
        }
        exec(&t.db, "GRANT SELECT ON billing.invoice TO rz_api; ALTER TABLE billing.invoice ENABLE ROW LEVEL SECURITY;
            CREATE POLICY own ON billing.invoice USING (true)").await;
        assert!(drifted(&p, &t.url).await.is_empty(), "pg{major}: hand security on an unmanaged table is drift");

        exec(&t.db, "ALTER POLICY note_owner ON note USING (true); GRANT TRUNCATE ON note TO rz_api").await;
        assert_eq!(changed(&p, &t.url).await.len(), 2, "pg{major}");
        assert!(changed(&p, &t.url).await.is_empty(), "pg{major}: second pull changed nodes");
        let forced = p.apply(PlanOptions { force: true, ..options(&t.url) }, "test").await;
        assert!(forced.is_err(), "force needs allow_force");

        write(&dir, "CREATE TABLE note (id bigserial PRIMARY KEY, owner varchar(40) NOT NULL);\nALTER TABLE note ENABLE ROW LEVEL SECURITY;\n");
        apply_all(&p, &fresh.url).await;
        expect(&fresh.db, "rz_user", COUNT_NOTES, "denied").await;
        write(&dir, "CREATE TABLE note (id bigserial PRIMARY KEY, owner varchar(40) NOT NULL);\n");
        let r = apply_all(&p, &fresh.url).await;
        assert!(hazards(&r).contains(&"RLS_DISABLED".into()), "pg{major}: {:?}\n{}", hazards(&r), r.plan.sql);
        assert!(drifted(&p, &fresh.url).await.is_empty(), "pg{major}");

        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
        fresh.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn policies_pull_round_trip() {
    for major in majors() {
        let t = temp(major).await;
        roles(&t.db).await;
        exec(&t.db, &security_sql(&[])).await;
        let (dir, p) = project("pull", major);
        let r = p.pull(&t.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(!r.baseline.is_empty() && r.warnings.is_empty(), "pg{major}: {r:?}");
        assert!(changed(&p, &t.url).await.is_empty(), "pg{major}: second pull changed nodes");

        let (src_dir, src) = project("pull-source", major);
        write(&src_dir, &security_sql(&[]));
        assert_eq!(tree_diff(&src, &p).await, Vec::<String>::new(), "pg{major}: pulled files differ from the source");
        let adopt = p.apply(PlanOptions { db: t.url.clone(), ..Default::default() }, "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(adopt.plan.errors.is_empty() && adopt.plan.plan.as_ref().is_none_or(|p| p.empty()), "pg{major}: {}\n{}",
            errors_string(&adopt.plan.errors), adopt.plan.sql);
        for (format, want) in [("sql", "ENABLE ROW LEVEL SECURITY"), ("hcl", "policy \"Admins read all\"")] {
            let out = src.render(format, "").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
            assert!(out.contains(want), "pg{major}: render {format}:\n{out}");
        }

        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&src_dir).unwrap();
        t.drop_db().await;
    }
}

const UNSECURED: &str = "CREATE TABLE doc (id serial PRIMARY KEY, owner text, size int);
CREATE VIEW doc_list AS SELECT id, owner, size FROM doc;
CREATE MATERIALIZED VIEW doc_count AS SELECT size, count(*) AS n FROM doc GROUP BY size;
";

async fn hand_security_kept(p: &Project, t: &TempDB, when: &str) {
    assert_eq!(drifted(p, &t.url).await, Vec::<String>::new(), "{when}");
    let got = text(&t.db, "SELECT concat_ws(' ', has_table_privilege('rz_api', 'doc', 'SELECT'),
        has_table_privilege('rz_api', 'doc', 'INSERT'), has_column_privilege('rz_api', 'doc', 'owner', 'UPDATE'),
        has_sequence_privilege('rz_api', 'doc_id_seq', 'USAGE'), has_table_privilege('rz_api', 'doc_list', 'SELECT WITH GRANT OPTION'),
        has_column_privilege('rz_api', 'doc_count', 'n', 'SELECT'),
        (SELECT relrowsecurity FROM pg_class WHERE oid = 'doc'::regclass),
        (SELECT count(*) FROM pg_policy WHERE polrelid = 'doc'::regclass))").await;
    assert_eq!(got, "t t t t t t t 1", "{when}: hand security changed");
}

#[tokio::test]
#[ignore]
async fn upgrade_leaves_hand_security_alone() {
    for major in majors() {
        let t = temp(major).await;
        let (dir, p) = project("upgrade", major);
        roles(&t.db).await;
        write(&dir, UNSECURED);
        apply_all(&p, &t.url).await;
        exec(&t.db, "ALTER TABLE rizome_migration.node_state DROP COLUMN managed;
            ALTER TABLE doc ENABLE ROW LEVEL SECURITY;
            CREATE POLICY mine ON doc TO rz_api USING (owner = 'ann');
            GRANT SELECT, INSERT ON doc TO rz_api;
            GRANT UPDATE (owner) ON doc TO rz_api;
            GRANT USAGE ON SEQUENCE doc_id_seq TO rz_api;
            GRANT SELECT ON doc_list TO rz_api WITH GRANT OPTION;
            GRANT SELECT (n) ON doc_count TO rz_api").await;
        hand_security_kept(&p, &t, "after upgrade").await;
        let pr = p.plan(options(&t.url)).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(pr.errors.is_empty() && pr.plan.as_ref().is_none_or(|p| p.empty()), "pg{major}: plan after upgrade: {}\n{}",
            errors_string(&pr.errors), pr.sql);

        let bigger = UNSECURED.replace("size int", "size bigint") + "CREATE TABLE other (a int);\n";
        write(&dir, &bigger);
        let r = apply_all(&p, &t.url).await;
        assert!(["POLICY", "ROW LEVEL", "REVOKE"].iter().all(|w| !r.plan.sql.contains(w)), "pg{major}: plan touches hand security:\n{}", r.plan.sql);
        hand_security_kept(&p, &t, "after a change that recreates the views").await;

        write(&dir, &format!("{bigger}GRANT SELECT ON doc TO rz_user;\n"));
        assert!(drifted(&p, &t.url).await.is_empty(), "pg{major}: declaring a grant is not drift");
        let r = apply_all(&p, &t.url).await;
        assert!(r.plan.sql.contains("REVOKE ALL ON TABLE doc FROM rz_api") && hazards(&r).contains(&"AUTHZ_UPDATE".into()),
            "pg{major}: taking a table over must show the revoke:\n{}", r.plan.sql);
        assert_eq!(text(&t.db, "SELECT has_table_privilege('rz_api', 'doc', 'SELECT')::text || has_table_privilege('rz_api', 'doc_list', 'SELECT')::text").await,
            "falsetrue");

        write(&dir, &format!("{bigger}ALTER TABLE doc ENABLE ROW LEVEL SECURITY;\nCREATE POLICY mine ON doc TO rz_api USING (owner = 'ann');\n"));
        apply_all(&p, &t.url).await;
        assert_eq!(text(&t.db, "SELECT count(*)::text FROM pg_policy").await, "1");
        exec(&t.db, "CREATE POLICY extra ON doc USING (true)").await;
        assert_eq!(drifted(&p, &t.url).await, ["policy:public.doc.extra"], "pg{major}");

        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn default_privileges_never_widen() {
    for major in majors() {
        let t = temp(major).await;
        let (dir, p) = project("defaults", major);
        roles(&t.db).await;
        exec(&t.db, "ALTER DEFAULT PRIVILEGES GRANT ALL ON TABLES TO rz_api;
            ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT ALL ON SEQUENCES TO rz_api;
            ALTER DEFAULT PRIVILEGES GRANT EXECUTE ON FUNCTIONS TO rz_api;
            ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC").await;
        write(&dir, "CREATE TABLE seed (a int);\n");
        apply_all(&p, &t.url).await;
        write(&dir, "CREATE TABLE seed (a int);
CREATE TABLE closed (id serial PRIMARY KEY, a int);
REVOKE ALL ON closed FROM PUBLIC;
CREATE TABLE narrow (a int);
GRANT SELECT ON narrow TO rz_user;
CREATE VIEW narrow_view AS SELECT a FROM narrow;
GRANT SELECT ON narrow_view TO rz_user;
CREATE SEQUENCE no;
GRANT USAGE ON SEQUENCE no TO rz_user;
CREATE TABLE open (a int);
CREATE FUNCTION one() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1; END;
REVOKE ALL ON FUNCTION one() FROM PUBLIC;
");
        apply_all(&p, &t.url).await;
        let got = text(&t.db, "SELECT concat_ws(' ', has_table_privilege('rz_api', 'closed', 'SELECT'),
            has_table_privilege('rz_api', 'narrow', 'SELECT'), has_table_privilege('rz_api', 'narrow_view', 'SELECT'),
            has_sequence_privilege('rz_api', 'no', 'USAGE'), has_function_privilege('rz_api', 'one()', 'EXECUTE'),
            has_table_privilege('rz_user', 'narrow', 'SELECT'), has_table_privilege('rz_api', 'open', 'SELECT'))").await;
        assert_eq!(got, "f f f f f t t", "pg{major}");
        assert!(drifted(&p, &t.url).await.is_empty(), "pg{major}");

        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn security_invoker_view_and_roles() {
    let (t, old) = (temp(18).await, temp(14).await);
    let (dir, p) = project("invoker", 18);
    roles(&t.db).await;
    let schema = "CREATE TABLE note (id int, owner text);
ALTER TABLE note ENABLE ROW LEVEL SECURITY;
CREATE POLICY mine ON note USING (owner = current_setting('app.user', true));
CREATE VIEW note_list WITH (security_invoker = true) AS SELECT id, owner FROM note;
GRANT SELECT ON note, note_list TO rz_user;
";
    write(&dir, schema);
    apply_all(&p, &t.url).await;
    exec(&t.db, "INSERT INTO note VALUES (1, 'ann'), (2, 'bob')").await;
    expect(&t.db, "rz_user", "SELECT count(*)::text FROM note_list", "1").await;
    write(&dir, &schema.replacen("SELECT id, owner FROM note;", "SELECT owner, id FROM note;", 1));
    apply_all(&p, &t.url).await;
    expect(&t.db, "rz_user", "SELECT count(*)::text FROM note_list", "1").await;

    write(&dir, "CREATE TABLE t (a int);\nALTER TABLE t ENABLE ROW LEVEL SECURITY;\nCREATE POLICY p ON t TO rz_nobody_here USING (true);\n");
    let pr = p.plan(options(&old.url)).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    assert!(pr.errors.len() == 1 && pr.errors[0].code == CODE_REQUIREMENT, "missing role: {}", errors_string(&pr.errors));
    assert!(pr.drift.is_empty(), "drift {:?}", pr.drift);

    std::fs::remove_dir_all(&dir).unwrap();
    t.drop_db().await;
    old.drop_db().await;
}

const PUB_TABLES: &str = "CREATE TABLE account (id int PRIMARY KEY, email varchar(40), active boolean NOT NULL DEFAULT true);
CREATE TABLE post (id int PRIMARY KEY, body text);
";

const PUB_BILLING: &str = "CREATE SCHEMA billing;
CREATE TABLE billing.invoice (id int PRIMARY KEY);
";

const PUBLICATIONS_OF: &str = "SELECT coalesce(string_agg(p.pubname || ':' || p.puballtables::text || ':' || p.pubinsert::text || p.pubupdate::text ||
    p.pubdelete::text || p.pubtruncate::text || p.pubviaroot::text || ':' ||
    coalesce((SELECT string_agg(r.prrelid::regclass::text, ',' ORDER BY 1) FROM pg_publication_rel r WHERE r.prpubid = p.oid), ''), ' ' ORDER BY p.pubname), '')
    FROM pg_publication p";

#[tokio::test]
#[ignore]
async fn publications_lifecycle() {
    for major in majors() {
        let t = temp(major).await;
        let forced = format!("target \"forced\" {{\n  url = \"{}\"\n  allow_force = true\n}}\n", t.url);
        let (dir, p) = project_with("publications", major, &forced);
        let force = || PlanOptions { db: "forced".into(), force: true, ..Default::default() };

        write(&dir, &format!("{PUB_TABLES}CREATE PUBLICATION feed FOR TABLE account;\n"));
        apply_all(&p, &t.url).await;
        assert_eq!(text(&t.db, PUBLICATIONS_OF).await, "feed:false:truetruetruetruefalse:account", "pg{major}");
        exec(&t.db, "CREATE PUBLICATION theirs FOR TABLE account").await;
        assert!(drifted(&p, &t.url).await.is_empty(), "pg{major}: an undeclared publication is drift");
        const THEIRS: &str = "SELECT p.oid::text || ':' || count(r.*)::text FROM pg_publication p
            JOIN pg_publication_rel r ON r.prpubid = p.oid WHERE p.pubname = 'theirs' GROUP BY p.oid";
        let before = text(&t.db, THEIRS).await;

        write(&dir, &format!("{PUB_TABLES}CREATE PUBLICATION feed FOR TABLE account, post WITH (publish = 'insert, update', publish_via_partition_root = true);
CREATE PUBLICATION everything FOR ALL TABLES WITH (publish = 'insert');
"));
        let r = apply_all(&p, &t.url).await;
        assert!(r.plan.sql.contains("ALTER PUBLICATION feed SET TABLE account, post"), "pg{major}:\n{}", r.plan.sql);
        let want = "everything:true:truefalsefalsefalsefalse: feed:false:truetruefalsefalsetrue:account,post theirs:false:truetruetruetruefalse:account";
        assert_eq!(text(&t.db, PUBLICATIONS_OF).await, want, "pg{major}");

        exec(&t.db, "ALTER PUBLICATION feed DROP TABLE post").await;
        assert_eq!(drifted(&p, &t.url).await, ["publication:feed"], "pg{major}");
        exec(&t.db, "ALTER PUBLICATION feed ADD TABLE post; DROP TABLE post").await;
        assert!(drifted(&p, &t.url).await.contains(&"publication:feed".into()), "pg{major}: drift after drop table");
        let r = applied(&p, force()).await;
        assert_eq!(text(&t.db, PUBLICATIONS_OF).await, want, "pg{major}: recreated table\n{}", r.plan.sql);

        exec(&t.db, "CREATE TABLE stray (id int PRIMARY KEY); ALTER PUBLICATION feed ADD TABLE stray").await;
        assert_eq!(drifted(&p, &t.url).await, ["publication:feed"], "pg{major}: stray table drift");
        let r = applied(&p, force()).await;
        assert_eq!(text(&t.db, PUBLICATIONS_OF).await, want, "pg{major}: stray table\n{}", r.plan.sql);
        exec(&t.db, "DROP TABLE stray").await;

        write(&dir, &format!("{PUB_TABLES}CREATE PUBLICATION feed;\nCREATE PUBLICATION everything FOR TABLE post;\n"));
        let r = apply_all(&p, &t.url).await;
        assert!(hazards(&r).contains(&"PUBLICATION_DROPPED".into()), "pg{major}: {:?}\n{}", hazards(&r), r.plan.sql);
        assert_eq!(text(&t.db, PUBLICATIONS_OF).await,
            "everything:false:truetruetruetruefalse:post feed:false:truetruetruetruefalse: theirs:false:truetruetruetruefalse:account");

        write(&dir, PUB_TABLES);
        let r = apply_all(&p, &t.url).await;
        assert!(hazards(&r).contains(&"PUBLICATION_DROPPED".into()), "pg{major}: {:?}\n{}", hazards(&r), r.plan.sql);
        assert_eq!(text(&t.db, PUBLICATIONS_OF).await, "theirs:false:truetruetruetruefalse:account");
        assert_eq!(text(&t.db, THEIRS).await, before, "pg{major}: undeclared publication touched");

        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn publications_columns_and_schemas() {
    const SHAPE: &str = "SELECT coalesce((SELECT string_agg(prrelid::regclass::text || ' ' || coalesce(prattrs::text, '-') || ' ' ||
        coalesce(pg_get_expr(prqual, prrelid), '-'), ', ' ORDER BY prrelid::regclass::text) FROM pg_publication_rel), '') || ' | ' ||
        coalesce((SELECT string_agg(pnnspid::regnamespace::text, ',') FROM pg_publication_namespace), '')";
    let (t, other) = (temp(18).await, temp(18).await);
    let (dir, p) = project("columns", 18);
    let mut source = format!("{PUB_BILLING}{PUB_TABLES}CREATE PUBLICATION feed FOR TABLE account (id, email) WHERE (id > 0);\nCREATE PUBLICATION spaces FOR TABLES IN SCHEMA billing;\n");
    write(&dir, &source);
    apply_all(&p, &t.url).await;
    assert_eq!(text(&t.db, SHAPE).await, "account 1 2 (id > 0) | billing");
    let loaded = p.load(p.working_tree()).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    for (id, publication) in [("table:public.account", "publication:feed"), ("column:public.account.email", "publication:feed"),
        ("column:public.account.id", "publication:feed"), ("schema:billing", "publication:spaces")] {
        assert!(loaded.tree.nodes[publication].uses.iter().any(|u| u == id), "no edge to {id}: {:?}", loaded.tree.nodes[publication].uses);
    }
    for (format, want) in [("sql", "CREATE PUBLICATION feed FOR TABLE account (email, id) WHERE ((id > 0))"), ("hcl", "publication \"feed\""),
        ("mermaid-graph", "publication_feed")] {
        let out = p.render(format, "").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
        assert!(out.contains(want), "render {format}:\n{out}");
    }

    source = source.replacen("email varchar(40)", "email text", 1);
    write(&dir, &source);
    let r = apply_all(&p, &t.url).await;
    assert_eq!(text(&t.db, SHAPE).await, "account 1 2 (id > 0) | billing", "column type:\n{}", r.plan.sql);
    source = source.replacen("(id, email) WHERE (id > 0)", "(id, active) WHERE (id > 1)", 1);
    write(&dir, &source);
    apply_all(&p, &t.url).await;
    assert_eq!(text(&t.db, SHAPE).await, "account 1 3 (id > 1) | billing");
    source = source.replacen(", active boolean NOT NULL DEFAULT true", "", 1).replacen("(id, active)", "(id, email)", 1);
    write(&dir, &source);
    let r = apply_all(&p, &t.url).await;
    assert_eq!(text(&t.db, SHAPE).await, "account 1 2 (id > 1) | billing", "dropped column:\n{}", r.plan.sql);

    apply_all(&p, &other.url).await;
    exec(&other.db, "ALTER PUBLICATION feed SET TABLE post; CREATE PUBLICATION theirs FOR ALL TABLES").await;
    let pulled = changed(&p, &other.url).await;
    assert!(pulled.contains(&"publication:feed".into()) && pulled.contains(&"publication:theirs".into()), "pull: {pulled:?}");
    assert!(changed(&p, &other.url).await.is_empty(), "second pull changed nodes");

    let (fresh_dir, fresh) = project("columns-fresh", 18);
    let res = fresh.pull(&t.url, false).await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    assert!(!res.baseline.is_empty() && res.warnings.iter().all(|w| !w.msg.contains("publication")), "{res:?}");
    let (src_dir, original) = project("columns-source", 18);
    write(&src_dir, &source);
    assert_eq!(tree_diff(&original, &fresh).await, Vec::<String>::new(), "pulled files differ from the source");

    for d in [dir, fresh_dir, src_dir] {
        std::fs::remove_dir_all(&d).unwrap();
    }
    t.drop_db().await;
    other.drop_db().await;
}

const PARTITIONED: &str = "CREATE TABLE event (
  id int NOT NULL,
  region text NOT NULL,
  body text,
  CONSTRAINT event_pkey PRIMARY KEY (id, region),
  CONSTRAINT event_body CHECK (body <> '')
) PARTITION BY LIST (region);
CREATE INDEX event_body_idx ON event (body);
CREATE TABLE event_eu PARTITION OF event FOR VALUES IN ('eu');
CREATE TABLE event_other PARTITION OF event DEFAULT;
ALTER TABLE event ENABLE ROW LEVEL SECURITY;
CREATE POLICY eu_only ON event FOR SELECT TO rz_user USING (region = 'eu');
GRANT SELECT ON event TO rz_user;
CREATE PUBLICATION feed FOR TABLE event WITH (publish_via_partition_root = true);
";

#[tokio::test]
#[ignore]
async fn partitions_lifecycle() {
    for major in majors() {
        let t = temp(major).await;
        let (dir, p) = project("partitions", major);
        roles(&t.db).await;
        exec(&t.db, "ALTER DEFAULT PRIVILEGES GRANT ALL ON TABLES TO rz_api").await;

        write(&dir, PARTITIONED);
        apply_all(&p, &t.url).await;
        exec(&t.db, "INSERT INTO event VALUES (1, 'eu', 'a'), (2, 'us', 'b')").await;
        expect(&t.db, "rz_user", "SELECT count(*)::text FROM event", "1").await;
        expect(&t.db, "rz_user", "SELECT count(*)::text FROM event_eu", "denied").await;
        expect(&t.db, "rz_api", "SELECT count(*)::text FROM event_other", "denied").await;

        exec(&t.db, "CREATE TABLE event_runtime PARTITION OF event FOR VALUES IN ('jp')").await;
        assert_eq!(drifted(&p, &t.url).await, Vec::<String>::new(), "pg{major}: a run-time partition is drift");

        let added = format!("{PARTITIONED}CREATE TABLE event_us PARTITION OF event FOR VALUES IN ('id');\n");
        write(&dir, &added);
        apply_all(&p, &t.url).await;
        assert_eq!(text(&t.db, "SELECT count(*)::text FROM pg_inherits WHERE inhparent = 'event'::regclass").await, "4",
            "pg{major}: the run-time partition is gone or the new one is missing");

        write(&dir, &format!("{added}CREATE INDEX event_region_idx ON event (region);\n"));
        let errs = match p.plan(options(&t.url)).await {
            Ok(r) => r.errors,
            Err(e) => e,
        };
        assert!(errs.iter().any(|e| e.code == postgres::CODE_PARTITION_CHANGE),
            "pg{major}: an index on an existing partitioned table must be refused: {}", errors_string(&errs));

        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn partitions_pull_round_trip() {
    for major in majors() {
        let t = temp(major).await;
        let (dir, p) = project("partitions-pull", major);
        roles(&t.db).await;
        write(&dir, PARTITIONED);
        apply_all(&p, &t.url).await;
        assert_eq!(changed(&p, &t.url).await, Vec::<String>::new(), "pg{major}: pull after apply");
        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn publications_need_superuser() {
    let t = temp(14).await;
    let (dir, p) = project("superuser", 14);
    exec(&t.db, "DO $$ BEGIN CREATE ROLE rz_publisher LOGIN PASSWORD 'rz'; EXCEPTION WHEN duplicate_object THEN NULL; END $$").await;
    exec(&t.db, "DO $$ BEGIN EXECUTE format('GRANT CONNECT, CREATE ON DATABASE %I TO rz_publisher', current_database()); END $$").await;
    let mut url = url::Url::parse(&t.url).unwrap();
    url.set_username("rz_publisher").unwrap();
    url.set_password(Some("rz")).unwrap();
    write(&dir, "CREATE PUBLICATION everything FOR ALL TABLES;\n");
    let r = p.apply(options(url.as_str()), "test").await.unwrap_or_else(|e| panic!("{}", errors_string(&e)));
    assert!(!r.applied && r.plan.errors.len() == 1 && r.plan.errors[0].msg.contains("need a superuser"), "{}", errors_string(&r.plan.errors));
    std::fs::remove_dir_all(&dir).unwrap();
    t.drop_db().await;
}

const HIDDEN: [&str; 2] = [
    "CREATE TABLE t (a int --\r); SELECT 1/0; CREATE TABLE u (b int\n);\n",
    "CREATE TABLE t (a text DEFAULT E'a'\n'\\' '); SELECT 1/0; CREATE TABLE u (b int --'\n);\n",
];

#[tokio::test]
#[ignore]
async fn hidden_statements_never_run() {
    for major in majors() {
        let (dir, _) = project("hidden", major);
        let t = temp(major).await;
        for sql in HIDDEN {
            write(&dir, sql);
            let p = app::open_untrusted(&dir).unwrap();
            let found = match p.plan(options(&t.url)).await {
                Ok(r) => errors_string(&r.errors),
                Err(e) => errors_string(&e),
            };
            assert!(!found.is_empty() && !found.contains("division by zero"), "{sql:?}: {found}");
        }
        for sql in ["CREATE TABLE t (a int --x\r\n);\r\n", "CREATE TABLE t (a text DEFAULT E'a\\''\n'b\\'');\n"] {
            write(&dir, sql);
            let p = app::open_untrusted(&dir).unwrap();
            let r = p.plan(options(&t.url)).await.unwrap_or_else(|e| panic!("{sql:?}: {}", errors_string(&e)));
            assert!(r.errors.is_empty(), "{sql:?}: {}", errors_string(&r.errors));
        }

        let mut s = rizome::model::Schema::default();
        for st in postgres::parse_file("t.sql", "CREATE TABLE t (a int);").0 {
            s.add(st).unwrap();
        }
        s.statements[0].sql += "; SELECT 1/0";
        let found = errors_string(&postgres::build(&t.db, &s).await);
        assert!(!found.is_empty() && !found.contains("division by zero"), "{found}");
        t.drop_db().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
