//! Planner: moves a database from one schema to another (port of
//! adapters/postgres/plan.go), on top of the pg-schema-diff port in crate::planner.

use super::{qname, quote_ident, read_catalog, sorted_keys, Catalog, Constraint, Declared, Res, Table, TempDB, DEFAULT_SCHEMA};
use crate::db::{self, Row};
use crate::model::{self, Error, Errors, Kind};
use crate::planner::{self, escape_identifier as escape};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// One execution unit of a plan.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Step {
    pub online: bool, // runs outside the transaction
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub node: String, // online steps: the index node
    #[serde(default, serialize_with = "crate::model::nil_vec", deserialize_with = "crate::model::null_vec")]
    pub statements: Vec<String>, // without trailing semicolons
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hazards: Vec<String>,
}

/// A named risk that needs approval (AP-3).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hazard {
    #[serde(rename = "type")]
    pub typ: String,
    pub message: String,
}

/// Moves a database from one schema to another.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default, serialize_with = "crate::model::nil_vec", deserialize_with = "crate::model::null_vec")]
    pub steps: Vec<Step>,
    #[serde(default, serialize_with = "crate::model::nil_vec", deserialize_with = "crate::model::null_vec")]
    pub hazards: Vec<Hazard>,
    pub cost: String,
    #[serde(default, rename = "recreated", skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<String>, // dependents dropped and recreated (AP-4)
}

impl Plan {
    /// Whether the plan does nothing.
    pub fn empty(&self) -> bool {
        self.steps.iter().all(|s| s.statements.is_empty())
    }

    /// The plan as a script with step headers.
    pub fn sql(&self) -> String {
        let mut b = String::new();
        let n = self.steps.len();
        for (i, s) in self.steps.iter().enumerate() {
            if s.online {
                b += &format!("-- step {} of {n} · outside transaction (@rizome:online)\n", i + 1);
                for st in &s.statements {
                    b += &format!("{st};\n");
                }
                continue;
            }
            b += &format!("-- step {} of {n} · one transaction\nBEGIN;\n", i + 1);
            for st in &s.statements {
                b += &format!("{st};\n");
            }
            b += "COMMIT;\n";
        }
        b
    }
}

const MAX_IDENT: usize = 63;

// Plan error codes.
pub const CODE_PLAN_FAILED: &str = "PLAN_FAILED";
pub const CODE_PLAN_INVALID: &str = "PLAN_INVALID";

static CREATE_INDEX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?is)^\s*CREATE\s+(UNIQUE\s+)?INDEX\s+(CONCURRENTLY\s+)?(IF NOT EXISTS\s+)?("?[^\s"]+"?(\."?[^\s"]+"?)?)\s+ON\s+(?:ONLY\s+)?("?[^\s"(]+"?(\."?[^\s"(]+"?)?)"#).unwrap());
static EXT_UPDATE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)^\s*ALTER\s+EXTENSION\s+\S+\s+UPDATE").unwrap());
static EXT_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)^(\s*CREATE\s+EXTENSION\s.*?)\s+VERSION\s+"[^"]*""#).unwrap());

fn sort_hazards(h: &mut [Hazard]) {
    h.sort_by(|a, b| (a.typ.clone() + &a.message).cmp(&(b.typ.clone() + &b.message)));
}

