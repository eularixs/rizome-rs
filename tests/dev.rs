use rizome::app;
use rizome::db::{self, PgPool};
use rizome::postgres::{self, TempDB};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use tokio::runtime::Runtime;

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

#[derive(Debug, PartialEq)]
struct Ran {
    code: i32,
    out: String,
}

fn run(bin: &str, url: &str, dir: &Path, args: &[&str]) -> (Ran, String) {
    let o = Command::new(bin).args(args).arg("--project").arg(dir).env("LOCAL_DATABASE_URL", url).output().unwrap();
    (Ran { code: o.status.code().unwrap(), out: String::from_utf8(o.stdout).unwrap() }, String::from_utf8(o.stderr).unwrap())
}

fn rizome(url: &str, dir: &Path, args: &[&str]) -> (Ran, String) {
    run(env!("CARGO_BIN_EXE_rizome"), url, dir, args)
}

fn same_as_go(url: &str, dir: &Path, args: &[&str]) -> Ran {
    let got = rizome(url, dir, args).0;
    if let Ok(go) = std::env::var("RIZOME_GO") {
        assert_eq!(got, run(&go, url, dir, args).0, "differs from Go: {args:?}");
    }
    got
}

fn json(url: &str, dir: &Path, args: &[&str]) -> Value {
    let (r, err) = rizome(url, dir, &[args, &["--json"]].concat());
    let v: Value = serde_json::from_str(&r.out).unwrap_or_else(|e| panic!("{e}: {}{err}", r.out));
    assert_eq!(r.code, 0, "{}{err}", r.out);
    v["result"].clone()
}

fn refused(url: &str, dir: &Path, args: &[&str], code: &str) {
    let r = same_as_go(url, dir, &[args, &["--json"]].concat());
    assert!(r.code != 0 && r.out.contains(&format!("\"code\": \"{code}\"")), "want {code} from {args:?}: {}", r.out);
}

struct Server {
    rt: Runtime,
    temp: Option<TempDB>,
    url: String,
    made: Vec<String>,
}

impl Server {
    fn new() -> Server {
        let rt = Runtime::new().unwrap();
        let temp = rt.block_on(async { postgres::start_scratch("", 14).await.unwrap().create().await.unwrap() });
        Server { url: temp.url.clone(), temp: Some(temp), made: vec![], rt }
    }

    fn name(&self) -> String {
        url::Url::parse(&self.url).unwrap().path().trim_start_matches('/').to_string()
    }

    fn db(&self, name: &str) -> String {
        let mut u = url::Url::parse(&self.url).unwrap();
        u.set_path(&format!("/{name}"));
        u.into()
    }

    fn with<T>(&self, name: &str, f: impl AsyncFnOnce(&PgPool) -> T) -> T {
        self.rt.block_on(async {
            let pool = db::open_pool(&self.db(name)).await.unwrap();
            let out = f(&pool).await;
            pool.close().await;
            out
        })
    }

    fn exec(&self, name: &str, sql: &str) {
        self.with(name, async |p| { db::raw_sql(sql).execute(p).await.unwrap(); });
    }

    fn count(&self, name: &str, from: &str) -> i64 {
        self.with(name, async |p| db::query_scalar(&format!("SELECT count(*) FROM {from}")).fetch_one(p).await.unwrap())
    }

