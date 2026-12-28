//! The Postgres driver, chosen by Cargo feature: `sqlx` (default) or
//! `tokio-postgres`. Both offer the same small surface, shaped like sqlx, and
//! give the same results; the rest of the crate never names a driver.
//!
//! With both features on, tokio-postgres wins, so asking for it is enough even
//! when another crate in the build keeps the default features.

#[cfg(feature = "tokio-postgres")]
#[path = "tokio_postgres.rs"]
mod driver;
#[cfg(feature = "tokio-postgres")]
mod tls;

#[cfg(all(feature = "sqlx", not(feature = "tokio-postgres")))]
#[path = "sqlx.rs"]
mod driver;

#[cfg(not(any(feature = "sqlx", feature = "tokio-postgres")))]
compile_error!("rizome needs a Postgres driver: enable the feature `sqlx` or `tokio-postgres`");

pub use driver::*;

use std::ops::{Deref, DerefMut};

/// Connections per pool, like the Go version.
const MAX_CONNECTIONS: u32 = 4;

/// Starts a transaction; dropping it without commit rolls back.
pub async fn begin(c: &mut PgConnection) -> Result<Transaction<'_>, Error> {
    // Built first, so a begin() cancelled after sending BEGIN rolls back too.
    let tx = Transaction { conn: c, done: false };
    raw_sql("BEGIN").execute(&mut *tx.conn).await?;
    Ok(tx)
}

pub struct Transaction<'c> {
    conn: &'c mut PgConnection,
    done: bool,
}

impl Transaction<'_> {
    pub async fn commit(mut self) -> Result<(), Error> {
        raw_sql("COMMIT").execute(&mut *self.conn).await?;
        self.done = true;
        Ok(())
    }

    pub async fn rollback(mut self) -> Result<(), Error> {
        raw_sql("ROLLBACK").execute(&mut *self.conn).await?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.done {
            driver::abandon(self.conn);
        }
    }
}

impl Deref for Transaction<'_> {
    type Target = PgConnection;
    fn deref(&self) -> &PgConnection {
        self.conn
    }
}

impl DerefMut for Transaction<'_> {
    fn deref_mut(&mut self) -> &mut PgConnection {
        self.conn
    }
}
