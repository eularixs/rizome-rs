//! rizome product install through the command line. The ignored tests need
//! real Postgres (the shared scratch containers):
//!   cargo test --test product -- --ignored
//! With RIZOME_GO_BIN set to a Go rizome binary, the successful run also
//! compares the text output of both.

use rizome::app;
use rizome::db;
use rizome::postgres::{self, TempDB};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

const RIZOME: &str = env!("CARGO_BIN_EXE_rizome");

const RELEASE: &str = r#"product "clinic-pro" {
  release = "2026.11"

  database "billing" {
    bundle  = "../../bundles/billing/main-1.0.0.bundle"
    version = "main/1.0.0"
  }

  database "identity" {
    bundle  = "../../bundles/identity/main-1.0.0.bundle"
    version = "main/1.0.0"
  }
}
"#;

const FILE: &str = "products/clinic-pro/2026.11.hcl";

const IDENTITY: &str = "CREATE TABLE account (id int);\n-- @rizome:assert SELECT NOT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'blocked')\n--   | identity is not ready\nCREATE VIEW account_view AS SELECT id FROM account;\n";

const STATE_SCHEMAS: &str = "pg_namespace WHERE nspname = 'rizome_migration'";
const AUDITS: &str = "rizome_migration.audit";

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rizome-product-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn put(dir: &Path, name: &str, text: &str) {
    let f = dir.join(name);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, text).unwrap();
}

fn command(bin: &str, dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(bin);
    c.arg("-C").arg(dir).args(["product", "install"]).args(args).env_remove("RIZOME_SIGNING_PUBKEY")
        .stdout(Stdio::piped()).stderr(Stdio::piped());
    c
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn json(out: &Output) -> (i32, Value) {
    let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(out)));
    (out.status.code().unwrap(), v)
}

fn run(dir: &Path, args: &[&str]) -> (i32, Value) {
    let mut all = vec!["--json"];
    all.extend(args);
    json(&command(RIZOME, dir, &all).output().unwrap())
}

fn refused(dir: &Path, args: &[&str], code: &str, message: &str) {
    let (exit, v) = run(dir, args);
    let all = v.to_string();
    assert!(exit == 2 && v["command"] == "product install" && v.get("result").is_none() && v["errors"][0]["code"] == code
        && v["errors"][0]["message"].as_str().unwrap().contains(message) && !all.contains("hunter2"), "{args:?}: exit {exit} {all}");
}

