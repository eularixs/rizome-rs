//! The changeset override block. The ignored tests need real Postgres (the
//! shared scratch containers):
//!   cargo test --test override -- --ignored --test-threads=1

use rizome::app::{self, PlanOptions, PlanResult, Project};
use rizome::changeset::{self, Override};
use rizome::db::{self, PgPool};
use rizome::postgres::{self, TempDB, CODE_OVERRIDE};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

const HAND: &str = "HAND_WRITTEN_SQL";
const BASE: &str = "CREATE TABLE account (id int, age text);\n";
const NEXT: &str = "CREATE TABLE account (id int, age int);\n";
const RIGHT: &str = "ALTER TABLE account ALTER COLUMN age TYPE int USING CASE WHEN age = 'ten' THEN 10 ELSE age::int END;";

#[test]
fn statements() {
    let got = postgres::override_statements("-- backfill first
UPDATE t SET note = 'commit; rollback; concurrently';
DO $$ BEGIN PERFORM 1; END $$;
CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT CASE WHEN true THEN 1 END; END;
SET LOCAL lock_timeout = '1s';
").unwrap();
    assert!(got.len() == 4 && got[0].starts_with("UPDATE t") && got[2].ends_with("END"), "{got:?}");
    for bad in [
        "BEGIN; SELECT 1", "SELECT 1; COMMIT", "/* x */ end", "ROLLBACK", "abort", "SAVEPOINT a", "release savepoint a",
        "start transaction", "prepare transaction 'x'", "SET TRANSACTION READ ONLY", "set session characteristics as transaction read write",
        "CREATE INDEX CONCURRENTLY i ON t (a)", "DROP INDEX concurrently i", "", "-- nothing", "SELECT 'open",
    ] {
        assert!(postgres::override_statements(bad).is_err(), "{bad:?} accepted");
    }
    assert_eq!(postgres::override_statements("SELECT 1;\ncommit").unwrap_err(),
        "line 2: transaction control (COMMIT) is not allowed; hand-written SQL runs in one transaction");
}

#[test]
fn file_round_trip() {
    let mut c = changeset::Changeset { slug: "a".into(), intent: "x".into(), ..Default::default() };
    c.override_ = Some(Override { sql: "SELECT '${x} %{y}';\nSQL\nSELECT 2;\n".into() });
    let text = changeset::format(&c, "test");
    assert!(text.contains("# Hand-edited:  intent and the override block only. Everything else") && text.contains("sql = <<SQL_\n")
        && text.contains("$${x} %%{y}"), "{text}");
    let back = changeset::parse("changes/a.change", &text).unwrap();
    assert_eq!(back.override_.as_ref().unwrap().sql, c.override_.as_ref().unwrap().sql);
    assert_eq!(changeset::format(&back, "test"), text);
    let indented = changeset::parse("changes/a.change", "changeset \"a\" {\n  intent = \"x\"\n  override {\n    sql = <<-SQL\n      SELECT 1;\n    SQL\n  }\n}\n").unwrap();
    assert_eq!(indented.override_.unwrap().sql, "SELECT 1;\n");
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rizome-override-{name}-{}", std::process::id()));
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

async fn change(dir: &Path) -> PathBuf {
    put(dir, "schema/account.sql", NEXT);
    let p = app::open(dir, false).unwrap();
    let ch = p.change(&app::ChangeOptions { intent: "age is a number".into(), ..Default::default() }).await.unwrap();
    assert_eq!(ch.written.len(), 1);
    dir.join(&ch.written[0])
}

async fn project(name: &str) -> (Project, PathBuf) {
    let dir = repo(name, &[("schema/account.sql", BASE)]);
    git(&dir, &["switch", "-q", "-c", "feature"]);
    let file = change(&dir).await;
    (app::open(&dir, false).unwrap(), file)
}

fn read(file: &Path) -> changeset::Changeset {
    let name = format!("changes/{}", file.file_name().unwrap().to_string_lossy());
    changeset::parse(&name, &std::fs::read_to_string(file).unwrap()).unwrap()
}

fn set_override(file: &Path, sql: &str) {
    let mut c = read(file);
    c.override_ = Some(Override { sql: sql.into() });
    std::fs::write(file, changeset::format(&c, "test")).unwrap();
}

async fn temp() -> TempDB {
    postgres::start_scratch("", 14).await.unwrap().create().await.unwrap()
}

async fn count(db: &PgPool, q: &str) -> i64 {
    db::query_scalar(q).fetch_one(db).await.unwrap()
}

async fn exec(db: &PgPool, q: &str) {
    db::raw_sql(q).execute(db).await.unwrap();
}

fn options(t: &TempDB, hazards: &[&str]) -> PlanOptions {
    PlanOptions { db: t.url.clone(), allow_hazards: hazards.iter().map(|h| h.to_string()).collect(), ..Default::default() }
}

async fn base_target(p: &Project) -> TempDB {
    let t = temp().await;
    let mut o = options(&t, &[]);
    o.desired.to = "main".into();
    let r = p.apply(o, "test").await.unwrap();
    assert!(r.applied, "{:?}", r.plan.errors);
    exec(&t.db, "INSERT INTO account VALUES (1, 'ten'), (2, '7')").await;
    t
}

fn hand_written(r: &PlanResult) -> bool {
    r.plan.as_ref().is_some_and(|p| p.hazards.iter().any(|h| h.typ == HAND))
}

fn other_hazards(r: &PlanResult) -> Vec<String> {
    r.plan.as_ref().unwrap().hazards.iter().map(|h| h.typ.clone()).filter(|t| t != HAND).collect()
}

#[tokio::test]
#[ignore]
async fn applies_the_override() {
    let (p, file) = project("apply").await;
    set_override(&file, &format!("    UPDATE account SET age = '10' WHERE age = 'ten';\n{RIGHT}\nCOMMENT ON TABLE account IS 'a ${{x}} %{{y}}'"));

    p.change(&app::ChangeOptions { update: true, ..Default::default() }).await.unwrap();
    let sql = read(&file).override_.expect("change --update lost the override").sql;
    assert!(sql.contains(RIGHT) && sql.contains("${x} %{y}"), "{sql}");
    let v = p.verify("").await.unwrap();
    assert!(v.errors.is_empty() && v.overrides == ["age-is-a-number"], "{:?}", v.errors);
    assert_eq!(serde_json::to_value(&v).unwrap()["overrides_verified"], serde_json::json!(["age-is-a-number"]));

    let t = base_target(&p).await;
    let pr = p.plan(options(&t, &["all"])).await.unwrap();
    assert!(pr.errors.is_empty() && pr.overrides.len() == 1 && pr.overrides[0].used && pr.sql.contains("UPDATE account") && hand_written(&pr),
        "{:?}", pr.errors);
    let v = serde_json::to_value(&pr).unwrap();
    assert_eq!(v["overrides"], serde_json::json!([{"changeset": "age-is-a-number", "used": true}]));
    assert_eq!(v["plan"]["steps"][0]["hazards"], serde_json::json!([HAND]));
    assert_eq!(v["plan"]["hazards"].as_array().unwrap().iter().find(|h| h["type"] == HAND).unwrap()["message"],
        "rizome compares only the schema, so data the override of age-is-a-number changes or deletes is not checked");

    let blocked = p.apply(options(&t, &[]), "test").await.unwrap();
    assert!(!blocked.applied && blocked.plan.errors[0].code == app::CODE_HAZARD, "{:?}", blocked.plan.errors);
    let res = p.apply(options(&t, &["all"]), "test").await.unwrap();
    assert!(res.applied && res.plan.errors.is_empty(), "{:?}", res.plan.errors);
    assert_eq!(count(&t.db, "SELECT sum(age)::bigint FROM account").await, 17, "the override did not run");
    assert_eq!(count(&t.db, "SELECT count(*) FROM rizome_migration.audit WHERE plan LIKE '%UPDATE account%'").await, 1);
    let st = p.status(&t.url, "age-is-a-number").await.unwrap();
    let st = serde_json::to_value(&st).unwrap();
    assert!(st["drift"].as_array().is_none_or(|v| v.is_empty()) && st["pending"].as_array().is_none_or(|v| v.is_empty())
        && st["changeset"]["applied"] == true, "{st}");
    t.drop_db().await;
    std::fs::remove_dir_all(&p.dir).unwrap();
}

#[tokio::test]
#[ignore]
async fn a_wrong_override_changes_nothing() {
    let (p, file) = project("refused").await;
    let t = base_target(&p).await;
    let o = || options(&t, &["all"]);
    let hashes = || async { serde_json::to_string(&p.hashes(&t.url).await.unwrap()).unwrap() };
    let before = hashes().await;
    for (name, sql, verify, apply) in [
        ("different type", "ALTER TABLE account ALTER COLUMN age TYPE bigint USING 0".to_string(), CODE_OVERRIDE, CODE_OVERRIDE),
        ("extra object", format!("{RIGHT}\nCREATE TABLE extra (id int);"), CODE_OVERRIDE, CODE_OVERRIDE),
        ("half way", format!("UPDATE account SET age = '1';\nSELECT 1/0;\n{RIGHT}"), CODE_OVERRIDE, app::CODE_APPLY_FAILED),
        ("commit", format!("{RIGHT}\nCOMMIT;"), CODE_OVERRIDE, CODE_OVERRIDE),
        ("two in one", "DO $$ BEGIN COMMIT; END $$;".to_string(), CODE_OVERRIDE, app::CODE_APPLY_FAILED),
    ] {
        set_override(&file, &sql);
        let v = p.verify("").await.unwrap();
        assert!(!v.errors.is_empty() && v.errors[0].code == verify && v.overrides.is_empty(), "{name}: {:?}", v.errors);
        assert_eq!(v.errors[0].pos.file, "changes/age-is-a-number.change", "{name}");
        let r = p.apply(o(), "test").await.unwrap();
        assert!(!r.applied && !r.plan.errors.is_empty() && r.plan.errors[0].code == apply, "{name}: {:?}", r.plan.errors);
        if apply == app::CODE_APPLY_FAILED {
            assert!(r.plan.errors[0].msg.ends_with(" (nothing was changed: the transaction rolled back)"), "{}", r.plan.errors[0].msg);
        }
        assert_eq!(hashes().await, before, "{name}");
        assert_eq!(count(&t.db, "SELECT count(*) FROM information_schema.columns WHERE table_name = 'account' AND data_type = 'text'").await, 1, "{name}");
        assert_eq!(count(&t.db, "SELECT count(*) FROM account WHERE age = 'ten'").await, 1, "{name}");
        assert_eq!(count(&t.db, "SELECT count(*) FROM pg_tables WHERE tablename = 'extra'").await, 0, "{name}");
    }

    set_override(&file, RIGHT);
    exec(&t.db, "UPDATE rizome_migration.node_state SET hash = 'other' WHERE node_id = 'column:public.account.age'").await;
    let pr = p.plan(o()).await.unwrap();
    assert!(pr.overrides.len() == 1 && !pr.overrides[0].used && pr.overrides[0].reason.contains("not at the base")
        && !pr.sql.contains("CASE WHEN") && !hand_written(&pr), "{:?}", pr.overrides);
    exec(&t.db, "UPDATE account SET age = '10' WHERE age = 'ten'").await;
    let res = p.apply(o(), "test").await.unwrap();
    assert!(res.applied && res.plan.overrides.len() == 1 && !res.plan.overrides[0].used && !res.plan.sql.contains("CASE WHEN"),
        "{:?}", res.plan.errors);
    t.drop_db().await;
    std::fs::remove_dir_all(&p.dir).unwrap();
}

#[tokio::test]
#[ignore]
async fn deleting_data_needs_approval() {
    let (p, file) = project("delete").await;
    let t = base_target(&p).await;
    set_override(&file, &format!("DELETE FROM account;\n{RIGHT}"));

    let v = p.verify("").await.unwrap();
    assert!(v.errors.is_empty() && v.overrides == ["age-is-a-number"], "verify needs no approval: {:?}", v.errors);
    let pr = p.plan(options(&t, &[])).await.unwrap();
    assert!(hand_written(&pr));
    let mut o = options(&t, &[]);
    o.allow_hazards = other_hazards(&pr);
    let res = p.apply(o.clone(), "test").await.unwrap();
    assert!(!res.applied && res.plan.errors.len() == 1 && res.plan.errors[0].code == app::CODE_HAZARD
        && res.plan.errors[0].msg.starts_with(&format!("{HAND}: ")), "{:?}", res.plan.errors);
    assert_eq!(count(&t.db, "SELECT count(*) FROM account").await, 2, "rows were deleted without approval");
    o.allow_hazards.push(HAND.into());
    let res = p.apply(o, "test").await.unwrap();
    assert!(res.applied && res.plan.errors.is_empty(), "{:?}", res.plan.errors);
    assert_eq!(count(&t.db, "SELECT count(*) FROM account").await, 0);
    t.drop_db().await;
    std::fs::remove_dir_all(&p.dir).unwrap();
}

fn logged(server: &str, marker: &str) -> usize {
    let out = Command::new("docker").args(["logs", "--since", "15m", server]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    [out.stdout, out.stderr].iter().map(|b| String::from_utf8_lossy(b).matches(marker).count()).sum()
}

#[tokio::test]
#[ignore]
async fn an_untrusted_project_never_runs_the_override() {
    let (p, file) = project("untrusted").await;
    let t = base_target(&p).await;
    let marker = format!("rizome-override-probe-{}-{}", std::process::id(), std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos());
    set_override(&file, &format!("DO $$ BEGIN RAISE LOG '{marker}'; END $$;\nDELETE FROM account;\n{RIGHT}"));
    let u = app::open_untrusted(&p.dir).unwrap();
    let reason = "a project opened as untrusted never runs hand-written SQL";

    let v = u.verify("").await.unwrap();
    assert!(v.errors.is_empty() && v.overrides.is_empty(), "{:?}", v.errors);
    let pr = u.plan(options(&t, &["all"])).await.unwrap();
    assert!(pr.overrides.len() == 1 && !pr.overrides[0].used && pr.overrides[0].reason == reason, "{:?}", pr.overrides);
    assert!(!pr.sql.contains(&marker) && !pr.sql.contains("DELETE FROM") && !hand_written(&pr), "{}", pr.sql);
    let failed = u.apply(options(&t, &["all"]), "test").await.unwrap();
    assert!(!failed.applied && failed.plan.errors[0].code == app::CODE_APPLY_FAILED, "{:?}", failed.plan.errors);
    exec(&t.db, "UPDATE account SET age = '10' WHERE age = 'ten'").await;
    let res = u.apply(options(&t, &["all"]), "test").await.unwrap();
    assert!(res.applied && !res.plan.overrides[0].used && !res.plan.sql.contains(&marker), "{:?}", res.plan.errors);
    assert_eq!(count(&t.db, "SELECT count(*) FROM account").await, 2);
    let (target, scratch) = ("rizome-scratch-14", "rizome-scratch-18");
    assert_eq!((logged(target, &marker), logged(scratch, &marker)), (0, 0), "a hand-written statement reached a database");

    let v = p.verify("").await.unwrap();
    assert!(v.errors.is_empty() && v.overrides == ["age-is-a-number"], "{:?}", v.errors);
    assert!(logged(scratch, &marker) > 0, "the probe does not show in the scratch log");
    assert_eq!(logged(target, &marker), 0);
    let trusted = base_target(&p).await;
    let res = p.apply(options(&trusted, &["all"]), "test").await.unwrap();
    assert!(res.applied, "{:?}", res.plan.errors);
    assert!(logged(target, &marker) > 0, "the probe does not show in the target log");
    trusted.drop_db().await;
    t.drop_db().await;
    std::fs::remove_dir_all(&p.dir).unwrap();
}

#[tokio::test]
#[ignore]
async fn product_install_needs_approval() {
    let dir = repo("product", &[("schema/account.sql", BASE), ("profiles/main.profile", "profile \"main\" {\n  revision = 1\n  nodes = [\"*\"]\n}\n")]);
    let out = folder("product-release");
    let billing = temp().await;
    let (key, public) = app::keygen(&out.join("k").to_string_lossy()).unwrap();
    let release = |name: &'static str, version: &'static str| {
        let (dir, out, key) = (&dir, &out, key.clone());
        async move {
            let p = app::open(dir, false).unwrap();
            p.create_version("main", version).await.unwrap();
            let bundle = out.join("bundles").join(name);
            p.bundle(&app::BundleOptions { version: format!("main/{version}"), out: bundle.to_string_lossy().into_owned(), key, ..Default::default() })
                .await.unwrap();
            put(out, &format!("products/shop/{name}.hcl"), &format!(
                "product \"shop\" {{\n  release = \"{name}\"\n\n  database \"billing\" {{\n    bundle  = \"../../bundles/{name}/main-{version}.bundle\"\n    version = \"main/{version}\"\n  }}\n}}\n"));
        }
    };
    release("one", "1.0.0").await;
    git(&dir, &["switch", "-q", "-c", "feature"]);
    let file = change(&dir).await;
    set_override(&file, &format!("DELETE FROM account;\n{RIGHT}"));
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "age"]);
    release("two", "1.1.0").await;

    let install = |name: &str, hazards: &[String]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rizome"));
        c.arg("-C").arg(&out).args(["--json", "product", "install", &format!("shop/{name}"), "--pubkey", &public, "--db", &format!("billing={}", billing.url)]);
        if !hazards.is_empty() {
            c.args(["--allow-hazards", &hazards.join(",")]);
        }
        serde_json::from_slice::<Value>(&c.output().unwrap().stdout).unwrap()
    };
    let v = install("one", &[]);
    assert_eq!(v["result"]["installed"], true, "{v}");
    exec(&billing.db, "INSERT INTO account VALUES (1, 'ten'), (2, '7')").await;

    let v = install("two", &[]);
    let hazards = v["result"]["databases"][0]["check"]["plan"]["hazards"].as_array().unwrap_or_else(|| panic!("{v}")).clone();
    let types: Vec<String> = hazards.iter().map(|h| h["type"].as_str().unwrap().to_string()).collect();
    assert!(v["result"]["installed"] == false && types.iter().any(|h| h == HAND), "{v}");
    let others: Vec<String> = types.into_iter().filter(|h| h != HAND).collect();
    let v = install("two", &others);
    let errors = v["errors"].as_array().unwrap();
    assert!(v["result"]["installed"] == false && errors.len() == 1 && errors[0]["message"].as_str().unwrap().contains(HAND), "{v}");
    assert_eq!(count(&billing.db, "SELECT count(*) FROM account").await, 2, "rows were deleted without approval");
    let v = install("two", &["all".into()]);
    assert_eq!(v["result"]["installed"], true, "{v}");
    assert_eq!(count(&billing.db, "SELECT count(*) FROM account").await, 0);
    billing.drop_db().await;
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&out).unwrap();
}
