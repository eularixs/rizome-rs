//! Driver: sqlx.

use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgQueryResult};
use sqlx::{ConnectOptions, Connection, Executor, Postgres};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context, Waker};

pub use sqlx::postgres::{types::Oid, PgRow};
pub use sqlx::{query, query_scalar, Error, PgConnection, PgPool, Row};

pub type PoolConnection = sqlx::pool::PoolConnection<Postgres>;

type Res<T> = Result<T, Error>;

/// One connection outside any pool.
pub async fn connect(url: &str) -> Res<PgConnection> {
    PgConnectOptions::from_str(url)?.disable_statement_logging().connect().await
}

pub async fn open_pool(url: &str) -> Res<PgPool> {
    let opts = PgConnectOptions::from_str(url)?.disable_statement_logging();
    PgPoolOptions::new().max_connections(super::MAX_CONNECTIONS).connect_with(opts).await
}

pub async fn close(c: PgConnection) {
    let _ = c.close().await;
}

/// A transaction was dropped open: roll back before the next query. sqlx's own
/// Transaction misses one case, a begin() cancelled after sending BEGIN (0.8.6
/// skips the rollback, as its transaction depth is still 0).
pub(super) fn abandon(c: &mut PgConnection) {
    // begin_with queues its statement on the first poll; whatever runs next on
    // the connection sends it and waits for it.
    let _ = c.begin_with("ROLLBACK").as_mut().poll(&mut Context::from_waker(Waker::noop()));
}

/// The Postgres error code and message, if the server sent the error.
pub fn pg_error(err: &Error) -> Option<(String, String)> {
    match err {
        Error::Database(d) => Some((d.code().map(|c| c.into_owned()).unwrap_or_default(), d.message().to_string())),
        _ => None,
    }
}

/// One statement, sent alone as an unnamed prepared statement.
pub fn unprepared(sql: &str) -> sqlx::query::Query<'_, Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sql).persistent(false)
}

/// sqlx::raw_sql with a boxed, Send execute. sqlx's own is a generic async fn,
/// and rustc cannot prove futures awaiting it are Send ("implementation of
/// Executor is not general enough"), which would rule out tokio::spawn.
pub struct RawSql<'q>(&'q str);

/// One or more statements without parameters (simple query protocol).
pub fn raw_sql(sql: &str) -> RawSql<'_> {
    RawSql(sql)
}

impl<'q> RawSql<'q> {
    pub fn execute<'e, E: Executor<'e, Database = Postgres>>(self, db: E) -> Pin<Box<dyn Future<Output = Res<PgQueryResult>> + Send + 'e>>
    where 'q: 'e {
        db.execute(sqlx::raw_sql(self.0))
    }
}

pub async fn affected(conn: &mut PgConnection, sql: &str, args: &[String]) -> Res<u64> {
    let mut query = unprepared(sql);
    for a in args {
        query = query.bind(a.clone());
    }
    Ok(query.execute(conn).await?.rows_affected())
}
