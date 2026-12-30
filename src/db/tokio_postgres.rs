//! Driver: tokio-postgres, with the few sqlx-shaped types rizome uses.
//!
//! Where the two drivers differ by default, this one follows sqlx, because
//! hashes and messages must not depend on the driver: session settings
//! (SESSION), declared parameter types, sslmode rules and error text.

use super::{tls, MAX_CONNECTIONS};
use futures_util::StreamExt;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::pin::{pin, Pin};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_postgres::row::RowIndex;
use tokio_postgres::types::{FromSqlOwned, ToSql, Type};
use tokio_postgres::{Client, Config, NoTls};

type Res<T> = Result<T, Error>;
type BoxFuture<'e, T> = Pin<Box<dyn Future<Output = Res<T>> + Send + 'e>>;
type UrlParts = (Config, tls::Mode, Option<String>, [Option<String>; 2]);

/// What sqlx sets on every connection. pg_get_expr output depends on it.
const SESSION: &str = "SET TimeZone = 'UTC'; SET DateStyle = 'ISO, MDY'; SET extra_float_digits = 2";

/// How long connecting, or waiting for a pooled connection, may take.
const TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Errors

#[derive(Clone, Debug)]
pub enum Error {
    /// Sent by the server.
    Database { code: String, message: String },
    RowNotFound,
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Database { message, .. } => write!(f, "error returned from database: {message}"),
            Error::RowNotFound => f.write_str("no rows returned by a query that expected to return at least one row"),
            Error::Other(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

impl From<tokio_postgres::Error> for Error {
    fn from(e: tokio_postgres::Error) -> Error {
        if let Some(d) = e.as_db_error() {
            return Error::Database { code: d.code().code().to_string(), message: d.message().to_string() };
        }
        // tokio-postgres keeps the reason in the source only.
        let mut msg = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            msg += &format!(": {s}");
            src = s.source();
        }
        Error::Other(msg)
    }
}

/// The Postgres error code and message, if the server sent the error.
pub fn pg_error(err: &Error) -> Option<(String, String)> {
    match err {
        Error::Database { code, message } => Some((code.clone(), message.clone())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Connecting

/// Query parameters of a URL that tokio-postgres reads itself.
const DRIVER_KEYS: &[&str] = &["user", "password", "dbname", "application_name", "sslnegotiation",
    "connect_timeout", "tcp_user_timeout", "keepalives", "keepalives_idle", "keepalives_interval", "keepalives_retries",
    "target_session_attrs", "channel_binding", "load_balance_hosts"];

/// Reads a URL the way sqlx does: every sslmode, unknown parameters ignored,
/// parameters over the URL's own parts, and those over PG* variables.
fn config(url: &str) -> Res<UrlParts> {
    read_url(url, |k| std::env::var(k).ok())
}

/// Percent-encoded; tokio-postgres does not read '+' as a space.
fn encode(v: &str) -> String {
    url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>().replace('+', "%20")
}

/// Where a server on this machine listens: its socket directory if there is one.
fn default_host(port: &str) -> &'static str {
    ["/var/run/postgresql", "/private/tmp", "/tmp"].into_iter()
        .find(|d| std::path::Path::new(d).join(format!(".s.PGSQL.{port}")).exists()).unwrap_or("localhost")
}

fn read_url(url: &str, env: impl Fn(&str) -> Option<String>) -> Res<UrlParts> {
    let bad = |e: String| Error::Other(format!("error with configuration: {e}"));
    let u = url::Url::parse(url).map_err(|e| bad(e.to_string()))?;
    let mut mode = env("PGSSLMODE");
    let mut root = env("PGSSLROOTCERT");
    let mut client = [env("PGSSLCERT"), env("PGSSLKEY")];
    // The driver adds host and port parameters to the URL's instead of
    // replacing them, so it gets the final ones only, as parameters.
    let mut host = u.host_str().filter(|h| !h.is_empty()).map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string());
    let mut port = u.port().map(|p| p.to_string());
    let mut addr = None;
    let mut options: Vec<String> = env("PGOPTIONS").into_iter().collect();
    let mut keep = Vec::new();
    for (k, v) in u.query_pairs() {
        match &*k {
            "sslmode" | "ssl-mode" => mode = Some(v.into_owned()),
            "sslrootcert" | "ssl-root-cert" | "ssl-ca" => root = Some(v.into_owned()),
            "sslcert" | "ssl-cert" => client[0] = Some(v.into_owned()),
            "sslkey" | "ssl-key" => client[1] = Some(v.into_owned()),
            "host" => host = Some(encode(&v)),
            "hostaddr" => addr = Some(encode(&v)),
            "port" => port = Some(v.into_owned()),
            "options" => options.push(v.into_owned()),
            k if k.starts_with("options[") && k.ends_with(']') => options.push(format!("-c {}={v}", &k[8..k.len() - 1])),
            k if DRIVER_KEYS.contains(&k) => keep.push(format!("{k}={}", encode(&v))),
            _ => {}
        }
    }
    let port = port.or_else(|| env("PGPORT")).unwrap_or_else(|| "5432".into());
    let host = host.or_else(|| addr.clone())
        .or_else(|| env("PGHOSTADDR").or_else(|| env("PGHOST")).map(|h| encode(&h)))
        .unwrap_or_else(|| encode(default_host(&port)));
    keep.push(format!("host={host}"));
    keep.push(format!("port={}", encode(&port)));
    if let Some(a) = addr {
        keep.push(format!("hostaddr={a}")); // host stays the name TLS checks
    }
    if !options.is_empty() {
        keep.push(format!("options={}", encode(&options.join(" "))));
    }
    let login = match (u.username(), u.password()) {
        ("", None) => String::new(),
        (user, None) => format!("{user}@"),
        (user, Some(pw)) => format!("{user}:{pw}@"),
    };
    let mode = mode.map_or(Ok(tls::Mode::Prefer), |m| tls::Mode::parse(&m)).map_err(bad)?;
    let mut c = Config::from_str(&format!("postgres://{login}/{}?{}", u.path().trim_start_matches('/'), keep.join("&")))
        .map_err(|e| bad(Error::from(e).to_string()))?;
    if c.get_password().is_none() {
        if let Some(p) = env("PGPASSWORD") {
            c.password(p);
        }
    }
    if c.get_user().is_none() {
        if let Some(v) = env("PGUSER") {
            c.user(v);
        }
    }
    if c.get_dbname().is_none() {
        if let Some(v) = env("PGDATABASE") {
            c.dbname(v);
        }
    }
    c.ssl_mode(mode.driver());
    Ok((c, mode, root, client))
}

/// One connection outside any pool.
pub async fn connect(url: &str) -> Res<PgConnection> {
    let (cfg, mode, root, [cert, key]) = config(url)?;
    let open = async {
        let c = if mode.driver() == tokio_postgres::config::SslMode::Disable {
            let (client, conn) = cfg.connect(NoTls).await?;
            PgConnection { client, task: tokio::spawn(async { drop(conn.await) }), stale: false }
        } else {
            let tls = tls::connector(mode, root.as_deref(), cert.as_deref(), key.as_deref()).map_err(Error::Other)?;
            let (client, conn) = cfg.connect(tls).await?;
            PgConnection { client, task: tokio::spawn(async { drop(conn.await) }), stale: false }
        };
        c.client.batch_execute(SESSION).await?;
        Ok(c)
    };
    tokio::time::timeout(TIMEOUT, open).await.unwrap_or_else(|_| Err(Error::Other("timed out connecting to the database".into())))
}

pub async fn close(c: PgConnection) {
    let PgConnection { client, task, .. } = c;
    drop(client); // tells the server goodbye; the task ends once it is sent
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

pub struct PgConnection {
    client: Client,
    task: JoinHandle<()>,
    stale: bool, // a transaction was left open: roll back before the next query
}

impl PgConnection {
    async fn run(&mut self, op: Op<'_>) -> Res<Vec<PgRow>> {
        if self.stale {
            self.client.batch_execute("ROLLBACK").await?;
            self.stale = false;
        }
        if op.mode == Mode::Raw {
            self.client.batch_execute(op.sql).await?;
            return Ok(vec![]);
        }
        let params: Vec<_> = op.params.iter().map(Param::typed).collect();
        let mut rows = pin!(self.client.query_typed_raw(op.sql, params).await?);
        let mut out = Vec::new();
        while let Some(r) = rows.next().await {
            out.push(PgRow(r?));
            if op.mode == Mode::First {
                break;
            }
        }
        Ok(out)
    }
}

pub async fn affected(c: &mut PgConnection, sql: &str, args: &[String]) -> Res<u64> {
    if c.stale {
        c.client.batch_execute("ROLLBACK").await?;
        c.stale = false;
    }
    let params: Vec<(&(dyn ToSql + Sync), Type)> = args.iter().map(|a| (a as &(dyn ToSql + Sync), Type::TEXT)).collect();
    Ok(c.client.execute_typed(sql, &params).await?)
}

/// A transaction was dropped open: roll back before the next query.
pub(super) fn abandon(c: &mut PgConnection) {
    c.stale = true;
}

// ---------------------------------------------------------------------------
// Pool

#[derive(Clone)]
pub struct PgPool(Arc<Pool>);

struct Pool {
    url: String,
    slots: Arc<Semaphore>, // closed = the pool is closed
    idle: Mutex<Vec<PgConnection>>,
}

/// Connects for a pool: waits, up to TIMEOUT, for a server that is starting up
/// (57P03) or out of connections (53300). sqlx also waits when the connection
/// is refused; here a server that is down fails at once.
async fn connect_retry(url: &str) -> Res<PgConnection> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut wait = Duration::from_millis(10);
    loop {
        match connect(url).await {
            Err(Error::Database { code, .. }) if matches!(code.as_str(), "57P03" | "53300") && tokio::time::Instant::now() + wait < deadline => {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(1));
            }
            r => return r,
        }
    }
}

pub async fn open_pool(url: &str) -> Res<PgPool> {
    let first = connect_retry(url).await?;
    Ok(PgPool(Arc::new(Pool {
        url: url.to_string(), slots: Arc::new(Semaphore::new(MAX_CONNECTIONS as usize)), idle: Mutex::new(vec![first]),
    })))
}

impl PgPool {
    pub async fn acquire(&self) -> Res<PoolConnection> {
        let slot = tokio::time::timeout(TIMEOUT, self.0.slots.clone().acquire_owned()).await
            .map_err(|_| Error::Other("pool timed out while waiting for an open connection".into()))?
            .map_err(|_| Error::Other("attempted to acquire a connection on a closed pool".into()))?;
        let idle = {
            let mut idle = self.0.idle.lock().unwrap();
            idle.retain(|c| !c.client.is_closed());
            idle.pop()
        };
        let conn = match idle {
            Some(c) => c,
            None => connect_retry(&self.0.url).await?,
        };
        Ok(PoolConnection { conn: Some(conn), pool: self.0.clone(), _slot: slot })
    }