    fn exists(&self, name: &str) -> bool {
        self.count(&self.name(), &format!("pg_database WHERE datname = '{name}'")) == 1
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for name in self.made.clone() {
            self.exec(&self.name(), &format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"));
        }
        if let Some(t) = self.temp.take() {
            self.rt.block_on(t.drop_db());
        }
    }
}

fn repo(name: &str, schema: &str) -> (PathBuf, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("rizome-dev-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tmp = std::fs::canonicalize(tmp).unwrap();
    let root = tmp.join("repo");
    app::init(&app::InitOptions { dir: root.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
    put(&root, "schema/account.sql", schema);
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "base"]);
    (tmp, root)
}

const COLUMNS: &str = "information_schema.columns WHERE table_name = 'account'";

#[test]
#[ignore]
fn dev_up_and_down() {
    let mut s = Server::new();
    let url = s.url.clone();
    let shared = s.name();
    let (tmp, root) = repo("updown", "CREATE TABLE account (id int);\n");
    let wt = |dir: &str, branch: &str| {
        git(&root, &["worktree", "add", "-q", "-b", branch, &tmp.join(dir).to_string_lossy()]);
        tmp.join(dir)
    };
    let long = format!("feat/it's-\"quoted\"-{}", "long-".repeat(16));
    let (a, b) = (wt("a", &format!("{long}one")), wt("b", &format!("{long}two")));
    put(&a, "schema/account.sql", "CREATE TABLE account (id int, email text);\n");

    let ra = json(&url, &a, &["dev", "up"]);
    let na = ra["database"].as_str().unwrap().to_string();
    s.made.push(na.clone());
    let rb = json(&url, &b, &["dev", "up"]);
    let nb = rb["database"].as_str().unwrap().to_string();
    s.made.push(nb.clone());
    assert!(ra["created"] == true && rb["created"] == true && na != nb && na.len() <= 63, "{ra} {rb}");
    assert_eq!(ra["branch"], format!("{long}one"));
    assert!(ra["merge_base"].as_str().unwrap().starts_with("merge base with main@"), "{ra}");
    assert_eq!(s.count(&na, COLUMNS), 1, "dev up must apply the merge base, not the working tree");
    let again = same_as_go(&url, &a, &["dev", "up"]);
    assert!(again.code == 0 && again.out.starts_with(&format!("database {na} already there for branch ")), "{}", again.out);
    let record = std::fs::read_to_string(a.join(".rizome/dev.json")).unwrap();
    assert_eq!(record, format!("{{\n  \"database\": \"{na}\",\n  \"branch\": {}\n}}\n", serde_json::to_string(&ra["branch"]).unwrap()));

    let (plan, notice) = rizome(&url, &a, &["plan", "--db", "local"]);
    assert!(plan.out.starts_with(&format!("target    local (Postgres 14, database {na})\n")), "{}{notice}", plan.out);
    assert_eq!(notice.matches(&format!("local: using database {na} of this worktree (rizome dev up)\n")).count(), 1, "{notice}");
    let applied = json(&url, &a, &["apply", "--db", "local"]);
    assert!(applied["applied"] == true && applied["database"] == na.as_str(), "{applied}");
    assert_eq!((s.count(&na, COLUMNS), s.count(&nb, COLUMNS), s.count(&shared, COLUMNS)), (2, 1, 0));
    let status = json(&url, &a, &["status", "--db", "local"]);
    assert!(status["drift"].as_array().is_none_or(Vec::is_empty) && status["pending"].as_array().is_none_or(Vec::is_empty), "{status}");
    let pulled = json(&url, &a, &["pull", "--db", "local", "--dry-run"]);
    assert!(pulled.get("warnings").is_none() && pulled["changed_nodes"].as_array().is_none_or(Vec::is_empty), "pull sees the marker: {pulled}");

    put(&a, ".rizome/dev.json", &format!("{{\"database\":\"{shared}\",\"branch\":\"main\"}}"));
    refused(&url, &a, &["dev", "down"], app::CODE_NOT_DEV_DATABASE);
    refused(&url, &a, &["plan", "--db", "local"], app::CODE_NOT_DEV_DATABASE);
    refused(&url, &a, &["dev", "up"], app::CODE_NOT_DEV_DATABASE);
    put(&a, ".rizome/dev.json", &record);

    let marker = "rizome_migration.dev_database";
    s.exec(&na, &format!("CREATE TABLE keep AS SELECT * FROM {marker}"));
    for update in ["database = 'other'", "worktree = '/elsewhere'", "branch = 'main'"] {
        s.exec(&na, &format!("UPDATE {marker} SET {update}"));
        refused(&url, &a, &["dev", "down"], app::CODE_NOT_DEV_DATABASE);
        s.exec(&na, &format!("DELETE FROM {marker}; INSERT INTO {marker} SELECT * FROM keep"));
    }
    s.exec(&na, &format!("DELETE FROM {marker}"));
    refused(&url, &a, &["dev", "down"], app::CODE_NOT_DEV_DATABASE);
    s.exec(&na, &format!("INSERT INTO {marker} SELECT * FROM keep; DROP TABLE keep"));
    assert!(s.exists(&na));

    let c = wt("c", "plain");
    let nc = json(&url, &c, &["dev", "up"])["database"].as_str().unwrap().to_string();
    s.made.push(nc.clone());
    assert_eq!(json(&url, &c, &["dev", "down"])["dropped"], true);
    s.exec(&shared, &format!("CREATE DATABASE \"{nc}\""));
    refused(&url, &c, &["dev", "down"], app::CODE_NOT_DEV_DATABASE);
    refused(&url, &c, &["dev", "up"], app::CODE_NOT_DEV_DATABASE);
    assert!(s.exists(&nc) && s.exists(&shared) && s.exists(&na), "a database dev up did not make was dropped");

    let remote = format!("postgres://u:p@192.0.2.1/{shared}");
    for args in [&["dev", "down"][..], &["dev", "up"], &["plan", "--db", "local"]] {
        refused(&remote, &a, args, app::CODE_NOT_ALLOWED);
    }
    refused("", &a, &["dev", "down"], app::CODE_NO_TARGET);
    refused("host=localhost dbname=app", &a, &["dev", "down"], app::CODE_BAD_INPUT);

    git(&a, &["switch", "-q", "-c", "moved"]);
    refused(&url, &a, &["dev", "up"], app::CODE_EXISTS);
    for args in [&["dev", "--help"][..], &["dev", "up", "--help"], &["dev", "down", "--help"]] {
        assert_eq!(same_as_go(&url, &a, args).code, 0);
    }
    let (down, _) = rizome(&url, &a, &["dev", "down"]);
    assert_eq!((down.code, down.out), (0, format!("dropped database {na}\n")));
    assert!(!s.exists(&na) && s.exists(&nb), "wrong database dropped");
    assert!(!a.join(".rizome/dev.json").exists(), "record kept");
    let gone = same_as_go(&url, &a, &["dev", "down"]);
    assert!(gone.code == 0 && gone.out.ends_with(" is already gone\n"), "{}", gone.out);

    git(&a, &["switch", "-q", "--detach"]);
    refused(&url, &a, &["dev", "up"], app::CODE_GIT);
    refused(&url, &a, &["dev", "down"], app::CODE_NOT_DEV_DATABASE);

    assert_eq!(json(&url, &b, &["dev", "down"])["dropped"], true);
    if let Ok(go) = std::env::var("RIZOME_GO") {
        let (up, _) = run(&go, &url, &b, &["dev", "up"]);
        assert!(up.code == 0 && up.out.starts_with(&format!("database {nb} created ")), "{}", up.out);
        assert!(same_as_go(&url, &b, &["dev", "up"]).out.contains("already there"));
        assert_eq!(rizome(&url, &b, &["dev", "down"]).0.out, format!("dropped database {nb}\n"));
        assert!(rizome(&url, &b, &["dev", "up"]).0.out.contains(" created "));
        assert_eq!(run(&go, &url, &b, &["dev", "down"]).0.out, format!("dropped database {nb}\n"));
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
#[ignore]
fn failed_dev_up_leaves_nothing() {
    let s = Server::new();
    let (tmp, root) = repo("failure", "-- @rizome:requires SELECT 1 WHERE false | never there\nCREATE TABLE account (id int);\n");
    refused(&s.url, &root, &["dev", "up"], app::CODE_REQUIREMENT);
    assert_eq!(s.count(&s.name(), &format!("pg_database WHERE datname LIKE '{}\\_main\\_%'", &s.name()[..20.min(s.name().len())])), 0, "database left behind");
    assert!(!root.join(".rizome/dev.json").exists(), "record written");
    std::fs::remove_dir_all(&tmp).unwrap();
}