/// Plans from -> to. from must be a scratch database holding the current
/// state (it is modified: the plan is executed on it to validate it). to
/// holds the desired state. declared decides constraint folding (see
/// read_catalog) on both sides. online lists index nodes to build
/// CONCURRENTLY in their own steps.
pub async fn make_plan(from: &TempDB, to: &TempDB, declared: Declared<'_>, online: &BTreeSet<String>, renames: &BTreeMap<String, String>) -> Result<Plan, Errors> {
    let fail = |err: String| vec![Error { code: CODE_PLAN_FAILED.into(), msg: err, fix: "report this plan failure; the schemas involved build fine on their own".into(), ..Default::default() }];
    let to_cat = read_catalog(&to.db, declared).await.map_err(|e| fail(e.to_string()))?;
    let mut renamed = Vec::new();
    if !renames.is_empty() {
        let before = read_catalog(&from.db, declared).await.map_err(|e| fail(e.to_string()))?;
        renamed = rename_statements(&from.db, &before, &to_cat, renames).await.map_err(|e| fail(e.to_string()))?;
        for q in &renamed {
            db::raw_sql(q).execute(&from.db).await.map_err(|e| fail(format!("{q}: {e}")))?;
        }
    }
    let from_cat = read_catalog(&from.db, declared).await.map_err(|e| fail(e.to_string()))?;

    // Pass 1 (AP-4): drop dependents of nodes whose interface changes or
    // that go away; pass 2 recreates them.
    let changed: Vec<String> = from_cat.graph.nodes.iter()
        .filter(|(id, n)| to_cat.graph.nodes.get(*id).is_none_or(|m| m.iface != n.iface))
        .map(|(id, _)| id.clone()).collect(); // sorted
    let order = from_cat.graph.order().map_err(|e| fail(e.to_string()))?;
    let mut drop_set: BTreeMap<String, bool> = BTreeMap::new();
    let mut deps = Vec::new();
    for id in &changed {
        deps.extend(from_cat.graph.dependents(std::slice::from_ref(id)));
    }
    for id in deps {
        match from_cat.graph.nodes[&id].kind {
            Kind::View | Kind::Trigger => {
                drop_set.insert(id, true);
            }
            Kind::Index => {
                // Postgres would rebuild it inside the transaction; an online
                // index is dropped there and rebuilt CONCURRENTLY afterwards.
                let on = online.contains(&id);
                drop_set.insert(id, on);
            }
            Kind::Function => {
                if from_cat.functions[&id].lang == "sql" {
                    drop_set.insert(id, true);
                }
            }
            _ => {}
        }
    }
    let ran = renamed.len();
    let mut p = Plan { steps: vec![Step { statements: renamed, ..Default::default() }], ..Default::default() };
    for id in order.iter().rev() {
        if !drop_set.get(id).copied().unwrap_or(false) {
            continue;
        }
        let stmt = from_cat.drop_sql(id);
        if let Err(e) = db::raw_sql(&stmt).execute(&from.db).await {
            return Err(fail(format!("drop dependent {id}: {e}")));
        }
        p.steps[0].statements.push(stmt);
        p.dropped.push(id.clone());
    }
    p.dropped.sort();

    let mut schemas = BTreeSet::from([DEFAULT_SCHEMA.to_string()]);
    for c in [&from_cat, &to_cat] {
        for n in c.graph.nodes.values() {
            let rest = n.id.split_once(':').map_or("", |(_, r)| r);
            schemas.insert(rest.split('.').next().unwrap_or("").to_string());
        }
    }
    let schemas: Vec<String> = schemas.into_iter().collect();
    let gen = planner::generate(&from.db, &to.db, &schemas).await.map_err(|e| fail(e.to_string()))?;

    let mut seen = BTreeSet::new();
    let mut add_hazard = |hazards: &mut Vec<Hazard>, h: Hazard| {
        if seen.insert(format!("{}|{}", h.typ, h.message)) {
            hazards.push(h);
        }
    };
    for s in &gen {
        let ddl = s.ddl.trim();
        let ddl = ddl.strip_suffix(';').unwrap_or(ddl);
        if EXT_UPDATE_RE.is_match(ddl) {
            continue; // extension versions follow the server, not the schema
        }
        let ddl = EXT_VERSION_RE.replace_all(ddl, "${1}").into_owned();
        let mut hz = Vec::new();
        let m = CREATE_INDEX_RE.captures(&ddl);
        let group = |i: usize| m.as_ref().and_then(|m| m.get(i)).map_or("", |g| g.as_str());
        let goes_online = m.is_some() && online.contains(&index_id(group(4), group(6)));
        for h in &s.hazards {
            if goes_online && h.typ == "ACQUIRES_SHARE_LOCK" {
                continue; // built CONCURRENTLY instead
            }
            hz.push(h.typ.clone());
            add_hazard(&mut p.hazards, Hazard { typ: h.typ.clone(), message: h.message.clone() });
        }
        if m.is_some() {
            let id = index_id(group(4), group(6));
            if goes_online {
                let mut conc = CREATE_INDEX_RE.replace_all(&ddl, |c: &regex::Captures| c[0].replacen("INDEX ", "INDEX CONCURRENTLY ", 1)).into_owned();
                if !group(2).is_empty() {
                    conc = ddl.clone();
                }
                p.steps.push(Step { online: true, node: id, statements: vec![conc], hazards: hz });
                continue;
            }
        }
        p.steps[0].statements.push(ddl);
        p.steps[0].hazards.extend(hz);
    }
    let n = p.steps.len();
    for i in 1..n {
        if from_cat.graph.nodes.contains_key(&p.steps[i].node) {
            let h = Hazard { typ: "INDEX_GAP".into(), message: format!("queries using {} run without it between step 1 and step {n}", p.steps[i].node) };
            add_hazard(&mut p.hazards, h);
        }
    }
    if p.steps[0].statements.is_empty() && p.steps.len() > 1 {
        p.steps.remove(0);
    }
    sort_hazards(&mut p.hazards);
    p.cost = cost(&p);

    // Validate: run the plan on the copy and compare every node with the target.
    if let Err(e) = p.run_on(from, ran).await {
        return Err(vec![Error { code: CODE_PLAN_INVALID.into(), msg: format!("plan fails on the scratch copy: {e}\n{}", p.sql()),
            fix: "update or drop the dependents the error names, then rizome check".into(), ..Default::default() }]);
    }
    let mut after = read_catalog(&from.db, declared).await.map_err(|e| fail(e.to_string()))?;
    // Function privileges (FN-6): pg-schema-diff does not plan them, and a
    // recreated function starts from the default, so compare after the DDL.
    let mut fix = Vec::new();
    for id in sorted_keys(&to_cat.functions) {
        let t = &to_cat.functions[&id];
        let Some(a) = after.functions.get(&id) else { continue };
        if a.acl == t.acl {
            continue;
        }
        let sig = id.strip_prefix("function:").unwrap_or(&id);
        fix.push(format!("REVOKE ALL ON FUNCTION {sig} FROM PUBLIC"));
        for e in a.grants() {
            let who = e.split_once('=').map_or(e.as_str(), |(w, _)| w);
            if who != "PUBLIC" {
                fix.push(format!("REVOKE ALL ON FUNCTION {sig} FROM {who}"));
            }
        }
        if t.acl.is_empty() {
            fix.push(format!("GRANT EXECUTE ON FUNCTION {sig} TO PUBLIC"));
        } else {
            fix.extend(t.grant_sql().into_iter().skip(1));
        }
    }
    if !fix.is_empty() {
        for q in &fix {
            if let Err(e) = db::raw_sql(q).execute(&from.db).await {
                return Err(fail(format!("{q}: {e}")));
            }
        }
        if p.steps[0].online {
            p.steps.insert(0, Step::default());
        }
        p.steps[0].statements.extend(fix);
        p.steps[0].hazards.push("AUTHZ_UPDATE".into());
        add_hazard(&mut p.hazards, Hazard { typ: "AUTHZ_UPDATE".into(), message: "function privileges change".into() });
        sort_hazards(&mut p.hazards);
        p.cost = cost(&p);
        after = read_catalog(&from.db, declared).await.map_err(|e| fail(e.to_string()))?;
    }
    let mut errs = Vec::new();
    for id in to_cat.graph.ids() {
        let want = &to_cat.graph.nodes[&id];
        if after.graph.nodes.get(&id).is_none_or(|a| a.def != want.def) {
            errs.push(Error { code: CODE_PLAN_INVALID.into(), node: id, msg: "after the plan, the node does not match the desired schema".into(),
                fix: "report this plan; it needs a manual step".into(), ..Default::default() });
        }
    }
    for id in after.graph.nodes.keys() {
        if !to_cat.graph.nodes.contains_key(id) {
            errs.push(Error { code: CODE_PLAN_INVALID.into(), node: id.clone(), msg: "after the plan, the node still exists".into(),
                fix: "report this plan; it needs a manual step".into(), ..Default::default() });
        }
    }
    if !errs.is_empty() {
        return Err(errs);
    }
    Ok(p)
}

