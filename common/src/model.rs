use crate::delta::GraphDelta;
use crate::flow::Skipped;
use serde::{Deserialize, Serialize};

/// Pseudo-namespace for `world`: everything outside the cluster.
pub const EXTERNAL_GROUP: &str = "(external)";

/// Pseudo-namespace for the endpoints that are part of the cluster but not
/// pods: its nodes, the API server, Cilium's own endpoints (`health`,
/// `ingress`), and pods nobody could name.
pub const CLUSTER_GROUP: &str = "(cluster)";

/// Id prefix of a Kubernetes node on the map: `node:<name>`. The server
/// names the node behind Cilium's `host`, `remote-node` and `kube-apiserver`
/// identities by its IP.
pub const NODE_PREFIX: &str = "node:";

pub fn node_id(name: &str) -> String {
    format!("{NODE_PREFIX}{name}")
}

/// The node name in a `node:<name>` id.
pub fn node_of(id: &str) -> Option<&str> {
    id.strip_prefix(NODE_PREFIX)
}

/// [`Node::workload`] of a Kubernetes node: its role.
pub const ROLE_NODE: &str = "node";
pub const ROLE_CONTROL_PLANE: &str = "control-plane";

/// Group a non-pod endpoint is drawn in. Cilium calls all of them reserved
/// entities, but only `world` is outside the cluster.
pub fn entity_group(id: &str) -> &'static str {
    if id == "reserved:world" {
        EXTERNAL_GROUP
    } else {
        CLUSTER_GROUP
    }
}

/// Whether a group is one of the pseudo-namespaces of non-pod endpoints.
pub fn is_entity_group(group: &str) -> bool {
    group == EXTERNAL_GROUP || group == CLUSTER_GROUP
}

/// What a non-pod endpoint is, in a few words, for the map. `kind` is its
/// [`Node::workload`] (for a node, its role).
pub fn entity_description(id: &str, kind: &str) -> &'static str {
    if is_unresolved(id) {
        return "pod not known";
    }
    if node_of(id).is_some() {
        return if kind == ROLE_CONTROL_PLANE { "control-plane node" } else { "node" };
    }
    // The rest of Cilium's node entities are addresses the server could not
    // tie to a node (one in another cluster of a mesh, say).
    match id.strip_prefix("reserved:").unwrap_or(id) {
        "world" => "outside the cluster",
        // The node that saw the flow, and its host-network pods.
        "host" => "local node",
        "remote-node" => "other nodes",
        // An API server that isn't on a node, such as a managed control plane.
        "kube-apiserver" => "control plane",
        "health" => "Cilium health checks",
        "ingress" => "Cilium ingress",
        "init" => "identity not known yet",
        "unmanaged" => "not managed by Cilium",
        _ => "Cilium entity",
    }
}

