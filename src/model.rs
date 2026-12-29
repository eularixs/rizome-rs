//! Database-neutral schema model: nodes, their IDs and the annotations
//! attached to them. Parsing SQL into this model is the adapter's job.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::LazyLock;

/// Type of a schema object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Schema,
    Extension,
    Table,
    Column,
    Constraint,
    FK,
    Index,
    View,
    Function,
    Trigger,
    Enum,
    Domain,
    Sequence,
    Matview,
    Procedure,
    Policy,
    Publication,
    Custom,
}

pub const KINDS: [Kind; 18] = [
    Kind::Schema,
    Kind::Extension,
    Kind::Table,
    Kind::Column,
    Kind::Constraint,
    Kind::FK,
    Kind::Index,
    Kind::View,
    Kind::Function,
    Kind::Trigger,
    Kind::Enum,
    Kind::Domain,
    Kind::Sequence,
    Kind::Matview,
    Kind::Procedure,
    Kind::Policy,
    Kind::Publication,
    Kind::Custom,
];

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Schema => "schema",
            Kind::Extension => "extension",
            Kind::Table => "table",
            Kind::Column => "column",
            Kind::Constraint => "constraint",
            Kind::FK => "fk",
            Kind::Index => "index",
            Kind::View => "view",
            Kind::Function => "function",
            Kind::Trigger => "trigger",
            Kind::Enum => "enum",
            Kind::Domain => "domain",
            Kind::Sequence => "sequence",
            Kind::Matview => "matview",
            Kind::Procedure => "procedure",
            Kind::Policy => "policy",
            Kind::Publication => "publication",
            Kind::Custom => "custom",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        KINDS.iter().copied().find(|k| k.as_str() == s)
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Kind {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Kind {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Kind, D::Error> {
        let s = String::deserialize(d)?;
        Kind::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("unknown kind {s:?}")))
    }
}

/// serde helper: skip empty strings (Go omitempty).
pub fn is_empty(s: &str) -> bool {
    s.is_empty()
}

/// serde helper: skip zero numbers (Go omitempty).
pub fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// serde helper: skip false (Go omitempty).
pub fn is_false(b: &bool) -> bool {
    !*b
}

/// serde helper: an empty Vec marshals as null, like a Go nil slice.
pub fn nil_vec<T: Serialize, S: serde::Serializer>(v: &[T], s: S) -> Result<S::Ok, S::Error> {
    if v.is_empty() { s.serialize_none() } else { v.serialize(s) }
}

/// serde helper: null reads as an empty Vec.
pub fn null_vec<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

/// A server requirement checked at plan time (@rizome:requires).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub sql: String,
    pub message: String,
}

/// A location in a state file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pos {
    #[serde(default, skip_serializing_if = "is_empty")]
    pub file: String, // slash-separated, relative to the project root
    #[serde(default, skip_serializing_if = "is_zero")]
    pub line: usize, // 1-based; 0 = whole file
}

impl fmt::Display for Pos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            f.write_str(&self.file)
        } else {
            write!(f, "{}:{}", self.file, self.line)
        }
    }
}

/// One schema object.
#[derive(Clone, Debug)]
pub struct Node {
    pub id: String,
    pub kind: Kind,
    pub schema: String,
    pub name: String,   // object name; for columns and table-scoped objects, the table
    pub sub: String,    // column/constraint/trigger name under name, else empty
    pub parent: String, // owning node ID, else empty
    pub pos: Pos,

    pub feature: String,
    pub uses: Vec<String>,
    pub online: bool,
    pub requires: Vec<Requirement>,
    pub gates: Vec<Requirement>,
    pub renamed_from: String,
    pub expand: Option<Expand>,
    pub roles: Vec<String>,
    pub partitioned: bool,
    pub partition_of: String,

    /// Index of the statement that creates this node in Schema::statements.
    pub stmt: usize,
    pub custom: Option<Custom>,
}

#[derive(Clone, Debug, Default)]
pub struct Expand {
    pub from: String,
    pub using: String,
}

