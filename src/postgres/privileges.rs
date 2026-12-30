use super::catalog::{key, rows};
use super::{qname, quote_ident, user_schemas, Catalog, Function, PlanFix, Hazard, Publication, Res, ACL_NONE};
use crate::db::{self, PgConnection, PgPool, Row};
use crate::model::{self, Error, Errors, Kind, Schema};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Clone, Debug, Default)]
pub struct Privileges {
    pub object: String,
    pub acl: String,
    pub columns: BTreeMap<String, String>,
    pub(crate) public: &'static str,
    pub(crate) oid: i64,
}

pub type Managed = BTreeSet<String>;

pub(super) fn manages(m: Option<&Managed>, aspect: &str, id: &str) -> bool {
    m.is_none_or(|m| m.contains(&format!("{aspect} {id}")))
}

pub fn managed_by(s: &Schema) -> Managed {
    let mut m = Managed::new();
    for g in s.grants.iter().filter_map(|st| st.grant.as_ref()) {
        for id in &g.targets {
            let aspect = if !g.rls.is_empty() {
                "rls"
            } else if id.starts_with("column:") {
                "seq"
            } else {
                "acl"
            };
            m.insert(format!("{aspect} {id}"));
        }
    }
    for n in s.nodes.values().filter(|n| n.kind == Kind::Policy) {
        m.insert(format!("rls {}", n.parent));
    }
    m
}

pub fn add_managed(m: &mut Managed, id: &str, aspects: &str) {
    m.extend(aspects.split(',').filter(|a| !a.is_empty()).map(|a| format!("{a} {id}")));
}

pub(super) fn recorded(m: &Managed) -> BTreeMap<&str, String> {
    let mut out: BTreeMap<&str, String> = BTreeMap::new();
    for k in m {
        let (aspect, id) = k.split_once(' ').unwrap_or((k, ""));
        let v = out.entry(id).or_default();
        if !v.is_empty() {
            v.push(',');
        }
        v.push_str(aspect);
    }
    out
}

pub(super) fn acl_list(acl: &str, owner: &str) -> String {
    format!("coalesce((SELECT string_agg(DISTINCT e, ',' ORDER BY e) FROM (
        SELECT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(a.grantee)) END
               || '=' || a.privilege_type || CASE WHEN a.is_grantable THEN '*' ELSE '' END AS e
        FROM aclexplode({acl}) a WHERE a.grantee <> {owner}) x), '')")
}

pub(super) fn non_default(acl: String, def: &str) -> String {
    if acl == def {
        String::new()
    } else if acl.is_empty() {
        ACL_NONE.into()
    } else {
        acl
    }
}

