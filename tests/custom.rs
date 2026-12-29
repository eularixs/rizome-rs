use rizome::app::{self, PlanOptions, PlanResult, Project};
use rizome::changeset::{self, Operation};
use rizome::db::{self, PgPool};
use rizome::fsys::DirFs;
use rizome::model::Errors;
use rizome::postgres::{self, TempDB};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const HAND: &str = "HAND_WRITTEN_SQL";
const BASE: &str = "CREATE TABLE account (id int, age text);\n";
const NEXT: &str = "CREATE TABLE account (id int, age int);\n";
const CONVERT: &str = "INSERT INTO log VALUES (1);\nUPDATE account SET age = '10' WHERE age = 'ten';\n\
    ALTER TABLE account ALTER COLUMN age TYPE int USING CASE WHEN age = 'ten' THEN 10 ELSE age::int END";
const CONVERT_OK: &str = "SELECT count(*) = 2 FROM account";
const NODE: &str = "column:public.account.age";
const TAG_CHECK: &str = "SELECT d FROM (SELECT obj_description(to_regclass('public.account')) AS d) x WHERE d IS NOT NULL";
const ONE: &str = "COMMENT ON TABLE account IS 'one'";
const TWO: &str = "COMMENT ON TABLE account IS 'two'";
const REMOVE: &str = "  remove = \"COMMENT ON TABLE account IS NULL\"\n";
const COMMENT: &str = "SELECT count(*) FROM pg_description WHERE description = ";
const RECORDED: &str = "SELECT count(*) FROM rizome_migration.node_state WHERE node_id = 'custom:tag'";

fn tag(apply: &str, extra: &str) -> String {
    format!("custom \"tag\" {{\n  uses   = [\"table:public.account\"]\n  apply  = \"{apply}\"\n  check  = \"{TAG_CHECK}\"\n{extra}}}\n")
}

