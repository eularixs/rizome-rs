use super::catalog::{key, rows};
use super::privileges::{manages, Managed};
use super::{qname, quote_ident, user_schemas, Catalog, Hazard, Res, Table};
use crate::db::{PgConnection, Row};
use crate::model::{self, Kind};
use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub id: String,
    pub table: String,
    pub name: String,
    pub command: String,
    pub using: String,
    pub check: String,
    pub permissive: bool,
    pub roles: Vec<String>,
    pub(crate) table_schema: String,
    pub(crate) table_name: String,
}

pub(super) const RLS_ENABLE: &str = "enable";
pub(super) const RLS_FORCE: &str = "force";

pub(super) fn rls_state(enabled: bool, forced: bool) -> String {
    let parts: Vec<&str> = [(enabled, RLS_ENABLE), (forced, RLS_FORCE)].into_iter().filter(|p| p.0).map(|p| p.1).collect();
    parts.join(",")
}

pub(super) async fn read_policies(c: &mut Catalog, conn: &mut PgConnection, rel_oid: &HashMap<i64, String>, m: Option<&Managed>) -> Res<()> {
    let us = user_schemas();
    for r in rows(conn, &format!("SELECT p.oid::bigint, p.polrelid::bigint, p.polname::text, p.polpermissive, p.polcmd::text,
        coalesce(pg_get_expr(p.polqual, p.polrelid), ''), coalesce(pg_get_expr(p.polwithcheck, p.polrelid), ''),
        (SELECT json_agg(CASE WHEN r = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(r)) END ORDER BY 1)::text FROM unnest(p.polroles) r)
        FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE {us} ORDER BY 2, 3")).await? {
        let (oid, rel, name): (i64, i64, String) = (r.try_get(0)?, r.try_get(1)?, r.try_get(2)?);
        let (cmd, roles): (String, String) = (r.try_get(4)?, r.try_get(7)?);
        let Some(t) = rel_oid.get(&rel).and_then(|id| c.tables.get(id)).filter(|t| t.parent.is_empty() && manages(m, "rls", &t.id)) else { continue };
        let mut roles: Vec<String> = serde_json::from_str(&roles)?;
        roles.sort();
        let command = match cmd.as_str() {
            "*" => "all",
            "r" => "select",
            "a" => "insert",
            "w" => "update",
            "d" => "delete",
            _ => "",
        };
        let p = Policy {
            id: model::id(Kind::Policy, &t.schema, &t.name, &name), table: t.id.clone(), name, command: command.into(),
            permissive: r.try_get(3)?, using: r.try_get(5)?, check: r.try_get(6)?, roles,
            table_schema: t.schema.clone(), table_name: t.name.clone(),
        };
        c.oids.insert(key("pg_policy", oid, 0), p.id.clone());
        c.policies.insert(p.id.clone(), p);
    }
    Ok(())
}

impl Policy {
    pub(super) fn on(&self) -> String {
        format!("{} ON {}", quote_ident(&self.name), qname(&self.table_schema, &self.table_name))
    }

    pub(super) fn create_sql(&self) -> String {
        let mut s = format!("CREATE POLICY {}", self.on());
        if !self.permissive {
            s += " AS RESTRICTIVE";
        }
        if self.command != "all" {
            s += &format!(" FOR {}", self.command.to_uppercase());
        }
        s += &format!(" TO {}", self.roles.join(", "));
        if !self.using.is_empty() {
            s += &format!(" USING ({})", self.using);
        }
        if !self.check.is_empty() {
            s += &format!(" WITH CHECK ({})", self.check);
        }
        s
    }
}

fn rls_sql(t: &Table, what: &str) -> String {
    format!("ALTER TABLE {} {what} ROW LEVEL SECURITY", qname(&t.schema, &t.name))
}

impl Table {
    pub(super) fn rls_statements(&self) -> Vec<String> {
        self.rls.split(',').filter(|f| !f.is_empty()).map(|f| rls_sql(self, &f.to_uppercase())).collect()
    }
}

pub(super) fn policy_fixes(before: &Catalog, after: &Catalog, to: &Catalog, note: &mut Vec<Hazard>) -> Vec<String> {
    let mut out = Vec::new();
    let mut hazard = |typ: &str, message: String| note.push(Hazard { typ: typ.into(), message });
    for (id, t) in &to.tables {
        let Some(got) = after.tables.get(id).filter(|got| got.rls != t.rls) else { continue };
        let existed = before.tables.contains_key(id);
        for f in [RLS_ENABLE, RLS_FORCE] {
            let (was, want) = (got.rls.contains(f), t.rls.contains(f));
            if want && !was {
                out.push(rls_sql(t, &f.to_uppercase()));
                if existed {
                    hazard("AUTHZ_UPDATE", format!("{id} row level security starts to apply"));
                }
            } else if was && !want {
                let verb = if f == RLS_ENABLE { "DISABLE" } else { "NO FORCE" };
                out.push(rls_sql(t, verb));
                hazard("RLS_DISABLED", format!("{id} {verb} ROW LEVEL SECURITY lets roles see rows the policies hid"));
            }
        }
    }
    for (id, p) in &after.policies {
        if to.policies.get(id).is_none_or(|w| w.create_sql() != p.create_sql()) {
            out.push(format!("DROP POLICY {}", p.on()));
        }
    }
    for (id, p) in &to.policies {
        if after.policies.get(id).is_none_or(|g| g.create_sql() != p.create_sql()) {
            out.push(p.create_sql());
        }
        if !before.policies.contains_key(id) && before.tables.contains_key(&p.table) {
            hazard("AUTHZ_UPDATE", format!("{id} is a new policy on an existing table"));
        }
    }
    for (id, p) in &before.policies {
        if to.tables.contains_key(&p.table) && to.policies.get(id).is_none_or(|w| w.create_sql() != p.create_sql()) {
            hazard("POLICY_DROPPED", format!("{id} is dropped, or replaced by a new definition"));
        }
    }
    out
}