pub(super) async fn read_privileges(c: &mut Catalog, conn: &mut PgConnection, cols: &HashMap<i64, HashMap<i32, (String, usize)>>) -> Res<()> {
    let us = user_schemas();
    for r in rows(conn, &format!("SELECT c.oid::bigint, {}
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'S') AND {us}", acl_list("c.relacl", "c.relowner"))).await? {
        let (oid, acl): (i64, String) = (r.try_get(0)?, r.try_get(1)?);
        let id = c.oids.get(&key("pg_class", oid, 0)).cloned().unwrap_or_default();
        c.add_privileges(id, Privileges { acl, oid, ..Default::default() });
    }
    for r in rows(conn, &format!("SELECT a.attrelid::bigint, a.attname::text, {}
        FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE a.attacl IS NOT NULL AND NOT a.attisdropped AND {us} ORDER BY 1, a.attnum", acl_list("a.attacl", "c.relowner"))).await? {
        let (rel, name, acl): (i64, String, String) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        let id = c.oids.get(&key("pg_class", rel, 0)).cloned().unwrap_or_default();
        if c.tables.get(&id).is_some_and(|t| c.hidden.contains(&model::id(Kind::Column, &t.schema, &t.name, &name))) {
            continue;
        }
        if let Some(p) = c.privs.get_mut(&id).filter(|_| !acl.is_empty()) {
            p.columns.insert(name, acl);
        }
    }
    for r in rows(conn, &format!("SELECT s.oid::bigint, d.refobjid::bigint, d.refobjsubid::int, s.relname::text, n.nspname::text, {}
        FROM pg_depend d JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S' JOIN pg_namespace n ON n.oid = s.relnamespace
        WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.deptype = 'a'",
        acl_list("s.relacl", "s.relowner"))).await? {
        let (oid, rel, num): (i64, i64, i32) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        let (name, schema, acl): (String, String, String) = (r.try_get(3)?, r.try_get(4)?, r.try_get(5)?);
        let Some((tid, i)) = cols.get(&rel).and_then(|m| m.get(&num)) else { continue };
        let col = &c.tables[tid].columns[*i];
        if col.seq == name {
            c.privs.insert(col.id.clone(), Privileges { object: format!("SEQUENCE {}", qname(&schema, &name)), acl, oid, ..Default::default() });
        }
    }
    let def = acl_list("acldefault('T', t.typowner)", "t.typowner");
    for r in rows(conn, &format!("SELECT t.oid::bigint, {}, {def}
        FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace WHERE t.typtype IN ('e', 'd') AND {us}",
        acl_list("coalesce(t.typacl, acldefault('T', t.typowner))", "t.typowner"))).await? {
        let (oid, acl, def): (i64, String, String) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        let id = c.oids.get(&key("pg_type", oid, 0)).cloned().unwrap_or_default();
        c.add_privileges(id, Privileges { acl: non_default(acl, &def), public: "USAGE", oid, ..Default::default() });
    }
    for r in rows(conn, &format!("SELECT n.oid::bigint, {} FROM pg_namespace n WHERE {us}", acl_list("n.nspacl", "n.nspowner"))).await? {
        let (oid, acl): (i64, String) = (r.try_get(0)?, r.try_get(1)?);
        let id = c.oids.get(&key("pg_namespace", oid, 0)).cloned().unwrap_or_default();
        c.add_privileges(id, Privileges { acl, oid, ..Default::default() });
    }
    for (id, f) in &c.functions {
        let object = format!("{} {}", f.kind().as_str().to_uppercase(), f.signature());
        c.privs.insert(id.clone(), Privileges { object, acl: f.acl.clone(), public: "EXECUTE", oid: f.oid, ..Default::default() });
    }
    Ok(())
}

impl Catalog {
    fn object_of(&self, id: &str) -> String {
        if let Some(t) = self.tables.get(id) {
            return format!("TABLE {}", qname(&t.schema, &t.name));
        }
        if let Some(v) = self.views.get(id).or_else(|| self.matviews.get(id)) {
            return format!("TABLE {}", qname(&v.schema, &v.name));
        }
        if let Some(s) = self.sequences.get(id) {
            return format!("SEQUENCE {}", qname(&s.schema, &s.name));
        }
        if let Some(e) = self.enums.get(id) {
            return format!("TYPE {}", qname(&e.schema, &e.name));
        }
        if let Some(d) = self.domains.get(id) {
            return format!("DOMAIN {}", qname(&d.schema, &d.name));
        }
        if let Some(s) = self.schemas.get(id) {
            return format!("SCHEMA {}", quote_ident(&s.name));
        }
        String::new()
    }

    fn add_privileges(&mut self, id: String, mut p: Privileges) {
        p.object = self.object_of(&id);
        if !p.object.is_empty() {
            self.privs.insert(id, p);
        }
    }

    pub(super) fn restrict(&mut self, m: Option<&Managed>) {
        for (id, p) in &mut self.privs {
            let aspect = if id.starts_with("column:") { "seq" } else { "acl" };
            if self.functions.contains_key(id) || manages(m, aspect, id) {
                continue;
            }
            self.unmanaged.insert(id.clone(), p.clone());
            p.acl.clear();
            p.columns.clear();
        }
        for (id, t) in &mut self.tables {
            if !manages(m, "rls", id) {
                t.rls.clear();
            }
        }
    }

    pub(super) fn acl(&self, id: &str) -> &str {
        self.privs.get(id).map_or("", |p| &p.acl)
    }

    pub(super) fn column_acl(&self, id: &str, column: &str) -> &str {
        self.privs.get(id).and_then(|p| p.columns.get(column)).map_or("", String::as_str)
    }

    pub(super) fn privilege_sql(&self, id: &str, keep: &dyn Fn(&str) -> bool) -> Vec<String> {
        if let Some(f) = self.functions.get(id) {
            return if f.acl.is_empty() { vec![] } else { Function::grant_sql(f) };
        }
        let mut out = Vec::new();
        let t = self.tables.get(id);
        if let Some(p) = self.privs.get(id) {
            out = p.statements(&p.object, &|col| t.is_none_or(|t| keep(&model::id(Kind::Column, &t.schema, &t.name, col))));
        }
        for col in t.iter().flat_map(|t| &t.columns) {
            if let Some(p) = self.privs.get(&col.id).filter(|_| keep(&col.id)) {
                out.extend(p.statements(&p.object, &|_| true));
            }
        }
        out
    }

    pub(super) fn sequence_warnings(&self, src: &Schema) -> Errors {
        let holders = |id: &str, privileges: &[&str]| -> BTreeSet<&str> {
            let Some(p) = self.privs.get(id) else { return BTreeSet::new() };
            p.columns.values().chain([&p.acl]).flat_map(|list| list.split(','))
                .filter_map(|e| e.split_once('='))
                .filter(|(_, p)| privileges.contains(&p.strip_suffix('*').unwrap_or(p)))
                .map(|(who, _)| who).collect()
        };
        let mut out = Errors::new();
        for (table_id, t) in &self.tables {
            let writers = holders(table_id, &["INSERT"]);
            if writers.is_empty() {
                continue;
            }
            for col in &t.columns {
                let mut seqs = Vec::new();
                if !col.seq.is_empty() {
                    seqs.push(col.id.clone());
                }
                seqs.extend(self.graph.uses(&col.id).iter().filter(|u| self.sequences.contains_key(*u)).cloned());
                for id in &seqs {
                    let usage = holders(id, &["USAGE", "UPDATE"]);
                    let name = self.sequences.get(id).map_or_else(|| qname(&t.schema, &col.seq), |s| qname(&s.schema, &s.name));
                    for who in &writers {
                        if usage.contains(who) || usage.contains("PUBLIC") {
                            continue;
                        }
                        let mut e = Error {
                            code: CODE_SEQUENCE_NOT_GRANTED.into(), node: col.id.clone(),
                            msg: format!("{who} may INSERT into {table_id} but may not use the sequence {name} that fills this column, so inserts that leave it out fail"),
                            fix: format!("add GRANT USAGE ON SEQUENCE {name} TO {who};"), ..Default::default()
                        };
                        if let Some(n) = src.nodes.get(&col.id) {
                            e.pos = n.pos.clone();
                        }
                        out.push(e);
                    }
                }
            }
        }
        out
    }
}

pub const CODE_SEQUENCE_NOT_GRANTED: &str = "SEQUENCE_NOT_GRANTED";

fn grant_statement(entry: &str, column: &str, object: &str) -> String {
    let (who, priv_) = entry.rsplit_once('=').unwrap_or((entry, ""));
    let mut q = format!("GRANT {}", priv_.strip_suffix('*').unwrap_or(priv_));
    if !column.is_empty() {
        q += &format!(" ({})", quote_ident(column));
    }
    q += &format!(" ON {object} TO {who}");
    if priv_.ends_with('*') {
        q += " WITH GRANT OPTION";
    }
    q
}

impl Privileges {
    fn entries(&self) -> impl Iterator<Item = &str> {
        self.acl.split(',').filter(|e| !e.is_empty() && *e != ACL_NONE)
    }

    pub(super) fn grants(&self, object: &str, keep_column: &dyn Fn(&str) -> bool) -> Vec<String> {
        let mut out: Vec<String> = self.entries().map(|e| grant_statement(e, "", object)).collect();
        for (col, list) in self.columns.iter().filter(|(col, _)| keep_column(col)) {
            out.extend(list.split(',').map(|e| grant_statement(e, col, object)));
        }
        out
    }

    pub(super) fn statements(&self, object: &str, keep_column: &dyn Fn(&str) -> bool) -> Vec<String> {
        let mut out = self.grants(object, keep_column);
        if !self.public.is_empty() && !self.acl.is_empty() {
            out.insert(0, format!("REVOKE ALL ON {object} FROM PUBLIC"));
        }
        out
    }

    fn grantees(&self) -> BTreeSet<String> {
        self.columns.values().flat_map(|l| l.split(',')).chain(self.entries())
            .filter_map(|e| e.rsplit_once('=')).map(|(who, _)| who.to_string()).collect()
    }
}

#[derive(Clone, Debug, Default)]
pub struct TargetFacts {
    pub declared: Managed,
    pub unmanaged: BTreeMap<String, Privileges>,
    pub defaults: BTreeMap<String, Vec<String>>,
    pub publications: BTreeMap<String, Publication>,
}

pub async fn default_grantees(db: &PgPool) -> Res<BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in db::query("SELECT DISTINCT d.defaclobjtype::text, coalesce(n.nspname::text, ''),
        CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(a.grantee)) END
        FROM pg_default_acl d LEFT JOIN pg_namespace n ON n.oid = d.defaclnamespace, aclexplode(d.defaclacl) a
        WHERE d.defaclrole = (SELECT oid FROM pg_roles WHERE rolname = current_user) AND a.grantee <> d.defaclrole
        ORDER BY 1, 2, 3").fetch_all(db).await? {
        let (typ, schema, who): (String, String, String) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        out.entry(format!("{typ} {schema}")).or_default().push(who);
    }
    Ok(out)
}