    /// Waits for every connection to come back, then closes them.
    pub async fn close(&self) {
        let _all = self.0.slots.acquire_many(MAX_CONNECTIONS).await;
        self.0.slots.close();
        let idle = std::mem::take(&mut *self.0.idle.lock().unwrap());
        for c in idle {
            close(c).await;
        }
    }
}

/// A pooled connection; dropping it returns it to the pool.
pub struct PoolConnection {
    conn: Option<PgConnection>, // None only while dropping
    pool: Arc<Pool>,
    _slot: OwnedSemaphorePermit,
}

impl Drop for PoolConnection {
    fn drop(&mut self) {
        // A stale one is dropped instead: the server rolls back on disconnect.
        if let Some(c) = self.conn.take().filter(|c| !c.stale) {
            self.pool.idle.lock().unwrap().push(c);
        }
    }
}

impl Deref for PoolConnection {
    type Target = PgConnection;
    fn deref(&self) -> &PgConnection {
        self.conn.as_ref().unwrap()
    }
}

impl DerefMut for PoolConnection {
    fn deref_mut(&mut self) -> &mut PgConnection {
        self.conn.as_mut().unwrap()
    }
}

// ---------------------------------------------------------------------------
// Queries

#[derive(PartialEq)]
enum Mode {
    Raw, // simple protocol, no rows
    All,
    First,
}

pub struct Op<'q> {
    sql: &'q str,
    params: Vec<Param>,
    mode: Mode,
}

