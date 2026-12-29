use super::catalog::{key, rows};
use super::{not_ext_member, qname, quote_ident, Catalog, Hazard, Res, DEFAULT_SCHEMA};
use crate::db::{PgConnection, Row};
use crate::gojson::J;
use crate::graph;
use crate::model::{self, Kind};
use crate::planner::escape_literal;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default)]
pub struct Publication {
    pub id: String,
    pub name: String,
    pub all_tables: bool,
    pub via_root: bool,
    pub publish: Vec<String>,
    pub schemas: Vec<String>,
    pub tables: Vec<PublicationTable>,
}

#[derive(Clone, Debug, Default)]
pub struct PublicationTable {
    pub columns: Vec<String>,
    pub table: String,
    pub filter: String,
    pub(crate) schema: String,
    pub(crate) name: String,
}

pub(super) async fn read_publications(c: &mut Catalog, conn: &mut PgConnection) -> Res<()> {
    let mut by_oid: BTreeMap<i64, String> = BTreeMap::new();
    for r in rows(conn, &format!("SELECT p.oid::bigint, p.pubname::text, p.puballtables, p.pubviaroot, p.pubinsert, p.pubupdate, p.pubdelete, p.pubtruncate
        FROM pg_publication p WHERE {} ORDER BY 2", not_ext_member("pg_publication", "p.oid"))).await? {
        let (oid, name): (i64, String) = (r.try_get(0)?, r.try_get(1)?);
        let mut publish = Vec::new();
        for (i, action) in ["insert", "update", "delete", "truncate"].into_iter().enumerate() {
            if r.try_get::<bool, _>(4 + i)? {
                publish.push(action.to_string());
            }
        }
        let id = model::id(Kind::Publication, "", &name, "");
        let p = Publication { id: id.clone(), name, all_tables: r.try_get(2)?, via_root: r.try_get(3)?, publish, ..Default::default() };
        c.oids.insert(key("pg_publication", oid, 0), id.clone());
        c.publications.insert(id.clone(), p);
        by_oid.insert(oid, id);
    }
    let filter = if c.major >= 15 {
        "coalesce((SELECT json_agg(a.attname ORDER BY a.attname) FROM pg_attribute a
            WHERE a.attrelid = r.prrelid AND a.attnum = ANY(r.prattrs))::text, '[]'), coalesce(pg_get_expr(r.prqual, r.prrelid), '')"
    } else {
        "'[]', ''"
    };
    for r in rows(conn, &format!("SELECT r.oid::bigint, r.prpubid::bigint, n.nspname::text, c.relname::text, {filter}
        FROM pg_publication_rel r JOIN pg_class c ON c.oid = r.prrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        ORDER BY 2, 3, 4")).await? {
        let (oid, publication): (i64, i64) = (r.try_get(0)?, r.try_get(1)?);
        let (schema, name, columns): (String, String, String) = (r.try_get(2)?, r.try_get(3)?, r.try_get(4)?);
        let t = PublicationTable {
            columns: serde_json::from_str(&columns)?, table: format!("{schema}.{name}"), filter: r.try_get(5)?, schema, name,
        };
        if let Some(p) = by_oid.get(&publication).and_then(|id| c.publications.get_mut(id)) {
            p.tables.push(t);
            p.tables.sort_by(|a, b| a.table.cmp(&b.table));
            c.oids.insert(key("pg_publication_rel", oid, 0), p.id.clone());
        }
    }
    if c.major < 15 {
        return Ok(());
    }
    for r in rows(conn, "SELECT s.oid::bigint, s.pnpubid::bigint, n.nspname::text FROM pg_publication_namespace s
        JOIN pg_namespace n ON n.oid = s.pnnspid ORDER BY 2, 3").await? {
        let (oid, publication, schema): (i64, i64, String) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        if let Some(p) = by_oid.get(&publication).and_then(|id| c.publications.get_mut(id)) {
            p.schemas.push(schema);
            p.schemas.sort();
            c.oids.insert(key("pg_publication_namespace", oid, 0), p.id.clone());
        }
    }
    Ok(())
}

pub(super) fn strings(v: &[String]) -> J {
    J::Arr(v.iter().map(|s| J::s(s)).collect())
}

fn quote_list(names: &[String]) -> String {
    names.iter().map(|n| quote_ident(n)).collect::<Vec<_>>().join(", ")
}

impl Catalog {
    pub(super) fn publication_nodes(&mut self) {
        for p in self.publications.values() {
            let tables = J::Arr(p.tables.iter()
                .map(|t| J::obj([("columns", strings(&t.columns)), ("table", J::s(&t.table)), ("where", J::s(&t.filter))])).collect());
            let def = J::obj([("all_tables", J::Bool(p.all_tables)), ("publish", strings(&p.publish)), ("schemas", strings(&p.schemas)),
                ("tables", tables), ("via_root", J::Bool(p.via_root))]).encode();
            let g = &mut self.graph;
            g.add(graph::Node { id: p.id.clone(), kind: Kind::Publication, def, iface: J::obj([]).encode(), src: None });
            let mut used: Vec<String> = p.schemas.iter().map(|s| model::id(Kind::Schema, s, s, "")).collect();
            for t in &p.tables {
                used.push(model::id(Kind::Table, &t.schema, &t.name, ""));
                used.extend(t.columns.iter().map(|col| model::id(Kind::Column, &t.schema, &t.name, col)));
            }
            for id in used.iter().filter(|id| g.nodes.contains_key(*id)).cloned().collect::<Vec<_>>() {
                g.use_(&p.id, &id);
            }
        }
    }

