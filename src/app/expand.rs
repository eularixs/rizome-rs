use super::*;
use crate::model::Pos;
use crate::postgres::{Catalog, Column, ColumnFacts, ExpandColumn, ExpandRow, ExpandSpec, ExpandStatements, Hazard, Plan, Target};
use crate::tree::Change;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};

#[derive(Clone, Debug, Serialize)]
pub struct ExpandInfo {
    pub table: String,
    pub column: String,
    pub from: String,
    pub to: String,
    pub using: String,
    pub phase: String,
    pub rows_done: i64,
    #[serde(rename = "rows_estimate")]
    pub rows: i64,
    pub statements: ExpandStatements,
}

#[derive(Clone)]
pub(super) struct ExpandJob {
    spec: ExpandSpec,
    column: ExpandColumn,
    scratch: ExpandSpec,
    phase: String,
    done: i64,
}

impl ExpandJob {
    pub fn column(&self) -> &str {
        &self.spec.column
    }

    fn info(&self) -> ExpandInfo {
        let s = &self.spec;
        ExpandInfo { table: s.table.clone(), column: s.column.clone(), from: s.from.clone(), to: s.to.clone(), using: s.using.clone(),
            phase: self.phase.clone(), rows_done: self.done, rows: s.rows, statements: s.statements.clone() }
    }
}

impl From<ExpandRow> for ExpandInfo {
    fn from(r: ExpandRow) -> ExpandInfo {
        let s = r.spec;
        ExpandInfo { table: s.table, column: s.column, from: s.from, to: s.to, using: s.using, phase: r.phase, rows_done: r.rows_done, rows: s.rows,
            statements: s.statements }
    }
}

pub(super) struct ExpandPlan<'a> {
    pub d: &'a Desired,
    pub changes: &'a [Change],
    pub open: &'a [ExpandRow],
    pub skip_backfill: bool,
    pub t: &'a Target,
    pub major: i32,
    pub live: &'a Catalog,
    pub clone: &'a TempDB,
    pub want: &'a TempDB,
    pub declared: &'a (dyn Fn(&str) -> bool + Sync),
    pub renames: &'a BTreeMap<String, String>,
}

pub(super) fn expand_error(code: &str, node: &str, msg: impl Into<String>, fix: impl Into<String>) -> model::Error {
    model::Error::new(code, node, Pos::default(), msg, fix)
}

fn column_of<'a>(c: &'a Catalog, table: &str, name: &str) -> Option<&'a Column> {
    c.tables.get(table)?.columns.iter().find(|col| col.name == name)
}

fn in_expand_scope(id: &str, table: &str, expect: &BTreeMap<String, String>, catalogs: &[&Catalog]) -> bool {
    if expect.contains_key(id) || id == table {
        return true;
    }
    let name = table.strip_prefix("table:").unwrap_or(table);
    ["column:", "constraint:", "fk:", "trigger:", "policy:"].iter().any(|kind| id.starts_with(&format!("{kind}{name}.")))
        || catalogs.iter().any(|c| c.indexes.get(id).is_some_and(|ix| ix.table == table))
}

fn open_errors(a: &ExpandPlan, catalogs: &[&Catalog]) -> Errors {
    let mut errs = Errors::new();
    for row in a.open {
        let s = &row.spec;
        for ch in a.changes {
            if !in_expand_scope(&ch.id, &s.table, &s.expect, catalogs) || (ch.op != "removed" && a.d.hashes.get(&ch.id) == s.expect.get(&ch.id)) {
                continue;
            }
            let mut fix = format!("finish or abort the change of {} first", s.column);
            if row.phase == postgres::PHASE_SWAPPED {
                fix = "rizome apply --phase contract first".into();
            }
            let mut code = postgres::CODE_EXPAND_IN_PROGRESS;
            let mut msg = format!("{} has an open expand/contract change ({})", s.column, row.phase);
            if ch.id == s.column {
                code = postgres::CODE_EXPAND_SPEC_CHANGED;
                msg = format!("the files no longer match the open change ({})", row.phase);
            }
            errs.push(expand_error(code, &ch.id, msg, fix));
        }
    }
    errs
}

