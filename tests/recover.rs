use rizome::app::{self, ApplyResult, PlanOptions, Project};
use rizome::db::{self, PgPool};
use rizome::postgres::{self, TempDB};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const TABLE: &str = "CREATE TABLE account (id int, email text);\n";
const ON_EMAIL: &str = "-- @rizome:online\nCREATE INDEX account_email_idx ON account (email);\n";
const ON_BOTH: &str = "-- @rizome:online\nCREATE INDEX account_email_idx ON account (email, id);\n";
const VALID: &str = "pg_index WHERE indexrelid = to_regclass('account_email_idx') AND indisvalid";
const INVALID: &str = "pg_index WHERE indexrelid = to_regclass('account_email_idx') AND NOT indisvalid";
const RECORDED: &str = "rizome_migration.node_state WHERE node_id = 'index:public.account_email_idx'";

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

fn repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rizome-recover-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
    put(&dir, "schema/account.sql", TABLE);
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "base"]);
    dir
}

async fn temp(major: i32) -> TempDB {
    postgres::start_scratch("", major).await.unwrap().create().await.unwrap()
}

fn options(t: &TempDB) -> PlanOptions {
    PlanOptions { db: t.url.clone(), allow_hazards: vec!["all".into()], ..Default::default() }
}

async fn count(db: &PgPool, from: &str) -> i64 {
    db::query_scalar(&format!("SELECT count(*) FROM {from}")).fetch_one(db).await.unwrap()
}

async fn exec(db: &PgPool, sql: &str) {
    db::raw_sql(sql).execute(db).await.unwrap();
}

async fn apply_ok(p: &Project, t: &TempDB) -> ApplyResult {
    let r = p.apply(options(t), "test").await.unwrap();
    assert!(r.applied && r.plan.errors.is_empty(), "{:?}\n{}", r.plan.errors, r.plan.sql);
    r
}

async fn apply_drift(p: &Project, t: &TempDB) {
    let r = p.apply(options(t), "test").await.unwrap();
    assert!(!r.applied && r.plan.errors.iter().any(|e| e.code == app::CODE_DRIFT), "{:?}\n{}", r.plan.errors, r.plan.sql);
}