struct Moved<'a> {
    table: &'a Table,
    name: &'a str,
    columns: BTreeMap<&'a str, &'a str>,
}

impl Moved<'_> {
    fn column<'b>(&'b self, old: &'b str) -> &'b str {
        self.columns.get(old).copied().unwrap_or(old)
    }

    fn constraint(&self, k: &Constraint) -> String {
        if k.name != default_name(&k.typ, &self.table.name, &k.col_names) {
            return k.name.clone();
        }
        let cols: Vec<String> = k.col_names.iter().map(|c| self.column(c).to_string()).collect();
        default_name(&k.typ, self.name, &cols)
    }
}

fn moves<'a>(before: &'a Catalog, renames: &'a BTreeMap<String, String>, wanted: &dyn Fn(&str) -> bool) -> Vec<(&'a str, Moved<'a>)> {
    let mut out: BTreeMap<&str, Moved> = BTreeMap::new();
    for (new, old) in renames {
        if let (Some(t), Some(name), true) = (before.tables.get(old), new.strip_prefix("table:"), wanted(new)) {
            if !before.tables.contains_key(new) {
                let name = &name[t.schema.len() + 1..];
                out.insert(new, Moved { table: t, name, columns: BTreeMap::new() });
            }
        }
    }
    for (new, old) in renames {
        let Some(rest) = new.strip_prefix("column:") else { continue };
        let Some((table, column)) = rest.rsplit_once('.') else { continue };
        let table = format!("table:{table}");
        let Some((key, source)) = renames.get_key_value(&table).map(|(k, _)| k.as_str())
            .and_then(|k| out.get(k).map(|m| (k, m.table)))
            .or_else(|| before.tables.get_key_value(&table).map(|(k, t)| (k.as_str(), t)))
        else { continue };
        let Some(from) = old.rsplit_once('.').map(|(_, c)| c) else { continue };
        if wanted(new) && source.columns.iter().any(|c| c.name == from) && source.columns.iter().all(|c| c.name != column) {
            let name = &key[key.find('.').map_or(0, |i| i + 1)..];
            out.entry(key).or_insert_with(|| Moved { table: source, name, columns: BTreeMap::new() }).columns.insert(from, column);
        }
    }
    out.into_iter().collect()
}

