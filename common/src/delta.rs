//! What changed between two graphs: a big cluster's graph takes megabytes,
//! and most of it is the same two seconds later.
//!
//! Both sides apply the same deltas to the same graph, so they also have its
//! edges in the same order, and a delta can name an edge by its place. The
//! names of its ends are most of an edge.

use crate::{Edge, Graph, Node};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Turns one graph into the next (see [`Graph::diff`] and [`Graph::apply`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GraphDelta {
    /// New nodes, and those that changed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<Node>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gone_nodes: Vec<String>,
    /// Edges with new numbers only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub traffic: Vec<Traffic>,
    /// New edges, and those that changed in something else.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<Edge>,
    /// Places in the graph this is applied to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gone_edges: Vec<u32>,
    /// How much longer every other edge has been idle.
    pub aged_secs: u32,
    pub generated_at_ms: u64,
}

/// An edge's place in the graph the delta is applied to, and its new
/// `flows_per_sec`, `drops_per_sec`, `total_flows`, `total_drops` and
/// `idle_secs`. In JSON it's an array.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Traffic(pub u32, pub f32, pub f32, pub u64, pub u64, pub u32);

impl Traffic {
    fn of(at: u32, e: &Edge) -> Self {
        Self(at, e.flows_per_sec, e.drops_per_sec, e.total_flows, e.total_drops, e.idle_secs)
    }

    fn set(&self, e: &mut Edge) {
        (e.flows_per_sec, e.drops_per_sec) = (self.1, self.2);
        (e.total_flows, e.total_drops, e.idle_secs) = (self.3, self.4, self.5);
    }
}

fn key(e: &Edge) -> (&str, &str) {
    (&e.source, &e.target)
}

/// Whether `new` is `old`, `aged` seconds later. Ages are whole seconds, so
/// they can be one off.
fn only_aged(old: &Edge, new: &Edge, aged: u32) -> bool {
    old.idle_secs.saturating_add(aged).abs_diff(new.idle_secs) <= 1
        && Traffic { 5: 0, ..Traffic::of(0, old) } == Traffic { 5: 0, ..Traffic::of(0, new) }
}

impl Graph {
    /// What turns this graph into `new`.
    pub fn diff(&self, new: &Graph) -> GraphDelta {
        let aged_secs = (new.generated_at_ms.saturating_sub(self.generated_at_ms) + 500) / 1000;
        let aged_secs = u32::try_from(aged_secs).unwrap_or(u32::MAX);

        let mut old_nodes: HashMap<&str, &Node> = self.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let nodes = new.nodes.iter().filter(|n| old_nodes.remove(n.id.as_str()) != Some(*n)).cloned().collect();
        let mut old_edges: HashMap<_, (u32, &Edge)> = (0..).zip(&self.edges).map(|(i, e)| (key(e), (i, e))).collect();
        let (mut traffic, mut edges) = (Vec::new(), Vec::new());
        for e in &new.edges {
            match old_edges.remove(&key(e)) {
                Some((at, old))
                    if (&old.ports, &old.src_labels, &old.dst_labels) == (&e.ports, &e.src_labels, &e.dst_labels) =>
                {
                    if !only_aged(old, e, aged_secs) {
                        traffic.push(Traffic::of(at, e));
                    }
                }
                _ => edges.push(e.clone()),
            }
        }
        GraphDelta {
            nodes,
            gone_nodes: old_nodes.into_keys().map(String::from).collect(),
            traffic,
            edges,
            gone_edges: old_edges.into_values().map(|(i, _)| i).collect(),
            aged_secs,
            generated_at_ms: new.generated_at_ms,
        }
    }

    pub fn apply(&mut self, d: GraphDelta) {
        self.generated_at_ms = d.generated_at_ms;

        if !d.gone_nodes.is_empty() {
            let gone: HashSet<&str> = d.gone_nodes.iter().map(String::as_str).collect();
            self.nodes.retain(|n| !gone.contains(n.id.as_str()));
        }
        if !d.nodes.is_empty() {
            let at: HashMap<String, usize> = self.nodes.iter().enumerate().map(|(i, n)| (n.id.clone(), i)).collect();
            for n in d.nodes {
                match at.get(&n.id) {
                    Some(&i) => self.nodes[i] = n,
                    None => self.nodes.push(n),
                }
            }
        }

        for e in &mut self.edges {
            e.idle_secs = e.idle_secs.saturating_add(d.aged_secs);
        }
        // By place, so before any edge moves.
        for t in &d.traffic {
            if let Some(e) = self.edges.get_mut(t.0 as usize) {
                t.set(e);
            }
        }
        if !d.gone_edges.is_empty() {
            let gone: HashSet<u32> = d.gone_edges.into_iter().collect();
            let mut at = 0..;
            self.edges.retain(|_| at.next().is_none_or(|i| !gone.contains(&i)));
        }
        let mut changed: HashMap<(String, String), Edge> =
            d.edges.into_iter().map(|e| ((e.source.clone(), e.target.clone()), e)).collect();
        if !changed.is_empty() {
            for e in &mut self.edges {
                // Looking a pair up takes owned strings: move them out and back.
                let k = (std::mem::take(&mut e.source), std::mem::take(&mut e.target));
                match changed.remove(&k) {
                    Some(new) => *e = new,
                    None => (e.source, e.target) = k,
                }
            }
            let mut new: Vec<Edge> = changed.into_values().collect();
            new.sort_by(|a, b| key(a).cmp(&key(b)));
            self.edges.extend(new);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NodeKind;

    fn node(id: &str, ip: &str) -> Node {
        Node {
            id: id.into(),
            kind: NodeKind::Pod,
            namespace: "ns".into(),
            name: id.into(),
            workload: String::new(),
            node_name: String::new(),
            ip: ip.into(),
            phase: "Running".into(),
        }
    }

    fn edge(s: &str, t: &str, total_flows: u64, idle_secs: u32) -> Edge {
        Edge { source: s.into(), target: t.into(), total_flows, idle_secs, ..Default::default() }
    }

    fn sorted(mut g: Graph) -> Graph {
        g.nodes.sort_by(|a, b| a.id.cmp(&b.id));
        g.edges.sort_by(|a, b| key(a).cmp(&key(b)));
        g
    }

    fn old() -> Graph {
        Graph {
            nodes: vec![node("a", "1"), node("b", "2"), node("c", "3")],
            edges: vec![edge("a", "b", 5, 1), edge("b", "a", 7, 100), edge("c", "a", 1, 299)],
            generated_at_ms: 10_000,
        }
    }

    #[test]
    fn a_delta_makes_the_next_graph() {
        let mut g = old();
        g.edges.push(edge("c", "b", 1, 0));
        let with_port = Edge { ports: vec!["TCP/80".into()], ..edge("c", "b", 2, 0) };
        let new = Graph {
            nodes: vec![node("d", "4"), node("a", "1"), node("b", "20")],
            edges: vec![edge("d", "a", 1, 0), edge("b", "a", 7, 102), edge("a", "b", 6, 0), with_port.clone()],
            generated_at_ms: 12_000,
        };
        let d = g.diff(&new);
        assert_eq!(d.nodes, [node("d", "4"), node("b", "20")]);
        assert_eq!(d.gone_nodes, ["c"]);
        assert_eq!(d.traffic, [Traffic(0, 0.0, 0.0, 6, 0, 0)], "not the one that only got older");
        assert_eq!(d.edges, [edge("d", "a", 1, 0), with_port]);
        assert_eq!(d.gone_edges, [2]);
        let json = serde_json::to_string(&d).unwrap();
        g.apply(serde_json::from_str(&json).unwrap());
        assert_eq!(sorted(g), sorted(new));
    }

    #[test]
    fn nothing_new_is_only_an_age() {
        let mut g = old();
        let mut new = old();
        new.generated_at_ms = 12_010;
        // Whole seconds: one is a second behind, another ahead.
        for (e, idle) in new.edges.iter_mut().zip([2, 102, 302]) {
            e.idle_secs = idle;
        }
        let d = g.diff(&new);
        assert_eq!(d, GraphDelta { aged_secs: 2, generated_at_ms: 12_010, ..Default::default() });
        g.apply(d);
        assert_eq!(g.edges.iter().map(|e| e.idle_secs).collect::<Vec<_>>(), [3, 102, 301]);
        // The error doesn't add up: past a second the edge is sent.
        new.generated_at_ms = 14_010;
        for (e, idle) in new.edges.iter_mut().zip([3, 104, 304]) {
            e.idle_secs = idle;
        }
        assert_eq!(g.diff(&new).traffic, [Traffic(0, 0.0, 0.0, 5, 0, 3)]);
    }

    #[test]
    fn from_nothing_to_everything_and_back() {
        let mut g = Graph::default();
        g.apply(g.diff(&old()));
        assert_eq!(sorted(g.clone()), sorted(old()));
        g.apply(g.diff(&Graph::default()));
        assert_eq!(g, Graph::default());
    }
}
