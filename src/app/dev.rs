use super::*;
use crate::db::{self, PgPool, Row};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::ErrorKind;
use std::net::IpAddr;
use url::Url;

pub const CODE_NOT_DEV_DATABASE: &str = "NOT_DEV_DATABASE";

pub(super) const DEV_TARGET: &str = "local";

const UP_FIX: &str = "check that the local Postgres is up";

#[derive(Clone, Debug, Serialize)]
pub struct DevResult {
    pub database: String,
    pub branch: String,
    pub merge_base: String,
    pub created: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct DevDownResult {
    pub database: String,
    pub dropped: bool,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct DevRecord {
    database: String,
    branch: String,
}

struct Marker {
    branch: String,
    worktree: String,
    ready: bool,
}

#[derive(Debug)]
struct Server {
    url: Url,
    base: String,
}

fn dev_table() -> String {
    format!("{}.dev_database", postgres::STATE_SCHEMA)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn dev_name(base: &str, branch: &str) -> String {
    let cut = |s: &str, n: usize| {
        let lower: String = s.chars().filter_map(|c| c.to_lowercase().next()).collect();
        let mut out = lower.split(|c: char| !matches!(c, 'a'..='z' | '0'..='9')).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("_");
        out.truncate(n);
        out
    };
    let sum = Sha256::digest(format!("{base}\0{branch}"));
    format!("{}_{}_{}", cut(base, 20), cut(branch, 33), hex::encode(&sum[..4]))
}

fn loopback(host: &str) -> bool {
    host == "localhost" || host.starts_with('/') || host.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
}

fn decode(s: &str) -> String {
    let escaped = format!("v={}", s.replace('+', "%2B").replace('&', "%26"));
    url::form_urlencoded::parse(escaped.as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_default()
}

fn local_server(t: Option<&config::Target>, env: impl Fn(&str) -> Option<String>) -> Result<Server, Errors> {
    let Some(t) = t else {
        return Err(fail(CODE_NO_TARGET, format!("rizome.hcl has no target \"{DEV_TARGET}\""),
            format!("add target \"{DEV_TARGET}\" {{ url = ... }} to rizome.hcl")));
    };
    if t.url.is_empty() {
        return Err(fail(CODE_NO_TARGET, format!("target {DEV_TARGET} has no URL (is its environment variable set?)"),
            "export the variable named in rizome.hcl"));
    }
    if !t.url.starts_with("postgres://") && !t.url.starts_with("postgresql://") {
        return Err(fail(CODE_BAD_INPUT, format!("target {DEV_TARGET} must be a postgres:// URL"), "change its url in rizome.hcl"));
    }
    let url = Url::parse(&t.url).map_err(|e| fail(CODE_BAD_INPUT, format!("target {DEV_TARGET}: {e}"), "fix its url"))?;
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let env = |k: &str| env(k).filter(|v| !v.is_empty());
    let mut hosts: Vec<String> = url.host_str().filter(|h| !h.is_empty())
        .map(|h| h.split(',').map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string()).collect())
        .unwrap_or_default();
    hosts.extend(pairs.iter().filter(|(k, _)| k == "host" || k == "hostaddr").flat_map(|(_, v)| v.split(',').map(String::from)));
    if hosts.is_empty() {
        hosts.extend(["PGHOSTADDR", "PGHOST"].iter().filter_map(|k| env(k)).flat_map(|v| v.split(',').map(String::from).collect::<Vec<_>>()));
    }
    if let Some(h) = hosts.iter().find(|h| !loopback(h)) {
        return Err(fail(CODE_NOT_ALLOWED, format!("target {DEV_TARGET} points at {h}, which is not this machine"), "point it at a Postgres on localhost"));
    }
    let query = |keys: &[&str]| pairs.iter().rev().find(|(k, _)| keys.contains(&k.as_str())).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
    let base = query(&["dbname", "database"])
        .or_else(|| Some(decode(url.path().strip_prefix('/').unwrap_or(url.path()))).filter(|p| !p.is_empty()))
        .or_else(|| env("PGDATABASE"))
        .or_else(|| query(&["user"]))
        .or_else(|| Some(decode(url.username())).filter(|u| !u.is_empty()))
        .or_else(|| env("PGUSER"))
        .or_else(|| env("USER"))
        .unwrap_or_default();
    Ok(Server { url, base })
}

fn server(t: Option<&config::Target>) -> Result<Server, Errors> {
    local_server(t, |k| std::env::var(k).ok())
}

impl Server {
    fn database(&self, name: &str) -> String {
        let mut u = self.url.clone();
        let keep: Vec<(String, String)> = u.query_pairs().into_owned().filter(|(k, _)| k != "dbname" && k != "database").collect();
        u.set_query(None);
        if !keep.is_empty() {
            u.query_pairs_mut().extend_pairs(&keep);
        }
        u.set_path(&format!("/{name}"));
        u.into()
    }

    async fn open(&self, name: &str) -> Result<PgPool, Errors> {
        let down = |e: db::Error| fail(CODE_TARGET_DOWN, e.to_string(), UP_FIX);
        let db = db::open_pool(&self.database(name)).await.map_err(down)?;
        let current: String = db::query_scalar("SELECT current_database()::text").fetch_one(&db).await.map_err(down)?;
        if current != name {
            db.close().await;
            return Err(fail(CODE_BAD_INPUT, format!("cannot select database {name} through the URL of target {DEV_TARGET}"),
                "use a plain postgres://user@host:port/database URL"));
        }
        Ok(db)
    }
}

async fn database_exists(admin: &PgPool, name: &str) -> Result<bool, Errors> {
    db::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)").bind(name.to_string())
        .fetch_one(admin).await.map_err(|e| fail(CODE_TARGET_DOWN, e.to_string(), UP_FIX))
}

async fn read_marker(db: &PgPool) -> Result<Option<Marker>, db::Error> {
    let table = dev_table();
    let exists: bool = db::query_scalar(&format!("SELECT to_regclass('{table}') IS NOT NULL")).fetch_one(db).await?;
    if !exists {
        return Ok(None);
    }
    let mut conn = db.acquire().await?;
    let sql = format!("SELECT branch, worktree, ready FROM {table} WHERE database = current_database()");
    let Some(row) = db::query(&sql).fetch_optional(&mut *conn).await? else { return Ok(None) };
    Ok(Some(Marker { branch: row.try_get(0)?, worktree: row.try_get(1)?, ready: row.try_get(2)? }))
}

async fn mark(db: &PgPool, branch: &str, worktree: &str) -> Result<(), db::Error> {
    let table = dev_table();
    let mut conn = db.acquire().await?;
    let mut tx = db::begin(&mut conn).await?;
    db::raw_sql(&format!("CREATE SCHEMA IF NOT EXISTS {}", postgres::STATE_SCHEMA)).execute(&mut *tx).await?;
    db::raw_sql(&format!("CREATE TABLE {table} (id boolean PRIMARY KEY DEFAULT true CHECK (id), database text NOT NULL,
  branch text NOT NULL, worktree text NOT NULL, ready boolean NOT NULL DEFAULT false, created_at timestamptz NOT NULL DEFAULT now())"))
        .execute(&mut *tx).await?;
    db::query(&format!("INSERT INTO {table} (database, branch, worktree) VALUES (current_database(), $1, $2)"))
        .bind(branch.to_string()).bind(worktree.to_string()).execute(&mut *tx).await?;
    tx.commit().await
}

async fn drop_database(admin: &PgPool, name: &str, if_exists: &str) -> Result<(), db::Error> {
    db::raw_sql(&format!("DROP DATABASE {if_exists}{} WITH (FORCE)", quoted(name))).execute(admin).await?;
    Ok(())
}

impl Project {
    fn dev_path(&self) -> PathBuf {
        self.dir.join(".rizome").join("dev.json")
    }

    fn worktree_path(&self) -> String {
        std::fs::canonicalize(&self.dir).unwrap_or_else(|_| self.dir.clone()).to_string_lossy().into_owned()
    }

    fn dev_record(&self, s: &Server) -> Result<Option<DevRecord>, Errors> {
        let bad = |e: String| fail(CODE_FILES, format!(".rizome/dev.json: {e}"), "delete .rizome/dev.json, then rizome dev up");
        let text = match std::fs::read(self.dev_path()) {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(bad(e.to_string())),
        };
        let r: DevRecord = serde_json::from_slice(&text).map_err(|e| bad(e.to_string()))?;
        if r.database != dev_name(&s.base, &r.branch) {
            return Err(fail(CODE_NOT_DEV_DATABASE,
                format!(".rizome/dev.json names {}, which is not the database rizome dev up makes for branch {} and target {DEV_TARGET}", r.database, r.branch),
                "delete .rizome/dev.json, then rizome dev up"));
        }
        Ok(Some(r))
    }

    pub(super) fn dev_url(&self, t: &config::Target) -> Result<String, Errors> {
        if !self.cli || matches!(std::fs::metadata(self.dev_path()), Err(e) if e.kind() == ErrorKind::NotFound) {
            return Ok(t.url.clone());
        }
        let s = server(Some(t))?;
        let Some(r) = self.dev_record(&s)? else { return Ok(t.url.clone()) };
        let mut used = self.dev_database.lock().unwrap();
        if *used != r.database {
            eprintln!("{DEV_TARGET}: using database {} of this worktree (rizome dev up)", r.database);
        }
        *used = r.database.clone();
        Ok(s.database(&r.database))
    }

    async fn own_marker(&self, db: &PgPool, name: &str, branch: &str) -> Result<Marker, Errors> {
        let m = read_marker(db).await.map_err(|e| fail(CODE_TARGET_DOWN, e.to_string(), ""))?;
        let Some(m) = m else {
            return Err(fail(CODE_NOT_DEV_DATABASE, format!("database {name} exists but rizome dev up did not make it"),
                "rename or remove that database yourself; rizome will not touch it"));
        };
        if m.branch != branch || m.worktree != self.worktree_path() {
            return Err(fail(CODE_NOT_DEV_DATABASE, format!("database {name} belongs to branch {} of {}", m.branch, m.worktree),
                "run rizome dev down there, or use another branch name"));
        }
        Ok(m)
    }

    pub(crate) async fn dev_up(&self) -> Result<DevResult, Errors> {
        let target = self.cfg.target(DEV_TARGET);
        let s = server(target)?;
        let profile = target.map(|t| t.profile.clone()).unwrap_or_default();
        let Some(repo) = self.repo.as_ref().filter(|r| r.has_head()) else {
            return Err(fail(CODE_GIT, "dev up needs a Git repository with a commit", "git commit, then rizome dev up"));
        };
        let branch = repo.branch();
        if branch.is_empty() {
            return Err(fail(CODE_GIT, "HEAD is detached, so there is no branch to name the database after", "git switch -c <branch>, then rizome dev up"));
        }
        if let Some(r) = self.dev_record(&s)?.filter(|r| r.branch != branch) {
            return Err(fail(CODE_EXISTS, format!("this worktree already has database {} for branch {}", r.database, r.branch),
                "rizome dev down, then rizome dev up"));
        }
        let base = self.merge_base(&self.cfg.project.base)?;
        let name = dev_name(&s.base, &branch);
        let admin = s.open("postgres").await?;
        let exists = database_exists(&admin, &name).await?;
        if !exists {
            db::raw_sql(&format!("CREATE DATABASE {}", quoted(&name))).execute(&admin).await
                .map_err(|e| fail(CODE_TARGET_DOWN, format!("create database {name}: {e}"), format!("the user of target {DEV_TARGET} needs CREATEDB")))?;
        }
        let r = self.fill_dev_database(&s, &name, &branch, &base.commit, profile, !exists).await;
        if r.is_err() && !exists {
            let _ = drop_database(&admin, &name, "IF EXISTS ").await;
        }
        admin.close().await;
        r?;
        let record = DevRecord { database: name.clone(), branch: branch.clone() };
        let files = |e: std::io::Error| fail(CODE_FILES, e.to_string(), "");
        let text = state::go_json_indent(&record).expect("record serializes") + "\n";
        std::fs::create_dir_all(self.dir.join(".rizome")).map_err(files)?;
        std::fs::write(self.dev_path(), text).map_err(files)?;
        Ok(DevResult { database: name, branch, merge_base: base.name, created: !exists })
    }

    async fn fill_dev_database(&self, s: &Server, name: &str, branch: &str, commit: &str, profile: String, new: bool) -> Result<(), Errors> {
        let db = s.open(name).await?;
        let r = self.fill_on(&db, s, name, branch, commit, profile, new).await;
        db.close().await;
        r
    }

    #[allow(clippy::too_many_arguments)]
    async fn fill_on(&self, db: &PgPool, s: &Server, name: &str, branch: &str, commit: &str, profile: String, new: bool) -> Result<(), Errors> {
        if new {
            mark(db, branch, &self.worktree_path()).await.map_err(|e| fail(CODE_TARGET_DOWN, format!("mark database {name}: {e}"), ""))?;
        }
        if self.own_marker(db, name, branch).await?.ready {
            return Ok(());
        }
        let o = PlanOptions {
            db: s.database(name),
            allow_hazards: vec!["all".into()],
            desired: DesiredOptions { to: commit.to_string(), profile, ..Default::default() },
            ..Default::default()
        };
        let errs = match self.apply(o, "rizome dev up").await {
            Ok(r) => r.plan.errors,
            Err(errs) => errs,
        };
        if !errs.is_empty() {
            return Err(prefix(errs, "applying the schema at the merge base: "));
        }
        db::raw_sql(&format!("UPDATE {} SET ready = true", dev_table())).execute(db).await
            .map_err(|e| prefix(fail(CODE_TARGET_DOWN, e.to_string(), ""), "applying the schema at the merge base: "))?;
        Ok(())
    }

    pub(crate) async fn dev_down(&self) -> Result<DevDownResult, Errors> {
        let s = server(self.cfg.target(DEV_TARGET))?;
        let branch = match self.dev_record(&s)? {
            Some(r) => r.branch,
            None => self.repo.as_ref().map(|r| r.branch()).unwrap_or_default(),
        };
        if branch.is_empty() {
            return Err(fail(CODE_NOT_DEV_DATABASE, "rizome dev up made no database for this worktree", "rizome dev up"));
        }
        let name = dev_name(&s.base, &branch);
        let admin = s.open("postgres").await?;
        let exists = database_exists(&admin, &name).await?;
        if exists {
            let db = s.open(&name).await?;
            let marker = self.own_marker(&db, &name, &branch).await;
            db.close().await;
            marker?;
            drop_database(&admin, &name, "").await.map_err(|e| fail(CODE_TARGET_DOWN, format!("drop database {name}: {e}"), ""))?;
        }
        admin.close().await;
        match std::fs::remove_file(self.dev_path()) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(fail(CODE_FILES, e.to_string(), "")),
            _ => {}
        }
        Ok(DevDownResult { database: name, dropped: exists })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(url: &str) -> config::Target {
        config::Target { name: DEV_TARGET.into(), url: url.into(), ..Default::default() }
    }

    fn check(url: &str, env: &[(&str, &str)]) -> Result<Server, String> {
        local_server(Some(&target(url)), |k| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())).map_err(|e| e[0].code.clone())
    }

    #[test]
    fn names_fit_and_differ() {
        let long = "x".repeat(100);
        let branches = ["a/b", "a_b", "a\"b", "a'b", "A-b", &format!("{long}1"), &format!("{long}2"), "ü"].map(String::from);
        let names: BTreeSet<String> = branches.iter().map(|b| dev_name(&long, b)).collect();
        assert_eq!(names.len(), branches.len());
        assert!(names.iter().all(|n| n.len() <= 63 && n.chars().all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))), "{names:?}");
        assert_eq!(dev_name("App", "feat/X--y"), "app_feat_x_y_316239ea");
        assert_eq!(dev_name("İ", "main").split('_').next(), Some("i"));
    }