async fn candidates(a: &ExpandPlan<'_>, live: &Catalog, want: &Catalog) -> (Vec<ExpandColumn>, Errors) {
    let d = a.d;
    let annotated: BTreeMap<String, &model::Node> = d.loaded.schema.nodes.values().filter(|n| n.expand.is_some())
        .map(|n| (model::id(model::Kind::Column, &n.schema, &n.name, &n.sub), n)).collect();
    let resume: BTreeMap<&str, &ExpandRow> = a.open.iter().filter(|r| r.phase != postgres::PHASE_SWAPPED)
        .map(|r| (r.spec.column.as_str(), r)).collect();
    let mut ids: BTreeSet<&str> = annotated.keys().map(String::as_str).collect();
    ids.extend(resume.keys().copied());
    let mut out = Vec::new();
    let mut errs = Errors::new();
    let mut tables: BTreeMap<String, String> = BTreeMap::new();
    for id in ids {
        let row = resume.get(id);
        let n = annotated.get(id).and_then(|n| n.expand.as_ref());
        let Some(hash) = d.hashes.get(id).filter(|h| !h.is_empty()) else {
            if row.is_some() {
                errs.push(expand_error(postgres::CODE_EXPAND_SPEC_CHANGED, id, "the column is no longer in the desired schema",
                    "restore it, or abort the change"));
            }
            continue;
        };
        let (schema, rest) = id.strip_prefix("column:").unwrap_or(id).split_once('.').unwrap_or_default();
        let (table, name) = rest.split_once('.').unwrap_or_default();
        let table_id = model::id(model::Kind::Table, schema, table, "");
        let Some(want_col) = column_of(want, &table_id, name) else { continue };
        let live_col = column_of(live, &table_id, name);
        let mut c = ExpandColumn { node: id.to_string(), table_node: table_id.clone(), schema: schema.into(), table: table.into(), name: name.into(),
            to: want_col.typ.clone(), collation: want_col.collation.clone(), default: want_col.default.clone(), not_null: want_col.not_null,
            hash: hash.clone(), ..Default::default() };
        let mut refuse = |msg: String, fix: &str| errs.push(expand_error(postgres::CODE_EXPAND_REFUSED, id, msg, fix));
        let (old_column, old_table) = (a.renames.get(id), a.renames.get(&table_id));
        if (old_column.is_some() || old_table.is_some()) && live_col.is_none() {
            let was = old_column.map_or(id, String::as_str);
            let from = column_of(live, old_table.unwrap_or(&table_id), &was[was.rfind('.').map_or(0, |i| i + 1)..]);
            if from.is_some_and(|from| from.typ != want_col.typ) {
                refuse("the column is renamed and changes type in one step".into(), "rename in a separate apply");
            }
            continue;
        }
        if let Some(row) = row {
            let s = &row.spec;
            (c.from, c.using) = (s.from.clone(), s.using.clone());
            if let Some(x) = n {
                let mut same = postgres::canonical_type(&a.want.db, &x.from).await.is_ok_and(|from| from == s.from);
                if same && !x.using.is_empty() {
                    let with = ExpandColumn { using: x.using.clone(), ..c.clone() };
                    same = postgres::conversion(&a.want.db, &with).await.is_ok_and(|using| using == s.using);
                }
                if !same {
                    errs.push(expand_error(postgres::CODE_EXPAND_SPEC_CHANGED, id, "the @rizome:expand annotation changed",
                        "restore it, or abort the change"));
                    continue;
                }
            }
            if Some(hash) != s.expect.get(id) {
                continue;
            }
        } else {
            let (Some(live_col), Some(x)) = (live_col, n) else { continue };
            if live_col.typ == want_col.typ {
                continue;
            }
            let from = match postgres::canonical_type(&a.want.db, &x.from).await {
                Ok(from) => from,
                Err(e) => {
                    refuse(format!("expand from {}: {e}", x.from), "fix the annotation");
                    continue;
                }
            };
            if from != live_col.typ {
                refuse(format!("the annotation says from {from} but the column is {}", live_col.typ), "update or remove the annotation");
                continue;
            }
            c.from = from;
            let with = ExpandColumn { using: x.using.clone(), ..c.clone() };
            match postgres::conversion(&a.want.db, &with).await {
                Ok(using) => c.using = using,
                Err(e) => {
                    refuse(e, "fix the annotation or the type");
                    continue;
                }
            }
        }
        if let Some(prev) = tables.get(&table_id) {
            refuse(format!("two columns of one table ({prev})"), "change them in separate applies");
            continue;
        }
        tables.insert(table_id, id.to_string());
        out.push(c);
    }
    (out, errs)
}

