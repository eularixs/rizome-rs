use super::{Catalog, Record, Res, Target};
use crate::db::{self, PgConnection, Row};
use crate::gojson::J;
use crate::graph;
use crate::hclfile::{self, Writer};
use crate::model::{self, Error, Errors, Kind, Node, Pos, Schema};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::LazyLock;

pub const CODE_CUSTOM: &str = "CUSTOM_INVALID";
pub const CODE_CUSTOM_CHECK: &str = "CUSTOM_CHECK_FAILED";

static CUSTOM_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").unwrap());

#[derive(Debug)]
pub struct Rejected(pub Errors);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&model::errors_string(&self.0))
    }
}

impl std::error::Error for Rejected {}

pub fn parse_custom(file: &str, src: &str) -> (Vec<Node>, Errors) {
    let syntax = |e: String| (Vec::new(), vec![Error::new(model::CODE_SYNTAX, "", Pos { file: file.into(), line: 0 }, e,
        r#"write custom "<name>" { apply = "..." check = "..." } blocks"#)]);
    let blocks = (|| {
        let f = hclfile::parse(file, src, false)?;
        let mut out = Vec::new();
        for b in f.blocks("custom") {
            out.push((b.label(), b.str("feature")?, b.list("uses")?.unwrap_or_default(), b.required_str("apply")?,
                b.required_str("check")?, b.str("remove")?));
            b.done()?;
        }
        f.done()?;
        Ok::<_, String>(out)
    })();
    let blocks = match blocks {
        Ok(b) => b,
        Err(e) => return syntax(e),
    };
    let mut out = Vec::new();
    let mut errs = Errors::new();
    for (name, feature, uses, apply, check, remove) in blocks {
        let line = src.find(&format!("custom \"{name}\"")).map_or(0, |i| src[..i].matches('\n').count() + 1);
        let pos = Pos { file: file.into(), line };
        let id = model::id(Kind::Custom, "", &name, "");
        let mut bad = |msg: String, fix: String| errs.push(Error::new(CODE_CUSTOM, &id, pos.clone(), msg, fix));
        if !CUSTOM_NAME.is_match(&name) {
            bad("the name must use letters, digits, _ or -".into(), "rename the block".into());
            continue;
        }
        let mut n = Node::new(id.clone(), Kind::Custom, "", &name);
        n.pos = pos.clone();
        n.feature = feature;
        n.stmt = usize::MAX;
        for u in uses {
            if model::parse_id(&u).is_none() {
                bad(format!("uses {u} is not a node ID"), "write node IDs like table:public.account".into());
                continue;
            }
            n.uses.push(u);
        }
        let mut statements = |attr: &str, src: &str| {
            super::override_statements(src).unwrap_or_else(|e| {
                bad(format!("{attr}: {e}"), format!("fix {attr} in {pos}"));
                Vec::new()
            })
        };
        let mut c = model::Custom { apply: statements("apply", &apply), ..Default::default() };
        if !remove.is_empty() {
            c.remove = statements("remove", &remove);
        }
        let mut check = statements("check", &check);
        if check.len() > 1 {
            bad("check must be one query".into(), "keep one SELECT in check".into());
        } else if let Some(q) = check.pop() {
            c.check = q;
        }
        n.custom = Some(c);
        out.push(n);
    }
    (out, errs)
}

pub fn format_custom(n: &Node) -> String {
    let mut w = Writer::default();
    let Some(c) = &n.custom else { return String::new() };
    w.open(&format!("custom {}", hclfile::quote(&n.name)));
    if !n.feature.is_empty() {
        w.line(&format!("feature = {}", hclfile::quote(&n.feature)));
    }
    if !n.uses.is_empty() {
        w.line(&format!("uses = {}", hclfile::list(&n.uses)));
    }
    let check = std::slice::from_ref(&c.check);
    for (name, statements) in [("apply", c.apply.as_slice()), ("check", check), ("remove", c.remove.as_slice())] {
        if !statements.is_empty() {
            w.line(&format!("{name} = {}", hclfile::sql(&statements.join(";\n"))));
        }
    }
    w.close();
    w.finish()
}

pub(super) fn check_customs(s: &Schema) -> Errors {
    let mut errs = Errors::new();
    for (id, n) in &s.nodes {
        for u in &n.uses {
            let (msg, fix) = if n.custom.is_none() && u.starts_with("custom:") {
                (format!("only a custom node can use {u}, which is applied after the schema objects"), "remove it from @rizome:uses")
            } else if n.custom.is_some() && s.nodes.get(u).is_some_and(|u| u.online) {
                (format!("a custom node cannot use {u}, which is built outside the transaction"), "remove @rizome:online or the uses entry")
            } else {
                continue;
            };
            errs.push(Error::new(CODE_CUSTOM, id, n.pos.clone(), msg, fix));
        }
    }
    errs
}

pub(super) fn custom_graph_node(n: &Node, c: &model::Custom) -> graph::Node {
    let list = |v: &[String]| if v.is_empty() { J::Null } else { J::Arr(v.iter().map(|s| J::s(s)).collect()) };
    graph::Node {
        id: n.id.clone(), kind: Kind::Custom,
        def: J::obj([("apply", list(&c.apply)), ("check", J::s(&c.check)), ("remove", list(&c.remove))]).encode(),
        iface: J::obj([("apply", list(&c.apply))]).encode(), src: None,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CustomRecord {
    #[serde(default, deserialize_with = "crate::model::null_vec")]
    pub apply: Vec<String>,
    #[serde(default)]
    pub check: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "crate::model::null_vec")]
    pub remove: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, String>,
}

const ABSENT: [&str; 5] = ["42P01", "42703", "42883", "42704", "3F000"];

pub async fn read_only(tx: &mut PgConnection, timeout: &str, query: &str) -> Result<Vec<String>, db::Error> {
    for q in ["SAVEPOINT rizome_read".to_string(), "SET LOCAL transaction_read_only = on".into(),
        format!("SET LOCAL statement_timeout = '{timeout}'"), "SET LOCAL search_path TO DEFAULT".into(), "SET LOCAL timezone = 'UTC'".into()] {
        db::raw_sql(&q).execute(&mut *tx).await?;
    }
    let out = text_rows(tx, query).await;
    let back = db::raw_sql("ROLLBACK TO SAVEPOINT rizome_read; RELEASE SAVEPOINT rizome_read").execute(&mut *tx).await;
    let out = out?;
    back?;
    Ok(out)
}

async fn text_rows(tx: &mut PgConnection, query: &str) -> Result<Vec<String>, db::Error> {
    db::unprepared(query).fetch_all(&mut *tx).await?.iter().map(|r| Ok(r.try_get::<Option<String>, _>(0)?.unwrap_or_default())).collect()
}

fn check_query(check: &str) -> String {
    format!("SELECT to_jsonb(q)::text FROM (\n{check}\n) AS q ORDER BY 1")
}

fn custom_live(id: &str, rows: &[String]) -> graph::Node {
    graph::Node { id: id.into(), kind: Kind::Custom, def: rows.join("\n"), iface: String::new(), src: None }
}

pub async fn custom_state(tx: &mut PgConnection, timeout: &str, id: &str, check: &str) -> Result<String, db::Error> {
    match read_only(tx, timeout, &check_query(check)).await {
        Err(e) if db::pg_error(&e).is_some_and(|(code, _)| ABSENT.contains(&code.as_str())) => Ok("-".into()),
        Err(e) => Err(e),
        Ok(rows) if rows.is_empty() => Ok("-".into()),
        Ok(rows) => Ok(graph::live_hash(&custom_live(id, &rows))),
    }
}

impl Target {
    pub async fn custom_state(&self, timeout: &str, id: &str, check: &str) -> Result<String, db::Error> {
        let mut conn = self.db.acquire().await?;
        let mut tx = db::begin(&mut conn).await?;
        let r = custom_state(&mut tx, timeout, id, check).await;
        let _ = tx.rollback().await;
        r
    }
}

pub(super) async fn add_customs(tx: &mut PgConnection, cat: &mut Catalog, rec: &Record) -> Res<()> {
    for (id, r) in &rec.custom {
        let rows = read_only(tx, &rec.timeout, &check_query(&r.check)).await;
        let msg = match &rows {
            Ok(rows) if !rows.is_empty() => {
                cat.graph.add(custom_live(id, rows));
                continue;
            }
            Ok(_) => "the check query returns no row after the apply".to_string(),
            Err(e) => format!("the check query fails after the apply: {e}"),
        };
        return Err(Box::new(Rejected(vec![Error::new(CODE_CUSTOM_CHECK, id, Pos::default(), msg,
            "fix apply or check so the check returns a row once the object exists; the transaction rolled back")])));
    }
    Ok(())
}
