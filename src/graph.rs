//! The dependency graph: ordering and waves (selection is in select.rs).
//! Used by both the compiler and the executor; depends on nothing else.

use std::collections::{BTreeMap, HashMap};

/// Topological sort (dependencies first) with cycle detection. Output order is
/// deterministic: among independent nodes, alphabetical.
pub fn topo_sort(deps: &BTreeMap<&str, Vec<&str>>) -> Result<Vec<String>, String> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Visiting,
        Done,
    }
    fn visit<'a>(
        n: &'a str,
        deps: &BTreeMap<&'a str, Vec<&'a str>>,
        marks: &mut HashMap<&'a str, Mark>,
        path: &mut Vec<&'a str>,
        out: &mut Vec<String>,
    ) -> Result<(), String> {
        match marks.get(n) {
            Some(Mark::Done) => return Ok(()),
            Some(Mark::Visiting) => {
                let start = path.iter().position(|p| *p == n).unwrap();
                let mut cycle: Vec<&str> = path[start..].to_vec();
                cycle.push(n);
                return Err(format!("dependency cycle detected: {}", cycle.join(" -> ")));
            }
            None => {}
        }
        marks.insert(n, Mark::Visiting);
        path.push(n);
        let mut ds = deps.get(n).cloned().unwrap_or_default();
        ds.sort();
        for d in ds {
            visit(d, deps, marks, path, out)?;
        }
        path.pop();
        marks.insert(n, Mark::Done);
        out.push(n.to_string());
        Ok(())
    }
    let mut marks = HashMap::new();
    let mut out = vec![];
    for n in deps.keys() {
        visit(n, deps, &mut marks, &mut vec![], &mut out)?;
    }
    Ok(out)
}

/// Groups an execution order into waves: the nodes of a wave depend only on
/// nodes of earlier waves (or on nodes outside `order`), so they can run in
/// parallel.
pub fn waves(order: &[String], deps: &BTreeMap<&str, Vec<&str>>) -> Vec<Vec<String>> {
    let mut level: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<Vec<String>> = vec![];
    for n in order {
        let l = deps
            .get(n.as_str())
            .into_iter()
            .flatten()
            .filter_map(|d| level.get(d))
            .map(|l| l + 1)
            .max()
            .unwrap_or(0);
        level.insert(n, l);
        if out.len() <= l {
            out.resize(l + 1, vec![]);
        }
        out[l].push(n.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph<'a>(edges: &[(&'a str, &[&'a str])]) -> BTreeMap<&'a str, Vec<&'a str>> {
        edges.iter().map(|(n, d)| (*n, d.to_vec())).collect()
    }

    #[test]
    fn waves_group_independent_nodes() {
        let g = graph(&[("a", &[]), ("b", &["a"]), ("c", &[]), ("d", &["b", "c"])]);
        let order = topo_sort(&g).unwrap();
        assert_eq!(
            waves(&order, &g),
            vec![vec!["a", "c"], vec!["b"], vec!["d"]]
        );
    }
}
