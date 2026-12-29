use super::*;
use crate::postgres::{CustomRecord, Hazard, Plan, Step, Target, STATEMENT_TIMEOUT};
use crate::model::Pos;
use crate::state::NodeState;
use crate::tree::Change;
use std::collections::BTreeMap;

pub const CODE_NO_REMOVE: &str = "CUSTOM_NO_REMOVE";
pub const CODE_NATIVE_FORM: &str = "NATIVE_FORM_AVAILABLE";

pub(super) const HAZARD_HAND_WRITTEN_SQL: &str = "HAND_WRITTEN_SQL";

pub(super) fn untrusted_sql(what: String) -> Errors {
    fail(CODE_NOT_ALLOWED, format!("a project opened as untrusted never runs hand-written SQL, and this needs {what}"),
        "run it with a trusted project")
}

pub(super) fn custom_records(l: &Loaded, ships: Option<&dyn Fn(&str) -> bool>) -> BTreeMap<String, CustomRecord> {
    let mut out = BTreeMap::new();
    for (id, n) in &l.schema.nodes {
        let (Some(c), Some(t)) = (&n.custom, l.tree.nodes.get(id)) else { continue };
        if ships.is_some_and(|s| !s(id)) {
            continue;
        }
        let inputs = t.uses.iter().filter_map(|u| l.tree.nodes.get(u).map(|n| (u.clone(), n.iface.clone()))).collect();
        out.insert(id.clone(), CustomRecord { apply: c.apply.clone(), check: c.check.clone(), remove: c.remove.clone(), inputs });
    }
    out
}

#[derive(Default)]
pub(super) struct CustomFacts {
    pub exists: BTreeSet<String>,
    pub gone: BTreeSet<String>,
    pub repair: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct CustomRun {
    pub removes: Vec<String>,
    pub applies: Vec<String>,
    pub hazards: Vec<Hazard>,
    pub errs: Errors,
}

pub(super) fn hand_hazard(message: String) -> Hazard {
    Hazard { typ: HAZARD_HAND_WRITTEN_SQL.into(), message }
}

pub(super) fn custom_steps(old: &BTreeMap<String, CustomRecord>, next: &BTreeMap<String, CustomRecord>, order: &[String], f: &CustomFacts) -> CustomRun {
    let mut r = CustomRun::default();
    let mut remove = BTreeSet::new();
    let no_remove = |id: &str, what: &str| model::Error::new(CODE_NO_REMOVE, id, Pos::default(),
        format!("{what}, and the applied definition has no remove SQL"),
        "add remove to the custom node and apply that change alone first, then make this change");
    for id in order {
        let Some(n) = next.get(id) else { continue };
        match old.get(id) {
            None if f.exists.contains(id) => continue,
            None => {}
            Some(o) if o.apply == n.apply && o.inputs == n.inputs && !f.repair.contains(id) => continue,
            Some(_) if f.gone.contains(id) => {}
            Some(o) if o.remove.is_empty() => {
                r.errs.push(no_remove(id, "it must run again"));
                continue;
            }
            Some(_) => {
                remove.insert(id.as_str());
            }
        }
        r.applies.extend(n.apply.iter().cloned());
        r.hazards.push(hand_hazard(format!("rizome compares only the check result, so what the apply SQL of {id} changes is not checked")));
    }
    for (id, o) in old {
        if next.contains_key(id) || f.gone.contains(id) {
            continue;
        }
        if o.remove.is_empty() {
            r.errs.push(no_remove(id, "it is removed"));
            continue;
        }
        remove.insert(id.as_str());
    }
    let mut sorted: Vec<&str> = Vec::new();
    let mut seen = BTreeSet::new();
    fn visit<'a>(id: &'a str, old: &'a BTreeMap<String, CustomRecord>, seen: &mut BTreeSet<&'a str>, sorted: &mut Vec<&'a str>) {
        let Some(o) = old.get(id) else { return };
        if !seen.insert(id) {
            return;
        }
        for u in o.inputs.keys() {
            visit(u, old, seen, sorted);
        }
        sorted.push(id);
    }
    for id in old.keys() {
        visit(id, old, &mut seen, &mut sorted);
    }
    for id in sorted.into_iter().rev().filter(|id| remove.contains(id)) {
        r.removes.extend(old[id].remove.iter().cloned());
        r.hazards.push(hand_hazard(format!("rizome compares only the check result, so what the remove SQL of {id} changes or deletes is not checked")));
    }
    r
}

pub(super) fn add_hazards(p: &mut Plan, hazards: &[Hazard]) {
    for h in hazards {
        if !p.hazards.contains(h) {
            p.hazards.push(h.clone());
        }
    }
    p.hazards.sort_by(|a, b| (a.typ.clone() + &a.message).cmp(&(b.typ.clone() + &b.message)));
}

