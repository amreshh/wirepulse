//! Turns individual flows into per-edge rates.

use common::{Edge, FlowEvent, Verdict};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

/// Edges with no traffic for this long are removed from the map.
const EDGE_TTL: Duration = Duration::from_secs(300);
const MAX_PORTS: usize = 6;
/// Where Linux starts to pick clients' ports from.
const FIRST_CLIENT_PORT: u32 = 32768;
/// Labels kept for an end of an edge that isn't a pod: `world` can have one
/// for every CIDR and DNS name a policy mentions.
const MAX_LABELS: usize = 16;
/// With that many, a new one only takes the place of one that no flow had for
/// this long. Otherwise a pod with more peers would swap them all the time,
/// and every page would get the edge again.
const LABEL_TTL: Duration = Duration::from_secs(60);
/// Weight of the newest sample in the exponential moving average.
const ALPHA: f32 = 0.4;

struct Acc {
    fwd: u64,
    drop: u64,
    prev_fwd: u64,
    prev_drop: u64,
    rate_fwd: f32,
    rate_drop: f32,
    ports: BTreeSet<String>,
    last_seen: Instant,
    from_labels: Vec<(String, Instant)>,
    to_labels: Vec<(String, Instant)>,
}

/// Adds the labels of `id` to `kept` (with when a flow last had them), unless
/// it's a pod: the pages know the pods' labels.
fn keep_labels(kept: &mut Vec<(String, Instant)>, id: &str, labels: &[String]) {
    if id.contains('/') {
        return;
    }
    let now = Instant::now();
    for l in labels {
        if let Some((_, seen)) = kept.iter_mut().find(|(k, _)| k == l) {
            *seen = now;
        } else if kept.len() < MAX_LABELS {
            kept.push((l.clone(), now));
        } else if let Some(old) = kept.iter_mut().min_by_key(|(_, seen)| *seen) {
            if now.duration_since(old.1) >= LABEL_TTL {
                *old = (l.clone(), now);
            }
        }
    }
}

pub struct FlowAggregator {
    edges: HashMap<(String, String), Acc>,
    /// Workload names Hubble reported for endpoints, used for pods the
    /// Kubernetes inventory does not know (yet, or any more).
    pub workloads: HashMap<String, String>,
    last_tick: Instant,
}

impl Default for FlowAggregator {
    fn default() -> Self {
        Self { edges: HashMap::new(), workloads: HashMap::new(), last_tick: Instant::now() }
    }
}

impl FlowAggregator {
    /// Counts a flow; `src_labels` and `dst_labels` are its endpoints'.
    pub fn record(&mut self, ev: &FlowEvent, src_labels: &[String], dst_labels: &[String]) {
        let dropped = matches!(ev.verdict, Verdict::Dropped | Verdict::Error);
        let reply = ev.is_reply.unwrap_or_else(|| self.looks_like_reply(ev));
        // Replies would draw every connection twice, in both directions. A
        // dropped one still counts, for the connection it belongs to; Hubble
        // never says that a drop was a reply.
        if reply && !dropped {
            return;
        }
        if !ev.src_workload.is_empty() {
            self.workloads.insert(ev.source.clone(), ev.src_workload.clone());
        }
        if !ev.dst_workload.is_empty() {
            self.workloads.insert(ev.destination.clone(), ev.dst_workload.clone());
        }
        let (from, to, port) =
            if reply { (&ev.destination, &ev.source, ev.src_port) } else { (&ev.source, &ev.destination, ev.dst_port) };
        let acc = self.edges.entry((from.clone(), to.clone())).or_insert_with(|| Acc {
            fwd: 0,
            drop: 0,
            prev_fwd: 0,
            prev_drop: 0,
            rate_fwd: 0.0,
            rate_drop: 0.0,
            ports: BTreeSet::new(),
            last_seen: Instant::now(),
            from_labels: Vec::new(),
            to_labels: Vec::new(),
        });
        let (from_labels, to_labels) = if reply { (dst_labels, src_labels) } else { (src_labels, dst_labels) };
        keep_labels(&mut acc.from_labels, from, from_labels);
        keep_labels(&mut acc.to_labels, to, to_labels);
        if dropped {
            acc.drop += 1;
        } else {
            acc.fwd += 1;
        }
        acc.last_seen = Instant::now();
        if port > 0 && acc.ports.len() < MAX_PORTS {
            acc.ports.insert(format!("{}/{port}", ev.protocol));
        }
    }