#[derive(Clone, Debug, Default)]
pub struct Custom {
    pub apply: Vec<String>,
    pub check: String,
    pub remove: Vec<String>,
}

impl Node {
    pub fn new(id: String, kind: Kind, schema: &str, name: &str) -> Node {
        Node {
            id,
            kind,
            schema: schema.to_string(),
            name: name.to_string(),
            sub: String::new(),
            parent: String::new(),
            pos: Pos::default(),
            feature: String::new(),
            uses: Vec::new(),
            online: false,
            requires: Vec::new(),
            gates: Vec::new(),
            renamed_from: String::new(),
            expand: None,
            roles: Vec::new(),
            partitioned: false,
            partition_of: String::new(),
            stmt: 0,
            custom: None,
        }
    }
}

/// One SQL statement from a state file.
#[derive(Clone, Debug, Default)]
pub struct Statement {
    pub pos: Pos,
    pub sql: String, // exact source text, without trailing semicolon
    pub nodes: Vec<Node>,
    pub grant: Option<Grant>, // GRANT/REVOKE statements, which create no node
}

/// A GRANT or REVOKE that sets privileges on existing nodes (FN-6).
#[derive(Clone, Debug, Default)]
pub struct Grant {
    pub targets: Vec<String>, // node IDs
    pub roles: Vec<String>,   // grantees other than PUBLIC
    pub revoke: bool,
    pub rls: String,
}

/// Builds a node ID: kind:schema.object(.sub).
pub fn id(k: Kind, schema: &str, name: &str, sub: &str) -> String {
    if matches!(k, Kind::Schema | Kind::Publication | Kind::Custom) {
        return format!("{}:{name}", k.as_str());
    }
    let mut id = format!("{}:{}.{}", k.as_str(), schema, name);
    if !sub.is_empty() {
        id.push('.');
        id.push_str(sub);
    }
    id
}

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([a-z]+):([^.\s]+)\.([^\s]+)$").unwrap());
static SCHEMA_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(schema|publication|custom):[^.\s]+$").unwrap());

/// Validates a node ID and returns its kind.
pub fn parse_id(id: &str) -> Option<Kind> {
    if let Some(m) = SCHEMA_ID_RE.captures(id) {
        return Kind::parse(&m[1]);
    }
    let m = ID_RE.captures(id)?;
    Kind::parse(&m[1])
}

/// Every statement and node parsed from a project's state files.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub statements: Vec<Statement>,
    pub grants: Vec<Statement>, // GRANT/REVOKE, run after every CREATE
    pub nodes: BTreeMap<String, Node>,
}

impl Schema {
    /// Registers a statement and its nodes. A node ID defined twice is an error.
    pub fn add(&mut self, st: Statement) -> Result<(), Error> {
        if st.grant.is_some() {
            self.grants.push(st);
            return Ok(());
        }
        for n in &st.nodes {
            if let Some(prev) = self.nodes.get(&n.id) {
                return Err(Error::new(CODE_DUPLICATE_NODE, &n.id, n.pos.clone(),
                    format!("node is already defined at {}", prev.pos), "remove one of the two definitions"));
            }
        }
        let idx = self.statements.len();
        for n in &st.nodes {
            let mut n = n.clone();
            n.stmt = idx;
            self.nodes.insert(n.id.clone(), n);
        }
        self.statements.push(st);
        Ok(())
    }

    pub fn renames(&self) -> BTreeMap<String, String> {
        self.nodes.iter().filter(|(_, n)| !n.renamed_from.is_empty()).map(|(new, n)| {
            let old = match n.kind {
                Kind::Column => id(Kind::Column, &n.schema, &n.name, n.renamed_from.rsplit('.').next().unwrap_or("")),
                _ => n.renamed_from.clone(),
            };
            (new.clone(), old)
        }).collect()
    }

    /// Every node ID, sorted.
    pub fn ids(&self) -> Vec<String> {
        self.nodes.keys().cloned().collect()
    }
}

