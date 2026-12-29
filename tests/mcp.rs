use rizome::app;
use rizome::db;
use rizome::postgres;
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const RIZOME: &str = env!("CARGO_BIN_EXE_rizome");

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rizome-mcp-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(dir).unwrap()
}

fn project(name: &str) -> PathBuf {
    let dir = folder(name);
    app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
    dir
}

fn put(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(name), text).unwrap();
}

fn serve(dir: &Path, lines: &[String]) -> Output {
    let mut child = Command::new(RIZOME).args(["mcp", "-C"]).arg(dir)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let input = lines.join("\n");
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    out
}

fn run(dir: &Path, lines: &[String]) -> Vec<Value> {
    let out = serve(dir, lines);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().lines().map(|l| {
        let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("not a protocol message on stdout: {l}: {e}"));
        assert_eq!(v["jsonrpc"], "2.0", "{l}");
        v
    }).collect()
}

fn call(id: usize, name: &str, args: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#)
}

fn refused(reply: &Value, code: &str) {
    let result = &reply["result"];
    assert!(result["isError"] == true && result["structuredContent"]["errors"][0]["code"] == code, "want {code}, got {reply}");
}

#[test]
fn protocol() {
    let dir = project("protocol");
    let lines: Vec<String> = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/unknown"}"#,
        r#"{"jsonrpc":"2.0","id":9,"result":{}}"#,
        "",
        r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        "{not json",
        r#"[{"jsonrpc":"2.0","id":4,"method":"ping"}]"#,
        "null",
        r#"{"jsonrpc":"1.0","id":5,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"server/discover"}"#,
    ].iter().map(|s| s.to_string())
        .chain([
            call(7, "apply", "{}"),
            call(8, "show", r#"{"node":1}"#),
            call(10, "show", "{}"),
            call(11, "show", r#"{"node":"a","extra":true}"#),
            call(12, "check", r#"{"no_plan":"yes"}"#),
            call(13, "check", "[]"),
            r#"{"jsonrpc":"2.0","id":14,"method":"tools/call","params":[]}"#.to_string(),
            "x".repeat((1 << 20) + 10),
            "[".repeat(500_000) + &"]".repeat(500_000),
            r#"{"jsonrpc":"2.0","id":15,"method":"ping"}"#.to_string(),
        ]).collect();
    let replies = run(&dir, &lines);
    assert_eq!(replies.len(), 20, "{replies:?}");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!((&replies[1]["id"], &replies[1]["result"]), (&json!("p"), &json!({})));
    assert_eq!(replies[2]["result"]["protocolVersion"], "2025-11-25");
    let tools = replies[3]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["check", "plan", "show", "resolve", "log", "blame"]);
    for t in tools {
        assert_eq!((&t["inputSchema"]["type"], &t["inputSchema"]["additionalProperties"]), (&json!("object"), &json!(false)), "{t}");
    }
    assert_eq!(tools[1]["inputSchema"]["required"], json!(["db"]));
    assert!(tools[0]["inputSchema"].get("required").is_none());
    let error = |i: usize, id: Value, code: i64| assert_eq!((&replies[i]["id"], &replies[i]["error"]["code"]), (&id, &json!(code)), "{}", replies[i]);
    error(4, Value::Null, -32700);
    error(5, Value::Null, -32600);
    error(6, Value::Null, -32600);
    error(7, json!(5), -32600);
    error(8, Value::Null, -32600);
    error(9, json!(6), -32601);
    for (i, id) in [7, 8, 10, 11, 12, 13, 14].into_iter().enumerate() {
        error(10 + i, json!(id), -32602);
    }
    error(17, Value::Null, -32600);
    error(18, Value::Null, -32600);
    assert_eq!((&replies[19]["id"], &replies[19]["result"]), (&json!(15), &json!({})));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn refusals() {
    let dir = project("refusals");
    let replies = run(&dir, &[
        call(1, "plan", r#"{"db":"postgres://u:secretpw@db.example.com/x"}"#),
        call(2, "plan", r#"{"db":"nope"}"#),
        call(3, "plan", r#"{"db":"local","to":"../../etc/passwd"}"#),
        call(4, "plan", r#"{"db":"local","to":"/etc/passwd"}"#),
        call(5, "check", r#"{"against":"--upstream"}"#),
        call(6, "check", r#"{"against":"refs/../../x"}"#),
    ]);
    for (reply, code) in replies.iter().zip(["UNKNOWN_TARGET", "UNKNOWN_TARGET", "BAD_INPUT", "BAD_INPUT", "BAD_INPUT", "BAD_INPUT"]) {
        refused(reply, code);
    }
    assert_eq!(replies.len(), 6);
    assert!(!replies[0].to_string().contains("secretpw"), "the refused URL is echoed");
    assert_eq!(replies[0]["result"]["content"][0]["text"].as_str().unwrap(), concat!(
        "{\n  \"command\": \"plan\",\n  \"ok\": false,\n  \"errors\": [\n    {\n",
        "      \"code\": \"UNKNOWN_TARGET\",\n      \"pos\": {},\n",
        "      \"message\": \"db must be the name of a target in rizome.hcl; URLs are refused\",\n",
        "      \"fix\": \"use a target name from rizome.hcl\"\n    }\n  ],\n",
        "  \"warnings\": [],\n  \"next\": \"use a target name from rizome.hcl\"\n}",
    ));

    let hcl = std::fs::read_to_string(dir.join("rizome.hcl")).unwrap();
    let outside = folder("outside");
    put(&outside, "secret.sql", "CREATE TABLE secret (a int);\n");
    let link = dir.join("schema/link.sql");
    std::os::unix::fs::symlink(outside.join("secret.sql"), &link).unwrap();
    refused(&run(&dir, &[call(1, "show", r#"{"node":"table:public.secret"}"#)])[0], "NOT_ALLOWED");
    std::fs::remove_file(&link).unwrap();
    std::fs::remove_dir_all(dir.join("schema")).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("schema")).unwrap();
    refused(&run(&dir, &[call(1, "resolve", "{}")])[0], "NOT_ALLOWED");
    std::fs::remove_file(dir.join("schema")).unwrap();
    for escape in [outside.to_string_lossy().into_owned(), format!("../{}", outside.file_name().unwrap().to_string_lossy())] {
        let changed = hcl.replacen("\"schema\"", &format!("\"{escape}\""), 1);
        assert_ne!(changed, hcl);
        put(&dir, "rizome.hcl", &changed);
        refused(&run(&dir, &[call(1, "resolve", "{}")])[0], "NOT_ALLOWED");
    }
    let empty = folder("empty");
    refused(&run(&empty, &[call(1, "check", "{}")])[0], "NO_PROJECT");
    for d in [dir, outside, empty] {
        std::fs::remove_dir_all(d).unwrap();
    }
}

#[test]
fn a_tool_answers_with_the_cli_json() {
    let dir = project("child");
    let hcl = std::fs::read_to_string(dir.join("rizome.hcl")).unwrap();
    put(&dir, "rizome.hcl", &format!("{hcl}\nscratch {{ url = \"postgres://postgres@127.0.0.1:1/x\" }}\n"));
    put(&dir, "schema/t.sql", "CREATE TABLE a (x int);\n");
    let raw = serve(&dir, &[call(1, "resolve", "{}")]).stdout;
    assert!(String::from_utf8_lossy(&raw).contains(r#""result":{"content":[{"text":"#));
    let replies = run(&dir, &[call(1, "resolve", "{}")]);
    let result = &replies[0]["result"];
    let cli = Command::new(RIZOME).args(["--json", "-C"]).arg(&dir).args(["resolve", "--all-profiles"]).output().unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, String::from_utf8_lossy(&cli.stdout).trim());
    assert_eq!(result["structuredContent"], serde_json::from_str::<Value>(text).unwrap());
    assert_eq!((&result["isError"], &result["structuredContent"]["command"]), (&json!(true), &json!("resolve")), "{result}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn takes_no_arguments() {
    let out = Command::new(RIZOME).args(["mcp", "extra"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stdout).contains(r#"unknown command "extra" for "rizome mcp""#), "{out:?}");
}

#[tokio::test]
#[ignore]
async fn tools() {
    let t = postgres::start_scratch("", 18).await.unwrap().create().await.unwrap();
    let dir = project("tools");
    put(&dir, "rizome.hcl", &format!("project \"t\" {{}}\ntarget \"local\" {{ url = \"{}\" }}\n", t.url));
    put(&dir, "schema/account.sql", "CREATE TABLE account (id int, email text);\n");
    for args in [&["init", "-b", "main"][..], &["add", "-A"], &["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-m", "base"]] {
        let out = Command::new("git").arg("-C").arg(&dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    put(&dir, "schema/account.sql", "CREATE TABLE account (id int, email text, nick text);\n");

    let calls = [
        ("check", "{}"),
        ("plan", r#"{"db":"local"}"#),
        ("show", r#"{"node":"account.email"}"#),
        ("resolve", "{}"),
        ("log", r#"{"node":"account.email"}"#),
        ("blame", r#"{"table":"account"}"#),
        ("show", r#"{"node":"--help"}"#),
        ("blame", r#"{"table":"../../etc/passwd"}"#),
        ("resolve", r#"{"profile":"../../x"}"#),
        ("plan", r#"{"db":"local","to":"main"}"#),
    ];
    let replies = run(&dir, &calls.iter().enumerate().map(|(i, (name, args))| call(i, name, args)).collect::<Vec<_>>());
    assert_eq!(replies.len(), calls.len());
    for (reply, (name, _)) in replies.iter().zip(calls) {
        assert_eq!(reply["result"]["structuredContent"]["command"], name, "{reply}");
    }
    for i in [1, 2, 3, 4, 5, 9] {
        assert_eq!(replies[i]["result"]["isError"], false, "{:?}: {}", calls[i], replies[i]);
    }
    refused(&replies[0], "CHANGESET_MISSING");
    refused(&replies[6], "UNKNOWN_NODE");
    refused(&replies[7], "UNKNOWN_NODE");
    assert_eq!(replies[8]["result"]["isError"], true, "unknown profile: {}", replies[8]);

    let cli = Command::new(RIZOME).args(["--json", "-C"]).arg(&dir).args(["show", "account.email"]).output().unwrap();
    assert_eq!(replies[2]["result"]["content"][0]["text"].as_str().unwrap(), String::from_utf8_lossy(&cli.stdout).trim());

    put(&dir, "schema/account.sql", "-- @rizome:requires CREATE TABLE hacked (a int) | no\nCREATE TABLE account (id int, email text, nick text);\n");
    refused(&run(&dir, &[call(1, "plan", r#"{"db":"local"}"#)])[0], "REQUIREMENT_FAILED");
    let n: i64 = db::query_scalar("SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')")
        .fetch_one(&t.db).await.unwrap();
    assert_eq!(n, 0, "the target was written to");

    std::fs::remove_dir_all(&dir).unwrap();
    t.drop_db().await;
}
