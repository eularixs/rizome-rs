use rizome::app::{self, PlanOptions, Project};
use rizome::db::{self, PgPool};
use rizome::postgres::{self, TempDB};
use std::path::{Path, PathBuf};

async fn temp() -> TempDB {
    postgres::start_scratch("", 14).await.unwrap().create().await.unwrap()
}

async fn count(db: &PgPool, from: &str) -> i64 {
    db::query_scalar(&format!("SELECT count(*) FROM {from}")).fetch_one(db).await.unwrap()
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rizome-p1-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn put(dir: &Path, name: &str, text: &str) {
    let f = dir.join(name);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, text).unwrap();
}

fn get(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn init(dir: &Path, o: app::InitOptions) -> Project {
    app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..o }).unwrap();
    app::open(dir, false).unwrap()
}

#[tokio::test]
#[ignore]
async fn requirement_is_one_read_only_statement() {
    let t = temp().await;
    let target = postgres::open_target(&t.url).await.unwrap();
    assert!(target.requirement("SELECT 1;").await.unwrap());
    assert!(target.requirement("SELECT 1; COMMIT; CREATE TABLE evil (x int)").await.is_err(), "several statements ran");
    assert_eq!(count(&t.db, "pg_class WHERE relname = 'evil'").await, 0, "a requirement wrote to the target");
    target.close().await;
    t.drop_db().await;
}

#[tokio::test]
#[ignore]
async fn requirement_times_out() {
    assert_eq!(postgres::STATEMENT_TIMEOUT, "30s");
    let t = temp().await;
    let target = postgres::open_target(&t.url).await.unwrap();
    let e = target.requirement_within("SELECT pg_sleep(5)", "200ms").await.unwrap_err();
    assert_eq!(e.to_string(), "canceling statement due to statement timeout");
    assert!(target.requirement("SELECT 1 WHERE current_setting('statement_timeout') = '30s'").await.unwrap(), "no timeout on a requirement");
    assert!(target.requirement("SELECT 1").await.unwrap(), "the connection still works");
    target.close().await;
    t.drop_db().await;
}