/// An endpoint Hubble reported without a pod, which the server couldn't name
/// either: `identity:N`, `<namespace>/identity:N` (in a known namespace), or
/// `unknown` when the flow had no endpoint at all.
pub fn is_unresolved(id: &str) -> bool {
    id == "unknown" || id.rsplit('/').next().is_some_and(|p| p.starts_with("identity:"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeKind {
    Pod,
    /// Not a pod: a Kubernetes node, a Cilium reserved entity (`world`,
    /// `health`, ...) or an endpoint nobody could name. Most of them are in
    /// the cluster; [`entity_group`] says which.
    External,
}

/// One endpoint on the map: a pod, a node, or a reserved entity such as `world`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// `namespace/pod` for pods, `node:<name>` for nodes, `reserved:<entity>`
    /// for reserved identities.
    pub id: String,
    pub kind: NodeKind,
    /// Kubernetes namespace; [`entity_group`] for the other nodes.
    pub namespace: String,
    pub name: String,
    /// Owning workload, e.g. `Deployment/frontend`. Falls back to the pod name.
    pub workload: String,
    #[serde(default)]
    pub node_name: String,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub phase: String,
}

/// Directed traffic between two nodes, aggregated from Hubble flows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub source: String,
    pub target: String,
    /// Smoothed rate of forwarded flows per second.
    pub flows_per_sec: f32,
    /// Smoothed rate of dropped flows per second.
    pub drops_per_sec: f32,
    pub total_flows: u64,
    pub total_drops: u64,
    /// Up to a handful of destination ports, e.g. `TCP/8080`.
    pub ports: Vec<String>,
    /// Seconds since the last flow on this edge.
    pub idle_secs: u32,
    /// The labels Hubble gave an end that isn't a pod (`cidr:10.0.0.0/8`,
    /// `reserved:kube-apiserver`): its id doesn't tell them. Not all of them
    /// when there are many.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub src_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dst_labels: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub generated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Verdict {
    Forwarded,
    Dropped,
    Error,
    Audit,
    Redirected,
    Traced,
    Translated,
    #[default]
    Unknown,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Forwarded => "forwarded",
            Verdict::Dropped => "dropped",
            Verdict::Error => "error",
            Verdict::Audit => "audit",
            Verdict::Redirected => "redirected",
            Verdict::Traced => "traced",
            Verdict::Translated => "translated",
            Verdict::Unknown => "unknown",
        }
    }
}

/// A single Hubble flow, flattened for the flows table. The full record
/// ([`FlowDetail`]) is fetched on demand from `/api/flows/{id}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowEvent {
    /// Backend sequence number; key for `/api/flows/{id}`.
    #[serde(default)]
    pub id: u64,
    pub time_ms: i64,
    /// Kubernetes node that observed the flow.
    pub node: String,
    pub source: String,
    pub destination: String,
    /// Workload Hubble reports for the endpoint, e.g. `Deployment/api`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub src_workload: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dst_workload: String,
    /// `TCP`, `UDP`, `ICMPv4`, ...
    pub protocol: String,
    pub dst_port: u32,
    pub verdict: Verdict,
    #[serde(default)]
    pub drop_reason: String,
    /// `ingress` / `egress` / empty.
    #[serde(default)]
    pub direction: String,
    /// Short L7 summary, e.g. `HTTP GET /api 200` or `DNS example.com`.
    #[serde(default)]
    pub l7: String,
    /// Policies that allowed or denied this flow, when Cilium reports them.
    #[serde(default)]
    pub policies: Vec<String>,
    /// Whether this went from the server of the connection back to its
    /// client. `None` when Hubble doesn't know, as for every drop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_reply: Option<bool>,
    /// DNS name of the destination when Cilium knows it (FQDN policies).
    #[serde(default)]
    pub dst_dns: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub src_ip: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dst_ip: String,
    #[serde(default)]
    pub src_port: u32,
    /// Cilium security identities.
    #[serde(default)]
    pub src_identity: u32,
    #[serde(default)]
    pub dst_identity: u32,
    /// Which labels the endpoints had (see [`LabelUpdate`]); 0 when Hubble
    /// sent none.
    #[serde(default)]
    pub src_label_set: u64,
    #[serde(default)]
    pub dst_label_set: u64,
    /// e.g. `SYN ACK`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tcp_flags: String,
    /// L7 response latency in milliseconds (0 when not known).
    #[serde(default)]
    pub latency_ms: f32,
    /// Where in the datapath Hubble saw the flow, e.g. `to-endpoint`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trace_point: String,
}

/// One side of a flow, with everything Hubble reports about it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EndpointDetail {
    pub id: String,
    pub namespace: String,
    pub pod: String,
    pub workload: String,
    pub identity: u32,
    pub ip: String,
    pub port: u32,
    pub labels: Vec<String>,
    /// Kubernetes service, `namespace/name`.
    pub service: String,
    /// DNS names Cilium associated with the IP.
    pub names: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct L7Detail {
    /// `HTTP`, `DNS` or `Kafka`.
    pub kind: String,
    /// `request`, `response` or `sample`.
    pub flow_type: String,
    pub latency_ms: f64,
    pub http_method: String,
    pub http_url: String,
    pub http_code: u32,
    pub http_protocol: String,
    pub dns_query: String,
    pub dns_ips: Vec<String>,
    pub dns_rcode: u32,
    pub dns_qtypes: Vec<String>,
    pub dns_cnames: Vec<String>,
    pub dns_ttl: u32,
}

