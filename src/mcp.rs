use regex::Regex;
use rizome::model::Errors;
use rizome::{app, cli, config, state};
use serde::Serialize;
use serde_json::value::{to_raw_value, RawValue};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_LINE: usize = 1 << 20;
const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const UNKNOWN_METHOD: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;
const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2024-11-05"];

struct Arg {
    name: &'static str,
    kind: &'static str,
    desc: &'static str,
    required: bool,
}

struct Tool {
    name: &'static str,
    desc: &'static str,
    args: &'static [Arg],
}

const fn arg(name: &'static str, kind: &'static str, desc: &'static str, required: bool) -> Arg {
    Arg { name, kind, desc, required }
}

const TOOLS: [Tool; 6] = [
    Tool { name: "check", desc: "Changed nodes against the target ref: dependents, plan cost, hazards, gates, conflicts.", args: &[
        arg("against", "string", "Git ref for base hashes (default: project.base)", false),
        arg("no_plan", "boolean", "Skip the scratch-database plan", false),
        arg("strict", "boolean", "Treat warnings as errors", false),
    ] },
    Tool { name: "plan", desc: "Plan against a target database. Read-only.", args: &[
        arg("db", "string", "Target name from rizome.hcl (URLs are refused)", true),
        arg("to", "string", "Version (profile/x.y.z) or Git ref; default: the working tree", false),
        arg("profile", "string", "Ship only this profile's nodes", false),
    ] },
    Tool { name: "show", desc: "Node card: definition, hashes, edges, history.", args: &[
        arg("node", "string", "Node ID, e.g. column:public.account.email", true),
    ] },
    Tool { name: "resolve", desc: "Shipped and left-out nodes of a profile, with reasons.", args: &[
        arg("profile", "string", "Profile name; default: every profile", false),
    ] },
    Tool { name: "log", desc: "History of one node from changesets.", args: &[
        arg("node", "string", "Node ID", true),
    ] },
    Tool { name: "blame", desc: "Which changeset and feature produced each part of a table.", args: &[
        arg("table", "string", "Table name, e.g. account", true),
    ] },
];

type Object = BTreeMap<String, Box<RawValue>>;

type Run<'a> = dyn Fn(&[String]) -> (Option<i32>, Vec<u8>) + 'a;

#[derive(Serialize)]
struct Failure {
    code: i32,
    message: String,
}

#[derive(Serialize)]
struct Response {
    jsonrpc: &'static str,
    id: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Failure>,
}

#[derive(Serialize)]
struct Content<'a> {
    text: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct ToolResult<'a> {
    content: [Content<'a>; 1],
    #[serde(rename = "isError")]
    is_error: bool,
    #[serde(rename = "structuredContent")]
    structured: &'a RawValue,
}

#[derive(Serialize)]
struct Refusal<'a> {
    command: &'a str,
    ok: bool,
    errors: &'a Errors,
    warnings: Errors,
    #[serde(skip_serializing_if = "str::is_empty")]
    next: &'a str,
}

pub fn serve(project: &str) -> i32 {
    let run = |argv: &[String]| {
        let out = std::env::current_exe().and_then(|exe| Command::new(exe).args(argv).stdin(Stdio::null()).stderr(Stdio::inherit()).output());
        match out {
            Ok(o) => (o.status.code(), o.stdout),
            Err(e) => {
                eprintln!("rizome mcp: {e}");
                (None, Vec::new())
            }
        }
    };
    match serve_on(project, &mut std::io::stdin().lock(), &mut std::io::stdout().lock(), &run) {
        Ok(()) => cli::EXIT_OK,
        Err(e) => {
            eprintln!("rizome mcp: {e}");
            cli::EXIT_FAILED
        }
    }
}

fn serve_on(project: &str, input: &mut impl BufRead, output: &mut impl Write, run: &Run) -> std::io::Result<()> {
    loop {
        let (line, too_long, eof) = read_line(input)?;
        let response = if too_long {
            Some(failure(None, INVALID_REQUEST, "message is larger than 1 MiB"))
        } else if line.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            handle(project, &line, run)
        };
        if let Some(r) = response {
            output.write_all(&state::go_json(&r)?)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
        if eof {
            return Ok(());
        }
    }
}