#[tokio::test]
#[ignore]
async fn gates_apply_and_bundle() {
    let dir = folder("gates");
    let p = init(&dir, Default::default());
    put(&dir, "profiles/main.profile", "profile \"main\" {\n  revision = 1\n  nodes = [\"*\"]\n}\n");
    put(&dir, "schema/account.sql", "CREATE TABLE account (id int, email text);\n");
    let t = temp().await;
    let o = || PlanOptions { db: t.url.clone(), allow_hazards: vec!["all".into()], ..Default::default() };
    assert!(p.apply(o(), "test").await.unwrap().applied);
    db::raw_sql("INSERT INTO account VALUES (1, 'a'), (2, 'a')").execute(&t.db).await.unwrap();
    put(&dir, "schema/idx.sql", "-- @rizome:assert SELECT count(*) = count(DISTINCT email) FROM account\n--   | two accounts share an email\nCREATE UNIQUE INDEX account_email_idx ON account (email);\n");

    let before = serde_json::to_string(&p.hashes(&t.url).await.unwrap()).unwrap();
    let pr = p.plan(o()).await.unwrap();
    assert!(pr.errors.is_empty(), "{:?}", pr.errors);
    assert_eq!((pr.warnings.len(), pr.warnings[0].code.as_str(), pr.warnings[0].msg.as_str()), (1, app::CODE_GATE, "two accounts share an email"));
    assert!(pr.gates.len() == 1 && !pr.gates[0].ok);

    let r = p.apply(o(), "test").await.unwrap();
    assert!(!r.applied && r.plan.warnings.is_empty() && r.plan.errors.len() == 1 && r.plan.errors[0].code == app::CODE_GATE, "{:?}", r.plan.errors);
    assert_eq!(count(&t.db, "pg_indexes WHERE indexname = 'account_email_idx'").await, 0);
    assert_eq!(serde_json::to_string(&p.hashes(&t.url).await.unwrap()).unwrap(), before, "a failing gate changed the target");

    let check = p.check(&app::CheckOptions { no_plan: true, ..Default::default() }).await.unwrap();
    assert_eq!(check.gates.iter().map(|g| g.node.as_str()).collect::<Vec<_>>(), ["index:public.account_email_idx"]);
    let ch = p.change(&app::ChangeOptions { intent: "unique email".into(), ..Default::default() }).await.unwrap();
    let text = get(dir.join(&ch.written[0]));
    assert!(text.contains("\"SELECT count(*) = count(DISTINCT email) FROM account | two accounts share an email\""), "{text}");

    p.create_version("main", "1.0.0").await.unwrap();
    let (key, public) = app::keygen(&dir.join("k").to_string_lossy()).unwrap();
    let bundle = p.bundle(&app::BundleOptions { version: "main/1.0.0".into(), key, ..Default::default() }).await.unwrap();
    let b = app::open(&bundle, false).unwrap();
    let bo = || PlanOptions { desired: app::DesiredOptions { bundle: bundle.to_string_lossy().into_owned(), pub_key: public.clone(), ..Default::default() }, ..o() };
    let r = b.apply(bo(), "test").await.unwrap();
    assert!(!r.applied && r.plan.errors.len() == 1 && r.plan.errors[0].code == app::CODE_GATE, "{:?}", r.plan.errors);
    assert_eq!(count(&t.db, "pg_indexes WHERE indexname = 'account_email_idx'").await, 0);

    db::raw_sql("UPDATE account SET email = 'b' WHERE id = 2").execute(&t.db).await.unwrap();
    let r = b.apply(bo(), "test").await.unwrap();
    assert!(r.applied && r.plan.gates.len() == 1 && r.plan.gates[0].ok, "{:?}", r.plan.errors);
    assert_eq!(count(&t.db, "pg_indexes WHERE indexname = 'account_email_idx'").await, 1);
    assert!(p.plan(o()).await.unwrap().gates.is_empty(), "unchanged node still gated");

    let fresh = temp().await;
    let r = p.apply(PlanOptions { db: fresh.url.clone(), ..o() }, "test").await.unwrap();
    assert!(r.applied && r.plan.gates.is_empty(), "gate on a missing table: {:?}", r.plan.errors);

    std::fs::remove_dir_all(&dir).unwrap();
    t.drop_db().await;
    fresh.drop_db().await;
}

#[tokio::test]
#[ignore]
async fn trigger_order_warning() {
    let dir = folder("triggers");
    let p = init(&dir, Default::default());
    const HEAD: &str = "CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;\nCREATE TABLE post (id int);\n";
    let trigger = |name: &str, when: &str| format!("CREATE TRIGGER {name} {when} ON post FOR EACH ROW EXECUTE FUNCTION touch();\n");
    let schema = |a: &str, b: &str| put(&dir, "schema/t.sql",
        &format!("{HEAD}{}{}{}", trigger(a, "BEFORE UPDATE"), trigger("m_mid", "BEFORE INSERT OR UPDATE"), trigger(b, "AFTER UPDATE")));
    git(&dir, &["init", "-q", "-b", "main"]);
    schema("a_first", "other");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "base"]);
    let p = { drop(p); app::open(&dir, false).unwrap() };
    let o = app::CheckOptions { no_plan: true, ..Default::default() };
    let check = || p.check(&o);

    schema("z_last", "other");
    let r = check().await.unwrap();
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert_eq!(r.warnings[0].code, app::CODE_TRIGGER_ORDER);
    assert_eq!(r.warnings[0].msg,
        "trigger a_first is renamed to z_last; BEFORE UPDATE triggers on table:public.post fire in name order: was a_first, m_mid, now m_mid, z_last");

    schema("a_first", "renamed");
    let r = check().await.unwrap();
    assert!(r.warnings.is_empty(), "no third trigger, still warned: {:?}", r.warnings);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore]
