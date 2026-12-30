//! rizome product install: one product release across several databases.
//! Reachable from the command line only, never part of the library API.

use super::*;
use crate::hclfile;
use crate::postgres::{Session, Target};
use std::collections::BTreeMap;
use std::path::Component;

pub(crate) const STATUS_INSTALLED: &str = "installed";
pub(crate) const STATUS_ALREADY: &str = "already_installed";
pub(crate) const STATUS_FAILED: &str = "failed";
pub(crate) const STATUS_UNTOUCHED: &str = "untouched";

const FILE_HINT: &str = "pass a file, or <product>/<release> for products/<product>/<release>.hcl";
const DB_HINT: &str = "pass --db <database>=<postgres URL> once for every database in the release file";

struct Release {
    product: String,
    release: String,
    databases: Vec<Database>,
}

struct Database {
    name: String,
    bundle: String,
    version: String,
}

#[derive(Default)]
pub(crate) struct ProductOptions {
    pub release: String,
    pub dir: String,
    pub dbs: Vec<String>,
    pub pub_key: String,
    pub allow_hazards: Vec<String>,
    pub progress: bool,
    pub cache: PathBuf,
}

#[derive(Serialize)]
pub(crate) struct ProductResult {
    pub product: String,
    pub release: String,
    pub file: String,
    pub installed: bool,
    pub databases: Vec<ProductStatus>,
    #[serde(skip)]
    pub errors: Errors,
}

#[derive(Serialize)]
pub(crate) struct ProductStatus {
    pub name: String,
    pub version: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<PlanResult>,
}

struct Install {
    name: String,
    version: String,
    url: String,
    key: String,
    bundle: String,
    loaded: Option<(Project, Option<Desired>)>,
    target: Option<Target>,
    session: Option<Session>,
}

/// Installs a product release. Every database is locked and checked before
/// any of them changes; then they are applied in file order.
pub(crate) async fn product_install(o: &ProductOptions) -> Result<ProductResult, Errors> {
    let (file, rel) = load_release(&o.dir, &o.release)?;
    let mut installs = installs(&rel, &o.dbs)?;
    let base = file.parent().unwrap_or(Path::new(""));
    let mut errs = Errors::new();
    for i in &mut installs {
        if let Err(e) = load(i, base, o).await {
            errs.extend(prefix(e, &format!("{}: ", i.name)));
        }
    }
    if !errs.is_empty() {
        return Err(errs);
    }
    let r = locked(&rel, &file, &mut installs, o).await;
    for i in &mut installs {
        if let Some(s) = i.session.take() {
            s.unlock().await;
        }
        if let Some(t) = i.target.take() {
            t.close().await;
        }
    }
    r
}

async fn locked(rel: &Release, file: &Path, installs: &mut [Install], o: &ProductOptions) -> Result<ProductResult, Errors> {
    let mut order: Vec<usize> = (0..installs.len()).collect();
    order.sort_by(|a, b| installs[*a].key.cmp(&installs[*b].key));
    for n in order {
        let i = &mut installs[n];
        lock(i).await.map_err(|e| prefix(e, &format!("{}: ", i.name)))?;
    }

    let mut res = ProductResult { product: rel.product.clone(), release: rel.release.clone(), file: file.to_string_lossy().into_owned(),
        installed: false, databases: vec![], errors: vec![] };
    let mut errs = Errors::new();
    for i in installs.iter_mut() {
        let mut status = ProductStatus { name: i.name.clone(), version: i.version.clone(), status: STATUS_UNTOUCHED, check: None };
        let prefixed = format!("{}: ", i.name);
        let (Some((project, desired)), Some(target)) = (&mut i.loaded, &i.target) else { unreachable!("loaded and locked above") };
        let d = desired.take().expect("checked once");
        let plan = PlanOptions { db: i.name.clone(), allow_hazards: o.allow_hazards.clone(),
            batch_delay: std::time::Duration::from_millis(100), ..Default::default() };
        match project.plan_on(target, &plan, d).await {
            Err(e) => errs.extend(prefix(e, &prefixed)),
            Ok(mut pr) => {
                res.errors.extend(prefix(std::mem::take(&mut pr.errors), &prefixed));
                res.errors.extend(prefix(std::mem::take(&mut pr.warnings), &prefixed));
                if pr.desired.as_ref().is_some_and(|d| pr.current.version == d.version && pr.current.snapshot == d.snapshot)
                    && pr.plan.as_ref().is_none_or(|p| p.empty()) && pr.changes.is_empty() {
                    status.status = STATUS_ALREADY;
                }
                status.check = Some(pr);
            }
        }
        res.databases.push(status);
    }
    if !errs.is_empty() {
        errs.append(&mut res.errors);
        return Err(errs);
    }
    if !res.errors.is_empty() {
        return Ok(res);
    }

    let command = format!("rizome product install {}/{}", rel.product, rel.release);
    for (n, i) in installs.iter_mut().enumerate() {
        if res.databases[n].status == STATUS_ALREADY {
            continue;
        }
        let (Some((project, _)), Some(target), Some(session), Some(check)) = (&i.loaded, &i.target, &mut i.session, &res.databases[n].check)
        else { unreachable!("loaded, locked and checked above") };
        if let Err(e) = project.execute(target, session, check, &format!("{command} ({})", i.name)).await {
            res.databases[n].status = STATUS_FAILED;
            res.errors.push(model::Error::new(CODE_APPLY_FAILED, "", Default::default(), format!("{}: {e}; {}", i.name, summary(&res.databases)),
                "fix the cause, then run the same rizome product install again; installed databases are left as they are"));
            return Ok(res);
        }
        res.databases[n].status = STATUS_INSTALLED;
    }
    res.installed = true;
    Ok(res)
}

