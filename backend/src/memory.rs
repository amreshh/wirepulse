//! How much memory the flow history may take.
//!
//! In a container the kernel kills the server when it goes over the memory
//! limit, and a long `--flow-history` alone can get there. So the history
//! gets at most half of the limit.

use common::{EndpointDetail, FlowDetail};
use std::mem::size_of;

/// About what one flow takes (labels are most of it).
const FLOW_BYTES: usize = 3 * 1024;

/// Bytes the history may take; `None` without a limit.
pub fn history_budget() -> Option<usize> {
    // cgroup v2, then v1.
    ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"]
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| parse_limit(&s))
        .map(|limit| limit / 2)
}

/// `max` (v2) and a number near 2^63 (v1) mean there's no limit.
fn parse_limit(s: &str) -> Option<usize> {
    s.trim().parse::<u64>().ok().filter(|n| *n < 1 << 60).and_then(|n| usize::try_from(n).ok())
}

/// `history` flows, or as many as normally fit in `budget`.
pub fn fit(history: u32, budget: Option<usize>) -> u32 {
    let most = budget.map_or(u32::MAX, |b| u32::try_from(b / FLOW_BYTES).unwrap_or(u32::MAX));
    history.min(most.max(1))
}

/// Roughly the memory a flow takes: the struct and its text. The labels count
/// in full, though flows share them: rather too much than too little.
pub fn flow_size(d: &FlowDetail) -> usize {
    // What an allocation costs on top of its content.
    const ALLOC: usize = 16;
    // Its UUID's place among those already seen.
    const SEEN: usize = 32;
    let text = |s: &String| if s.is_empty() { 0 } else { s.len() + ALLOC };
    let texts = |v: &Vec<String>| v.iter().map(|s| size_of::<String>() + text(s)).sum::<usize>();
    let side = |e: &EndpointDetail| {
        [&e.id, &e.namespace, &e.pod, &e.workload, &e.ip, &e.service].into_iter().map(text).sum::<usize>()
            + texts(&e.labels)
            + texts(&e.names)
    };
    let e = &d.event;
    let event = [
        &e.node, &e.source, &e.destination, &e.src_workload, &e.dst_workload, &e.protocol, &e.drop_reason,
        &e.direction, &e.l7, &e.dst_dns, &e.src_ip, &e.dst_ip, &e.tcp_flags, &e.trace_point, &d.uuid, &d.ip_version,
        &d.trace_reason, &d.interface,
    ];
    let l7 = d.l7.as_ref().map_or(0, |l| {
        [&l.kind, &l.flow_type, &l.http_method, &l.http_url, &l.http_protocol, &l.dns_query]
            .into_iter()
            .map(text)
            .sum::<usize>()
            + texts(&l.dns_ips)
            + texts(&l.dns_qtypes)
            + texts(&l.dns_cnames)
    });
    size_of::<FlowDetail>()
        + SEEN
        + event.into_iter().map(text).sum::<usize>()
        + [&e.policies, &d.allowed_by, &d.denied_by].into_iter().map(texts).sum::<usize>()
        + side(&d.source)
        + side(&d.destination)
        + l7
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits() {
        assert_eq!(parse_limit("536870912\n"), Some(512 << 20));
        assert_eq!(parse_limit("max\n"), None);
        assert_eq!(parse_limit("9223372036854771712"), None, "cgroup v1 without a limit");
    }

    #[test]
    fn a_long_history_is_cut_to_fit() {
        let budget = Some(256 << 20);
        assert_eq!(fit(5_000, budget), 5_000);
        assert_eq!(fit(1_000_000, budget), 87_381);
        assert_eq!(fit(1_000_000, None), 1_000_000);
    }

    #[test]
    fn labels_count() {
        let mut d = FlowDetail::default();
        let empty = flow_size(&d);
        d.source.labels = vec!["x".repeat(100); 20];
        assert!(flow_size(&d) >= empty + 2000);
    }
}
