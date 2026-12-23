//! What one page gets out of the stream of flows.
//!
//! A busy cluster has more flows than a browser can take, so each page gets a
//! sample. The flows it's looking for (its filter and its selection on the
//! map) come first, picked from every flow, not from the sample; what still
//! didn't fit is counted, so the page can say so.

use crate::labels::{LabelledFlow, SentLabels};
use common::filter::Filter;
use common::flow::{flow_matches, EpIndex, Skipped, Watch};
use common::FlowEvent;

/// Most flows of one kind (any, matching, selected) sent to a page at once.
pub const MAX_FLOWS_PER_FLUSH: usize = 400;
/// Longest filter the server applies: it runs on every flow. With a longer
/// one a page still filters, but only the sample it gets.
const MAX_FILTER: usize = 4096;

/// The older flows a page now also wants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LookBack {
    /// The newest flows of any kind: it keeps more of them than before.
    pub any: bool,
    /// Those it's looking for.
    pub wanted: bool,
}

#[derive(Default)]
pub struct Feed {
    watch: Watch,
    filter: Filter,
    /// Newest flow id this page has been told about, sent or skipped.
    pub covered: u64,
    /// The labels it has been told.
    pub labels: SentLabels,
}

impl Feed {
    /// `keep`: how many flows of a kind the page keeps.
    pub fn new(keep: usize, covered: u64) -> Self {
        Self { watch: Watch { keep, ..Watch::default() }, covered, ..Self::default() }
    }

    /// Takes what the page is looking for now. Returns which older flows it
    /// may want that it didn't before. The same selection with other pods only
    /// means that the map changed.
    pub fn set(&mut self, watch: Watch) -> LookBack {
        let key = |w: &Watch| w.scope.as_ref().map(|s| s.key.clone());
        let any = watch.keep > self.watch.keep;
        let changed = any || watch.filter != self.watch.filter || key(&watch) != key(&self.watch);
        self.filter = if watch.filter.len() <= MAX_FILTER { Filter::parse(&watch.filter) } else { Filter::default() };
        self.watch = watch;
        LookBack { any, wanted: changed && self.wants_some() }
    }

    pub fn keep(&self) -> usize {
        self.watch.keep
    }

    /// Whether the page is looking for some flows more than for others.
    pub fn wants_some(&self) -> bool {
        !self.filter.is_empty() || self.watch.scope.is_some()
    }

    /// Whether `f` passes the filter, and whether it's also in the selection.
    /// `src` and `dst` are the labels it came with.
    fn check(&self, f: &FlowEvent, src: &[String], dst: &[String], ix: &EpIndex) -> (bool, bool) {
        let passes = flow_matches(&self.filter, ix, f, src, dst);
        (passes, passes && self.watch.scope.as_ref().is_some_and(|s| s.contains(f)))
    }

    /// Whether the page is looking for `f`.
    pub fn wants(&self, f: &FlowEvent, src: &[String], dst: &[String], ix: &EpIndex) -> bool {
        let (passes, in_scope) = self.check(f, src, dst, ix);
        (passes && !self.filter.is_empty()) || in_scope
    }