impl Project {
    async fn expand_spec(&self, a: &ExpandPlan<'_>, c: &ExpandColumn, row: Option<&ExpandRow>, copied: &Catalog, want: &Catalog) -> Result<ExpandJob, Errors> {
        let refuse = |code: &str, msg: String, fix: &str| Err(vec![expand_error(code, &c.node, msg, fix)]);
        let read = |e: Box<dyn std::error::Error + Send + Sync>| fail(CODE_TARGET_DOWN, e.to_string(), "");
        let old = ExpandColumn { to: c.from.clone(), ..c.clone() };
        let source = postgres::inspect_column(&a.clone.db, copied, &old).await.map_err(read)?;
        let mut skip = a.skip_backfill;
        let target: Option<ColumnFacts> = match row {
            None => Some(postgres::inspect_column(&a.t.db, a.live, &old).await.map_err(read)?),
            Some(row) => {
                skip = row.spec.skip_backfill;
                None
            }
        };
        let facts = target.as_ref().unwrap_or(&source);
        let desired = postgres::inspect_column(&a.want.db, want, c).await.map_err(read)?;
        let mut problems: Vec<&str> = facts.refusals().iter().chain(desired.refusals()).map(String::as_str).collect();
        problems.dedup();
        if !problems.is_empty() {
            return refuse(postgres::CODE_EXPAND_REFUSED, problems.join("; "), "remove the object, or remove the annotation and accept the lock");
        }
        if facts.names() != desired.names() {
            return refuse(postgres::CODE_EXPAND_REFUSED, "the indexes, constraints or dependents of the column also change".into(),
                "apply the other changes first");
        }
        if !facts.has_key() {
            return refuse(postgres::CODE_EXPAND_NO_KEY, format!("{} has no primary key or unique index of NOT NULL columns", c.table_node),
                "add a primary key");
        }
        if row.is_none() {
            let msg = facts.sequence_problem(&a.t.db, c).await.map_err(read)?;
            if !msg.is_empty() {
                return refuse(postgres::CODE_EXPAND_REFUSED, msg, "keep the column serial with an integer type, or remove the sequence first");
            }
            if skip && c.not_null {
                return refuse(postgres::CODE_EXPAND_REFUSED, "--skip-backfill leaves old rows null, but the column is NOT NULL".into(),
                    "drop --skip-backfill");
            }
        }
        let mut spec = ExpandSpec::new(c, skip);
        let keep = a.d.keep_fn();
        let twins = self.build(a.major, &a.d.loaded.schema, keep.as_ref().map(|k| k as &(dyn Fn(&str) -> bool + Sync))).await?;
        drop(keep);
        let built = postgres::twin_defs(&twins.db, &mut spec, &desired).await;
        twins.drop_db().await;
        if let Err(e) = built {
            return refuse(postgres::CODE_EXPAND_REFUSED, format!("cannot build the twin indexes and constraints: {e}"),
                "apply the other changes first");
        }
        let mut scratch = spec.clone();
        scratch.build(c, &source, want, a.major);
        if let Some(row) = row {
            return Ok(ExpandJob { spec: row.spec.clone(), column: c.clone(), scratch, phase: row.phase.clone(), done: row.rows_done });
        }
        let taken = spec.name_taken(&a.t.db).await.map_err(read)?;
        if !taken.is_empty() {
            return refuse(postgres::CODE_EXPAND_REFUSED, format!("the name {taken} rizome needs is already used"), "rename that object");
        }
        let names = facts.names();
        spec.expect = a.d.hashes.iter()
            .filter(|(id, _)| in_expand_scope(id, &c.table_node, &BTreeMap::new(), &[want]) || names.contains(id))
            .map(|(id, h)| (id.clone(), h.clone())).collect();
        spec.watch = facts.watch();
        spec.build(c, facts, want, a.major);
        Ok(ExpandJob { spec, column: c.clone(), scratch, phase: postgres::PHASE_NONE.into(), done: 0 })
    }

