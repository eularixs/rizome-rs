use super::*;
use crate::postgres::target::state_ddl;
use crate::postgres::{first_line, keep_code, read_catalog_tx, upsert, DbFail, Declared, Record, Rejected, Session};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct Hook(pub Arc<dyn Fn(&str) + Send + Sync>);

impl fmt::Debug for Hook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Hook")
    }
}

pub struct ExpandRun<'a> {
    pub spec: ExpandSpec,
    pub column: ExpandColumn,
    pub record: &'a Record,
    pub declared: Declared<'a>,
    pub last: bool,
    pub force: bool,
    pub batch_size: usize,
    pub batch_delay: Duration,
    pub hook: Option<Hook>,
}

impl ExpandRun<'_> {
    fn hook(&self, point: &str) {
        if let Some(h) = &self.hook {
            (h.0)(point);
        }
    }

    fn refused(&self, code: &str, msg: impl Into<String>, fix: &str) -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(Rejected(vec![model::Error::new(code, &self.spec.column, Default::default(), msg, fix)]))
    }

    fn changed(&self, msg: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
        self.refused(CODE_EXPAND_STATE_CHANGED, msg, "abort the change (rizome apply --abort) and start again")
    }

    fn conversion(&self, msg: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
        self.refused(CODE_EXPAND_CONVERSION, msg, "fix the data or the using expression")
    }
}

fn failed(e: db::Error) -> Box<dyn std::error::Error + Send + Sync> {
    keep_code(pg_text(&e), &e)
}

fn headed(q: &str, e: db::Error) -> Box<dyn std::error::Error + Send + Sync> {
    keep_code(format!("{}: {}", first_line(q), pg_text(&e)), &e)
}

async fn exec(conn: &mut PgConnection, q: &str) -> Res<()> {
    db::unprepared(q).execute(conn).await.map_err(|e| headed(q, e))?;
    Ok(())
}

async fn exec_all(conn: &mut PgConnection, statements: &[String]) -> Res<()> {
    for q in statements {
        exec(conn, q).await?;
    }
    Ok(())
}

async fn retry_step<T>(out: Res<T>, tries: &mut u32, wait: &mut Duration, run: &ExpandRun<'_>) -> Option<Res<T>> {
    if let Err(e) = &out {
        if e.downcast_ref::<DbFail>().is_some_and(|d| ["55P03", "40P01", "40001"].contains(&d.code.as_str())) {
            if *tries == 10 {
                return Some(Err(run.refused(CODE_EXPAND_LOCK_TIMEOUT, e.to_string(), "run apply again when the table is quieter")));
            }
            run.hook("retry");
            tokio::time::sleep(*wait).await;
            *tries += 1;
            *wait = (*wait * 2).min(Duration::from_secs(30));
            return None;
        }
    }
    Some(out)
}

macro_rules! in_tx {
    ($s:expr, $run:expr, |$tx:ident| $body:expr) => {{
        let (mut tries, mut wait) = (0, Duration::from_secs(1));
        loop {
            let out = async {
                let mut t = db::begin(&mut $s.conn).await.map_err(failed)?;
                for q in ["SET TRANSACTION ISOLATION LEVEL READ COMMITTED", "SET LOCAL lock_timeout = '2s'", "SET LOCAL search_path = public"] {
                    db::raw_sql(q).execute(&mut *t).await.map_err(failed)?;
                }
                let $tx: &mut PgConnection = &mut t;
                let v = $body;
                t.commit().await.map_err(failed)?;
                Res::Ok(v)
            }
            .await;
            if let Some(r) = retry_step(out, &mut tries, &mut wait, &$run).await {
                break r;
            }
        }
    }};
}

#[derive(Clone, Default)]
struct Batch {
    lo: Option<Vec<String>>,
    hi: Option<Vec<String>>,
}

macro_rules! walk {
    ($s:expr, $run:expr, $start:expr, |$tx:ident, $b:ident| $body:expr) => {
        async {
            let size = $run.batch_size.max(1);
            let mut lo: Option<Vec<String>> = $start;
            loop {
                let hi = in_tx!($s, $run, |$tx| {
                    let hi = key_at($tx, &$run.spec, &Batch { lo: lo.clone(), hi: None }, size).await?;
                    let $b = Batch { lo: lo.clone(), hi: hi.clone() };
                    $body;
                    hi
                })?;
                if hi.is_none() {
                    return Res::Ok(());
                }
                lo = hi;
                tokio::time::sleep($run.batch_delay).await;
            }
        }
        .await
    };
}