fn read_line(input: &mut impl BufRead) -> std::io::Result<(Vec<u8>, bool, bool)> {
    let (mut line, mut too_long) = (Vec::new(), false);
    loop {
        let buf = input.fill_buf()?;
        if buf.is_empty() {
            return Ok((line, too_long, true));
        }
        let end = buf.iter().position(|&b| b == b'\n');
        let n = end.map_or(buf.len(), |i| i + 1);
        if !too_long {
            line.extend_from_slice(&buf[..n]);
            if line.len() > MAX_LINE {
                (line, too_long) = (Vec::new(), true);
            }
        }
        input.consume(n);
        if end.is_some() {
            return Ok((line, too_long, false));
        }
    }
}

fn failure(id: Option<Box<RawValue>>, code: i32, message: impl Into<String>) -> Response {
    Response { jsonrpc: "2.0", id, result: None, error: Some(Failure { code, message: message.into() }) }
}

fn field<'a>(object: &'a Object, name: &str) -> Option<&'a RawValue> {
    object.get(name).map(|v| &**v)
}

fn string(raw: Option<&RawValue>) -> Option<String> {
    serde_json::from_str(raw?.get()).ok()
}

fn object(raw: Option<&RawValue>) -> Option<Object> {
    match raw {
        Some(r) => serde_json::from_str(r.get()).ok(),
        None => Some(Object::new()),
    }
}