/// What a query runs on: a pool or one connection.
pub trait Executor<'e> {
    fn run(self, op: Op<'e>) -> BoxFuture<'e, Vec<PgRow>>;
}

impl<'e> Executor<'e> for &'e mut PgConnection {
    fn run(self, op: Op<'e>) -> BoxFuture<'e, Vec<PgRow>> {
        Box::pin(PgConnection::run(self, op))
    }
}

impl<'e> Executor<'e> for &'e PgPool {
    fn run(self, op: Op<'e>) -> BoxFuture<'e, Vec<PgRow>> {
        Box::pin(async move { PgConnection::run(&mut *self.acquire().await?, op).await })
    }
}

/// A parameter. Its Rust type decides the declared SQL type, as in sqlx, so
/// `$1::oid` with an i64 is a cast from bigint.
pub enum Param {
    Text(Option<String>),
    Char(i8),
    Int8(i64),
    Oid(u32),
}

impl Param {
    fn typed(&self) -> (&(dyn ToSql + Sync), Type) {
        match self {
            Param::Text(v) => (v, Type::TEXT),
            Param::Char(v) => (v, Type::CHAR),
            Param::Int8(v) => (v, Type::INT8),
            Param::Oid(v) => (v, Type::OID),
        }
    }
}

impl From<&str> for Param {
    fn from(v: &str) -> Param { Param::Text(Some(v.into())) }
}
impl From<&String> for Param {
    fn from(v: &String) -> Param { Param::Text(Some(v.clone())) }
}
impl From<String> for Param {
    fn from(v: String) -> Param { Param::Text(Some(v)) }
}
impl From<Option<String>> for Param {
    fn from(v: Option<String>) -> Param { Param::Text(v) }
}
impl From<i8> for Param {
    fn from(v: i8) -> Param { Param::Char(v) }
}
impl From<i64> for Param {
    fn from(v: i64) -> Param { Param::Int8(v) }
}
impl From<Oid> for Param {
    fn from(v: Oid) -> Param { Param::Oid(v.0) }
}

