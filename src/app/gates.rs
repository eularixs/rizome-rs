//! @rizome:assert data gates: queries that must return true on the target.

use super::*;
use crate::db::{self, PgPool, Row};
use crate::model::Kind;
use crate::postgres::{Catalog, STATEMENT_TIMEOUT};
use crate::tree::{Change, TreeNode};

pub const CODE_GATE: &str = "GATE_FAILED";

/// One @rizome:assert of a changed node.
#[derive(Clone, Debug, Serialize)]
pub struct Gate {
    pub node: String,
    pub sql: String,
    pub message: String,
}

pub(super) fn changed_gates(t: &Tree, changes: &[Change]) -> Vec<Gate> {
    let mut out: Vec<Gate> = changes.iter()
        .filter_map(|ch| t.nodes.get(&ch.id).map(|n| (ch, n)))
        .flat_map(|(ch, n)| n.gates.iter().map(|g| Gate { node: ch.id.clone(), sql: g.sql.clone(), message: g.message.clone() }))
        .collect();
    out.sort_by(|a, b| a.node.cmp(&b.node));
    out
}

pub(super) async fn run_gates(db: &PgPool, t: &Tree, changes: &[Change], live: &Catalog) -> (Vec<RequirementResult>, Errors) {
    let checked: Vec<Change> = changes.iter().filter(|ch| ch.op == "created" || ch.op == "changed").filter(|ch| {
        t.nodes.get(&ch.id).is_some_and(|n| {
            let rel = gate_relation(&ch.id, n);
            rel.is_empty() || live.graph.nodes.contains_key(rel)
        })
    }).cloned().collect();
    let mut results = Vec::new();
    let mut failed = Errors::new();
    for g in changed_gates(t, &checked) {
        let res = gate_passes(db, &g.sql, STATEMENT_TIMEOUT).await;
        let ok = matches!(res, Ok(true));
        results.push(RequirementResult { node: g.node.clone(), sql: g.sql, message: g.message.clone(), ok });
        if ok {
            continue;
        }
        let mut msg = g.message;
        if let Err(e) = res {
            msg += &format!(" ({e})");
        }
        failed.push(model::Error::new(CODE_GATE, &g.node, t.nodes[&g.node].pos.clone(), msg,
            "fix the data on the target so the query returns true; nothing was changed"));
    }
    (results, failed)
}

fn gate_relation<'a>(id: &'a str, n: &'a TreeNode) -> &'a str {
    if n.kind == Kind::Table {
        return id;
    }
    if n.parent.starts_with("table:") {
        return &n.parent;
    }
    if n.kind == Kind::Index {
        if let Some(u) = n.uses.iter().find(|u| u.starts_with("table:") || u.starts_with("matview:")) {
            return u;
        }
    }
    ""
}

fn gate_error(e: db::Error) -> String {
    db::pg_error(&e).map(|(_, message)| message).unwrap_or_else(|| e.to_string())
}

/// The query is wrapped as a scalar subquery and sent with the extended
/// protocol: it can only be one SELECT, which cannot end the transaction.
async fn gate_passes(db: &PgPool, query: &str, timeout: &str) -> Result<bool, String> {
    let mut conn = db.acquire().await.map_err(gate_error)?;
    let mut tx = db::begin(&mut conn).await.map_err(gate_error)?;
    db::raw_sql("SET TRANSACTION READ ONLY").execute(&mut *tx).await.map_err(gate_error)?;
    db::raw_sql(&format!("SET LOCAL statement_timeout = '{timeout}'")).execute(&mut *tx).await.map_err(gate_error)?;
    let query = query.trim();
    let wrapped = format!("SELECT (\n{}\n)", query.strip_suffix(';').unwrap_or(query));
    let row = db::query(&wrapped).fetch_optional(&mut *tx).await;
    let res = match row {
        Err(e) => Err(gate_error(e)),
        Ok(Some(r)) if r.len() != 1 => Err(format!("number of field descriptions must equal number of destinations, got {} and 1", r.len())),
        Ok(r) => Ok(r.is_some_and(|r| r.try_get::<Option<bool>, _>(0).ok().flatten() == Some(true))),
    };
    let _ = tx.rollback().await;
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn gate_queries() {
        let t = postgres::start_scratch("", 14).await.unwrap().create().await.unwrap();
        db::raw_sql("CREATE TABLE a (x int); CREATE SEQUENCE s;
            CREATE FUNCTION w() RETURNS boolean LANGUAGE sql AS 'INSERT INTO a VALUES (1) RETURNING true'")
            .execute(&t.db).await.unwrap();
        for (query, want) in [
            ("SELECT true", Some(true)),
            ("SELECT count(*) = 0 FROM a;", Some(true)),
            ("SELECT true -- trailing note", Some(true)),
            ("SELECT false", Some(false)),
            ("SELECT NULL::boolean", Some(false)),
            ("SELECT true WHERE false", Some(false)),
            ("SELECT 1", Some(false)),
            ("SELECT 't'", Some(false)),
            ("SELECT true, true", None),
            ("VALUES (true), (true)", None),
            ("true), (false", None),
            ("SELECT nope FROM a", None),
            ("SELECT w()", None),
            ("SELECT nextval('s') > 0", None),
            ("WITH d AS (DELETE FROM a RETURNING 1) SELECT true", None),
            ("INSERT INTO a VALUES (1) RETURNING true", None),
            ("SELECT true; SELECT true", None),
            ("true); COMMIT; CREATE TABLE evil (x int); SELECT (true", None),
            ("COMMIT", None),
            ("DO $$ BEGIN COMMIT; END $$", None),
            ("SELECT set_config('transaction_read_only', 'off', false) = 'off' AND w()", None),
        ] {
            let got = gate_passes(&t.db, query, STATEMENT_TIMEOUT).await;
            assert_eq!(got.clone().ok(), want, "{query}: {got:?}");
        }
        let n: i64 = db::query_scalar("SELECT (SELECT count(*) FROM a) + (SELECT count(*) FROM pg_class WHERE relname = 'evil')")
            .fetch_one(&t.db).await.unwrap();
        assert_eq!(n, 0, "a gate wrote something");
        let e = gate_passes(&t.db, "SELECT pg_sleep(5) IS NOT NULL", "200ms").await.unwrap_err();
        assert_eq!(e, "canceling statement due to statement timeout");
        assert_eq!(gate_passes(&t.db, "SELECT true", STATEMENT_TIMEOUT).await, Ok(true), "the connection still works");
        t.drop_db().await;
    }
}
