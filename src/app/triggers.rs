//! TRIGGER_ORDER: a renamed trigger may fire at another place (FN-8).

use super::*;
use regex::Regex;
use std::sync::LazyLock;

pub const CODE_TRIGGER_ORDER: &str = "TRIGGER_ORDER";

static TRIGGER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?s)^CREATE (?:CONSTRAINT )?TRIGGER (?:"(?:[^"]|"")*"|\S+) (BEFORE|AFTER|INSTEAD OF) (.+?) ON (.*)$"#).unwrap()
});

#[derive(serde::Deserialize)]
struct Def {
    #[serde(default)]
    def: String,
    #[serde(default)]
    enabled: String,
}

struct Trigger {
    name: String,
    table: String,
    timing: String,
    level: &'static str,
    body: String,
    events: Vec<String>,
}

impl Trigger {
    fn fires_with(&self, o: &Trigger) -> bool {
        self.table == o.table && self.timing == o.timing && self.level == o.level && self.events.iter().any(|e| o.events.contains(e))
    }
}

fn read_trigger(t: &Tree, id: &str) -> Option<Trigger> {
    let n = t.nodes.get(id).filter(|n| n.kind == model::Kind::Trigger)?;
    let def: Def = serde_json::from_str(n.def_str()).ok()?;
    let m = TRIGGER_RE.captures(&def.def)?;
    let table = n.parent.strip_prefix("table:").unwrap_or(&n.parent);
    let prefix = format!("trigger:{table}.");
    Some(Trigger {
        name: id.strip_prefix(&prefix).unwrap_or(id).to_string(),
        table: n.parent.clone(),
        timing: m[1].to_string(),
        level: if m[3].contains("FOR EACH ROW") { "ROW" } else { "STATEMENT" },
        body: format!("{} {} {} {}", &m[1], &m[2], &m[3], def.enabled),
        events: m[2].split(" OR ").filter_map(|e| e.split_whitespace().next().map(str::to_string)).collect(),
    })
}

fn firing_order(t: &Tree, of: &Trigger) -> Vec<String> {
    let mut out: Vec<String> = t.nodes.keys().filter_map(|id| read_trigger(t, id)).filter(|o| of.fires_with(o)).map(|o| o.name).collect();
    out.sort();
    out
}

pub(super) fn trigger_warnings(b: &Branch) -> Errors {
    let ids = |op: &str| b.changes.iter().filter(|c| c.op == op).map(|c| c.id.as_str()).collect::<Vec<_>>();
    let removed = ids("removed");
    let mut created = ids("created");
    created.sort();
    let mut out = Errors::new();
    let mut used = BTreeSet::new();
    for id in created {
        let Some(now) = read_trigger(&b.cur.tree, id) else { continue };
        for old in &removed {
            let Some(was) = read_trigger(&b.base.tree, old) else { continue };
            if used.contains(old) || was.table != now.table || was.body != now.body {
                continue;
            }
            used.insert(*old);
            let order = firing_order(&b.cur.tree, &now);
            if order.len() < 2 {
                break;
            }
            out.push(model::Error::new(CODE_TRIGGER_ORDER, id, b.pos(id),
                format!("trigger {} is renamed to {}; {} {} triggers on {} fire in name order: was {}, now {}",
                    was.name, now.name, now.timing, now.events.join(" OR "), now.table,
                    firing_order(&b.base.tree, &was).join(", "), order.join(", ")),
                "keep a name with the same place in the order, or confirm the new order is intended"));
            break;
        }
    }
    out
}