    /// Best guess for a flow Hubble couldn't tell the direction of: drops, and
    /// what Cilium saw before it looked the connection up (such as packets
    /// from an overlay, with monitor aggregation off).
    fn looks_like_reply(&self, ev: &FlowEvent) -> bool {
        // Only a connection's first packet has SYN without ACK, and only the
        // answer to it has both.
        if ev.tcp_flags.split(' ').any(|f| f == "SYN") {
            return ev.tcp_flags.split(' ').any(|f| f == "ACK");
        }
        if ev.src_port == 0 || ev.dst_port == 0 {
            return false;
        }
        let serves = |from: &str, to: &str, port: u32| {
            self.edges
                .get(&(from.to_string(), to.to_string()))
                .is_some_and(|a| a.ports.contains(&format!("{}/{port}", ev.protocol)))
        };
        // From a port the other side is known to connect to.
        if serves(&ev.destination, &ev.source, ev.src_port) {
            return !serves(&ev.source, &ev.destination, ev.dst_port);
        }
        ev.src_port < FIRST_CLIENT_PORT && ev.dst_port >= FIRST_CLIENT_PORT
    }

    /// Updates the moving averages and drops expired edges. The averages
    /// assume evenly spaced samples, so only the publish loop calls this;
    /// reading the graph (`edges`) never does.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().max(0.05);
        self.last_tick = now;
        self.edges.retain(|_, a| now.duration_since(a.last_seen) < EDGE_TTL);

        for a in self.edges.values_mut() {
            let inst_f = (a.fwd - a.prev_fwd) as f32 / dt;
            let inst_d = (a.drop - a.prev_drop) as f32 / dt;
            a.prev_fwd = a.fwd;
            a.prev_drop = a.drop;
            a.rate_fwd = ALPHA * inst_f + (1.0 - ALPHA) * a.rate_fwd;
            a.rate_drop = ALPHA * inst_d + (1.0 - ALPHA) * a.rate_drop;
            // Snap tiny tails to zero so idle edges read as idle.
            if a.rate_fwd < 0.005 {
                a.rate_fwd = 0.0;
            }
            if a.rate_drop < 0.005 {
                a.rate_drop = 0.0;
            }
        }

