//! The label sets of the flows' endpoints.
//!
//! Hubble sends an endpoint's labels with every flow, but a cluster has only
//! so many sets of them. So the server keeps each set once, flows carry its
//! id, and a page is sent a set before the first flow that has it.

use common::{FlowEvent, LabelUpdate};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Weak};

/// Sets to hold before looking for ones no flow has any more.
const SWEEP_AT: usize = 1024;

/// One set of labels, shared by every flow that has it.
#[derive(Debug, Default, PartialEq)]
pub struct LabelSet {
    /// From the labels, so that it means the same in every server run; 0 when
    /// there are none.
    pub id: u64,
    pub labels: Vec<String>,
}

fn set_id(labels: &[String]) -> u64 {
    if labels.is_empty() {
        return 0;
    }
    let mut h = DefaultHasher::new();
    labels.hash(&mut h);
    // 53 bits: what a JavaScript number holds.
    (h.finish() >> 11).max(1)
}

/// The sets of the flows in the history.
#[derive(Default)]
pub struct LabelSets {
    sets: HashMap<u64, Arc<LabelSet>>,
    sweep_at: usize,
}

impl LabelSets {
    pub fn share(&mut self, labels: Vec<String>) -> Arc<LabelSet> {
        let id = set_id(&labels);
        if let Some(known) = self.sets.get(&id) {
            return known.clone();
        }
        // CIDR and FQDN labels come and go with the addresses.
        if self.sets.len() >= self.sweep_at.max(SWEEP_AT) {
            self.sets.retain(|_, s| Arc::strong_count(s) > 1);
            self.sweep_at = self.sets.len() * 2;
        }
        let set = Arc::new(LabelSet { id, labels });
        self.sets.insert(id, set.clone());
        set
    }
}

/// A flow with its endpoints' labels, as the feeds check it.
#[derive(Clone, Debug, Default)]
pub struct LabelledFlow {
    pub event: FlowEvent,
    pub src: Arc<LabelSet>,
    pub dst: Arc<LabelSet>,
}

/// The sets one page has.
#[derive(Default)]
pub struct SentLabels {
    sets: HashMap<u64, Weak<LabelSet>>,
    sweep_at: usize,
}

impl SentLabels {
    /// What the page needs to know before it gets `flows`.
    pub fn update<'a>(&mut self, flows: impl IntoIterator<Item = &'a LabelledFlow>) -> Option<LabelUpdate> {
        let mut update = LabelUpdate::default();
        let mut used = HashSet::new();
        for set in flows.into_iter().flat_map(|f| [&f.src, &f.dst]) {
            if set.id == 0 || !used.insert(set.id) {
                continue;
            }
            if self.sets.insert(set.id, Arc::downgrade(set)).is_none() {
                update.sets.push((set.id, set.labels.clone()));
            }
        }
        if self.sets.len() >= self.sweep_at.max(SWEEP_AT) {
            self.sets.retain(|id, s| {
                let live = s.strong_count() > 0;
                if !live {
                    update.gone.push(*id);
                }
                live
            });
            self.sweep_at = self.sets.len() * 2;
        }
        (update != LabelUpdate::default()).then_some(update)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(l: &str) -> Vec<String> {
        vec![l.to_string()]
    }

    #[test]
    fn a_set_is_kept_once() {
        let mut sets = LabelSets::default();
        let (a, b) = (sets.share(labels("k8s:app=web")), sets.share(labels("k8s:app=web")));
        assert!(Arc::ptr_eq(&a, &b));
        assert_ne!(a.id, sets.share(labels("k8s:app=db")).id);
        assert!(a.id < 1 << 53);
        assert_eq!(sets.share(Vec::new()).id, 0);
        // Sets without flows go once there are many.
        for i in 0..SWEEP_AT * 3 {
            sets.share(labels(&format!("cidr:10.0.0.{i}/32")));
        }
        assert!(sets.sets.len() <= SWEEP_AT);
        assert!(Arc::ptr_eq(&a, &sets.share(labels("k8s:app=web"))), "in use");
    }

    #[test]
    fn a_page_gets_a_set_once() {
        let mut sets = LabelSets::default();
        let mut flow = |l: &str| LabelledFlow { src: sets.share(labels(l)), ..Default::default() };
        let mut sent = SentLabels::default();
        let web = flow("k8s:app=web");
        let first = sent.update([&web, &web]).unwrap();
        assert_eq!(first, LabelUpdate { sets: vec![(web.src.id, labels("k8s:app=web"))], gone: vec![] });
        assert_eq!(sent.update([&web]), None);
        assert_eq!(sent.update([&LabelledFlow::default()]), None, "no labels");
    }

    #[test]
    fn a_page_forgets_with_the_server() {
        let set = |id: u64| Arc::new(LabelSet { id, labels: labels("x") });
        let mut sent = SentLabels::default();
        let kept = LabelledFlow { src: set(1), ..Default::default() };
        sent.update([&kept]);
        let gone: Vec<u64> = (2..=SWEEP_AT as u64)
            .flat_map(|id| sent.update([&LabelledFlow { src: set(id), ..Default::default() }]).unwrap().gone)
            .collect();
        assert!(gone.len() >= SWEEP_AT - 2 && !gone.contains(&1), "{} gone", gone.len());
        // Back again, so it's sent again.
        let back = LabelledFlow { src: set(gone[0]), ..Default::default() };
        assert_eq!(sent.update([&back]).unwrap().sets.len(), 1);
        assert_eq!(sent.update([&kept]), None);
    }
}