/// One or more statements without parameters (simple query protocol).
pub fn raw_sql(sql: &str) -> RawSql<'_> {
    RawSql(sql)
}

pub struct RawSql<'q>(&'q str);

impl<'q> RawSql<'q> {
    pub fn execute<'e, E: Executor<'e>>(self, db: E) -> BoxFuture<'e, Vec<PgRow>> where 'q: 'e {
        db.run(Op { sql: self.0, params: vec![], mode: Mode::Raw })
    }
}

pub fn query(sql: &str) -> Query<'_> {
    Query { sql, params: vec![] }
}

/// One statement, sent alone as an unnamed prepared statement.
pub fn unprepared(sql: &str) -> Query<'_> {
    query(sql)
}

pub struct Query<'q> {
    sql: &'q str,
    params: Vec<Param>,
}

impl<'q> Query<'q> {
    pub fn bind(mut self, v: impl Into<Param>) -> Self {
        self.params.push(v.into());
        self
    }

    pub fn execute<'e, E: Executor<'e>>(self, db: E) -> BoxFuture<'e, Vec<PgRow>> where 'q: 'e {
        self.fetch_all(db)
    }

    pub fn fetch_all<'e, E: Executor<'e>>(self, db: E) -> BoxFuture<'e, Vec<PgRow>> where 'q: 'e {
        db.run(Op { sql: self.sql, params: self.params, mode: Mode::All })
    }

    pub fn fetch_optional<'e, E: Executor<'e>>(self, db: E) -> BoxFuture<'e, Option<PgRow>> where 'q: 'e {
        let rows = db.run(Op { sql: self.sql, params: self.params, mode: Mode::First });
        Box::pin(async { Ok(rows.await?.pop()) })
    }
}

