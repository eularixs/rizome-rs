use super::*;
use crate::model::Pos;
use crate::postgres::{Catalog, Plan, Step};
use crate::state::NodeState;
use crate::tree::Change;
use std::collections::BTreeMap;

pub const CODE_OPERATION_BLOCKED: &str = "OPERATION_BLOCKED";

pub const OPERATION_RUN: &str = "run";
pub const OPERATION_DONE: &str = "already_run";
pub const OPERATION_NOT_NEEDED: &str = "not_needed";
pub const OPERATION_BLOCKED: &str = "blocked";

#[derive(Clone, Debug, Serialize)]
pub struct OperationUse {
    pub changeset: String,
    pub name: String,
    pub node: String,
    pub status: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

pub(super) fn operation_error(c: &Changeset) -> Errors {
    let Some(o) = &c.operation else { return vec![] };
    let bad = |msg: String, fix: String| vec![model::Error::new(postgres::CODE_OPERATION, &o.node, Pos { file: c.file.clone(), line: 0 },
        format!("operation {}: {msg}", o.name), fix)];
    let Some(n) = c.node(&o.node) else {
        return bad("its node is not changed by the changeset".into(), "name one of the changeset's nodes in node, then rizome change --update".into());
    };
    if o.from != n.base || o.to != n.new {
        return bad("from and to do not match the node block".into(), "rizome change --update".into());
    }
    if n.base == "-" {
        return bad("its node does not exist before the change, so there is nothing to convert".into(),
            "name a node that already exists, or use an override block".into());
    }
    if let Err(e) = postgres::override_statements(&o.sql) {
        return bad(format!("sql {e}"), format!("fix sql in {}", c.file));
    }
    if postgres::override_statements(&o.verify).map_or(true, |v| v.len() != 1) {
        return bad("verify must be one query".into(), "write one SELECT that returns true".into());
    }
    vec![]
}

pub(super) struct OperationFacts<'a> {
    pub changes: &'a [Change],
    pub stored: &'a BTreeMap<String, NodeState>,
    pub done: BTreeMap<String, String>,
    pub live: &'a Catalog,
    pub exists: &'a BTreeSet<String>,
    pub force: bool,
    pub db: &'a str,
}

pub(super) fn choose_operation<'a>(d: &'a Desired, f: &OperationFacts) -> (Option<&'a Changeset>, Vec<OperationUse>, Errors) {
    let all = &d.loaded.changesets;
    let mut chosen: Option<&Changeset> = None;
    let mut uses = Vec::new();
    let mut errs = Errors::new();
    for c in all {
        let Some(o) = c.operation.as_ref().filter(|o| c.node(&o.node).is_some()) else { continue };
        let have = f.stored.get(&o.node).map_or("-", |s| s.hash.as_str());
        let want = d.hashes.get(&o.node).map(String::as_str).filter(|h| !h.is_empty()).unwrap_or("-");
        if have == want || (want != o.to && !changeset::reaches(all, &o.node, &o.to, want)) {
            continue;
        }
        let live = f.live.graph.nodes.get(&o.node);
        let (status, reason) = if let Some(at) = f.done.get(&format!("{}/{}", c.slug, o.name)) {
            (OPERATION_DONE, format!("it ran on this database at {at}; it never runs twice"))
        } else if have == "-" {
            match (live, d.loaded.tree.nodes.get(&o.node)) {
                (None, _) if !f.exists.contains(&o.node) => (OPERATION_NOT_NEEDED, "the node does not exist on this database".into()),
                (Some(l), Some(n)) if l.def == n.def_str() => (OPERATION_NOT_NEEDED, "the node already matches the desired definition".into()),
                _ => (OPERATION_BLOCKED, "the node exists there but is not recorded".into()),
            }
        } else if have != o.from && (have == o.to || changeset::reaches(all, &o.node, &o.to, have)) {
            continue;
        } else if f.force {
            (OPERATION_NOT_NEEDED, "force always uses the generated plan".into())
        } else if have != o.from {
            (OPERATION_BLOCKED, format!("the node is at {have}, the operation starts from {}", o.from))
        } else if want != o.to {
            (OPERATION_BLOCKED, format!("the node would pass {} and become {want}", o.to))
        } else if let Some(first) = chosen {
            (OPERATION_BLOCKED, format!("the operation of {} runs in this apply", first.slug))
        } else if let Some(why) = uncovered(c, f.changes) {
            (OPERATION_BLOCKED, why)
        } else {
            let e = operation_error(c);
            if !e.is_empty() {
                errs.extend(e);
                continue;
            }
            chosen = Some(c);
            (OPERATION_RUN, String::new())
        };
        if status == OPERATION_BLOCKED {
            errs.push(model::Error::new(CODE_OPERATION_BLOCKED, &o.node, Pos { file: c.file.clone(), line: 0 },
                format!("operation {} of {} has not run on this database and cannot run in this apply: {reason}", o.name, c.slug),
                format!("first apply a ref or version that ends at {}: rizome apply --db {} --to <ref>", c.slug, f.db)));
        }
        uses.push(OperationUse { changeset: c.slug.clone(), name: o.name.clone(), node: o.node.clone(), status: status.into(), reason });
    }
    (chosen, uses, errs)
}

fn uncovered(c: &Changeset, changes: &[Change]) -> Option<String> {
    changes.iter()
        .find(|ch| c.node(&ch.id).is_none_or(|n| n.base != ch.base || n.new != ch.new || ch.op == "adopted"))
        .map(|ch| format!("other changes are pending: {}", ch.id))
}

pub(super) fn operation_plan(c: &Changeset, statements: Vec<String>) -> Plan {
    let step = Step { statements, hazards: vec![HAZARD_HAND_WRITTEN_SQL.into()], ..Default::default() };
    let mut p = Plan { steps: vec![step], cost: "one-time operation · 1 transaction".into(), ..Default::default() };
    add_hazards(&mut p, &[operation_hazard(c)]);
    p
}

pub(super) fn operation_hazard(c: &Changeset) -> postgres::Hazard {
    let name = c.operation.as_ref().map_or("", |o| o.name.as_str());
    hand_hazard(format!("rizome compares only the schema and the verify query, so data the operation {name} of {} changes or deletes is not checked", c.slug))
}

pub(super) fn operation_errors(c: &Changeset, mut errs: Errors) -> Errors {
    for e in &mut errs {
        if e.code == postgres::CODE_OVERRIDE {
            e.code = postgres::CODE_OPERATION.into();
            e.msg = e.msg.replace("override", "operation");
        } else if e.code != postgres::CODE_VERIFY {
            continue;
        }
        e.pos = Pos { file: c.file.clone(), line: 0 };
        e.fix = format!("fix the operation block in {} until rizome verify passes; nothing was changed", c.file);
    }
    errs
}