fn summary(dbs: &[ProductStatus]) -> String {
    [STATUS_INSTALLED, STATUS_FAILED, STATUS_UNTOUCHED].map(|want| {
        let names: Vec<&str> = dbs.iter().filter(|d| d.status == want || (want == STATUS_INSTALLED && d.status == STATUS_ALREADY))
            .map(|d| d.name.as_str()).collect();
        format!("{want}: {}", if names.is_empty() { "none".to_string() } else { names.join(", ") })
    }).join("; ")
}

fn database_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(super) fn clean(p: &Path) -> PathBuf {
    let mut out: Vec<Component> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.last(), Some(Component::Normal(_))) => {
                out.pop();
            }
            Component::ParentDir if matches!(out.last(), Some(Component::RootDir)) => {}
            c => out.push(c),
        }
    }
    if out.is_empty() { ".".into() } else { out.iter().collect() }
}

fn under(dir: &Path, f: &str) -> PathBuf {
    if Path::new(f).is_absolute() { f.into() } else { clean(&dir.join(f)) }
}

fn load_release(dir: &str, arg: &str) -> Result<(PathBuf, Release), Errors> {
    let mut file = under(Path::new(dir), arg);
    let mut by_name = false;
    if !file.exists() || file.is_dir() {
        let parts: Vec<&str> = arg.split('/').collect();
        if parts.len() != 2 || !database_name(parts[0]) || parts[1].is_empty() || arg.ends_with(".hcl") {
            return Err(fail(CODE_FILES, format!("no product release file {arg}"), FILE_HINT));
        }
        file = under(Path::new(dir), &format!("products/{}/{}.hcl", parts[0], parts[1]));
        by_name = true;
    }
    let name = file.to_string_lossy().into_owned();
    let src = std::fs::read(&file).map_err(|e| fail(CODE_FILES, super::apply::go_io_err(&name, &e), FILE_HINT))?;
    let bad = |msg: String| fail(CODE_FILES, format!("{name}: {msg}"), "fix the product release file");
    let mut found = decode_release(&name, &String::from_utf8_lossy(&src)).map_err(&bad)?;
    if found.len() != 1 {
        return Err(bad("want exactly one product block".into()));
    }
    let r = found.remove(0);
    let declared = format!("{}/{}", r.product, r.release);
    if by_name && declared != arg {
        return Err(bad(format!("the file declares {declared}, not {arg}")));
    }
    if r.product.is_empty() || r.release.is_empty() || r.databases.is_empty() {
        return Err(bad("a product needs a name, a release and at least one database".into()));
    }
    let mut seen = BTreeSet::new();
    for d in &r.databases {
        if !database_name(&d.name) || !seen.insert(&d.name) {
            return Err(bad(format!("database names must be unique and use letters, digits, _ or -: {}", d.name)));
        }
        if d.bundle.is_empty() || d.version.is_empty() {
            return Err(bad(format!("database {} needs a bundle and a version", d.name)));
        }
    }
    Ok((file, r))
}

fn decode_release(name: &str, src: &str) -> Result<Vec<Release>, String> {
    let labelled = |b: &hclfile::Obj, kind: &str| {
        if b.labels.len() == 1 { Ok(b.label()) } else { Err(format!("{name}: a {kind} block takes exactly one label")) }
    };
    let f = hclfile::parse(name, src, false)?;
    let mut out = Vec::new();
    for p in f.blocks("product") {
        let mut r = Release { product: labelled(p, "product")?, release: p.required_str("release")?, databases: vec![] };
        for d in p.blocks("database") {
            r.databases.push(Database { name: labelled(d, "database")?, bundle: d.required_str("bundle")?, version: d.required_str("version")? });
            d.done()?;
        }
        p.done()?;
        out.push(r);
    }
    f.done()?;
    Ok(out)
}

fn percent_decode(s: &str) -> String {
    let s = s.replace('&', "%26").replace('=', "%3D").replace('+', "%2B");
    url::form_urlencoded::parse(s.as_bytes()).next().map(|(k, _)| k.into_owned()).unwrap_or_default()
}

fn query(u: &url::Url, name: &str) -> String {
    u.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default()
}

fn lock_key(u: &url::Url) -> String {
    let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!("{}{port}{}?{}/{}", percent_decode(u.host_str().unwrap_or_default()), percent_decode(u.path()), query(u, "host"), query(u, "dbname"))
}

