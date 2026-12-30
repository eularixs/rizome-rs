use super::catalog::key;
use super::lex::{lex, TokKind};
use super::plan::CREATE_INDEX_RE;
use super::{qname, quote_ident, Catalog, Res, Target, STATE_SCHEMA};
use crate::db::{self, PgConnection, PgPool, PgRow, Row};
use crate::model::{self, null_vec, Kind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

pub const CODE_EXPAND_REFUSED: &str = "EXPAND_REFUSED";
pub const CODE_EXPAND_NO_KEY: &str = "EXPAND_NO_KEY";
pub const CODE_EXPAND_IN_PROGRESS: &str = "EXPAND_IN_PROGRESS";
pub const CODE_EXPAND_SPEC_CHANGED: &str = "EXPAND_SPEC_CHANGED";

pub const HAZARD_EXPAND_TRIGGERS: &str = "EXPAND_FIRES_TRIGGERS";
pub const HAZARD_EXPAND_SPACE: &str = "EXPAND_SPACE";
pub const HAZARD_EXPAND_HIDDEN: &str = "EXPAND_DATA_HIDDEN";
pub const HAZARD_EXPAND_COMPAT: &str = "EXPAND_APP_COMPAT";

pub const CODE_EXPAND_CONVERSION: &str = "EXPAND_CONVERSION";
pub const CODE_EXPAND_STATE_CHANGED: &str = "EXPAND_STATE_CHANGED";
pub const CODE_EXPAND_LOCK_TIMEOUT: &str = "EXPAND_LOCK_TIMEOUT";
pub const CODE_EXPAND_VERIFY: &str = "EXPAND_VERIFY_FAILED";
pub const CODE_EXPAND_UNFILLED: &str = "EXPAND_UNFILLED";
pub const CODE_EXPAND_SUGGESTED: &str = "EXPAND_SUGGESTED";

pub const PHASE_NONE: &str = "none";
pub const PHASE_EXPANDED: &str = "expanded";
pub const PHASE_BACKFILLED: &str = "backfilled";
pub const PHASE_READY: &str = "ready";
pub const PHASE_SWAPPED: &str = "swapped";
pub const PHASE_ABORTING: &str = "aborting";

mod run;
pub use run::*;

const SYNC_TRIGGER: &str = "~rizome_sync";
const RETIRE_TRIGGER: &str = "~rizome_retire";

const OUTPUT_SETTINGS: [&str; 3] = ["extra_float_digits = 1", "IntervalStyle = 'postgres'", "bytea_output = 'hex'"];

const EXPAND_DDL: &str = "
CREATE TABLE IF NOT EXISTS rizome_migration.expand (
  table_id   text PRIMARY KEY,
  column_id  text NOT NULL,
  phase      text NOT NULL,
  spec       jsonb NOT NULL,
  cursor     jsonb,
  rows_done  bigint NOT NULL DEFAULT 0,
  last_error text,
  started_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);";

#[derive(Clone, Debug, Default)]
pub struct ExpandColumn {
    pub node: String,
    pub table_node: String,
    pub schema: String,
    pub table: String,
    pub name: String,
    pub from: String,
    pub to: String,
    pub using: String,
    pub collation: String,
    pub default: String,
    pub not_null: bool,
    pub hash: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KeyColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub typ: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Twin {
    pub name: String,
    pub was: String,
    pub def: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ExpandStatements {
    #[serde(deserialize_with = "null_vec")]
    pub prepare: Vec<String>,
    #[serde(deserialize_with = "null_vec")]
    pub indexes: Vec<String>,
    #[serde(deserialize_with = "null_vec")]
    pub validate: Vec<String>,
    #[serde(deserialize_with = "null_vec")]
    pub swap: Vec<String>,
    #[serde(deserialize_with = "null_vec")]
    pub contract: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExpandSpec {
    pub table: String,
    pub column: String,
    pub schema: String,
    pub relation: String,
    pub name: String,
    pub from: String,
    pub to: String,
    pub using: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub collation: String,
    pub id: String,
    #[serde(deserialize_with = "null_vec")]
    pub key: Vec<KeyColumn>,
    #[serde(rename = "twin_indexes", deserialize_with = "null_vec")]
    pub twins: Vec<Twin>,
    #[serde(rename = "twin_constraints", deserialize_with = "null_vec")]
    pub constraints: Vec<Twin>,
    pub not_null: bool,
    pub skip_backfill: bool,
    pub statements: ExpandStatements,
    #[serde(deserialize_with = "null_vec")]
    pub hidden: Vec<String>,
    pub expect: BTreeMap<String, String>,
    pub watch: String,
    pub xmin: String,
    #[serde(rename = "fires_triggers", skip_serializing_if = "Vec::is_empty", deserialize_with = "null_vec")]
    pub triggers: Vec<String>,
    #[serde(rename = "rows_estimate")]
    pub rows: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ColumnGrant {
    #[serde(rename = "Priv")]
    privilege: String,
    who: String,
    option: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct IndexFact {
    name: String,
    unique: String,
    constraint: String,
    #[serde(rename = "Type")]
    typ: String,
    #[serde(rename = "AM")]
    am: String,
    comment: String,
    con_comment: String,
    def: String,
    clustered: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ConstraintFact {
    name: String,
    #[serde(rename = "Type")]
    typ: String,
    comment: String,
    def: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct SequenceFact {
    name: String,
    default: bool,
}

#[derive(Clone, Debug, Serialize)]
struct DependentFact {
    #[serde(rename = "Class")]
    class: String,
    #[serde(rename = "OID")]
    oid: i64,
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Def")]
    def: String,
    #[serde(rename = "Keep", serialize_with = "model::nil_vec")]
    keep: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ColumnFacts {
    #[serde(skip)]
    rel: i64,
    #[serde(skip)]
    num: i64,
    #[serde(rename = "Type")]
    typ: String,
    not_null: bool,
    default: String,
    comment: String,
    #[serde(serialize_with = "model::nil_vec")]
    settings: Vec<String>,
    #[serde(serialize_with = "model::nil_vec")]
    grants: Vec<ColumnGrant>,
    #[serde(serialize_with = "model::nil_vec")]
    indexes: Vec<IndexFact>,
    #[serde(serialize_with = "model::nil_vec")]
    constraints: Vec<ConstraintFact>,
    #[serde(serialize_with = "model::nil_vec")]
    sequences: Vec<SequenceFact>,
    #[serde(serialize_with = "model::nil_vec")]
    dependents: Vec<DependentFact>,
    not_null_name: String,
    #[serde(skip)]
    key: Vec<KeyColumn>,
    #[serde(skip)]
    triggers: Vec<String>,
    #[serde(skip)]
    rows: i64,
    #[serde(skip)]
    refusals: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ExpandRow {
    pub spec: ExpandSpec,
    pub phase: String,
    pub rows_done: i64,
}

pub async fn rewrites_large(db: &PgPool, c: &ExpandColumn, to: &str, size: i64) -> Res<bool> {
    let r = db::query("SELECT pg_total_relation_size(to_regclass($1)),
		to_regtype($2) = to_regtype($3) OR EXISTS (SELECT 1 FROM pg_cast WHERE castsource = to_regtype($2) AND casttarget = to_regtype($3) AND castmethod = 'b')")
        .bind(qname(&c.schema, &c.table)).bind(&c.from).bind(to).fetch_optional(db).await?;
    let Some(r) = r else { return Ok(false) };
    if r.try_get::<i64, _>(0)? < size {
        return Ok(false);
    }
    Ok(!r.try_get::<bool, _>(1)? || !widens(&c.from, to))
}

fn widens(from: &str, to: &str) -> bool {
    let typmod = |t: &str| {
        let (_, inner) = t.split_once('(')?;
        let (inner, _) = inner.split_once(')')?;
        let (size, scale) = inner.split_once(',').map_or((inner, ""), |(a, b)| (a, b));
        Some((size.parse::<i64>().ok()?, scale.to_string()))
    };
    match (typmod(from), typmod(to)) {
        (Some(a), Some(b)) => a.1 == b.1 && b.0 >= a.0,
        (_, b) => b.is_none(),
    }
}

pub fn pg_text(e: &db::Error) -> String {
    db::pg_error(e).map_or_else(|| e.to_string(), |(code, msg)| format!("ERROR: {msg} (SQLSTATE {code})"))
}

fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

async fn fetch(conn: &mut PgConnection, q: &str, args: &[i64]) -> Res<Vec<PgRow>> {
    let mut query = db::query(q);
    for a in args {
        query = query.bind(*a);
    }
    query.fetch_all(conn).await.map_err(|e| super::keep_code(format!("read catalog: {}", pg_text(&e)), &e))
}

async fn strings(conn: &mut PgConnection, q: &str, args: &[i64]) -> Res<Vec<String>> {
    fetch(conn, q, args).await?.iter().map(|r| Ok(r.try_get(0)?)).collect()
}

#[derive(Deserialize)]
struct KeyFact {
    name: String,
    #[serde(rename = "type")]
    typ: String,
    ok: bool,
}

async fn inspect(conn: &mut PgConnection, c: &ExpandColumn) -> Res<ColumnFacts> {
    let mut f = ColumnFacts::default();
    let read = |e: db::Error| format!("read column {}: {}", c.node, pg_text(&e));
    let r = db::query("SELECT c.oid::bigint, a.attnum::bigint, c.relkind::text, c.relispartition OR EXISTS (
			SELECT 1 FROM pg_inherits i WHERE i.inhrelid = c.oid OR i.inhparent = c.oid),
		pg_has_role(c.relowner, 'USAGE'), row_security_active(c.oid),
		(SELECT max(attnum) FROM pg_attribute m WHERE m.attrelid = c.oid)::bigint,
		format_type(a.atttypid, a.atttypmod), a.attnotnull, coalesce(pg_get_expr(d.adbin, d.adrelid), ''),
		a.attgenerated::text, a.attidentity::text, coalesce(col_description(c.oid, a.attnum), ''),
		coalesce(a.attstattarget, -1)::bigint, coalesce(array_to_string(a.attoptions, ', '), ''),
		a.attstorage::text, t.typstorage::text, coalesce(to_jsonb(a) ->> 'attcompression', ''), greatest(c.reltuples, 0)::bigint
		FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
		JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = $3 AND NOT a.attisdropped
		JOIN pg_type t ON t.oid = a.atttypid
		LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
		WHERE n.nspname = $1 AND c.relname = $2")
        .bind(&c.schema).bind(&c.table).bind(&c.name).fetch_optional(&mut *conn).await.map_err(read)?
        .ok_or_else(|| format!("read column {}: no rows in result set", c.node))?;
    (f.rel, f.num) = (r.try_get(0)?, r.try_get(1)?);
    let (kind, inherits, owns, filtered): (String, bool, bool, bool) = (r.try_get(2)?, r.try_get(3)?, r.try_get(4)?, r.try_get(5)?);
    let max_num: i64 = r.try_get(6)?;
    (f.typ, f.not_null, f.default) = (r.try_get(7)?, r.try_get(8)?, r.try_get(9)?);
    let (generated, identity): (String, String) = (r.try_get(10)?, r.try_get(11)?);
    f.comment = r.try_get(12)?;
    let stats: i64 = r.try_get(13)?;
    let (options, storage, type_storage, compression): (String, String, String, String) =
        (r.try_get(14)?, r.try_get(15)?, r.try_get(16)?, r.try_get(17)?);
    f.rows = r.try_get(18)?;

    if kind != "r" || inherits {
        f.refusals.push(format!("{} is partitioned, a partition or part of an inheritance tree", c.table_node));
    } else if !owns {
        f.refusals.push(format!("the apply role does not own {}", c.table_node));
    } else if filtered {
        f.refusals.push(format!("row level security would filter rows of {} for the apply role", c.table_node));
    }
    if !generated.is_empty() {
        f.refusals.push("the column is generated".into());
    }
    if !identity.is_empty() {
        f.refusals.push("the column is an identity column".into());
    }
    if max_num >= 1600 {
        f.refusals.push(format!("{} has used all 1600 column numbers", c.table_node));
    }
    if stats >= 0 {
        f.settings.push(format!("SET STATISTICS {stats}"));
    }
    if !options.is_empty() {
        f.settings.push(format!("SET ({options})"));
    }
    if storage != type_storage {
        let name = match storage.as_str() { "p" => "PLAIN", "e" => "EXTERNAL", "x" => "EXTENDED", "m" => "MAIN", _ => "" };
        f.settings.push(format!("SET STORAGE {name}"));
    }
    if !compression.is_empty() {
        let name = match compression.as_str() { "p" => "pglz", "l" => "lz4", _ => "" };
        f.settings.push(format!("SET COMPRESSION {name}"));
    }
    let (rel, num) = ([f.rel], [f.rel, f.num]);

    for r in fetch(conn, "SELECT x.privilege_type::text, CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END, x.is_grantable
		FROM pg_attribute a, aclexplode(a.attacl) x WHERE a.attrelid = $1 AND a.attnum = $2 ORDER BY 2, 1", &num).await? {
        f.grants.push(ColumnGrant { privilege: r.try_get(0)?, who: r.try_get(1)?, option: r.try_get(2)? });
    }

    let uses = "(EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = i.indexrelid
			AND d.refclassid = 'pg_class'::regclass AND d.refobjid = $1 AND d.refobjsubid = $2)
		OR $2::int2 = ANY (i.indkey::int2[]) OR $2::int2 = ANY (co.conkey)
		OR EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_constraint'::regclass AND d.objid = co.oid
			AND d.refclassid = 'pg_class'::regclass AND d.refobjid = $1 AND d.refobjsubid = $2))";
    let q = format!("SELECT ic.relname::text, CASE WHEN i.indisunique THEN 'u' ELSE '' END, coalesce(co.conname::text, ''), coalesce(co.contype::text, ''),
			am.amname::text, coalesce(obj_description(ic.oid, 'pg_class'), ''), coalesce(obj_description(co.oid, 'pg_constraint'), ''),
			i.indisclustered, i.indisvalid AND i.indisready, i.indisreplident, ic.reltablespace <> 0, coalesce(co.condeferrable, false),
			EXISTS (SELECT 1 FROM pg_attribute x WHERE x.attrelid = i.indexrelid AND coalesce(x.attstattarget, -1) >= 0),
			pg_get_indexdef(i.indexrelid)
		FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_am am ON am.oid = ic.relam
		LEFT JOIN pg_constraint co ON co.conindid = i.indexrelid AND co.conrelid = i.indrelid AND co.contype IN ('p', 'u', 'x')
		WHERE i.indrelid = $1 AND {uses} ORDER BY ic.relname COLLATE \"C\"");
    for r in fetch(conn, &q, &num).await? {
        let x = IndexFact { name: r.try_get(0)?, unique: r.try_get(1)?, constraint: r.try_get(2)?, typ: r.try_get(3)?, am: r.try_get(4)?,
            comment: r.try_get(5)?, con_comment: r.try_get(6)?, clustered: r.try_get(7)?, def: r.try_get(13)? };
        let (valid, replident, space, deferrable, statistics): (bool, bool, bool, bool, bool) =
            (r.try_get(8)?, r.try_get(9)?, r.try_get(10)?, r.try_get(11)?, r.try_get(12)?);
        if x.typ == "x" {
            f.refusals.push(format!("exclusion constraint {} cannot be built concurrently", x.constraint));
        } else if !["btree", "hash", "gin", "gist", "brin"].contains(&x.am.as_str()) {
            f.refusals.push(format!("index {} uses {}, which is not supported", x.name, x.am));
        } else if !valid {
            f.refusals.push(format!("index {} is invalid", x.name));
        } else if replident {
            f.refusals.push(format!("index {} is the replica identity", x.name));
        } else if space {
            f.refusals.push(format!("index {} is in a tablespace of its own", x.name));
        } else if deferrable {
            f.refusals.push(format!("constraint {} is deferrable", x.constraint));
        } else if statistics {
            f.refusals.push(format!("index {} has its own statistics target", x.name));
        }
        f.indexes.push(x);
    }

    for r in fetch(conn, "SELECT co.conname::text, co.contype::text, co.confupdtype::text, co.confdeltype::text,
			coalesce(obj_description(co.oid, 'pg_constraint'), ''), pg_get_constraintdef(co.oid)
		FROM pg_constraint co WHERE co.conrelid = $1 AND co.contype IN ('c', 'f') AND ($2::int2 = ANY (co.conkey) OR EXISTS (
			SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_constraint'::regclass AND d.objid = co.oid
			AND d.refclassid = 'pg_class'::regclass AND d.refobjid = $1 AND d.refobjsubid = $2))
		ORDER BY co.conname COLLATE \"C\"", &num).await? {
        let k = ConstraintFact { name: r.try_get(0)?, typ: r.try_get(1)?, comment: r.try_get(4)?, def: r.try_get(5)? };
        let (upd, del): (String, String) = (r.try_get(2)?, r.try_get(3)?);
        if k.typ == "f" && (!["a", "r"].contains(&upd.as_str()) || !["a", "r", "c"].contains(&del.as_str())) {
            f.refusals.push(format!("foreign key {} changes rows ON UPDATE or ON DELETE", k.name));
        }
        f.constraints.push(k);
    }

    let late_trigger = format!("SELECT tgname::text FROM pg_trigger WHERE tgrelid = $1 AND $2::int > 0 AND NOT tgisinternal AND tgtype & 3 = 3 AND tgtype & 20 <> 0
			AND tgname::text COLLATE \"C\" > '{SYNC_TRIGGER}' AND tgname <> '{RETIRE_TRIGGER}'");
    let after = format!("runs after {SYNC_TRIGGER}");
    let refusing = [
        ("SELECT co.conname || ' on ' || co.conrelid::regclass::text FROM pg_constraint co
			WHERE co.contype = 'f' AND co.confrelid = $1 AND $2::int2 = ANY (co.confkey)", "foreign key ", " references the column"),
        ("SELECT p.pubname::text FROM pg_publication_tables p JOIN pg_class c ON c.relname = p.tablename
			JOIN pg_namespace n ON n.oid = c.relnamespace AND n.nspname = p.schemaname WHERE c.oid = $1 AND $2::int > 0",
            "the table is in publication ", ""),
        ("SELECT rulename::text FROM pg_rewrite WHERE ev_class = $1 AND $2::int > 0", "the table has rule ", ""),
        (late_trigger.as_str(), "BEFORE trigger ", &format!(" {after}")),
    ];
    for (q, head, tail) in refusing {
        for s in strings(conn, q, &num).await? {
            f.refusals.push(format!("{head}{s}{tail}"));
        }
    }

    f.triggers = strings(conn, &format!("SELECT tgname::text FROM pg_trigger WHERE tgrelid = $1 AND NOT tgisinternal AND tgtype & 16 <> 0
		AND tgenabled <> 'D' AND cardinality(tgattr::int2[]) = 0 AND tgname NOT IN ('{SYNC_TRIGGER}', '{RETIRE_TRIGGER}')
		ORDER BY 1"), &rel).await?;

    for r in fetch(conn, "SELECT s.oid::regclass::text, coalesce(pg_get_expr(a.adbin, a.adrelid) =
			'nextval(' || quote_literal(s.oid::regclass::text) || '::regclass)', false)
		FROM pg_depend d JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
		LEFT JOIN pg_attrdef a ON a.adrelid = d.refobjid AND a.adnum = d.refobjsubid
		WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.refobjid = $1 AND d.refobjsubid = $2
			AND d.deptype = 'a' ORDER BY 1", &num).await? {
        f.sequences.push(SequenceFact { name: r.try_get(0)?, default: r.try_get(1)? });
    }

    f.not_null_name = strings(conn, "SELECT coalesce((SELECT conname::text FROM pg_constraint WHERE conrelid = $1 AND contype = 'n'
		AND conkey = ARRAY[$2]::int2[]), '')", &num).await?.pop().unwrap_or_default();

    for raw in strings(conn, "SELECT (SELECT json_agg(json_build_object('name', a.attname, 'type', format_type(a.atttypid, a.atttypmod),
			'ok', a.attnotnull AND i.indcollation[k.o::int - 1] = a.attcollation AND o.opcdefault) ORDER BY k.o)
			FROM unnest(i.indkey::int2[]) WITH ORDINALITY k(n, o)
			JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n
			JOIN pg_opclass o ON o.oid = i.indclass[k.o::int - 1]
			WHERE k.o <= i.indnkeyatts)::text
		FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid
		WHERE i.indrelid = $1 AND i.indisunique AND i.indisvalid AND i.indisready AND i.indimmediate AND i.indpred IS NULL
			AND i.indexprs IS NULL AND left(ic.relname, 5) <> '__rz_'
		ORDER BY i.indisprimary DESC, ic.relname COLLATE \"C\"", &rel).await? {
        let cols: Vec<KeyFact> = serde_json::from_str(&raw)?;
        if cols.iter().all(|c| c.ok) {
            f.key = cols.into_iter().map(|c| KeyColumn { name: c.name, typ: c.typ }).collect();
            break;
        }
    }
    f.dependents(conn).await?;
    Ok(f)
}

struct Dep {
    class: String,
    oid: i64,
    deptype: String,
    what: String,
    relkind: String,
    rule: String,
    on: i64,
    internal: bool,
    reltype: i64,
}

impl ColumnFacts {
    async fn dependents(&mut self, conn: &mut PgConnection) -> Res<()> {
        let mut queue = VecDeque::from([("pg_class".to_string(), self.rel, self.num)]);
        let mut seen: HashSet<(String, i64)> = HashSet::new();
        while let Some((class, oid, sub)) = queue.pop_front() {
            let rows = db::query("SELECT d.classid::regclass::text, d.objid::bigint, d.deptype::text, pg_describe_object(d.classid, d.objid, d.objsubid),
				coalesce(c.relkind::text, rc.relkind::text, ''), coalesce(r.rulename::text, ''),
				coalesce(r.ev_class, co.conrelid, a.adrelid, 0)::bigint, coalesce(tg.tgisinternal, false), coalesce(rc.reltype, 0)::bigint
			FROM pg_depend d
			LEFT JOIN pg_class c ON d.classid = 'pg_class'::regclass AND c.oid = d.objid
			LEFT JOIN pg_rewrite r ON d.classid = 'pg_rewrite'::regclass AND r.oid = d.objid
			LEFT JOIN pg_class rc ON rc.oid = r.ev_class
			LEFT JOIN pg_constraint co ON d.classid = 'pg_constraint'::regclass AND co.oid = d.objid
			LEFT JOIN pg_attrdef a ON d.classid = 'pg_attrdef'::regclass AND a.oid = d.objid
			LEFT JOIN pg_trigger tg ON d.classid = 'pg_trigger'::regclass AND tg.oid = d.objid
			WHERE d.refclassid = $1::text::regclass AND d.refobjid = $2 AND ($3 = 0 OR d.refobjsubid = $3)
			ORDER BY 1, 2").bind(&class).bind(oid).bind(sub).fetch_all(&mut *conn).await
                .map_err(|e| super::keep_code(format!("read catalog: {}", pg_text(&e)), &e))?;
            let mut found = Vec::new();
            for r in rows {
                found.push(Dep { class: r.try_get(0)?, oid: r.try_get(1)?, deptype: r.try_get(2)?, what: r.try_get(3)?, relkind: r.try_get(4)?,
                    rule: r.try_get(5)?, on: r.try_get(6)?, internal: r.try_get(7)?, reltype: r.try_get(8)? });
            }
            for x in found {
                let seen_key = (x.class.clone(), x.oid);
                if seen.contains(&seen_key) {
                    continue;
                }
                let keep = DependentFact { class: x.class.clone(), oid: x.oid, id: String::new(), def: String::new(), keep: vec![] };
                let depends = format!("{} depends on the column", x.what);
                match x.class.as_str() {
                    "pg_attrdef" => {
                        if x.on != self.rel || sub == 0 || !self.own_default(conn, x.oid).await {
                            self.refusals.push(depends);
                        }
                    }
                    "pg_class" => {
                        if x.relkind != "i" && x.relkind != "S" {
                            self.refusals.push(depends);
                        }
                    }
                    "pg_constraint" => {
                        if x.on != self.rel {
                            self.refusals.push(depends);
                        }
                    }
                    "pg_rewrite" => {
                        if x.on == oid && class == "pg_class" && sub == 0 {
                        } else if x.relkind == "v" && x.rule == "_RETURN" {
                            seen.insert(seen_key);
                            let view = ("pg_class".to_string(), x.on);
                            if !seen.contains(&view) {
                                seen.insert(view);
                                self.dependents.push(DependentFact { class: "pg_class".into(), oid: x.on, ..keep });
                                queue.extend([("pg_class".to_string(), x.on, 0), ("pg_type".to_string(), x.reltype, 0)]);
                            }
                        } else {
                            self.refusals.push(format!("{depends} (materialized views and rules are not rebuilt)"));
                        }
                    }
                    "pg_proc" => {
                        seen.insert(seen_key);
                        self.dependents.push(keep);
                        queue.push_back(("pg_proc".to_string(), x.oid, 0));
                    }
                    "pg_trigger" if x.internal => {}
                    "pg_trigger" | "pg_policy" => {
                        seen.insert(seen_key);
                        self.dependents.push(keep);
                    }
                    "pg_type" => {
                        if x.deptype != "i" {
                            self.refusals.push(depends);
                        }
                    }
                    _ => self.refusals.push(depends),
                }
            }
        }
        self.dependents.sort_by(|a, b| (&a.class, a.oid).cmp(&(&b.class, b.oid)));
        Ok(())
    }

    async fn own_default(&self, conn: &mut PgConnection, oid: i64) -> bool {
        let own: Result<Option<bool>, db::Error> = db::query_scalar("SELECT adnum = $2 FROM pg_attrdef WHERE oid = $1").bind(oid).bind(self.num)
            .fetch_optional(conn).await;
        own.ok().flatten().unwrap_or(false)
    }

    async fn restore(&mut self, conn: &mut PgConnection, cat: &Catalog) -> Res<()> {
        for d in &mut self.dependents {
            d.id = cat.resolve(&key(&d.class, d.oid, 0));
            let Some(node) = cat.graph.nodes.get(&d.id).filter(|_| !d.id.is_empty()) else {
                self.refusals.push(format!("an object rizome does not manage depends on the column ({} {})", d.class, d.oid));
                continue;
            };
            d.def = node.def.clone();
            let mut owner_query = None;
            let query = if let Some(v) = cat.views.get(&d.id) {
                let name = lit(&qname(&v.schema, &v.name));
                owner_query = Some("SELECT pg_get_userbyid(relowner) = current_user FROM pg_class WHERE oid = $1");
                format!("WITH v AS (SELECT c.oid, c.relowner, c.relacl FROM pg_class c WHERE c.oid = $1),
					grants AS (
						SELECT 1 AS o, format('REVOKE ALL ON %s FROM %s', {name}, x.who) AS q FROM v,
							(SELECT 'PUBLIC' AS who UNION SELECT quote_ident(pg_get_userbyid(relowner)) FROM v) x WHERE v.relacl IS NOT NULL
						UNION ALL
						SELECT 2, format('GRANT %s ON %s TO %s%s', x.privilege_type, {name},
							CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END,
							CASE WHEN x.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END) FROM v, aclexplode(v.relacl) x
						UNION ALL
						SELECT 3, format('GRANT %s (%I) ON %s TO %s%s', x.privilege_type, a.attname, {name},
							CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END,
							CASE WHEN x.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END)
							FROM v JOIN pg_attribute a ON a.attrelid = v.oid, aclexplode(a.attacl) x
						UNION ALL
						SELECT 4, format('COMMENT ON VIEW %s IS %L', {name}, obj_description(v.oid, 'pg_class')) FROM v
							WHERE obj_description(v.oid, 'pg_class') IS NOT NULL
						UNION ALL
						SELECT 5, format('COMMENT ON COLUMN %s.%I IS %L', {name}, a.attname, col_description(v.oid, a.attnum))
							FROM v JOIN pg_attribute a ON a.attrelid = v.oid WHERE col_description(v.oid, a.attnum) IS NOT NULL)
					SELECT q FROM grants ORDER BY o, q")
            } else if let Some(function) = cat.functions.get(&d.id) {
                let name = lit(&format!("{} {}", function.kind().as_str().to_uppercase(), function.signature()));
                owner_query = Some("SELECT pg_get_userbyid(proowner) = current_user FROM pg_proc WHERE oid = $1");
                format!("WITH p AS (SELECT oid, proowner, proacl FROM pg_proc WHERE oid = $1),
					grants AS (
						SELECT 1 AS o, format('REVOKE ALL ON %s FROM %s', {name}, x.who) AS q FROM p,
							(SELECT 'PUBLIC' AS who UNION SELECT quote_ident(pg_get_userbyid(proowner)) FROM p) x WHERE p.proacl IS NOT NULL
						UNION ALL
						SELECT 2, format('GRANT %s ON %s TO %s%s', x.privilege_type, {name},
							CASE WHEN x.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(pg_get_userbyid(x.grantee)) END,
							CASE WHEN x.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END) FROM p, aclexplode(p.proacl) x
						UNION ALL
						SELECT 3, format('COMMENT ON %s IS %L', {name}, obj_description(p.oid, 'pg_proc')) FROM p
							WHERE obj_description(p.oid, 'pg_proc') IS NOT NULL)
					SELECT q FROM grants ORDER BY o, q")
            } else if let Some((tg, t)) = cat.triggers.get(&d.id).and_then(|tg| Some((tg, cat.tables.get(&tg.table)?))) {
                let on = lit(&qname(&t.schema, &t.name));
                let name = lit(&quote_ident(&tg.id[tg.id.rfind('.').map_or(0, |i| i + 1)..]));
                format!("SELECT format('ALTER TABLE %s %s TRIGGER %s', {on},
						CASE tgenabled WHEN 'D' THEN 'DISABLE' WHEN 'R' THEN 'ENABLE REPLICA' ELSE 'ENABLE ALWAYS' END, {name})
						FROM pg_trigger WHERE oid = $1 AND tgenabled <> 'O'
					UNION ALL SELECT format('COMMENT ON TRIGGER %s ON %s IS %L', {name}, {on}, obj_description(oid, 'pg_trigger'))
						FROM pg_trigger WHERE oid = $1 AND obj_description(oid, 'pg_trigger') IS NOT NULL")
            } else if cat.policies.contains_key(&d.id) {
                "SELECT format('COMMENT ON POLICY %I ON %s IS %L', polname, polrelid::regclass::text, obj_description(oid, 'pg_policy'))
					FROM pg_policy WHERE oid = $1 AND obj_description(oid, 'pg_policy') IS NOT NULL".to_string()
            } else {
                self.refusals.push(format!("{} depends on the column and cannot be rebuilt", d.id));
                continue;
            };
            if let Some(q) = owner_query {
                let owner: bool = db::query_scalar(q).bind(d.oid).fetch_one(&mut *conn).await?;
                if !owner {
                    self.refusals.push(format!("{} depends on the column and the apply role does not own it", d.id));
                }
            }
            d.keep = strings(conn, &query, &[d.oid]).await?;
        }
        self.dependents.sort_by(|a, b| a.id.cmp(&b.id));
        for d in &mut self.dependents {
            d.oid = 0;
        }
        Ok(())
    }

    pub fn refusals(&self) -> &[String] {
        &self.refusals
    }

    pub fn has_key(&self) -> bool {
        !self.key.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        let mut out: Vec<String> = self.indexes.iter().map(|x| format!("index {} {}", x.name, x.constraint)).collect();
        out.extend(self.constraints.iter().map(|k| format!("constraint {}", k.name)));
        out.extend(self.dependents.iter().map(|d| d.id.clone()));
        out.sort();
        out
    }

    pub fn watch(&self) -> String {
        hex::encode(&Sha256::digest(crate::gojson::marshal(self))[..8])
    }

    pub async fn sequence_problem(&self, db: &PgPool, c: &ExpandColumn) -> Res<String> {
        for s in &self.sequences {
            let limit = match c.to.as_str() {
                "smallint" => i64::from(i16::MAX),
                "integer" => i64::from(i32::MAX),
                "bigint" => i64::MAX,
                _ => return Ok(format!("the column owns the sequence {} and {} is not an integer type", s.name, c.to)),
            };
            if s.default && !c.default.starts_with("nextval(") {
                return Ok(format!("the sequence {} would be dropped with the old column", s.name));
            }
            let q = format!("SELECT last_value FROM {}", s.name);
            let last: i64 = db::query_scalar(&q).fetch_one(db).await?;
            if last > limit {
                return Ok(format!("the sequence {} is past the largest {}", s.name, c.to));
            }
        }
        Ok(String::new())
    }
}

pub async fn inspect_column(db: &PgPool, cat: &Catalog, c: &ExpandColumn) -> Res<ColumnFacts> {
    let mut conn = db.acquire().await?;
    db::raw_sql("SET search_path = public").execute(&mut *conn).await?;
    let mut f = inspect(&mut conn, c).await?;
    f.restore(&mut conn, cat).await?;
    Ok(f)
}

async fn one(conn: &mut PgConnection, q: &str) -> Result<PgRow, String> {
    db::unprepared(q).fetch_optional(conn).await.map_err(|e| pg_text(&e))?.ok_or_else(|| "no rows in result set".to_string())
}

fn enclosed(text: &str) -> bool {
    let Ok(toks) = lex(text) else { return false };
    let (mut depth, mut code) = (0i32, false);
    for t in &toks {
        code |= t.kind != TokKind::Comment;
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        }
        if depth < 0 || t.is_punct(";") {
            return false;
        }
    }
    code && depth == 0 && !text.contains('\r')
}

pub async fn canonical_type(db: &PgPool, typ: &str) -> Result<String, String> {
    if !enclosed(typ) {
        return Err("the type is not valid".into());
    }
    let mut conn = db.acquire().await.map_err(|e| pg_text(&e))?;
    let mut tx = db::begin(&mut conn).await.map_err(|e| pg_text(&e))?;
    db::raw_sql("SET LOCAL search_path = public").execute(&mut *tx).await.map_err(|e| pg_text(&e))?;
    let create = format!("CREATE TEMP TABLE rz_type (v {typ}\n)");
    db::unprepared(&create).execute(&mut *tx).await.map_err(|e| pg_text(&e))?;
    let row = one(&mut tx, "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'pg_temp.rz_type'::regclass AND attnum = 1").await?;
    row.try_get(0).map_err(|e| pg_text(&e))
}

pub async fn conversion(db: &PgPool, c: &ExpandColumn) -> Result<String, String> {
    if !c.using.is_empty() && !enclosed(&c.using) {
        return Err("the expression is not valid".into());
    }
    let mut conn = db.acquire().await.map_err(|e| pg_text(&e))?;
    let mut tx = db::begin(&mut conn).await.map_err(|e| pg_text(&e))?;
    db::raw_sql("SET LOCAL search_path = public").execute(&mut *tx).await.map_err(|e| pg_text(&e))?;
    let name = quote_ident(&c.name);
    let table = qname(&c.schema, &c.table);
    let domain: bool = db::query_scalar("WITH RECURSIVE d AS (
			SELECT t.oid, t.typbasetype, t.typtype, t.typnotnull, t.typdefault FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid
			WHERE a.attrelid = to_regclass($1) AND a.attname = $2
			UNION ALL SELECT t.oid, t.typbasetype, t.typtype, t.typnotnull, t.typdefault FROM d JOIN pg_type t ON t.oid = d.typbasetype)
		SELECT coalesce(bool_or(typtype = 'd' AND (typnotnull OR typdefault IS NOT NULL
			OR EXISTS (SELECT 1 FROM pg_constraint co WHERE co.contypid = d.oid))), false) FROM d")
        .bind(&table).bind(&c.name).fetch_one(&mut *tx).await.map_err(|e| pg_text(&e))?;
    if domain {
        return Err(format!("{} is a domain with constraints or a default", c.to));
    }
    let using = if c.using.is_empty() { &name } else { &c.using };
    let create = format!("CREATE TEMP TABLE rz_using ({name} {}, rz_value {} GENERATED ALWAYS AS (\n{using}\n) STORED)", c.from, c.to);
    db::unprepared(&create).execute(&mut *tx).await.map_err(|e| pg_text(&e))?;
    let row = one(&mut tx, "WITH RECURSIVE base(side, oid) AS (
			SELECT attnum, atttypid FROM pg_attribute WHERE attrelid = 'pg_temp.rz_using'::regclass AND attnum IN (1, 2)
			UNION ALL SELECT b.side, t.typbasetype FROM base b JOIN pg_type t ON t.oid = b.oid WHERE t.typtype = 'd'),
		plain AS (SELECT side, b.oid FROM base b JOIN pg_type t ON t.oid = b.oid WHERE t.typtype <> 'd')
		SELECT (SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'pg_temp.rz_using'::regclass),
			o.oid = n.oid OR EXISTS (SELECT 1 FROM pg_cast WHERE castsource = o.oid AND casttarget = n.oid AND castcontext IN ('i', 'a'))
		FROM plain o, plain n WHERE o.side = 1 AND n.side = 2").await?;
    let expr: String = row.try_get(0).map_err(|e| pg_text(&e))?;
    let implicit: bool = row.try_get(1).map_err(|e| pg_text(&e))?;
    if c.using.is_empty() && !implicit {
        return Err(format!("there is no assignment cast from {} to {}: write @rizome:expand from {} using <expression>", c.from, c.to, c.from));
    }
    if expr.contains("$rz$") || expr.contains("tableoid") {
        return Err(format!("the expression {expr} cannot be used"));
    }
    Ok(expr)
}

pub async fn twin_defs(db: &PgPool, spec: &mut ExpandSpec, f: &ColumnFacts) -> Result<(), String> {
    let mut conn = db.acquire().await.map_err(|e| pg_text(&e))?;
    let rename = format!("ALTER TABLE {} RENAME COLUMN {} TO {}", spec.table_name(), quote_ident(&spec.name), quote_ident(&spec.new_name()));
    for q in ["SET search_path = public", &rename] {
        db::raw_sql(q).execute(&mut *conn).await.map_err(|e| pg_text(&e))?;
    }
    for (i, x) in f.indexes.iter().enumerate() {
        let name = format!("__rz_ix{}_{}", i + 1, spec.id);
        let q = format!("ALTER INDEX {} RENAME TO {}", spec.in_schema(&x.name), quote_ident(&name));
        db::raw_sql(&q).execute(&mut *conn).await.map_err(|e| pg_text(&e))?;
        let def: String = db::query_scalar("SELECT pg_get_indexdef(to_regclass($1))").bind(spec.in_schema(&name))
            .fetch_one(&mut *conn).await.map_err(|e| pg_text(&e))?;
        spec.twins.push(Twin { name, was: x.name.clone(), def });
    }
    for (i, k) in f.constraints.iter().enumerate() {
        let name = format!("__rz_con{}_{}", i + 1, spec.id);
        let q = format!("ALTER TABLE {} RENAME CONSTRAINT {} TO {}", spec.table_name(), quote_ident(&k.name), quote_ident(&name));
        db::raw_sql(&q).execute(&mut *conn).await.map_err(|e| pg_text(&e))?;
        let def: String = db::query_scalar("SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = to_regclass($1) AND conname = $2")
            .bind(spec.table_name()).bind(&name).fetch_one(&mut *conn).await.map_err(|e| pg_text(&e))?;
        spec.constraints.push(Twin { name, was: k.name.clone(), def });
    }
    Ok(())
}

impl ExpandSpec {
    pub fn new(c: &ExpandColumn, skip_backfill: bool) -> ExpandSpec {
        let id = hex::encode(&Sha256::digest(format!("{} {}", c.node, c.hash))[..4]);
        ExpandSpec {
            table: c.table_node.clone(), column: c.node.clone(), schema: c.schema.clone(), relation: c.table.clone(), name: c.name.clone(),
            from: c.from.clone(), to: c.to.clone(), using: c.using.clone(), collation: c.collation.clone(), id,
            not_null: c.not_null, skip_backfill, ..Default::default()
        }
    }

    fn table_name(&self) -> String { qname(&self.schema, &self.relation) }
    fn new_name(&self) -> String { format!("__rz_new_{}", self.id) }
    fn old_name(&self) -> String { format!("__rz_old_{}", self.id) }
    fn nn_name(&self) -> String { format!("__rz_nn_{}", self.id) }
    fn sync_fn(&self) -> String { format!("{STATE_SCHEMA}.sync_{}", self.id) }
    fn retire_fn(&self) -> String { format!("{STATE_SCHEMA}.retire_{}", self.id) }
    fn in_schema(&self, name: &str) -> String { qname(&self.schema, name) }

    pub fn build(&mut self, c: &ExpandColumn, f: &ColumnFacts, want: &Catalog, major: i32) {
        let t = self.table_name();
        let (col, fresh, old) = (quote_ident(&self.name), quote_ident(&self.new_name()), quote_ident(&self.old_name()));
        let alter = format!("ALTER TABLE {t} ");
        (self.key, self.triggers, self.rows) = (f.key.clone(), f.triggers.clone(), f.rows);
        let to = &self.to;

        let mut add = format!("{alter}ADD COLUMN {fresh} {to}");
        if !self.collation.is_empty() {
            add += &format!(" COLLATE {}", quote_ident(&self.collation));
        }
        let mut prepare = vec![add];
        let varlena = ["text", "jsonb", "bytea"].contains(&to.as_str()) || to.starts_with("character") || to.starts_with("numeric");
        for set in &f.settings {
            if (set.starts_with("SET STORAGE") || set.starts_with("SET COMPRESSION")) && !varlena {
                continue;
            }
            prepare.push(format!("{alter}ALTER COLUMN {fresh} {set}"));
        }
        for g in &f.grants {
            let mut q = format!("GRANT {} ({fresh}) ON {t} TO {}", g.privilege, g.who);
            if g.option {
                q += " WITH GRANT OPTION";
            }
            prepare.push(q);
        }
        prepare.push(format!(
            "CREATE FUNCTION {}() RETURNS trigger\nLANGUAGE plpgsql SET search_path = public SET {} AS $rz$\n#variable_conflict use_column\nBEGIN\n  NEW.{fresh} := (SELECT {} FROM (SELECT NEW.{col} AS {col}) AS v);\n  RETURN NEW;\nEND $rz$",
            self.sync_fn(), OUTPUT_SETTINGS.join(" SET "), self.using));
        prepare.push(format!("CREATE TRIGGER {} BEFORE INSERT OR UPDATE ON {t} FOR EACH ROW EXECUTE FUNCTION {}()", quote_ident(SYNC_TRIGGER), self.sync_fn()));
        prepare.push(format!("{alter}ENABLE ALWAYS TRIGGER {}", quote_ident(SYNC_TRIGGER)));

        let indexes: Vec<String> = self.twins.iter()
            .map(|x| CREATE_INDEX_RE.replace_all(&x.def, |m: &regex::Captures| m[0].replacen("INDEX ", "INDEX CONCURRENTLY ", 1)).into_owned())
            .collect();
        let mut validate = Vec::new();
        for k in &self.constraints {
            let name = quote_ident(&k.name);
            validate.push(format!("{alter}ADD CONSTRAINT {name} {} NOT VALID", k.def.strip_suffix(" NOT VALID").unwrap_or(&k.def)));
            validate.push(format!("{alter}VALIDATE CONSTRAINT {name}"));
        }
        if self.not_null {
            let nn = quote_ident(&self.nn_name());
            validate.push(format!("{alter}ADD CONSTRAINT {nn} CHECK ({fresh} IS NOT NULL) NOT VALID"));
            validate.push(format!("{alter}VALIDATE CONSTRAINT {nn}"));
            validate.push(format!("{alter}ALTER COLUMN {fresh} SET NOT NULL"));
            validate.push(format!("{alter}DROP CONSTRAINT {nn}"));
        }

        let ids: BTreeSet<&str> = f.dependents.iter().map(|d| d.id.as_str()).collect();
        let order = want.graph.order().unwrap_or_default();
        let mut swap: Vec<String> = order.iter().rev().filter(|id| ids.contains(id.as_str())).map(|id| want.drop_sql(id)).collect();
        swap.push(format!("DROP TRIGGER {} ON {t}", quote_ident(SYNC_TRIGGER)));
        swap.push(format!("DROP FUNCTION {}()", self.sync_fn()));
        for k in &f.constraints {
            swap.push(format!("{alter}DROP CONSTRAINT {}", quote_ident(&k.name)));
        }
        for x in &f.indexes {
            if x.constraint.is_empty() {
                swap.push(format!("DROP INDEX {}", self.in_schema(&x.name)));
            } else {
                swap.push(format!("{alter}DROP CONSTRAINT {}", quote_ident(&x.constraint)));
            }
        }
        if !f.default.is_empty() {
            swap.push(format!("{alter}ALTER COLUMN {col} DROP DEFAULT"));
        }
        if f.not_null {
            swap.push(format!("{alter}ALTER COLUMN {col} DROP NOT NULL"));
        }
        swap.push(format!("{alter}RENAME COLUMN {col} TO {old}"));
        swap.push(format!("{alter}RENAME COLUMN {fresh} TO {col}"));
        let mut default = c.default.clone();
        for q in f.sequences.iter().filter(|q| q.default) {
            swap.push(format!("ALTER SEQUENCE {} AS {to}", q.name));
            default = format!("nextval({}::regclass)", lit(&q.name));
        }
        if !default.is_empty() {
            swap.push(format!("{alter}ALTER COLUMN {col} SET DEFAULT {default}"));
        }
        for q in &f.sequences {
            swap.push(format!("ALTER SEQUENCE {} OWNED BY {t}.{col}", q.name));
        }
        let comment = |swap: &mut Vec<String>, on: String, text: &str| {
            if !text.is_empty() {
                swap.push(format!("COMMENT ON {on} IS {}", lit(text)));
            }
        };
        for (i, x) in f.indexes.iter().enumerate() {
            let twin = quote_ident(&self.twins[i].name);
            if x.constraint.is_empty() {
                swap.push(format!("ALTER INDEX {} RENAME TO {}", self.in_schema(&self.twins[i].name), quote_ident(&x.name)));
            } else {
                let kind = match x.typ.as_str() { "p" => "PRIMARY KEY", "u" => "UNIQUE", _ => "" };
                swap.push(format!("{alter}ADD CONSTRAINT {} {kind} USING INDEX {twin}", quote_ident(&x.constraint)));
            }
            comment(&mut swap, format!("INDEX {}", self.in_schema(&x.name)), &x.comment);
            comment(&mut swap, format!("CONSTRAINT {} ON {t}", quote_ident(&x.constraint)), &x.con_comment);
            if x.clustered {
                swap.push(format!("{alter}CLUSTER ON {}", quote_ident(&x.name)));
            }
        }
        for (i, k) in f.constraints.iter().enumerate() {
            swap.push(format!("{alter}RENAME CONSTRAINT {} TO {}", quote_ident(&self.constraints[i].name), quote_ident(&k.name)));
            comment(&mut swap, format!("CONSTRAINT {} ON {t}", quote_ident(&k.name)), &k.comment);
        }
        if major >= 18 && self.not_null && !f.not_null_name.is_empty() {
            let (table, was) = (lit(&t), lit(&f.not_null_name));
            swap.push(format!(
                "DO $rz$ DECLARE c name; BEGIN\n  SELECT conname INTO c FROM pg_catalog.pg_constraint WHERE contype = 'n' AND conrelid = {table}::regclass\n    AND conkey = ARRAY[(SELECT attnum FROM pg_catalog.pg_attribute WHERE attrelid = {table}::regclass AND attname = {})];\n  IF c IS NOT NULL AND c <> {was} THEN\n    EXECUTE format('ALTER TABLE %s RENAME CONSTRAINT %I TO %I', {table}, c, {was});\n  END IF;\nEND $rz$",
                lit(&self.name)));
        }
        comment(&mut swap, format!("COLUMN {t}.{col}"), &f.comment);
        swap.extend(order.iter().filter(|id| ids.contains(id.as_str())).filter_map(|id| want.render_node(id, &|_| true, None)).map(|st| st.sql));
        for d in &f.dependents {
            swap.extend(d.keep.iter().cloned());
        }
        let positional = format!("    RAISE EXCEPTION USING MESSAGE = {};\n", lit(&format!(
            "rizome: the old value of {t}.{col} cannot be written; name the columns in INSERT and COPY until rizome apply --phase contract has run")));
        swap.push(format!(
            "CREATE FUNCTION {}() RETURNS trigger\nLANGUAGE plpgsql SET search_path = public AS $rz$\nBEGIN\n  IF TG_OP = 'INSERT' THEN\n    IF NEW.{old}::text IS NOT NULL THEN\n  {positional}    END IF;\n    RETURN NEW;\n  END IF;\n  IF NEW.{old}::text IS NOT NULL AND NEW.{old}::text IS DISTINCT FROM OLD.{old}::text THEN\n{positional}  END IF;\n  IF NEW.{col}::text IS DISTINCT FROM OLD.{col}::text THEN\n    NEW.{old} := NULL;\n  END IF;\n  RETURN NEW;\nEND $rz$",
            self.retire_fn()));
        swap.push(format!("CREATE TRIGGER {} BEFORE INSERT OR UPDATE ON {t} FOR EACH ROW EXECUTE FUNCTION {}()", quote_ident(RETIRE_TRIGGER), self.retire_fn()));
        swap.push(format!("{alter}ENABLE ALWAYS TRIGGER {}", quote_ident(RETIRE_TRIGGER)));

        let contract = vec![format!("DROP TRIGGER {} ON {t}", quote_ident(RETIRE_TRIGGER)), format!("DROP FUNCTION {}()", self.retire_fn()),
            format!("{alter}DROP COLUMN {old}")];
        self.statements = ExpandStatements { prepare, indexes, validate, swap, contract };

        let (schema, relation) = (&self.schema, &self.relation);
        let on_table = |kind: Kind, sub: &str| model::id(kind, schema, relation, sub);
        let mut hidden = vec![
            on_table(Kind::Column, &self.new_name()), on_table(Kind::Column, &self.old_name()),
            on_table(Kind::Trigger, SYNC_TRIGGER), on_table(Kind::Trigger, RETIRE_TRIGGER),
            on_table(Kind::Constraint, &self.nn_name()),
        ];
        hidden.extend(self.twins.iter().map(|x| model::id(Kind::Index, schema, &x.name, "")));
        for k in &self.constraints {
            hidden.extend([on_table(Kind::Constraint, &k.name), on_table(Kind::FK, &k.name)]);
        }
        self.hidden = hidden;
    }

    pub async fn name_taken(&self, db: &PgPool) -> Res<String> {
        let mut names = vec![self.new_name(), self.old_name(), self.nn_name()];
        names.extend(self.twins.iter().chain(&self.constraints).map(|t| t.name.clone()));
        for name in names {
            let taken: bool = db::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = to_regclass($1) AND attname = $2)
				OR EXISTS (SELECT 1 FROM pg_constraint WHERE conrelid = to_regclass($1) AND conname = $2)
				OR to_regclass($3) IS NOT NULL").bind(self.table_name()).bind(&name).bind(self.in_schema(&name)).fetch_one(db).await?;
            if taken {
                return Ok(name);
            }
        }
        let q = format!("SELECT name FROM (
			SELECT tgname::text AS name FROM pg_trigger WHERE tgrelid = to_regclass($1) AND tgname IN ('{SYNC_TRIGGER}', '{RETIRE_TRIGGER}')
			UNION ALL SELECT proname::text FROM pg_proc WHERE oid IN (to_regprocedure($2), to_regprocedure($3))) x LIMIT 1");
        let name: Option<String> = db::query_scalar(&q).bind(self.table_name()).bind(format!("{}()", self.sync_fn()))
            .bind(format!("{}()", self.retire_fn())).fetch_optional(db).await?;
        Ok(name.unwrap_or_default())
    }

    pub async fn scratch(&self, db: &PgPool) -> Result<(), String> {
        let mut conn = db.acquire().await.map_err(|e| pg_text(&e))?;
        let schema = format!("CREATE SCHEMA IF NOT EXISTS {STATE_SCHEMA}");
        let s = &self.statements;
        let run = ["SET search_path = public", &schema].into_iter()
            .chain(s.prepare.iter().chain(&s.indexes).chain(&s.validate).map(String::as_str))
            .chain(["BEGIN"]).chain(s.swap.iter().map(String::as_str)).chain(["COMMIT"])
            .chain(s.contract.iter().map(String::as_str));
        for q in run {
            if let Err(e) = db::unprepared(q).execute(&mut *conn).await {
                let _ = db::raw_sql("ROLLBACK").execute(&mut *conn).await;
                return Err(format!("{}: {}", super::first_line(q), pg_text(&e)));
            }
        }
        Ok(())
    }

    pub fn script(&self) -> String {
        let mut b = String::new();
        let phase = |b: &mut String, name: &str, statements: &[String]| {
            if statements.is_empty() {
                return;
            }
            *b += &format!("-- expand {} · {name}\n", self.column);
            for q in statements {
                *b += &format!("{q};\n");
            }
        };
        let s = &self.statements;
        phase(&mut b, "prepare", &s.prepare);
        if !self.skip_backfill {
            b += &format!("-- expand {} · backfill, in batches\n-- {};\n", self.column, self.backfill_sql("<range>"));
        }
        phase(&mut b, "indexes", &s.indexes);
        phase(&mut b, "validate", &s.validate);
        phase(&mut b, "swap", &s.swap);
        phase(&mut b, "contract (rizome apply --phase contract)", &s.contract);
        b
    }

    fn stale(&self) -> String {
        format!("{}::text IS DISTINCT FROM ({})::{}::text", quote_ident(&self.new_name()), self.using, self.to)
    }

    fn backfill_sql(&self, filter: &str) -> String {
        format!("UPDATE {} SET {} = NULL WHERE {filter} AND {}", self.table_name(), quote_ident(&self.new_name()), self.stale())
    }
}

impl Target {
    pub async fn expands(&self) -> Res<Vec<ExpandRow>> {
        let exists: bool = db::query_scalar(&format!("SELECT to_regclass('{STATE_SCHEMA}.expand') IS NOT NULL")).fetch_one(&self.db).await?;
        if !exists {
            return Ok(vec![]);
        }
        let mut out = Vec::new();
        for r in db::query(&format!("SELECT spec::text, phase, rows_done FROM {STATE_SCHEMA}.expand ORDER BY column_id COLLATE \"C\""))
            .fetch_all(&self.db).await? {
            let spec: String = r.try_get(0)?;
            out.push(ExpandRow { spec: serde_json::from_str(&spec)?, phase: r.try_get(1)?, rows_done: r.try_get(2)? });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn annotation_text_must_be_one_enclosed_fragment() {
        for ok in ["integer", "numeric(10,2)", "text[]", "n + length(')((;')", "int /* ) ; */", "int -- )", "$$)$$"] {
            assert!(super::enclosed(ok), "{ok:?}");
        }
        for bad in ["", " ", "-- int", "/* int */", "int)", "(int", "int) AS (SELECT 1", "int;", "'int", "int --\r)", "int\r", "/* int"] {
            assert!(!super::enclosed(bad), "{bad:?}");
        }
    }
}