fn profile_rollback() {
    let dir = folder("rollback");
    let db = dir.join("db");
    std::fs::create_dir_all(&db).unwrap();
    git(&dir, &["init", "-q"]);
    let p = init(&db, Default::default());
    let commit = |text: &str| {
        put(&db, "profiles/main.profile", text);
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "p"]);
    };
    commit("# keep me\nprofile \"main\" {\n  revision = 1\n  features = [\"core\"]\n}\n");
    commit("# keep me\nprofile \"main\" {\n  revision = 2\n  features = [\"core\", \"billing\"]\n  exclude  = [\"table:public.x\"]\n}\n");
    assert_eq!(p.rollback_profile("main", 7).unwrap_err()[0].code, app::CODE_UNKNOWN_REVISION);
    assert_eq!(p.rollback_profile("nope", 1).unwrap_err()[0].code, "UNKNOWN_PROFILE");
    let r = p.rollback_profile("main", 1).unwrap();
    assert_eq!(r, app::RollbackResult { profile: "main".into(), file: "profiles/main.profile".into(), restored: 1, revision: 3 });
    assert_eq!(get(db.join("profiles/main.profile")), "# keep me\nprofile \"main\" {\n  revision = 3\n  features = [\"core\"]\n}\n");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore]
fn profile_rollback_one_line_block() {
    let dir = folder("oneline");
    git(&dir, &["init", "-q"]);
    let p = init(&dir, Default::default());
    put(&dir, "profiles/main.profile", "profile \"main\" {\n  revision = 1\n  features = [\"core\"]\n}\n");
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "p"]);
    put(&dir, "profiles/main.profile", "# keep me\nprofile \"main\" { revision = 7 } # one line\n");
    let p = { drop(p); app::open(&dir, false).unwrap() };
    p.rollback_profile("main", 1).unwrap();
    assert_eq!(get(dir.join("profiles/main.profile")), "# keep me\nprofile \"main\" {\n  revision = 8\n  features = [\"core\"]\n} # one line\n");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore]
fn skills_update_end_marker_first() {
    let dir = folder("markers");
    let p = init(&dir, Default::default());
    let mine = "a\n<!-- rizome:end -->\nb\n<!-- rizome:begin -->\nc\n";
    put(&dir, "AGENTS.md", mine);
    let mut first = String::new();
    for run in 0..2 {
        assert_eq!(p.update_skills(&["codex".into()]).unwrap().written.len(), 1);
        let text = get(dir.join("AGENTS.md"));
        assert!(text.starts_with(&format!("{mine}\n<!-- rizome:begin -->\n")) && text.ends_with("<!-- rizome:end -->\n"), "run {run}:\n{text}");
        assert!(run == 0 || text == first, "second run changed the file:\n{text}");
        first = text;
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
#[ignore]
async fn matrix_and_feature() {
    let dir = folder("matrix");
    init(&dir, Default::default());
    let (t, other) = (temp().await, temp().await);
    put(&dir, "rizome.hcl", &format!("project \"m\" {{}}\ntarget \"up\" {{ url = \"{}\" }}\ntarget \"down\" {{ url = \"postgres://postgres@127.0.0.1:1/x\" }}\ntarget \"empty\" {{ url = \"{}\" }}\ntarget \"unset\" {{ url = env(\"RIZOME_TEST_UNSET\") }}\n", t.url, other.url));
    put(&dir, "schema/t.sql", "-- @rizome:feature core\nCREATE TABLE a (x int);\nCREATE TABLE b (y int);\n");
    let p = app::open(&dir, false).unwrap();
    assert!(p.apply(PlanOptions { db: "up".into(), ..Default::default() }, "test").await.unwrap().applied);
    put(&dir, "schema/t.sql", "-- @rizome:feature core\nCREATE TABLE a (x bigint);\nCREATE TABLE b (y int);\nCREATE TABLE c (z int);\n");
    let r = p.matrix("").await.unwrap();
    assert_eq!((r.targets.clone(), r.warnings.len()), (vec!["up".to_string(), "down".into(), "empty".into(), "unset".into()], 2));
    for (node, want) in [
        ("column:public.a.x", "differs unreachable missing unreachable"),
        ("column:public.b.y", "same unreachable missing unreachable"),
        ("table:public.c", "missing unreachable missing unreachable"),
    ] {
        let n = r.nodes.iter().find(|n| n.node == node).unwrap();
        assert_eq!(r.targets.iter().map(|t| n.cells[t].as_str()).collect::<Vec<_>>().join(" "), want, "{node}");
    }
    let f = p.feature("core").await.unwrap();
    assert_eq!(f.nodes.iter().map(|n| (n.node.as_str(), n.file.as_str())).collect::<Vec<_>>(),
        [("column:public.a.x", "schema/t.sql"), ("table:public.a", "schema/t.sql")]);
    let e = p.feature("nope").await.unwrap_err();
    assert_eq!((e[0].code.as_str(), e[0].fix.as_str()), (app::CODE_UNKNOWN_FEATURE, "use one of: core"));
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rizome")).args(["--json", "-C"]).arg(&dir).args(["resolve", "--all-profiles"]).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("\"result\": null"), "{}", String::from_utf8_lossy(&out.stdout));
    std::fs::remove_dir_all(&dir).unwrap();
    t.drop_db().await;
    other.drop_db().await;
}

