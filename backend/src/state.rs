//! Shared in-memory state. Nothing is persisted: the server only keeps the
//! current inventory, edge rates and a buffer of recent flows.

use crate::endpoints::{EndpointIndex, EndpointObject};
use crate::feed::MAX_FLOWS_PER_FLUSH;
use crate::flows::FlowAggregator;
use crate::labels::{LabelSet, LabelSets, LabelledFlow};
use crate::memory::flow_size;
use crate::nodes::{self, NodeIndex};
use axum::body::Bytes;
use common::flow::{EpIndex, Skipped};
use common::{
    entity_group, is_unresolved, node_of, ConfigView, EndpointsView, FlowDetail, FlowEvent, Graph, Info, LabelUpdate,
    Node, NodeKind, PolicyInfo, ServerMsg, Status,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

/// Flows a page starts with when it doesn't say how many it wants.
pub const DEFAULT_SNAPSHOT: usize = 1000;
/// Flows kept in full unless `--flow-history` says otherwise.
pub const DEFAULT_FLOW_HISTORY: u32 = 5000;
/// Flows held for the pages until the next flush. Past that the oldest go;
/// they still count towards rates.
pub const MAX_PENDING: usize = 5000;
/// Messages a slow page can be behind before it misses some.
const PUSH_QUEUE: usize = 16;
/// Flows looked at, or copied, in one go from the history. A long one takes
/// a while to go through and a lot of memory to copy, so neither the lock nor
/// a copy is ever for more than this.
pub const CHUNK: usize = 2000;
/// Older flows (e.g. Hubble's history on connect) go to the table only.
const MAX_FLOW_AGE_FOR_RATES_MS: i64 = 10_000;
/// The `cluster-name` of a Cilium that isn't given one.
const DEFAULT_CLUSTER: &str = "default";
/// Idle edges to deleted pods are hidden after this long.
const STALE_POD_SECS: u32 = 30;

#[derive(Default)]
pub struct Inventory {
    pub nodes: Vec<Node>,
    /// Labels per pod id, including Cilium's synthetic labels
    /// (`io.kubernetes.pod.namespace`, namespace labels, service account).
    pub labels: HashMap<String, BTreeMap<String, String>>,
    /// Pods that use their node's network. Cilium has no endpoint for them.
    pub host_network: HashSet<String>,
}

/// A REST answer, encoded when the data changes and not on every request,
/// with an ETag so that a page only downloads it when it changed.
#[derive(Clone)]
pub struct JsonBody {
    pub body: Bytes,
    pub etag: String,
}

impl JsonBody {
    pub fn new(v: &impl Serialize) -> Self {
        let body = serde_json::to_vec(v).unwrap_or_else(|_| b"null".to_vec());
        let mut h = DefaultHasher::new();
        body.hash(&mut h);
        // Weak: the same tag goes with the compressed body.
        Self { etag: format!("W/\"{:016x}\"", h.finish()), body: body.into() }
    }
}

/// What can be wrong with a connection the server depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Kubernetes,
    Pods,
    Namespaces,
    Policies,
    Endpoints,
    Config,
    NodeConfigs,
    Hubble,
    /// Nodes hubble-relay can't reach.
    HubbleNodes,
}

/// The state of those connections; `Status` is made from it.
#[derive(Default)]
pub struct Health {
    /// Pods and namespaces have been listed once.
    pub k8s_ready: bool,
    /// Every kind of policy has been listed once.
    pub policies_read: bool,
    pub hubble_connected: bool,
    /// Nodes hubble-relay can't reach.
    unavailable_nodes: u32,
    /// It doesn't answer which.
    nodes_unknown: bool,
    problems: BTreeMap<Source, String>,
}

impl Health {
    pub fn problem(&mut self, source: Source, message: String) {
        self.problems.insert(source, message);
    }

    pub fn fixed(&mut self, source: Source) {
        self.problems.remove(&source);
    }

    /// `Err` says what went wrong.
    pub fn set(&mut self, source: Source, state: Result<(), String>) {
        match state {
            Ok(()) => self.fixed(source),
            Err(message) => self.problem(source, message),
        }
    }

    /// `n` nodes are out of hubble-relay's reach, among them `names` (it
    /// doesn't list them all).
    pub fn unavailable_nodes(&mut self, n: u32, names: &[String]) {
        self.unavailable_nodes = n;
        self.nodes_unknown = false;
        if n == 0 {
            return self.fixed(Source::HubbleNodes);
        }
        let more = if names.len() < n as usize { ", ..." } else { "" };
        let nodes = if n == 1 { "1 node".to_string() } else { format!("{n} nodes") };
        self.problem(
            Source::HubbleNodes,
            format!("hubble-relay can't reach {nodes}, whose flows are missing: {}{more}", names.join(", ")),
        );
    }

    /// hubble-relay doesn't answer which nodes it can reach. What it said
    /// before may be wrong by now.
    pub fn nodes_unknown(&mut self, why: &str) {
        self.unavailable_nodes = 0;
        self.nodes_unknown = true;
        self.problem(
            Source::HubbleNodes,
            format!("hubble-relay doesn't say which nodes it can reach, so flows may be missing: {why}"),
        );
    }

    /// The problems of `sources`, one per line.
    fn describe(&self, sources: &[Source]) -> String {
        sources.iter().filter_map(|s| self.problems.get(s)).map(String::as_str).collect::<Vec<_>>().join("\n")
    }

    fn k8s_connected(&self) -> bool {
        self.k8s_ready && self.problems.keys().all(|s| matches!(s, Source::Hubble | Source::HubbleNodes))
    }
}

/// A flow in the history. The labels aren't in `detail`, but shared.
struct Kept {
    detail: FlowDetail,
    src: Arc<LabelSet>,
    dst: Arc<LabelSet>,
    bytes: usize,
}

