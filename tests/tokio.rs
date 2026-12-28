//! The engine must be usable from a multi-threaded tokio runtime: a Project is
//! shared between tasks and its futures go into tokio::spawn.

use rizome::app::{self, BundleOptions, ChangeOptions, CheckOptions, DesiredOptions, Loaded, PlanOptions, Project};
use rizome::model::Schema;
use std::sync::Arc;

fn send<T: Send>(_: T) {}
fn send_sync<T: Send + Sync>() {}

/// Never called: it only has to compile.
#[allow(dead_code, clippy::too_many_arguments)]
fn futures_are_send(
    p: &Project, l: &Loaded, s: &Schema, plan: PlanOptions, apply: PlanOptions,
    desired: &DesiredOptions, check: &CheckOptions, change: &ChangeOptions, bundle: &BundleOptions,
) {
    send_sync::<Project>();
    send(p.scratch(18));
    send(p.load(p.working_tree()));
    send(p.build(18, s, None));
    send(p.load_branch(""));
    send(p.check(check));
    send(p.plan_trees(s, s));
    send(p.change(change));
    send(p.verify(""));
    send(p.check_functions(l));
    send(p.show(""));
    send(p.log(""));
    send(p.blame(""));
    send(p.hashes(""));
    send(p.status("", ""));
    send(p.status_with_profile("", "", ""));
    send(p.pull("", true));
    send(p.resolve_desired(desired));
    send(p.plan(plan));
    send(p.apply(apply, ""));
    send(p.resolve(&[]));
    send(p.create_version("", ""));
    send(p.diff_versions(""));
    send(p.bundle(bundle));
    send(p.render("", ""));
    send(p.pr_comment(""));
}

/// A committed project in its own temp directory.
fn project(name: &str) -> (std::path::PathBuf, Arc<Project>) {
    let dir = std::env::temp_dir().join(format!("rizome-tokio-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schema")).unwrap();
    std::fs::write(dir.join("rizome.hcl"), "project \"t\" {\n  postgres = \"18\"\n}\n").unwrap();
    std::fs::write(dir.join("schema/a.sql"), "CREATE TABLE a (id int PRIMARY KEY);\n").unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "one"],
    ] {
        assert!(std::process::Command::new("git").args(args).current_dir(&dir).status().unwrap().success(), "git {args:?}");
    }
    let p = Arc::new(app::open(&dir, false).unwrap());
    (dir, p)
}

/// One project's Git history, read from several tasks at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_shared_between_tasks() {
    let (dir, p) = project("git");
    let tasks: Vec<_> = (0..8).map(|_| {
        let p = p.clone();
        tokio::spawn(async move {
            assert_eq!(p.at("no-such-ref").err().expect("unknown ref")[0].code, app::CODE_GIT);
            let src = p.merge_base("main").unwrap();
            assert!(src.fs().read("schema/a.sql").unwrap().is_some());
            src.commit
        })
    }).collect();
    let want = p.at("main").unwrap().commit;
    for t in tasks {
        assert_eq!(t.await.unwrap(), want);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The whole engine from several tasks at once, on real Postgres (Docker).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn engine_shared_between_tasks() {
    let (dir, p) = project("engine");
    p.scratch(18).await.unwrap(); // start the server once, before the tasks race for it
    let tasks: Vec<_> = (0..4).map(|_| {
        let p = p.clone();
        tokio::spawn(async move {
            assert_eq!(p.load_branch("no-such-ref").await.err().expect("unknown ref")[0].code, app::CODE_GIT);
            p.render("sql", "").await.unwrap()
        })
    }).collect();
    for t in tasks {
        assert!(t.await.unwrap().contains("CREATE TABLE"));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