fn handle(project: &str, line: &[u8], run: &Run) -> Option<Response> {
    let Ok(raw) = serde_json::from_slice::<&RawValue>(line) else {
        return Some(failure(None, PARSE_ERROR, "parse error: not one JSON value"));
    };
    let Ok(mut msg) = serde_json::from_str::<Object>(raw.get()) else {
        return Some(failure(None, INVALID_REQUEST, "a message must be one JSON object; batches are not supported"));
    };
    let id = msg.remove("id");
    if id.as_ref().is_some_and(|id| !id.get().starts_with(|c: char| c == '"' || c == '-' || c.is_ascii_digit())) {
        return Some(failure(None, INVALID_REQUEST, "id must be a string or a number"));
    }
    let method = string(field(&msg, "method"));
    let current = string(field(&msg, "jsonrpc")).as_deref() == Some("2.0");
    if method.is_none() && current && (msg.contains_key("result") || msg.contains_key("error")) {
        return None;
    }
    let (Some(method), true) = (method, current) else {
        return Some(failure(id, INVALID_REQUEST, r#"a request needs "jsonrpc": "2.0" and a string "method""#));
    };
    let id = id?;
    let Some(params) = object(field(&msg, "params")) else {
        return Some(failure(Some(id), INVALID_PARAMS, "params must be an object"));
    };
    let answer = catch_unwind(AssertUnwindSafe(|| match method.as_str() {
        "initialize" => initialize(&params),
        "ping" => raw_value(&json!({})),
        "tools/list" => raw_value(&list()),
        "tools/call" => call(project, &params, run),
        _ => Err(Failure { code: UNKNOWN_METHOD, message: format!("unknown method {method}") }),
    }))
    .unwrap_or_else(|_| Err(internal("internal error")));
    Some(match answer {
        Ok(result) => Response { jsonrpc: "2.0", id: Some(id), result: Some(result), error: None },
        Err(e) => failure(Some(id), e.code, e.message),
    })
}

fn internal(message: impl Into<String>) -> Failure {
    Failure { code: INTERNAL_ERROR, message: message.into() }
}

fn invalid(message: impl Into<String>) -> Failure {
    Failure { code: INVALID_PARAMS, message: message.into() }
}

fn raw_value<T: Serialize>(v: &T) -> Result<Box<RawValue>, Failure> {
    to_raw_value(v).map_err(|e| internal(e.to_string()))
}

fn initialize(params: &Object) -> Result<Box<RawValue>, Failure> {
    let Some(v) = string(field(params, "protocolVersion")) else { return Err(invalid("protocolVersion must be a string")) };
    let version = VERSIONS.iter().find(|k| **k == v).unwrap_or(&VERSIONS[0]);
    raw_value(&json!({
        "capabilities": { "tools": {} },
        "protocolVersion": version,
        "serverInfo": { "name": "rizome", "version": cli::VERSION },
    }))
}

fn list() -> Value {
    let tools: Vec<Value> = TOOLS.iter().map(|t| {
        let props: serde_json::Map<String, Value> = t.args.iter()
            .map(|a| (a.name.to_string(), json!({ "description": a.desc, "type": a.kind }))).collect();
        let mut schema = json!({ "additionalProperties": false, "properties": props, "type": "object" });
        let required: Vec<&str> = t.args.iter().filter(|a| a.required).map(|a| a.name).collect();
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        json!({ "description": t.desc, "inputSchema": schema, "name": t.name })
    }).collect();
    json!({ "tools": tools })
}

fn arguments(t: &Tool, raw: Option<&RawValue>) -> Result<BTreeMap<&'static str, String>, Failure> {
    let Some(mut input) = object(raw) else { return Err(invalid("arguments must be an object")) };
    let mut out = BTreeMap::new();
    for a in t.args {
        let Some(v) = input.remove(a.name) else {
            if a.required {
                return Err(invalid(format!("{} needs the argument {}", t.name, a.name)));
            }
            continue;
        };
        let value = match (a.kind, v.get()) {
            ("boolean", b @ ("true" | "false")) => Some(b.to_string()),
            ("string", s) if s.starts_with('"') => {
                Some(serde_json::from_str::<String>(s).map_err(|e| invalid(format!("argument {}: {e}", a.name)))?)
            }
            _ => None,
        };
        let Some(value) = value else { return Err(invalid(format!("argument {} must be a {}", a.name, a.kind))) };
        out.insert(a.name, value);
    }
    match input.keys().next() {
        Some(name) => Err(invalid(format!("{} has no argument {name}", t.name))),
        None => Ok(out),
    }
}

fn call(project: &str, params: &Object, run: &Run) -> Result<Box<RawValue>, Failure> {
    let Some(name) = string(field(params, "name")) else { return Err(invalid("name must be a string")) };
    let Some(tool) = TOOLS.iter().find(|t| t.name == name) else { return Err(invalid(format!("unknown tool {name}"))) };
    let args = arguments(tool, field(params, "arguments"))?;
    let (code, out) = match refuse(project, &args) {
        Err(errors) => {
            let next = errors.first().map(|e| e.fix.as_str()).unwrap_or_default();
            let refusal = Refusal { command: tool.name, ok: false, errors: &errors, warnings: vec![], next };
            let text = state::go_json_indent(&refusal).map_err(|e| internal(e.to_string()))?;
            (Some(cli::EXIT_FAILED), text.into_bytes())
        }
        Ok(()) => run(&command(project, tool, &args)),
    };
    if code == Some(101) {
        return Err(internal("internal error"));
    }
    let no_result = || internal(format!("{name} produced no result"));
    let text = std::str::from_utf8(&out).map_err(|_| no_result())?.trim();
    serde_json::from_str::<&RawValue>(text).map_err(|_| no_result())?;
    let structured = RawValue::from_string(compact(text)).map_err(|_| no_result())?;
    raw_value(&ToolResult { content: [Content { kind: "text", text }], is_error: code != Some(cli::EXIT_OK), structured: &structured })
}

fn compact(json: &str) -> String {
    let (mut in_string, mut escaped) = (false, false);
    json.chars().filter(|&c| {
        if in_string {
            (in_string, escaped) = (escaped || c != '"', !escaped && c == '\\');
            return true;
        }
        in_string = c == '"';
        !c.is_ascii_whitespace()
    }).collect()
}

fn command(project: &str, tool: &Tool, args: &BTreeMap<&str, String>) -> Vec<String> {
    let mut argv = vec!["--json".to_string(), format!("--project={project}"), tool.name.to_string()];
    if matches!(tool.name, "check" | "plan") {
        argv.extend(tool.args.iter().filter_map(|a| args.get(a.name).map(|v| format!("--{}={v}", a.name.replace('_', "-")))));
        return argv;
    }
    let value = args.get(tool.args[0].name).map(String::as_str).unwrap_or_default();
    if tool.name == "resolve" && value.is_empty() {
        argv.push("--all-profiles".into());
    } else {
        argv.extend(["--".to_string(), value.to_string()]);
    }
    argv
}

fn refuse(project: &str, args: &BTreeMap<&str, String>) -> Result<(), Errors> {
    let p = app::open(Path::new(project), false)?;
    if args.get("db").is_some_and(|db| p.cfg.target(db).is_none()) {
        return Err(app::fail(app::CODE_NO_TARGET, "db must be the name of a target in rizome.hcl; URLs are refused", "use a target name from rizome.hcl"));
    }
    let plain = Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9._/~^-]*$").expect("valid pattern");
    for name in ["against", "to"] {
        if args.get(name).is_some_and(|v| !v.is_empty() && (!plain.is_match(v) || v.contains(".."))) {
            return Err(app::fail(app::CODE_BAD_INPUT, format!("{name} is not a plain Git ref or version name"), "pass a branch, tag, commit or profile/x.y.z"));
        }
    }
    inside_project(&p)
}

