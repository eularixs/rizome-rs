//! rizome feature: the nodes carrying a feature label.

use super::*;
use crate::model::Kind;

pub const CODE_UNKNOWN_FEATURE: &str = "UNKNOWN_FEATURE";

/// One node carrying a feature label.
#[derive(Clone, Debug, Serialize)]
pub struct FeatureNode {
    pub node: String,
    pub kind: Kind,
    pub file: String,
}

/// rizome feature.
#[derive(Clone, Debug, Serialize)]
pub struct FeatureResult {
    pub feature: String,
    pub nodes: Vec<FeatureNode>,
}

impl Project {
    /// Lists the nodes whose effective feature label is label.
    pub async fn feature(&self, label: &str) -> Result<FeatureResult, Errors> {
        let l = self.load(self.working_tree()).await?;
        let mut known = BTreeSet::new();
        let mut nodes = Vec::new();
        for (id, n) in &l.tree.nodes {
            if n.feature.is_empty() {
                continue;
            }
            known.insert(n.feature.as_str());
            if n.feature == label {
                nodes.push(FeatureNode { node: id.clone(), kind: n.kind, file: n.pos.file.clone() });
            }
        }
        if nodes.is_empty() {
            let fix = if known.is_empty() {
                format!("add -- @rizome:feature {label} above a CREATE statement")
            } else {
                format!("use one of: {}", known.into_iter().collect::<Vec<_>>().join(", "))
            };
            return Err(fail(CODE_UNKNOWN_FEATURE, format!("no node has feature {label}"), fix));
        }
        Ok(FeatureResult { feature: label.into(), nodes })
    }
}