pub(super) fn with_customs(mut p: Plan, c: CustomRun) -> Plan {
    if c.removes.is_empty() && c.applies.is_empty() {
        return p;
    }
    let i = p.steps.iter().take_while(|s| s.before).count();
    if p.steps.get(i).is_none_or(|s| s.online) {
        p.steps.insert(i, Step::default());
    }
    let s = &mut p.steps[i];
    s.statements = [c.removes, std::mem::take(&mut s.statements), c.applies].concat();
    if !s.hazards.iter().any(|h| h == HAZARD_HAND_WRITTEN_SQL) {
        s.hazards.push(HAZARD_HAND_WRITTEN_SQL.into());
    }
    add_hazards(&mut p, &c.hazards);
    p.recost();
    p
}

pub(super) struct Customs {
    pub old: BTreeMap<String, CustomRecord>,
    pub live: BTreeMap<String, String>,
    pub facts: CustomFacts,
}

impl Project {
    pub(super) async fn read_customs(&self, t: &Target, stored: &BTreeMap<String, NodeState>,
        next: &BTreeMap<String, CustomRecord>) -> Result<Customs, Errors> {
        if self.untrusted {
            if let Some(id) = stored.keys().find(|id| id.starts_with("custom:")).or_else(|| next.keys().next()) {
                return Err(untrusted_sql(format!("the custom SQL of {id}")));
            }
        }
        let mut c = Customs { old: BTreeMap::new(), live: BTreeMap::new(), facts: CustomFacts::default() };
        let check = |id: String, query: String| async move {
            t.custom_state(STATEMENT_TIMEOUT, &id, &query).await.map_err(|e| {
                let msg = postgres::pg_error(&e).map(|(_, m)| m).unwrap_or_else(|| e.to_string());
                vec![model::Error::new(postgres::CODE_CUSTOM_CHECK, &id, Pos::default(), format!("the check query fails: {msg}"),
                    "fix the check query; it must be one read-only SELECT")]
            })
        };
        for (id, s) in stored.iter().filter(|(id, _)| id.starts_with("custom:")) {
            let r: CustomRecord = serde_json::from_str(&s.custom).map_err(|e| vec![model::Error::new(CODE_TARGET_DOWN, id, Pos::default(),
                format!("the recorded SQL in {}.node_state cannot be read: {e}", postgres::STATE_SCHEMA), "")])?;
            let h = check(id.clone(), r.check.clone()).await?;
            if h == "-" {
                c.facts.gone.insert(id.clone());
            } else {
                c.live.insert(id.clone(), h);
            }
            c.old.insert(id.clone(), r);
        }
        for (id, r) in next.iter().filter(|(id, _)| !stored.contains_key(*id)) {
            if check(id.clone(), r.check.clone()).await? != "-" {
                c.facts.exists.insert(id.clone());
            }
        }
        Ok(c)
    }
}

const NATIVE_OBJECTS: [&str; 15] = ["table", "index", "view", "materialized view", "function", "procedure", "trigger", "constraint trigger",
    "type", "domain", "sequence", "extension", "schema", "publication", "policy"];

fn native_form(statement: &str) -> Option<String> {
    let lower = postgres::words(statement).to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let s = words.join(" ") + " ";
    match *words.first()? {
        "grant" | "revoke" => Some("privileges".into()),
        "create" => {
            let rest = s.strip_prefix("create ").unwrap_or(&s);
            let rest = rest.strip_prefix("or replace ").unwrap_or(rest);
            let rest = rest.strip_prefix("unique ").unwrap_or(rest);
            NATIVE_OBJECTS.iter().find(|o| rest.starts_with(&format!("{o} "))).map(|o| format!("CREATE {}", o.to_uppercase()))
        }
        "alter" if words.get(1) == Some(&"table") => {
            if s.ends_with(" row level security ") {
                Some("row level security".into())
            } else if [" add constraint ", " add primary key ", " add foreign key "].iter().any(|k| s.contains(k)) {
                Some("ALTER TABLE ... ADD CONSTRAINT".into())
            } else {
                s.contains(" add column ").then(|| "ALTER TABLE ... ADD COLUMN".into())
            }
        }
        _ => None,
    }
}

fn native_warning(what: &str, node: &str, pos: Pos, statements: &[String]) -> Option<model::Error> {
    let forms = statements.iter().map(|q| native_form(q)).collect::<Option<BTreeSet<String>>>()?;
    if forms.is_empty() {
        return None;
    }
    Some(model::Error::new(CODE_NATIVE_FORM, node, pos,
        format!("{what} only does what a state file can: {}", forms.into_iter().collect::<Vec<_>>().join(", ")),
        "declare it in schema/ and let rizome plan it"))
}