impl Kept {
    fn flow(&self) -> LabelledFlow {
        LabelledFlow { event: self.detail.event.clone(), src: self.src.clone(), dst: self.dst.clone() }
    }
}

/// The newest flows in full, oldest first, and the memory they take.
#[derive(Default)]
struct History {
    flows: VecDeque<Kept>,
    bytes: usize,
    labels: LabelSets,
    /// The UUIDs of `flows`, as hashes. hubble-relay repeats flows: when it's
    /// asked to resume a little early, and from a node it lost for a while.
    seen: HashSet<u64>,
}

fn uuid_hash(uuid: &str) -> Option<u64> {
    let mut h = DefaultHasher::new();
    uuid.hash(&mut h);
    (!uuid.is_empty()).then(|| h.finish())
}

impl History {
    /// Whether the flow is new, and not a repeat.
    fn is_new(&mut self, d: &FlowDetail) -> bool {
        uuid_hash(&d.uuid).is_none_or(|h| self.seen.insert(h))
    }

    fn push(&mut self, mut detail: FlowDetail, max_flows: usize, max_bytes: usize) -> LabelledFlow {
        let bytes = flow_size(&detail);
        let src = self.labels.share(std::mem::take(&mut detail.source.labels));
        let dst = self.labels.share(std::mem::take(&mut detail.destination.labels));
        detail.event.src_label_set = src.id;
        detail.event.dst_label_set = dst.id;
        let kept = Kept { detail, src, dst, bytes };
        let flow = kept.flow();
        self.bytes += bytes;
        self.flows.push_back(kept);
        while self.flows.len() > max_flows || (self.bytes > max_bytes && self.flows.len() > 1) {
            let Some(old) = self.flows.pop_front() else { break };
            self.bytes -= old.bytes;
            if let Some(h) = uuid_hash(&old.detail.uuid) {
                self.seen.remove(&h);
            }
        }
        flow
    }

    /// Id of the newest flow; 0 when there is none.
    fn newest(&self) -> u64 {
        self.flows.back().map_or(0, |f| f.detail.event.id)
    }

    /// Ids are sequential, so an id is an index.
    fn index(&self, id: u64) -> Option<usize> {
        let i = usize::try_from(id.checked_sub(self.flows.front()?.detail.event.id)?).ok()?;
        (i < self.flows.len()).then_some(i)
    }
}

/// Flows waiting for the next flush, and what didn't make it here.
#[derive(Default)]
struct Pending {
    flows: VecDeque<LabelledFlow>,
    overflow: u64,
    lost: u64,
}

/// The flows of one flush, for the pages to pick from (see `feed`).
#[derive(Debug)]
pub struct FlowBatch {
    /// Oldest first.
    pub flows: Vec<LabelledFlow>,
    /// Older ones that were dropped for lack of room.
    pub overflow: u64,
    /// Events Hubble lost.
    pub lost: u64,
    /// The message for pages that want nothing in particular, encoded once.
    pub sample: Arc<str>,
}

/// What goes to every page.
#[derive(Clone, Debug)]
pub enum Push {
    Message(Arc<str>),
    /// What turned the graph before `seq` into the one with it.
    Graph {
        seq: u64,
        delta: Arc<str>,
    },
    Flows(Arc<FlowBatch>),
}

/// The graph the pages have.
#[derive(Default)]
struct Published {
    graph: Graph,
    /// Counts the graphs, so that a page only gets the delta to the next one.
    seq: u64,
    /// `graph` as a message, once a page needed it whole.
    whole: Option<Arc<str>>,
    /// Nobody was looking for a while: `graph` is an old one.
    stale: bool,
}

pub struct AppState {
    pub info: Info,
    /// Changes every time the server starts (see `Status::instance`).
    pub instance: u64,
    pub status: RwLock<Status>,
    pub inventory: RwLock<Inventory>,
    pub flows: Mutex<FlowAggregator>,
    health: Mutex<Health>,
    /// For the details panel (`/api/flows/{id}`), the flows a page starts
    /// with, and those that match a new filter.
    details: Mutex<History>,
    /// How many flows `details` keeps (`--flow-history`), and how many bytes.
    history: usize,
    history_bytes: usize,
    next_id: AtomicU64,
    pending: Mutex<Pending>,
    /// `Vec<PolicyInfo>`.
    pub policies: RwLock<JsonBody>,
    /// The objects behind `policies`, by `PolicyInfo::key`, for the YAML view.
    pub policy_objects: RwLock<HashMap<String, serde_json::Value>>,
    pub config: RwLock<ConfigView>,
    /// The cluster's name in the endpoints' labels, for when Cilium's config
    /// can't be read.
    pub endpoints_cluster: RwLock<Option<String>>,
    /// `EndpointsView`.
    pub endpoints: RwLock<JsonBody>,
    /// The labels in `endpoints`, for the pages' filters.
    pub label_index: RwLock<Arc<EpIndex>>,
    /// The objects behind `endpoints`, by endpoint id, for the YAML view.
    /// They're the watches' cached objects, not copies.
    pub endpoint_objects: RwLock<HashMap<String, EndpointObject>>,
    /// `endpoints` by IP and identity, for flows Hubble sends without a pod.
    pub endpoint_index: RwLock<EndpointIndex>,
    /// The cluster's nodes by address, to name the node behind Cilium's
    /// `host`, `remote-node` and `kube-apiserver` entities.
    pub node_index: RwLock<NodeIndex>,
    published: Mutex<Published>,
    pub tx: broadcast::Sender<Push>,
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Which build this is, from settings the Dockerfile sets (WIREPULSE_VERSION and
/// WIREPULSE_COMMIT) rather than compiled in: a new commit then rebuilds nothing, and
/// CI can release an image it already built and tested by changing only these.
fn build_env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// The release version, or the crate's version for builds that aren't a release.
fn build_version() -> String {
    Some(build_env("WIREPULSE_VERSION")).filter(|v| !v.is_empty()).unwrap_or_else(|| env!("CARGO_PKG_VERSION").into())
}

fn encode(msg: &ServerMsg) -> Arc<str> {
    serde_json::to_string(msg).unwrap_or_else(|_| "{}".into()).into()
}

/// `ServerMsg`'s flow messages, from borrowed flows.
#[derive(Serialize)]
#[serde(tag = "type", content = "data")]
enum FlowsMsg<'a> {
    Flows(&'a [&'a FlowEvent]),
}