#[test]
fn parse_custom() {
    let src = "custom \"tag\" {\n  feature = \"sharding\"\n  uses    = [\"table:public.account\"]\n  apply   = <<SQL\n-- first\nCOMMENT ON TABLE account IS 'a $${x};';\nSELECT 1;\nSQL\n  check   = \"SELECT 1;\"\n  remove  = \"COMMENT ON TABLE account IS NULL\"\n}\n";
    let (nodes, errs) = postgres::parse_custom("schema/tag.custom", src);
    assert!(errs.is_empty() && nodes.len() == 1, "{errs:?}");
    let n = &nodes[0];
    let c = n.custom.as_ref().unwrap();
    assert!(n.id == "custom:tag" && n.pos.line == 1 && n.feature == "sharding" && c.apply.len() == 2 && c.check == "SELECT 1", "{n:?}");
    let text = postgres::format_custom(n);
    let (again, errs) = postgres::parse_custom("schema/tag.custom", &text);
    let again = again[0].custom.as_ref().unwrap();
    assert!(errs.is_empty() && again.apply == c.apply && again.remove == c.remove, "round trip: {errs:?}\n{text}");
    for (name, bad) in [
        ("two checks", r#"custom "a" { apply = "SELECT 1" check = "SELECT 1; SELECT 2" }"#),
        ("commit", r#"custom "a" { apply = "COMMIT" check = "SELECT 1" }"#),
        ("concurrently", r#"custom "a" { apply = "CREATE INDEX CONCURRENTLY i ON t (a)" check = "SELECT 1" }"#),
        ("name", r#"custom "a.b" { apply = "SELECT 1" check = "SELECT 1" }"#),
        ("uses", r#"custom "a" { uses = ["account"] apply = "SELECT 1" check = "SELECT 1" }"#),
    ] {
        let bad = bad.replace("\" check", "\"\n check").replace("\" apply", "\"\n apply").replace("] apply", "]\n apply").replace("{ ", "{\n ").replace(" }", "\n}");
        let (_, errs) = postgres::parse_custom("a.custom", &bad);
        assert!(!errs.is_empty() && errs.iter().all(|e| e.code == postgres::CODE_CUSTOM), "{name}: {errs:?}");
    }
    let dir = folder("parse");
    put(&dir, "schema/a.sql", "-- @rizome:uses custom:a\nCREATE TABLE t (x int);");
    put(&dir, "schema/a.custom", "custom \"a\" {\n apply = \"SELECT 1\"\n check = \"SELECT 1\"\n}\n");
    let Err(postgres::ParseError::Schema(_, errs)) = postgres::parse_dir(&DirFs::new(&dir), "schema") else { panic!("a table may not use a custom node") };
    assert!(errs.len() == 1 && errs[0].code == postgres::CODE_CUSTOM, "{errs:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn operation_round_trip() {
    let mut c = changeset::Changeset { slug: "a".into(), intent: "x".into(), ..Default::default() };
    c.operation = Some(Operation { name: "convert".into(), node: NODE.into(), from: "1".into(), to: "2".into(), sql: "SELECT '${x}';\nSQL\n".into(), verify: "SELECT true".into() });
    let text = changeset::format(&c, "test");
    assert!(text.contains("intent and the operation block only (its from and to are regenerated)") && text.contains("operation \"convert\" {")
        && text.contains("sql = <<SQL_\n"), "{text}");
    let back = changeset::parse("changes/a.change", &text).unwrap();
    assert_eq!(changeset::format(&back, "test"), text);
    let both = text.replace("  operation \"convert\"", "  override {\n    sql = \"SELECT 1\"\n  }\n  operation \"convert\"");
    assert_eq!(changeset::parse("changes/a.change", &both).unwrap_err(),
        "changes/a.change: a changeset has an override block or an operation block, not both");
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rizome-custom-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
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

fn repo(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = folder(name);
    app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
    for (f, text) in files {
        put(&dir, f, text);
    }
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "base"]);
    dir
}

fn open(dir: &Path) -> Project {
    app::open(dir, false).unwrap()
}

async fn temp(major: i32) -> TempDB {
    postgres::start_scratch("", major).await.unwrap().create().await.unwrap()
}

async fn count(db: &PgPool, q: &str) -> i64 {
    db::query_scalar(&format!("SELECT ({q})::bigint")).fetch_one(db).await.unwrap()
}

async fn exec(db: &PgPool, q: &str) {
    db::raw_sql(q).execute(db).await.unwrap();
}

async fn terminate_others(db: &PgPool) {
    exec(db, "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()").await;
}

fn options(t: &TempDB, hazards: &[&str]) -> PlanOptions {
    PlanOptions { db: t.url.clone(), allow_hazards: hazards.iter().map(|h| h.to_string()).collect(), ..Default::default() }
}

fn to(mut o: PlanOptions, r: &str) -> PlanOptions {
    o.desired.to = r.into();
    o
}

fn codes(errs: &Errors) -> Vec<&str> {
    errs.iter().map(|e| e.code.as_str()).collect()
}

async fn apply_ok(p: &Project, o: PlanOptions) -> PlanResult {
    let r = p.apply(o, "test").await.unwrap();
    assert!(r.applied && r.plan.errors.is_empty(), "apply: {:?}", r.plan.errors);
    r.plan
}

async fn apply_blocked(p: &Project, o: PlanOptions, code: &str) -> PlanResult {
    let r = p.apply(o, "test").await.unwrap();
    assert!(!r.applied && codes(&r.plan.errors).contains(&code), "want {code}: {:?}", r.plan.errors);
    r.plan
}

#[tokio::test]
#[ignore]
async fn custom_node_pg14() {
    custom_node(14).await;
}

#[tokio::test]
#[ignore]
async fn custom_node_pg18() {
    custom_node(18).await;
}

async fn custom_node(v: i32) {
    let root = repo(&format!("node{v}"), &[("schema/account.sql", "CREATE TABLE account (id int);\n"), ("schema/tag.custom", &tag(ONE, ""))]);
    let p = open(&root);
    let t = temp(v).await;
    let o = || options(&t, &[HAND]);

    let blocked = apply_blocked(&p, options(&t, &[]), app::CODE_HAZARD).await;
    assert!(blocked.sql.contains(ONE), "{}", blocked.sql);
    assert_eq!(count(&t.db, "SELECT count(*) FROM pg_class WHERE relname = 'account'").await, 0, "unapproved SQL");
    apply_ok(&p, o()).await;
    assert_eq!((count(&t.db, &format!("{COMMENT}'one'")).await, count(&t.db, RECORDED).await), (1, 1), "not applied and recorded");
    let again = apply_ok(&p, options(&t, &[])).await;
    assert!(again.changes.is_empty() && again.plan.as_ref().unwrap().empty() && again.drift.is_empty(), "rerun: {:?}", again.changes);

    exec(&t.db, "COMMENT ON TABLE account IS 'by hand'").await;
    let drifted = apply_blocked(&p, o(), app::CODE_DRIFT).await;
    assert_eq!(drifted.drift[0].node, "custom:tag");
    assert!(drifted.errors[0].msg.starts_with("its check query returns something else than what rizome recorded ("), "{:?}", drifted.errors);
    let st = p.status(&t.url, "").await.unwrap();
    assert_eq!(st.drift.len(), 1);
    exec(&t.db, "COMMENT ON TABLE account IS NULL").await;
    let mut force = options(&t, &[]);
    force.force = true;
    let forced = p.plan(force).await.unwrap();
    assert!(forced.drift[0].live == "-" && forced.sql.contains(ONE) && codes(&forced.errors) == [app::CODE_HAZARD],
        "force needs approval for custom SQL: {:?}", forced.errors);
    exec(&t.db, "COMMENT ON TABLE account IS 'one'").await;

    put(&root, "schema/tag.custom", &tag(TWO, ""));
    apply_blocked(&p, o(), app::CODE_NO_REMOVE).await;
    put(&root, "schema/tag.custom", &tag(ONE, REMOVE));
    let r = apply_ok(&p, options(&t, &[])).await;
    assert!(r.plan.as_ref().unwrap().empty() && r.changes.len() == 1, "adding remove only records: {:?}", r.plan);
    put(&root, "schema/tag.custom", &tag(TWO, REMOVE));
    let r = apply_ok(&p, o()).await;
    assert_eq!(count(&t.db, &format!("{COMMENT}'two'")).await, 1);
    assert!(r.sql.find("IS NULL") < r.sql.find("'two'"), "remove then apply: {}", r.sql);

    put(&root, "schema/other.sql", "CREATE TABLE other (id int);\n");
    put(&root, "schema/bad.custom", "custom \"bad\" {\n apply = \"SELECT 1\"\n check = \"SELECT 1 WHERE false\"\n}\n");
    apply_blocked(&p, o(), postgres::CODE_CUSTOM_CHECK).await;
    put(&root, "schema/bad.custom", "custom \"bad\" {\n apply = \"SELECT pg_sleep(30)\"\n check = \"SELECT 1 WHERE false\"\n}\n");
    let short = tokio::time::timeout(Duration::from_secs(8), p.apply(o(), "test")).await;
    assert!(!matches!(short, Ok(Ok(ref r)) if r.applied), "interrupted apply reported success");
    terminate_others(&t.db).await;
    assert_eq!(count(&t.db, "SELECT count(*) FROM pg_class WHERE relname = 'other'").await, 0);
    assert_eq!(count(&t.db, "SELECT count(*) FROM rizome_migration.node_state WHERE node_id IN ('custom:bad', 'table:public.other')").await, 0,
        "a failed or interrupted apply left something behind");
    put(&root, "schema/bad.custom", "custom \"bad\" {\n apply = \"CREATE TABLE nowhere.t (a int)\"\n check = \"SELECT 1 WHERE false\"\n}\n");
    apply_blocked(&p, o(), app::CODE_APPLY_FAILED).await;
    put(&root, "schema/bad.custom", "");
    put(&root, "schema/other.sql", "");

    put(&root, "profiles/plain.profile", "profile \"plain\" {\n  revision = 1\n  nodes    = [\"table:public.account\", \"column:public.account.id\"]\n}\n");
    let mut plain = options(&t, &[]);
    plain.desired.profile = "plain".into();
    let without = p.plan(plain).await.unwrap();
    assert!(without.sql.contains("IS NULL") && codes(&without.errors).contains(&app::CODE_HAZARD), "a profile without the node removes it: {:?}", without.errors);

    bundled(&p, &root, v).await;

    put(&root, "schema/tag.custom", "");
    apply_ok(&p, o()).await;
    assert_eq!((count(&t.db, &format!("{COMMENT}'two'")).await, count(&t.db, RECORDED).await), (0, 0), "not removed");
    t.drop_db().await;
    std::fs::remove_dir_all(&root).unwrap();
}

async fn bundled(p: &Project, root: &Path, v: i32) {
    put(root, "profiles/all.profile", "profile \"all\" {\n  revision = 1\n  nodes    = [\"table:public.account\", \"column:public.account.id\", \"custom:tag\"]\n}\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "two"]);
    let ver = p.create_version("all", "1.0.0").await.unwrap();
    assert!(ver.nodes.contains_key("custom:tag"), "{ver:?}");
    let out = folder(&format!("bundle{v}"));
    let (key, public) = app::keygen(&out.join("sign").to_string_lossy()).unwrap();
    let dir = p.bundle(&app::BundleOptions { version: ver.name, key, out: out.to_string_lossy().into_owned(), ..Default::default() }).await.unwrap();
    let mut bp = open(&dir);
    bp.use_cache(&out.join("cache"));
    let other = temp(v).await;
    let mut o = options(&other, &[HAND]);
    o.desired.bundle = dir.to_string_lossy().into_owned();
    o.desired.pub_key = public;
    apply_ok(&bp, o).await;
    assert_eq!(count(&other.db, &format!("{COMMENT}'two'")).await, 1, "the bundle did not carry the custom node");
    other.drop_db().await;
    std::fs::remove_dir_all(&out).unwrap();
}

fn read(file: &Path) -> changeset::Changeset {
    let name = format!("changes/{}", file.file_name().unwrap().to_string_lossy());
    changeset::parse(&name, &std::fs::read_to_string(file).unwrap()).unwrap()
}

fn set_operation(file: &Path, node: &str, sql: &str, verify: &str) {
    let mut c = read(file);
    let (from, to) = c.node(node).map(|n| (n.base.clone(), n.new.clone())).unwrap_or_default();
    c.operation = Some(Operation { name: "convert".into(), node: node.into(), from, to, sql: sql.into(), verify: verify.into() });
    std::fs::write(file, changeset::format(&c, "test")).unwrap();
}

async fn change(p: &Project, intent: &str, reference: &str) -> app::ChangeResult {
    p.change(&app::ChangeOptions { intent: intent.into(), reference: reference.into(), ..Default::default() }).await.unwrap()
}

async fn update(p: &Project) {
    p.change(&app::ChangeOptions { update: true, ..Default::default() }).await.unwrap();
}

#[tokio::test]
#[ignore]
async fn operation_pg14() {
    operation(14).await;
}

#[tokio::test]
#[ignore]
async fn operation_pg18() {
    operation(18).await;
}

async fn operation(v: i32) {
    let root = repo(&format!("op{v}"), &[("schema/account.sql", BASE), ("schema/log.sql", "CREATE TABLE log (a int);\n")]);
    git(&root, &["switch", "-q", "-c", "feature"]);
    put(&root, "schema/account.sql", NEXT);
    let p = open(&root);
    let file = root.join(&change(&p, "age is a number", "").await.written[0]);
    let t = temp(v).await;
    apply_ok(&p, to(options(&t, &[]), "main")).await;
    exec(&t.db, "INSERT INTO account VALUES (1, 'ten'), (2, '7')").await;
    let allow = || options(&t, &[HAND]);
    let untouched = |what: &'static str| {
        let db = t.db.clone();
        async move {
            assert_eq!(count(&db, "SELECT count(*) FROM log").await, 0, "{what}");
            assert_eq!(count(&db, "SELECT count(*) FROM account WHERE age = 'ten'").await, 1, "{what}");
            if count(&db, "SELECT count(*) FROM pg_tables WHERE tablename = 'operation'").await == 1 {
                assert_eq!(count(&db, "SELECT count(*) FROM rizome_migration.operation").await, 0, "{what}");
            }
        }
    };

    set_operation(&file, NODE, CONVERT, CONVERT_OK);
    update(&p).await;
    let c = read(&file);
    let (op, n) = (c.operation.as_ref().unwrap(), c.node(NODE).unwrap());
    assert!(op.from == n.base && op.to == n.new && c.plan.is_empty() && c.cost == "one-time operation · 1 transaction", "{c:?}");
    let ver = p.verify("").await.unwrap();
    assert!(ver.errors.is_empty() && ver.operations == ["age-is-a-number"] && ver.check.warnings.is_empty(), "{:?} {:?}", ver.errors, ver.check.warnings);
    let blocked = apply_blocked(&p, options(&t, &[]), app::CODE_HAZARD).await;
    assert!(blocked.operations.len() == 1 && blocked.operations[0].status == app::OPERATION_RUN, "{:?}", blocked.operations);
    untouched("an unapproved operation").await;

    for (what, sql, verify, code) in [
        ("a failed verify", CONVERT, "SELECT count(*) = 3 FROM account", postgres::CODE_VERIFY),
        ("a writing verify", CONVERT, "DELETE FROM account RETURNING true", postgres::CODE_VERIFY),
        ("a wrong end state", "INSERT INTO log VALUES (1)", CONVERT_OK, postgres::CODE_OPERATION),
    ] {
        set_operation(&file, NODE, sql, verify);
        apply_blocked(&p, allow(), code).await;
        untouched(what).await;
    }

    set_operation(&file, NODE, &format!("{CONVERT};\nSELECT pg_sleep(30)"), CONVERT_OK);
    let short = tokio::time::timeout(Duration::from_secs(8), p.apply(allow(), "test")).await;
    assert!(!matches!(short, Ok(Ok(ref r)) if r.applied), "interrupted apply reported success");
    terminate_others(&t.db).await;
    untouched("an interrupted operation").await;

    set_operation(&file, NODE, &format!("{CONVERT};\nSELECT pg_sleep(1)"), CONVERT_OK);
    let (q, s) = (open(&root), open(&root));
    let results = tokio::join!(p.apply(allow(), "test"), q.apply(allow(), "test"), s.apply(allow(), "test"));
    for r in [results.0, results.1, results.2] {
        match r {
            Ok(r) => assert!(r.applied, "{:?}", r.plan.errors),
            Err(e) => assert_eq!(e[0].code, app::CODE_LOCKED, "{e:?}"),
        }
    }
    apply_ok(&p, allow()).await;
    assert_eq!((count(&t.db, "SELECT count(*) FROM log").await, count(&t.db, "SELECT count(*) FROM rizome_migration.operation").await,
        count(&t.db, "SELECT sum(age) FROM account").await), (1, 1, 17), "the operation did not run exactly once");

    apply_ok(&p, to(options(&t, &["all"]), "main")).await;
    let back = apply_ok(&p, options(&t, &["all"])).await;
    assert_eq!(count(&t.db, "SELECT count(*) FROM log").await, 1);
    assert!(back.operations.len() == 1 && back.operations[0].status == app::OPERATION_DONE
        && back.operations[0].reason.starts_with("it ran on this database at ") && back.operations[0].reason.ends_with("Z; it never runs twice"),
        "ran twice: {:?}", back.operations);

    let fresh = temp(v).await;
    let r = apply_ok(&p, options(&fresh, &[])).await;
    assert!(r.operations.len() == 1 && r.operations[0].status == app::OPERATION_NOT_NEEDED, "fresh: {:?}", r.operations);
    assert_eq!((count(&fresh.db, "SELECT count(*) FROM log").await, count(&fresh.db, "SELECT count(*) FROM rizome_migration.operation").await), (0, 0));

    let old = temp(v).await;
    apply_ok(&p, to(options(&old, &[]), "main")).await;
    exec(&old.db, "INSERT INTO account VALUES (1, 'ten'), (2, '7')").await;
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "convert"]);
    git(&root, &["tag", "converted"]);
    put(&root, "schema/log.sql", "CREATE TABLE log (a int, b int);\n");
    change(&p, "log b", "converted").await;
    let r = apply_blocked(&p, options(&old, &["all"]), app::CODE_OPERATION_BLOCKED).await;
    assert!(r.plan.as_ref().unwrap().empty() && r.sql.is_empty() && r.errors[0].msg.contains("other changes are pending: "), "{:?}", r.errors);
    apply_ok(&p, to(options(&old, &["all"]), "converted")).await;
    apply_ok(&p, options(&old, &["all"])).await;
    assert_eq!(count(&old.db, "SELECT count(*) FROM rizome_migration.operation").await, 1, "not run through the intermediate ref");
    for db in [t, fresh, old] {
        db.drop_db().await;
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
#[ignore]
async fn operation_partition_pg14() {
    operation_partition(14).await;
}

#[tokio::test]
#[ignore]
async fn operation_partition_pg18() {
    operation_partition(18).await;
}

async fn operation_partition(v: i32) {
    let root = repo(&format!("part{v}"), &[("schema/events.sql", "CREATE TABLE events (id int, day date NOT NULL);\n")]);
    git(&root, &["switch", "-q", "-c", "feature"]);
    put(&root, "schema/events.sql", "CREATE TABLE events (id int, day date NOT NULL) PARTITION BY RANGE (day);\nCREATE TABLE events_all PARTITION OF events DEFAULT;\n");
    let p = open(&root);
    let errs = p.change(&app::ChangeOptions { intent: "partition events".into(), ..Default::default() }).await.unwrap_err();
    assert!(errs[0].code == postgres::CODE_PARTITION_CHANGE && errs[0].fix.contains("operation block"), "{errs:?}");
    let file = root.join("changes/partition-events.change");
    set_operation(&file, "table:public.events", "ALTER TABLE events RENAME TO events_old;\nCREATE TABLE events (id int, day date NOT NULL) PARTITION BY RANGE (day);\n\
        CREATE TABLE events_all PARTITION OF events DEFAULT;\nINSERT INTO events SELECT * FROM events_old;\nDROP TABLE events_old",
        "SELECT count(*) = count(id) FROM events");
    update(&p).await;
    let ver = p.verify("").await.unwrap();
    assert!(ver.errors.is_empty() && ver.operations.len() == 1, "{:?}", ver.errors);
    let t = temp(v).await;
    apply_ok(&p, to(options(&t, &[]), "main")).await;
    exec(&t.db, "INSERT INTO events VALUES (1, '2026-01-01')").await;
    apply_ok(&p, options(&t, &[HAND])).await;
    let after = apply_ok(&p, options(&t, &[])).await;
    assert_eq!(count(&t.db, "SELECT count(*) FROM events_all").await, 1);
    assert!(after.changes.is_empty() && after.drift.is_empty(), "{:?} {:?}", after.changes, after.drift);
    t.drop_db().await;
    std::fs::remove_dir_all(&root).unwrap();
}

fn logged(server: &str, marker: &str) -> usize {
    let out = Command::new("docker").args(["logs", "--since", "15m", server]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    [out.stdout, out.stderr].iter().map(|b| String::from_utf8_lossy(b).matches(marker).count()).sum()
}

fn all_logged(markers: &[String]) -> Vec<(usize, usize)> {
    markers.iter().map(|m| (logged("rizome-scratch-14", m), logged("rizome-scratch-18", m))).collect()
}

fn refused<T>(r: Result<T, Errors>, what: &str) {
    let errs = r.err().unwrap_or_else(|| panic!("{what} was not refused"));
    assert!(errs[0].code == app::CODE_NOT_ALLOWED && errs[0].msg.starts_with("a project opened as untrusted never runs hand-written SQL"),
        "{what}: {errs:?}");
}

fn marker(name: &str) -> String {
    format!("rizome-{name}-probe-{}-{}", std::process::id(), std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos())
}

fn raise(m: &str) -> String {
    format!("DO $$ BEGIN RAISE LOG '{m}'; END $$")
}

const PROBE: &str = "CREATE FUNCTION probe(m text) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN RAISE LOG '%', m; RETURN true; END $$;\n";

#[tokio::test]
#[ignore]
async fn an_untrusted_project_never_runs_custom_sql() {
    let [apply, check, remove] = ["apply", "check", "remove"].map(marker);
    let markers = [apply.clone(), check.clone(), remove.clone()];
    let custom = format!("custom \"tag\" {{\n  uses   = [\"table:public.account\"]\n  apply  = <<SQL\n{};\n{ONE}\nSQL\n  check  = \"{TAG_CHECK} AND probe('{check}')\"\n  remove = <<SQL\n{};\nCOMMENT ON TABLE account IS NULL\nSQL\n}}\n",
        raise(&apply), raise(&remove));
    let root = repo("untrusted-node", &[("schema/account.sql", BASE), ("schema/probe.sql", PROBE), ("schema/tag.custom", &custom)]);
    let p = open(&root);
    let u = app::open_untrusted(&root).unwrap();
    let t = temp(14).await;

    refused(u.plan(options(&t, &["all"])).await, "plan");
    refused(u.apply(options(&t, &["all"]), "test").await, "apply");
    let mut force = options(&t, &["all"]);
    force.force = true;
    refused(u.plan(force).await, "force plan");
    u.check(&app::CheckOptions::default()).await.unwrap();
    assert!(u.verify("").await.unwrap().errors.is_empty());
    assert!(u.status(&t.url, "").await.unwrap().drift.is_empty());
    assert_eq!(all_logged(&markers), [(0, 0); 3], "a hand-written statement reached a database");

    apply_ok(&p, options(&t, &["all"])).await;
    let ran = all_logged(&markers);
    assert!(ran[0].0 > 0 && ran[1].0 > 0 && ran[2].0 == 0, "the probes do not show in the target log: {ran:?}");

    refused(u.status(&t.url, "").await, "status");
    refused(u.plan(options(&t, &["all"])).await, "plan with recorded SQL");
    refused(u.apply(options(&t, &["all"]), "test").await, "apply with recorded SQL");
    exec(&t.db, "COMMENT ON TABLE account IS 'by hand'").await;
    refused(u.status(&t.url, "").await, "drift");
    exec(&t.db, "COMMENT ON TABLE account IS 'one'").await;
    std::fs::remove_file(root.join("schema/tag.custom")).unwrap();
    let u = app::open_untrusted(&root).unwrap();
    refused(u.status(&t.url, "").await, "status without the file");
    refused(u.plan(options(&t, &["all"])).await, "remove plan");
    refused(u.apply(options(&t, &["all"]), "test").await, "remove apply");
    u.check(&app::CheckOptions::default()).await.unwrap();
    u.verify("").await.unwrap();
    assert_eq!(all_logged(&markers), ran, "recorded SQL ran for an untrusted project");
    assert_eq!(count(&t.db, RECORDED).await, 1);

    apply_ok(&p, options(&t, &["all"])).await;
    assert!(logged("rizome-scratch-14", &remove) > 0);
    apply_ok(&u, options(&t, &["all"])).await;
    t.drop_db().await;
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
#[ignore]
async fn an_untrusted_project_never_runs_an_operation() {
    let [sql, verify] = ["operation", "verify"].map(marker);
    let markers = [sql.clone(), verify.clone()];
    let root = repo("untrusted-op", &[("schema/account.sql", BASE), ("schema/log.sql", "CREATE TABLE log (a int);\n"), ("schema/probe.sql", PROBE)]);
    git(&root, &["switch", "-q", "-c", "feature"]);
    put(&root, "schema/account.sql", NEXT);
    let p = open(&root);
    let file = root.join(&change(&p, "age is a number", "").await.written[0]);
    set_operation(&file, NODE, &format!("{};\n{CONVERT}", raise(&sql)), &format!("SELECT probe('{verify}')"));
    let u = app::open_untrusted(&root).unwrap();
    let t = temp(14).await;
    apply_ok(&u, to(options(&t, &["all"]), "main")).await;
    exec(&t.db, "INSERT INTO account VALUES (1, 'ten'), (2, '7')").await;

    update(&u).await;
    u.check(&app::CheckOptions::default()).await.unwrap();
    let v = u.verify("").await.unwrap();
    assert!(codes(&v.errors) == [app::CODE_NOT_ALLOWED] && v.operations.is_empty(), "{:?}", v.errors);
    u.status(&t.url, "").await.unwrap();
    refused(u.plan(options(&t, &["all"])).await, "plan");
    refused(u.apply(options(&t, &["all"]), "test").await, "apply");
    let fresh = temp(14).await;
    apply_ok(&u, options(&fresh, &["all"])).await;
    assert_eq!(all_logged(&markers), [(0, 0); 2], "a hand-written statement reached a database");

    let v = p.verify("").await.unwrap();
    assert!(v.errors.is_empty() && v.operations == ["age-is-a-number"], "{:?}", v.errors);
    let ran = all_logged(&markers);
    assert!(ran[0].1 > 0 && ran[1].1 > 0 && ran[0].0 == 0, "the probes do not show in the scratch log: {ran:?}");
    apply_ok(&p, options(&t, &["all"])).await;
    let ran = all_logged(&markers);
    assert!(ran[0].0 > 0 && ran[1].0 > 0, "the probes do not show in the target log: {ran:?}");
    t.drop_db().await;
    fresh.drop_db().await;
    std::fs::remove_dir_all(&root).unwrap();
}
