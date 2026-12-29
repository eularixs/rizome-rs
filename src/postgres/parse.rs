//! State-file parser: turns SQL files into statements and nodes.

use super::lex::{lex, TokKind, Token};
use super::plan::default_name;
use super::{check_partitions, RLS_ENABLE, RLS_FORCE};
use crate::fsys::{self, Fsys};
use crate::model::{self, Error, Errors, Kind, Node, Pos, Schema, Statement, Target};
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

/// The schema of unqualified names.
pub const DEFAULT_SCHEMA: &str = "public";

/// A GRANT on a node that does not exist.
pub const CODE_UNKNOWN_TARGET: &str = "UNKNOWN_NODE";

/// Postgres's NAMEDATALEN-1: longer generated names need an explicit name.
const MAX_IDENT: usize = 63;

/// Failure of parse_dir: an I/O error, or the schema parsed so far plus every error.
#[derive(Debug)]
pub enum ParseError {
    Io(std::io::Error),
    Schema(Box<Schema>, Errors),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Io(e) => write!(f, "{e}"),
            ParseError::Schema(_, es) => f.write_str(&model::errors_string(es)),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses every .sql file under dir into one schema. All errors are returned.
pub fn parse_dir(fsys: &dyn Fsys, dir: &str) -> Result<Schema, ParseError> {
    let Some(mut files) = fsys::walk(fsys, dir).map_err(ParseError::Io)? else {
        return Err(ParseError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("open {dir}: file does not exist"))));
    };
    files.retain(|f| f.ends_with(".sql") || f.ends_with(".custom"));
    files.sort();
    let mut s = Schema::default();
    let mut errs = Errors::new();
    for f in files {
        let src = fsys::read_string(fsys, &f).map_err(ParseError::Io)?;
        if f.ends_with(".custom") {
            let (nodes, ferrs) = super::parse_custom(&f, &src);
            errs.extend(ferrs);
            for n in nodes {
                match s.nodes.get(&n.id) {
                    Some(prev) => errs.push(Error::new(model::CODE_DUPLICATE_NODE, &n.id, n.pos.clone(),
                        format!("node is already defined at {}", prev.pos), "remove one of the two definitions")),
                    None => {
                        s.nodes.insert(n.id.clone(), n);
                    }
                }
            }
            continue;
        }
        let (stmts, ferrs) = parse_file(&f, &src);
        errs.extend(ferrs);
        for st in stmts {
            if let Err(e) = s.add(st) {
                errs.push(e);
            }
        }
    }
    adopt_matview_indexes(&mut s);
    errs.extend(check_grants(&mut s));
    errs.extend(check_partitions(&s));
    errs.extend(super::custom::check_customs(&s));
    errs.extend(check_renames(&s));
    if !errs.is_empty() {
        return Err(ParseError::Schema(Box::new(s), errs));
    }
    Ok(s)
}

fn adopt_matview_indexes(s: &mut Schema) {
    let moved: Vec<(String, String)> = s.nodes.iter()
        .filter(|(_, n)| n.kind == Kind::Index && !s.nodes.contains_key(&n.parent))
        .filter_map(|(id, n)| {
            let mv = format!("matview:{}", n.parent.strip_prefix("table:")?);
            s.nodes.contains_key(&mv).then(|| (id.clone(), mv))
        })
        .collect();
    for (id, mv) in moved {
        s.nodes.get_mut(&id).unwrap().parent = mv;
    }
}

/// Resolves the objects of GRANT, REVOKE and row level security statements
/// and reports those the schema does not declare.
pub fn check_grants(s: &mut Schema) -> Errors {
    let mut errs = Errors::new();
    let Schema { nodes, grants, .. } = s;
    for g in grants {
        let pos = &g.pos;
        let grant = g.grant.as_mut().unwrap();
        let rls = !grant.rls.is_empty();
        for id in &mut grant.targets {
            if !rls {
                *id = resolve_target(nodes, id);
            }
            if nodes.contains_key(id) {
                continue;
            }
            let kind = id.split(':').next().unwrap_or("");
            let mut msg = format!("privileges are set on a {kind} the schema does not declare");
            let mut fix = format!("check the name in {pos}");
            if rls {
                msg = "row level security is set on a table the schema does not declare".into();
            } else if kind == "function" {
                fix = format!("check the function name and argument types in {pos}");
            }
            errs.push(Error::new(CODE_UNKNOWN_TARGET, id, pos.clone(), msg, fix));
        }
    }
    errs
}

fn resolve_target(nodes: &BTreeMap<String, Node>, id: &str) -> String {
    let Some((kind, name)) = id.split_once(':').filter(|_| !nodes.contains_key(id)) else { return id.into() };
    let others: &[&str] = match kind {
        "function" => &["procedure"],
        "table" => &["view", "matview", "sequence"],
        "enum" => &["domain"],
        _ => &[],
    };
    if let Some(other) = others.iter().map(|k| format!("{k}:{name}")).find(|o| nodes.contains_key(o)) {
        return other;
    }
    if kind == "table" || kind == "sequence" {
        let serial = nodes.values().find(|n| {
            n.kind == Kind::Column && format!("{}.{}", n.schema, default_name("s", &n.name, std::slice::from_ref(&n.sub))) == name
        });
        if let Some(n) = serial {
            return n.id.clone();
        }
    }
    id.into()
}

pub fn check_renames(s: &Schema) -> Errors {
    let mut errs = Errors::new();
    let mut taken: HashMap<String, String> = HashMap::new();
    for (id, old) in s.renames() {
        let n = &s.nodes[&id];
        let mut bad = |msg: String, fix: &str| errs.push(Error::new(model::CODE_BAD_ANNOTATION, &id, n.pos.clone(), msg, fix));
        if n.kind == Kind::Column {
            let rest = n.renamed_from.strip_prefix(&format!("column:{}.", n.schema)).unwrap_or("");
            let table = rest.split('.').next().unwrap_or("");
            let was = s.nodes.get(&n.parent).map_or("", |t| t.renamed_from.as_str());
            if table != n.name && was != model::id(Kind::Table, &n.schema, table, "") {
                bad(format!("\"{}\" is in another table", n.renamed_from), "a column stays in its table, or in the table its table was renamed from");
                continue;
            }
        }
        if old == id {
            bad("@rizome:renamed-from names the node itself".into(), "write the old node ID, or remove the annotation");
        } else if s.nodes.contains_key(&old) {
            bad(format!("\"{old}\" is still defined in the schema"), "remove the old definition, or the annotation");
        } else if let Some(other) = taken.get(&old) {
            bad(format!("\"{old}\" is already renamed to {other}"), "keep one @rizome:renamed-from per old node");
        }
        taken.insert(old, id.clone());
    }
    errs
}

fn clean_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(c),
        }
    }
    let s = parts.join("/");
    if p.starts_with('/') {
        format!("/{s}")
    } else if s.is_empty() {
        ".".into()
    } else {
        s
    }
}