pub(super) fn native_warnings(schema: &Schema, own: &[Changeset], changes: &[Change]) -> Errors {
    let mut out: Errors = changes.iter().filter_map(|ch| {
        let n = schema.nodes.get(&ch.id)?;
        native_warning("the apply SQL", &ch.id, n.pos.clone(), &n.custom.as_ref()?.apply)
    }).collect();
    for c in own {
        let Some(o) = &c.operation else { continue };
        let Ok(statements) = postgres::override_statements(&o.sql) else { continue };
        out.extend(native_warning(&format!("operation {}", o.name), &o.node, Pos { file: c.file.clone(), line: 0 }, &statements));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_forms() {
        for (sql, want) in [
            ("CREATE UNIQUE INDEX i ON t (a)", "CREATE INDEX"),
            ("create or replace view v as select 1", "CREATE VIEW"),
            ("ALTER TABLE t ENABLE ROW LEVEL SECURITY", "row level security"),
            ("ALTER TABLE t ADD CONSTRAINT c CHECK (a > 0)", "ALTER TABLE ... ADD CONSTRAINT"),
            ("GRANT SELECT ON t TO r", "privileges"),
            ("SELECT create_distributed_table('t', 'a')", ""),
            ("CREATE TEMP TABLE x (a int)", ""),
            ("UPDATE t SET a = 'create index'", ""),
            ("ALTER TABLE t ALTER COLUMN a SET STATISTICS 100", ""),
        ] {
            assert_eq!(native_form(sql).unwrap_or_default(), want, "{sql}");
        }
    }

    #[test]
    fn warnings() {
        let mut schema = Schema::default();
        for (id, apply) in [("custom:a", vec!["CREATE INDEX i ON t (a)"]), ("custom:b", vec!["CREATE INDEX j ON t (a)", "SELECT 1"])] {
            let mut n = model::Node::new(id.into(), model::Kind::Custom, "", &id[7..]);
            n.custom = Some(model::Custom { apply: apply.into_iter().map(String::from).collect(), ..Default::default() });
            schema.nodes.insert(id.into(), n);
        }
        let own: Vec<Changeset> = [("one", "GRANT SELECT ON t TO r"), ("two", "UPDATE t SET a = 1")].into_iter().map(|(name, sql)| Changeset {
            file: format!("changes/{name}.change"),
            operation: Some(changeset::Operation { name: name.into(), sql: sql.into(), ..Default::default() }),
            ..Default::default()
        }).collect();
        let changes: Vec<Change> = ["custom:a", "custom:b"].into_iter()
            .map(|id| Change { id: id.into(), base: "-".into(), new: "1".into(), change: String::new(), op: "created".into() }).collect();
        let got = native_warnings(&schema, &own, &changes);
        assert!(got.len() == 2 && got[0].node == "custom:a" && got[1].msg == "operation one only does what a state file can: privileges"
            && got.iter().all(|e| e.code == CODE_NATIVE_FORM), "{got:?}");
    }

    #[test]
    fn steps() {
        let rec = |apply: &str, remove: &str, input: &str| CustomRecord {
            apply: vec![apply.into()], check: String::new(), remove: if remove.is_empty() { vec![] } else { vec![remove.into()] },
            inputs: if input.is_empty() { BTreeMap::new() } else { [(input.to_string(), "x".to_string())].into() },
        };
        let order = ["custom:a".to_string()];
        let mut old: BTreeMap<String, CustomRecord> = [("custom:a".to_string(), rec("a1", "-a", "")), ("custom:b".into(), rec("b1", "-b", "custom:a"))].into();
        let got = custom_steps(&old, &BTreeMap::new(), &[], &CustomFacts::default());
        assert!(got.errs.is_empty() && got.removes == ["-b", "-a"] && got.hazards.len() == 2, "remove dependents first: {:?}", got.removes);
        let mut next: BTreeMap<String, CustomRecord> = [("custom:a".to_string(), rec("a2", "", ""))].into();
        old.remove("custom:b");
        let got = custom_steps(&old, &next, &order, &CustomFacts::default());
        assert!(got.removes == ["-a"] && got.applies == ["a2"], "changed: {:?} {:?}", got.removes, got.applies);
        old.insert("custom:a".into(), rec("a1", "", ""));
        let got = custom_steps(&old, &next, &order, &CustomFacts::default());
        assert!(got.errs.len() == 1 && got.errs[0].code == CODE_NO_REMOVE, "{:?}", got.errs);
        next.insert("custom:a".into(), rec("a1", "-a", ""));
        let got = custom_steps(&old, &next, &order, &CustomFacts::default());
        assert!(got.errs.is_empty() && got.applies.is_empty() && got.removes.is_empty(), "adding remove runs nothing");
    }
}