#[test]
fn refusals_that_need_no_database() {
    let dir = folder("offline");
    put(&dir, FILE, RELEASE);
    let manifest = |name: &str, version: &str| {
        put(&dir, &format!("bundles/{name}/main-1.0.0.bundle/manifest.json"), &format!(
            r#"{{"version":"{version}","snapshot":"s","profile":"main","profile_revision":1,"rizome_version":"x","postgres":"18","files":{{}}}}"#));
    };
    let secret = "postgres://u:hunter2@127.0.0.1:1/x";
    let billing = format!("billing={secret}");
    let identity = format!("identity={secret}2");
    let both = ["clinic-pro/2026.11", "--db", &billing, "--db", &identity, "--insecure-skip-signature"];
    let with = |second: &'static str| ["clinic-pro/2026.11", "--db", &billing, "--db", second, "--insecure-skip-signature"].map(String::from);
    let check = |args: &[String], code: &str, message: &str| refused(&dir, &args.iter().map(String::as_str).collect::<Vec<_>>(), code, message);

    refused(&dir, &[FILE, "--db", &billing], "SIGNING_KEY_MISSING", "needs --pubkey");
    refused(&dir, &["clinic-pro/2", "--insecure-skip-signature"], "FILE_INVALID", "products/clinic-pro/2.hcl");
    refused(&dir, &["nothing.hcl", "--insecure-skip-signature"], "FILE_INVALID", "no product release file nothing.hcl");
    refused(&dir, &["clinic-pro/2026.11", "--db", &billing, "--insecure-skip-signature"], "BAD_INPUT", "no --db for database identity");
    refused(&dir, &["clinic-pro/2026.11", "--db", &billing, "--db", &identity, "--db", "ledger=postgres://h/x", "--insecure-skip-signature"],
        "UNKNOWN_TARGET", "the release has no database ledger");
    refused(&dir, &["clinic-pro/2026.11", "--db", &billing, "--db", &billing, "--insecure-skip-signature"], "BAD_INPUT", "--db billing is given twice");
    check(&with("identity=password=hunter2"), "BAD_INPUT", "needs a postgres:// URL");
    check(&with("postgres://u:hunter2@localhost/x?sslmode=disable"), "BAD_INPUT", "--db number 2 is not <database>=<url>");
    check(&with("identity=postgres://u:hunter2@127.0.0.1:1/x"), "BAD_INPUT", "point to the same database");
    check(&with("identity=postgres://u:hunter2@127.0.0.1:nope/x"), "BAD_INPUT", "does not parse");
    refused(&dir, &both, "BAD_SIGNATURE", "billing: bundle has no manifest.json");

    manifest("billing", "main/1.0.1");
    manifest("identity", "main/1.0.0");
    refused(&dir, &both, "VERSION_MISMATCH", "billing: the release pins main/1.0.0 but the bundle ../../bundles/billing/main-1.0.0.bundle is main/1.0.1");
    manifest("billing", "main/1.0.0");
    refused(&dir, &both, "BAD_SIGNATURE", "billing: bundle has no rizome.hcl");

    put(&dir, "products/clinic-pro/2026.12.hcl", RELEASE);
    refused(&dir, &["clinic-pro/2026.12", "--insecure-skip-signature"], "FILE_INVALID", "the file declares clinic-pro/2026.11, not clinic-pro/2026.12");
    for (file, message) in [
        ("", "want exactly one product block"),
        ("product \"p\" { release = \"1\" }", "needs a name, a release and at least one database"),
        ("product \"p\" {\n release = \"1\"\n owner = \"x\"\n}", "owner"),
        ("product \"p\" {\n release = \"1\"\n database \"a b\" {\n  bundle = \"b\"\n  version = \"v\"\n }\n}", "database names must be unique"),
        ("product \"p\" {\n release = \"1\"\n database \"a\" {\n  bundle = \"\"\n  version = \"v\"\n }\n}", "database a needs a bundle and a version"),
    ] {
        put(&dir, "bad.hcl", file);
        refused(&dir, &["bad.hcl", "--insecure-skip-signature"], "FILE_INVALID", message);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn help_lists_the_repeatable_db_flag() {
    let out = Command::new(RIZOME).args(["product", "install", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("rizome product install <file|product/release> --db <database>=<url> ... [flags]"), "{help}");
    assert!(help.contains("--db stringArray"), "{help}");
}

struct Fixture {
    dir: PathBuf,
    public_key: String,
    billing: TempDB,
    identity: TempDB,
}

async fn database(major: i32) -> TempDB {
    postgres::start_scratch("", major).await.unwrap().create().await.unwrap()
}

async fn fixture(name: &str) -> Fixture {
    let dir = folder(name);
    let (key, public_key) = app::keygen(&dir.join("k").to_string_lossy()).unwrap();
    for (service, schema) in [("billing", "CREATE TABLE invoice (id int);\n"), ("identity", IDENTITY)] {
        let project = dir.join(service);
        std::fs::create_dir_all(&project).unwrap();
        app::init(&app::InitOptions { dir: project.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
        put(&project, "profiles/main.profile", "profile \"main\" {\n  revision = 1\n  nodes = [\"*\"]\n}\n");
        put(&project, "schema/t.sql", schema);
        let p = app::open(&project, false).unwrap();
        p.create_version("main", "1.0.0").await.unwrap();
        p.bundle(&app::BundleOptions { version: "main/1.0.0".into(), out: dir.join("bundles").join(service).to_string_lossy().into_owned(), key: key.clone(), ..Default::default() })
            .await.unwrap();
    }
    put(&dir, FILE, RELEASE);
    Fixture { dir, public_key, billing: database(14).await, identity: database(18).await }
}

impl Fixture {
    fn args(&self, release: &str) -> Vec<String> {
        vec![release.into(), "--pubkey".into(), self.public_key.clone(),
            "--db".into(), format!("billing={}", self.billing.url), "--db".into(), format!("identity={}", self.identity.url)]
    }

    fn command(&self, bin: &str, flags: &[&str], args: &[String]) -> Command {
        let mut all: Vec<&str> = flags.to_vec();
        all.extend(args.iter().map(String::as_str));
        let mut c = command(bin, &self.dir, &all);
        let home = std::env::var("HOME").unwrap_or_default();
        if std::env::var_os("DOCKER_CONFIG").is_none() {
            c.env("DOCKER_CONFIG", Path::new(&home).join(".docker"));
        }
        c.env("HOME", self.dir.join("home")).env_remove("XDG_CACHE_HOME");
        c
    }

    fn install(&self) -> (i32, Value) {
        json(&self.command(RIZOME, &["--json"], &self.args("clinic-pro/2026.11")).output().unwrap())
    }

    fn spawn(&self, args: &[String]) -> Child {
        self.command(RIZOME, &["--json"], args).spawn().unwrap()
    }

    async fn end(self) {
        self.billing.drop_db().await;
        self.identity.drop_db().await;
        std::fs::remove_dir_all(self.dir).unwrap();
    }
}

async fn count(t: &TempDB, from: &str) -> i64 {
    db::query_scalar(&format!("SELECT count(*) FROM {from}")).fetch_one(&t.db).await.unwrap()
}

async fn exec(t: &TempDB, sql: &str) {
    db::raw_sql(sql).execute(&t.db).await.unwrap();
}

fn statuses(v: &Value) -> String {
    v["result"]["databases"].as_array().unwrap().iter()
        .map(|d| format!("{}={}", d["name"].as_str().unwrap(), d["status"].as_str().unwrap()))
        .collect::<Vec<_>>().join(" ")
}

#[tokio::test]
#[ignore]
async fn installs_two_databases_and_a_rerun_writes_nothing() {
    let f = fixture("install").await;
    let (exit, v) = f.install();
    assert!(exit == 0 && v["ok"] == true && v["result"]["installed"] == true && statuses(&v) == "billing=installed identity=installed", "{v}");
    assert!(!v.to_string().contains("postgres:rizome"), "{v}");
    assert_eq!(count(&f.billing, "rizome_migration.audit WHERE command LIKE '%://%'").await, 0, "a URL was recorded");

    let (exit, v) = json(&f.command(RIZOME, &["--json"], &f.args(FILE)).output().unwrap());
    assert!(exit == 0 && v["result"]["installed"] == true && statuses(&v) == "billing=already_installed identity=already_installed", "{v}");
    assert_eq!((count(&f.billing, AUDITS).await, count(&f.identity, AUDITS).await), (1, 1), "a second run wrote");
    f.end().await;
}

#[tokio::test]
#[ignore]
async fn a_blocked_check_changes_nothing_and_a_failed_apply_resumes() {
    let f = fixture("blocked").await;

    exec(&f.identity, "CREATE SCHEMA blocked").await;
    let (exit, v) = f.install();
    assert!(exit == 1 && v["errors"].as_array().unwrap().len() == 1 && v["errors"][0]["code"] == "GATE_FAILED"
        && v["errors"][0]["message"] == "identity: identity is not ready" && statuses(&v) == "billing=untouched identity=untouched", "{v}");
    assert_eq!((count(&f.billing, STATE_SCHEMAS).await, count(&f.identity, STATE_SCHEMAS).await), (0, 0), "a failed gate did not stop the install");
    exec(&f.identity, "DROP SCHEMA blocked").await;

    exec(&f.identity, "CREATE TABLE account (id bigint, secret text)").await;
    let (exit, v) = f.install();
    assert!(exit == 1 && v["result"]["installed"] == false && v["errors"][0]["code"] == "HAZARD_NOT_APPROVED"
        && v["errors"][0]["message"].as_str().unwrap().starts_with("identity: ") && statuses(&v) == "billing=untouched identity=untouched", "{v}");
    assert_eq!(count(&f.billing, "pg_tables WHERE tablename = 'invoice'").await, 0, "a failed check on the second database changed the first");
    exec(&f.identity, "DROP TABLE account").await;

    exec(&f.identity, "CREATE FUNCTION public.refuse() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN IF current_query() LIKE '%account%' THEN RAISE EXCEPTION 'refused by the test'; END IF; END $$;
CREATE EVENT TRIGGER refuse ON ddl_command_start WHEN TAG IN ('CREATE TABLE') EXECUTE FUNCTION public.refuse()").await;
    let (exit, v) = f.install();
    let message = v["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(exit == 1 && v["errors"].as_array().unwrap().len() == 1 && v["errors"][0]["code"] == "APPLY_FAILED"
        && statuses(&v) == "billing=installed identity=failed" && message.contains("refused by the test")
        && message.ends_with("installed: billing; failed: identity; untouched: none"), "{v}");

    exec(&f.identity, "DROP EVENT TRIGGER refuse; DROP FUNCTION public.refuse()").await;
    let (exit, v) = f.install();
    assert!(exit == 0 && v["result"]["installed"] == true && statuses(&v) == "billing=already_installed identity=installed", "{v}");
    assert_eq!(count(&f.billing, AUDITS).await, 1, "the rerun changed the installed database");
    f.end().await;
}

#[tokio::test]
#[ignore]
async fn allowed_hazards_are_applied() {
    let f = fixture("hazards").await;
    exec(&f.identity, "CREATE TABLE account (id bigint, secret text)").await;
    let mut args = f.args("clinic-pro/2026.11");
    args.extend(["--allow-hazards".into(), "all".into()]);
    let (exit, v) = json(&f.command(RIZOME, &["--json"], &args).output().unwrap());
    assert!(exit == 0 && v["result"]["installed"] == true && statuses(&v) == "billing=installed identity=installed", "{v}");
    let column = |name: &str, typ: &str| format!("information_schema.columns WHERE table_name = 'account' AND column_name = '{name}' AND data_type = '{typ}'");
    assert_eq!(count(&f.identity, &column("id", "integer")).await, 1, "the approved type change did not run");
    assert_eq!(count(&f.identity, &column("secret", "text")).await, 1, "a column rizome does not manage was dropped");
    f.end().await;
}

#[tokio::test]
#[ignore]
async fn a_held_lock_and_a_tampered_bundle_are_refused() {
    let f = fixture("refused").await;
    let target = postgres::open_target(&f.identity.url).await.unwrap();
    let session = target.lock().await.unwrap();
    let (exit, v) = f.install();
    assert!(exit == 2 && v["errors"][0]["code"] == "APPLY_LOCKED" && v["errors"][0]["message"].as_str().unwrap().starts_with("identity: "), "{v}");
    session.unlock().await;
    target.close().await;

    let unreachable = "identity=postgres://u:hunter2@127.0.0.1:1/x?password=hunter2";
    let bad_option = "identity=postgres://u@127.0.0.1:1/x?password=hunter2&sslmode=nope";
    for second in [unreachable, bad_option] {
        let mut args = f.args("clinic-pro/2026.11");
        *args.last_mut().unwrap() = second.into();
        let (exit, v) = json(&f.command(RIZOME, &["--json"], &args).output().unwrap());
        assert!(exit == 2 && v["errors"][0]["code"] == "TARGET_UNAVAILABLE" && !v.to_string().contains("hunter2"), "{v}");
    }

    put(&f.dir, "bundles/identity/main-1.0.0.bundle/schema/tables/account.sql", "CREATE TABLE x (a int);\n");
    let (exit, v) = f.install();
    assert!(exit == 2 && v["errors"][0]["code"] == "BAD_SIGNATURE" && v["errors"][0]["message"].as_str().unwrap().starts_with("identity: "), "{v}");
    assert_eq!((count(&f.billing, STATE_SCHEMAS).await, count(&f.identity, STATE_SCHEMAS).await), (0, 0), "a database was changed");
    f.end().await;
}

#[tokio::test]
#[ignore]
async fn two_installs_at_once_apply_once() {
    let f = fixture("twice").await;
    let first = f.args("clinic-pro/2026.11");
    let mut second = first.clone();
    second[3..].rotate_left(2);
    let runs = [f.spawn(&first), f.spawn(&second)].map(|c| json(&c.wait_with_output().unwrap()));
    let mut installed = 0;
    for (exit, v) in &runs {
        if *exit == 2 {
            assert_eq!(v["errors"][0]["code"], "APPLY_LOCKED", "{v}");
        } else {
            assert!(*exit == 0 && v["result"]["installed"] == true, "{v}");
            installed += 1;
        }
    }
    assert!(installed > 0, "{runs:?}");
    assert_eq!((count(&f.billing, AUDITS).await, count(&f.identity, AUDITS).await), (1, 1));
    f.end().await;
}

#[tokio::test]
#[ignore]
async fn text_output() {
    let mut f = fixture("text").await;
    let out = f.command(RIZOME, &[], &f.args("clinic-pro/2026.11")).output().unwrap();
    let rust = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", text(&out));
    assert!(rust.starts_with("product   clinic-pro/2026.11\n\ndatabase billing\ntarget    billing (Postgres 14)\n"), "{rust}");
    assert!(rust.contains("\ndatabase identity\ntarget    identity (Postgres 18)\n"), "{rust}");
    assert!(rust.ends_with("  billing   main/1.0.0  installed\n  identity  main/1.0.0  installed\n"), "{rust}");
    if let Ok(go) = std::env::var("RIZOME_GO_BIN") {
        for (old, major) in [(&mut f.billing, 14), (&mut f.identity, 18)] {
            std::mem::replace(old, database(major).await).drop_db().await;
        }
        let out = f.command(&go, &[], &f.args("clinic-pro/2026.11")).output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(rust, String::from_utf8_lossy(&out.stdout));
    }
    f.end().await;
}