/// Parses one state file.
pub fn parse_file(file: &str, src: &str) -> (Vec<Statement>, Errors) {
    let file = clean_path(file);
    let toks = match lex(src) {
        Ok(t) => t,
        Err(le) => {
            return (Vec::new(), vec![Error::new(model::CODE_SYNTAX, "", Pos { file, line: le.line }, le.msg,
                "fix the SQL; Postgres must accept the file as-is")]);
        }
    };
    let mut p = Parser { file, src, errs: Errors::new() };
    let mut out = Vec::new();
    let mut pending: Vec<model::Comment> = Vec::new();
    for raw in split_statements(&toks) {
        let mut body: Vec<Token> = Vec::new();
        for t in raw {
            if t.kind == TokKind::Comment && body.is_empty() {
                pending.push(p.comment(&t));
                continue;
            }
            body.push(t);
        }
        if body.is_empty() {
            continue;
        }
        let (anns, errs) = model::parse_annotations(&pending);
        p.errs.extend(errs);
        pending.clear();
        if let Some(st) = p.statement(&body, &anns) {
            out.push(st);
        }
    }
    let (anns, errs) = model::parse_annotations(&pending);
    p.errs.extend(errs);
    for a in anns {
        p.errs.push(Error::new(model::CODE_DANGLING_ANNOTATION, "", a.pos,
            format!("@rizome:{} is not followed by a statement", a.name), "move it above a CREATE statement or remove it"));
    }
    (out, p.errs)
}

/// Cuts tokens at top-level semicolons. A BEGIN ATOMIC body holds semicolons
/// until its matching END.
pub(super) fn split_statements(toks: &[Token]) -> Vec<Vec<Token>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut atomic = 0i32;
    let mut depth = 0i32;
    let mut prev: Option<&Token> = None;
    for t in toks {
        if atomic > 0 {
            let name = prev.is_some_and(|p| p.is("as") || p.is_punct("."));
            if !name && t.is("case") {
                atomic += 1;
            } else if !name && t.is("end") {
                atomic -= 1;
            }
        } else if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        } else if t.is("atomic") && prev.is_some_and(|p| p.is("begin")) && depth == 0 && creates_routine(&cur) {
            atomic = 1;
        }
        if t.kind != TokKind::Comment {
            prev = Some(t);
        }
        if t.is_punct(";") && atomic == 0 {
            depth = 0;
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(t.clone());
    }
    out.push(cur);
    out
}

fn creates_routine(stmt: &[Token]) -> bool {
    let mut words = stmt.iter().filter(|t| t.kind != TokKind::Comment);
    words.next().is_some_and(|t| t.is("create"))
        && words.find(|t| !t.is("or") && !t.is("replace")).is_some_and(|t| t.is("function") || t.is("procedure"))
}

struct Parser<'a> {
    file: String,
    src: &'a str,
    errs: Errors,
}

const DATA_STATEMENTS: [&str; 11] =
    ["insert", "update", "delete", "truncate", "copy", "merge", "select", "with", "values", "call", "do"];

fn is_annotation(comment: &str) -> bool {
    let t = comment.trim();
    t.starts_with("@rizome:") || t.starts_with("@engine:")
}

fn quote_tok(s: &str) -> String {
    format!("\"{s}\"")
}

