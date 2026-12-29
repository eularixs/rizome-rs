//! rizome matrix: nodes per target.

use super::*;
use crate::state::NodeState;
use std::collections::BTreeMap;
use std::time::Duration;

const MATRIX_TIMEOUT: Duration = Duration::from_secs(10);

/// One row: a node and its cell per target.
#[derive(Clone, Debug, Serialize)]
pub struct MatrixNode {
    pub node: String,
    pub cells: BTreeMap<String, String>, // target -> same | differs | missing | unreachable
}

/// rizome matrix.
#[derive(Clone, Debug, Serialize)]
pub struct MatrixResult {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub profile: String,
    pub targets: Vec<String>,
    pub nodes: Vec<MatrixNode>,
    #[serde(skip)]
    pub warnings: Errors,
}

impl Project {
    /// Compares the working tree's node hashes with what each target records.
    pub async fn matrix(&self, prof: &str) -> Result<MatrixResult, Errors> {
        if self.cfg.targets.is_empty() {
            return Err(fail(CODE_NO_TARGET, "rizome.hcl has no target", "add a target block to rizome.hcl"));
        }
        let l = self.load(self.working_tree()).await?;
        let mut keep = None;
        if !prof.is_empty() {
            let (res, errs) = profile::resolve(prof, &l.profiles, &l.tree)?;
            if !errs.is_empty() {
                return Err(errs);
            }
            keep = Some(res.shipped.into_iter().collect::<BTreeSet<_>>());
        }
        let mut nodes: Vec<MatrixNode> = l.tree.nodes.keys()
            .filter(|id| keep.as_ref().is_none_or(|k| k.contains(*id)))
            .map(|id| MatrixNode { node: id.clone(), cells: BTreeMap::new() })
            .collect();
        let mut targets = Vec::new();
        let mut warnings = Errors::new();
        for t in &self.cfg.targets {
            targets.push(t.name.clone());
            let stored = recorded_nodes(&t.url).await;
            if stored.is_none() {
                warnings.push(model::Error::new(CODE_TARGET_DOWN, "", Default::default(),
                    format!("target {} cannot be reached", t.name), "check its URL and that the database is up"));
            }
            for n in &mut nodes {
                let cell = match &stored {
                    None => "unreachable",
                    Some(s) => match s.get(&n.node) {
                        None => "missing",
                        Some(got) if got.hash == l.tree.nodes[&n.node].hash => "same",
                        Some(_) => "differs",
                    },
                };
                n.cells.insert(t.name.clone(), cell.to_string());
            }
        }
        Ok(MatrixResult { profile: prof.into(), targets, nodes, warnings })
    }
}

async fn recorded_nodes(url: &str) -> Option<BTreeMap<String, NodeState>> {
    if url.is_empty() {
        return None;
    }
    let read = async {
        let t = postgres::open_target(url).await.ok()?;
        let r = t.read().await;
        t.close().await;
        r.ok().map(|(stored, _)| stored)
    };
    tokio::time::timeout(MATRIX_TIMEOUT, read).await.ok().flatten()
}
