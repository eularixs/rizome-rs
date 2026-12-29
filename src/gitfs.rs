//! Reads a project's files at any Git ref without a checkout.

use crate::fsys::MapFs;
use gix::bstr::ByteSlice;
use gix::ObjectId;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

pub type Res<T> = Result<T, String>;

/// The Git repository holding a project.
pub struct Repo {
    r: gix::ThreadSafeRepository, // gix::Repository is not Sync; see local()
    pub root: PathBuf, // worktree root
    pub rel: String,   // project dir relative to root, slash-separated ("" = root)
}

/// A commit id.
pub type Hash = ObjectId;

/// Finds the repository containing project_dir; None outside Git.
pub fn open(project_dir: &Path) -> Res<Option<Repo>> {
    let abs = std::path::absolute(project_dir).map_err(|e| e.to_string())?;
    let Some(git_dir) = abs.ancestors().map(|d| d.join(".git")).find(|d| gix::discover::is_git(d).is_ok()) else {
        return Ok(None); // not in a Git repository
    };
    let r = gix::open(git_dir).map_err(|e| e.to_string())?;
    let Some(root) = r.workdir().map(|p| p.to_path_buf()) else { return Ok(None) };
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let abs = std::fs::canonicalize(&abs).unwrap_or(abs);
    let rel = abs.strip_prefix(&root).map_err(|e| e.to_string())?
        .components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
    Ok(Some(Repo { r: r.into_sync(), root, rel }))
}

impl Repo {
    /// A handle for the current thread. Never hold one across an await.
    fn local(&self) -> gix::Repository {
        self.r.to_thread_local()
    }

    /// Turns a ref (branch, remote branch, tag, sha) into a commit.
    pub fn resolve(&self, reference: &str) -> Res<Hash> {
        let r = self.local();
        for cand in [reference.to_string(), format!("refs/remotes/origin/{reference}"), format!("refs/heads/{reference}")] {
            if let Ok(id) = r.rev_parse_single(cand.as_bytes().as_bstr()) {
                if let Ok(obj) = id.object() {
                    if let Ok(c) = obj.peel_to_commit() {
                        return Ok(c.id);
                    }
                }
            }
        }
        Err(format!("git ref {reference:?} not found"))
    }

    /// Whether HEAD points at a commit.
    pub fn has_head(&self) -> bool {
        self.local().head_id().is_ok()
    }

    pub fn head(&self) -> Res<Hash> {
        self.local().head_id().map(|id| id.detach()).map_err(|e| e.to_string())
    }

    /// The current branch name ("" when detached).
    pub fn branch(&self) -> String {
        match self.local().head_name() {
            Ok(Some(n)) if n.as_bstr().starts_with(b"refs/heads/") => n.shorten().to_string(),
            _ => String::new(),
        }
    }

    /// The tracking branch of the current branch, e.g. "origin/main".
    pub fn upstream(&self) -> String {
        let b = self.branch();
        if b.is_empty() {
            return String::new();
        }
        let r = self.local();
        let cfg = r.config_snapshot();
        let remote = cfg.string(format!("branch.{b}.remote").as_str()).map(|s| s.to_string()).unwrap_or_default();
        let merge = cfg.string(format!("branch.{b}.merge").as_str()).map(|s| s.to_string()).unwrap_or_default();
        if remote.is_empty() {
            return String::new();
        }
        let short = merge.strip_prefix("refs/heads/").unwrap_or(&merge);
        format!("{remote}/{short}")
    }

