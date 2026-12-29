//! Choosing, planning and verifying the override block of a changeset (CS-5).

use super::*;
use crate::db;
use crate::model::Pos;
use crate::postgres::{Catalog, Managed, OperationRecord, OverrideRun, Plan, Step, STATEMENT_TIMEOUT};
use crate::tree::Change;
use std::collections::BTreeMap;

/// Whether a changeset's override block replaces the generated plan.
#[derive(Clone, Debug, Serialize)]
pub struct OverrideUse {
    pub changeset: String,
    pub used: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

pub(super) struct PendingOverride {
    pub changeset: Changeset,
    pub statements: Vec<String>,
    pub want: Catalog,
    pub managed: Managed,
    pub operation: Option<OperationRecord>,
}

/// Picks the changeset whose override covers exactly what is pending, and
/// explains every other override that touches a pending node.
pub(super) fn choose_override<'a>(all: &'a [Changeset], changes: &[Change], force: bool, untrusted: bool) -> (Option<&'a Changeset>, Vec<OverrideUse>) {
    let mut chosen: Option<&Changeset> = None;
    let mut uses = Vec::new();
    for c in all {
        if c.override_.is_none() || !changes.iter().any(|ch| c.node(&ch.id).is_some_and(|n| n.new == ch.new)) {
            continue;
        }
        let mut reason = if untrusted {
            "a project opened as untrusted never runs hand-written SQL".to_string()
        } else if force {
            "force always uses the generated plan".to_string()
        } else {
            mismatch(c, changes)
        };
        if let Some(first) = chosen.filter(|_| reason.is_empty()) {
            reason = format!("the override of {} is used", first.slug);
        }
        let used = reason.is_empty();
        if used {
            chosen = Some(c);
        }
        uses.push(OverrideUse { changeset: c.slug.clone(), used, reason });
    }
    (chosen, uses)
}

fn mismatch(c: &Changeset, changes: &[Change]) -> String {
    let pending: BTreeMap<&str, &Change> = changes.iter().map(|ch| (ch.id.as_str(), ch)).collect();
    for n in &c.nodes {
        let Some(ch) = pending.get(n.id.as_str()) else {
            return format!("{} of the changeset is not pending on the target", n.id);
        };
        if ch.base != n.base {
            return format!("the target is not at the base: {} is at {}, the changeset starts from {}", n.id, ch.base, n.base);
        }
        if ch.new != n.new {
            return format!("{} would become {}, the changeset ends at {}", n.id, ch.new, n.new);
        }
        if ch.op == "adopted" {
            return format!("the target is not at the base: {} already exists there", n.id);
        }
    }
    changes.iter().find(|ch| c.node(&ch.id).is_none()).map(|ch| format!("other changes are pending: {}", ch.id)).unwrap_or_default()
}

pub(super) fn override_errors(c: &Changeset, mut errs: Errors) -> Errors {
    for e in &mut errs {
        e.pos = Pos { file: c.file.clone(), line: 0 };
        e.fix = format!("fix the override block in {} until rizome verify passes; nothing was changed", c.file);
    }
    errs
}

pub(super) fn override_error(c: &Changeset, msg: String) -> Errors {
    override_errors(c, fail(postgres::CODE_OVERRIDE, msg, ""))
}

pub(super) fn override_statements(c: &Changeset) -> Result<Vec<String>, Errors> {
    postgres::override_statements(c.override_.as_ref().map(|o| o.sql.as_str()).unwrap_or(""))
        .map_err(|e| override_error(c, format!("override {e}")))
}

/// The generated plan with its steps replaced by the override's statements.
pub(super) fn override_plan(plan: Plan, c: &Changeset, statements: &[String], run: &CustomRun) -> Plan {
    let hazard = hand_hazard(format!("rizome compares only the schema, so data the override of {} changes or deletes is not checked", c.slug));
    let step = Step { statements: statements.to_vec(), hazards: vec![HAZARD_HAND_WRITTEN_SQL.into()], ..Default::default() };
    let mut p = Plan { steps: vec![step], hazards: plan.hazards, cost: plan.cost, dropped: vec![] };
    add_hazards(&mut p, &[&[hazard], run.hazards.as_slice()].concat());
    p
}

fn hand_error(c: &Changeset, errs: Errors) -> Errors {
    if c.operation.is_some() { operation_errors(c, errs) } else { errs }
}