impl Parser<'_> {
    fn pos(&self, t: &Token) -> Pos {
        Pos { file: self.file.clone(), line: t.line }
    }

    fn comment(&self, t: &Token) -> model::Comment {
        model::Comment { text: t.val.clone(), pos: self.pos(t) }
    }

    fn comments(&self, ts: &[Token]) -> Vec<model::Comment> {
        ts.iter().map(|t| self.comment(t)).collect()
    }

    fn fail(&mut self, t: &Token, code: &str, node: &str, msg: impl Into<String>, fix: impl Into<String>) {
        let pos = self.pos(t);
        self.errs.push(Error::new(code, node, pos, msg, fix));
    }

    fn expected(&mut self, t: &Token, what: &str) {
        let got = if t.val.is_empty() { "end of statement" } else { &t.val };
        let msg = format!("expected {what}, found {}", quote_tok(got));
        self.fail(t, model::CODE_SYNTAX, "", msg, "fix the SQL; Postgres must accept the file as-is");
    }

    /// Classifies one statement and builds its nodes.
    fn statement(&mut self, all: &[Token], anns: &[model::Annotation]) -> Option<Statement> {
        let (first, last) = (&all[0], &all[all.len() - 1]);
        let mut st = Statement { pos: self.pos(first), sql: self.src[first.start..last.end].to_string(), ..Default::default() };
        let toks: Vec<Token> = all.iter().filter(|t| t.kind != TokKind::Comment).cloned().collect();
        let head = toks[0].val.clone();
        let up = head.to_uppercase();
        if head == "alter" && toks.len() > 1 && toks[1].val == "table" {
            if let Some(g) = row_security(&toks) {
                if !anns.is_empty() {
                    self.fail(first, model::CODE_MISPLACED_ANNOTATION, "", "annotations cannot be set on ALTER TABLE",
                        "move them above the CREATE statement of the table");
                }
                st.grant = Some(g);
                return Some(st);
            }
        }
        if head == "alter" || head == "drop" {
            self.fail(first, model::CODE_FORBIDDEN_STATEMENT, "", format!("{up} is not allowed in state files"),
                format!("describe the end state with CREATE; rizome plans the {up} for you"));
            return None;
        }
        if DATA_STATEMENTS.contains(&head.as_str()) {
            self.fail(first, model::CODE_FORBIDDEN_STATEMENT, "", format!("data statement {up} is not allowed in state files"),
                "move data changes to a data job");
            return None;
        }
        if head == "grant" || head == "revoke" {
            if !anns.is_empty() {
                self.fail(first, model::CODE_MISPLACED_ANNOTATION, "", format!("annotations cannot be set on {up}"),
                    "move them above the CREATE statement of the object");
            }
            let g = self.grant(&mut Cursor { toks: &toks, i: 1 }, head == "revoke")?;
            st.grant = Some(g);
            return Some(st);
        }
        if head != "create" {
            self.fail(first, model::CODE_UNSUPPORTED_STMT, "", format!("{up} statements are not supported in state files"),
                "remove it; state files hold CREATE statements only");
            return None;
        }

        let mut c = Cursor { toks: &toks, i: 1 };
        c.accept(&["or", "replace"]);
        let pk = c.peek();
        let n = if pk.is("unique") || pk.is("index") {
            self.index(&mut c)
        } else if pk.is("table") {
            c.next();
            if !self.table(&mut c, &mut st, all, anns) {
                return None;
            }
            return Some(st);
        } else if pk.is("view") {
            c.next();
            self.view(&mut c)
        } else if pk.is("function") {
            c.next();
            self.routine(&mut c, Kind::Function)
        } else if pk.is("procedure") {
            c.next();
            self.routine(&mut c, Kind::Procedure)
        } else if pk.is("type") {
            c.next();
            self.enum_type(&mut c)
        } else if pk.is("domain") {
            c.next();
            self.named(&mut c, Kind::Domain, "domain")
        } else if pk.is("sequence") {
            c.next();
            self.sequence(&mut c)
        } else if pk.is("publication") {
            c.next();
            self.publication(&mut c)
        } else if pk.is("policy") {
            c.next();
            self.policy(&mut c)
        } else if pk.is("materialized") {
            c.next();
            self.matview(&mut c)
        } else if pk.is("trigger") || pk.is("constraint") {
            self.trigger(&mut c)
        } else if pk.is("extension") {
            c.next();
            self.extension(&mut c)
        } else if pk.is("schema") {
            c.next();
            self.schema(&mut c)
        } else {
            let mut what = pk.val.to_uppercase();
            if pk.is("temp") || pk.is("temporary") || pk.is("unlogged") {
                what += " objects";
            }
            self.fail(&pk, model::CODE_UNSUPPORTED_STMT, "", format!("CREATE {what} is not supported in this release"),
                "remove it, or keep it outside schema/");
            return None;
        };
        let mut n = n?;
        n.pos = st.pos.clone();
        let errs = model::apply(&mut n, anns, Target::Statement);
        self.errs.extend(errs);
        self.reject_inner_annotations(all, &n.id);
        st.nodes = vec![n];
        Some(st)
    }

    fn reject_inner_annotations(&mut self, all: &[Token], node: &str) {
        for t in all {
            if t.kind == TokKind::Comment && is_annotation(&t.val) {
                self.fail(t, model::CODE_MISPLACED_ANNOTATION, node, "annotation inside a statement is ignored by Postgres and by rizome",
                    "move it above the statement");
            }
        }
    }

    fn partition(&mut self, c: &mut Cursor, st: &mut Statement, schema: &str, name: &str, anns: &[model::Annotation]) -> bool {
        let start = c.peek();
        if !c.accept(&["partition", "of"]) {
            self.expected(&start, "PARTITION OF");
            return false;
        }
        let Some((ps, pn)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "partitioned table name");
            return false;
        };
        if !c.accept(&["default"]) && !c.accept(&["for", "values"]) {
            let t = c.peek();
            self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", "only PARTITION OF parent FOR VALUES ... or DEFAULT is supported",
                "declare columns and constraints on the partitioned table");
            return false;
        }
        while c.i < c.toks.len() {
            let t = c.next();
            if t.is("partition") {
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", "a partition that is itself partitioned is not supported", "remove PARTITION BY");
                return false;
            }
        }
        let mut n = Node::new(model::id(Kind::Table, schema, name, ""), Kind::Table, schema, name);
        n.pos = st.pos.clone();
        n.partition_of = model::id(Kind::Table, &ps, &pn, "");
        let errs = model::apply(&mut n, anns, Target::Statement);
        self.errs.extend(errs);
        st.nodes.push(n);
        true
    }

    // ---- CREATE TABLE

    /// Parses CREATE TABLE [IF NOT EXISTS] name ( elements ) and adds the
    /// table, column, constraint and FK nodes to st.
    fn table(&mut self, c: &mut Cursor, st: &mut Statement, all: &[Token], anns: &[model::Annotation]) -> bool {
        c.accept(&["if", "not", "exists"]);
        let Some((s, name)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "table name");
            return false;
        };
        let open = c.peek();
        if open.is("partition") {
            return self.partition(c, st, &s, &name, anns);
        }
        if !open.is_punct("(") {
            self.fail(&open, model::CODE_UNSUPPORTED_STMT, "", "only CREATE TABLE name (columns ...) or PARTITION OF is supported",
                "write the columns out; OF type and AS query are not supported in this release");
            return false;
        }
        if c.group().is_none() {
            self.expected(&open, "closing parenthesis");
            return false;
        }
        let mut partitioned = false;
        while c.i < c.toks.len() {
            let t = c.next();
            if t.is("inherits") {
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", "INHERITS is not supported in this release", "remove it");
                return false;
            }
            partitioned = partitioned || (t.is("partition") && c.accept(&["by"]));
        }

        let table_id = model::id(Kind::Table, &s, &name, "");
        let mut tbl = Node::new(table_id.clone(), Kind::Table, &s, &name);
        tbl.pos = st.pos.clone();
        tbl.partitioned = partitioned;
        let errs = model::apply(&mut tbl, anns, Target::Statement);
        self.errs.extend(errs);
        st.nodes.push(tbl);

        let k = all.iter().position(|t| t.start == open.start).unwrap();
        for el in split_elements(&all[k + 1..]) {
            let (el_anns, errs) = model::parse_annotations(&self.comments(&el.lead));
            self.errs.extend(errs);
            for t in &el.trail {
                if is_annotation(&t.val) {
                    self.fail(t, model::CODE_DANGLING_ANNOTATION, &table_id, "annotation is not followed by a column or constraint",
                        "move it above a column or remove it");
                }
            }
            if el.body.is_empty() {
                for a in el_anns {
                    self.errs.push(Error::new(model::CODE_DANGLING_ANNOTATION, &table_id, a.pos,
                        "annotation is not followed by a column or constraint", "move it above a column or remove it"));
                }
                continue;
            }
            let mut code = Vec::new();
            for t in &el.body {
                if t.kind == TokKind::Comment {
                    if is_annotation(&t.val) {
                        self.fail(t, model::CODE_MISPLACED_ANNOTATION, &table_id, "annotation inside a column definition",
                            "move it to its own line above the column");
                    }
                    continue;
                }
                code.push(t.clone());
            }
            let mut anns = el_anns;
            for mut n in self.element(&s, &name, &code) {
                n.pos = self.pos(&code[0]);
                let errs = model::apply(&mut n, &anns, Target::Element);
                anns.retain(|a| a.name != "renamed-from" && a.name != "expand");
                self.errs.extend(errs);
                st.nodes.push(n);
            }
        }
        true
    }

    /// Builds the nodes of one column or table constraint.
    fn element(&mut self, schema: &str, table: &str, code: &[Token]) -> Vec<Node> {
        let table_id = model::id(Kind::Table, schema, table, "");
        let mk = |k: Kind, sub: &str| {
            let mut n = Node::new(model::id(k, schema, table, sub), k, schema, table);
            n.sub = sub.to_string();
            n.parent = table_id.clone();
            n
        };
        let mut c = Cursor { toks: code, i: 0 };
        let mut named = String::new();
        if c.accept(&["constraint"]) {
            match c.name() {
                Some(n) => named = n,
                None => {
                    let t = c.peek();
                    self.expected(&t, "constraint name");
                    return vec![];
                }
            }
        }
        let t = c.peek();
        if t.is("primary") || t.is("unique") || t.is("check") || t.is("exclude") || t.is("foreign") {
            let mut kind = Kind::Constraint;
            let mut suffix = "";
            match t.val.as_str() {
                "primary" => {
                    c.accept(&["primary", "key"]);
                    if named.is_empty() {
                        named = format!("{table}_pkey");
                    }
                }
                "unique" => {
                    c.accept(&["unique"]);
                    c.accept(&["nulls", "not", "distinct"]);
                    c.accept(&["nulls", "distinct"]);
                    suffix = "key";
                }
                "foreign" => {
                    c.accept(&["foreign", "key"]);
                    kind = Kind::FK;
                    suffix = "fkey";
                }
                _ => {}
            }
            if named.is_empty() && !suffix.is_empty() {
                if let Some(cols) = c.group() {
                    let mut parts = vec![table.to_string()];
                    for col in cols {
                        if let Some(f) = col.first() {
                            parts.push(f.val.clone());
                        }
                    }
                    parts.push(suffix.to_string());
                    named = parts.join("_");
                }
            }
            if named.is_empty() || named.len() > MAX_IDENT {
                let up = t.val.to_uppercase();
                self.fail(&t, model::CODE_UNNAMED_OBJECT, &table_id, format!("{up} constraint needs a name"),
                    format!("write CONSTRAINT <name> {up} ...; the name is the node ID"));
                return vec![];
            }
            return vec![mk(kind, &named)];
        }
        if t.is("like") {
            self.fail(&t, model::CODE_UNSUPPORTED_STMT, &table_id, "LIKE in CREATE TABLE is not supported", "write the columns out");
            return vec![];
        }
        if !named.is_empty() {
            self.expected(&t, "PRIMARY KEY, UNIQUE, CHECK, EXCLUDE or FOREIGN KEY");
            return vec![];
        }

        let Some(col) = c.name() else {
            let t = c.peek();
            self.expected(&t, "column name");
            return vec![];
        };
        let mut out = vec![mk(Kind::Column, &col)];
        // Inline REFERENCES become fk nodes; everything else stays on the column.
        let mut depth = 0i32;
        let mut pending = String::new();
        while c.i < c.toks.len() {
            let t = c.next();
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                depth -= 1;
            } else if depth > 0 {
            } else if t.is("constraint") {
                pending = c.name().unwrap_or_default();
            } else if t.is("references") {
                let fk = if pending.is_empty() { format!("{table}_{col}_fkey") } else { pending.clone() };
                if fk.len() > MAX_IDENT {
                    self.fail(&t, model::CODE_UNNAMED_OBJECT, &table_id, "foreign key needs a name",
                        "write CONSTRAINT <name> REFERENCES ...; the name is the node ID");
                    continue;
                }
                out.push(mk(Kind::FK, &fk));
                pending.clear();
            } else if t.is("not") || t.is("null") || t.is("unique") || t.is("primary") || t.is("check") || t.is("default") {
                pending.clear();
            }
        }
        out
    }

    // ---- other objects

    /// CREATE [UNIQUE] INDEX [CONCURRENTLY] [IF NOT EXISTS] name ON [ONLY] table ...
    fn index(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["unique"]);
        c.accept(&["index"]);
        let online = c.accept(&["concurrently"]);
        c.accept(&["if", "not", "exists"]);
        if c.peek().is("on") {
            let t = c.peek();
            self.fail(&t, model::CODE_UNNAMED_OBJECT, "", "index has no name",
                "name it: CREATE INDEX <name> ON ...; the name is the node ID");
            return None;
        }
        let name = c.name();
        if name.is_none() || !c.accept(&["on"]) {
            let t = c.peek();
            self.expected(&t, "index name and ON");
            return None;
        }
        let name = name.unwrap();
        c.accept(&["only"]);
        let Some((ts, tn)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "table name");
            return None;
        };
        let mut n = Node::new(model::id(Kind::Index, &ts, &name, ""), Kind::Index, &ts, &name);
        n.parent = model::id(Kind::Table, &ts, &tn, "");
        n.online = online;
        Some(n)
    }

    /// CREATE [OR REPLACE] VIEW name ...
    fn view(&mut self, c: &mut Cursor) -> Option<Node> {
        let Some((s, n)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "view name");
            return None;
        };
        Some(Node::new(model::id(Kind::View, &s, &n, ""), Kind::View, &s, &n))
    }

    /// CREATE [CONSTRAINT] TRIGGER name ... ON table ...
    fn trigger(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["constraint"]);
        if !c.accept(&["trigger"]) {
            let t = c.peek();
            self.expected(&t, "TRIGGER");
            return None;
        }
        let Some(name) = c.name() else {
            let t = c.peek();
            self.expected(&t, "trigger name");
            return None;
        };
        while c.i < c.toks.len() && !c.peek().is("on") {
            c.next();
        }
        if !c.accept(&["on"]) {
            let t = c.peek();
            self.expected(&t, "ON <table>");
            return None;
        }
        let Some((s, t)) = c.qualified() else {
            let tk = c.peek();
            self.expected(&tk, "table name");
            return None;
        };
        let mut n = Node::new(model::id(Kind::Trigger, &s, &t, &name), Kind::Trigger, &s, &t);
        n.sub = name;
        n.parent = model::id(Kind::Table, &s, &t, "");
        Some(n)
    }

    /// CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION role]
    fn schema(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["if", "not", "exists"]);
        if c.peek().is("authorization") {
            let t = c.peek();
            self.fail(&t, model::CODE_UNNAMED_OBJECT, "", "schema has no name", "write CREATE SCHEMA <name>");
            return None;
        }
        let Some(name) = c.name() else {
            let t = c.peek();
            self.expected(&t, "schema name");
            return None;
        };
        Some(Node::new(model::id(Kind::Schema, &name, &name, ""), Kind::Schema, &name, &name))
    }

    /// CREATE EXTENSION [IF NOT EXISTS] name [WITH] [SCHEMA s] ...
    fn extension(&mut self, c: &mut Cursor) -> Option<Node> {
        c.accept(&["if", "not", "exists"]);
        let Some(name) = c.name() else {
            let t = c.peek();
            self.expected(&t, "extension name");
            return None;
        };
        let mut schema = DEFAULT_SCHEMA.to_string();
        c.accept(&["with"]);
        if c.accept(&["schema"]) {
            match c.name() {
                Some(s) => schema = s,
                None => {
                    let t = c.peek();
                    self.expected(&t, "schema name");
                    return None;
                }
            }
        }
        Some(Node::new(model::id(Kind::Extension, &schema, &name, ""), Kind::Extension, &schema, &name))
    }

    fn named(&mut self, c: &mut Cursor, kind: Kind, what: &str) -> Option<Node> {
        c.accept(&["if", "not", "exists"]);
        let Some((s, n)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, &format!("{what} name"));
            return None;
        };
        Some(Node::new(model::id(kind, &s, &n, ""), kind, &s, &n))
    }

    fn enum_type(&mut self, c: &mut Cursor) -> Option<Node> {
        let n = self.named(c, Kind::Enum, "type")?;
        if !c.accept(&["as", "enum"]) {
            let t = c.peek();
            self.fail(&t, model::CODE_UNSUPPORTED_STMT, &n.id, "only CREATE TYPE ... AS ENUM is supported in this release",
                "remove it, or keep it outside schema/");
            return None;
        }
        Some(n)
    }

    fn sequence(&mut self, c: &mut Cursor) -> Option<Node> {
        let n = self.named(c, Kind::Sequence, "sequence")?;
        while c.i < c.toks.len() {
            let t = c.next();
            if t.is("owned") && c.accept(&["by"]) && !c.peek().is("none") {
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, &n.id, "CREATE SEQUENCE ... OWNED BY is not supported",
                    "declare the column as serial or bigserial instead; it creates and owns its sequence");
                return None;
            }
        }
        Some(n)
    }

    fn matview(&mut self, c: &mut Cursor) -> Option<Node> {
        if !c.accept(&["view"]) {
            let t = c.peek();
            self.expected(&t, "VIEW");
            return None;
        }
        let n = self.named(c, Kind::Matview, "materialized view")?;
        if let [.., with, no, data] = c.toks {
            if with.is("with") && no.is("no") && data.is("data") {
                let t = with.clone();
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, &n.id, "WITH NO DATA leaves the materialized view unreadable",
                    "remove WITH NO DATA");
                return None;
            }
        }
        Some(n)
    }

    /// CREATE [OR REPLACE] FUNCTION or PROCEDURE name(args) ...; the ID carries
    /// the identity argument types in regprocedure spelling.
    fn routine(&mut self, c: &mut Cursor, kind: Kind) -> Option<Node> {
        let id = self.func_sig(c)?;
        let s = id.strip_prefix("function:").unwrap();
        let (schema, rest) = s.split_once('.').unwrap_or(("", s));
        Some(Node::new(model::id(kind, schema, rest, ""), kind, schema, rest))
    }

    /// Reads name(args) and returns the function node ID.
    fn func_sig(&mut self, c: &mut Cursor) -> Option<String> {
        let Some((s, name)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "function name");
            return None;
        };
        let arg_tok = c.peek();
        let Some(args) = c.group() else {
            self.expected(&arg_tok, "argument list");
            return None;
        };
        let mut types = Vec::new();
        for a in &args {
            match identity_arg(a) {
                Some(t) => {
                    if !t.is_empty() {
                        types.push(t);
                    }
                }
                None => {
                    self.fail(&arg_tok, model::CODE_SYNTAX, "", format!("cannot read function argument {}", quote_tok(&join(a))),
                        "write arguments as [mode] [name] type [DEFAULT value]");
                    return None;
                }
            }
        }
        let sig = format!("{name}({})", types.join(","));
        Some(model::id(Kind::Function, &s, &sig, ""))
    }

    fn publication(&mut self, c: &mut Cursor) -> Option<Node> {
        let Some(name) = c.name() else {
            let t = c.peek();
            self.expected(&t, "publication name");
            return None;
        };
        let n = Node::new(model::id(Kind::Publication, "", &name, ""), Kind::Publication, "", &name);
        let mut depth = 0i32;
        while c.i < c.toks.len() {
            let t = c.next();
            if t.is_punct("(") {
                depth += 1;
            } else if t.is_punct(")") {
                depth -= 1;
            } else if depth == 0 && t.is("with") {
                for o in c.group().unwrap_or_default() {
                    if let Some(o) = o.first().filter(|o| o.val != "publish" && o.val != "publish_via_partition_root") {
                        self.fail(o, model::CODE_UNSUPPORTED_STMT, &n.id, format!("publication option {} is not supported", o.val),
                            "use publish or publish_via_partition_root");
                        return None;
                    }
                }
            }
        }
        Some(n)
    }

    fn policy(&mut self, c: &mut Cursor) -> Option<Node> {
        let name = c.name();
        if name.is_none() || !c.accept(&["on"]) {
            let t = c.peek();
            self.expected(&t, "policy name and ON");
            return None;
        }
        let name = name.unwrap();
        let Some((s, table)) = c.qualified() else {
            let t = c.peek();
            self.expected(&t, "table name");
            return None;
        };
        let mut n = Node::new(model::id(Kind::Policy, &s, &table, &name), Kind::Policy, &s, &table);
        n.sub = name;
        n.parent = model::id(Kind::Table, &s, &table, "");
        while c.i < c.toks.len() && !c.peek().is("using") && !c.peek().is("with") {
            if c.next().is("to") {
                n.roles = self.roles(c)?;
            }
        }
        Some(n)
    }

    fn roles(&mut self, c: &mut Cursor) -> Option<Vec<String>> {
        let mut out = Vec::new();
        loop {
            let t = c.next();
            if t.is("public") {
            } else if t.is("current_user") || t.is("session_user") || t.is("current_role") {
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", format!("{} differs per database", t.val.to_uppercase()), "name the role");
                return None;
            } else if t.kind == TokKind::Ident || t.kind == TokKind::Quoted {
                out.push(t.val.clone());
            } else {
                self.expected(&t, "role name");
                return None;
            }
            if !c.punct(",") {
                return Some(out);
            }
        }
    }

    /// GRANT privs ON <object>[, ...] TO roles, or the REVOKE form. Objects are
    /// tables (and their columns), views, sequences, types, domains, schemas,
    /// functions and procedures.
    fn grant(&mut self, c: &mut Cursor, revoke: bool) -> Option<model::Grant> {
        let verb = if revoke { "REVOKE" } else { "GRANT" };
        if revoke {
            c.accept(&["grant", "option", "for"]);
        }
        while c.i < c.toks.len() && !c.peek().is("on") && !c.peek().is("to") && !c.peek().is("from") {
            c.next();
        }
        if !c.accept(&["on"]) {
            let t = c.peek();
            self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", format!("{verb} of a role is not supported in state files"),
                "manage role membership outside rizome");
            return None;
        }
        let kind = if c.accept(&["function"]) || c.accept(&["routine"]) {
            Kind::Function
        } else if c.accept(&["procedure"]) {
            Kind::Procedure
        } else if c.accept(&["table"]) {
            Kind::Table
        } else if c.accept(&["sequence"]) {
            Kind::Sequence
        } else if c.accept(&["type"]) || c.accept(&["domain"]) {
            Kind::Enum
        } else if c.accept(&["schema"]) {
            Kind::Schema
        } else {
            let t = c.peek();
            if NOT_PER_OBJECT.contains(&t.val.as_str()) {
                self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", format!("{verb} ON {} is not supported in state files", t.val.to_uppercase()),
                    "name each object, or keep it outside schema/");
                return None;
            }
            Kind::Table
        };
        let mut g = model::Grant { revoke, ..Default::default() };
        loop {
            match kind {
                Kind::Function | Kind::Procedure => {
                    let id = self.func_sig(c)?;
                    g.targets.push(id.replacen("function", kind.as_str(), 1));
                }
                Kind::Schema => {
                    let t = c.peek();
                    let Some(name) = c.name() else {
                        self.expected(&t, "schema name");
                        return None;
                    };
                    if name == DEFAULT_SCHEMA {
                        self.fail(&t, model::CODE_UNSUPPORTED_STMT, "", "privileges on schema public are not managed by rizome",
                            "set them outside rizome");
                        return None;
                    }
                    g.targets.push(model::id(kind, &name, &name, ""));
                }
                _ => {
                    let Some((s, n)) = c.qualified() else {
                        let t = c.peek();
                        self.expected(&t, "object name");
                        return None;
                    };
                    g.targets.push(model::id(kind, &s, &n, ""));
                }
            }
            if !c.punct(",") {
                break;
            }
        }
        if !c.accept(&["to"]) && !c.accept(&["from"]) {
            let t = c.peek();
            self.expected(&t, "TO or FROM");
            return None;
        }
        g.roles = self.roles(c)?;
        Some(g)
    }
}