fn installs(rel: &Release, dbs: &[String]) -> Result<Vec<Install>, Errors> {
    let mut urls: BTreeMap<&str, &str> = BTreeMap::new();
    let mut errs = Errors::new();
    let refuse = |errs: &mut Errors, code: &str, msg: String| errs.extend(fail(code, msg, DB_HINT));
    for (n, v) in dbs.iter().enumerate() {
        match v.split_once('=') {
            Some((name, raw)) if database_name(name) => {
                if !rel.databases.iter().any(|d| d.name == name) {
                    refuse(&mut errs, CODE_NO_TARGET, format!("the release has no database {name}"));
                } else if urls.contains_key(name) {
                    refuse(&mut errs, CODE_BAD_INPUT, format!("--db {name} is given twice"));
                } else if !raw.contains("://") {
                    refuse(&mut errs, CODE_BAD_INPUT, format!("--db {name} needs a postgres:// URL"));
                } else {
                    urls.insert(name, raw);
                }
            }
            _ => refuse(&mut errs, CODE_BAD_INPUT, format!("--db number {} is not <database>=<url>", n + 1)),
        }
    }
    let mut out = Vec::new();
    let mut used: BTreeMap<String, &str> = BTreeMap::new();
    for d in &rel.databases {
        let Some(raw) = urls.get(d.name.as_str()) else {
            let given = format!("{}=", d.name);
            if !dbs.iter().any(|v| v.starts_with(&given)) {
                refuse(&mut errs, CODE_BAD_INPUT, format!("no --db for database {}", d.name));
            }
            continue;
        };
        let Ok(u) = url::Url::parse(raw) else {
            refuse(&mut errs, CODE_BAD_INPUT, format!("--db {}: the URL does not parse (percent-encode special characters)", d.name));
            continue;
        };
        let key = lock_key(&u);
        if let Some(other) = used.get(&key) {
            refuse(&mut errs, CODE_BAD_INPUT, format!("--db {other} and --db {} point to the same database", d.name));
            continue;
        }
        used.insert(key.clone(), &d.name);
        out.push(Install { name: d.name.clone(), version: d.version.clone(), url: raw.to_string(), key, bundle: d.bundle.clone(),
            loaded: None, target: None, session: None });
    }
    if errs.is_empty() { Ok(out) } else { Err(errs) }
}

async fn load(i: &mut Install, base: &Path, o: &ProductOptions) -> Result<(), Errors> {
    let dir = under(base, &i.bundle);
    let m = verify_bundle(&dir, &o.pub_key)?;
    if m.version != i.version {
        return Err(fail(CODE_VERSION_PINS, format!("the release pins {} but the bundle {} is {}", i.version, i.bundle, m.version),
            "point the database at the bundle of the pinned version"));
    }
    if m.files.get("rizome.hcl").is_none_or(|h| h.is_empty()) {
        return Err(fail(CODE_SIGNATURE, "bundle has no rizome.hcl", "do not install this bundle; ask the vendor for a new one"));
    }
    let mut p = open(&dir, o.progress)?;
    p.cli = true;
    p.use_cache(&o.cache);
    let options = DesiredOptions { bundle: dir.to_string_lossy().into_owned(), pub_key: o.pub_key.clone(), ..Default::default() };
    let d = p.resolve_desired(&options).await?;
    i.loaded = Some((p, Some(d)));
    Ok(())
}

async fn lock(i: &mut Install) -> Result<(), Errors> {
    let target = postgres::open_target(&i.url).await
        .map_err(|e| fail(CODE_TARGET_DOWN, redact(&e.to_string(), &i.url), "check the target URL and that the database is up"))?;
    let session = lock_target(&target).await;
    i.target = Some(target);
    i.session = Some(session?);
    Ok(())
}

fn redact(msg: &str, raw: &str) -> String {
    let mut msg = msg.replace(raw, "<url>");
    let Ok(u) = url::Url::parse(raw) else { return msg };
    let pw = u.password().unwrap_or_default();
    for secret in [percent_decode(pw), pw.to_string(), query(&u, "password"), query(&u, "sslpassword")] {
        if !secret.is_empty() {
            msg = msg.replace(&secret, "xxxxx");
        }
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_passwords_are_redacted() {
        let url = "postgres://u:p%40ss@h:1/x?password=hunter2&sslpassword=keyword";
        assert_eq!(redact(&format!("{url} p@ss p%40ss hunter2 keyword"), url), "<url> xxxxx xxxxx xxxxx xxxxx");
    }

    #[test]
    fn product_paths_and_lock_keys_match_go() {
        assert_eq!(under(Path::new("."), "products/a/1.hcl"), PathBuf::from("products/a/1.hcl"));
        assert_eq!(under(Path::new("r/products/p"), "../../bundles/b"), PathBuf::from("r/bundles/b"));
        let key = |s: &str| lock_key(&url::Url::parse(s).unwrap());
        assert_eq!(key("postgres://u:pw@Db:5432/a%20b?sslmode=disable"), "Db:5432/a b?/");
        assert_eq!(key("postgres://localhost/a?host=%2Ftmp&dbname=c"), "localhost/a?/tmp/c");
    }
}