pub fn encode_labels(update: LabelUpdate) -> Arc<str> {
    encode(&ServerMsg::Labels(update))
}

pub fn encode_flows(flows: &[&FlowEvent]) -> Arc<str> {
    serde_json::to_string(&FlowsMsg::Flows(flows)).unwrap_or_else(|_| "{}".into()).into()
}

pub fn encode_older(flows: Vec<FlowEvent>) -> Arc<str> {
    encode(&ServerMsg::Older(flows))
}

pub fn encode_skipped(skipped: Skipped) -> Arc<str> {
    encode(&ServerMsg::Skipped(skipped))
}

impl AppState {
    #[cfg(test)]
    pub fn new(demo: bool, history: u32) -> Arc<Self> {
        Self::with_budget(demo, history, None)
    }

    /// `history`: how many flows to keep in full (`--flow-history`), in at
    /// most `budget` bytes.
    pub fn with_budget(demo: bool, history: u32, budget: Option<usize>) -> Arc<Self> {
        let (tx, _) = broadcast::channel(PUSH_QUEUE);
        let history = history.max(1);
        // Start times differ between runs, which is all an instance needs.
        let instance = now_ms().unsigned_abs();
        Arc::new(Self {
            info: Info {
                version: build_version(),
                commit: build_env("WIREPULSE_COMMIT"),
                demo,
                cluster_name: String::new(),
                flow_history: history,
            },
            instance,
            status: RwLock::new(Status { demo, instance, ..Default::default() }),
            inventory: RwLock::default(),
            flows: Mutex::default(),
            // It fills up over time; don't reserve a big history up front.
            details: Mutex::new(History {
                flows: VecDeque::with_capacity((history as usize).min(DEFAULT_SNAPSHOT)),
                ..Default::default()
            }),
            history: history as usize,
            history_bytes: budget.unwrap_or(usize::MAX),
            health: Mutex::default(),
            next_id: AtomicU64::new(1),
            pending: Mutex::default(),
            policies: RwLock::new(JsonBody::new(&Vec::<PolicyInfo>::new())),
            policy_objects: RwLock::default(),
            config: RwLock::default(),
            endpoints_cluster: RwLock::default(),
            endpoints: RwLock::new(JsonBody::new(&EndpointsView::default())),
            label_index: RwLock::default(),
            endpoint_objects: RwLock::default(),
            endpoint_index: RwLock::default(),
            node_index: RwLock::default(),
            published: Mutex::new(Published { stale: true, ..Default::default() }),
            tx,
        })
    }

    /// Takes a flow, unless it's a repeat of one in the history.
    pub fn ingest(&self, mut detail: FlowDetail) {
        self.resolve_endpoints(&mut detail);
        let flow = {
            // The id is handed out, and the flow queued for the pages, under
            // the lock: `details` stays in id order (`flow_detail` relies on
            // it), and so do the pages' batches (they drop anything at or
            // below the newest id they have as a repeat).
            let mut d = self.details.lock().unwrap();
            if !d.is_new(&detail) {
                return;
            }
            detail.event.id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let flow = d.push(detail, self.history, self.history_bytes);
            let mut p = self.pending.lock().unwrap();
            if p.flows.len() >= MAX_PENDING {
                p.flows.pop_front();
                p.overflow += 1;
            }
            p.flows.push_back(flow.clone());
            flow
        };
        if now_ms().saturating_sub(flow.event.time_ms) <= MAX_FLOW_AGE_FOR_RATES_MS {
            self.flows.lock().unwrap().record(&flow.event, &flow.src.labels, &flow.dst.labels);
        }
    }

    /// Hubble says it lost `n` events before they got here.
    pub fn hubble_lost(&self, n: u64) {
        self.pending.lock().unwrap().lost += n;
    }

    /// Names the pods Hubble left out of a flow (see `EndpointIndex::resolve`),
    /// so they show up in their namespace, not as "pod not known"; and the
    /// nodes behind Cilium's node entities (see `NodeIndex::resolve`).
    fn resolve_endpoints(&self, d: &mut FlowDetail) {
        if is_unresolved(&d.source.id) || is_unresolved(&d.destination.id) {
            let ix = self.endpoint_index.read().unwrap();
            if ix.resolve(&mut d.source) {
                d.event.source = d.source.id.clone();
                d.event.src_workload = d.source.workload.clone();
                d.event.src_identity = d.source.identity;
            }
            if ix.resolve(&mut d.destination) {
                d.event.destination = d.destination.id.clone();
                d.event.dst_workload = d.destination.workload.clone();
                d.event.dst_identity = d.destination.identity;
            }
        }
        if nodes::is_node_entity(&d.source.id) || nodes::is_node_entity(&d.destination.id) {
            let ix = self.node_index.read().unwrap();
            if ix.resolve(&mut d.source, &d.event.node) {
                d.event.source = d.source.id.clone();
            }
            if ix.resolve(&mut d.destination, &d.event.node) {
                d.event.destination = d.destination.id.clone();
            }
        }
    }