// Stable error codes (AG-6). Never rename one; add new ones.
pub const CODE_SYNTAX: &str = "SYNTAX";
pub const CODE_FORBIDDEN_STATEMENT: &str = "FORBIDDEN_STATEMENT";
pub const CODE_UNSUPPORTED_STMT: &str = "UNSUPPORTED_STATEMENT";
pub const CODE_UNKNOWN_ANNOTATION: &str = "UNKNOWN_ANNOTATION";
pub const CODE_UNSUPPORTED_ANNOT: &str = "UNSUPPORTED_ANNOTATION";
pub const CODE_BAD_ANNOTATION: &str = "BAD_ANNOTATION";
pub const CODE_MISPLACED_ANNOTATION: &str = "MISPLACED_ANNOTATION";
pub const CODE_DANGLING_ANNOTATION: &str = "DANGLING_ANNOTATION";
pub const CODE_DUPLICATE_NODE: &str = "DUPLICATE_NODE";
pub const CODE_UNNAMED_OBJECT: &str = "UNNAMED_OBJECT";

/// A user-facing error: code, node, location, message and fix.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub code: String,
    #[serde(default, skip_serializing_if = "is_empty")]
    pub node: String,
    #[serde(default)]
    pub pos: Pos,
    #[serde(rename = "message")]
    pub msg: String,
    #[serde(default, skip_serializing_if = "is_empty")]
    pub fix: String,
}

impl Error {
    pub fn new(code: &str, node: &str, pos: Pos, msg: impl Into<String>, fix: impl Into<String>) -> Error {
        Error { code: code.into(), node: node.into(), pos, msg: msg.into(), fix: fix.into() }
    }

