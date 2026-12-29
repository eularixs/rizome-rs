//! The Postgres driver and a whole apply on real Postgres (Docker). The same
//! expectations hold for both drivers, so run it once per driver:
//!   cargo test --test db -- --ignored
//!   cargo test --test db --no-default-features --features tokio-postgres -- --ignored

use rizome::app::{self, PlanOptions};
use rizome::db::{self, PgPool, Row};
use rizome::postgres::{self, Target, TempDB};
use std::future::Future;

fn majors() -> Vec<i32> {
    match std::env::var("RIZOME_TEST_PG") {
        Ok(v) => v.split(',').map(|s| s.trim().parse().unwrap()).collect(),
        Err(_) => vec![14, 18],
    }
}

async fn temp(major: i32) -> TempDB {
    postgres::start_scratch("", major).await.unwrap().create().await.unwrap()
}

async fn count(db: &PgPool, from: &str) -> i64 {
    db::query_scalar(&format!("SELECT count(*) FROM {from}")).fetch_one(db).await.unwrap()
}

#[tokio::test]
#[ignore]
async fn queries() {
    for major in majors() {
        let t = temp(major).await;
        // Session settings that pg_get_expr output, and so every hash, depends on.
        for (name, want) in [("TimeZone", "UTC"), ("DateStyle", "ISO, MDY"), ("extra_float_digits", "2"), ("client_encoding", "UTF8")] {
            let got: String = db::query_scalar(&format!("SELECT current_setting('{name}')")).fetch_one(&t.db).await.unwrap();
            assert_eq!(got, want, "{name}");
        }

        // Declared parameter types, NULLs and column types.
        let r = db::query("SELECT $1 AS a, $2 AS b, $3::oid::bigint AS c, pg_typeof($3)::text AS d, ARRAY['x','y']::name[] AS e, NULL::text[] AS f, 7::int2 AS g, 1.5::float8::text AS h")
            .bind("é'").bind(None::<String>).bind(42i64).fetch_all(&t.db).await.unwrap().remove(0);
        assert_eq!((r.try_get::<String, _>("a").unwrap(), r.try_get::<Option<String>, _>(1).unwrap()), ("é'".into(), None));
        assert_eq!((r.try_get::<i64, _>("c").unwrap(), r.try_get::<String, _>("d").unwrap()), (42, "bigint".into()));
        assert_eq!((r.try_get::<Vec<String>, _>("e").unwrap(), r.try_get::<Option<Vec<String>>, _>("f").unwrap()), (vec!["x".into(), "y".into()], None));
        assert_eq!(r.try_get::<i16, _>("g").unwrap(), 7);
        assert!(r.try_get::<String, _>("b").is_err(), "NULL into String");
        assert!(r.try_get::<i64, _>("a").is_err(), "text into i64");
        assert!(r.try_get::<String, _>("nope").is_err());

        // The first of many rows, and none.
        let one: i32 = db::query_scalar("SELECT g FROM generate_series(1, 100000) g").fetch_one(&t.db).await.unwrap();
        assert_eq!(one, 1);
        assert!(db::query("SELECT 1 WHERE false").fetch_optional(&t.db).await.unwrap().is_none());
        let none: Result<i32, _> = db::query_scalar("SELECT 1 WHERE false").fetch_one(&t.db).await;
        let e = none.unwrap_err();
        assert_eq!(e.to_string(), "no rows returned by a query that expected to return at least one row");

        // Server errors: code, message and text.
        let e = db::raw_sql("SELECT 1; SELECT * FROM missing").execute(&t.db).await.unwrap_err();
        assert_eq!(db::pg_error(&e), Some(("42P01".into(), r#"relation "missing" does not exist"#.into())));
        assert_eq!(e.to_string(), r#"error returned from database: relation "missing" does not exist"#);
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn client_certificates() {
    let (Ok(url), Ok(dir)) = (std::env::var("RIZOME_TEST_TLS_URL"), std::env::var("RIZOME_TEST_TLS_DIR")) else { return };
    let with = |mode: &str, cert: &str, key: &str| {
        let mut u = format!("{url}?sslmode={mode}&sslrootcert={dir}/ca.crt");
        for (name, file) in [("sslcert", cert), ("sslkey", key)] {
            if !file.is_empty() {
                u += &format!("&{name}={dir}/{file}");
            }
        }
        u
    };
    let open = |u: String| async move {
        let mut c = db::connect(&u).await.map_err(|e| e.to_string())?;
        let dn: String = db::query_scalar("SELECT client_dn FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
            .fetch_one(&mut c).await.map_err(|e| e.to_string())?;
        db::close(c).await;
        Ok::<_, String>(dn)
    };

    for mode in ["prefer", "require", "verify-ca", "verify-full"] {
        for (cert, key) in [("ec.chain.crt", "ec.key"), ("ec.chain.crt", "ec.sec1.key"), ("rsa.chain.crt", "rsa.key"), ("rsa.chain.crt", "rsa.pkcs1.key")] {
            let got = open(with(mode, cert, key)).await;
            println!("{mode} {cert} {key}: {got:?}");
            assert_eq!(got, Ok("/CN=postgres".into()), "{mode} {cert} {key}");
        }
        for (cert, key) in [("", ""), ("wrong.crt", "wrong.key"), ("ec.crt", "ec.key"), ("ec.chain.crt", "rsa.key"),
            ("ec.chain.crt", "ec.encrypted.key"), ("ec.chain.crt", ""), ("", "ec.key"), ("missing.crt", "ec.key")] {
            let got = open(with(mode, cert, key)).await;
            println!("{mode} {cert:?} {key:?}: {got:?}");
            assert!(got.is_err(), "{mode} {cert:?} {key:?}: {got:?}");
        }
    }
    for mode in ["disable", "allow"] {
        for (cert, key) in [("ec.chain.crt", "ec.key"), ("", ""), ("missing.crt", "")] {
            let got = open(with(mode, cert, key)).await;
            println!("{mode} {cert:?} {key:?}: {got:?}");
            assert!(got.unwrap_err().contains("no encryption"), "{mode} {cert:?} {key:?}");
        }
    }
    let pool = db::open_pool(&with("verify-full", "ec.chain.crt", "ec.key")).await.unwrap();
    assert_eq!(count(&pool, "pg_stat_ssl WHERE pid = pg_backend_pid() AND client_dn = '/CN=postgres'").await, 1);
    pool.close().await;
}

/// A dbname parameter names the admin database only: builds still get their own.
#[tokio::test]
#[ignore]
async fn scratch_url_with_dbname() {
    let s = postgres::start_scratch("", 18).await.unwrap();
    let s = postgres::open_scratch(&format!("{}&dbname=postgres", s.url)).await.unwrap();
    let t = s.create().await.unwrap();
    let got: String = db::query_scalar("SELECT current_database()::text").fetch_one(&t.db).await.unwrap();
    assert_eq!(got, t.name);
    t.drop_db().await;
}

/// Polls begin() once, which sends BEGIN, then drops it.
async fn begin_cancelled(c: &mut db::PgConnection) {
    let mut f = std::pin::pin!(db::begin(c));
    std::future::poll_fn(|cx| {
        assert!(f.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    }).await;
}

#[tokio::test]
#[ignore]
async fn transactions_and_pool() {
    let t = temp(18).await;
    db::raw_sql("CREATE TABLE a (id int)").execute(&t.db).await.unwrap();
    {
        let mut c = t.db.acquire().await.unwrap();
        let mut tx = db::begin(&mut c).await.unwrap();
        db::raw_sql("INSERT INTO a VALUES (1)").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();

        // Dropped, also after a failed statement: rolled back, and the connection still works.
        let mut tx = db::begin(&mut c).await.unwrap();
        db::raw_sql("INSERT INTO a VALUES (2)").execute(&mut *tx).await.unwrap();
        db::raw_sql("SELECT 1/0").execute(&mut *tx).await.unwrap_err();
        drop(tx);
        let n: i64 = db::query_scalar("SELECT count(*) FROM a").fetch_one(&mut *c).await.unwrap();
        assert_eq!(n, 1);

        // Back to the pool with an open transaction: its locks go away.
        let mut tx = db::begin(&mut c).await.unwrap();
        db::raw_sql("LOCK TABLE a; INSERT INTO a VALUES (3)").execute(&mut *tx).await.unwrap();
    }
    db::raw_sql("SET lock_timeout = '5s'; ALTER TABLE a ADD COLUMN b int").execute(&t.db).await.unwrap();
    assert_eq!(count(&t.db, "a").await, 1);

    // begin() cancelled after BEGIN was sent: later writes are not caught in
    // the open transaction.
    {
        let mut c = t.db.acquire().await.unwrap();
        begin_cancelled(&mut c).await;
        db::raw_sql("INSERT INTO a VALUES (5)").execute(&mut *c).await.unwrap();
        assert_eq!(count(&t.db, "a").await, 2, "seen from another connection");
        begin_cancelled(&mut c).await;
        drop(c); // back to the pool
        db::raw_sql("INSERT INTO a VALUES (6)").execute(&t.db).await.unwrap();
        let _held = t.db.acquire().await.unwrap();
        assert_eq!(count(&t.db, "a").await, 3, "seen from another connection");
    }

    // At most 4 connections; a fifth waits for one to come back.
    let mut held = Vec::new();
    for _ in 0..4 {
        held.push(t.db.acquire().await.unwrap());
    }
    let soon = std::time::Duration::from_millis(300);
    assert!(tokio::time::timeout(soon, t.db.acquire()).await.is_err());
    held.pop();
    t.db.acquire().await.unwrap();
    drop(held);

    // Read-only requirement queries, and the lock.
    let target = Target { db: t.db.clone() };
    assert!(target.requirement("SELECT id FROM a").await.unwrap());
    assert!(!target.requirement("SELECT id FROM a WHERE id = 9").await.unwrap());
    let e = target.requirement("INSERT INTO a VALUES (4) RETURNING id").await.unwrap_err();
    assert!(e.to_string().contains("read-only transaction"), "{e}");
    let s = target.lock().await.unwrap();
    assert!(postgres::is_locked(&*target.lock().await.err().expect("locked")));
    s.unlock().await;
    target.lock().await.unwrap().unlock().await;

    t.db.close().await;
    assert!(t.db.acquire().await.is_err());
    t.drop_db().await;
}

const V1: &str = "CREATE TABLE item (
  id      bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  sku     varchar(20) NOT NULL,
  ratio   float8 DEFAULT 0.1,
  seen_at timestamptz DEFAULT '2020-01-01 00:00:00+00'::timestamptz,
  CONSTRAINT sku_len CHECK (length(sku) > 0)
);
";

#[tokio::test]
#[ignore]
async fn apply() {
    for major in majors() {
        let t = temp(major).await;
        let dir = std::env::temp_dir().join(format!("rizome-db-{major}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("schema")).unwrap();
        std::fs::write(dir.join("rizome.hcl"), format!("project \"t\" {{\n  postgres = \"{major}\"\n}}\n")).unwrap();
        let write = |sql: String| std::fs::write(dir.join("schema/item.sql"), sql).unwrap();
        let o = || PlanOptions { db: t.url.clone(), allow_hazards: vec!["all".into()], ..Default::default() };
        let p = app::open(&dir, false).unwrap();

        write(V1.into());
        let r = p.apply(o(), "test").await.unwrap();
        assert!(r.applied, "{:?}", r.plan.errors);
        let st = p.status(&t.url, "").await.unwrap();
        assert!(st.drift.is_empty() && st.pending.is_empty(), "{:?} {:?}", st.drift, st.pending);
        db::raw_sql("INSERT INTO item (sku) VALUES ('a'), ('a')").execute(&t.db).await.unwrap();

        // A transactional step and an online one.
        let v2 = V1.replace("  CONSTRAINT", "  note    text NOT NULL DEFAULT 'n',\n  CONSTRAINT");
        let v2 = v2 + "-- @rizome:online\nCREATE INDEX item_note ON item (note);\n";
        write(v2.clone());
        let r = p.apply(o(), "test").await.unwrap();
        assert!(r.applied, "{:?}", r.plan.errors);
        assert!(r.plan.sql.contains("CREATE INDEX CONCURRENTLY"), "{}", r.plan.sql);
        assert_eq!(count(&t.db, "pg_index WHERE indexrelid = 'item_note'::regclass AND indisvalid").await, 1);

        // The transactional step fails on the data: nothing changes, the lock is free again.
        write(v2.replace("length(sku) > 0", "length(sku) > 5"));
        let r = p.apply(o(), "test").await.unwrap();
        assert!(!r.applied && r.plan.errors[0].msg.contains("the transaction rolled back"), "{:?}", r.plan.errors);
        assert_eq!(count(&t.db, "pg_constraint WHERE conname = 'sku_len'").await, 1);

        // An online build fails: the INVALID index is dropped and the failure audited.
        write(v2.clone() + "-- @rizome:online\nCREATE UNIQUE INDEX item_sku ON item (sku);\n");
        let r = p.apply(o(), "test").await.unwrap();
        assert!(!r.applied && r.plan.errors[0].msg.contains("left an INVALID index, which was dropped"), "{:?}", r.plan.errors);
        assert_eq!(count(&t.db, "pg_class WHERE relname = 'item_sku'").await, 0);
        assert_eq!(count(&t.db, "rizome_migration.audit WHERE result LIKE 'failed:%'").await, 1);
        assert_eq!(count(&t.db, "rizome_migration.audit WHERE result = 'applied' AND nodes IS NOT NULL").await, 3);

        write(v2);
        let r = p.apply(o(), "test").await.unwrap();
        assert!(r.applied, "{:?}", r.plan.errors);
        let st = p.status(&t.url, "").await.unwrap();
        assert!(st.drift.is_empty() && st.pending.is_empty(), "{:?} {:?}", st.drift, st.pending);
        assert_eq!(count(&t.db, "item").await, 2);
        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

const POST: &str = "CREATE TABLE post (\n  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,\n  title text\n);\n";

const ARTICLE: &str = "-- @rizome:renamed-from table:public.post\nCREATE TABLE article (\n  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,\n  -- @rizome:renamed-from column:public.post.title\n  headline text\n);\n";

#[tokio::test]
#[ignore]
async fn apply_renamed_from() {
    for major in majors() {
        let dir = std::env::temp_dir().join(format!("rizome-rename-{major}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(args).current_dir(&dir).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
        let p = app::open(&dir, false).unwrap();
        let write = |name: &str, text: &str| {
            let f = dir.join(name);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        };
        let schema = |sql: &str| write("schema/tables/t.sql", &format!("-- @rizome:feature core\n{sql}"));
        write("profiles/main.profile", "profile \"main\" {\n  revision = 1\n  features = [\"core\"]\n}\n");
        for (ver, sql) in [("1.0.0", POST), ("1.1.0", ARTICLE)] {
            schema(sql);
            git(&["add", "-A"]);
            git(&["commit", "-q", "-m", ver]);
            p.create_version("main", ver).await.unwrap();
        }

        let to = p.load(p.working_tree()).await.unwrap();
        schema(POST);
        let base = p.load(p.working_tree()).await.unwrap();
        let pl = p.plan_trees(&base.schema, &to.schema).await.unwrap();
        assert!(pl.sql().contains(r#"ALTER TABLE "public"."post" RENAME TO "article""#) && pl.hazards.is_empty(), "{}", pl.sql());
        schema(ARTICLE);

        let t = temp(major).await;
        let at = |to: &str| PlanOptions { db: t.url.clone(), desired: app::DesiredOptions { to: to.into(), ..Default::default() }, ..Default::default() };
        let r = p.apply(at("main/1.0.0"), "test").await.unwrap();
        assert!(r.applied, "{:?}", r.plan.errors);
        db::raw_sql("INSERT INTO post (title) VALUES ('a'), ('b')").execute(&t.db).await.unwrap();
        db::raw_sql("ALTER SEQUENCE post_id_seq RENAME TO custom_ids; CREATE SEQUENCE post_id_seq").execute(&t.db).await.unwrap();
        let r = p.apply(at("main/1.1.0"), "test").await.unwrap();
        assert!(r.applied, "{:?}", r.plan.errors);
        let sql = &r.plan.sql;
        assert!(!sql.contains("DROP") && !sql.contains("SEQUENCE") && r.plan.plan.as_ref().unwrap().hazards.is_empty(), "{sql}");
        assert_eq!(count(&t.db, "post_id_seq WHERE last_value = 1 AND NOT is_called").await, 1, "unrelated sequence");
        let next: i64 = db::query_scalar("INSERT INTO article (headline) VALUES ('c') RETURNING id").fetch_one(&t.db).await.unwrap();
        assert_eq!(next, 3);
        assert_eq!(count(&t.db, "article WHERE headline IS NOT NULL").await, 3);
        let r = p.plan(at("main/1.1.0")).await.unwrap();
        assert!(r.errors.is_empty() && r.drift.is_empty() && r.changes.is_empty() && r.plan.as_ref().unwrap().empty(), "{:?}\n{}", r.errors, r.sql);

        schema(&ARTICLE.lines().filter(|l| !l.contains("renamed-from")).collect::<Vec<_>>().join("\n"));
        let r = p.plan(at("")).await.unwrap();
        assert!(r.errors.is_empty() && r.changes.is_empty() && r.plan.as_ref().unwrap().empty(), "annotation removed: {:?}\n{}", r.errors, r.sql);
        schema(ARTICLE);
        let hs = p.hashes(&t.url).await.unwrap();
        assert!(hs.len() == 3 && hs.iter().all(|h| !h.node.contains("post")), "{hs:?}");

        let (key, public) = app::keygen(&dir.join("k").to_string_lossy()).unwrap();
        let bundle = p.bundle(&app::BundleOptions { version: "main/1.1.0".into(), key, ..Default::default() }).await.unwrap();
        let b = app::open(&bundle, false).unwrap();
        let unmanaged = temp(major).await;
        db::raw_sql(POST).execute(&unmanaged.db).await.unwrap();
        db::raw_sql("INSERT INTO post (title) VALUES ('x')").execute(&unmanaged.db).await.unwrap();
        let o = PlanOptions { db: unmanaged.url.clone(), desired: app::DesiredOptions { bundle: bundle.to_string_lossy().into_owned(), pub_key: public, ..Default::default() }, ..Default::default() };
        let r = b.apply(o, "test").await.unwrap();
        assert!(r.applied, "{:?}", r.plan.errors);
        assert_eq!(count(&unmanaged.db, "article WHERE headline = 'x'").await, 1, "{}", r.plan.sql);
        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
        unmanaged.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn apply_renamed_from_unrecorded() {
    const BEFORE: &str = "CREATE TABLE post (a int, b int, title text, PRIMARY KEY (a, b), UNIQUE (a, title));\nCREATE TABLE tag (a int, label text, UNIQUE (a, label));\n";
    const AFTER: &str = "-- @rizome:renamed-from table:public.post\nCREATE TABLE article (a int, b int,\n  -- @rizome:renamed-from column:public.post.title\n  headline text, PRIMARY KEY (a, b), UNIQUE (a, headline));\nCREATE TABLE tag (a int,\n  -- @rizome:renamed-from column:public.tag.label\n  name text, UNIQUE (a, name));\n";
    for major in majors() {
        let dir = std::env::temp_dir().join(format!("rizome-unrecorded-{major}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("schema")).unwrap();
        std::fs::write(dir.join("rizome.hcl"), format!("project \"t\" {{\n  postgres = \"{major}\"\n}}\n")).unwrap();
        std::fs::write(dir.join("schema/t.sql"), AFTER).unwrap();
        let t = temp(major).await;
        db::raw_sql(BEFORE).execute(&t.db).await.unwrap();
        db::raw_sql("ALTER TABLE post ADD COLUMN by_hand int; INSERT INTO post VALUES (1, 1, 'x', 7); INSERT INTO tag VALUES (1, 'y')").execute(&t.db).await.unwrap();
        let r = app::open(&dir, false).unwrap().apply(PlanOptions { db: t.url.clone(), ..Default::default() }, "test").await.unwrap();
        assert!(r.applied, "{:?}\n{}", r.plan.errors, r.plan.sql);
        assert_eq!(count(&t.db, "article WHERE headline = 'x' AND by_hand = 7").await, 1);
        assert_eq!(count(&t.db, "tag WHERE name = 'y'").await, 1);
        assert_eq!(count(&t.db, "pg_constraint WHERE conrelid IN ('article'::regclass, 'tag'::regclass) AND contype IN ('p', 'u')").await, 3);
        std::fs::remove_dir_all(&dir).unwrap();
        t.drop_db().await;
    }
}

async fn unrecorded(major: i32, before: &str, after: &str) -> (TempDB, app::PlanResult) {
    let t = temp(major).await;
    db::raw_sql(before).execute(&t.db).await.unwrap();
    let dir = std::env::temp_dir().join(format!("rizome-unrecorded-{}", t.name));
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(dir.join("rizome.hcl"), format!("project \"t\" {{\n  postgres = \"{major}\"\n}}\n")).unwrap();
    std::fs::write(dir.join("schema/t.sql"), after).unwrap();
    let o = PlanOptions { db: t.url.clone(), allow_hazards: vec!["all".into()], ..Default::default() };
    let r = app::open(&dir, false).unwrap().apply(o, "test").await;
    std::fs::remove_dir_all(&dir).unwrap();
    let r = r.unwrap();
    assert!(r.applied, "{:?}\n{}", r.plan.errors, r.plan.sql);
    (t, r.plan)
}

async fn constraints(db: &PgPool, table: &str) -> String {
    db::query_scalar(&format!("SELECT string_agg(conname, ' ' ORDER BY conname COLLATE \"C\") FROM pg_constraint WHERE conrelid = '{table}'::regclass AND contype IN ('p', 'u', 'c', 'f')"))
        .fetch_one(db).await.unwrap()
}

#[tokio::test]
#[ignore]
async fn apply_renamed_from_leaves_hand_made_constraints() {
    const BEFORE: &str = "CREATE TABLE author (id int PRIMARY KEY);
CREATE TABLE post (a int, b int, title text, author_id int REFERENCES author (id), PRIMARY KEY (a, b), UNIQUE (a, title));
CREATE TABLE tag (a int, b int, label text, UNIQUE (a, label));
ALTER TABLE post ADD CONSTRAINT hand_check CHECK (a <= b), ADD UNIQUE (b, title), ADD CONSTRAINT hand_fk FOREIGN KEY (a) REFERENCES author (id);
ALTER TABLE tag ADD CONSTRAINT hand_tag_check CHECK (a <= b), ADD UNIQUE (b, label), ADD CONSTRAINT hand_tag_fk FOREIGN KEY (a) REFERENCES author (id);";
    const AFTER: &str = "CREATE TABLE author (id int PRIMARY KEY);
-- @rizome:renamed-from table:public.post
CREATE TABLE article (a int, b int,
  -- @rizome:renamed-from column:public.post.title
  headline text, author_id int REFERENCES author (id), PRIMARY KEY (a, b), UNIQUE (a, headline));
CREATE TABLE tag (a int, b int,
  -- @rizome:renamed-from column:public.tag.label
  name text, UNIQUE (a, name));";
    for major in majors() {
        let (t, r) = unrecorded(major, BEFORE, AFTER).await;
        for kept in ["hand_", "b_title_key", "b_label_key", "DROP CONSTRAINT", "ADD CONSTRAINT"] {
            assert!(!r.sql.contains(kept), "pg{major} plan has {kept}:\n{}", r.sql);
        }
        assert_eq!(constraints(&t.db, "article").await, "article_a_headline_key article_author_id_fkey article_pkey hand_check hand_fk post_b_title_key");
        assert_eq!(constraints(&t.db, "tag").await, "hand_tag_check hand_tag_fk tag_a_name_key tag_b_label_key");
        t.drop_db().await;
    }
}

#[tokio::test]
#[ignore]
async fn apply_renamed_from_keeps_declared_trigger() {
    const BEFORE: &str = "CREATE TABLE post (id int PRIMARY KEY);
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER post_touch BEFORE UPDATE ON post FOR EACH ROW EXECUTE FUNCTION touch();
CREATE TRIGGER hand_touch BEFORE DELETE ON post FOR EACH ROW EXECUTE FUNCTION touch();";
    const AFTER: &str = "-- @rizome:renamed-from table:public.post
CREATE TABLE article (id int PRIMARY KEY);
CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER post_touch BEFORE UPDATE ON article FOR EACH ROW EXECUTE FUNCTION touch();";
    for major in majors() {
        let (t, r) = unrecorded(major, BEFORE, AFTER).await;
        assert!(!r.sql.contains("TRIGGER"), "pg{major}:\n{}", r.sql);
        assert_eq!(count(&t.db, "pg_trigger WHERE tgrelid = 'article'::regclass AND NOT tgisinternal").await, 2);
        t.drop_db().await;
    }
}
