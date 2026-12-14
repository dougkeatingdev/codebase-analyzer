use anyhow::{Result, bail};
use rustworkx_core::{
    centrality::betweenness_centrality,
    connectivity::stoer_wagner_min_cut,
    petgraph::{graph::UnGraph, visit::EdgeRef},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const OUTPUT_CAP: usize = 500;
const EXPENSIVE_CAP: usize = 2_000;

/// Deterministic, non-recursive Kosaraju SCC decomposition. Invalid edges are ignored.
pub fn components(n: usize, edges: &[(usize, usize)]) -> Vec<Vec<usize>> {
    let mut out = vec![Vec::new(); n];
    let mut rev = vec![Vec::new(); n];
    for &(u, v) in edges {
        if u < n && v < n {
            out[u].push(v);
            rev[v].push(u);
        }
    }
    for a in out.iter_mut().chain(rev.iter_mut()) {
        a.sort_unstable();
        a.dedup();
    }
    let mut seen = vec![false; n];
    let mut order = Vec::with_capacity(n);
    for root in 0..n {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        let mut stack = vec![(root, 0usize)];
        while let Some((u, i)) = stack.last_mut() {
            if *i < out[*u].len() {
                let v = out[*u][*i];
                *i += 1;
                if !seen[v] {
                    seen[v] = true;
                    stack.push((v, 0));
                }
            } else {
                let (v, _) = stack.pop().unwrap();
                order.push(v);
            }
        }
    }
    seen.fill(false);
    let mut result = Vec::new();
    for &root in order.iter().rev() {
        if seen[root] {
            continue;
        }
        let mut comp = Vec::new();
        let mut stack = vec![root];
        seen[root] = true;
        while let Some(u) = stack.pop() {
            comp.push(u);
            for &v in &rev[u] {
                if !seen[v] {
                    seen[v] = true;
                    stack.push(v);
                }
            }
        }
        comp.sort_unstable();
        result.push(comp);
    }
    result.sort_by_key(|c| c[0]);
    result
}

fn graph(n: usize, edges: &[(usize, usize)]) -> UnGraph<usize, u32> {
    let mut g = UnGraph::default();
    for i in 0..n {
        g.add_node(i);
    }
    let mut pairs = BTreeSet::new();
    for &(u, v) in edges {
        if u < n && v < n && u != v {
            pairs.insert((u.min(v), u.max(v)));
        }
    }
    for (u, v) in pairs {
        g.add_edge(
            rustworkx_core::petgraph::graph::NodeIndex::new(u),
            rustworkx_core::petgraph::graph::NodeIndex::new(v),
            1,
        );
    }
    g
}

/// Brandes accumulation from evenly spaced sources for large graphs. Store
/// path counts in log space to avoid overflow on long chains of diamonds.
fn sampled_between(g: &UnGraph<usize, u32>, samples: usize) -> Vec<f64> {
    let n = g.node_count();
    let mut scores = vec![0.; n];
    for sample in 0..samples {
        let root = (2 * sample + 1) * n / (2 * samples);
        let mut distance = vec![usize::MAX; n];
        let mut log_paths = vec![f64::NEG_INFINITY; n];
        let mut order = vec![root];
        distance[root] = 0;
        log_paths[root] = 0.;
        let mut cursor = 0;
        while cursor < order.len() {
            let v = order[cursor];
            cursor += 1;
            for w in g
                .neighbors(rustworkx_core::petgraph::graph::NodeIndex::new(v))
                .map(|i| i.index())
            {
                if distance[w] == usize::MAX {
                    distance[w] = distance[v] + 1;
                    order.push(w);
                }
                if distance[w] == distance[v] + 1 {
                    let (x, y) = (log_paths[w], log_paths[v]);
                    log_paths[w] = x.max(y) + (-(x - y).abs()).exp().ln_1p();
                }
            }
        }
        let mut dependency = vec![0.; n];
        for &w in order.iter().rev() {
            if w == root {
                continue;
            }
            scores[w] += dependency[w];
            for v in g
                .neighbors(rustworkx_core::petgraph::graph::NodeIndex::new(w))
                .map(|i| i.index())
            {
                if distance[v] + 1 == distance[w] {
                    dependency[v] += (log_paths[v] - log_paths[w]).exp() * (1. + dependency[w]);
                }
            }
        }
    }
    let scale = n as f64 / samples as f64 / (n - 1) as f64 / (n - 2) as f64;
    for score in &mut scores {
        *score *= scale
    }
    scores
}

/// Analyze a directed dependency edge list. SCCs and dominators retain edge
/// direction. Leiden, centrality, minimum cut, similarity, and link prediction
/// use a simple undirected projection (duplicate edges collapsed; self-loops
/// dropped). Leiden alone aggregates duplicate links into positive weights.
/// Large result arrays and dominator chains are truncated to `OUTPUT_CAP`.
pub fn analyze(
    method: &str,
    keys: &[String],
    edges: &[(usize, usize)],
    anchor: Option<usize>,
    limit: usize,
) -> Result<Value> {
    let n = keys.len();
    let lim = limit.min(OUTPUT_CAP);
    if edges.iter().any(|&(u, v)| u >= n || v >= n) {
        bail!("edge endpoint outside key range 0..{n}");
    }
    let key = |i: usize| keys.get(i).cloned().unwrap_or_else(|| i.to_string());
    match method {
        "cycles" => {
            let cs = components(n, edges);
            let mut cid = vec![0; n];
            for (i, c) in cs.iter().enumerate() {
                for &v in c {
                    cid[v] = i;
                }
            }
            let mut ce = BTreeSet::new();
            for &(u, v) in edges {
                if cid[u] != cid[v] {
                    ce.insert((cid[u], cid[v]));
                }
            }
            let self_loops: BTreeSet<_> = edges
                .iter()
                .filter_map(|&(u, v)| (u == v).then_some(u))
                .collect();
            let recursive: Vec<_> = cs
                .iter()
                .filter(|c| c.len() > 1 || self_loops.contains(&c[0]))
                .collect();
            Ok(
                json!({"method":method,"component_count":cs.len(),"recursive_component_count":recursive.len(),"largest_component":cs.iter().map(Vec::len).max().unwrap_or(0),"condensation_edges":ce.len(),"components":recursive.iter().take(lim).map(|c|c.iter().take(OUTPUT_CAP).map(|&i|key(i)).collect::<Vec<_>>()).collect::<Vec<_>>(),"truncated":recursive.len()>lim || recursive.iter().any(|c|c.len()>OUTPUT_CAP)}),
            )
        }
        "dominators" => {
            let Some(root) = anchor.filter(|&x| x < n) else {
                bail!("dominators requires a valid anchor node");
            };
            let mut dg = rustworkx_core::petgraph::graph::DiGraph::<usize, ()>::new();
            for i in 0..n {
                dg.add_node(i);
            }
            let mut unique = BTreeSet::new();
            for &(u, v) in edges {
                if unique.insert((u, v)) {
                    dg.add_edge(
                        rustworkx_core::petgraph::graph::NodeIndex::new(u),
                        rustworkx_core::petgraph::graph::NodeIndex::new(v),
                        (),
                    );
                }
            }
            let doms = rustworkx_core::petgraph::algo::dominators::simple_fast(
                &dg,
                rustworkx_core::petgraph::graph::NodeIndex::new(root),
            );
            let mut ids: Vec<_> = (0..n)
                .filter(|&i| {
                    i == root
                        || doms
                            .immediate_dominator(rustworkx_core::petgraph::graph::NodeIndex::new(i))
                            .is_some()
                })
                .collect();
            let total = ids.len();
            ids.truncate(lim);
            let rows: Vec<_> = ids.into_iter().map(|i| {
                let mut chain = vec![i]; let mut cur = rustworkx_core::petgraph::graph::NodeIndex::new(i);
                while let Some(parent) = doms.immediate_dominator(cur) { chain.push(parent.index()); cur = parent; if chain.len() >= OUTPUT_CAP { break; } }
                let truncated = chain.len() == OUTPUT_CAP && chain.last() != Some(&root);
                json!({"node":key(i),"dominators":chain.iter().map(|&x|key(x)).collect::<Vec<_>>(),"truncated":truncated})
            }).collect();
            Ok(
                json!({"method":method,"anchor":key(root),"reachable_count":total,"dominators":rows,"truncated":total>lim}),
            )
        }
        "communities" => {
            if n > 100_000 || edges.len() > 500_000 {
                return Ok(
                    json!({"method":method,"partial":true,"limit":"Leiden capped at 100000 nodes and 500000 edges"}),
                );
            }
            let mut b = leiden_rs::GraphDataBuilder::new(n);
            let mut und = BTreeMap::<(usize, usize), f64>::new();
            for &(u, v) in edges {
                if u != v {
                    *und.entry((u.min(v), u.max(v))).or_default() += 1.0;
                }
            }
            for ((u, v), w) in und {
                b.add_edge(u, v, w)?;
            }
            let gd = b.build()?;
            let mut runs = Vec::new();
            for resolution in [0.5, 1.0, 2.0] {
                let conf = leiden_rs::LeidenConfig {
                    resolution,
                    seed: Some(42),
                    max_iterations: 30,
                    ..Default::default()
                };
                let part = leiden_rs::Leiden::new(conf).run(&gd)?.partition;
                let mut groups = BTreeMap::<usize, Vec<usize>>::new();
                for i in 0..n {
                    groups.entry(part.community_of(i)).or_default().push(i)
                }
                let mut groups: Vec<_> = groups.into_values().collect();
                groups.sort_by_key(|c| c[0]);
                let total = groups.len();
                runs.push(json!({"resolution":resolution,"community_count":total,"communities":groups.iter().take(lim).map(|c|c.iter().take(OUTPUT_CAP).map(|&i|key(i)).collect::<Vec<_>>()).collect::<Vec<_>>(),"truncated":total>lim || groups.iter().any(|c|c.len()>OUTPUT_CAP)}));
            }
            Ok(json!({"method":method,"algorithm":"Leiden","runs":runs}))
        }
        "centrality" => {
            if n > 100_000 || edges.len() > 500_000 {
                return Ok(
                    json!({"method":method,"partial":true,"limit":"centrality capped at 100000 nodes and 500000 edges"}),
                );
            }
            let g = graph(n, edges);
            let mut pr = vec![if n == 0 { 0.0 } else { 1.0 / n as f64 }; n];
            let mut deg = vec![0usize; n];
            for e in g.edge_references() {
                deg[e.source().index()] += 1;
                deg[e.target().index()] += 1;
            }
            let mut iterations = 0;
            for _ in 0..100 {
                iterations += 1;
                let mut next = vec![0.15 / n.max(1) as f64; n];
                let dangling: f64 = (0..n).filter(|&i| deg[i] == 0).map(|i| pr[i]).sum();
                for x in &mut next {
                    *x += 0.85 * dangling / n.max(1) as f64;
                }
                for e in g.edge_references() {
                    let (u, v) = (e.source().index(), e.target().index());
                    if deg[u] > 0 {
                        next[v] += 0.85 * pr[u] / deg[u] as f64
                    }
                    if deg[v] > 0 {
                        next[u] += 0.85 * pr[v] / deg[v] as f64
                    }
                }
                let delta: f64 = next.iter().zip(&pr).map(|(a, b)| (a - b).abs()).sum();
                pr = next;
                if delta < 1e-12 {
                    break;
                }
            }
            let sampled = n > EXPENSIVE_CAP || g.edge_count() > 100_000;
            let bc: Vec<f64> = if sampled {
                sampled_between(&g, 32)
            } else {
                betweenness_centrality(&g, false, true, usize::MAX)
                    .into_iter()
                    .map(|v| v.unwrap_or(0.))
                    .collect()
            };
            let mut rows: Vec<_> = (0..n).map(|i| (i, pr[i], bc[i])).collect();
            rows.sort_by(|a, b| b.1.total_cmp(&a.1));
            let pagerank: Vec<_> = rows
                .iter()
                .take(lim)
                .map(|&(i, p, _)| json!({"node":key(i),"score":p}))
                .collect();
            rows.sort_by(|a, b| b.2.total_cmp(&a.2));
            let between: Vec<_> = rows
                .iter()
                .take(lim)
                .map(|&(i, _, s)| json!({"node":key(i),"score":s}))
                .collect();
            Ok(
                json!({"method":method,"pagerank":pagerank,"betweenness":between,"truncated":n>lim,"pagerank_iterations":iterations,"sampled":sampled,"betweenness_sources":if sampled{32}else{n}}),
            )
        }
        "min_cut" => {
            if n > EXPENSIVE_CAP {
                return Ok(
                    json!({"method":method,"partial":true,"limit":"Stoer-Wagner capped at 2000 nodes"}),
                );
            }
            let g = graph(n, edges);
            let cut = if n < 2 {
                None
            } else {
                stoer_wagner_min_cut(&g, |e| Ok::<u32, std::convert::Infallible>(*e.weight()))
                    .map_err(|_| anyhow::anyhow!("Stoer-Wagner failed"))?
            };
            Ok(match cut {
                Some((weight, side)) => {
                    json!({"method":method,"weight":weight,"side":side.iter().take(lim).map(|i|key(i.index())).collect::<Vec<_>>(),"side_size":side.len(),"truncated":side.len()>lim})
                }
                None => json!({"method":method,"weight":null,"side":[]}),
            })
        }
        "similarity" | "links" => {
            if n > 100_000 || edges.len() > 500_000 {
                return Ok(
                    json!({"method":method,"partial":true,"limit":"structural comparison capped at 100000 nodes and 500000 edges"}),
                );
            }
            let Some(a) = anchor.filter(|&x| x < n) else {
                bail!("{method} requires a valid anchor node")
            };
            let mut adj = vec![BTreeSet::new(); n];
            for &(u, v) in edges {
                if u != v {
                    adj[u].insert(v);
                    adj[v].insert(u);
                }
            }
            // Count each shared neighbor once and avoid all-pairs intersections.
            let mut counts = BTreeMap::new();
            for &u in &adj[a] {
                for &v in &adj[u] {
                    if v != a && (method == "similarity" || !adj[a].contains(&v)) {
                        *counts.entry(v).or_insert(0usize) += 1;
                    }
                }
            }
            if method == "similarity" {
                let mut rows = Vec::new();
                for (v, inter) in counts {
                    let union = adj[a].len() + adj[v].len() - inter;
                    rows.push((v, inter as f64 / union as f64, inter));
                }
                rows.sort_by(|x, y| y.1.total_cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
                let total = rows.len();
                Ok(
                    json!({"method":method,"anchor":key(a),"matches":rows.iter().take(lim).map(|&(v,s,c)|json!({"node":key(v),"jaccard":s,"common_neighbors":c})).collect::<Vec<_>>(),"candidate_count":total,"truncated":total>lim}),
                )
            } else {
                let mut items: Vec<_> = counts.into_iter().collect();
                items.sort_by(|x, y| y.1.cmp(&x.1).then_with(|| x.0.cmp(&y.0)));
                let total = items.len();
                Ok(
                    json!({"method":method,"anchor":key(a),"predictions":items.iter().take(lim).map(|&(v,c)|json!({"node":key(v),"common_neighbors":c})).collect::<Vec<_>>(),"candidate_count":total,"truncated":total>lim}),
                )
            }
        }
        _ => bail!("unknown analytics method '{method}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_source_sample_agrees_with_rustworkx() {
        let g = graph(6, &[(0, 1), (1, 2), (1, 3), (2, 4), (3, 4), (4, 5)]);
        let exact = betweenness_centrality(&g, false, true, usize::MAX);
        for (a, b) in sampled_between(&g, 6).into_iter().zip(exact) {
            assert!((a - b.unwrap()).abs() < 1e-10);
        }
    }
    #[test]
    fn scc_is_deterministic_and_stack_safe() {
        let mut e = vec![(0, 1), (1, 0), (1, 2), (2, 3), (3, 2)];
        e.extend((4..50_001).map(|i| (i - 1, i)));
        let c = components(50_001, &e);
        assert_eq!(c.len(), 49_999);
        assert_eq!(c[0], vec![0, 1]);
        assert_eq!(c[1], vec![2, 3]);
        assert_eq!(c.last().unwrap(), &vec![50_000]);
    }
    #[test]
    fn cycles_and_self_loop() {
        let x = analyze(
            "cycles",
            &["a".into(), "b".into()],
            &[(0, 0), (0, 1), (1, 0)],
            None,
            10,
        )
        .unwrap();
        assert_eq!(x["recursive_component_count"], 1);
    }
    #[test]
    fn anchored_similarity() {
        let x = analyze(
            "similarity",
            &["a".into(), "b".into(), "c".into()],
            &[(0, 1), (0, 2), (1, 2)],
            Some(0),
            10,
        )
        .unwrap();
        assert_eq!(x["matches"][0]["node"], "b");
    }

    #[test]
    fn cycles_output_is_bounded_for_huge_scc_and_disconnected_graph() {
        let n = 50_001;
        let mut cycle: Vec<_> = (0..n - 1).map(|i| (i, i + 1)).collect();
        cycle.push((n - 1, 0));
        let keys: Vec<_> = (0..n).map(|i| format!("n{i}")).collect();
        let cyc = analyze("cycles", &keys, &cycle, None, 8).unwrap();
        assert_eq!(cyc["largest_component"], n);
        assert_eq!(cyc["components"][0].as_array().unwrap().len(), OUTPUT_CAP);
        assert_eq!(cyc["truncated"], true);

        let disconnected = analyze("cycles", &keys, &[], None, usize::MAX).unwrap();
        assert_eq!(disconnected["component_count"], n);
        assert_eq!(disconnected["components"].as_array().unwrap().len(), 0);
        assert_eq!(disconnected["truncated"], false);
    }

    #[test]
    fn large_dominator_request_uses_native_algorithm_without_fixed_point_cap() {
        let keys: Vec<_> = (0..EXPENSIVE_CAP + 1).map(|i| i.to_string()).collect();
        let result = analyze("dominators", &keys, &[], Some(0), 10).unwrap();
        assert_eq!(result["reachable_count"], 1);
        assert_eq!(result["dominators"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn communities_are_repeatable() {
        let keys: Vec<_> = (0..6).map(|i| i.to_string()).collect();
        let edges = [(0, 1), (1, 2), (0, 2), (3, 4), (4, 5), (3, 5), (2, 3)];
        let a = analyze("communities", &keys, &edges, None, 20).unwrap();
        let b = analyze("communities", &keys, &edges, None, 20).unwrap();
        assert_eq!(a, b);
    }
}
