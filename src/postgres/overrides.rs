//! The override block of a changeset: hand-written SQL that must reach the
//! same end state (CS-5).

use super::lex::{lex, TokKind, Token};
use super::parse::split_statements;
use super::target::{state_ddl, write_state};
use super::{first_line, read_catalog_tx, read_only, Catalog, Declared, Managed, Record, Res, Session, STATE_SCHEMA};
use crate::db::{self, PgConnection};
use crate::model::{self, Errors};
use std::collections::BTreeSet;

/// An override block that cannot run or ends in another state.
pub const CODE_OVERRIDE: &str = "OVERRIDE_INVALID";
pub const CODE_OPERATION: &str = "OPERATION_INVALID";
pub const CODE_VERIFY: &str = "OPERATION_VERIFY_FAILED";

pub async fn verify_query(tx: &mut PgConnection, timeout: &str, query: &str) -> Result<bool, db::Error> {
    let rows = read_only(tx, timeout, &format!("SELECT ((\n{query}\n)::boolean)::text")).await?;
    Ok(rows.len() == 1 && rows[0] == "true")
}

pub fn words(statement: &str) -> String {
    let toks = lex(statement).unwrap_or_default();
    toks.iter().filter(|t| matches!(t.kind, TokKind::Ident | TokKind::Punct)).map(|t| t.val.as_str()).collect::<Vec<_>>().join(" ")
}

/// Splits hand-written SQL into single statements and refuses what cannot be
/// part of one transaction.
pub fn override_statements(src: &str) -> Result<Vec<String>, String> {
    let toks = lex(src).map_err(|e| format!("line {}: {}", e.line, e.msg))?;
    let mut out = Vec::new();
    for raw in split_statements(&toks) {
        let words: Vec<&Token> = raw.iter().filter(|t| t.kind != TokKind::Comment).collect();
        let Some(&head) = words.first() else { continue };
        let is = |i: usize, kw: &str| words.get(i).is_some_and(|t| t.is(kw));
        if ["begin", "start", "commit", "end", "rollback", "abort", "savepoint", "release"].iter().any(|k| head.is(k))
            || (head.is("prepare") && is(1, "transaction"))
            || (head.is("set") && (is(1, "transaction") || is(1, "session") && is(2, "characteristics")))
        {
            return Err(format!("line {}: transaction control ({}) is not allowed; hand-written SQL runs in one transaction", head.line, head.val.to_uppercase()));
        }
        if words.iter().any(|t| t.is("concurrently")) {
            return Err(format!("line {}: CONCURRENTLY is not allowed; hand-written SQL runs in one transaction", head.line));
        }
        out.push(src[head.start..words[words.len() - 1].end].to_string());
    }
    if out.is_empty() {
        return Err("it has no statements".into());
    }
    Ok(out)
}

/// What run_override needs to know about the database.
pub struct OverrideRun<'a> {
    pub statements: &'a [String],
    pub declared: Declared<'a>,
    pub managed: Option<&'a Managed>,
    pub recorded: &'a (dyn Fn(&str) -> bool + Sync), // nodes rizome manages before the run
    pub want: &'a Catalog,                           // the desired schema, read with managed
}

/// Runs the statements in the transaction of tx, one by one, and reports how
/// the result differs from the desired schema. The caller commits or rolls back.
pub async fn run_override(tx: &mut PgConnection, o: &OverrideRun<'_>) -> Res<Errors> {
    let before = read_catalog_tx(tx, o.declared, o.managed).await?;
    db::raw_sql("SET LOCAL search_path TO DEFAULT").execute(&mut *tx).await?;
    for q in o.statements {
        db::unprepared(q).execute(&mut *tx).await.map_err(|e| format!("{}: {e}", first_line(q)))?;
    }
    let after = read_catalog_tx(tx, o.declared, o.managed).await?;
    Ok(end_state(&before, &after, o.want, o.recorded))
}

fn end_state(before: &Catalog, after: &Catalog, want: &Catalog, recorded: &(dyn Fn(&str) -> bool + Sync)) -> Errors {
    let ids: BTreeSet<&String> = [before, after, want].iter().flat_map(|c| c.graph.nodes.keys()).collect();
    let def = |c: &Catalog, id: &str| c.graph.nodes.get(id).map(|n| n.def.clone()).unwrap_or_default();
    let mut errs = Errors::new();
    for id in ids {
        let msg = if want.graph.nodes.contains_key(id) {
            (!after.graph.nodes.contains_key(id) || def(after, id) != def(want, id))
                .then_some("after the override, the node does not match the desired schema")
        } else if recorded(id) {
            after.graph.nodes.contains_key(id).then_some("after the override, the node still exists")
        } else {
            (def(after, id) != def(before, id)).then_some("the override creates, changes or removes an object that is not in the desired schema")
        };
        if let Some(msg) = msg {
            errs.push(model::Error { code: CODE_OVERRIDE.into(), node: id.clone(), msg: msg.into(), ..Default::default() });
        }
    }
    errs
}

impl Session {
    /// Runs an override on the locked session in one transaction, and records
    /// the state only when the end state matches. Returns the mismatches.
    pub async fn execute_override(&mut self, o: &OverrideRun<'_>, rec: &Record) -> Res<Errors> {
        db::raw_sql(&state_ddl()).execute(&mut *self.conn).await.map_err(|e| format!("create {STATE_SCHEMA}: {e}"))?;
        const KEPT: &str = "nothing was changed: the transaction rolled back";
        let mut tx = db::begin(&mut self.conn).await?;
        let errs = run_override(&mut tx, o).await.map_err(|e| format!("{e} ({KEPT})"))?;
        if !errs.is_empty() {
            return Ok(errs);
        }
        if let Some(op) = &rec.operation {
            let msg = match verify_query(&mut tx, &rec.timeout, &op.verify).await {
                Ok(true) => None,
                Ok(false) => Some("the verify query does not return true".to_string()),
                Err(e) => Some(format!("the verify query fails: {e}")),
            };
            if let Some(msg) = msg {
                return Ok(vec![model::Error { code: CODE_VERIFY.into(), node: op.node.clone(), msg, ..Default::default() }]);
            }
        }
        let mut cat = read_catalog_tx(&mut tx, o.declared, Some(&rec.managed)).await?;
        write_state(&mut tx, &mut cat, rec, &[]).await?;
        tx.commit().await?;
        Ok(errs)
    }
}