fn range(spec: &ExpandSpec, b: &Batch) -> (String, Vec<String>) {
    let mut args = Vec::new();
    let names: Vec<String> = spec.key.iter().map(|k| format!("{}.{}", spec.table_name(), quote_ident(&k.name))).collect();
    let mut parts = vec!["true".to_string()];
    for (op, values) in [(">", &b.lo), ("<=", &b.hi)] {
        let Some(values) = values else { continue };
        let mut params = Vec::new();
        for (i, v) in values.iter().enumerate() {
            args.push(v.clone());
            params.push(format!("${}::text::{}", args.len(), spec.key[i].typ));
        }
        parts.push(format!("({}) {op} ({})", names.join(", "), params.join(", ")));
    }
    (parts.join(" AND "), args)
}

async fn affected(conn: &mut PgConnection, q: &str, args: &[String]) -> Res<u64> {
    db::affected(conn, q, args).await.map_err(failed)
}

async fn key_at(conn: &mut PgConnection, spec: &ExpandSpec, b: &Batch, n: usize) -> Res<Option<Vec<String>>> {
    let order: Vec<String> = spec.key.iter().map(|k| format!("{}.{}", spec.table_name(), quote_ident(&k.name))).collect();
    let cols: Vec<String> = order.iter().map(|name| format!("{name}::text")).collect();
    let (filter, args) = range(spec, b);
    let q = format!("SELECT {} FROM {} WHERE {filter} ORDER BY {} OFFSET {} LIMIT 1", cols.join(", "), spec.table_name(), order.join(", "), n - 1);
    let mut query = db::query(&q);
    for a in &args {
        query = query.bind(a.clone());
    }
    let Some(r) = query.fetch_optional(conn).await.map_err(failed)? else { return Ok(None) };
    let mut out = Vec::new();
    for i in 0..cols.len() {
        out.push(r.try_get(i)?);
    }
    Ok(Some(out))
}

fn data_error(e: &(dyn std::error::Error + Send + Sync + 'static)) -> Option<String> {
    let d = e.downcast_ref::<DbFail>()?;
    (d.code.starts_with("22") || d.code.starts_with("23") || d.code == "P0001").then(|| d.message.clone())
}

#[derive(Debug)]
struct Rollback;

impl fmt::Display for Rollback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("rollback")
    }
}

impl std::error::Error for Rollback {}

async fn probe(s: &mut Session, run: &ExpandRun<'_>, b: &Batch) -> Res<()> {
    let spec = &run.spec;
    let out: Res<()> = in_tx!(s, run, |tx| {
        let mut kind = spec.to.clone();
        if !spec.collation.is_empty() {
            kind += &format!(" COLLATE {}", quote_ident(&spec.collation));
        }
        let create = format!("CREATE TEMP TABLE rz_probe (v {kind}) ON COMMIT DROP");
        db::unprepared(&create).execute(&mut *tx).await.map_err(failed)?;
        let (filter, args) = range(spec, b);
        let insert = format!("INSERT INTO rz_probe SELECT {} FROM {} WHERE {filter}", spec.using, spec.table_name());
        affected(tx, &insert, &args).await?;
        Err::<(), Box<dyn std::error::Error + Send + Sync>>(Box::new(Rollback))?
    });
    match out {
        Err(e) if e.is::<Rollback>() => Ok(()),
        out => out,
    }
}

async fn bad_key(s: &mut Session, run: &ExpandRun<'_>, mut b: Batch, mut size: usize,
    mut cause: Box<dyn std::error::Error + Send + Sync>) -> Res<()> {
    while size > 1 {
        let half = size / 2;
        let mid = in_tx!(s, run, |tx| key_at(tx, &run.spec, &b, half).await?)?;
        if mid.is_none() {
            size = half;
            continue;
        }
        match probe(s, run, &Batch { lo: b.lo.clone(), hi: mid.clone() }).await {
            Err(e) => (b.hi, size, cause) = (mid, half, e),
            Ok(()) => (b.lo, size) = (mid, size - half),
        }
    }
    let key = in_tx!(s, run, |tx| key_at(tx, &run.spec, &b, 1).await?)?.unwrap_or_default();
    let parts: Vec<String> = key.iter().zip(&run.spec.key).map(|(v, k)| format!("{}={v}", k.name)).collect();
    let msg = data_error(&*cause).unwrap_or_default();
    Err(run.conversion(format!("value at key ({}) cannot be converted: {msg}", parts.join(", "))))
}

