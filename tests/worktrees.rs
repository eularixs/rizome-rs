use rizome::app;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn put(dir: &Path, name: &str, text: &str) {
    let f = dir.join(name);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, text).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .args(args).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn run(bin: &str, dir: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(bin).args(args).arg("--project").arg(dir).output().unwrap();
    (out.status.code().unwrap(), String::from_utf8(out.stdout).unwrap())
}

fn rizome(dir: &Path, args: &[&str]) -> (i32, String) {
    let got = run(env!("CARGO_BIN_EXE_rizome"), dir, args);
    if let Ok(go) = std::env::var("RIZOME_GO") {
        let _ = std::fs::remove_dir_all(dir.join(".rizome"));
        assert_eq!(got, run(&go, dir, args), "differs from Go: {args:?}");
    }
    got
}

fn repo(name: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("rizome-worktrees-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let tmp = std::fs::canonicalize(tmp).unwrap();
    let root = tmp.join("repo");
    app::init(&app::InitOptions { dir: root.join("db").to_string_lossy().into_owned(), ..Default::default() }).unwrap();
    for (file, text) in files {
        put(&root.join("db"), file, text);
    }
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "base"]);
    (tmp, root)
}

fn add(tmp: &Path, root: &Path, name: &str) -> PathBuf {
    git(root, &["worktree", "add", "-q", "-b", name, &tmp.join(name).to_string_lossy()]);
    tmp.join(name).join("db")
}

const ACCOUNT: &str = "CREATE TABLE account (id int, email text, nick text);\n";
const VIEW: &str = "CREATE VIEW account_view AS SELECT id, email FROM account;\n";
const JSON: &[&str] = &["check", "--worktrees", "--no-plan", "--json"];

#[test]
#[ignore]
fn check_worktrees() {
    let (tmp, root) = repo("check", &[("schema/account.sql", ACCOUNT), ("schema/view.sql", VIEW)]);
    let wt = |name: &str| add(&tmp, &root, name);
    let (a3, a4, a5, a6, a7) = (wt("agent-3"), wt("agent-4"), wt("agent-5"), wt("agent-6"), wt("agent-7"));
    let (broken, gone, detached) = (wt("broken"), wt("gone"), wt("detached"));

    let same = "CREATE VIEW account_view AS SELECT id, email FROM account WHERE id > 0;\n";
    put(&a3, "schema/view.sql", same);
    git(&a3, &["commit", "-qam", "view"]);
    put(&a7, "schema/view.sql", same);
    put(&a5, "schema/view.sql", "CREATE VIEW account_view AS SELECT id, email, nick FROM account;\n");
    put(&a4, "schema/account.sql", "CREATE TABLE account (id int, email text);\n");
    put(&a6, "schema/nick.sql", "CREATE VIEW nick_view AS SELECT nick FROM account;\n");
    put(&broken, "schema/view.sql", "CREATE VIEW account_view AS SELECT nope FROM account;\n");
    git(&detached, &["checkout", "-q", "--detach"]);
    std::fs::remove_dir_all(gone.parent().unwrap()).unwrap();

    let main = root.join("db");
    let (code, out) = rizome(&main, JSON);
    assert_eq!(code, 0, "{out}");
    let r: Value = serde_json::from_str(&out).unwrap();
    let (view, nick) = ("view:public.account_view", "column:public.account.nick");
    let overlaps = json!([
        {"node": nick, "worktrees": ["agent-4", "agent-6"], "used_by": "view:public.nick_view"},
        {"node": view, "worktrees": ["agent-3", "agent-5"]},
        {"node": view, "worktrees": ["agent-5", "agent-7"]},
    ]);
    assert_eq!(r["result"]["overlaps"], overlaps, "{out}");
    let trees = r["result"]["worktrees"].as_array().unwrap();
    let names: Vec<&str> = trees.iter().map(|w| w["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["agent-3", "agent-4", "agent-5", "agent-6", "agent-7", "detached", "repo"]);
    assert_eq!(trees[0], json!({"name": "agent-3", "path": tmp.join("agent-3"), "branch": "agent-3", "changes": 1}));
    assert!(trees[5].get("branch").is_none(), "{out}");

    let warnings = r["warnings"].as_array().unwrap();
    let msgs: Vec<String> = warnings.iter().map(|w| format!("{} {}", w["code"].as_str().unwrap(), w["message"].as_str().unwrap())).collect();
    let all = msgs.join("\n");
    for s in [
        "WORKTREE_UNREADABLE worktree broken was not compared: ",
        "WORKTREE_UNREADABLE worktree gone was not compared: stat ",
        "WORKTREE_OVERLAP agent-3 and agent-5 both changed view:public.account_view",
        "WORKTREE_DEPENDENCY agent-4 removes column:public.account.nick, which the new view:public.nick_view in agent-6 uses",
    ] {
        assert!(all.contains(s), "missing {s:?} in\n{all}");
    }
    for d in [&a3, &a4, &a5, &a6, &a7, &broken, &detached] {
        assert!(!d.join(".rizome").exists(), "wrote a cache in {}", d.display());
    }

    let (code, text) = rizome(&main, &["check", "--worktrees", "--no-plan"]);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("\nworktrees (7), 3 overlap(s):\n  agent-3   agent-3     1 changed node(s)\n"), "{text}");
    assert!(text.contains("  detached  (detached)  0 changed node(s)\n"), "{text}");
    assert!(text.contains("no node changes\n"), "{text}");
    assert_eq!(rizome(&main, &["check", "--worktrees", "--no-plan", "--strict"]).0, 1);

    let (code, out) = rizome(&a5, JSON);
    assert_eq!(code, 1, "{out}");
    let r: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(r["result"]["overlaps"], overlaps, "from a linked worktree: {out}");

    let (_, out) = rizome(&main, &["check", "--no-plan", "--json"]);
    assert!(!out.contains("WORKTREE_") && !out.contains("\"worktrees\""), "{out}");

    std::fs::remove_dir_all(&tmp).unwrap();
}

#[test]
#[ignore]
fn unreadable_worktree_does_not_block() {
    let (tmp, root) = repo("strict", &[("schema/account.sql", ACCOUNT)]);
    let empty = add(&tmp, &root, "empty");
    std::fs::remove_file(empty.join("rizome.hcl")).unwrap();
    let (code, out) = rizome(&root.join("db"), &["check", "--worktrees", "--no-plan", "--strict", "--json"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("worktree empty was not compared: no rizome.hcl in it"), "{out}");
    std::fs::remove_dir_all(&tmp).unwrap();
}