const NOT_PER_OBJECT: [&str; 7] = ["all", "database", "language", "large", "parameter", "foreign", "tablespace"];

fn row_security(toks: &[Token]) -> Option<model::Grant> {
    let mut c = Cursor { toks, i: 2 };
    let (s, table) = c.qualified()?;
    let rls = if c.accept(&["enable"]) {
        RLS_ENABLE
    } else if c.accept(&["force"]) {
        RLS_FORCE
    } else {
        return None;
    };
    if !c.accept(&["row", "level", "security"]) || c.i != c.toks.len() {
        return None;
    }
    Some(model::Grant { targets: vec![model::id(Kind::Table, &s, &table, "")], rls: rls.into(), ..Default::default() })
}

struct Element {
    lead: Vec<Token>,
    body: Vec<Token>,
    trail: Vec<Token>,
}

/// Splits the tokens after "(" of CREATE TABLE into elements up to the
/// matching ")".
fn split_elements(toks: &[Token]) -> Vec<Element> {
    let mut out = Vec::new();
    let mut cur: Vec<Token> = Vec::new();
    let mut depth = 1i32;
    fn flush(cur: &mut Vec<Token>, out: &mut Vec<Element>) {
        let mut i = 0;
        while i < cur.len() && cur[i].kind == TokKind::Comment {
            i += 1;
        }
        let mut j = cur.len();
        while j > i && cur[j - 1].kind == TokKind::Comment {
            j -= 1;
        }
        out.push(Element { lead: cur[..i].to_vec(), body: cur[i..j].to_vec(), trail: cur[j..].to_vec() });
        cur.clear();
    }
    for t in toks {
        if t.kind == TokKind::Punct {
            match t.val.as_str() {
                "(" | "[" => depth += 1,
                ")" | "]" => {
                    depth -= 1;
                    if depth == 0 {
                        flush(&mut cur, &mut out);
                        return out;
                    }
                }
                "," if depth == 1 => {
                    // comments after the last code token belong to the next element
                    let mut j = cur.len();
                    while j > 0 && cur[j - 1].kind == TokKind::Comment {
                        j -= 1;
                    }
                    let moved = cur.split_off(j);
                    flush(&mut cur, &mut out);
                    cur = moved;
                    continue;
                }
                _ => {}
            }
        }
        cur.push(t.clone());
    }
    flush(&mut cur, &mut out);
    out
}

