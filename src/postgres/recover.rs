use super::lex::{lex, TokKind};
use super::parse::split_statements;
use super::plan::{index_id, index_name, CREATE_INDEX_RE, DROP_INVALID_INDEX};
use super::{Catalog, Plan, Res, Step, Target, STATE_SCHEMA};
use crate::db::{self, Row};
use crate::state::NodeState;
use std::collections::{BTreeMap, BTreeSet};

fn concurrent_indexes(plan: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(toks) = lex(plan) else { return out };
    for stmt in split_statements(&toks) {
        let mut words = stmt.iter().filter(|t| t.kind != TokKind::Comment);
        let Some(head) = words.next() else { continue };
        let end = words.next_back().unwrap_or(head).end;
        if let Some(m) = CREATE_INDEX_RE.captures(&plan[head.start..end]).filter(|m| m.get(2).is_some()) {
            out.push(index_id(&m[4], &m[6]));
        }
    }
    out
}

impl Target {
    pub async fn interrupted(&self, cat: &mut Catalog, stored: &BTreeMap<String, NodeState>) -> Res<(Vec<String>, BTreeSet<String>)> {
        let (mut invalid, mut unrecorded) = (Vec::new(), BTreeSet::new());
        let exists: bool = db::query_scalar(&format!("SELECT to_regclass('{STATE_SCHEMA}.audit') IS NOT NULL")).fetch_one(&self.db).await?;
        if !exists {
            return Ok((invalid, unrecorded));
        }
        let Some(r) = db::query(&format!("SELECT coalesce(plan, ''), coalesce(nodes, '{{}}')::text FROM {STATE_SCHEMA}.audit
            WHERE result = 'applied' ORDER BY id DESC LIMIT 1")).fetch_optional(&self.db).await? else {
            return Ok((invalid, unrecorded));
        };
        let (plan, raw): (String, String) = (r.try_get(0)?, r.try_get(1)?);
        let hashes: Option<BTreeMap<String, String>> = serde_json::from_str(&raw)?;
        let hashes = hashes.unwrap_or_default();
        for id in concurrent_indexes(&plan) {
            if cat.indexes.get(&id).is_some_and(|ix| !ix.valid) {
                cat.indexes.remove(&id);
                cat.graph.nodes.remove(&id);
                invalid.push(id);
            } else if stored.get(&id).map_or("", |s| &s.hash) != hashes.get(&id).map_or("", String::as_str) {
                unrecorded.insert(id);
            }
        }
        invalid.sort();
        Ok((invalid, unrecorded))
    }
}

impl Plan {
    pub fn drop_invalid(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let steps = ids.iter().map(|id| Step { online: true, before: true,
            statements: vec![format!("{DROP_INVALID_INDEX}{}", index_name(id))], ..Default::default() });
        self.steps.splice(0..0, steps);
        self.recost();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_statement_of_the_plan_counts() {
        let plan = "-- step 1 of 2 · one transaction\nBEGIN;\nCREATE FUNCTION f() RETURNS text LANGUAGE sql AS $$\nSELECT 'x';\n\
            CREATE INDEX CONCURRENTLY body ON t (a);\n$$;\nCOMMENT ON TABLE t IS 'x;\nCREATE INDEX CONCURRENTLY text ON t (a)';\n\
            CREATE INDEX plain ON t (a);\nCOMMIT;\n-- step 2 of 2 · outside transaction (@rizome:online)\n\
            CREATE UNIQUE INDEX CONCURRENTLY real ON s.t USING btree (a);\n";
        assert_eq!(concurrent_indexes(plan), ["index:s.real"]);
        assert!(concurrent_indexes("CREATE INDEX CONCURRENTLY a ON t (a);\nSELECT 'open").is_empty());
    }
}