async fn preflight(s: &mut Session, run: &ExpandRun<'_>) -> Res<()> {
    let spec = &run.spec;
    if !spec.skip_backfill {
        let size = run.batch_size.max(1);
        let mut lo: Option<Vec<String>> = None;
        loop {
            let hi = in_tx!(s, run, |tx| key_at(tx, spec, &Batch { lo: lo.clone(), hi: None }, size).await?)?;
            let b = Batch { lo, hi: hi.clone() };
            if let Err(e) = probe(s, run, &b).await {
                if data_error(&*e).is_none() {
                    return Err(e);
                }
                return bad_key(s, run, b, size, e).await;
            }
            if spec.not_null {
                let nulls: i64 = in_tx!(s, run, |tx| {
                    let (filter, args) = range(spec, &b);
                    let q = format!("SELECT count(*) FROM {} WHERE {filter} AND (({})::{}) IS NULL", spec.table_name(), spec.using, spec.to);
                    let mut query = db::query_scalar(&q);
                    for a in &args {
                        query = query.bind(a.clone());
                    }
                    query.fetch_one(&mut *tx).await.map_err(failed)?
                })?;
                if nulls > 0 {
                    return Err(run.conversion(format!("{nulls} value(s) convert to null, but the column is NOT NULL")));
                }
            }
            if hi.is_none() {
                break;
            }
            lo = hi;
        }
    }
    collisions(s, run).await
}

