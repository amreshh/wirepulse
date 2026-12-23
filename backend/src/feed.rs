//! What one page gets out of the stream of flows.
//!
//! A busy cluster has more flows than a browser can take, so each page gets a
//! sample. The flows it's looking for (its filter and its selection on the
//! map) come first, picked from every flow, not from the sample; what still
//! didn't fit is counted, so the page can say so.

use common::filter::Filter;
use common::flow::{flow_matches, EpIndex, Skipped, Watch};
use common::FlowEvent;

/// Most flows of one kind (any, matching, selected) sent to a page at once.
pub const MAX_FLOWS_PER_FLUSH: usize = 400;
/// Longest filter the server applies: it runs on every flow. With a longer
/// one a page still filters, but only the sample it gets.
const MAX_FILTER: usize = 4096;

#[derive(Default)]
pub struct Feed {
    watch: Watch,
    filter: Filter,
    /// Newest flow id this page has been told about, sent or skipped.
    pub covered: u64,
}

impl Feed {
    /// `keep`: how many flows of a kind the page keeps.
    pub fn new(keep: usize, covered: u64) -> Self {
        Self { watch: Watch { keep, ..Watch::default() }, filter: Filter::default(), covered }
    }

    /// Takes what the page is looking for now. Returns whether older flows
    /// may match that didn't before. The same selection with other pods only
    /// means that the map changed.
    pub fn set(&mut self, watch: Watch) -> bool {
        let key = |w: &Watch| w.scope.as_ref().map(|s| s.key.clone());
        let changed =
            watch.filter != self.watch.filter || key(&watch) != key(&self.watch) || watch.keep > self.watch.keep;
        self.filter = if watch.filter.len() <= MAX_FILTER { Filter::parse(&watch.filter) } else { Filter::default() };
        self.watch = watch;
        changed && self.wants_some()
    }

    pub fn keep(&self) -> usize {
        self.watch.keep
    }

    /// Whether the page is looking for some flows more than for others.
    pub fn wants_some(&self) -> bool {
        !self.filter.is_empty() || self.watch.scope.is_some()
    }

    /// Whether `f` passes the filter, and whether it's also in the selection.
    fn check(&self, f: &FlowEvent, ix: &EpIndex) -> (bool, bool) {
        let passes = flow_matches(&self.filter, ix, f);
        (passes, passes && self.watch.scope.as_ref().is_some_and(|s| s.contains(f)))
    }

    /// Whether the page is looking for `f`.
    pub fn wants(&self, f: &FlowEvent, ix: &EpIndex) -> bool {
        let (passes, in_scope) = self.check(f, ix);
        (passes && !self.filter.is_empty()) || in_scope
    }