    /// An error with only a code and a message.
    pub fn msg(code: &str, msg: impl Into<String>) -> Error {
        Error { code: code.into(), msg: msg.into(), ..Default::default() }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.code)?;
        if !self.pos.file.is_empty() {
            write!(f, "{}: ", self.pos)?;
        }
        if !self.node.is_empty() {
            write!(f, "{}: ", self.node)?;
        }
        f.write_str(&self.msg)?;
        if !self.fix.is_empty() {
            write!(f, " (fix: {})", self.fix)?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

/// Several errors, so a run reports all of them at once.
pub type Errors = Vec<Error>;

pub fn errors_string(es: &[Error]) -> String {
    es.iter().map(|e| e.to_string()).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------------------
// Annotations

/// One line comment from a state file, without the leading "--".
#[derive(Clone, Debug)]
pub struct Comment {
    pub text: String,
    pub pos: Pos,
}

/// One parsed @rizome:/@engine: annotation.
#[derive(Clone, Debug)]
pub struct Annotation {
    pub name: String,
    pub value: String,
    pub pos: Pos,
}

/// What an annotation is attached to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Statement, // a top-level statement
    Element,   // a column or constraint inside CREATE TABLE
}

static ANNOT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@(engine|rizome):([a-z-]+)\s*(.*)$").unwrap());
static FEATURE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$").unwrap());

static EXPAND_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)^from[\t\n\f\r ]+(.+?)(?:[\t\n\f\r ]+using[\t\n\f\r ]+(.+))?$").unwrap());

const KNOWN_ANNOTATIONS: [&str; 7] = ["feature", "uses", "online", "requires", "assert", "renamed-from", "expand"];

fn quote(s: &str) -> String {
    format!("\"{s}\"")
}

/// Turns a run of comments into annotations. Plain comments are ignored. A
/// comment starting with "|" right after an annotation continues it.
pub fn parse_annotations(comments: &[Comment]) -> (Vec<Annotation>, Errors) {
    let mut out: Vec<Annotation> = Vec::new();
    let mut errs = Errors::new();
    let mut last: Option<usize> = None;
    for c in comments {
        let t = c.text.trim();
        if t.starts_with('|') {
            if let Some(l) = last {
                out[l].value = format!("{} {}", out[l].value, t).trim().to_string();
                continue;
            }
        }
        let Some(m) = ANNOT_RE.captures(t) else {
            last = None;
            if t.starts_with("@engine:") || t.starts_with("@rizome:") {
                errs.push(Error::new(CODE_BAD_ANNOTATION, "", c.pos.clone(),
                    format!("cannot read annotation {}", quote(t)), "write it as -- @rizome:<name> <value>"));
            }
            continue;
        };
        let name = m[2].to_string();
        let value = m[3].trim().to_string();
        if !KNOWN_ANNOTATIONS.contains(&name.as_str()) {
            errs.push(Error::new(CODE_UNKNOWN_ANNOTATION, "", c.pos.clone(),
                format!("unknown annotation @{}:{}", &m[1], name), "use one of feature, uses, online, requires, assert, renamed-from, expand"));
            last = None;
            continue;
        }
        out.push(Annotation { name, value, pos: c.pos.clone() });
        last = Some(out.len() - 1);
    }
    (out, errs)
}

/// Validates annotations for a node and sets its fields.
pub fn apply(n: &mut Node, anns: &[Annotation], t: Target) -> Errors {
    let mut errs = Errors::new();
    let id = n.id.clone();
    let mut bad = |a: &Annotation, code: &str, msg: String, fix: &str| {
        errs.push(Error::new(code, &id, a.pos.clone(), msg, fix));
    };
    for a in anns {
        if t == Target::Element && a.name != "feature" && a.name != "renamed-from" && a.name != "expand" {
            bad(a, CODE_MISPLACED_ANNOTATION, format!("@rizome:{} cannot be set on a column or constraint", a.name),
                "move it above the CREATE statement");
            continue;
        }
        match a.name.as_str() {
            "feature" => {
                if !n.feature.is_empty() {
                    bad(a, CODE_BAD_ANNOTATION, format!("node already has feature {}", quote(&n.feature)),
                        "keep one @rizome:feature per node");
                } else if !FEATURE_RE.is_match(&a.value) {
                    bad(a, CODE_BAD_ANNOTATION, format!("feature label {} is not a single word", quote(&a.value)),
                        "use letters, digits, '-', '_' or '.', e.g. -- @rizome:feature billing");
                } else {
                    n.feature = a.value.clone();
                }
            }
            "uses" => {
                for id in split_top(&a.value) {
                    let id = id.trim();
                    if parse_id(id).is_none() {
                        bad(a, CODE_BAD_ANNOTATION, format!("uses {} is not a node ID", quote(id)),
                            "write node IDs like column:public.account.email, separated by commas");
                        continue;
                    }
                    n.uses.push(id.to_string());
                }
            }
            "online" => {
                if n.kind != Kind::Index {
                    bad(a, CODE_MISPLACED_ANNOTATION, "@rizome:online applies to indexes only".into(), "remove it");
                } else if !a.value.is_empty() {
                    bad(a, CODE_BAD_ANNOTATION, "@rizome:online takes no value".into(), "write -- @rizome:online");
                } else {
                    n.online = true;
                }
            }
            "renamed-from" => {
                let parts: Vec<&str> = a.value.strip_prefix(&format!("{}:{}.", n.kind, n.schema)).map_or_else(Vec::new, |r| r.split('.').collect());
                let want = if n.kind == Kind::Column { 2 } else { 1 };
                if !matches!(n.kind, Kind::Table | Kind::Column) {
                    bad(a, CODE_MISPLACED_ANNOTATION, "@rizome:renamed-from applies to tables and columns only".into(), "remove it");
                } else if !n.renamed_from.is_empty() {
                    bad(a, CODE_BAD_ANNOTATION, format!("node already has renamed-from {}", quote(&n.renamed_from)),
                        "keep one @rizome:renamed-from per node");
                } else if parse_id(&a.value) != Some(n.kind) || parts.len() != want || parts.contains(&"") {
                    bad(a, CODE_BAD_ANNOTATION, format!("renamed-from {} is not the ID of a {} in schema {}", quote(&a.value), n.kind, n.schema),
                        "write the old node ID, e.g. table:public.post or column:public.post.title");
                } else {
                    n.renamed_from = a.value.clone();
                }
            }
            "expand" => {
                let m = EXPAND_RE.captures(&a.value);
                if n.kind != Kind::Column {
                    bad(a, CODE_MISPLACED_ANNOTATION, "@rizome:expand applies to columns only".into(), "move it above the column");
                } else if n.expand.is_some() {
                    bad(a, CODE_BAD_ANNOTATION, "node already has @rizome:expand".into(), "keep one @rizome:expand per column");
                } else if let Some(m) = m {
                    n.expand = Some(Expand { from: m[1].to_string(), using: m.get(2).map_or(String::new(), |u| u.as_str().to_string()) });
                } else {
                    bad(a, CODE_BAD_ANNOTATION, format!("expand {} does not say what it expands from", quote(&a.value)),
                        "write -- @rizome:expand from <type> [using <expression>]");
                }
            }
            "requires" => match split_requirement(&a.value) {
                Some(r) => n.requires.push(r),
                None => bad(a, CODE_BAD_ANNOTATION, "@rizome:requires needs a query and a message".into(),
                    "write -- @rizome:requires <sql> | <message>"),
            },
            "assert" => match split_requirement(&a.value) {
                Some(r) => n.gates.push(r),
                None => bad(a, CODE_BAD_ANNOTATION, "@rizome:assert needs a query and a message".into(),
                    "write -- @rizome:assert <sql> | <message>"),
            },
            _ => {}
        }
    }
    errs
}

/// Splits "<sql> | <message>" on the last single "|" ("||" is concatenation).
fn split_requirement(v: &str) -> Option<Requirement> {
    let b = v.as_bytes();
    for i in (0..b.len()).rev() {
        if b[i] != b'|' || (i > 0 && b[i - 1] == b'|') || (i + 1 < b.len() && b[i + 1] == b'|') {
            continue;
        }
        let sql = v[..i].trim().to_string();
        let message = v[i + 1..].trim().to_string();
        if sql.is_empty() || message.is_empty() {
            return None;
        }
        return Some(Requirement { sql, message });
    }
    None
}

/// Splits on commas outside parentheses, so function IDs stay whole.
fn split_top(v: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in v.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&v[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&v[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(id(Kind::Column, "public", "account", "email"), "column:public.account.email");
        assert_eq!(id(Kind::Schema, "billing", "billing", ""), "schema:billing");
        assert_eq!(parse_id("function:public.f(integer,text)"), Some(Kind::Function));
        assert_eq!(parse_id("schema:billing"), Some(Kind::Schema));
        assert_eq!(parse_id("nope:public.x"), None);
    }

    #[test]
    fn assert_annotation() {
        let comments: Vec<Comment> = [" @rizome:assert SELECT 'a' || 'b' = 'ab'", "   | joined", " @rizome:assert SELECT true"]
            .iter().map(|t| Comment { text: t.to_string(), pos: Pos::default() }).collect();
        let (anns, errs) = parse_annotations(&comments);
        assert!(errs.is_empty(), "{errs:?}");
        let mut n = Node::new("table:public.t".into(), Kind::Table, "public", "t");
        let errs = apply(&mut n, &anns, Target::Statement);
        assert_eq!(n.gates, vec![Requirement { sql: "SELECT 'a' || 'b' = 'ab'".into(), message: "joined".into() }]);
        assert_eq!(errs.iter().map(|e| e.code.as_str()).collect::<Vec<_>>(), vec![CODE_BAD_ANNOTATION]);
        let errs = apply(&mut n, &anns[..1], Target::Element);
        assert_eq!(errs[0].code, CODE_MISPLACED_ANNOTATION);
    }

    #[test]
    fn requirement_split() {
        let r = split_requirement("SELECT 'a' || 'b' | message").unwrap();
        assert_eq!(r.sql, "SELECT 'a' || 'b'");
        assert_eq!(r.message, "message");
        assert!(split_requirement("SELECT 1").is_none());
    }
}