    /// The best common ancestor of a and b.
    pub fn merge_base(&self, a: Hash, b: Hash) -> Res<Hash> {
        let r = self.local();
        let base = r.merge_base(a, b);
        match base {
            Ok(Some(id)) => Ok(id.detach()),
            Ok(None) => Err(format!("no common ancestor between {} and {}", &a.to_string()[..7], &b.to_string()[..7])),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The project directory as it is at commit c.
    pub fn fs(&self, c: Hash) -> Res<MapFs> {
        let r = self.local();
        let commit = r.find_commit(c).map_err(|e| e.to_string())?;
        let tree = commit.tree_id().map_err(|e| e.to_string())?.detach();
        let mut out = BTreeMap::new();
        let prefix = if self.rel.is_empty() { String::new() } else { format!("{}/", self.rel) };
        Self::walk(&r, tree, "", &prefix, &mut out)?;
        Ok(MapFs(out))
    }

    fn walk(r: &gix::Repository, tree: ObjectId, dir: &str, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) -> Res<()> {
        let t = r.find_tree(tree).map_err(|e| e.to_string())?;
        for e in t.iter() {
            let e = e.map_err(|e| e.to_string())?;
            let name = format!("{dir}{}", e.filename());
            let mode = e.mode();
            if mode.is_tree() {
                // only descend where the project lives
                let d = format!("{name}/");
                if prefix.starts_with(&d) || d.starts_with(prefix) {
                    Self::walk(r, e.object_id(), &d, prefix, out)?;
                }
            } else if mode.is_blob() && name.starts_with(prefix) {
                let blob = r.find_blob(e.object_id()).map_err(|e| e.to_string())?;
                out.insert(name[prefix.len()..].to_string(), blob.data.clone());
            }
        }
        Ok(())
    }

    /// Calls found with the files of the project folder dir as of each commit
    /// from HEAD, newest first, until it returns true. A shallow clone stops
    /// where its history ends.
    pub fn history(&self, dir: &str, mut found: impl FnMut(&MapFs) -> bool) -> Res<()> {
        use gix::revision::walk::Sorting;
        use gix::traverse::commit::simple::CommitTimeOrder;
        let r = self.local();
        let dir: Vec<&str> = dir.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
        let path: Vec<&str> = self.rel.split('/').filter(|p| !p.is_empty()).chain(dir.iter().copied()).collect();
        let walk = r.rev_walk([self.head()?]).sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst)).all().map_err(|e| e.to_string())?;
        let mut seen = std::collections::BTreeSet::new();
        for info in walk {
            let Ok(info) = info else { break };
            let commit = r.find_commit(info.id).map_err(|e| e.to_string())?;
            let tree = commit.tree().map_err(|e| e.to_string())?;
            let Some(entry) = tree.lookup_entry(path.iter().copied()).map_err(|e| e.to_string())? else { continue };
            let id = entry.object_id();
            if !entry.mode().is_tree() || !seen.insert(id) {
                continue;
            }
            let mut out = BTreeMap::new();
            Self::walk(&r, id, &dir.iter().map(|p| format!("{p}/")).collect::<String>(), "", &mut out)?;
            if found(&MapFs(out)) {
                break;
            }
        }
        Ok(())
    }

    /// The configured user.name (or "").
    pub fn user(&self) -> String {
        self.local().config_snapshot().string("user.name").map(|s| s.to_string()).unwrap_or_default()
    }