fn inside_project(p: &app::Project) -> Result<(), Errors> {
    let root = std::fs::canonicalize(&p.dir).map_err(|e| app::fail(app::CODE_FILES, e.to_string(), ""))?;
    let pr = &p.cfg.project;
    for name in [config::FILE_NAME, &pr.schema_dir, &pr.changes_dir, &pr.profiles_dir, &pr.versions_dir, ".rizome"] {
        no_links(&root, name).map_err(|e| {
            app::fail(app::CODE_NOT_ALLOWED, format!("rizome mcp reads only files inside the project: {e}"), "replace the link with a real file or folder")
        })?;
    }
    Ok(())
}

fn no_links(root: &Path, name: &str) -> Result<(), String> {
    let mut at = root.to_path_buf();
    for part in Path::new(name).components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(part) => at.push(part),
            _ => return Err(format!("{name} is outside the project")),
        }
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_symlink() => return Err(linked(name)),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
    }
    no_links_below(at, name)
}

fn no_links_below(at: PathBuf, name: &str) -> Result<(), String> {
    let mut left = vec![at];
    while let Some(at) = left.pop() {
        let meta = std::fs::symlink_metadata(&at).map_err(|e| e.to_string())?;
        if meta.is_symlink() {
            return Err(linked(name));
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(&at).map_err(|e| e.to_string())? {
                left.push(entry.map_err(|e| e.to_string())?.path());
            }
        }
    }
    Ok(())
}

fn linked(name: &str) -> String {
    format!("{name} is or goes through a symbolic link")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(project: &str, input: &str, run: &Run) -> String {
        let mut out = Vec::new();
        serve_on(project, &mut input.as_bytes(), &mut out, run).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_panic_answers_internal_error() {
        let dir = std::env::temp_dir().join(format!("rizome-mcp-panic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        app::init(&app::InitOptions { dir: dir.to_string_lossy().into_owned(), ..Default::default() }).unwrap();
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"resolve","arguments":{}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        );
        let out = exchange(&dir.to_string_lossy(), input, &|_: &[String]| panic!("boom"));
        assert_eq!(out, concat!(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"internal error"}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{}}"#, "\n",
        ));
        let crashed = exchange(&dir.to_string_lossy(), input, &|_: &[String]| (Some(101), Vec::new()));
        assert_eq!(crashed, out);
        let silent = exchange(&dir.to_string_lossy(), input, &|_: &[String]| (None, Vec::new()));
        assert!(silent.contains("resolve produced no result"), "{silent}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compact_keeps_strings() {
        assert_eq!(compact("{\n  \"a b\": \"x \\\" \\\\\",\n  \"c\": [ 1, true ]\n}"), "{\"a b\":\"x \\\" \\\\\",\"c\":[1,true]}");
    }
}