    /// Full record of a recent flow; ids are sequential, so this is an index.
    pub fn flow_detail(&self, id: u64) -> Option<FlowDetail> {
        let d = self.details.lock().unwrap();
        let kept = &d.flows[d.index(id)?];
        let mut detail = kept.detail.clone();
        detail.source.labels = kept.src.labels.clone();
        detail.destination.labels = kept.dst.labels.clone();
        Some(detail)
    }

    /// Time of the newest kept flow, for a reconnect to hubble-relay to
    /// resume from.
    pub fn newest_flow_time(&self) -> Option<i64> {
        self.details.lock().unwrap().flows.iter().map(|f| f.detail.event.time_ms).max()
    }

    /// The newest `limit` flows (and with `after`, only those with a higher
    /// id): the id before the first of them, and that of the last.
    pub fn newest_flows(&self, limit: usize, after: Option<u64>) -> (u64, u64) {
        let newest = self.details.lock().unwrap().newest();
        let limit = u64::try_from(limit).unwrap_or(u64::MAX);
        (after.unwrap_or(0).max(newest.saturating_sub(limit)), newest)
    }

    /// The oldest flows after id `after` and up to `upto`, at most `CHUNK`.
    pub fn flows_after(&self, after: u64, upto: u64) -> Vec<LabelledFlow> {
        let d = self.details.lock().unwrap();
        let Some(first) = d.flows.front().map(|f| f.detail.event.id) else { return Vec::new() };
        let start = usize::try_from((after + 1).saturating_sub(first)).unwrap_or(usize::MAX);
        d.flows.iter().skip(start).take(CHUNK).take_while(|f| f.detail.event.id <= upto).map(Kept::flow).collect()
    }

    /// The newest flows up to id `upto` that `want` accepts (given the flow
    /// and its endpoints' labels), oldest first, at most `limit`.
    pub async fn older_flows(
        &self,
        limit: usize,
        upto: u64,
        want: impl Fn(&FlowEvent, &[String], &[String]) -> bool,
    ) -> Vec<LabelledFlow> {
        let mut found = Vec::new();
        let mut next = Some(upto);
        while let Some(id) = next.filter(|_| found.len() < limit) {
            {
                let d = self.details.lock().unwrap();
                let Some(end) = d.index(id.min(d.newest())) else { break };
                let start = (end + 1).saturating_sub(CHUNK);
                let wanted = |f: &&Kept| want(&f.detail.event, &f.src.labels, &f.dst.labels);
                let chunk = d.flows.range(start..=end).rev().filter(wanted);
                found.extend(chunk.take(limit - found.len()).map(Kept::flow));
                next = (start > 0).then(|| d.flows[start].detail.event.id - 1);
            }
            tokio::task::yield_now().await;
        }
        found.reverse();
        found
    }

    /// Changes what's known of the connections, and tells the pages. Each
    /// problem stays until that connection works again, whatever the others do.
    pub fn update_health(&self, f: impl FnOnce(&mut Health)) {
        let mut h = self.health.lock().unwrap();
        f(&mut h);
        self.update_status(|s| {
            s.k8s_connected = h.k8s_connected();
            s.hubble_connected = h.hubble_connected;
            s.unavailable_nodes = h.unavailable_nodes;
            s.nodes_unknown = h.nodes_unknown;
            s.policies_read = h.policies_read;
            s.policy_problem = h.describe(&[Source::Policies]);
            s.config_problem = h.describe(&[Source::Config, Source::NodeConfigs]);
            s.message = h.problems.values().map(String::as_str).collect::<Vec<_>>().join("\n");
        });
    }