    /// Picks what to send of `flows` (oldest first): the newest of each kind.
    /// Leaves out flows the page has been told about already.
    pub fn select<'a>(&mut self, flows: &'a [LabelledFlow], ix: &EpIndex) -> (Vec<&'a LabelledFlow>, Skipped) {
        let (has_filter, has_scope) = (!self.filter.is_empty(), self.watch.scope.is_some());
        let (mut any, mut matching, mut scoped) = (0, 0, 0);
        let mut skipped =
            Skipped { matching: has_filter.then_some(0), scoped: has_scope.then_some(0), ..Skipped::default() };
        let mut picked = Vec::new();
        for f in flows.iter().rev().take_while(|f| f.event.id > self.covered) {
            let (passes, in_scope) = if has_filter || has_scope {
                self.check(&f.event, &f.src.labels, &f.dst.labels, ix)
            } else {
                (true, false)
            };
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
        self.covered = flows.last().map_or(self.covered, |f| f.event.id.max(self.covered));
        (picked, skipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::LabelSet;
    use common::flow::Scope;
    use common::Verdict;
    use std::sync::Arc;

    /// Flows 1 to `n`; those in `drops` were dropped, and come from `ns/rare`.
    fn flows(n: u64, drops: &[u64]) -> Vec<LabelledFlow> {
        (1..=n)
            .map(|id| {
                let rare = drops.contains(&id);
                let event = FlowEvent {
                    id,
                    source: if rare { "ns/rare" } else { "ns/busy" }.into(),
                    destination: "ns/x".into(),
                    verdict: if rare { Verdict::Dropped } else { Verdict::Forwarded },
                    ..Default::default()
                };
                LabelledFlow { event, ..Default::default() }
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
        assert_eq!(
            (sent[0].event.id, sent[sent.len() - 1].event.id, sent.len()),
            (601, 1000, 400),
            "the newest, in order"
        );
        assert_eq!(skipped, Skipped { total: 600, ..Skipped::default() });
        // Nothing twice.
        assert!(feed.select(&all, &EpIndex::default()).0.is_empty());
    }

    #[test]
    fn matching_flows_come_first() {
        let mut feed = Feed::new(1000, 0);
        assert!(feed.set(filter("verdict=dropped")).wanted);
        let (sent, skipped) = {
            let all = flows(5000, &[1, 2500]);
            let (sent, skipped) = feed.select(&all, &EpIndex::default());
            (sent.iter().map(|f| f.event.id).collect::<Vec<_>>(), skipped)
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
        assert!(feed.set(Watch { scope: Some(scope("ns/rare")), ..Watch::default() }).wanted);
        let all = flows(2000, &[3]);
        let (sent, skipped) = feed.select(&all, &EpIndex::default());
        assert_eq!(sent[0].event.id, 3);
        assert_eq!((skipped.matching, skipped.scoped), (None, Some(0)));
        // With a filter it has to pass that as well.
        let mut feed = Feed::new(1000, 0);
        feed.set(Watch { scope: Some(scope("ns/rare")), ..filter("verdict=forwarded") });
        assert_eq!(feed.select(&all, &EpIndex::default()).0[0].event.id, 1601);
        assert!(!feed.wants(&all[2].event, &[], &[], &EpIndex::default()));
    }

    #[test]
    fn when_to_look_back() {
        let mut feed = Feed::new(1000, 0);
        let look = |any, wanted| LookBack { any, wanted };
        let keep = |keep, w: Watch| Watch { keep, ..w };
        assert_eq!(feed.set(keep(1000, Watch::default())), look(false, false), "nothing in particular");
        assert_eq!(feed.set(keep(2000, Watch::default())), look(true, false), "more of everything");
        assert_eq!(feed.set(keep(2000, filter("ns=a"))), look(false, true));
        assert_eq!(feed.set(keep(2000, filter("ns=a"))), look(false, false), "the same again");
        assert_eq!(feed.set(keep(5000, filter("ns=a"))), look(true, true), "room for more");
        let mut s = scope("ns/a");
        assert_eq!(feed.set(Watch { keep: 5000, scope: Some(s.clone()), ..filter("ns=a") }), look(false, true));
        s.ids.insert("ns/b".into());
        let map_changed = Watch { keep: 5000, scope: Some(s), ..filter("ns=a") };
        assert_eq!(feed.set(map_changed), look(false, false), "only the map changed");
        assert_eq!(feed.set(filter(&"x".repeat(MAX_FILTER + 1))), look(false, false), "too long to apply");
    }

    #[test]
    fn a_filter_takes_the_flows_own_labels() {
        let set = |id, l: &str| Arc::new(LabelSet { id, labels: vec![l.to_string()] });
        let mut all = flows(1000, &[]);
        // A pod no index knows any more, and the API server on a node.
        all[1].src = set(1, "k8s:app=crashed");
        all[2].event.destination = "node:cp-1".into();
        all[2].dst = set(2, "reserved:kube-apiserver");
        for (f, id) in [("label=app=crashed", 2), ("to:label=reserved:kube-apiserver", 3)] {
            let mut feed = Feed::new(1000, 0);
            feed.set(filter(f));
            let (sent, skipped) = feed.select(&all, &EpIndex::default());
            assert_eq!((sent[0].event.id, skipped.matching), (id, Some(0)), "{f}");
        }
    }
}
