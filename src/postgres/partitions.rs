
use super::Catalog;
use crate::model::{self, Error, Errors, Kind, Pos, Schema};

pub const CODE_PARTITION_CHANGE: &str = "PARTITION_CHANGE_UNSUPPORTED";

pub(super) fn check_partitions(s: &Schema) -> Errors {
    let mut errs = Errors::new();
    let mut refuse = |node: &str, pos: &Pos, msg: String, fix: &str| {
        errs.push(Error::new(model::CODE_UNSUPPORTED_STMT, node, pos.clone(), msg, fix));
    };
    let partition = |id: &str| s.nodes.get(id).is_some_and(|n| !n.partition_of.is_empty());
    for (id, n) in &s.nodes {
        if partition(&n.parent) && n.kind != Kind::Column {
            refuse(id, &n.pos, format!("a {} on a partition is not supported", n.kind.as_str()), "declare it on the partitioned table");
        } else if n.online && s.nodes.get(&n.parent).is_some_and(|p| p.partitioned) {
            refuse(id, &n.pos, "an index on a partitioned table cannot be built online".into(), "remove @rizome:online");
        }
    }
    for g in &s.grants {
        for id in g.grant.iter().flat_map(|g| &g.targets).filter(|id| partition(id)) {
            refuse(id, &g.pos, "privileges and row level security on a partition are not supported".into(), "set them on the partitioned table");
        }
    }
    errs
}

pub(super) fn partition_changes(from: &Catalog, to: &Catalog) -> Errors {
    let mut errs = Errors::new();
    let mut refuse = |id: &str, msg: &str, fix: &str| {
        errs.push(Error { code: CODE_PARTITION_CHANGE.into(), node: id.into(), msg: msg.into(), fix: fix.into(), ..Default::default() });
    };
    let mut existing = std::collections::BTreeMap::new();
    for (id, f) in &from.tables {
        let Some(t) = to.tables.get(id) else {
            if !f.parent.is_empty() && to.tables.contains_key(&f.parent) {
                refuse(id, "removing a partition while its table stays is not planned", "detach or drop it by hand, then rizome pull");
            }
            continue;
        };
        if f.partition_by != t.partition_by || f.parent != t.parent || f.bound != t.bound {
            refuse(id, "changing the partitioning of an existing table is not planned", "create a new table and move the rows");
        }
        existing.insert(id.as_str(), !f.partition_by.is_empty());
    }
    let indexes = to.indexes.values().map(|ix| (ix.id.as_str(), ix.table.as_str()));
    let constraints = to.tables.iter().flat_map(|(id, t)| t.constraints.iter().map(move |k| (k.id.as_str(), id.as_str())));
    for (id, table) in indexes.chain(constraints) {
        let (old, new) = (from.graph.nodes.get(id), to.graph.nodes.get(id));
        if existing.get(table) == Some(&true) && old.is_none_or(|o| new.is_none_or(|n| o.def != n.def)) {
            refuse(id, "adding or changing an index or constraint of an existing partitioned table is not planned",
                "partitions made at run time would be left without it; make the change by hand, then rizome pull");
        }
    }
    errs.sort_by(|a, b| a.node.cmp(&b.node));
    errs
}

#[cfg(test)]
mod tests {
    use super::super::{Index, Table};
    use super::*;
    use crate::graph;

    fn table(id: &str, by: &str, parent: &str, bound: &str) -> Table {
        Table { id: id.into(), partition_by: by.into(), parent: parent.into(), bound: bound.into(), ..Default::default() }
    }

    fn catalog(by: &str, tables: &[Table]) -> Catalog {
        let mut c = Catalog::default();
        for t in [table("table:public.p", by, "", "")].iter().chain(tables) {
            c.tables.insert(t.id.clone(), t.clone());
        }
        c
    }

    fn nodes(from: &Catalog, to: &Catalog) -> Vec<String> {
        partition_changes(from, to).into_iter().map(|e| e.node).collect()
    }

    #[test]
    fn changes() {
        let part = [table("table:public.c", "", "table:public.p", "DEFAULT")];
        let (plain, list) = (catalog("", &[]), catalog("LIST (a)", &[]));
        assert!(nodes(&list, &catalog("LIST (a)", &part)).is_empty(), "adding a partition");
        assert_eq!(nodes(&catalog("LIST (a)", &part), &list), ["table:public.c"], "removing a partition");
        assert_eq!(nodes(&plain, &list), ["table:public.p"], "partitioning a plain table");
        let mut indexed = catalog("LIST (a)", &[]);
        indexed.indexes.insert("index:public.i".into(), Index { id: "index:public.i".into(), table: "table:public.p".into(), ..Default::default() });
        indexed.graph.add(graph::Node { id: "index:public.i".into(), kind: Kind::Index, def: "{}".into(), iface: "{}".into(), src: None });
        assert_eq!(nodes(&list, &indexed), ["index:public.i"], "new index on a partitioned table");
    }
}