/// Full detail of one flow, for the flow details panel.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowDetail {
    pub event: FlowEvent,
    pub uuid: String,
    pub source: EndpointDetail,
    pub destination: EndpointDetail,
    pub ip_version: String,
    pub encrypted: bool,
    pub trace_reason: String,
    pub interface: String,
    pub l7: Option<L7Detail>,
    pub allowed_by: Vec<String>,
    pub denied_by: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub demo: bool,
    pub hubble_connected: bool,
    pub k8s_connected: bool,
    /// What is wrong right now, one problem per line.
    #[serde(default)]
    pub message: String,
    /// Changes every time the server starts (0 from servers that predate
    /// it). Flow ids count up from 1 in every run, so a page that sees a new
    /// instance starts its tables over instead of mixing up two runs' ids.
    #[serde(default)]
    pub instance: u64,
    /// Why the policies, or some kinds of them, can't be read; empty when
    /// they can.
    #[serde(default)]
    pub policy_problem: String,
    /// Every kind of policy has been listed, so that no policies means that
    /// there are none.
    #[serde(default)]
    pub policies_read: bool,
    /// The same as `policy_problem` for Cilium's config and its overrides.
    #[serde(default)]
    pub config_problem: String,
    /// Nodes hubble-relay can't reach: their flows are missing.
    #[serde(default)]
    pub unavailable_nodes: u32,
    /// hubble-relay doesn't answer which nodes it can reach.
    #[serde(default)]
    pub nodes_unknown: bool,
}

/// The labels behind the label sets in flows (`FlowEvent::src_label_set`).
/// Most flows share a few sets, so each page gets a set once, before the
/// first flow that has it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LabelUpdate {
    pub sets: Vec<(u64, Vec<String>)>,
    /// Sets no flow on the server has any more. It sends them again before it
    /// uses them again, so the page can forget them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<u64>,
}

/// What a page asks for in the WebSocket's `protocol`: from this version on
/// it understands `GraphDelta` and `Labels`. A page from an older server that
/// is still open asks for nothing, and gets whole graphs.
pub const WS_PROTOCOL: u32 = 2;

/// Everything the backend pushes over the WebSocket.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum ServerMsg {
    /// The whole graph, for the deltas to start from.
    Graph(Graph),
    /// What changed since the last graph or delta.
    GraphDelta(GraphDelta),
    Labels(LabelUpdate),
    /// New flows, oldest first.
    Flows(Vec<FlowEvent>),
    /// Flows from the server's history that match what the page just started
    /// watching (see [`crate::flow::Watch`]), oldest first. The page may have
    /// some of them already.
    Older(Vec<FlowEvent>),
    Skipped(Skipped),
    Status(Status),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PolicyKind {
    CiliumNetworkPolicy,
    CiliumClusterwideNetworkPolicy,
    NetworkPolicy,
}

impl PolicyKind {
    pub fn short(self) -> &'static str {
        match self {
            PolicyKind::CiliumNetworkPolicy => "CNP",
            PolicyKind::CiliumClusterwideNetworkPolicy => "CCNP",
            PolicyKind::NetworkPolicy => "NetPol",
        }
    }
}

/// What a policy does to one direction of its pods' traffic. Policies add up:
/// what this one doesn't allow, another one still can.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Direction {
    /// Rules that allow something.
    pub allow: u32,
    pub deny: u32,
    /// Traffic no policy allows is denied (default deny).
    pub isolates: bool,
    /// One of the rules allows everything.
    pub allows_all: bool,
}