    pub(super) async fn plan_expand(&self, a: ExpandPlan<'_>) -> Result<(Vec<ExpandJob>, Errors), Errors> {
        if a.open.is_empty() && a.d.loaded.schema.nodes.values().all(|n| n.expand.is_none()) {
            return Ok(Default::default());
        }
        let failed = |e: Box<dyn std::error::Error + Send + Sync>| fail(postgres::CODE_PLAN_FAILED, e.to_string(), "");
        let want = postgres::read_catalog(&a.want.db, Some(a.declared)).await.map_err(failed)?;
        let copied = postgres::read_catalog(&a.clone.db, Some(a.declared)).await.map_err(failed)?;
        if self.untrusted {
            for n in a.d.loaded.schema.nodes.values().filter(|n| n.expand.is_some()) {
                let table = model::id(model::Kind::Table, &n.schema, &n.name, "");
                let typ = |c| column_of(c, &table, &n.sub).map(|col| &col.typ);
                if typ(a.live).zip(typ(&want)).is_some_and(|(live, want)| live != want) {
                    return Err(untrusted_sql(format!("the @rizome:expand annotation of {}", model::id(model::Kind::Column, &n.schema, &n.name, &n.sub))));
                }
            }
        }
        let (columns, found) = candidates(&a, a.live, &want).await;
        let mut errs = open_errors(&a, &[a.live, &want]);
        errs.extend(found);
        let mut jobs = Vec::new();
        for c in &columns {
            if !errs.is_empty() {
                break;
            }
            let row = a.open.iter().find(|r| r.spec.column == c.node);
            match self.expand_spec(&a, c, row, &copied, &want).await {
                Ok(job) => jobs.push(job),
                Err(e) => errs.extend(e),
            }
        }
        if errs.is_empty() {
            for j in &jobs {
                if let Err(e) = j.scratch.scratch(&a.clone.db).await {
                    errs.push(expand_error(postgres::CODE_EXPAND_REFUSED, &j.spec.column,
                        format!("the change fails on a copy of the target: {e}"), "apply the other changes first"));
                }
            }
        }
        if errs.is_empty() && !jobs.is_empty() {
            let after = postgres::read_catalog(&a.clone.db, Some(a.declared)).await.map_err(failed)?;
            for j in &jobs {
                for id in j.spec.expect.keys() {
                    if after.graph.nodes.get(id).map(|n| &n.def) != want.graph.nodes.get(id).map(|n| &n.def) {
                        errs.push(expand_error(postgres::CODE_EXPAND_REFUSED, id, "the table has other changes than the column type",
                            "apply the other changes first"));
                    }
                }
            }
        }
        if !errs.is_empty() {
            jobs.clear();
        }
        Ok((jobs, errs))
    }

    pub(super) async fn check_expand(&self, l: &Loaded) -> Errors {
        let nodes: Vec<&model::Node> = l.schema.nodes.values().filter(|n| n.expand.is_some()).collect();
        if self.untrusted || nodes.is_empty() {
            return vec![];
        }
        let db = match self.build(self.cfg.major(), &l.schema, None).await {
            Ok(db) => db,
            Err(errs) => return errs,
        };
        let declared = |id: &str| l.schema.nodes.contains_key(id);
        let mut errs = Errors::new();
        match postgres::read_catalog(&db.db, Some(&declared)).await {
            Err(e) => errs = fail(postgres::CODE_PLAN_FAILED, e.to_string(), ""),
            Ok(cat) => {
                for n in nodes {
                    let Some(x) = &n.expand else { continue };
                    let table_id = model::id(model::Kind::Table, &n.schema, &n.name, "");
                    let Some(col) = column_of(&cat, &table_id, &n.sub) else { continue };
                    let mut c = ExpandColumn { schema: n.schema.clone(), table: n.name.clone(), name: n.sub.clone(), to: col.typ.clone(),
                        using: x.using.clone(), ..Default::default() };
                    let checked = match postgres::canonical_type(&db.db, &x.from).await {
                        Ok(from) => {
                            c.from = from;
                            postgres::conversion(&db.db, &c).await
                        }
                        Err(e) => Err(e),
                    };
                    if let Err(e) = checked {
                        errs.push(model::Error::new(postgres::CODE_EXPAND_REFUSED, &model::id(model::Kind::Column, &n.schema, &n.name, &n.sub),
                            n.pos.clone(), format!("@rizome:expand: {e}"), "fix the annotation or the type"));
                    }
                }
            }
        }
        db.drop_db().await;
        errs.sort_by(|a, b| a.node.cmp(&b.node));
        errs
    }
}

pub static EXPAND_SUGGEST_SIZE: AtomicI64 = AtomicI64::new(1 << 30);