impl TargetFacts {
    fn defaults_for(&self, id: &str) -> Vec<String> {
        let (kind, rest) = id.split_once(':').unwrap_or((id, ""));
        let typ = match kind {
            "table" | "view" | "matview" => "r",
            "sequence" | "column" => "S",
            "function" | "procedure" => "f",
            "enum" | "domain" => "T",
            "schema" => "n",
            _ => "",
        };
        let schema = if kind == "schema" { "" } else { rest.split('.').next().unwrap_or("") };
        let mut out = self.defaults.get(&format!("{typ} ")).cloned().unwrap_or_default();
        if !schema.is_empty() {
            out.extend(self.defaults.get(&format!("{typ} {schema}")).into_iter().flatten().cloned());
        }
        out
    }
}

pub(super) fn privilege_fixes(before: &Catalog, after: &Catalog, to: &Catalog, facts: &TargetFacts, note: &mut Vec<Hazard>) -> Vec<PlanFix> {
    let mut out = Vec::new();
    for (id, want) in &to.privs {
        let Some(got) = after.privs.get(id) else { continue };
        let old = before.privs.get(id);
        let aspect = if id.starts_with("column:") { "seq" } else { "acl" };
        let mut declared = facts.declared.contains(&format!("{aspect} {id}"));
        if let Some(t) = to.tables.get(id).filter(|t| !t.parent.is_empty()) {
            declared = facts.declared.contains(&format!("acl {}", t.parent)) || facts.declared.contains(&format!("rls {}", t.parent));
        }
        let created = old.is_none_or(|o| o.oid != got.oid);
        let extra = if declared && created { facts.defaults_for(id) } else { vec![] };
        let mut sqls = Vec::new();
        if got.acl != want.acl || got.columns != want.columns || !extra.is_empty() {
            let have = got.grantees();
            let mut revoke = have.clone();
            revoke.extend(extra);
            if !want.public.is_empty() || revoke.contains("PUBLIC") {
                sqls.push(PlanFix::new(format!("REVOKE ALL ON {} FROM PUBLIC", got.object)));
            }
            for who in revoke.iter().filter(|w| *w != "PUBLIC") {
                sqls.push(PlanFix { sql: format!("REVOKE ALL ON {} FROM {who}", got.object), only_run: !have.contains(who) });
            }
            if want.acl.is_empty() && !want.public.is_empty() {
                sqls.push(PlanFix::new(format!("GRANT {} ON {} TO PUBLIC", want.public, got.object)));
            }
            sqls.extend(want.grants(&got.object, &|_| true).into_iter().map(PlanFix::new));
        }
        if let Some(keep) = facts.unmanaged.get(id).filter(|_| !declared && created && old.is_some()) {
            sqls.extend(keep.statements(&got.object, &|_| true).into_iter().map(|sql| PlanFix { sql, only_run: true }));
        }
        if sqls.is_empty() {
            continue;
        }
        let message = if to.functions.contains_key(id) { "function privileges change".to_string() } else { format!("{id} privileges change") };
        note.push(Hazard { typ: "AUTHZ_UPDATE".into(), message });
        out.extend(sqls);
    }
    out
}
