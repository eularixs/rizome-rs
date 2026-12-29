//! What pull cannot write (port of adapters/postgres/unsupported.go).

use super::{not_ext_member, user_schemas, Res};
use crate::db::{self, PgPool, Row};
use crate::model::{Error, Errors};

pub const CODE_UNSUPPORTED_OBJECT: &str = "UNSUPPORTED_OBJECT";

pub async fn unsupported(db: &PgPool) -> Res<Errors> {
    let us = user_schemas();
    let q = format!("SELECT what, name FROM (
        SELECT CASE WHEN c.relispartition THEN 'partition' WHEN c.relkind = 'p' THEN 'partitioned table' ELSE 'foreign table' END AS what,
            format('%I.%I', n.nspname, c.relname) AS name
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE (c.relkind IN ('p', 'f') OR (c.relkind = 'r' AND c.relispartition)) AND {us} AND {}
        UNION ALL
        SELECT CASE t.typtype WHEN 'c' THEN 'composite type' WHEN 'r' THEN 'range type' ELSE 'base type' END, format('%I.%I', n.nspname, t.typname)
        FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace LEFT JOIN pg_class c ON c.oid = t.typrelid
        WHERE (t.typtype = 'r' OR (t.typtype = 'c' AND c.relkind = 'c') OR (t.typtype = 'b' AND t.typcategory <> 'A'))
            AND {us} AND {}
        UNION ALL
        SELECT 'policy', format('%I on %I.%I', p.polname, n.nspname, c.relname)
        FROM pg_policy p JOIN pg_class c ON c.oid = p.polrelid JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE {us}
        UNION ALL
        SELECT 'publication', format('%I', pubname) FROM pg_publication
        UNION ALL
        SELECT 'rule', format('%I on %I.%I', r.rulename, n.nspname, c.relname)
        FROM pg_rewrite r JOIN pg_class c ON c.oid = r.ev_class JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE r.rulename <> '_RETURN' AND {us} AND {}
        UNION ALL
        SELECT 'event trigger', format('%I', evtname) FROM pg_event_trigger e WHERE {}
        UNION ALL
        SELECT CASE p.prokind WHEN 'a' THEN 'aggregate' ELSE 'window function' END, p.oid::regprocedure::text
        FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
        WHERE p.prokind IN ('a', 'w') AND {us} AND {}
        UNION ALL
        SELECT 'sequence owned by a column without being its default', format('%I.%I', n.nspname, c.relname)
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.refclassid = 'pg_class'::regclass
            AND d.refobjsubid > 0 AND d.deptype = 'a'
        WHERE c.relkind = 'S' AND {us} AND {}
            AND NOT EXISTS (SELECT 1 FROM pg_attrdef a WHERE a.adrelid = d.refobjid AND a.adnum = d.refobjsubid
                AND pg_get_expr(a.adbin, a.adrelid) = 'nextval(' || quote_literal(c.oid::regclass::text) || '::regclass)')
        ) u ORDER BY 1, 2",
        not_ext_member("pg_class", "c.oid"), not_ext_member("pg_type", "t.oid"), not_ext_member("pg_class", "c.oid"),
        not_ext_member("pg_event_trigger", "e.oid"), not_ext_member("pg_proc", "p.oid"), not_ext_member("pg_class", "c.oid"));
    let mut out = Errors::new();
    for r in db::query(&q).fetch_all(db).await.map_err(|e| format!("read catalog: {e}"))? {
        let (what, name): (String, String) = (r.try_get(0)?, r.try_get(1)?);
        out.push(Error { code: CODE_UNSUPPORTED_OBJECT.into(), msg: format!("{what} {name} cannot be written to schema files; pull leaves it out"),
            fix: "manage it outside rizome".into(), ..Default::default() });
    }
    Ok(out)
}