async fn kill_during_build(p: &Project, t: &TempDB) {
    let mut holder = t.db.acquire().await.unwrap();
    db::raw_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").execute(&mut *holder).await.unwrap();
    db::raw_sql("SELECT 1").execute(&mut *holder).await.unwrap();
    let apply = p.apply(options(t), "test");
    let kill = async {
        for _ in 0..1200 {
            let killed: i64 = db::query_scalar("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity
                WHERE datname = current_database() AND query LIKE 'CREATE INDEX CONCURRENTLY%' AND wait_event_type = 'Lock'")
                .fetch_one(&t.db).await.unwrap();
            if killed == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the index build never waited");
    };
    tokio::pin!(apply, kill);
    tokio::select! {
        r = &mut apply => panic!("apply ended before the kill: {:?}", r.map(|r| r.plan.errors)),
        _ = &mut kill => {}
    }
    assert!(!matches!(apply.await, Ok(r) if r.applied), "killed apply reported success");
    db::raw_sql("ROLLBACK").execute(&mut *holder).await.unwrap();
}

async fn recovers(p: &Project, t: &TempDB, step: &str, columns: i64) {
    let r = apply_ok(p, t).await;
    assert!(count(&t.db, VALID).await == 1 && count(&t.db, INVALID).await == 0 && count(&t.db, RECORDED).await == 1,
        "{step}: not rebuilt: {}", r.plan.sql);
    let n: i64 = db::query_scalar("SELECT indnkeyatts::bigint FROM pg_index WHERE indexrelid = 'account_email_idx'::regclass")
        .fetch_one(&t.db).await.unwrap();
    assert_eq!(n, columns, "{step}: columns");
    let again = apply_ok(p, t).await;
    assert!(again.plan.changes.is_empty() && again.plan.plan.as_ref().unwrap().empty() && again.plan.drift.is_empty(),
        "{step}: rerun: {}", again.plan.sql);
}

#[tokio::test]
#[ignore]
async fn killed_online_index_recovers() {
    for major in majors() {
        let dir = repo(&format!("killed-{major}"));
        let p = app::open(&dir, false).unwrap();
        let t = temp(major).await;
        apply_ok(&p, &t).await;

        put(&dir, "schema/index.sql", ON_EMAIL);
        kill_during_build(&p, &t).await;
        assert_eq!(count(&t.db, INVALID).await, 1, "no invalid index left behind");
        let r = p.plan(options(&t)).await.unwrap();
        assert!(r.errors.is_empty() && count(&t.db, INVALID).await == 1, "plan must report a rebuild and touch nothing: {:?}", r.errors);
        assert!(r.sql.starts_with("-- step 1 of ") && r.sql.contains(" · outside transaction (invalid index of an interrupted apply)\n\
            DROP INDEX CONCURRENTLY IF EXISTS account_email_idx;\n"), "{}", r.sql);
        let cost = &r.plan.as_ref().unwrap().cost;
        assert!(cost.starts_with("1 invalid index(es) dropped first"), "{cost}");
        recovers(&p, &t, "new index", 1).await;

        put(&dir, "schema/index.sql", ON_BOTH);
        kill_during_build(&p, &t).await;
        recovers(&p, &t, "rebuilt index", 2).await;

        put(&dir, "schema/index.sql", ON_EMAIL);
        kill_during_build(&p, &t).await;
        exec(&t.db, "DROP INDEX account_email_idx").await;
        recovers(&p, &t, "build never started", 1).await;

        put(&dir, "schema/index.sql", ON_BOTH);
        kill_during_build(&p, &t).await;
        exec(&t.db, "DROP INDEX account_email_idx").await;
        exec(&t.db, "CREATE INDEX account_email_idx ON account (email, id)").await;
        recovers(&p, &t, "build finished, never recorded", 2).await;

        put(&dir, "schema/index.sql", ON_EMAIL);
        kill_during_build(&p, &t).await;
        put(&dir, "schema/index.sql", "");
        apply_ok(&p, &t).await;
        assert_eq!(count(&t.db, "pg_class WHERE relname = 'account_email_idx'").await, 0, "the invalid index of a removed file stays");

        exec(&t.db, "CREATE INDEX byhand ON account (id)").await;
        apply_drift(&p, &t).await;
        t.drop_db().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[tokio::test]
#[ignore]
async fn an_invalid_index_rizome_was_not_building_is_left_alone() {
    const NOTE: &str = "CREATE FUNCTION note() RETURNS text LANGUAGE sql AS $$\nSELECT 'x;\nCREATE INDEX CONCURRENTLY byhand ON account (id);\n'\n$$;\n";
    const BYHAND: &str = "pg_index WHERE indexrelid = to_regclass('byhand') AND NOT indisvalid";
    for major in majors() {
        let dir = repo(&format!("byhand-{major}"));
        let t = temp(major).await;
        put(&dir, "schema/note.sql", NOTE);
        let p = app::open_untrusted(&dir).unwrap();
        let r = apply_ok(&p, &t).await;
        assert!(r.plan.sql.contains("\nCREATE INDEX CONCURRENTLY byhand"), "{}", r.plan.sql);

        exec(&t.db, "INSERT INTO account (id) VALUES (1), (1)").await;
        assert!(db::raw_sql("CREATE UNIQUE INDEX CONCURRENTLY byhand ON account (id)").execute(&t.db).await.is_err());
        assert_eq!(count(&t.db, BYHAND).await, 1);
        apply_drift(&p, &t).await;
        assert_eq!(count(&t.db, BYHAND).await, 1, "rizome dropped an index it was not building");
        t.drop_db().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