impl Project {
    /// Runs every override added on the branch against a scratch copy of the
    /// base. An untrusted project gets the static checks only.
    pub(super) async fn verify_overrides(&self, b: &Branch) -> Result<(Vec<String>, Errors), Errors> {
        let mut verified = Vec::new();
        let mut found = Errors::new();
        for c in b.own.iter().filter(|c| c.override_.is_some() || c.operation.is_some()) {
            if let Some(ch) = b.changes.iter().find(|ch| c.node(&ch.id).is_none()) {
                let e = override_error(c, format!("an override must record every node the branch changes; {} is not in it", ch.id));
                found.extend(hand_error(c, e));
                continue;
            }
            let statements = if let Some(o) = &c.operation {
                let errs = operation_error(c);
                if !errs.is_empty() {
                    found.extend(errs);
                    continue;
                }
                postgres::override_statements(&o.sql).map_err(|e| override_error(c, format!("override {e}")))
            } else {
                override_statements(c)
            };
            let statements = match statements {
                Ok(s) => s,
                Err(e) => {
                    found.extend(e);
                    continue;
                }
            };
            if self.untrusted {
                if c.operation.is_some() {
                    found.extend(untrusted_sql(format!("the operation of {}", c.slug)));
                }
                continue;
            }
            let errs = self.verify_override(b, c, &statements).await?;
            if errs.is_empty() {
                verified.push(c.slug.clone());
            }
            found.extend(errs);
        }
        Ok((verified, found))
    }

    async fn verify_override(&self, b: &Branch, c: &Changeset, statements: &[String]) -> Result<Errors, Errors> {
        let major = self.cfg.major();
        let want = self.build(major, &b.cur.schema, None).await?;
        let base = match self.build(major, &b.base.schema, None).await {
            Ok(db) => db,
            Err(e) => {
                want.drop_db().await;
                return Err(e);
            }
        };
        let r = run_on_scratch(b, c, statements, &want, &base).await;
        base.drop_db().await;
        want.drop_db().await;
        r
    }
}

async fn run_on_scratch(b: &Branch, c: &Changeset, statements: &[String], want: &TempDB, base: &TempDB) -> Result<Errors, Errors> {
    let schemas = [&b.base.schema, &b.cur.schema];
    let declared = declared_in(&schemas);
    let want = postgres::read_catalog(&want.db, Some(&declared)).await.map_err(scratch_err)?;
    let recorded = |id: &str| b.base.tree.nodes.contains_key(id);
    let run = OverrideRun { statements, declared: Some(&declared), managed: None, recorded: &recorded, want: &want };
    let mut conn = base.db.acquire().await.map_err(scratch_err)?;
    let mut tx = db::begin(&mut conn).await.map_err(scratch_err)?;
    let r = postgres::run_override(&mut tx, &run).await;
    let found = match r {
        Ok(mut found) => {
            if let Some(o) = c.operation.as_ref().filter(|_| found.is_empty()) {
                if let Err(e) = postgres::verify_query(&mut tx, STATEMENT_TIMEOUT, &o.verify).await {
                    let msg = postgres::pg_error(&e).map(|(_, m)| m).unwrap_or_else(|| e.to_string());
                    found.push(model::Error { code: postgres::CODE_VERIFY.into(), node: o.node.clone(),
                        msg: format!("the verify query fails on a scratch copy of the base: {msg}"), ..Default::default() });
                }
            }
            override_errors(c, found)
        }
        Err(e) => override_error(c, format!("override fails on a scratch copy of the base: {e}")),
    };
    let _ = tx.rollback().await;
    Ok(hand_error(c, found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changeset::{NodeChange, Override};

    #[test]
    fn choose() {
        let c = [Changeset {
            slug: "a".into(), override_: Some(Override { sql: "x".into() }),
            nodes: vec![NodeChange { id: "table:public.t".into(), base: "1".into(), new: "2".into(), ..Default::default() }],
            ..Default::default()
        }];
        let change = |id: &str, base: &str, new: &str, op: &str| Change { id: id.into(), base: base.into(), new: new.into(), op: op.into(), change: String::new() };
        let mine = || change("table:public.t", "1", "2", "changed");
        let other = change("table:public.u", "-", "3", "created");
        for (changes, force, untrusted, reason) in [
            (vec![mine()], false, false, ""),
            (vec![mine()], true, false, "force always"),
            (vec![mine()], false, true, "untrusted"),
            (vec![mine(), other], false, false, "other changes are pending"),
            (vec![change("table:public.t", "0", "2", "changed")], false, false, "not at the base"),
            (vec![change("table:public.t", "1", "2", "adopted")], false, false, "already exists"),
        ] {
            let (chosen, uses) = choose_override(&c, &changes, force, untrusted);
            assert!(uses.len() == 1 && chosen.is_some() == reason.is_empty() && uses[0].used == reason.is_empty() && uses[0].reason.contains(reason),
                "{reason}: {uses:?}");
        }
    }
}
