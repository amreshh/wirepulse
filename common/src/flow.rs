//! Which flows a page wants: the filter and the map selection, checked the
//! same way by the server (to choose what to send) and by the page (to
//! choose what to keep).

use crate::filter::{EndpointRef, Filter, FlowRef};
use crate::{EndpointsView, FlowEvent, Verdict};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Per-endpoint data the filters need, keyed by map id (`namespace/pod`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EpIndex {
    pub labels: HashMap<String, Vec<String>>,
    pub identity: HashMap<String, u32>,
}

impl EpIndex {
    pub fn new(v: &EndpointsView) -> Self {
        let mut ix = Self::default();
        for e in &v.endpoints {
            ix.labels.insert(e.id.clone(), e.labels.clone());
            ix.identity.insert(e.id.clone(), e.identity as u32);
            // Flows without the pod name it by namespace and identity;
            // pods with one identity share its labels.
            let by_identity = format!("{}/identity:{}", e.namespace, e.identity);
            ix.identity.entry(by_identity.clone()).or_insert(e.identity as u32);
            ix.labels.entry(by_identity).or_insert_with(|| e.labels.clone());
        }
        for (id, l) in &v.pod_labels {
            ix.labels.insert(id.clone(), l.clone());
        }
        ix
    }

    /// Labels for an id; reserved entities get their `reserved:` label.
    /// Borrowed when known: filters ask for every flow they check.
    pub fn labels_for(&self, id: &str) -> Cow<'_, [String]> {
        if let Some(l) = self.labels.get(id) {
            return Cow::Borrowed(l);
        }
        Cow::Owned(id.strip_prefix("reserved:").map(|e| vec![format!("reserved:{e}")]).unwrap_or_default())
    }
}

/// Narrows flows to part of the map: a selected node's pods, or one
/// connection (`ids` -> `peer`, either direction).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Scope {
    /// Which node, connection or policy this is. The same key with other
    /// pods means the map changed, not the selection.
    pub key: String,
    pub label: String,
    pub ids: HashSet<String>,
    pub peer: Option<(String, HashSet<String>)>,
}

impl Scope {
    pub fn contains(&self, f: &FlowEvent) -> bool {
        match &self.peer {
            Some((_, peer)) => {
                (self.ids.contains(&f.source) && peer.contains(&f.destination))
                    || (peer.contains(&f.source) && self.ids.contains(&f.destination))
            }
            None => self.ids.contains(&f.source) || self.ids.contains(&f.destination),
        }
    }
}

/// Evaluates the filter against one flow.
pub fn flow_matches(filter: &Filter, ix: &EpIndex, f: &FlowEvent) -> bool {
    if filter.is_empty() {
        return true;
    }
    let (src_l, dst_l) = (ix.labels_for(&f.source), ix.labels_for(&f.destination));
    let r = FlowRef {
        src: EndpointRef {
            id: &f.source,
            workload: &f.src_workload,
            ip: &f.src_ip,
            identity: f.src_identity,
            labels: &src_l,
            dns: "",
        },
        dst: EndpointRef {
            id: &f.destination,
            workload: &f.dst_workload,
            ip: &f.dst_ip,
            identity: f.dst_identity,
            labels: &dst_l,
            dns: &f.dst_dns,
        },
        ports: vec![(f.protocol.as_str(), f.dst_port)],
        forwarded: f.verdict == Verdict::Forwarded,
        dropped: matches!(f.verdict, Verdict::Dropped | Verdict::Error),
        verdict: f.verdict.as_str(),
        node: &f.node,
        policies: &f.policies,
        l7: &f.l7,
    };
    filter.matches_flow(&r)
}

/// The biggest message the server takes from a page.
pub const MAX_CLIENT_MESSAGE: usize = 1024 * 1024;

/// What a page sends over the WebSocket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum ClientMsg {
    Watch(Watch),
}

/// The flows a page is looking for. The server sends these first, before it
/// fills up with a sample of the rest, and answers a new filter or selection
/// with the matching flows it still has ([`crate::ServerMsg::Older`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Watch {
    /// The filter as typed.
    pub filter: String,
    /// The selection on the map.
    pub scope: Option<Scope>,
    /// How many flows of a kind the page keeps.
    pub keep: usize,
}

/// Flows the server didn't send to a page, since the last such message. Sent
/// only when there were any.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Skipped {
    /// Of all flows.
    pub total: u64,
    /// Of the flows that pass the page's filter (`None`: it has none).
    pub matching: Option<u64>,
    /// Of those also in its selection on the map (`None`: it has none).
    pub scoped: Option<u64>,
    /// Flows that came too fast to be looked at, on top of the above: some
    /// may have matched.
    pub unchecked: u64,
    /// Events Hubble itself lost before they reached the server.
    pub lost: u64,
}

impl Skipped {
    pub fn is_empty(&self) -> bool {
        *self == Self { matching: self.matching.and(Some(0)), scoped: self.scoped.and(Some(0)), ..Self::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EndpointInfo;

    fn flow(src: &str, dst: &str) -> FlowEvent {
        FlowEvent { source: src.into(), destination: dst.into(), ..Default::default() }
    }

    #[test]
    fn index_from_endpoints() {
        let ix = EpIndex::new(&EndpointsView {
            endpoints: vec![EndpointInfo {
                id: "shop/web-1".into(),
                namespace: "shop".into(),
                identity: 777,
                labels: vec!["k8s:app=web".into()],
                ..Default::default()
            }],
            pod_labels: [("kube-system/proxy".to_string(), vec!["k8s:app=proxy".to_string()])].into(),
            ..Default::default()
        });
        let m = |filter: &str, src: &str| flow_matches(&Filter::parse(filter), &ix, &flow(src, "reserved:world"));
        assert!(m("label=app=web", "shop/web-1"));
        assert!(m("label=app=web", "shop/identity:777"), "a flow without the pod has its identity's labels");
        assert!(m("label=app=proxy", "kube-system/proxy"));
        assert!(m("label=reserved:world", "shop/web-1"));
        assert!(!m("label=app=db", "shop/web-1"));
        assert!(m("", "anything"));
    }

    #[test]
    fn scope_is_a_node_or_a_connection() {
        let set = |id: &str| HashSet::from([id.to_string()]);
        let mut s = Scope { key: "k".into(), label: "a".into(), ids: set("ns/a"), peer: None };
        assert!(s.contains(&flow("ns/a", "ns/c")) && s.contains(&flow("ns/c", "ns/a")));
        assert!(!s.contains(&flow("ns/b", "ns/c")));
        s.peer = Some(("b".into(), set("ns/b")));
        assert!(s.contains(&flow("ns/a", "ns/b")) && s.contains(&flow("ns/b", "ns/a")));
        assert!(!s.contains(&flow("ns/a", "ns/c")));
    }

    #[test]
    fn nothing_skipped() {
        assert!(Skipped::default().is_empty());
        assert!(Skipped { matching: Some(0), ..Default::default() }.is_empty());
        assert!(!Skipped { scoped: Some(1), ..Default::default() }.is_empty());
        assert!(!Skipped { lost: 1, ..Default::default() }.is_empty());
    }
}