pub fn rename_sources(live: &Catalog, renames: &BTreeMap<String, String>, wanted: &dyn Fn(&str) -> bool) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (new, m) in moves(live, renames, wanted) {
        let renamed_table = new != m.table.id;
        if renamed_table {
            out.insert(m.table.id.clone());
        }
        let s = &m.table.schema;
        out.extend(m.table.constraints.iter()
            .filter(|k| [k.name.clone(), m.constraint(k)].iter().any(|n| wanted(&model::id(k.kind(), s, m.name, n))))
            .map(|k| k.id.clone()));
        let prefix = format!("{}.", model::id(Kind::Trigger, s, &m.table.name, ""));
        out.extend(live.triggers.keys()
            .filter(|id| id.strip_prefix(&prefix).is_some_and(|n| wanted(&model::id(Kind::Trigger, s, m.name, n))))
            .cloned());
        for c in &m.table.columns {
            let to = m.columns.get(c.name.as_str()).copied();
            let name = to.unwrap_or(&c.name);
            if (renamed_table || to.is_some()) && wanted(&model::id(Kind::Column, &m.table.schema, m.name, name)) {
                out.insert(c.id.clone());
            }
        }
    }
    out
}

async fn rename_statements(db: &db::PgPool, before: &Catalog, to: &Catalog, renames: &BTreeMap<String, String>) -> Res<Vec<String>> {
    let moved = moves(before, renames, &|id| to.graph.nodes.contains_key(id));
    let quoted = |schema: &str, name: &str| format!("{}.{}", escape(schema), escape(name));
    let (mut out, mut columns, mut constraints, mut sequences) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (key, m) in &moved {
        let (s, old) = (&m.table.schema, &m.table.name);
        if old != m.name {
            out.push(format!("ALTER TABLE {} RENAME TO {}", quoted(s, old), escape(m.name)));
        }
        for (from, new) in &m.columns {
            columns.push((model::id(Kind::Column, s, m.name, new),
                format!("ALTER TABLE {} RENAME COLUMN {} TO {}", quoted(s, m.name), escape(from), escape(new))));
        }
        let kept: BTreeSet<&str> = to.tables.get(*key).map(|t| t.constraints.iter()
            .chain(t.columns.iter().flat_map(|c| &c.inline)).map(|k| k.name.as_str()).collect()).unwrap_or_default();
        for k in m.table.constraints.iter().chain(m.table.columns.iter().flat_map(|c| &c.inline)) {
            let new = m.constraint(k);
            if new != k.name && !kept.contains(k.name.as_str()) {
                constraints.push(((k.name.clone(), m.name), format!("ALTER TABLE {} RENAME CONSTRAINT {} TO {}", quoted(s, m.name), escape(&k.name), escape(&new))));
            }
        }
        for r in db::query("SELECT s.relname::text, a.attname::text FROM pg_depend d
            JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
            JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
            WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.deptype = 'a'
            AND d.refobjid = to_regclass($1)")
            .bind(quoted(s, old)).fetch_all(db).await? {
            let (name, col): (String, String) = (r.try_get(0)?, r.try_get(1)?);
            let (a, b) = (default_name("s", old, std::slice::from_ref(&col)), default_name("s", m.name, &[m.column(&col).to_string()]));
            if name == a && a != b {
                sequences.push(((a.clone(), m.name), format!("ALTER SEQUENCE {} RENAME TO {}", quoted(s, &a), escape(&b))));
            }
        }
    }
    columns.sort();
    constraints.sort();
    sequences.sort();
    out.extend(columns.into_iter().map(|(_, q)| q));
    out.extend(constraints.into_iter().chain(sequences).map(|(_, q)| q));
    Ok(out)
}

fn default_name(contype: &str, table: &str, cols: &[String]) -> String {
    let label = match contype {
        "p" => "pkey",
        "u" => "key",
        "c" => "check",
        "x" => "excl",
        "f" => "fkey",
        _ => "seq",
    };
    let col = if contype == "p" || (contype == "c" && cols.len() != 1) { String::new() } else { cols.join("_") };
    let room = MAX_IDENT - label.len() - 1 - usize::from(!col.is_empty());
    let (mut n, mut m) = (table.len(), col.len());
    while n + m > room {
        if n > m {
            n -= 1;
        } else {
            m -= 1;
        }
    }
    let mut name = table[..table.floor_char_boundary(n)].to_string();
    if !col.is_empty() {
        name += "_";
        name += &col[..col.floor_char_boundary(m)];
    }
    format!("{name}_{label}")
}

/// Names the index node of a CREATE INDEX. An unqualified index name lives
/// in its table's schema.
fn index_id(name: &str, table: &str) -> String {
    let mut name = name.replace('"', "");
    if !name.contains('.') {
        let table = table.replace('"', "");
        let schema = table.split_once('.').map_or(DEFAULT_SCHEMA, |(s, _)| s);
        name = format!("{schema}.{name}");
    }
    format!("index:{name}")
}

fn cost(p: &Plan) -> String {
    let mut parts = Vec::new();
    let online = p.steps.iter().filter(|s| s.online).count();
    if p.empty() {
        return "nothing to do".into();
    } else if online == 0 {
        parts.push("catalog-only · 1 transaction".to_string());
    } else {
        parts.push(format!("1 transaction + {online} online step(s)"));
    }
    if p.hazards.iter().any(|h| h.typ == "IMPACTS_DATABASE_PERFORMANCE" && h.message.to_lowercase().contains("rewrite")) {
        parts.push("may rewrite a table".into());
    }
    if !p.dropped.is_empty() {
        parts.push(format!("{} dependent(s) recreated", p.dropped.len()));
    }
    parts.join(" · ")
}

impl Plan {
    /// Executes the plan on the scratch copy (pass-1 drops already ran).
    /// Inside the transaction step, a statement that fails is retried after
    /// the others, and the order that worked becomes the plan's order:
    /// pg-schema-diff can emit a BEGIN ATOMIC function before a table its body reads.
    async fn run_on(&mut self, db: &TempDB, renamed: usize) -> Result<(), String> {
        let ran = renamed + self.dropped.len();
        for (i, s) in self.steps.iter_mut().enumerate() {
            if s.online {
                for st in &s.statements {
                    if let Err(e) = db::raw_sql(st).execute(&db.db).await {
                        return Err(format!("{}: {e}", first_line(st)));
                    }
                }
                continue;
            }
            let skip = if i == 0 { ran } else { 0 };
            let mut done = s.statements[..skip].to_vec();
            let mut pending = s.statements[skip..].to_vec();
            let mut last_err = String::new();
            while !pending.is_empty() {
                let mut next = Vec::new();
                for st in &pending {
                    if let Err(e) = db::raw_sql(st).execute(&db.db).await {
                        next.push(st.clone());
                        last_err = format!("{}: {e}", first_line(st));
                        continue;
                    }
                    done.push(st.clone());
                }
                if next.len() == pending.len() {
                    return Err(last_err);
                }
                pending = next;
            }
            s.statements = done;
        }
        Ok(())
    }
}

impl Catalog {
    /// Drops one dependent (views, triggers, SQL functions).
    pub fn drop_sql(&self, id: &str) -> String {
        if let Some(v) = self.views.get(id) {
            return format!("DROP VIEW {}", qname(&v.schema, &v.name));
        }
        if let Some(tg) = self.triggers.get(id) {
            let t = &self.tables[&tg.table];
            return format!("DROP TRIGGER {} ON {}", quote_ident(&id[id.rfind('.').map_or(0, |i| i + 1)..]), qname(&t.schema, &t.name));
        }
        if self.functions.contains_key(id) {
            let rest = id.strip_prefix("function:").unwrap_or(id);
            let (name, args) = rest.split_at(rest.find('(').unwrap_or(rest.len()));
            let (schema, name) = name.split_once('.').unwrap_or((DEFAULT_SCHEMA, name));
            return format!("DROP FUNCTION {}.{}{args}", quote_ident(schema), quote_ident(name));
        }
        if let Some(s) = self.schemas.get(id) {
            return format!("DROP SCHEMA {}", quote_ident(&s.name));
        }
        if self.indexes.contains_key(id) {
            return format!("DROP INDEX {}", index_name(id));
        }
        String::new()
    }
}

pub(super) fn index_name(id: &str) -> String {
    let rest = id.strip_prefix("index:").unwrap_or(id);
    let (schema, name) = rest.split_once('.').unwrap_or((DEFAULT_SCHEMA, rest));
    qname(schema, name)
}

pub fn first_line(s: &str) -> String {
    match s.find('\n') {
        Some(i) => format!("{} ...", &s[..i]),
        None => s.to_string(),
    }
}
