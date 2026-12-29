//! rizome profile rollback (PF-5). The profile file is edited and laid out
//! the way Go's hclwrite does it, so both engines write the same bytes.

use super::*;
use crate::fsys::Fsys;

pub const CODE_UNKNOWN_REVISION: &str = "UNKNOWN_REVISION";

/// rizome profile rollback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RollbackResult {
    pub profile: String,
    pub file: String,
    #[serde(rename = "restored_revision")]
    pub restored: i64,
    pub revision: i64,
}

impl Project {
    /// Writes back the selection of an earlier revision.
    pub fn rollback_profile(&self, name: &str, revision: i64) -> Result<RollbackResult, Errors> {
        let dir = &self.cfg.project.profiles_dir;
        let all = profile::load(&DirFs::new(&self.dir), dir).map_err(|e| fail(CODE_FILES, e, "fix the profile file"))?;
        let Some(cur) = all.get(name) else {
            return Err(fail(profile::CODE_UNKNOWN_PROFILE, format!("profile {name} does not exist"), "check profiles/"));
        };
        let Some(repo) = self.repo.as_ref().filter(|r| r.has_head()) else {
            return Err(fail(CODE_GIT, "no Git history to take the revision from", "commit first (git commit)"));
        };
        let mut old = None;
        repo.history(dir, |fs| {
            let Ok(past) = profile::load(fs, dir) else { return false };
            let Some(p) = past.get(name).filter(|p| p.revision == revision) else { return false };
            old = fs.read(&p.file).ok().flatten();
            old.is_some()
        }).map_err(|e| fail(CODE_GIT, e, ""))?;
        let Some(old) = old else {
            return Err(fail(CODE_UNKNOWN_REVISION, format!("profile {name} has no revision {revision} in Git history"), format!("git log -p -- {}", cur.file)));
        };
        let file = self.dir.join(&cur.file);
        let src = std::fs::read_to_string(&file).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
        let text = restore(&src, &String::from_utf8_lossy(&old), name, cur.revision + 1)
            .ok_or_else(|| fail(CODE_FILES, format!("{}: cannot find profile {name}", cur.file), "fix the profile file"))?;
        std::fs::write(&file, text).map_err(|e| fail(CODE_FILES, e.to_string(), ""))?;
        Ok(RollbackResult { profile: name.into(), file: cur.file.clone(), restored: revision, revision: cur.revision + 1 })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Word,
    Punct,
    Comment,
    Newline,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: Kind,
    text: String,
    spaces: usize,
}

fn tok(kind: Kind, text: &str) -> Tok {
    Tok { kind, text: text.into(), spaces: 0 }
}

impl Tok {
    fn is(&self, p: &str) -> bool {
        self.kind == Kind::Punct && self.text == p
    }

    fn ends_line(&self) -> bool {
        self.kind == Kind::Newline || (self.kind == Kind::Comment && self.text.ends_with('\n'))
    }

    fn bracket(&self) -> i32 {
        match self.text.as_str() {
            "{" | "[" | "(" if self.kind == Kind::Punct => 1,
            "}" | "]" | ")" if self.kind == Kind::Punct => -1,
            _ => 0,
        }
    }

    fn width(&self) -> usize {
        self.spaces + self.text.chars().count()
    }
}

/// A heredoc (without its last newline) at the start of s, else 0.
fn heredoc_len(s: &str) -> usize {
    let Some(rest) = s.strip_prefix("<<") else { return 0 };
    let Some(nl) = rest.find('\n') else { return 0 };
    let marker = rest[..nl].trim().trim_start_matches('-');
    let mut at = 2 + nl + 1;
    for line in s[at..].split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        if body.trim() == marker {
            return at + body.len();
        }
        at += line.len();
    }
    s.len()
}

fn string_len(s: &str) -> usize {
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return i + 1,
            _ => {}
        }
    }
    s.len()
}