    #[test]
    fn server_must_be_this_machine() {
        for url in ["postgres://u:p@localhost:5432/app", "postgres://u:p@127.0.0.1:5432/app?sslmode=disable",
            "postgres://u:p@[::1]:5432/app", "postgresql://u@[::ffff:127.0.0.1]/app", "postgres://u@localhost/app?host=/var/run/postgresql"] {
            assert!(check(url, &[]).is_ok(), "{url}: {:?}", check(url, &[]));
        }
        for url in ["postgres://u:p@db.example.com:5432/app", "postgres://u:p@10.0.0.4/app", "postgres://u:p@localhost/app?host=db.example.com",
            "postgres://u:p@localhost,db.example.com/app", "postgres://u:p@localhost:5432/app?host=10.0.0.4&port=5432",
            "postgres://u:p@db.example.com/app?host=localhost", "postgres://u:p@localhost/app?hostaddr=10.0.0.4",
            "postgres://u:p@localhost/app?host=localhost,10.0.0.4", "postgres://u:p@localhost/app?host=",
            "postgres://u:p@localhost.example.com/app", "postgres://u:p@LOCALHOST/app"] {
            assert_eq!(check(url, &[]).map(|s| s.base), Err(CODE_NOT_ALLOWED.to_string()), "{url}");
        }
        assert_eq!(check("postgres:///app", &[("PGHOST", "10.0.0.4")]).map(|s| s.base), Err(CODE_NOT_ALLOWED.to_string()));
        assert_eq!(check("postgres:///app", &[("PGHOSTADDR", "10.0.0.4")]).map(|s| s.base), Err(CODE_NOT_ALLOWED.to_string()));
        assert!(check("postgres:///app", &[("PGHOST", "localhost")]).is_ok());
        assert_eq!(check("host=localhost dbname=app", &[]).map(|s| s.base), Err(CODE_BAD_INPUT.to_string()));
        assert_eq!(local_server(None, |_| None).unwrap_err()[0].code, CODE_NO_TARGET);
        assert_eq!(local_server(Some(&target("")), |_| None).unwrap_err()[0].code, CODE_NO_TARGET);
    }

    #[test]
    fn database_is_selected_in_the_url() {
        let s = check("postgres://u:p@localhost/app?dbname=other&sslmode=disable", &[]).unwrap();
        assert_eq!(s.base, "other");
        assert_eq!(s.database("mine"), "postgres://u:p@localhost/mine?sslmode=disable");
        assert_eq!(check("postgres://u%40x@localhost", &[]).unwrap().base, "u@x");
        assert_eq!(check("postgres://localhost/a%20b+c", &[]).unwrap().base, "a b+c");
    }
}