struct Cursor<'a> {
    toks: &'a [Token],
    i: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Token {
        if self.i < self.toks.len() {
            return self.toks[self.i].clone();
        }
        let t = &self.toks[self.toks.len() - 1];
        Token { kind: TokKind::Punct, val: String::new(), line: t.line, start: t.end, end: t.end }
    }

    fn next(&mut self) -> Token {
        let t = self.peek();
        self.i += 1;
        t
    }

    /// Consumes the keyword sequence if it is next.
    fn accept(&mut self, kws: &[&str]) -> bool {
        for (j, kw) in kws.iter().enumerate() {
            if self.i + j >= self.toks.len() || !self.toks[self.i + j].is(kw) {
                return false;
            }
        }
        self.i += kws.len();
        true
    }

    fn punct(&mut self, v: &str) -> bool {
        if self.peek().is_punct(v) {
            self.i += 1;
            return true;
        }
        false
    }

    fn name(&mut self) -> Option<String> {
        let t = self.peek();
        if t.kind != TokKind::Ident && t.kind != TokKind::Quoted {
            return None;
        }
        self.i += 1;
        Some(t.val)
    }

    /// Reads [schema.]name.
    fn qualified(&mut self) -> Option<(String, String)> {
        let a = self.name()?;
        if self.punct(".") {
            let b = self.name()?;
            return Some((a, b));
        }
        Some((DEFAULT_SCHEMA.to_string(), a))
    }

    /// Tokens inside the parenthesis at the cursor, split on top-level commas.
    fn group(&mut self) -> Option<Vec<Vec<Token>>> {
        if !self.punct("(") {
            return None;
        }
        let mut out: Vec<Vec<Token>> = Vec::new();
        let mut cur: Vec<Token> = Vec::new();
        let mut depth = 1i32;
        while self.i < self.toks.len() {
            let t = self.next();
            if t.kind == TokKind::Punct {
                match t.val.as_str() {
                    "(" | "[" => depth += 1,
                    ")" | "]" => {
                        depth -= 1;
                        if depth == 0 {
                            if !cur.is_empty() || !out.is_empty() {
                                out.push(cur);
                            }
                            return Some(out);
                        }
                    }
                    "," if depth == 1 => {
                        out.push(std::mem::take(&mut cur));
                        continue;
                    }
                    _ => {}
                }
            }
            cur.push(t);
        }
        None
    }
}