    /// Picks what to send of `flows` (oldest first): the newest of each kind.
    /// Leaves out flows the page has been told about already.
    pub fn select<'a>(&mut self, flows: &'a [FlowEvent], ix: &EpIndex) -> (Vec<&'a FlowEvent>, Skipped) {
        let (has_filter, has_scope) = (!self.filter.is_empty(), self.watch.scope.is_some());
        let (mut any, mut matching, mut scoped) = (0, 0, 0);
        let mut skipped =
            Skipped { matching: has_filter.then_some(0), scoped: has_scope.then_some(0), ..Skipped::default() };
        let mut picked = Vec::new();
        for f in flows.iter().rev().take_while(|f| f.id > self.covered) {
            let (passes, in_scope) = if has_filter || has_scope { self.check(f, ix) } else { (true, false) };
            let is_match = has_filter && passes;
            if any < MAX_FLOWS_PER_FLUSH
                || (is_match && matching < MAX_FLOWS_PER_FLUSH)
                || (in_scope && scoped < MAX_FLOWS_PER_FLUSH)
            {
                any += 1;
                matching += usize::from(is_match);
                scoped += usize::from(in_scope);
                picked.push(f);
            } else {
                skipped.total += 1;
                skipped.matching = skipped.matching.map(|n| n + u64::from(is_match));
                skipped.scoped = skipped.scoped.map(|n| n + u64::from(in_scope));
            }
        }
        picked.reverse();
        self.covered = flows.last().map_or(self.covered, |f| f.id.max(self.covered));
        (picked, skipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::flow::Scope;
    use common::Verdict;

    /// Flows 1 to `n`; those in `drops` were dropped, and come from `ns/rare`.
    fn flows(n: u64, drops: &[u64]) -> Vec<FlowEvent> {
        (1..=n)
            .map(|id| {
                let rare = drops.contains(&id);
                FlowEvent {
                    id,
                    source: if rare { "ns/rare" } else { "ns/busy" }.into(),
                    destination: "ns/x".into(),
                    verdict: if rare { Verdict::Dropped } else { Verdict::Forwarded },
                    ..Default::default()
                }
            })
            .collect()
    }

    fn filter(f: &str) -> Watch {
        Watch { filter: f.into(), ..Watch::default() }
    }

    fn scope(pod: &str) -> Scope {
        Scope { key: pod.into(), label: pod.into(), ids: [pod.to_string()].into(), peer: None }
    }

    #[test]
    fn a_sample_without_a_filter() {
        let mut feed = Feed::new(1000, 0);
        let all = flows(1000, &[1]);
        let (sent, skipped) = feed.select(&all, &EpIndex::default());
        assert_eq!((sent[0].id, sent[sent.len() - 1].id, sent.len()), (601, 1000, 400), "the newest, in order");
        assert_eq!(skipped, Skipped { total: 600, ..Skipped::default() });
        // Nothing twice.
        assert!(feed.select(&all, &EpIndex::default()).0.is_empty());
    }

    #[test]
    fn matching_flows_come_first() {
        let mut feed = Feed::new(1000, 0);
        assert!(feed.set(filter("verdict=dropped")));
        let (sent, skipped) = {
            let all = flows(5000, &[1, 2500]);
            let (sent, skipped) = feed.select(&all, &EpIndex::default());
            (sent.iter().map(|f| f.id).collect::<Vec<_>>(), skipped)
        };
        assert_eq!(sent[..3], [1, 2500, 4601], "both drops, then the sample");
        assert_eq!(sent.len(), 402);
        assert_eq!((skipped.total, skipped.matching, skipped.scoped), (4598, Some(0), None));
    }

    #[test]
    fn too_many_matches_are_counted() {
        let mut feed = Feed::new(1000, 0);
        feed.set(filter("ns=ns"));
        let all = flows(1000, &[]);
        let (sent, skipped) = feed.select(&all, &EpIndex::default());
        assert_eq!((sent.len(), skipped.matching), (400, Some(600)));
    }

    #[test]
    fn the_selection_comes_first_too() {
        let mut feed = Feed::new(1000, 0);
        assert!(feed.set(Watch { scope: Some(scope("ns/rare")), ..Watch::default() }));
        let all = flows(2000, &[3]);
        let (sent, skipped) = feed.select(&all, &EpIndex::default());
        assert_eq!(sent[0].id, 3);
        assert_eq!((skipped.matching, skipped.scoped), (None, Some(0)));
        // With a filter it has to pass that as well.
        let mut feed = Feed::new(1000, 0);
        feed.set(Watch { scope: Some(scope("ns/rare")), ..filter("verdict=forwarded") });
        assert_eq!(feed.select(&all, &EpIndex::default()).0[0].id, 1601);
        assert!(!feed.wants(&all[2], &EpIndex::default()));
    }

    #[test]
    fn when_to_look_back() {
        let mut feed = Feed::new(1000, 0);
        assert!(!feed.set(Watch { keep: 1000, ..Watch::default() }), "nothing in particular");
        assert!(feed.set(Watch { keep: 1000, ..filter("ns=a") }));
        assert!(!feed.set(Watch { keep: 1000, ..filter("ns=a") }), "the same again");
        assert!(feed.set(Watch { keep: 5000, ..filter("ns=a") }), "room for more");
        let mut s = scope("ns/a");
        assert!(feed.set(Watch { keep: 5000, scope: Some(s.clone()), ..filter("ns=a") }));
        s.ids.insert("ns/b".into());
        assert!(!feed.set(Watch { keep: 5000, scope: Some(s), ..filter("ns=a") }), "only the map changed");
        assert!(!feed.set(filter(&"x".repeat(MAX_FILTER + 1))), "too long to apply");
    }
}