fn tokens(src: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut s = src;
    while let Some(c) = s.chars().next() {
        let line = || s.find('\n').map_or(s.len(), |i| i + 1);
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '-' || c == '.';
        let (kind, n) = match c {
            ' ' | '\t' => (None, 1),
            '\n' => (Some(Kind::Newline), 1),
            '\r' if s.starts_with("\r\n") => (Some(Kind::Newline), 2),
            '\r' => (None, 1),
            '#' => (Some(Kind::Comment), line()),
            '/' if s.starts_with("//") => (Some(Kind::Comment), line()),
            '/' if s.starts_with("/*") => (Some(Kind::Comment), s.find("*/").map_or(s.len(), |i| i + 2)),
            '"' => (Some(Kind::Word), string_len(s)),
            '<' if heredoc_len(s) > 0 => (Some(Kind::Word), heredoc_len(s)),
            c if c.is_alphanumeric() || c == '_' => (Some(Kind::Word), s.find(|c| !word(c)).unwrap_or(s.len())),
            c => (Some(Kind::Punct), c.len_utf8()),
        };
        if let Some(kind) = kind {
            out.push(tok(kind, &s[..n]));
        }
        s = &s[n..];
    }
    out
}

/// The tokens between the braces of the profile block.
fn body(t: &[Tok], name: &str) -> Option<(usize, usize)> {
    let quoted = format!("\"{name}\"");
    let open = (2..t.len()).find(|&i| t[i].is("{") && (t[i - 1].text == quoted || t[i - 1].text == name) && t[i - 2].text == "profile")?;
    let mut depth = 0;
    let close = (open..t.len()).find(|&i| {
        depth += t[i].bracket();
        depth == 0
    })?;
    Some((open + 1, close))
}

struct Attr {
    start: usize, // first lead comment
    expr: (usize, usize),
    end: usize, // past the line comment and newline
}

fn attr(t: &[Tok], (from, to): (usize, usize), name: &str) -> Option<Attr> {
    let mut depth = 0;
    let at = (from..to).find(|&i| {
        let found = depth == 0 && t[i].text == name && t.get(i + 1).is_some_and(|n| n.is("="));
        depth += t[i].bracket();
        found
    })?;
    let mut start = at;
    while start > 0 && t[start - 1].kind == Kind::Comment && (start < 2 || t[start - 2].ends_line() || t[start - 2].is("{")) {
        start -= 1;
    }
    let mut stop = at + 2;
    while stop < to && !(depth == 0 && matches!(t[stop].kind, Kind::Comment | Kind::Newline)) {
        depth += t[stop].bracket();
        stop += 1;
    }
    let mut end = stop;
    while end < to && t[end].kind == Kind::Comment && !t[end].ends_line() {
        end += 1;
    }
    if end < to && t[end].ends_line() {
        end += 1;
    }
    Some(Attr { start, expr: (at + 2, stop), end })
}

fn set(t: &mut Vec<Tok>, name: &str, key: &str, value: Vec<Tok>) -> Option<()> {
    let b = body(t, name)?;
    match attr(t, b, key) {
        Some(a) => {
            t.splice(a.expr.0..a.expr.1, value);
        }
        None => {
            let line = [tok(Kind::Word, key), tok(Kind::Punct, "=")].into_iter().chain(value).chain([tok(Kind::Newline, "\n")]);
            t.splice(b.1..b.1, line.collect::<Vec<_>>());
        }
    }
    Some(())
}

/// src with the selection attributes of old and the given revision.
fn restore(src: &str, old: &str, name: &str, revision: i64) -> Option<String> {
    let mut t = tokens(src);
    let was = tokens(old);
    let was_body = body(&was, name)?;
    let (from, to) = body(&t, name)?;
    if !t[from..to].iter().any(|x| x.text.contains('\n')) {
        t.insert(to, tok(Kind::Newline, "\n"));
        t.insert(from, tok(Kind::Newline, "\n"));
    }
    for key in ["extends", "features", "nodes", "exclude"] {
        match attr(&was, was_body, key) {
            Some(a) => set(&mut t, name, key, was[a.expr.0..a.expr.1].to_vec())?,
            None => {
                let b = body(&t, name)?;
                if let Some(a) = attr(&t, b, key) {
                    t.drain(a.start..a.end);
                }
            }
        }
    }
    set(&mut t, name, "revision", vec![tok(Kind::Word, &revision.to_string())])?;
    format(&mut t);
    Some(t.iter().map(|x| " ".repeat(x.spaces) + &x.text).collect())
}