static MULTI_WORD: [&str; 10] = [
    "double precision", "character varying", "char varying", "bit varying", "timestamp with", "timestamp without",
    "time with", "time without", "national character", "national char",
];

/// The normalised type of one argument, or "" for OUT arguments.
fn identity_arg(a: &[Token]) -> Option<String> {
    if a.is_empty() {
        return None;
    }
    let mut a = a;
    match a[0].val.as_str() {
        "out" => return Some(String::new()),
        "in" | "inout" | "variadic" => a = &a[1..],
        _ => {}
    }
    if let Some(i) = a.iter().position(|t| t.is("default") || t.is_punct("=")) {
        a = &a[..i];
    }
    if a.is_empty() {
        return None;
    }
    if a.len() > 1 {
        let next = &a[1];
        let named = (next.kind != TokKind::Punct || (next.val != "(" && next.val != "[" && next.val != "."))
            && !MULTI_WORD.contains(&format!("{} {}", a[0].val, next.val).as_str());
        if named {
            a = &a[1..];
        }
    }
    Some(norm_type(a))
}

static TYPE_ALIASES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
    HashMap::from([
        ("int", "integer"), ("int4", "integer"), ("int2", "smallint"), ("int8", "bigint"),
        ("float4", "real"), ("float8", "double precision"), ("float", "double precision"),
        ("bool", "boolean"), ("decimal", "numeric"),
        ("varchar", "character varying"), ("char varying", "character varying"),
        ("char", "character"), ("bpchar", "character"),
        ("timestamptz", "timestamp with time zone"), ("timestamp", "timestamp without time zone"),
        ("timetz", "time with time zone"), ("time", "time without time zone"),
    ])
});