impl Project {
    pub(super) async fn close_expand(&self, url: &str, o: &PlanOptions, command: &str) -> Result<ApplyResult, Errors> {
        if self.untrusted {
            let flag = if o.abort { "--abort" } else { "--phase contract" };
            return Err(untrusted_sql(format!("the recorded expand/contract statements of {flag}")));
        }
        let force = o.force_contract && o.allow_hazards.iter().any(|h| h == "all" || h == "DELETES_DATA");
        if o.force_contract && !force {
            return Err(fail(CODE_HAZARD, "DATA LOSS: DELETES_DATA: --force drops old values that have no new one",
                "approve it: --allow-hazards DELETES_DATA"));
        }
        let t = postgres::open_target(url).await
            .map_err(|e| fail(CODE_TARGET_DOWN, e.to_string(), "check the target URL and that the database is up"))?;
        let r = async {
            let mut sess = lock_target(&t).await?;
            let r = self.close_locked(&t, &mut sess, o, force, command).await;
            sess.unlock().await;
            r
        }
        .await;
        t.close().await;
        r
    }

    async fn close_locked(&self, t: &Target, sess: &mut postgres::Session, o: &PlanOptions, force: bool, command: &str)
        -> Result<ApplyResult, Errors> {
        let down = |e: String| fail(CODE_TARGET_DOWN, e, "");
        let major = {
            let mut c = t.db.acquire().await.map_err(|e| down(e.to_string()))?;
            postgres::server_major(&mut c).await.map_err(|e| down(e.to_string()))?
        };
        let (_, ts) = t.read().await.map_err(|e| down(e.to_string()))?;
        let open = t.expands().await.map_err(|e| down(e.to_string()))?;
        let mut plan = Plan { cost: "nothing to do".into(), ..Default::default() };
        let done = if o.abort { "aborted" } else { "contracted" };
        let rec = postgres::Record { actor: self.author(), command: command.into(), version: ts.version.clone(), snapshot: ts.snapshot.clone(),
            from: ts.snapshot.clone(), ..Default::default() };
        let mut rows: Vec<&ExpandRow> = open.iter().filter(|r| (r.phase == postgres::PHASE_SWAPPED) != o.abort).collect();
        if rows.is_empty() {
            rows = open.iter().collect();
        }
        let (mut expand, mut errors, mut applied) = (Vec::new(), Errors::new(), true);
        for row in rows {
            let run = postgres::ExpandRun { spec: row.spec.clone(), column: Default::default(), record: &rec, declared: None, last: false,
                force, batch_size: 0, batch_delay: Default::default(), hook: o.hook.clone() };
            let out = if o.abort { sess.abort(run).await } else { sess.contract(run).await };
            if let Err(e) = out {
                match e.downcast::<postgres::Rejected>() {
                    Ok(refused) => errors.extend(refused.0),
                    Err(e) => errors.push(model::Error::new(CODE_APPLY_FAILED, "", Pos::default(), e.to_string(),
                        "fix the cause, then run the same command again")),
                }
                applied = false;
                break;
            }
            let mut info = ExpandInfo::from(row.clone());
            info.phase = done.into();
            expand.push(info);
            plan.cost = format!("expand/contract: {done}");
        }
        Ok(ApplyResult { applied, plan: PlanResult { target: o.db.clone(), database: String::new(), major, current: ts, desired: None,
            drift: vec![], bases: None, changes: vec![], requirements: vec![], gates: vec![], plan: Some(plan), sql: String::new(),
            differs_from_reviewed: None, errors, warnings: vec![], overrides: vec![], operations: vec![], expand, jobs: vec![],
            options: o.clone(), suggest: vec![], pending_override: None, customs: Default::default() } })
    }