impl Direction {
    /// `ingress: 2 allow, 1 deny`; `None` when the policy leaves the
    /// direction (`name`) alone.
    pub fn describe(&self, name: &str) -> Option<String> {
        if *self == Self::default() {
            return None;
        }
        let mut parts = Vec::new();
        if self.allows_all {
            parts.push("everything allowed".to_string());
        } else if self.allow > 0 {
            parts.push(format!("{} allow", self.allow));
        } else if self.isolates {
            parts.push("nothing allowed".to_string());
        }
        if self.deny > 0 {
            parts.push(format!("{} deny", self.deny));
        }
        if !self.isolates {
            parts.push("no default deny".to_string());
        }
        Some(format!("{name}: {}", parts.join(", ")))
    }
}

/// A policy without its YAML, which `/api/policies/{key}` has.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicyInfo {
    pub kind: PolicyKind,
    /// `None` for cluster-wide policies.
    pub namespace: Option<String>,
    pub name: String,
    pub ingress: Direction,
    pub egress: Direction,
    /// Human-readable endpoint selector, e.g. `app=frontend, tier in (web)`.
    pub selector: String,
    /// Node ids (`namespace/pod`) the policy currently selects.
    pub selected: Vec<String>,
    /// Pods the selector matches but the policy doesn't cover, because they
    /// use their node's network: only host policies apply to those.
    #[serde(default)]
    pub host_network: Vec<String>,
    /// Policy selects nodes (host policy) rather than pods.
    #[serde(default)]
    pub host_policy: bool,
    /// From `status.conditions[type=Valid]` when Cilium reports it.
    #[serde(default)]
    pub valid: Option<bool>,
    #[serde(default)]
    pub created: String,
    /// `metadata.resourceVersion`: when it changes, so did the YAML.
    #[serde(default)]
    pub version: String,
}