fn space_after(subject: &Tok, before: Option<&Tok>, after: &Tok) -> bool {
    let word = subject.kind == Kind::Word;
    if after.kind == Kind::Newline || subject.is(".") || after.is(".") || after.is(",") {
        false
    } else if subject.is(",") {
        true
    } else if (word && after.is("(")) || subject.is("!")
        || (after.is("[") && (word && !subject.text.starts_with(['"', '<']) || subject.bracket() < 0)) {
        false
    } else if subject.is("-") {
        before.is_some_and(|b| !["(", "{", "[", "=", ":", ",", "?", "+", "*", "/", "%", "-"].iter().any(|p| b.is(p)))
    } else if subject.is("{") || after.is("}") {
        !(subject.is("{") && after.is("}"))
    } else {
        subject.bracket() <= 0 && after.bracket() >= 0
    }
}

fn spaces_in(cell: &mut [Tok]) {
    for i in 0..cell.len().saturating_sub(1) {
        let before = (i > 0).then(|| &cell[i - 1]);
        cell[i + 1].spaces = usize::from(space_after(&cell[i], before, &cell[i + 1]));
    }
}

/// hclwrite's format: indentation, spacing, then aligned "=" and comments.
fn format(t: &mut [Tok]) {
    let mut lines: Vec<(usize, usize, usize, usize)> = Vec::new(); // start, assign, comment, end
    let mut from = 0;
    for i in 0..t.len() {
        if !t[i].ends_line() && i + 1 < t.len() {
            continue;
        }
        let end = i + 1;
        let comment = if end - from > 1 && t[i].kind == Kind::Comment { i } else { end };
        let mut assign = comment;
        if let Some(eq) = (from + 1..comment).find(|&j| t[j].is("=")) {
            if t[eq..comment].iter().map(Tok::bracket).sum::<i32>() == 0 {
                assign = eq;
            }
        }
        lines.push((from, assign, comment, end));
        from = end;
    }
    let mut indents: Vec<i32> = Vec::new();
    for &(start, assign, comment, _) in &lines {
        t[start].spaces = 0;
        if t[start].kind != Kind::Newline {
            let mut net: i32 = t[start..comment].iter().map(Tok::bracket).sum();
            if net > 0 {
                t[start].spaces = 2 * indents.len();
                indents.push(net);
            } else {
                net = -net;
                while net > 0 {
                    let Some(&top) = indents.last() else { break };
                    if net < top {
                        *indents.last_mut().unwrap() -= net;
                        break;
                    }
                    net -= top;
                    indents.pop();
                }
                t[start].spaces = 2 * indents.len();
            }
        }
        spaces_in(&mut t[start..assign]);
        if assign < comment {
            t[assign].spaces = 1;
            spaces_in(&mut t[assign..comment]);
        }
    }
    let width = |t: &[Tok], a: usize, b: usize| t[a..b].iter().map(Tok::width).sum::<usize>();
    for chain in lines.split(|l| l.1 == l.2).filter(|c| !c.is_empty()) {
        let max = chain.iter().map(|l| width(t, l.0, l.1)).max().unwrap_or(0);
        for l in chain {
            t[l.1].spaces = max - width(t, l.0, l.1) + 1;
        }
    }
    for chain in lines.split(|l| l.2 == l.3).filter(|c| !c.is_empty()) {
        let max = chain.iter().map(|l| width(t, l.0, l.2)).max().unwrap_or(0);
        for l in chain {
            t[l.2].spaces = max - width(t, l.0, l.2) + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_the_selection() {
        let old = "profile \"main\" {\n  revision = 1\n  features = [\"core\"]\n}\n";
        let cur = "# keep me\nprofile \"main\" {\n  revision = 2\n  features = [\"core\", \"billing\"]\n  exclude  = [\"table:public.x\"]\n}\n";
        assert_eq!(restore(cur, old, "main", 3).unwrap(), "# keep me\nprofile \"main\" {\n  revision = 3\n  features = [\"core\"]\n}\n");
        assert!(restore(cur, old, "other", 3).is_none());
    }
}