    /// Waits for the pod inventory, for 10 seconds at most. Not for
    /// `Status::k8s_connected`: anything Kubernetes refuses keeps that off.
    pub async fn wait_for_inventory(&self) {
        for _ in 0..20 {
            if self.health.lock().unwrap().k8s_ready {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    pub fn update_status(&self, f: impl FnOnce(&mut Status)) {
        let msg = {
            let mut s = self.status.write().unwrap();
            let before = s.clone();
            f(&mut s);
            if *s == before {
                return;
            }
            ServerMsg::Status(s.clone())
        };
        let _ = self.tx.send(Push::Message(encode(&msg)));
    }

    pub fn status_msg(&self) -> Arc<str> {
        encode(&ServerMsg::Status(self.status.read().unwrap().clone()))
    }

    /// The whole graph the pages have, and its number.
    pub fn graph_msg(&self) -> (Arc<str>, u64) {
        let mut p = self.published.lock().unwrap();
        if p.stale {
            *p = Published { graph: self.build_graph(), seq: p.seq + 1, whole: None, stale: false };
        }
        if p.whole.is_none() {
            p.whole = Some(encode(&ServerMsg::Graph(p.graph.clone())));
        }
        (p.whole.clone().unwrap_or_default(), p.seq)
    }

    /// Sends the pages what changed on the map, if there are any pages.
    fn publish_graph(&self) {
        let mut p = self.published.lock().unwrap();
        if self.tx.receiver_count() == 0 {
            // The next page to connect gets a new one.
            *p = Published { seq: p.seq, stale: true, ..Default::default() };
            return;
        }
        if p.stale {
            // A page is connecting, and about to get the whole graph.
            return;
        }
        let delta = p.graph.diff(&self.build_graph());
        let msg = encode(&ServerMsg::GraphDelta(delta.clone()));
        // As the pages do, so the next delta is from what they have.
        p.graph.apply(delta);
        p.whole = None;
        p.seq += 1;
        let _ = self.tx.send(Push::Graph { seq: p.seq, delta: msg });
    }

    /// Cilium's `cluster-name`, from its config or else the endpoints' labels;
    /// `None` until one of them has been read.
    pub fn cluster_name(&self) -> Option<String> {
        let config = self.config.read().unwrap();
        let name = config.entries.iter().find(|e| e.key == "cluster-name").map(|e| e.value.clone());
        name.or_else(|| self.endpoints_cluster.read().unwrap().clone())
            .or_else(|| (!config.source.is_empty()).then(|| DEFAULT_CLUSTER.to_string()))
    }

    /// Pods from the inventory plus every endpoint seen in flows. Read-only:
    /// rates only advance in `publish_loop`, however often this is called.
    pub fn build_graph(&self) -> Graph {
        let (mut edges, workloads) = {
            let f = self.flows.lock().unwrap();
            (f.edges(), f.workloads.clone())
        };
        let mut nodes = self.inventory.read().unwrap().nodes.clone();
        let have_pods = !nodes.is_empty();
        nodes.extend(self.node_index.read().unwrap().map_nodes());
        let mut known: HashSet<String> = nodes.iter().map(|n| n.id.clone()).collect();
        // Pods that are gone from Kubernetes disappear once their traffic stops,
        // instead of lingering for the full edge TTL.
        if have_pods {
            let gone = |id: &str| id.contains('/') && !known.contains(id);
            edges.retain(|e| e.idle_secs < STALE_POD_SECS || !(gone(&e.source) || gone(&e.target)));
        }
        for e in &edges {
            for id in [&e.source, &e.target] {
                if known.insert(id.clone()) {
                    nodes.push(endpoint_node(id, workloads.get(id)));
                }
            }
        }
        Graph { nodes, edges, generated_at_ms: now_ms() as u64 }
    }

    /// Runs forever: flushes flows every 500 ms and the graph every 2 s.
    pub async fn publish_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let mut n: u64 = 0;
        loop {
            tick.tick().await;
            n += 1;
            if let Some(batch) = self.take_batch() {
                let _ = self.tx.send(Push::Flows(Arc::new(batch)));
            }
            if n.is_multiple_of(4) {
                self.flows.lock().unwrap().tick();
                self.publish_graph();
            }
        }
    }

    /// The flows since the last flush.
    fn take_batch(&self) -> Option<FlowBatch> {
        let Pending { flows, overflow, lost } = std::mem::take(&mut *self.pending.lock().unwrap());
        // Without pages there's nobody to encode it for.
        if (flows.is_empty() && lost == 0) || self.tx.receiver_count() == 0 {
            return None;
        }
        let flows = Vec::from(flows);
        let newest = &flows[flows.len().saturating_sub(MAX_FLOWS_PER_FLUSH)..];
        let newest: Vec<&FlowEvent> = newest.iter().map(|f| &f.event).collect();
        let sample = encode_flows(&newest);
        Some(FlowBatch { flows, overflow, lost, sample })
    }
}

/// Node for an endpoint that only appears in flows (reserved identities,
/// pods the inventory has not seen, or when Kubernetes is unavailable).
fn endpoint_node(id: &str, workload: Option<&String>) -> Node {
    if let Some(name) = node_of(id) {
        // Named after the node that saw the flow, without a CiliumNode.
        return nodes::map_node(name, None);
    }
    if let Some((ns, pod)) = id.split_once('/') {
        Node {
            id: id.into(),
            kind: NodeKind::Pod,
            namespace: ns.into(),
            name: pod.into(),
            workload: workload.cloned().unwrap_or_else(|| guess_workload(pod)),
            node_name: String::new(),
            ip: String::new(),
            phase: "Unknown".into(),
        }
    } else {
        let name = id.strip_prefix("reserved:").unwrap_or(id).to_string();
        Node {
            id: id.into(),
            kind: NodeKind::External,
            namespace: entity_group(id).into(),
            workload: name.clone(),
            name,
            node_name: String::new(),
            ip: String::new(),
            phase: String::new(),
        }
    }
}

/// Best guess from a pod name alone:
/// `api-7d9f8b6c5d-x2k4q` -> `Workload/api`, `db-0` -> `Workload/db`.
pub fn guess_workload(pod: &str) -> String {
    let parts: Vec<&str> = pod.split('-').collect();
    // Kubernetes name suffixes use an alphabet without vowels, so words such
    // as "service" are not mistaken for hashes.
    const ALPHABET: &str = "bcdfghjklmnpqrstvwxz2456789";
    let is_hash = |s: &str| (5..=10).contains(&s.len()) && s.chars().all(|c| ALPHABET.contains(c));
    let base = if parts.len() >= 3 && is_hash(parts[parts.len() - 1]) && is_hash(parts[parts.len() - 2]) {
        parts[..parts.len() - 2].join("-")
    } else if parts.len() >= 2 && (is_hash(parts[parts.len() - 1]) || parts[parts.len() - 1].parse::<u32>().is_ok()) {
        parts[..parts.len() - 1].join("-")
    } else {
        pod.to_string()
    };
    format!("Workload/{base}")
}

#[cfg(test)]
mod tests {
    use super::*;

    impl AppState {
        /// What a page starts with.
        pub fn recent_flows(&self, limit: usize, after: Option<u64>) -> Vec<FlowEvent> {
            let (mut after, upto) = self.newest_flows(limit, after);
            let mut all = Vec::new();
            loop {
                let chunk = self.flows_after(after, upto);
                let Some(last) = chunk.last() else { return all };
                after = last.event.id;
                all.extend(chunk.into_iter().map(|f| f.event));
            }
        }
    }

    fn ingest_n(s: &AppState, n: usize) {
        for i in 0..n {
            let mut d = FlowDetail::default();
            d.event.source = format!("ns/p{i}");
            d.event.destination = "ns/x".into();
            s.ingest(d);
        }
    }

    #[test]
    fn details_by_id() {
        let s = AppState::new(true, 200);
        ingest_n(&s, 210);
        assert!(s.flow_detail(10).is_none(), "evicted");
        assert_eq!(s.flow_detail(11).unwrap().event.source, "ns/p10");
        assert_eq!(s.flow_detail(210).unwrap().event.source, "ns/p209");
        assert!(s.flow_detail(211).is_none());
    }

    #[test]
    fn snapshots() {
        let s = AppState::new(true, 200);
        ingest_n(&s, 210);
        let ids = |v: Vec<FlowEvent>| v.iter().map(|f| f.id).collect::<Vec<_>>();
        // The newest, oldest first, never more than the server keeps.
        assert_eq!(ids(s.recent_flows(3, None)), vec![208, 209, 210]);
        assert_eq!(s.recent_flows(10_000, None).len(), 200);
        // A page that has everything up to 205 only gets what came after.
        assert_eq!(ids(s.recent_flows(1000, Some(205))), vec![206, 207, 208, 209, 210]);
        assert_eq!(ids(s.recent_flows(2, Some(205))), vec![209, 210]);
        assert!(s.recent_flows(1000, Some(210)).is_empty());
        // Each run has its own instance, and pages see it in the status.
        assert_eq!(s.status.read().unwrap().instance, s.instance);
        assert_eq!(s.info.flow_history, 200);
    }

    #[test]
    fn the_history_stays_in_its_budget() {
        let one = {
            let s = AppState::new(true, 10);
            ingest_n(&s, 1);
            let bytes = s.details.lock().unwrap().bytes;
            bytes
        };
        let s = AppState::with_budget(true, 1000, Some(one * 50));
        ingest_n(&s, 500);
        let d = s.details.lock().unwrap();
        assert!(d.bytes <= one * 50 && d.flows.len() >= 40, "{} flows, {} bytes", d.flows.len(), d.bytes);
        assert_eq!(d.bytes, d.flows.iter().map(|f| f.bytes).sum::<usize>());
        assert_eq!(d.newest(), 500);
        drop(d);
        assert_eq!(s.flow_detail(499).unwrap().event.source, "ns/p498");
    }

    #[test]
    fn repeats_are_dropped_while_the_flow_is_kept() {
        let s = AppState::new(true, 3);
        let ingest = |uuid: &str| s.ingest(FlowDetail { uuid: uuid.into(), ..Default::default() });
        ["a", "b", "a", "", ""].into_iter().for_each(ingest);
        assert_eq!(s.recent_flows(10, None).len(), 3, "b, and flows without a UUID are never repeats");
        assert_eq!(s.next_id.load(Ordering::Relaxed), 5);
        assert_eq!(s.details.lock().unwrap().seen.len(), 1, "a is out of the history");
    }

    #[test]
    fn labels_are_shared_but_not_lost() {
        let s = AppState::new(true, 10);
        let labels = vec!["k8s:app=web".to_string(), "k8s:tier=front".to_string()];
        for _ in 0..2 {
            let mut d = FlowDetail::default();
            d.source.labels = labels.clone();
            s.ingest(d);
        }
        let flows = s.flows_after(0, 10);
        assert!(Arc::ptr_eq(&flows[0].src, &flows[1].src));
        assert_eq!((flows[0].event.src_label_set, flows[0].event.dst_label_set), (flows[0].src.id, 0));
        assert_eq!(s.flow_detail(1).unwrap().source.labels, labels);
    }

    #[test]
    fn pages_follow_the_graph_by_deltas() {
        let s = AppState::new(true, 10);
        let flow = |to: &str| {
            let mut d = FlowDetail::default();
            (d.event.source, d.event.destination, d.event.time_ms) = ("ns/a".into(), to.into(), now_ms());
            s.ingest(d);
        };
        let whole = |msg: &str| match serde_json::from_str(msg).unwrap() {
            ServerMsg::Graph(g) => g,
            m => panic!("{m:?}"),
        };
        flow("ns/b");
        s.publish_graph();
        assert!(s.published.lock().unwrap().graph.nodes.is_empty(), "nobody to build it for");

        // The first page still gets the graph as it is now.
        let mut page = s.tx.subscribe();
        let (msg, first) = s.graph_msg();
        let mut graph = whole(&msg);
        assert_eq!(graph.edges.len(), 1);
        flow("ns/c");
        s.publish_graph();
        let Push::Graph { seq, delta } = page.try_recv().unwrap() else { panic!("not a delta") };
        assert_eq!(seq, first + 1);
        let ServerMsg::GraphDelta(delta) = serde_json::from_str(&delta).unwrap() else { panic!("not a delta") };
        assert_eq!((delta.nodes.len(), delta.edges.len(), delta.traffic.len()), (1, 1, 0), "only what's new");
        graph.apply(delta);
        // Another page gets the same one whole.
        let (msg, seq) = s.graph_msg();
        assert_eq!((whole(&msg), seq), (graph, first + 1));
        drop(page);
        s.publish_graph();
        assert!(s.published.lock().unwrap().stale);
    }

    #[test]
    fn missing_nodes_do_not_take_hubble_down() {
        let s = AppState::new(false, 10);
        let status = || s.status.read().unwrap().clone();
        s.update_health(|h| {
            (h.k8s_ready, h.hubble_connected) = (true, true);
            h.unavailable_nodes(12, &["worker-1".into(), "worker-2".into()]);
        });
        let st = status();
        assert!(st.hubble_connected && st.k8s_connected);
        assert_eq!(st.unavailable_nodes, 12);
        assert_eq!(st.message, "hubble-relay can't reach 12 nodes, whose flows are missing: worker-1, worker-2, ...");
        s.update_health(|h| h.unavailable_nodes(0, &[]));
        assert_eq!((status().unavailable_nodes, status().message.as_str()), (0, ""));
    }

    #[test]
    fn unknown_nodes_are_not_reachable_nodes() {
        let s = AppState::new(false, 10);
        let status = || s.status.read().unwrap().clone();
        s.update_health(|h| h.unavailable_nodes(2, &["worker-1".into(), "worker-2".into()]));
        s.update_health(|h| h.nodes_unknown("timed out"));
        assert_eq!((status().unavailable_nodes, status().nodes_unknown), (0, true), "the old count is gone");
        assert!(status().message.ends_with("flows may be missing: timed out"));
        s.update_health(|h| h.unavailable_nodes(0, &[]));
        assert_eq!((status().nodes_unknown, status().message.as_str()), (false, ""));
    }

    #[tokio::test]
    async fn a_problem_elsewhere_does_not_hold_up_the_inventory() {
        let s = AppState::new(false, 10);
        let ready = || tokio::time::timeout(Duration::from_millis(100), s.wait_for_inventory());
        assert!(ready().await.is_err());
        s.update_health(|h| {
            h.k8s_ready = true;
            h.set(Source::Config, Err("forbidden".into()));
        });
        assert!(!s.status.read().unwrap().k8s_connected);
        assert!(ready().await.is_ok());
    }

    #[test]
    fn the_clusters_name_from_what_can_be_read() {
        let s = AppState::new(false, 10);
        assert_eq!(s.cluster_name(), None);
        s.config.write().unwrap().source = "kube-system/cilium-config".into();
        assert_eq!(s.cluster_name().as_deref(), Some("default"), "Cilium's own default");
        *s.endpoints_cluster.write().unwrap() = Some("prod".into());
        assert_eq!(s.cluster_name().as_deref(), Some("prod"));
        let entry = |v: &str| common::ConfigEntry { key: "cluster-name".into(), value: v.into(), category: "".into() };
        s.config.write().unwrap().entries = vec![entry("staging")];
        assert_eq!(s.cluster_name().as_deref(), Some("staging"));
    }

    #[test]
    fn a_policy_problem_shows_in_the_status() {
        let s = AppState::new(false, 10);
        s.update_health(|h| {
            h.k8s_ready = true;
            h.set(Source::Policies, Err("forbidden".into()));
        });
        let st = s.status.read().unwrap().clone();
        assert_eq!(
            (st.k8s_connected, st.policy_problem.as_str(), st.message.as_str()),
            (false, "forbidden", "forbidden")
        );
        s.update_health(|h| h.set(Source::Policies, Ok(())));
        let st = s.status.read().unwrap().clone();
        assert_eq!((st.k8s_connected, st.policy_problem.as_str()), (true, ""));
    }

    #[test]
    fn a_flush_keeps_the_newest() {
        let s = AppState::new(true, 200);
        ingest_n(&s, 10);
        assert!(s.take_batch().is_none(), "no pages");
        let _page = s.tx.subscribe();
        ingest_n(&s, MAX_PENDING + 7);
        s.hubble_lost(3);
        let b = s.take_batch().unwrap();
        assert_eq!((b.flows.len(), b.overflow, b.lost), (MAX_PENDING, 7, 3));
        assert_eq!(b.flows.last().unwrap().event.id, 10 + MAX_PENDING as u64 + 7);
        let ServerMsg::Flows(sample) = serde_json::from_str(&b.sample).unwrap() else { panic!("not flows") };
        let newest = b.flows[MAX_PENDING - MAX_FLOWS_PER_FLUSH..].iter().map(|f| f.event.clone());
        assert_eq!(sample, newest.collect::<Vec<_>>());
        assert!(s.take_batch().is_none());
    }

    #[tokio::test]
    async fn searches_the_history() {
        let s = AppState::new(true, 5000);
        ingest_n(&s, 6000);
        let ids = |v: Vec<LabelledFlow>| v.iter().map(|f| f.event.id).collect::<Vec<_>>();
        let every_1000th = |f: &FlowEvent, _: &[String], _: &[String]| f.id.is_multiple_of(1000);
        // Flows 1001 to 6000 are left.
        assert_eq!(ids(s.older_flows(100, 5500, every_1000th).await), [2000, 3000, 4000, 5000]);
        assert_eq!(ids(s.older_flows(2, 9999, every_1000th).await), [5000, 6000]);
        assert!(s.older_flows(100, 900, |_, _, _| true).await.is_empty());
        assert_eq!(s.older_flows(usize::MAX, 6000, |_, _, _| true).await.len(), 5000);
        assert!(AppState::new(true, 10).older_flows(5, 0, |_, _, _| true).await.is_empty());
    }

    #[test]
    fn a_problem_stays_until_its_own_source_recovers() {
        let s = AppState::new(false, 10);
        let status = || s.status.read().unwrap().clone();
        s.update_health(|h| h.k8s_ready = true);
        assert!(status().k8s_connected);
        s.update_health(|h| h.problem(Source::Pods, "pods: gone".into()));
        s.update_health(|h| h.problem(Source::Namespaces, "namespaces: gone".into()));
        assert_eq!((status().k8s_connected, status().message.as_str()), (false, "pods: gone\nnamespaces: gone"));
        // Namespaces are back, and so is Hubble: the pods still aren't.
        s.update_health(|h| h.fixed(Source::Namespaces));
        s.update_health(|h| {
            h.hubble_connected = true;
            h.fixed(Source::Hubble);
        });
        assert_eq!((status().k8s_connected, status().message.as_str()), (false, "pods: gone"));
        s.update_health(|h| h.fixed(Source::Pods));
        assert_eq!((status().k8s_connected, status().message.as_str()), (true, ""));
        // Hubble being away says nothing about Kubernetes.
        s.update_health(|h| h.problem(Source::Hubble, "relay".into()));
        assert!(status().k8s_connected);
    }

    #[test]
    fn etags_follow_the_content() {
        let (a, b) = (JsonBody::new(&vec![1, 2]), JsonBody::new(&vec![1, 2]));
        assert_eq!((a.etag.as_str(), &a.body[..]), (b.etag.as_str(), &b"[1,2]"[..]));
        assert_ne!(a.etag, JsonBody::new(&vec![1, 3]).etag);
    }

    #[test]
    fn names_pods_hubble_left_out() {
        let s = AppState::new(true, 200);
        let helm = common::EndpointInfo {
            id: "flux-system/helm-controller-5d8f-x2k4q".into(),
            namespace: "flux-system".into(),
            identity: 65478,
            ipv4: "10.244.0.245".into(),
            workload: "Deployment/helm-controller".into(),
            ..Default::default()
        };
        *s.endpoint_index.write().unwrap() = EndpointIndex::new(&[helm]);
        let flow = |src: &str, ip: &str| FlowDetail {
            source: common::EndpointDetail {
                id: src.into(),
                namespace: "flux-system".into(),
                identity: 65478,
                ip: ip.into(),
                ..Default::default()
            },
            destination: common::EndpointDetail { id: "reserved:kube-apiserver".into(), ..Default::default() },
            event: FlowEvent {
                source: src.into(),
                destination: "reserved:kube-apiserver".into(),
                time_ms: now_ms(),
                ..Default::default()
            },
            ..Default::default()
        };
        // Its IP and identity name the pod.
        s.ingest(flow("flux-system/identity:65478", "10.244.0.245"));
        // An IP the index doesn't know: at least the workload.
        s.ingest(flow("flux-system/identity:65478", "10.244.0.99"));
        let flows = s.recent_flows(10, None);
        assert_eq!(flows[0].source, "flux-system/helm-controller-5d8f-x2k4q");
        assert_eq!(flows[0].src_workload, "Deployment/helm-controller");
        assert_eq!(s.flow_detail(flows[0].id).unwrap().source.pod, "helm-controller-5d8f-x2k4q");
        assert_eq!(flows[1].source, "flux-system/identity:65478");
        assert_eq!(flows[1].src_workload, "Deployment/helm-controller");
        // On the map they're pods of the workload, not "pod not known".
        s.flows.lock().unwrap().tick();
        let g = s.build_graph();
        for id in ["flux-system/helm-controller-5d8f-x2k4q", "flux-system/identity:65478"] {
            let n = g.nodes.iter().find(|n| n.id == id).unwrap();
            assert_eq!((n.kind, n.workload.as_str()), (NodeKind::Pod, "Deployment/helm-controller"));
        }
    }

    #[test]
    fn names_nodes_behind_cilium_node_entities() {
        let s = AppState::new(true, 200);
        let node = |name: &str, ip: &str, control_plane: bool| nodes::NodeInfo {
            name: name.into(),
            ips: vec![ip.parse().unwrap()],
            ip: ip.into(),
            control_plane,
        };
        *s.node_index.write().unwrap() =
            NodeIndex::new(vec![node("cp-1", "192.168.10.10", true), node("worker-1", "192.168.10.1", false)]);
        let ep = |id: &str, identity: u32, ip: &str| common::EndpointDetail {
            id: id.into(),
            identity,
            ip: ip.into(),
            ..Default::default()
        };
        let flow = |src: common::EndpointDetail, dst: common::EndpointDetail| FlowDetail {
            event: FlowEvent {
                node: "default/worker-2".into(),
                source: src.id.clone(),
                destination: dst.id.clone(),
                time_ms: now_ms(),
                ..Default::default()
            },
            source: src,
            destination: dst,
            ..Default::default()
        };
        let pod = || ep("monitoring/vmagent-x2k4q", 40000, "10.0.2.5");
        s.ingest(flow(pod(), ep("reserved:kube-apiserver", 7, "192.168.10.10")));
        // The node that saw it, which has no CiliumNode yet.
        s.ingest(flow(ep("reserved:host", 1, "10.0.2.1"), pod()));
        s.ingest(flow(pod(), ep("reserved:remote-node", 6, "192.168.20.1")));
        let flows = s.recent_flows(10, None);
        let ids: Vec<_> = flows.iter().map(|f| (f.source.as_str(), f.destination.as_str())).collect();
        assert_eq!(
            ids,
            [
                ("monitoring/vmagent-x2k4q", "node:cp-1"),
                ("node:worker-2", "monitoring/vmagent-x2k4q"),
                ("monitoring/vmagent-x2k4q", "reserved:remote-node"),
            ]
        );
        // The full record keeps what Hubble said: identity and address.
        let d = s.flow_detail(flows[0].id).unwrap();
        assert_eq!((d.destination.id.as_str(), d.destination.identity), ("node:cp-1", 7));

        s.flows.lock().unwrap().tick();
        let g = s.build_graph();
        let node = |id: &str| g.nodes.iter().find(|n| n.id == id).unwrap();
        assert_eq!(
            (node("node:cp-1").workload.as_str(), node("node:cp-1").ip.as_str()),
            ("control-plane", "192.168.10.10")
        );
        // Known nodes are on the map without traffic too.
        assert_eq!(node("node:worker-1").namespace, common::CLUSTER_GROUP);
        assert_eq!(node("node:worker-2").workload, "node");
        assert_eq!(node("reserved:remote-node").namespace, common::CLUSTER_GROUP);
    }

    #[test]
    fn guesses_workloads() {
        assert_eq!(guess_workload("api-7d9f8b6c5d-x2k4q"), "Workload/api");
        assert_eq!(guess_workload("db-0"), "Workload/db");
        assert_eq!(guess_workload("cilium-x8k2p"), "Workload/cilium");
        assert_eq!(guess_workload("standalone"), "Workload/standalone");
        assert_eq!(guess_workload("my-service"), "Workload/my-service");
    }
}