    pub(super) fn kept_publication(&self, p: &Publication, keep: &dyn Fn(&str) -> bool) -> Publication {
        let mut out = p.clone();
        out.schemas.retain(|s| s == DEFAULT_SCHEMA || keep(&model::id(Kind::Schema, s, s, "")));
        out.tables.retain(|t| {
            let id = model::id(Kind::Table, &t.schema, &t.name, "");
            self.tables.contains_key(&id) && keep(&id)
                && t.columns.iter().all(|col| keep(&model::id(Kind::Column, &t.schema, &t.name, col)))
        });
        out
    }

    pub(super) fn release_publications(&self, to: &Catalog, affected: &BTreeSet<String>) -> (Vec<String>, Vec<String>) {
        let (mut stmts, mut removed) = (Vec::new(), Vec::new());
        for (id, p) in &self.publications {
            if !to.publications.contains_key(id) {
                stmts.push(self.drop_sql(id));
                removed.push(id.clone());
                continue;
            }
            let uses = self.graph.uses(id);
            for t in &p.tables {
                let prefix = format!("column:{}.", t.table);
                if uses.iter().any(|u| affected.contains(u) && u.starts_with(&prefix)) {
                    stmts.push(format!("ALTER {} DROP TABLE {}", p.on(), qname(&t.schema, &t.name)));
                }
            }
        }
        (stmts, removed)
    }
}

impl Publication {
    pub(super) fn on(&self) -> String {
        format!("PUBLICATION {}", quote_ident(&self.name))
    }

    fn objects(&self) -> String {
        let mut parts = Vec::new();
        for (i, t) in self.tables.iter().enumerate() {
            let mut s = qname(&t.schema, &t.name);
            if i == 0 {
                s = format!("TABLE {s}");
            }
            if !t.columns.is_empty() {
                s += &format!(" ({})", quote_list(&t.columns));
            }
            if !t.filter.is_empty() {
                s += &format!(" WHERE ({})", t.filter);
            }
            parts.push(s);
        }
        if !self.schemas.is_empty() {
            parts.push(format!("TABLES IN SCHEMA {}", quote_list(&self.schemas)));
        }
        parts.join(", ")
    }

    fn options(&self) -> String {
        format!("publish = {}, publish_via_partition_root = {}", escape_literal(&self.publish.join(", ")), self.via_root)
    }

    pub(super) fn create_sql(&self) -> String {
        let mut s = format!("CREATE {}", self.on());
        let objects = self.objects();
        if self.all_tables {
            s += " FOR ALL TABLES";
        } else if !objects.is_empty() {
            s += &format!(" FOR {objects}");
        }
        if self.publish.len() != 4 || self.via_root {
            s += &format!(" WITH ({})", self.options());
        }
        s
    }
}

fn unseen_entries(live: Option<&Publication>, cloned: Option<&Publication>, want: &Publication) -> bool {
    let Some(live) = live.filter(|l| l.create_sql() != want.create_sql()) else { return false };
    let Some(cloned) = cloned else { return true };
    live.tables.iter().any(|t| cloned.tables.iter().all(|o| o.table != t.table))
        || live.schemas.iter().any(|s| !cloned.schemas.contains(s))
}

pub(super) fn publication_fixes(before: &Catalog, after: &Catalog, to: &Catalog, live: &BTreeMap<String, Publication>,
    note: &mut Vec<Hazard>) -> Vec<String> {
    let mut out = Vec::new();
    for (id, want) in &to.publications {
        let Some(got) = after.publications.get(id) else {
            out.push(want.create_sql());
            continue;
        };
        let live = live.get(id);
        let unseen = unseen_entries(live, before.publications.get(id), want);
        if !unseen && got.create_sql() == want.create_sql() {
            continue;
        }
        let objects = want.objects();
        if got.all_tables != want.all_tables || (!want.all_tables && objects.is_empty() && (!got.objects().is_empty() || unseen)) {
            out.push(format!("DROP {}", got.on()));
            out.push(want.create_sql());
            note.push(Hazard { typ: "PUBLICATION_DROPPED".into(), message: format!("{id} is dropped and created again; check its subscribers") });
            continue;
        }
        if got.options() != want.options() || (unseen && live.is_some_and(|l| l.options() != want.options())) {
            out.push(format!("ALTER {} SET ({})", want.on(), want.options()));
        }
        if !want.all_tables && !objects.is_empty() && (unseen || got.objects() != objects) {
            out.push(format!("ALTER {} SET {objects}", want.on()));
        }
    }
    out
}