/// Renders a type the way format_type/regprocedure print it.
fn norm_type(a: &[Token]) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut array = String::new();
    let mut depth = 0i32;
    let mut dot = false;
    for t in a {
        if depth == 0 && t.is_punct(".") {
            dot = true;
        } else if dot && !words.is_empty() && (t.kind == TokKind::Ident || t.kind == TokKind::Quoted) {
            let l = words.len() - 1;
            words[l] = format!("{}.{}", words[l], t.val);
            dot = false;
        } else if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
        } else if depth > 0 {
        } else if t.is_punct("[") {
            array += "[]";
        } else if t.kind == TokKind::Punct || t.kind == TokKind::Number {
        } else if t.is("array") {
            array += "[]";
        } else {
            words.push(t.val.clone());
        }
    }
    let w = words.join(" ");
    let w = w.strip_prefix("pg_catalog.").unwrap_or(&w);
    let w = w.strip_prefix("public.").unwrap_or(w);
    let w = TYPE_ALIASES.get(w).copied().unwrap_or(w);
    format!("{w}{array}")
}

fn join(ts: &[Token]) -> String {
    ts.iter().map(|t| t.val.as_str()).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn describe(s: &Schema) -> String {
        let mut b = String::new();
        for (id, n) in &s.nodes {
            b += &format!("{:<55} {}", id, n.pos);
            if !n.parent.is_empty() {
                b += &format!(" parent={}", n.parent);
            }
            if !n.feature.is_empty() {
                b += &format!(" feature={}", n.feature);
            }
            if n.online {
                b += " online";
            }
            if !n.uses.is_empty() {
                b += &format!(" uses={}", n.uses.join(","));
            }
            for r in &n.requires {
                b += &format!(" requires=[{} | {}]", r.sql, r.message);
            }
            b += "\n";
        }
        b
    }

    #[test]
    fn parse_acme_matches_go_golden() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let s = parse_dir(&fsys::DirFs::new(root.join("testdata/acme-db")), "schema").unwrap();
        let want = std::fs::read_to_string(root.join("testdata/golden/acme-nodes.txt")).unwrap();
        assert_eq!(describe(&s), want);
    }

    fn ids(src: &str) -> (Vec<String>, Errors) {
        let (stmts, errs) = parse_file("schema/x.sql", src);
        (stmts.iter().flat_map(|s| s.nodes.iter().map(|n| n.id.clone())).collect(), errs)
    }

    #[test]
    fn function_signatures() {
        let (got, errs) = ids("CREATE FUNCTION f(a int, OUT b text, VARIADIC c varchar[], d double precision DEFAULT 1) RETURNS int LANGUAGE sql AS $$ SELECT 1 $$;");
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(got, vec!["function:public.f(integer,character varying[],double precision)"]);
    }

    #[test]
    fn forbidden_statements() {
        let (_, errs) = ids("ALTER TABLE x ADD COLUMN y int; INSERT INTO x VALUES (1);");
        let codes: Vec<_> = errs.iter().map(|e| e.code.as_str()).collect();
        assert_eq!(codes, vec!["FORBIDDEN_STATEMENT", "FORBIDDEN_STATEMENT"]);
    }

    #[test]
    fn unsupported_object_statements() {
        for src in ["CREATE SEQUENCE s OWNED BY t.a;", "CREATE TEMP SEQUENCE s;", "CREATE TYPE t AS (a int);",
            "CREATE TYPE t AS RANGE (subtype = int);", "CREATE TYPE t;", "CREATE MATERIALIZED VIEW m AS SELECT 1 AS a WITH NO DATA;"] {
            let (_, errs) = ids(src);
            let codes: Vec<_> = errs.iter().map(|e| e.code.as_str()).collect();
            assert_eq!(codes, vec!["UNSUPPORTED_STATEMENT"], "{src}");
        }
    }

    #[test]
    fn partition_statements() {
        for src in ["CREATE TABLE t (a int) INHERITS (p);", "CREATE TABLE c PARTITION OF p (a WITH OPTIONS NOT NULL) FOR VALUES IN (1);",
            "CREATE TABLE c PARTITION OF p FOR VALUES IN (1) PARTITION BY LIST (a);"] {
            assert_eq!(ids(src).1.iter().map(|e| e.code.as_str()).collect::<Vec<_>>(), ["UNSUPPORTED_STATEMENT"], "{src}");
        }
        let parse = |sql: &str| {
            let mut fs = crate::fsys::MapFs::default();
            fs.0.insert("schema/a.sql".into(), sql.as_bytes().to_vec());
            match parse_dir(&fs, "schema") {
                Ok(s) => (s, Errors::new()),
                Err(ParseError::Schema(s, errs)) => (*s, errs),
                Err(e) => panic!("{e}"),
            }
        };
        let (s, errs) = parse("CREATE TABLE p (a int) PARTITION BY LIST (a);\nCREATE TABLE c PARTITION OF p FOR VALUES IN (1);\nCREATE TABLE d PARTITION OF p DEFAULT;");
        assert!(errs.is_empty(), "{errs:?}");
        assert!(s.nodes["table:public.p"].partitioned);
        assert_eq!(s.nodes["table:public.c"].partition_of, "table:public.p");
        assert_eq!(s.nodes["table:public.d"].partition_of, "table:public.p");
        let head = "CREATE TABLE p (a int) PARTITION BY LIST (a);\nCREATE TABLE c PARTITION OF p DEFAULT;\n";
        for bad in ["CREATE INDEX c_a ON c (a);", "GRANT SELECT ON c TO x;", "ALTER TABLE c ENABLE ROW LEVEL SECURITY;",
            "-- @rizome:online\nCREATE INDEX p_a ON p (a);"] {
            let (_, errs) = parse(&format!("{head}{bad}"));
            assert_eq!(errs.iter().map(|e| e.code.as_str()).collect::<Vec<_>>(), ["UNSUPPORTED_STATEMENT"], "{bad}");
        }
    }

    #[test]
    fn policy_and_grant_statements() {
        for (src, code) in [
            ("CREATE POLICY p ON t TO current_user USING (true);", "UNSUPPORTED_STATEMENT"),
            ("-- @rizome:feature x\nALTER TABLE t ENABLE ROW LEVEL SECURITY;", "MISPLACED_ANNOTATION"),
            ("ALTER TABLE t ENABLE ROW LEVEL SECURITY, ADD c int;", "FORBIDDEN_STATEMENT"),
            ("ALTER TABLE t DISABLE ROW LEVEL SECURITY;", "FORBIDDEN_STATEMENT"),
            ("ALTER TABLE ONLY t ENABLE ROW LEVEL SECURITY;", "FORBIDDEN_STATEMENT"),
            ("GRANT SELECT ON ALL TABLES IN SCHEMA public TO x;", "UNSUPPORTED_STATEMENT"),
            ("GRANT USAGE ON SCHEMA public TO x;", "UNSUPPORTED_STATEMENT"),
        ] {
            assert_eq!(ids(src).1.first().map(|e| e.code.as_str()), Some(code), "{src}");
        }
        let (mut s, _) = check("");
        for st in parse_file("schema/p.sql", "ALTER TABLE nope ENABLE ROW LEVEL SECURITY;").0 {
            s.add(st).unwrap();
        }
        let errs = check_grants(&mut s);
        assert_eq!(errs.iter().map(|e| e.node.as_str()).collect::<Vec<_>>(), ["table:public.nope"]);
    }

    #[test]
    fn publication_statements() {
        let (got, errs) = ids(r#"CREATE PUBLICATION "Feed" FOR TABLE a (id) WHERE (with_it) WITH (publish = 'insert');"#);
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(got, ["publication:Feed"]);
        assert_eq!(model::parse_id("publication:Feed"), Some(Kind::Publication));
        let (_, errs) = ids("CREATE PUBLICATION p FOR ALL TABLES WITH (publish_generated_columns = stored);");
        assert_eq!(errs.iter().map(|e| e.code.as_str()).collect::<Vec<_>>(), ["UNSUPPORTED_STATEMENT"]);
    }

    #[test]
    fn begin_atomic_only_groups_a_routine_body() {
        let count = |src: &str| split_statements(&super::lex(src).unwrap()).iter().filter(|s| !s.is_empty()).count();
        assert_eq!(count("CREATE OR REPLACE FUNCTION f(a int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT CASE WHEN a > 0 THEN 1 END; SELECT 2; END; CREATE TABLE t (id int);"), 2);
        assert_eq!(count("CREATE VIEW v AS SELECT begin atomic FROM t; RESET ALL;"), 2);
        assert_eq!(count("CREATE FUNCTION f() RETURNS int LANGUAGE sql RETURN (SELECT begin atomic FROM t); RESET ALL;"), 2);
        assert_eq!(count("CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT 1 AS /* x */ case; END; RESET ALL;"), 2);
    }

    #[test]
    fn table_elements() {
        let (got, errs) = ids("CREATE TABLE t (id int PRIMARY KEY, a int REFERENCES o(id), UNIQUE (a), CONSTRAINT c CHECK (a > 0));");
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(got, vec!["table:public.t", "column:public.t.id", "column:public.t.a", "fk:public.t.t_a_fkey",
            "constraint:public.t.t_a_key", "constraint:public.t.c"]);
    }

    fn check(src: &str) -> (Schema, Vec<String>) {
        let mut fs = fsys::MapFs::default();
        fs.0.insert("schema/x.sql".into(), src.as_bytes().to_vec());
        match parse_dir(&fs, "schema") {
            Ok(s) => (s, vec![]),
            Err(ParseError::Schema(s, errs)) => (*s, errs.into_iter().map(|e| e.code).collect()),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn renamed_from() {
        for old in ["column:public.post.title", "column:public.article.title"] {
            let (s, errs) = check(&format!("-- @rizome:renamed-from table:public.post\nCREATE TABLE article (\n  id bigint PRIMARY KEY,\n  -- @rizome:renamed-from {old}\n  headline text REFERENCES other (id)\n);"));
            assert_eq!(errs, Vec::<String>::new(), "{old}");
            let got: Vec<(String, String)> = s.renames().into_iter().collect();
            assert_eq!(got, [("column:public.article.headline".into(), "column:public.article.title".into()),
                ("table:public.article".into(), "table:public.post".into())], "{old}");
        }
        for bad in [
            "-- @rizome:renamed-from view:public.a\nCREATE VIEW b AS SELECT 1;",
            "-- @rizome:renamed-from index:public.a\nCREATE INDEX b ON t (x);",
            "-- @rizome:renamed-from function:public.a()\nCREATE FUNCTION b() RETURNS int LANGUAGE sql AS 'SELECT 1';",
            "CREATE TABLE t (\n  a int,\n  -- @rizome:renamed-from constraint:public.t.old\n  CONSTRAINT new CHECK (a > 0)\n);",
        ] {
            assert_eq!(check(bad).1, vec![model::CODE_MISPLACED_ANNOTATION], "{bad}");
        }
        for bad in [
            "CREATE TABLE post (a int);\n-- @rizome:renamed-from table:public.post\nCREATE TABLE article (a int);",
            "CREATE TABLE t (\n  a int,\n  -- @rizome:renamed-from column:public.t.a\n  b int\n);",
            "-- @rizome:renamed-from table:public.post\nCREATE TABLE a (x int);\n-- @rizome:renamed-from table:public.post\nCREATE TABLE b (x int);",
            "-- @rizome:renamed-from table:public.post\nCREATE TABLE article (\n  -- @rizome:renamed-from column:public.post.title\n  a int,\n  -- @rizome:renamed-from column:public.article.title\n  b int\n);",
            "-- @rizome:renamed-from table:public.a\nCREATE TABLE a (x int);",
            "CREATE TABLE t (\n  -- @rizome:renamed-from column:public.t.a\n  a int\n);",
            "CREATE TABLE t (\n  -- @rizome:renamed-from column:public.u.a\n  b int\n);",
            "-- @rizome:renamed-from table:public.a\n-- @rizome:renamed-from table:public.b\nCREATE TABLE c (x int);",
            "-- @rizome:renamed-from\nCREATE TABLE b (id int);",
            "-- @rizome:renamed-from column:public.a.x\nCREATE TABLE b (id int);",
            "-- @rizome:renamed-from table:other.a\nCREATE TABLE b (id int);",
            "-- @rizome:renamed-from table:public.a.x\nCREATE TABLE b (id int);",
            "CREATE TABLE t (\n  -- @rizome:renamed-from column:public.t\n  b int\n);",
        ] {
            assert_eq!(check(bad).1, vec![model::CODE_BAD_ANNOTATION], "{bad}");
        }
    }
}