    pub(super) async fn suggest_expand(&self, desired: &Desired, changes: &[Change], t: &Target, live: &Catalog, want: &TempDB,
        declared: postgres::Declared<'_>) -> Errors {
        let changed: Vec<(&Change, &model::Node)> = changes.iter()
            .filter(|c| c.op == "changed" && c.id.starts_with("column:"))
            .filter_map(|c| desired.loaded.schema.nodes.get(&c.id).filter(|n| n.expand.is_none()).map(|n| (c, n)))
            .collect();
        let mut out = Errors::new();
        if changed.is_empty() {
            return out;
        }
        let Ok(want) = postgres::read_catalog(&want.db, declared).await else { return out };
        let size = EXPAND_SUGGEST_SIZE.load(Ordering::Relaxed);
        for (ch, n) in changed {
            let table = model::id(model::Kind::Table, &n.schema, &n.name, "");
            let (Some(from), Some(to)) = (column_of(live, &table, &n.sub), column_of(&want, &table, &n.sub)) else { continue };
            if from.typ == to.typ {
                continue;
            }
            let c = ExpandColumn { node: ch.id.clone(), table_node: table, schema: n.schema.clone(), table: n.name.clone(), name: n.sub.clone(),
                from: from.typ.clone(), to: from.typ.clone(), collation: from.collation.clone(), default: from.default.clone(),
                not_null: from.not_null, ..Default::default() };
            if !postgres::rewrites_large(&t.db, &c, &to.typ, size).await.unwrap_or(false) {
                continue;
            }
            let Ok(facts) = postgres::inspect_column(&t.db, live, &c).await else { continue };
            if !facts.refusals().is_empty() || !facts.has_key() {
                continue;
            }
            out.push(expand_error(postgres::CODE_EXPAND_SUGGESTED, &ch.id,
                format!("changing {} to {} rewrites a large table while it is locked", from.typ, to.typ),
                format!("add above the column: -- @rizome:expand from {}", from.typ)));
        }
        out
    }
}

pub(super) fn add_expand(jobs: &[ExpandJob], plan: &mut Plan, sql: &mut String) -> Vec<ExpandInfo> {
    let mut out = Vec::new();
    if jobs.is_empty() {
        return out;
    }
    let empty = plan.empty();
    for j in jobs {
        out.push(j.info());
        plan.hazards.extend(expand_hazards(&j.spec));
        *sql += &j.spec.script();
    }
    if empty {
        plan.cost = format!("expand/contract of {} column(s), in several transactions", jobs.len());
    }
    out
}

fn expand_hazards(s: &ExpandSpec) -> Vec<Hazard> {
    let hazard = |typ: &str, message: String| Hazard { typ: typ.into(), message };
    let mut out = vec![hazard(postgres::HAZARD_EXPAND_COMPAT, format!("{} changes from {} to {} by expand/contract: the table has an extra column during expand, then the new type and a new column order. The application must work with both types; cached plans and SELECT * can break. From the swap until contract, INSERT and COPY without a column list fail. While a unique twin index exists, INSERT ... ON CONFLICT can fail with a unique violation",
        s.column, s.from, s.to))];
    if s.skip_backfill {
        out.push(hazard(postgres::HAZARD_EXPAND_HIDDEN, format!("{}: old rows read as NULL after the swap until something fills them", s.column)));
        return out;
    }
    out.push(hazard(postgres::HAZARD_EXPAND_SPACE, format!("{}: every row is rewritten once; expect about one extra copy of the table and its indexes, plus WAL and replica lag", s.column)));
    if !s.triggers.is_empty() {
        out.push(hazard(postgres::HAZARD_EXPAND_TRIGGERS, format!("{}: the backfill fires the triggers {}", s.column, s.triggers.join(", "))));
    }
    out
}

pub(super) async fn run_expand(sess: &mut postgres::Session, r: &PlanResult, rec: postgres::Record, declared: postgres::Declared<'_>) -> postgres::Res<()> {
    let hold: BTreeSet<String> = r.jobs.iter().flat_map(|j| j.spec.expect.keys().cloned()).collect();
    let plan = r.plan.clone().unwrap_or_default();
    if !plan.empty() || r.changes.iter().any(|c| !hold.contains(&c.id)) {
        let first = postgres::Record {
            hold, version: r.current.version.clone(), snapshot: r.current.snapshot.clone(), plan_sql: plan.sql(), ..rec.clone()
        };
        sess.execute(&plan, &first, declared).await?;
    }
    let batch_size = if r.options.batch_size == 0 { 5000 } else { r.options.batch_size };
    for (i, j) in r.jobs.iter().enumerate() {
        sess.expand(postgres::ExpandRun { spec: j.spec.clone(), column: j.column.clone(), record: &rec, declared, last: i + 1 == r.jobs.len(),
            force: false, batch_size, batch_delay: r.options.batch_delay, hook: r.options.hook.clone() }).await?;
    }
    Ok(())
}