#[test]
#[ignore]
fn skills_update_keeps_local_text() {
    let dir = folder("skills");
    put(&dir, "AGENTS.md", "# mine\n");
    let p = init(&dir, app::InitOptions { agents: vec!["claude".into(), "codex".into()], ..Default::default() });
    let (claude, agents) = (dir.join(".claude/skills/rizome/SKILL.md"), dir.join("AGENTS.md"));
    let empty = "<!-- rizome:local -->\n<!-- /rizome:local -->";
    let kept = "<!-- rizome:local -->\n- ask Dimas first\n\n- and again\n<!-- /rizome:local -->";
    for f in [&claude, &agents] {
        let text = get(f).replacen(empty, kept, 1).replacen("## Workflow", "## Stale", 1) + "after\n";
        std::fs::write(f, text).unwrap();
    }
    for _ in 0..2 {
        assert_eq!(p.update_skills(&[]).unwrap().written.len(), 2);
    }
    for f in [&claude, &agents] {
        let text = get(f);
        assert!(text.contains(kept) && !text.contains("## Stale") && text.matches("<!-- rizome:local -->").count() == 1
            && text.contains("@rizome:assert"), "{text}");
    }
    let text = get(&agents);
    assert!(text.starts_with("# mine\n") && text.ends_with("after\n"), "{text}");
    assert!(!dir.join(".cursor").exists(), "update created a file that did not exist");
    put(&dir, "AGENTS.md", "# only mine\n");
    assert!(p.update_skills(&["codex".into(), "cursor".into()]).unwrap().written.is_empty());
    assert_eq!(p.update_skills(&["vim".into()]).unwrap_err()[0].code, app::CODE_BAD_INPUT);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
#[ignore]
fn ci_templates() {
    let dir = folder("ci");
    put(&dir, "bitbucket-pipelines.yml", "mine\n");
    let p = init(&dir, app::InitOptions { ci: "bitbucket".into(), ..Default::default() });
    assert_eq!(get(dir.join("bitbucket-pipelines.yml")), "mine\n", "init overwrote");
    for (provider, release) in [("bitbucket", false), ("script", false), ("github", true)] {
        let f = p.install_ci(provider, release).unwrap();
        assert_ne!(get(&f), "mine\n", "{provider}");
    }
    let sh = std::process::Command::new("sh").arg("-n").arg(dir.join("scripts/rizome-ci.sh")).status().unwrap();
    assert!(sh.success());
    assert_eq!(p.install_ci("gitlab", true).unwrap_err()[0].code, app::CODE_BAD_INPUT);
    git(&dir, &["init", "-q"]);
    let hooks = || String::from_utf8(std::process::Command::new(env!("CARGO_BIN_EXE_rizome")).args(["--json", "-C"]).arg(&dir)
        .args(["hooks", "install", "--kind", "lefthook"]).output().unwrap().stdout).unwrap();
    hooks();
    let again = hooks();
    assert!(again.contains("\"result\": null"), "{again}");
    std::fs::remove_dir_all(&dir).unwrap();
}