        // Workload names are only looked up for endpoints that have edges;
        // forget the rest so pod churn doesn't grow this forever.
        let live: HashSet<&str> = self.edges.keys().flat_map(|(s, t)| [s.as_str(), t.as_str()]).collect();
        self.workloads.retain(|id, _| live.contains(id.as_str()));
    }

    /// The current edges, with the rates from the last `tick`.
    pub fn edges(&self) -> Vec<Edge> {
        // More digits only make the messages longer.
        let round = |rate: f32| (rate * 1000.0).round() / 1000.0;
        let now = Instant::now();
        self.edges
            .iter()
            .map(|((s, t), a)| Edge {
                source: s.clone(),
                target: t.clone(),
                flows_per_sec: round(a.rate_fwd),
                drops_per_sec: round(a.rate_drop),
                total_flows: a.fwd,
                total_drops: a.drop,
                ports: a.ports.iter().cloned().collect(),
                idle_secs: now.duration_since(a.last_seen).as_secs() as u32,
                src_labels: a.from_labels.iter().map(|(l, _)| l.clone()).collect(),
                dst_labels: a.to_labels.iter().map(|(l, _)| l.clone()).collect(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(s: &str, d: &str, v: Verdict, reply: bool) -> FlowEvent {
        FlowEvent {
            source: s.into(),
            destination: d.into(),
            protocol: "TCP".into(),
            dst_port: 80,
            verdict: v,
            is_reply: Some(reply),
            ..Default::default()
        }
    }

    #[test]
    fn counts_and_skips_replies() {
        let mut a = FlowAggregator::default();
        for _ in 0..10 {
            a.record(&ev("a/1", "b/1", Verdict::Forwarded, false), &[], &[]);
            a.record(&ev("b/1", "a/1", Verdict::Forwarded, true), &[], &[]);
        }
        a.record(&ev("a/1", "b/1", Verdict::Dropped, false), &[], &[]);
        a.tick();
        let edges = a.edges();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].total_flows, 10);
        assert_eq!(edges[0].total_drops, 1);
        assert_eq!(edges[0].ports, vec!["TCP/80".to_string()]);
        assert!(edges[0].flows_per_sec > 0.0);
        // Reading the edges leaves the rates alone.
        let r0 = edges[0].flows_per_sec;
        assert_eq!(a.edges()[0].flows_per_sec, r0);
        // No new traffic: the rate decays.
        a.tick();
        assert!(a.edges()[0].flows_per_sec < r0);
    }

    #[test]
    fn guesses_the_direction_hubble_did_not_know() {
        let unknown = |s: &str, d: &str, ports: (u32, u32), flags: &str, v: Verdict| FlowEvent {
            src_port: ports.0,
            dst_port: ports.1,
            tcp_flags: flags.into(),
            is_reply: None,
            ..ev(s, d, v, false)
        };
        let edges = |evs: &[FlowEvent]| {
            let mut a = FlowAggregator::default();
            evs.iter().for_each(|e| a.record(e, &[], &[]));
            let mut v: Vec<_> = a
                .edges()
                .into_iter()
                .map(|e| (e.source, e.target, e.total_flows, e.total_drops, e.ports.join(" ")))
                .collect();
            v.sort();
            v
        };
        let edge = |s: &str, d: &str, f, n, p: &str| (s.to_string(), d.to_string(), f, n, p.to_string());
        let (fwd, drop) = (Verdict::Forwarded, Verdict::Dropped);

        // A request is drawn, its answers aren't.
        assert_eq!(edges(&[unknown("c", "s", (40000, 80), "ACK", fwd)]), [edge("c", "s", 1, 0, "TCP/80")]);
        assert!(edges(&[unknown("s", "c", (80, 40000), "ACK PSH", fwd)]).is_empty());
        assert!(edges(&[unknown("s", "c", (50000, 40000), "SYN ACK", fwd)]).is_empty());
        // The flags decide, whatever the ports say.
        assert_eq!(edges(&[unknown("c", "s", (80, 40000), "SYN", fwd)]), [edge("c", "s", 1, 0, "TCP/40000")]);
        // A drop always counts; that of an answer for the connection it's part of.
        assert_eq!(edges(&[unknown("c", "s", (40000, 80), "SYN", drop)]), [edge("c", "s", 0, 1, "TCP/80")]);
        assert_eq!(edges(&[unknown("s", "c", (80, 40000), "ACK", drop)]), [edge("c", "s", 0, 1, "TCP/80")]);
        // A high port that the other side is known to connect to.
        let request = FlowEvent { dst_port: 50051, ..ev("c", "s", fwd, false) };
        assert_eq!(
            edges(&[request, unknown("s", "c", (50051, 40000), "ACK", fwd)]),
            [edge("c", "s", 1, 0, "TCP/50051")]
        );
        // Without ports (ICMP) there's nothing to go by.
        assert_eq!(edges(&[unknown("a", "b", (0, 0), "", drop)]), [edge("a", "b", 0, 1, "")]);
    }

    #[test]
    fn keeps_the_labels_ids_do_not_tell() {
        let labels = |l: &[&str]| l.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        let (web, cp) = (labels(&["k8s:app=web"]), labels(&["reserved:kube-apiserver", "reserved:remote-node"]));
        let mut a = FlowAggregator::default();
        a.record(&ev("a/1", "node:cp-1", Verdict::Forwarded, false), &web, &cp);
        // A dropped reply counts for the same connection, the other way round.
        let reply = FlowEvent { src_port: 80, dst_port: 40000, ..ev("node:cp-1", "a/1", Verdict::Dropped, true) };
        a.record(&reply, &cp, &web);
        let e = &a.edges()[0];
        assert_eq!((e.total_flows, e.total_drops), (1, 1));
        assert_eq!((&e.src_labels, &e.dst_labels), (&vec![], &cp), "the pages know a pod's");
    }

    #[test]
    fn labels_in_use_are_not_swapped() {
        let mut a = FlowAggregator::default();
        let to = |a: &mut FlowAggregator, cidr: usize| {
            let world = [format!("cidr:10.0.0.{cidr}/32")];
            a.record(&ev("a/1", "reserved:world", Verdict::Forwarded, false), &[], &world);
            a.edges()[0].dst_labels.clone()
        };
        (0..MAX_LABELS).for_each(|i| drop(to(&mut a, i)));
        let full = to(&mut a, 0);
        assert_eq!(full.len(), MAX_LABELS);
        assert_eq!(to(&mut a, 99), full, "no room, and all of them are recent");
        // One wasn't used for a while.
        let Some(long_ago) = Instant::now().checked_sub(LABEL_TTL) else {
            return; // clock too close to boot
        };
        a.edges.values_mut().for_each(|e| e.to_labels[3].1 = long_ago);
        let after = to(&mut a, 99);
        assert_eq!(after[3], "cidr:10.0.0.99/32");
        assert_eq!((&after[..3], &after[4..]), (&full[..3], &full[4..]));
    }

    #[test]
    fn forgets_workloads_with_their_edges() {
        let mut a = FlowAggregator::default();
        let mut e = ev("a/1", "b/1", Verdict::Forwarded, false);
        e.src_workload = "Deployment/a".into();
        e.dst_workload = "Deployment/b".into();
        a.record(&e, &[], &[]);
        a.tick();
        assert_eq!(a.workloads.len(), 2);
        let Some(long_ago) = Instant::now().checked_sub(EDGE_TTL + Duration::from_secs(1)) else {
            return; // clock too close to boot to fake an old edge
        };
        for acc in a.edges.values_mut() {
            acc.last_seen = long_ago;
        }
        a.tick();
        assert!(a.edges().is_empty());
        assert!(a.workloads.is_empty());
    }
}