/// A query whose first column is the result.
pub fn query_scalar<T: FromSqlOwned + Send>(sql: &str) -> QueryScalar<'_, T> {
    QueryScalar(query(sql), PhantomData)
}

pub struct QueryScalar<'q, T>(Query<'q>, PhantomData<fn() -> T>);

impl<'q, T: FromSqlOwned + Send> QueryScalar<'q, T> {
    pub fn bind(self, v: impl Into<Param>) -> Self {
        QueryScalar(self.0.bind(v), PhantomData)
    }

    pub fn fetch_optional<'e, E: Executor<'e>>(self, db: E) -> BoxFuture<'e, Option<T>> where 'q: 'e {
        let row = self.0.fetch_optional(db);
        Box::pin(async { row.await?.map(|r| r.try_get(0)).transpose() })
    }

    pub fn fetch_one<'e, E: Executor<'e>>(self, db: E) -> BoxFuture<'e, T> where 'q: 'e, T: 'e {
        let v = self.fetch_optional(db);
        Box::pin(async { v.await?.ok_or(Error::RowNotFound) })
    }
}

// ---------------------------------------------------------------------------
// Rows

#[derive(Debug)]
pub struct PgRow(tokio_postgres::Row);

pub trait Row {
    /// The column at an index or with a name.
    fn try_get<T: FromSqlOwned, I: RowIndex + fmt::Display>(&self, i: I) -> Res<T>;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Row for PgRow {
    fn try_get<T: FromSqlOwned, I: RowIndex + fmt::Display>(&self, i: I) -> Res<T> {
        Ok(self.0.try_get(i)?)
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

/// An object id.
#[derive(Clone, Copy, Debug)]
pub struct Oid(pub u32);

impl<'a> tokio_postgres::types::FromSql<'a> for Oid {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Oid, Box<dyn std::error::Error + Sync + Send>> {
        u32::from_sql(ty, raw).map(Oid)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::OID
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_postgres::config::{Host, SslMode};

    #[test]
    fn urls_read_like_sqlx() {
        let (c, mode, root, _) = config("postgresql://u:p%40ss@ep-x.neon.tech/db?sslmode=verify-full&channel_binding=require&sslrootcert=/ca.pem&unknown=1&application_name=a+b").unwrap();
        assert_eq!(c.get_hosts(), [Host::Tcp("ep-x.neon.tech".into())]);
        assert_eq!((c.get_user(), c.get_password(), c.get_dbname()), (Some("u"), Some(&b"p@ss"[..]), Some("db")));
        assert_eq!(c.get_application_name(), Some("a b"));
        assert_eq!((mode, c.get_ssl_mode(), root.as_deref()), (tls::Mode::VerifyFull, SslMode::Require, Some("/ca.pem")));

        let (_, mode, ..) = config("postgres:///db?sslmode=disable").unwrap();
        assert_eq!(mode, tls::Mode::Disable);

        assert!(config("postgres://h/db?sslmode=nope").is_err());
        let (.., client) = config("postgres://h/db?sslcert=/c.pem&ssl-key=/k+1.pem").unwrap();
        assert_eq!(client, [Some("/c.pem".into()), Some("/k 1.pem".into())]);
        let env = |k: &str| match k { "PGSSLCERT" => Some("/ec.pem".into()), "PGSSLKEY" => Some("/ek.pem".into()), _ => None };
        let (.., client) = read_url("postgres://h/db?sslcert=/c.pem", env).unwrap();
        assert_eq!(client, [Some("/c.pem".into()), Some("/ek.pem".into())]);
    }

    /// The hosts, addresses and ports to try for a URL.
    fn place(url: &str, env: &[(&str, &str)]) -> (Vec<Host>, Vec<String>, Vec<u16>) {
        let (c, ..) = read_url(url, |k| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())).unwrap();
        (c.get_hosts().to_vec(), c.get_hostaddrs().iter().map(|a| a.to_string()).collect(), c.get_ports().to_vec())
    }

    #[test]
    fn one_place_to_connect_to() {
        let tcp = |h: &str| vec![Host::Tcp(h.into())];
        let unix = |p: &str| vec![Host::Unix(p.into())];
        let env = [("PGHOST", "env"), ("PGPORT", "7000")];
        // Parameters replace the URL's own host and port.
        assert_eq!(place("postgres://localhost/db?host=/cloudsql/x", &env), (unix("/cloudsql/x"), vec![], vec![7000]));
        assert_eq!(place("postgres://h:1/db?port=6000", &env), (tcp("h"), vec![], vec![6000]));
        assert_eq!(place("postgres://h/db?host=other", &[]), (tcp("other"), vec![], vec![5432]));
        assert_eq!(place("postgres://%2Fcloudsql%2Fx/db", &[]), (unix("/cloudsql/x"), vec![], vec![5432]));
        assert_eq!(place("postgres://[::1]:6000/db", &[]), (tcp("::1"), vec![], vec![6000]));
        assert_eq!(place("postgres://h/db?hostaddr=10.0.0.1", &[]), (tcp("h"), vec!["10.0.0.1".into()], vec![5432]));
        assert_eq!(place("postgres:///db?hostaddr=10.0.0.1", &env), (tcp("10.0.0.1"), vec!["10.0.0.1".into()], vec![7000]));
        // The environment, then this machine.
        assert_eq!(place("postgres:///db", &env), (tcp("env"), vec![], vec![7000]));
        let local = default_host("5432");
        assert_eq!(place("postgres:///db", &[]).0, if local.starts_with('/') { unix(local) } else { tcp(local) });

        let env = |k: &str| match k { "PGUSER" => Some("eu".into()), "PGDATABASE" => Some("ed".into()), "PGOPTIONS" => Some("-c a=1".into()), _ => None };
        let (c, ..) = read_url("postgres://h?options=-c%20b%3D2&options[statement_timeout]=5s", env).unwrap();
        assert_eq!((c.get_user(), c.get_dbname(), c.get_options()), (Some("eu"), Some("ed"), Some("-c a=1 -c b=2 -c statement_timeout=5s")));
        let (c, ..) = read_url("postgres://u@h/db", env).unwrap();
        assert_eq!((c.get_user(), c.get_dbname()), (Some("u"), Some("db")));
    }

    /// A server that refuses each connection with the next error code.
    async fn refuse(codes: &'static [&'static str]) -> (String, JoinHandle<usize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("postgres://u@{}/db?sslmode=disable", l.local_addr().unwrap());
        let served = tokio::spawn(async move {
            for code in codes {
                let (mut s, _) = l.accept().await.unwrap();
                let len = s.read_i32().await.unwrap() as usize;
                s.read_exact(&mut vec![0; len - 4]).await.unwrap();
                let body = format!("SFATAL\0C{code}\0Mno\0\0");
                s.write_u8(b'E').await.unwrap();
                s.write_i32(body.len() as i32 + 4).await.unwrap();
                s.write_all(body.as_bytes()).await.unwrap();
            }
            codes.len()
        });
        (url, served)
    }

    #[tokio::test]
    async fn pools_wait_for_a_busy_server() {
        let (url, served) = refuse(&["57P03", "53300", "28P01"]).await;
        let e = open_pool(&url).await.err().unwrap();
        assert_eq!(pg_error(&e), Some(("28P01".into(), "no".into())));
        assert_eq!(served.await.unwrap(), 3);
    }
}