async fn collisions(s: &mut Session, run: &ExpandRun<'_>) -> Res<()> {
    let spec = &run.spec;
    let out: Res<()> = in_tx!(s, run, |tx| {
        let mut columns = Vec::new();
        for r in db::query("SELECT attname FROM pg_attribute WHERE attrelid = to_regclass($1) AND attnum > 0 AND NOT attisdropped
			ORDER BY attnum").bind(spec.table_name()).fetch_all(&mut *tx).await.map_err(failed)? {
            let name: String = r.try_get(0)?;
            let mut column = quote_ident(&name);
            if name == spec.name {
                column = format!("({})::{}", spec.using, spec.to);
                if !spec.collation.is_empty() {
                    column += &format!(" COLLATE {}", quote_ident(&spec.collation));
                }
                column += &format!(" AS {}", quote_ident(&name));
            }
            columns.push(column);
        }
        for twin in &spec.twins {
            let (mut keys, mut filter, mut distinct) = (Vec::new(), String::new(), false);
            for r in db::query("SELECT '(' || pg_get_indexdef(i.indexrelid, k, true) || ')', coalesce(pg_get_expr(i.indpred, i.indrelid), 'true'),
				coalesce(to_jsonb(i) ->> 'indnullsnotdistinct', 'false') <> 'true'
				FROM pg_index i, generate_series(1, i.indnkeyatts) k WHERE i.indexrelid = to_regclass($1) AND i.indisunique ORDER BY k")
                .bind(spec.in_schema(&twin.was)).fetch_all(&mut *tx).await.map_err(failed)? {
                keys.push(r.try_get::<String, _>(0)?);
                (filter, distinct) = (r.try_get(1)?, r.try_get(2)?);
            }
            if keys.is_empty() {
                continue;
            }
            if distinct {
                for key in &keys {
                    filter = format!("({filter}) AND {key} IS NOT NULL");
                }
            }
            let q = format!("SELECT EXISTS (SELECT 1 FROM (SELECT {} FROM {}) AS v WHERE {filter} GROUP BY {} HAVING count(*) > 1)",
                columns.join(", "), spec.table_name(), keys.join(", "));
            let found: bool = db::query_scalar(&q).fetch_one(&mut *tx).await.map_err(failed)?;
            if found {
                Err(run.conversion(format!("two rows collide in unique index {} after the conversion", twin.was)))?;
            }
        }
    });
    match out {
        Err(e) => Err(data_error(&*e).map(|msg| run.conversion(format!("a row cannot be converted: {msg}"))).unwrap_or(e)),
        ok => ok,
    }
}

async fn trigger_xmin(conn: &mut PgConnection, spec: &ExpandSpec, trigger: &str, function: &str) -> Res<String> {
    let out: Option<String> = db::query_scalar("SELECT t.xmin::text || '/' || p.xmin::text FROM pg_trigger t JOIN pg_proc p ON p.oid = t.tgfoid
		WHERE t.tgrelid = to_regclass($1) AND t.tgname = $2 AND t.tgenabled = 'A' AND p.oid = to_regprocedure($3)")
        .bind(spec.table_name()).bind(trigger).bind(format!("{function}()")).fetch_optional(conn).await.map_err(failed)?;
    Ok(out.unwrap_or_default())
}

fn spec_json(spec: &ExpandSpec) -> Res<String> {
    Ok(String::from_utf8(crate::state::go_json(spec)?)?)
}

async fn prepare(s: &mut Session, run: &mut ExpandRun<'_>) -> Res<()> {
    preflight(s, run).await?;
    run.hook("preflight");
    let phase = if run.spec.skip_backfill { PHASE_BACKFILLED } else { PHASE_EXPANDED };
    in_tx!(s, run, |tx| {
        exec_all(tx, &run.spec.statements.prepare).await?;
        run.spec.xmin = trigger_xmin(tx, &run.spec, SYNC_TRIGGER, &run.spec.sync_fn()).await?;
        let q = format!("INSERT INTO {STATE_SCHEMA}.expand (table_id, column_id, phase, spec) VALUES ($1, $2, $3, $4::jsonb)");
        db::query(&q).bind(&run.spec.table).bind(&run.spec.column).bind(phase).bind(spec_json(&run.spec)?)
            .execute(&mut *tx).await.map_err(failed)?;
    })?;
    run.hook("prepared");
    Ok(())
}

async fn backfill(s: &mut Session, run: &ExpandRun<'_>) -> Res<()> {
    let spec = &run.spec;
    let q = format!("SELECT cursor::text FROM {STATE_SCHEMA}.expand WHERE table_id = $1");
    let raw: Option<String> = db::query_scalar(&q).bind(&spec.table).fetch_one(&mut *s.conn).await.map_err(failed)?;
    let cursor: Option<Vec<String>> = match raw {
        Some(raw) => serde_json::from_str(&raw)?,
        None => None,
    };
    let done: Res<()> = walk!(s, run, cursor.clone(), |tx, b| {
        let (filter, args) = range(spec, &b);
        let n = affected(tx, &spec.backfill_sql(&filter), &args).await? as i64;
        match &b.hi {
            None => {
                let q = format!("UPDATE {STATE_SCHEMA}.expand SET rows_done = rows_done + $2, phase = 'backfilled', updated_at = now()
				WHERE table_id = $1");
                db::query(&q).bind(&spec.table).bind(n).execute(&mut *tx).await.map_err(failed)?;
            }
            Some(hi) => {
                let q = format!("UPDATE {STATE_SCHEMA}.expand SET cursor = $3::jsonb, rows_done = rows_done + $2, updated_at = now()
				WHERE table_id = $1");
                db::query(&q).bind(&spec.table).bind(n).bind(String::from_utf8(crate::state::go_json(hi)?)?)
                    .execute(&mut *tx).await.map_err(failed)?;
            }
        }
        run.hook("batch-uncommitted")
    });
    if let Err(e) = done {
        return Err(data_error(&*e).map(|msg| run.conversion(format!("the backfill cannot convert a row: {msg}"))).unwrap_or(e));
    }
    run.hook("backfilled");
    Ok(())
}

async fn index(s: &mut Session, run: &ExpandRun<'_>, twin: &Twin, create: &str) -> Res<()> {
    let name = run.spec.in_schema(&twin.name);
    let found = db::query("SELECT pg_get_indexdef(indexrelid), indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)")
        .bind(&name).fetch_optional(&mut *s.conn).await.map_err(failed)?;
    if let Some(r) = found {
        let (def, valid): (String, bool) = (r.try_get(0)?, r.try_get(1)?);
        if !valid {
            exec(&mut s.conn, &format!("DROP INDEX CONCURRENTLY {name}")).await?;
        } else if def != twin.def {
            return Err(run.changed(format!("index {} is not the one rizome builds", twin.name)));
        } else {
            return Ok(());
        }
    }
    for q in ["SET lock_timeout = 0", create] {
        if let Err(e) = exec(&mut s.conn, q).await {
            let invalid: Option<bool> = db::query_scalar("SELECT NOT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)")
                .bind(&name).fetch_optional(&mut *s.conn).await.ok().flatten();
            if invalid == Some(true) {
                let _ = exec(&mut s.conn, &format!("DROP INDEX CONCURRENTLY IF EXISTS {name}")).await;
            }
            return Err(data_error(&*e).map(|msg| run.conversion(format!("index {} cannot be built: {msg}", twin.was))).unwrap_or(e));
        }
    }
    exec(&mut s.conn, "RESET lock_timeout").await
}

async fn constraint(s: &mut Session, run: &ExpandRun<'_>, name: &str, add: &str, validate: &str) -> Res<()> {
    let valid: Option<bool> = db::query_scalar("SELECT convalidated FROM pg_constraint WHERE conrelid = to_regclass($1) AND conname = $2")
        .bind(run.spec.table_name()).bind(name).fetch_optional(&mut *s.conn).await.map_err(failed)?;
    match valid {
        None => {
            in_tx!(s, run, |tx| exec(tx, add).await?)?;
            run.hook(&format!("constraint-added:{name}"));
        }
        Some(true) => return Ok(()),
        Some(false) => {}
    }
    let done: Res<()> = in_tx!(s, run, |tx| exec(tx, validate).await?);
    if let Err(e) = done {
        return Err(data_error(&*e).map(|msg| run.conversion(format!("constraint {name} does not hold: {msg}"))).unwrap_or(e));
    }
    run.hook(&format!("constraint-validated:{name}"));
    Ok(())
}

async fn build(s: &mut Session, run: &ExpandRun<'_>) -> Res<()> {
    let spec = &run.spec;
    for (twin, create) in spec.twins.iter().zip(&spec.statements.indexes) {
        index(s, run, twin, create).await?;
        run.hook(&format!("index:{}", twin.was));
    }
    let v = &spec.statements.validate;
    for (i, twin) in spec.constraints.iter().enumerate() {
        constraint(s, run, &twin.name, &v[2 * i], &v[2 * i + 1]).await?;
    }
    if spec.not_null {
        let nn = &v[2 * spec.constraints.len()..];
        let done: bool = db::query_scalar("SELECT attnotnull FROM pg_attribute WHERE attrelid = to_regclass($1) AND attname = $2")
            .bind(spec.table_name()).bind(spec.new_name()).fetch_one(&mut *s.conn).await.map_err(failed)?;
        if !done {
            constraint(s, run, &spec.nn_name(), &nn[0], &nn[1]).await?;
            in_tx!(s, run, |tx| exec(tx, &nn[2]).await?)?;
            run.hook("notnull-set");
        }
        let drop = format!("ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}", spec.table_name(), quote_ident(&spec.nn_name()));
        in_tx!(s, run, |tx| exec(tx, &drop).await?)?;
        run.hook("notnull-done");
    }
    let analyze = format!("ANALYZE {} ({})", spec.table_name(), quote_ident(&spec.new_name()));
    in_tx!(s, run, |tx| exec(tx, &analyze).await?)?;
    run.hook("analyzed");
    if !spec.skip_backfill {
        verify(s, run).await?;
    }
    let q = format!("UPDATE {STATE_SCHEMA}.expand SET phase = $2, updated_at = now() WHERE table_id = $1");
    db::query(&q).bind(&spec.table).bind(PHASE_READY).execute(&mut *s.conn).await.map_err(failed)?;
    run.hook("ready");
    Ok(())
}

async fn differing(conn: &mut PgConnection, spec: &ExpandSpec, b: &Batch) -> Res<i64> {
    let (filter, args) = range(spec, b);
    let q = format!("SELECT count(*) FROM {} WHERE {filter} AND {}", spec.table_name(), spec.stale());
    let mut query = db::query_scalar(&q);
    for a in &args {
        query = query.bind(a.clone());
    }
    query.fetch_one(conn).await.map_err(failed)
}

async fn verify(s: &mut Session, run: &ExpandRun<'_>) -> Res<()> {
    let spec = &run.spec;
    let done: Res<()> = walk!(s, run, None, |tx, b| {
        if differing(tx, spec, &b).await? != 0 {
            let (filter, args) = range(spec, &b);
            affected(tx, &spec.backfill_sql(&filter), &args).await?;
            let n = differing(tx, spec, &b).await?;
            if n != 0 {
                Err(run.refused(CODE_EXPAND_VERIFY, format!("{n} row(s) still differ after they were filled again"),
                    "abort the change (rizome apply --abort) and report it"))?;
            }
        }
    });
    match done {
        Err(e) => Err(data_error(&*e).map(|msg| run.conversion(format!("a row cannot be converted: {msg}"))).unwrap_or(e)),
        ok => ok,
    }
}

async fn facts(conn: &mut PgConnection, run: &ExpandRun<'_>, cat: &Catalog) -> Res<ColumnFacts> {
    let mut f = inspect(conn, &run.column).await?;
    f.restore(conn, cat).await?;
    Ok(f)
}

async fn recheck(conn: &mut PgConnection, run: &ExpandRun<'_>) -> Res<ColumnFacts> {
    let spec = &run.spec;
    if trigger_xmin(conn, spec, SYNC_TRIGGER, &spec.sync_fn()).await? != spec.xmin {
        return Err(run.changed("the sync trigger or its function was changed or disabled, so rows may be stale"));
    }
    let cat = read_catalog_tx(conn, run.declared, Some(&run.record.managed)).await?;
    let f = facts(conn, run, &cat).await?;
    if !f.refusals.is_empty() {
        return Err(run.refused(CODE_EXPAND_REFUSED, f.refusals.join("; "), "remove the object, or abort the change"));
    }
    if f.watch() != spec.watch {
        return Err(run.changed("the column, its indexes, constraints, grants or dependents changed since the change started"));
    }
    for twin in &spec.twins {
        let found = db::query("SELECT pg_get_indexdef(indexrelid), indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)")
            .bind(spec.in_schema(&twin.name)).fetch_optional(&mut *conn).await.map_err(failed)?;
        let good = match found {
            Some(r) => r.try_get::<String, _>(0)? == twin.def && r.try_get::<bool, _>(1)?,
            None => false,
        };
        if !good {
            return Err(run.changed(format!("index {} is missing, invalid or changed", twin.name)));
        }
    }
    for k in &spec.constraints {
        let valid: Option<bool> = db::query_scalar("SELECT convalidated FROM pg_constraint WHERE conrelid = to_regclass($1) AND conname = $2")
            .bind(spec.table_name()).bind(&k.name).fetch_optional(&mut *conn).await.map_err(failed)?;
        if valid != Some(true) {
            return Err(run.changed(format!("constraint {} is missing or not validated", k.name)));
        }
    }
    Ok(f)
}

fn kept(f: &ColumnFacts) -> String {
    f.dependents.iter().map(|d| format!("{}\n{}\n", d.id, d.keep.join("\n"))).collect()
}

async fn record(conn: &mut PgConnection, run: &ExpandRun<'_>, cat: &Catalog) -> Res<()> {
    let rec = run.record;
    for id in run.spec.expect.keys() {
        if rec.hashes.get(id).is_none_or(|h| h.is_empty()) {
            continue;
        }
        upsert(conn, cat, rec, id).await?;
    }
    let version = Some(rec.version.clone()).filter(|v| !v.is_empty());
    if run.last {
        let q = format!("INSERT INTO {STATE_SCHEMA}.target (id, version, snapshot, updated_at) VALUES (true, $1, $2, now())
			ON CONFLICT (id) DO UPDATE SET version = $1, snapshot = $2, updated_at = now()");
        db::query(&q).bind(version.clone()).bind(&rec.snapshot).execute(&mut *conn).await.map_err(failed)?;
    }
    let q = format!("INSERT INTO {STATE_SCHEMA}.audit (actor, command, version, from_snapshot, to_snapshot, result, plan, nodes)
		VALUES ($1, $2, $3, $4, $5, 'applied', $6, $7::jsonb)");
    db::query(&q).bind(&rec.actor).bind(&rec.command).bind(version).bind(&rec.from).bind(&rec.snapshot).bind(run.spec.script())
        .bind(String::from_utf8(crate::state::go_json(&rec.hashes)?)?).execute(conn).await.map_err(failed)?;
    Ok(())
}

async fn swap(s: &mut Session, run: &mut ExpandRun<'_>) -> Res<()> {
    in_tx!(s, run, |tx| {
        exec_lock(tx, &run.spec).await?;
        let before = recheck(tx, run).await?;
        exec_all(tx, &run.spec.statements.swap).await?;
        let cat = read_catalog_tx(tx, run.declared, Some(&run.record.managed)).await?;
        let after = facts(tx, run, &cat).await?;
        if !after.dependents.iter().map(|d| &d.id).eq(before.dependents.iter().map(|d| &d.id)) || kept(&after) != kept(&before)
            || after.grants != before.grants || after.comment != before.comment {
            Err(run.changed("grants, comments or dependents would not be the same after the swap"))?;
        }
        run.spec.xmin = trigger_xmin(tx, &run.spec, RETIRE_TRIGGER, &run.spec.retire_fn()).await?;
        record(tx, run, &cat).await?;
        let q = format!("UPDATE {STATE_SCHEMA}.expand SET phase = 'swapped', spec = $2::jsonb, last_error = NULL, updated_at = now()
			WHERE table_id = $1");
        db::query(&q).bind(&run.spec.table).bind(spec_json(&run.spec)?).execute(&mut *tx).await.map_err(failed)?;
        run.hook("swap-uncommitted")
    })?;
    run.hook("swapped");
    Ok(())
}

async fn exec_lock(conn: &mut PgConnection, spec: &ExpandSpec) -> Res<()> {
    let q = format!("LOCK TABLE {} IN ACCESS EXCLUSIVE MODE", spec.table_name());
    db::unprepared(&q).execute(conn).await.map_err(failed)?;
    Ok(())
}

async fn retried(s: &mut Session, run: &ExpandRun<'_>, q: &str) -> Res<()> {
    let (mut tries, mut wait) = (0, Duration::from_secs(1));
    loop {
        let out = exec(&mut s.conn, q).await;
        if let Some(r) = retry_step(out, &mut tries, &mut wait, run).await {
            return r;
        }
    }
}

async fn close(conn: &mut PgConnection, run: &ExpandRun<'_>, result: &str, statements: &[String]) -> Res<()> {
    let q = format!("DELETE FROM {STATE_SCHEMA}.expand WHERE table_id = $1");
    db::query(&q).bind(&run.spec.table).execute(&mut *conn).await.map_err(failed)?;
    let plan: String = statements.iter().map(|q| format!("{q};\n")).collect();
    let rec = run.record;
    let q = format!("INSERT INTO {STATE_SCHEMA}.audit (actor, command, version, from_snapshot, to_snapshot, result, plan)
		VALUES ($1, $2, $3, $4, $5, $6, $7)");
    db::query(&q).bind(&rec.actor).bind(&rec.command).bind(Some(rec.version.clone()).filter(|v| !v.is_empty())).bind(&rec.from)
        .bind(&rec.snapshot).bind(result).bind(plan).execute(conn).await.map_err(failed)?;
    Ok(())
}

impl Session {
    pub async fn contract(&mut self, mut run: ExpandRun<'_>) -> Res<()> {
        self.prepare_expand_session().await?;
        let phase = self.expand_row(&mut run).await?;
        if phase == PHASE_NONE {
            return Ok(());
        }
        let column = run.spec.column.clone();
        if phase != PHASE_SWAPPED {
            return Err(run.refused(CODE_EXPAND_IN_PROGRESS, format!("the change of {column} has not swapped yet ({phase})"),
                "finish it with rizome apply, or rizome apply --abort"));
        }
        let (table, old) = (run.spec.table_name(), run.spec.old_name());
        if !run.force {
            let q = format!("SELECT count(*) FROM {table} WHERE {} IS NOT NULL AND {} IS NULL", quote_ident(&old), quote_ident(&run.spec.name));
            let n: i64 = db::query_scalar(&q).fetch_one(&mut *self.conn).await
                .map_err(|e| keep_code(format!("count rows without a new value in {table}: {}", pg_text(&e)), &e))?;
            if n > 0 {
                return Err(run.refused(CODE_EXPAND_UNFILLED, format!("{n} row(s) have an old value in {old} and no new one"),
                    "fill them, or rizome apply --phase contract --force --allow-hazards DELETES_DATA, which loses the old values"));
            }
        }
        in_tx!(self, run, |tx| {
            exec_lock(tx, &run.spec).await?;
            if trigger_xmin(tx, &run.spec, RETIRE_TRIGGER, &run.spec.retire_fn()).await? != run.spec.xmin {
                Err(run.refused(CODE_EXPAND_STATE_CHANGED,
                    format!("the retire trigger or its function was changed or disabled, so {old} may be needed"),
                    &format!("compare {old} with {} before you remove it by hand", run.spec.name)))?;
            }
            exec_all(tx, &run.spec.statements.contract).await?;
            close(tx, &run, "contracted", &run.spec.statements.contract).await?;
            run.hook("contract-uncommitted")
        })?;
        run.hook("contracted");
        Ok(())
    }

    pub async fn abort(&mut self, mut run: ExpandRun<'_>) -> Res<()> {
        self.prepare_expand_session().await?;
        let phase = self.expand_row(&mut run).await?;
        if phase == PHASE_NONE {
            return Ok(());
        }
        if phase == PHASE_SWAPPED {
            let column = &run.spec.column;
            return Err(run.refused(CODE_EXPAND_IN_PROGRESS,
                format!("the change of {column} has swapped; rows written since exist only in the new column, so it cannot be undone"),
                "rizome apply --phase contract, then change the column back with another apply"));
        }
        let spec = run.spec.clone();
        let t = spec.table_name();
        let table = format!("ALTER TABLE {t} ");
        let mut all = vec![format!("DROP TRIGGER IF EXISTS {} ON {t}", quote_ident(SYNC_TRIGGER)),
            format!("DROP FUNCTION IF EXISTS {}()", spec.sync_fn())];
        all.extend(spec.constraints.iter().map(|k| format!("{table}DROP CONSTRAINT IF EXISTS {}", quote_ident(&k.name))));
        all.push(format!("{table}DROP CONSTRAINT IF EXISTS {}", quote_ident(&spec.nn_name())));
        all.push(format!("{table}ALTER COLUMN {} DROP NOT NULL", quote_ident(&spec.new_name())));
        in_tx!(self, run, |tx| {
            let q = format!("UPDATE {STATE_SCHEMA}.expand SET phase = $2, updated_at = now() WHERE table_id = $1");
            db::query(&q).bind(&spec.table).bind(PHASE_ABORTING).execute(&mut *tx).await.map_err(failed)?;
            exec_all(tx, &all).await?
        })?;
        run.hook("aborting");
        exec(&mut self.conn, "SET lock_timeout = 0").await?;
        for twin in &spec.twins {
            let q = format!("DROP INDEX CONCURRENTLY IF EXISTS {}", spec.in_schema(&twin.name));
            retried(self, &run, &q).await?;
            all.push(q);
            run.hook(&format!("abort-index:{}", twin.was));
        }
        let drops = vec![format!("{table}DROP COLUMN IF EXISTS {}", quote_ident(&spec.new_name()))];
        all.extend(drops.clone());
        in_tx!(self, run, |tx| {
            exec_all(tx, &drops).await?;
            close(tx, &run, "aborted", &all).await?
        })?;
        run.hook("aborted");
        Ok(())
    }

    async fn prepare_expand_session(&mut self) -> Res<()> {
        let session = ["SET search_path = public", "SET row_security = off", "SET statement_timeout = 0",
            "SET DateStyle = 'ISO'", "SET TimeZone = 'UTC'"];
        for q in session.into_iter().map(String::from).chain(OUTPUT_SETTINGS.iter().map(|set| format!("SET {set}"))) {
            exec(&mut self.conn, &q).await?;
        }
        let ddl = state_ddl();
        db::raw_sql(&ddl).execute(&mut *self.conn).await.map_err(|e| format!("create {STATE_SCHEMA}: {}", headed(&ddl, e)))?;
        db::raw_sql(EXPAND_DDL).execute(&mut *self.conn).await.map_err(|e| headed(EXPAND_DDL, e))?;
        Ok(())
    }

    async fn expand_row(&mut self, run: &mut ExpandRun<'_>) -> Res<String> {
        let q = format!("SELECT phase, spec::text FROM {STATE_SCHEMA}.expand WHERE table_id = $1");
        let Some(r) = db::query(&q).bind(&run.spec.table).fetch_optional(&mut *self.conn).await.map_err(failed)? else {
            return Ok(PHASE_NONE.into());
        };
        let spec: String = r.try_get(1)?;
        run.spec = serde_json::from_str(&spec)?;
        Ok(r.try_get(0)?)
    }

    pub async fn expand(&mut self, mut run: ExpandRun<'_>) -> Res<()> {
        self.prepare_expand_session().await?;
        let mut phase = self.expand_row(&mut run).await?;
        for at in [PHASE_NONE, PHASE_EXPANDED, PHASE_BACKFILLED, PHASE_READY] {
            if at != phase {
                continue;
            }
            let done = match at {
                PHASE_NONE => prepare(self, &mut run).await,
                PHASE_EXPANDED => backfill(self, &run).await,
                PHASE_BACKFILLED => build(self, &run).await,
                _ => swap(self, &mut run).await,
            };
            if let Err(e) = done {
                let q = format!("UPDATE {STATE_SCHEMA}.expand SET last_error = $2 WHERE table_id = $1");
                let _ = db::query(&q).bind(&run.spec.table).bind(e.to_string()).execute(&mut *self.conn).await;
                self.audit(run.record, &format!("failed: {e}")).await;
                return Err(e);
            }
            phase = self.expand_row(&mut run).await?;
        }
        if phase == PHASE_ABORTING {
            return Err(run.refused(CODE_EXPAND_IN_PROGRESS, "an abort of this change did not finish", "rizome apply --abort"));
        }
        Ok(())
    }
}