impl PolicyInfo {
    /// `CNP/shop/web`; `-` stands for the namespace of a cluster-wide policy.
    pub fn key(&self) -> String {
        format!("{}/{}/{}", self.kind.short(), self.namespace.as_deref().unwrap_or("-"), self.name)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfigEntry {
    pub key: String,
    pub value: String,
    pub category: String,
}

/// A `CiliumNodeConfig` that overrides agent config on selected nodes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeConfigOverride {
    pub namespace: String,
    pub name: String,
    pub node_selector: String,
    pub entries: Vec<ConfigEntry>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigView {
    /// Where the base config came from, e.g. `kube-system/cilium-config`.
    pub source: String,
    pub entries: Vec<ConfigEntry>,
    pub overrides: Vec<NodeConfigOverride>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Info {
    /// The release (e.g. `1.2.3`), or the crate version for other builds.
    pub version: String,
    /// The git commit the build came from; empty when not built from CI or the Dockerfile.
    pub commit: String,
    pub demo: bool,
    pub cluster_name: String,
    /// Flows the server keeps in full (`--flow-history`): how far back the
    /// flow details panel, and a newly opened page, can reach.
    #[serde(default)]
    pub flow_history: u32,
}

/// Groups cilium-config keys so the config view can be scanned quickly.
pub fn config_category(key: &str) -> &'static str {
    let k = key.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| k.contains(n));
    if has(&["hubble"]) {
        "Hubble"
    } else if has(&["encrypt", "wireguard", "ipsec"]) {
        "Encryption"
    } else if has(&["policy", "identity", "l7-proxy", "envoy", "fqdn", "tofqdns"]) {
        "Policy"
    } else if has(&["ipam", "cidr", "pool", "ipv4-native", "ipv6-native"]) {
        "IPAM"
    } else if has(&[
        "kube-proxy", "nodeport", "loadbalancer", "lb-", "bgp", "service", "maglev", "dsr", "gateway-api", "ingress",
        "l2-announce",
    ]) {
        "Load balancing"
    } else if has(&[
        "routing",
        "tunnel",
        "vxlan",
        "geneve",
        "masquerade",
        "mtu",
        "devices",
        "endpoint-routes",
        "auto-direct",
        "bandwidth",
        "ipv4",
        "ipv6",
        "cluster-id",
        "cluster-name",
        "clustermesh",
    ]) {
        "Networking"
    } else if has(&["bpf", "ct-", "nat-", "map"]) {
        "BPF"
    } else if has(&["prometheus", "metrics", "debug", "log", "monitor", "pprof"]) {
        "Observability"
    } else {
        "Other"
    }
}

/// One Cilium endpoint (from a `CiliumEndpoint`, or a `CiliumEndpointSlice`
/// entry when endpoint slices are enabled).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EndpointInfo {
    /// `namespace/pod`, the same id the map uses.
    pub id: String,
    pub namespace: String,
    pub name: String,
    /// Cilium's numeric endpoint id on its node (0 when unknown).
    pub endpoint_id: u64,
    /// Security identity.
    pub identity: u64,
    /// Identity labels, e.g. `k8s:app=web`.
    pub labels: Vec<String>,
    pub ipv4: String,
    pub ipv6: String,
    /// Node the endpoint runs on (Cilium reports the node IP).
    pub node: String,
    /// `ready`, `waiting-for-identity`, `regenerating`, ...
    pub state: String,
    pub ingress_enforcing: Option<bool>,
    pub egress_enforcing: Option<bool>,
    pub service_account: String,
    /// `name/port/protocol`.
    pub named_ports: Vec<String>,
    /// Owning workload from the pod inventory, e.g. `Deployment/web`.
    pub workload: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EndpointsView {
    /// `CiliumEndpoint`, `CiliumEndpointSlice`, `demo` or empty.
    pub source: String,
    pub endpoints: Vec<EndpointInfo>,
    /// Labels for pods without a Cilium endpoint (e.g. host-network pods),
    /// so label filters still work for them.
    pub pod_labels: std::collections::BTreeMap<String, Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_endpoints() {
        assert!(is_unresolved("identity:65478"));
        assert!(is_unresolved("flux-system/identity:65478"));
        assert!(is_unresolved("unknown"));
        assert!(!is_unresolved("flux-system/helm-controller-5d8f-x2k4q"));
        assert!(!is_unresolved("reserved:world"));
    }

    #[test]
    fn directions() {
        let d = |allow, deny, isolates, allows_all| {
            Direction { allow, deny, isolates, allows_all }.describe("ingress").unwrap_or_default()
        };
        assert_eq!(d(0, 0, false, false), "");
        assert_eq!(d(0, 0, true, false), "ingress: nothing allowed");
        assert_eq!(d(2, 0, true, false), "ingress: 2 allow");
        assert_eq!(d(1, 0, true, true), "ingress: everything allowed");
        assert_eq!(d(0, 1, true, false), "ingress: nothing allowed, 1 deny");
        assert_eq!(d(1, 1, false, false), "ingress: 1 allow, 1 deny, no default deny");
    }

    #[test]
    fn only_world_is_outside_the_cluster() {
        assert_eq!(entity_group("reserved:world"), EXTERNAL_GROUP);
        for id in ["reserved:host", "reserved:remote-node", "reserved:kube-apiserver", "reserved:health", "unknown"] {
            assert_eq!(entity_group(id), CLUSTER_GROUP, "{id}");
        }
        assert_eq!(entity_description("reserved:world", "world"), "outside the cluster");
        assert_eq!(entity_description("reserved:kube-apiserver", "kube-apiserver"), "control plane");
        assert_eq!(entity_description("identity:65478", ""), "pod not known");
    }

    #[test]
    fn nodes() {
        assert_eq!(node_id("cp-1"), "node:cp-1");
        assert_eq!(node_of("node:cp-1"), Some("cp-1"));
        assert_eq!(node_of("kube-system/node-exporter-x2k4q"), None);
        assert_eq!(entity_group("node:cp-1"), CLUSTER_GROUP);
        assert!(!is_unresolved("node:cp-1"));
        assert_eq!(entity_description("node:cp-1", ROLE_CONTROL_PLANE), "control-plane node");
        assert_eq!(entity_description("node:worker-1", ROLE_NODE), "node");
    }
}