    pub(crate) fn worktrees(&self) -> Res<Vec<Worktree>> {
        let common = self.common_dir()?;
        let mut out = Vec::new();
        if common.file_name().is_some_and(|n| n == ".git") {
            out.push(self.worktree(common.parent().unwrap_or(&common), &common));
        }
        let dir = common.join("worktrees");
        let mut names = match std::fs::read_dir(&dir) {
            Ok(rd) => rd.map(|e| e.map(|e| e.file_name())).collect::<Result<Vec<_>, _>>().map_err(|e| path_err("open", &dir, &e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(path_err("open", &dir, &e)),
        };
        names.sort();
        for name in names {
            let admin = dir.join(&name);
            let name = name.to_string_lossy().into_owned();
            out.push(match read_path(&admin.join("gitdir"), "", &admin) {
                Ok(link) => Worktree { name, ..self.worktree(link.parent().unwrap_or(&link), &admin) },
                Err(e) => Worktree { name, path: PathBuf::new(), branch: String::new(), head: Err(e), current: false },
            });
        }
        Ok(out)
    }

    fn worktree(&self, dir: &Path, admin: &Path) -> Worktree {
        let name = dir.file_name().unwrap_or(dir.as_os_str()).to_string_lossy().into_owned();
        let mut branch = String::new();
        let head = self.worktree_head(dir, admin, &mut branch);
        let current = matches!((std::fs::canonicalize(dir), std::fs::canonicalize(&self.root)), (Ok(a), Ok(b)) if a == b);
        Worktree { name, path: dir.to_path_buf(), branch, head, current }
    }

    fn worktree_head(&self, dir: &Path, admin: &Path, branch: &mut String) -> Res<Hash> {
        let dot = dir.join(".git");
        std::fs::metadata(&dot).map_err(|e| path_err("stat", &dot, &e))?;
        let file = admin.join("HEAD");
        let head = std::fs::read_to_string(&file).map_err(|e| path_err("open", &file, &e))?;
        let head = head.trim();
        let Some(name) = head.strip_prefix("ref: ") else {
            return Hash::from_hex(head.as_bytes()).map_err(|e| e.to_string());
        };
        *branch = name.strip_prefix("refs/heads/").unwrap_or(name).to_string();
        let r = self.local();
        let id = match r.try_find_reference(name) {
            Ok(Some(mut found)) => found.peel_to_id().map(|id| id.detach()).map_err(|e| e.to_string()),
            Ok(None) => Err("reference not found".to_string()),
            Err(e) => Err(e.to_string()),
        };
        id.map_err(|e| format!("branch {branch} has no commit: {e}"))
    }

    fn common_dir(&self) -> Res<PathBuf> {
        let dot = self.root.join(".git");
        if std::fs::metadata(&dot).map_err(|e| path_err("stat", &dot, &e))?.is_dir() {
            return Ok(dot);
        }
        let admin = read_path(&dot, "gitdir: ", &self.root)?;
        let file = admin.join("commondir");
        match std::fs::metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(admin),
            _ => read_path(&file, "", &admin),
        }
    }
}

pub(crate) struct Worktree {
    pub name: String,
    pub path: PathBuf,
    pub branch: String,
    pub head: Res<Hash>,
    pub current: bool,
}

fn path_err(op: &str, path: &Path, e: &std::io::Error) -> String {
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    let mut rest = text.chars();
    let first: String = rest.next().map(|c| c.to_lowercase().collect()).unwrap_or_default();
    format!("{op} {}: {first}{}", path.display(), rest.as_str())
}

fn read_path(file: &Path, prefix: &str, base: &Path) -> Res<PathBuf> {
    let text = std::fs::read_to_string(file).map_err(|e| path_err("open", file, &e))?;
    let text = text.trim();
    let mut out = PathBuf::new();
    for c in base.join(text.strip_prefix(prefix).unwrap_or(text)).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsys::Fsys;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").args(args).current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status().unwrap().success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn files_at_commit_and_merge_base() {
        let tmp = std::env::temp_dir().join(format!("rizome-gitfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("db/schema")).unwrap();
        git(&tmp, &["init", "-q", "-b", "main"]);
        std::fs::write(tmp.join("db/schema/a.sql"), "CREATE TABLE a (id int);\n").unwrap();
        git(&tmp, &["add", "."]);
        git(&tmp, &["commit", "-qm", "one"]);
        git(&tmp, &["checkout", "-qb", "feature"]);
        std::fs::write(tmp.join("db/schema/b.sql"), "CREATE TABLE b (id int);\n").unwrap();
        git(&tmp, &["add", "."]);
        git(&tmp, &["commit", "-qm", "two"]);

        let r = open(&tmp.join("db")).unwrap().unwrap();
        assert_eq!(r.rel, "db");
        assert_eq!(r.branch(), "feature");
        let head = r.head().unwrap();
        let main = r.resolve("main").unwrap();
        assert_eq!(r.merge_base(head, main).unwrap(), main);
        let at_main = r.fs(main).unwrap();
        assert_eq!(at_main.list("schema").unwrap().unwrap(), vec![("a.sql".to_string(), false)]);
        let at_head = r.fs(head).unwrap();
        assert!(at_head.read("schema/b.sql").unwrap().is_some());

        git(&tmp, &["worktree", "add", "-q", "wt", "main"]);
        let w = open(&tmp.join("wt/db")).unwrap().unwrap();
        assert_eq!((w.rel.as_str(), w.branch().as_str()), ("db", "main"));

        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn ignores_a_repository_committed_as_files() {
        let tmp = std::env::temp_dir().join(format!("rizome-gitfs-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        git(&tmp, &["init", "-q", "-b", "main"]);
        for dir in ["db", "."] {
            git(&tmp, &["init", "-q", "--bare", "-b", "planted", dir]);
            std::fs::write(tmp.join(dir).join("config"), "[core]\n\tbare = false\n\tworktree = .\n").unwrap();
        }
        for dir in ["db", "."] {
            let r = open(&tmp.join(dir)).unwrap().unwrap();
            assert_eq!(r.branch(), "main", "{dir}");
            assert_eq!(r.root, std::fs::canonicalize(&tmp).unwrap());
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
