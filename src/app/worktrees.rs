use super::*;
use crate::fsys::DirFs;
use crate::gitfs::{Hash, Worktree};
use crate::model::Pos;
use crate::tree::{self, Change};
use std::collections::BTreeMap;

pub const CODE_WORKTREE_OVERLAP: &str = "WORKTREE_OVERLAP";
pub const CODE_WORKTREE_DEPENDENCY: &str = "WORKTREE_DEPENDENCY";
pub const CODE_WORKTREE_UNREADABLE: &str = "WORKTREE_UNREADABLE";

#[derive(Clone, Debug, Serialize)]
pub struct WorktreeInfo {
    pub name: String,
    pub path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub branch: String,
    pub changes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Overlap {
    pub node: String,
    pub worktrees: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub used_by: String,
}

struct Side {
    name: String,
    tree: Tree,
    changes: BTreeMap<String, Change>,
}

impl Side {
    fn new(name: String, tree: Tree, changes: Vec<Change>) -> Side {
        Side { name, tree, changes: changes.into_iter().map(|c| (c.id.clone(), c)).collect() }
    }
}

impl Project {
    pub(super) async fn check_worktrees(&self, b: &Branch, r: &mut CheckResult) -> Result<(), Errors> {
        let Some(repo) = self.repo.as_ref().filter(|r| r.has_head()) else {
            return Err(fail(CODE_GIT, "check --worktrees needs a Git repository with a commit", "git commit, then rizome check --worktrees"));
        };
        let tip = repo.resolve(&b.reference).map_err(|e| fail(CODE_GIT, e, "fetch the ref, or set project.base in rizome.hcl"))?;
        let mut list = repo.worktrees().map_err(|e| fail(CODE_GIT, format!("cannot list the worktrees: {e}"), "git worktree list"))?;
        if !list.iter().any(|w| w.current) {
            let name = repo.root.file_name().unwrap_or(repo.root.as_os_str()).to_string_lossy().into_owned();
            list.push(Worktree { name, path: repo.root.clone(), branch: repo.branch(), head: repo.head(), current: true });
        }
        let mut names: HashMap<String, usize> = HashMap::new();
        for w in &list {
            *names.entry(w.name.clone()).or_default() += 1;
        }
        let mut sides = Vec::new();
        for mut w in list {
            let path = w.path.to_string_lossy().into_owned();
            if names[&w.name] > 1 && !path.is_empty() {
                w.name = path.clone();
            }
            let side = if w.current {
                Ok(Side::new(w.name.clone(), b.cur.tree.clone(), b.changes.clone()))
            } else {
                self.worktree_side(&w, tip).await
            };
            match side {
                Err(why) => r.warnings.push(model::Error {
                    code: CODE_WORKTREE_UNREADABLE.into(),
                    pos: Pos { file: path, line: 0 },
                    msg: format!("worktree {} was not compared: {why}", w.name),
                    fix: "fix it there, or git worktree prune if it is gone".into(),
                    ..Default::default()
                }),
                Ok(side) => {
                    r.worktrees.push(WorktreeInfo { name: side.name.clone(), path, branch: w.branch, changes: side.changes.len() });
                    sides.push(side);
                }
            }
        }
        sides.sort_by(|a, b| a.name.cmp(&b.name));
        r.worktrees.sort_by(|a, b| a.name.cmp(&b.name));
        r.overlaps = overlaps(&sides);
        r.warnings.extend(r.overlaps.iter().map(|o| overlap_warning(o, &sides)));
        Ok(())
    }

    async fn worktree_side(&self, w: &Worktree, tip: Hash) -> Result<Side, String> {
        let head = w.head.clone()?;
        let repo = self.repo.as_ref().expect("worktrees come from a repository");
        let dir = w.path.join(&repo.rel);
        if !dir.join(config::FILE_NAME).exists() {
            return Err(format!("no {} in it", config::FILE_NAME));
        }
        let mb = repo.merge_base(head, tip)?;
        let at = self.at(&mb.to_string()).map_err(|e| e[0].to_string())?;
        let base = self.load(at).await.map_err(|e| format!("at its merge base: {}", e[0]))?;
        let src = Source { name: format!("worktree {}", w.name), commit: String::new(), fs: Some(Arc::new(DirFs::new(dir))) };
        let cur = self.load(src).await.map_err(|e| e[0].to_string())?;
        let changes = tree::diff(Some(&base.tree), &cur.tree);
        Ok(Side::new(w.name.clone(), cur.tree, changes))
    }
}

fn overlaps(sides: &[Side]) -> Vec<Overlap> {
    let mut out = Vec::new();
    for (i, a) in sides.iter().enumerate() {
        for b in &sides[i + 1..] {
            for (id, ch) in &a.changes {
                if b.changes.get(id).is_some_and(|other| other.new != ch.new) {
                    out.push(Overlap { node: id.clone(), worktrees: vec![a.name.clone(), b.name.clone()], used_by: String::new() });
                }
            }
        }
    }
    for (i, a) in sides.iter().enumerate() {
        for (j, b) in sides.iter().enumerate() {
            if i == j {
                continue;
            }
            for (id, ch) in &b.changes {
                let Some(n) = b.tree.nodes.get(id).filter(|_| ch.op == "created") else { continue };
                let parent = Some(&n.parent).filter(|p| !p.is_empty() && !n.uses.contains(p));
                for u in n.uses.iter().chain(parent) {
                    if a.changes.get(u).is_some_and(|theirs| theirs.op != "created") && !b.changes.contains_key(u) {
                        out.push(Overlap { node: u.clone(), worktrees: vec![a.name.clone(), b.name.clone()], used_by: id.clone() });
                    }
                }
            }
        }
    }
    out.sort();
    out
}

fn overlap_warning(o: &Overlap, sides: &[Side]) -> model::Error {
    let (a, b, node) = (&o.worktrees[0], &o.worktrees[1], &o.node);
    let (code, msg, fix) = if o.used_by.is_empty() {
        (CODE_WORKTREE_OVERLAP, format!("{a} and {b} both changed {node}"),
            "agree on one definition before pushing; whoever merges second rebases and resolves it")
    } else {
        let removed = sides.iter().any(|s| &s.name == a && s.changes.get(node).is_some_and(|c| c.op == "removed"));
        let verb = if removed { "removes" } else { "changes" };
        (CODE_WORKTREE_DEPENDENCY, format!("{a} {verb} {node}, which the new {} in {b} uses", o.used_by),
            "agree on the order: merge one, rebase the other, then rizome check")
    };
    model::Error { code: code.into(), node: node.clone(), msg, fix: fix.into(), ..Default::default() }
}
