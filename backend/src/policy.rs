//! CiliumNetworkPolicy, CiliumClusterwideNetworkPolicy and NetworkPolicy:
//! listing, summarising, and working out which pods each one selects.

use crate::state::{AppState, Inventory, JsonBody, Source};
use common::selector::LabelSelector;
use common::{Direction, PolicyInfo, PolicyKind};
use kube::api::{ApiResource, DynamicObject, GroupVersionKind, ListParams};
use kube::{Api, Client};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::MissedTickBehavior;
use tracing::warn;

const TYPES: [(PolicyKind, &str, &str, &str); 3] = [
    (PolicyKind::CiliumNetworkPolicy, "cilium.io", "v2", "CiliumNetworkPolicy"),
    (PolicyKind::CiliumClusterwideNetworkPolicy, "cilium.io", "v2", "CiliumClusterwideNetworkPolicy"),
    (PolicyKind::NetworkPolicy, "networking.k8s.io", "v1", "NetworkPolicy"),
];

/// The policies are listed every `LIST_ROUNDS` rounds.
const ROUND: Duration = Duration::from_secs(3);
const LIST_ROUNDS: u32 = 5;
/// How long one list may take: without an answer, the policies shown get old.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn refresh_loop(client: Client, state: Arc<AppState>) {
    // Pod selection needs the inventory; give the watchers a moment first.
    state.wait_for_inventory().await;
    let mut tick = tokio::time::interval(ROUND);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut lists = Lists::default();
    let mut round: u32 = 0;
    loop {
        tick.tick().await;
        let list = round.is_multiple_of(LIST_ROUNDS);
        let problem = if list { Some(lists.update(load_all(&client).await)) } else { None };
        // What the selectors match comes in during the first seconds: the
        // pods and, with Cilium's config, the cluster's name.
        if list || round < LIST_ROUNDS {
            let inv = state.inventory.read().unwrap();
            store(&state, lists.objects(), &inv);
        }
        if let Some(problem) = problem {
            let read = lists.all_read();
            state.update_health(|h| {
                h.policies_read = read;
                h.set(Source::Policies, problem);
            });
        }
        round = round.wrapping_add(1);
    }
}

/// The last list of each type that worked. One that fails later (the API
/// server is away, RBAC changed) must not look like its policies are gone.
#[derive(Default)]
struct Lists([Option<Vec<Value>>; TYPES.len()]);

impl Lists {
    /// Takes the new lists. `Err` says which failed and why.
    fn update(&mut self, new: [Result<Vec<Value>, String>; TYPES.len()]) -> Result<(), String> {
        let mut problems = Vec::new();
        for ((list, new), (_, _, _, name)) in self.0.iter_mut().zip(new).zip(TYPES) {
            match new {
                Ok(objects) => *list = Some(objects),
                Err(e) => {
                    let shown = if list.is_some() { "showing the last ones read" } else { "none read yet" };
                    problems.push(format!("listing {name} ({shown}): {e}"));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("\n"))
        }
    }

    /// Whether every type has been listed at least once.
    fn all_read(&self) -> bool {
        self.0.iter().all(Option::is_some)
    }

    fn objects(&self) -> Vec<(PolicyKind, Value)> {
        let lists = self.0.iter().zip(TYPES);
        lists.flat_map(|(l, (kind, ..))| l.iter().flatten().map(move |o| (kind, o.clone()))).collect()
    }
}

/// Saves the policies, and their objects for the YAML view.
pub fn store(state: &AppState, objects: Vec<(PolicyKind, Value)>, inv: &Inventory) -> Vec<PolicyInfo> {
    let mut policies = Vec::with_capacity(objects.len());
    let mut by_key = HashMap::with_capacity(objects.len());
    for (kind, o) in objects {
        if let Some(p) = parse(kind, &o, inv) {
            by_key.insert(p.key(), o);
            policies.push(p);
        }
    }
    policies.sort_by(|a, b| {
        (a.namespace.as_deref().unwrap_or(""), &a.name).cmp(&(b.namespace.as_deref().unwrap_or(""), &b.name))
    });
    *state.policy_objects.write().unwrap() = by_key;
    *state.policies.write().unwrap() = JsonBody::new(&policies);
    policies
}

/// Lists every policy type, in the order of `TYPES`. There are none of a type
/// whose CRD is missing.
async fn load_all(client: &Client) -> [Result<Vec<Value>, String>; TYPES.len()] {
    let [a, b, c] = TYPES.map(|(_, group, version, kind)| load(client, group, version, kind));
    let (a, b, c) = tokio::join!(a, b, c);
    [a, b, c]
}

async fn load(client: &Client, group: &str, version: &str, kind: &str) -> Result<Vec<Value>, String> {
    let ar = ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind));
    let api: Api<DynamicObject> = Api::all_with(client.clone(), &ar);
    let list = match tokio::time::timeout(LIST_TIMEOUT, api.list(&ListParams::default())).await {
        Ok(Ok(list)) => list,
        Ok(Err(kube::Error::Api(s))) if s.is_not_found() => return Ok(Vec::new()),
        Ok(Err(e)) => {
            warn!(error = %e, kind, "listing policies failed");
            return Err(crate::k8s::reason(&e));
        }
        Err(_) => {
            warn!(kind, "listing policies timed out");
            return Err("timed out".into());
        }
    };
    let objects = list.items.iter().filter_map(|o| serde_json::to_value(o).ok());
    Ok(objects
        .map(|mut v| {
            // List items come without apiVersion/kind.
            v["apiVersion"] = Value::String(ar.api_version.clone());
            v["kind"] = Value::String(ar.kind.clone());
            v
        })
        .collect())
}

fn rules<'a>(spec: &'a Value, key: &str) -> &'a [Value] {
    spec.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Whether a rule's field is missing or an empty list.
fn unset(rule: &Value, key: &str) -> bool {
    rule.get(key).is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty))
}

/// One direction of a NetworkPolicy. `peers` is the rules' `from` or `to`.
fn netpol_direction(spec: &Value, policy_type: &str, key: &str, peers: &str) -> Direction {
    let rules = rules(spec, key);
    let types = self::rules(spec, "policyTypes");
    let covered = if types.is_empty() {
        // The default: ingress always, egress when there are rules for it.
        policy_type == "Ingress" || !rules.is_empty()
    } else {
        types.iter().any(|t| t.as_str() == Some(policy_type))
    };
    if !covered {
        return Direction::default();
    }
    Direction {
        allow: rules.len() as u32,
        deny: 0,
        isolates: true,
        // No peers means any peer, no ports any port.
        allows_all: rules.iter().any(|r| unset(r, peers) && unset(r, "ports")),
    }
}

/// One direction of a Cilium rule. `entities` is `fromEntities` or
/// `toEntities`.
fn cilium_direction(rule: &Value, key: &str, entities: &str) -> Direction {
    // A rule without any field matches nothing (in a NetworkPolicy, it's
    // everything). It's the way to write a default deny.
    let matches_some = |r: &&Value| r.as_object().is_some_and(|o| o.keys().any(|k| !unset(r, k)));
    let (allow, deny) = (rules(rule, key), rules(rule, &format!("{key}Deny")));
    let everything = |r: &Value| {
        rules(r, entities).iter().any(|e| e.as_str() == Some("all"))
            && r.as_object().is_some_and(|o| o.keys().all(|k| k == entities || unset(r, k)))
    };
    Direction {
        allow: allow.iter().filter(matches_some).count() as u32,
        deny: deny.iter().filter(matches_some).count() as u32,
        isolates: rule
            .pointer(&format!("/enableDefaultDeny/{key}"))
            .and_then(Value::as_bool)
            .unwrap_or(!allow.is_empty() || !deny.is_empty()),
        allows_all: allow.iter().any(everything),
    }
}

/// Two rules of one policy together.
fn add(a: Direction, b: Direction) -> Direction {
    Direction {
        allow: a.allow + b.allow,
        deny: a.deny + b.deny,
        isolates: a.isolates || b.isolates,
        allows_all: a.allows_all || b.allows_all,
    }
}

fn selector(v: Option<&Value>) -> Option<LabelSelector> {
    serde_json::from_value(v?.clone()).ok()
}

pub fn parse(kind: PolicyKind, obj: &Value, inv: &Inventory) -> Option<PolicyInfo> {
    let meta = obj.get("metadata")?;
    let name = meta.get("name")?.as_str()?.to_string();
    let namespace = match kind {
        PolicyKind::CiliumClusterwideNetworkPolicy => None,
        _ => meta.get("namespace").and_then(Value::as_str).map(String::from),
    };

    let mut endpoint_selectors = Vec::new();
    let mut node_selectors = Vec::new();
    let (mut ingress, mut egress) = (Direction::default(), Direction::default());

    match kind {
        PolicyKind::NetworkPolicy => {
            let spec = obj.get("spec")?;
            endpoint_selectors.push(selector(spec.get("podSelector")).unwrap_or_default());
            ingress = netpol_direction(spec, "Ingress", "ingress", "from");
            egress = netpol_direction(spec, "Egress", "egress", "to");
        }
        _ => {
            // A Cilium policy has `spec`, `specs`, or both.
            let mut rules: Vec<&Value> = Vec::new();
            if let Some(s) = obj.get("spec").filter(|s| s.is_object()) {
                rules.push(s);
            }
            if let Some(a) = obj.get("specs").and_then(Value::as_array) {
                rules.extend(a.iter());
            }
            for r in rules {
                if let Some(s) = selector(r.get("endpointSelector")) {
                    endpoint_selectors.push(s);
                } else if let Some(s) = selector(r.get("nodeSelector")) {
                    node_selectors.push(s);
                }
                ingress = add(ingress, cilium_direction(r, "ingress", "fromEntities"));
                egress = add(egress, cilium_direction(r, "egress", "toEntities"));
            }
        }
    }

    let mut selected: Vec<String> = inv
        .labels
        .iter()
        .filter(|(id, _)| match &namespace {
            Some(ns) => id.split_once('/').is_some_and(|(n, _)| n == ns),
            None => true,
        })
        .filter(|(_, l)| endpoint_selectors.iter().any(|s| s.matches(l)))
        .map(|(id, _)| id.clone())
        .collect();
    selected.sort();
    // Cilium has no endpoint for these, so nothing enforces the policy.
    let (host_network, selected) = selected.into_iter().partition(|id| inv.host_network.contains(id));

    let mut desc: Vec<String> = endpoint_selectors.iter().map(LabelSelector::describe).collect();
    desc.extend(node_selectors.iter().map(|s| format!("nodes: {}", s.describe())));

    let valid = obj
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .and_then(|c| c.iter().find(|c| c.get("type").and_then(Value::as_str) == Some("Valid")))
        .and_then(|c| c.get("status").and_then(Value::as_str))
        .map(|s| s == "True");

    Some(PolicyInfo {
        kind,
        namespace,
        name,
        ingress,
        egress,
        selector: desc.join(" | "),
        selected,
        host_network,
        host_policy: !node_selectors.is_empty(),
        valid,
        created: meta.get("creationTimestamp").and_then(Value::as_str).unwrap_or_default().to_string(),
        version: meta.get("resourceVersion").and_then(Value::as_str).unwrap_or_default().to_string(),
    })
}

/// YAML without the noise `kubectl get -o yaml` usually hides.
pub fn to_yaml(obj: &Value) -> String {
    let mut o = obj.clone();
    if let Some(m) = o.get_mut("metadata").and_then(Value::as_object_mut) {
        m.remove("managedFields");
        if let Some(a) = m.get_mut("annotations").and_then(Value::as_object_mut) {
            a.remove("kubectl.kubernetes.io/last-applied-configuration");
            if a.is_empty() {
                m.remove("annotations");
            }
        }
    }
    serde_yaml_ng::to_string(&o).unwrap_or_else(|e| format!("# could not render: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_list_keeps_the_last_one() {
        let ok = |names: &[&str]| -> Result<Vec<Value>, String> {
            Ok(names.iter().map(|n| serde_json::json!({"metadata": {"name": n}, "spec": {}})).collect())
        };
        let names = |l: &Lists| {
            let objects = l.objects();
            objects.iter().map(|(_, o)| o["metadata"]["name"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        let mut l = Lists::default();
        let problem = l.update([ok(&["a", "b"]), Err("forbidden".into()), ok(&["n"])]).unwrap_err();
        assert_eq!(problem, "listing CiliumClusterwideNetworkPolicy (none read yet): forbidden");
        assert_eq!(names(&l), ["a", "b", "n"], "the others still show");
        assert!(!l.all_read());
        assert_eq!(l.objects()[2].0, PolicyKind::NetworkPolicy);
        let problem = l.update([Err("away".into()), ok(&["c"]), ok(&[])]).unwrap_err();
        assert_eq!(problem, "listing CiliumNetworkPolicy (showing the last ones read): away");
        assert_eq!(names(&l), ["a", "b", "c"], "deleted ones do go");
        assert!(l.all_read(), "each of them once");
        assert_eq!(l.update([ok(&["a"]), ok(&["c"]), ok(&[])]), Ok(()));
        assert_eq!(names(&l), ["a", "c"]);
    }
    use serde_json::json;
    use std::collections::BTreeMap;

    fn inventory() -> Inventory {
        let mk = |ns: &str, app: &str| -> BTreeMap<String, String> {
            [("app".to_string(), app.to_string()), ("io.kubernetes.pod.namespace".to_string(), ns.to_string())].into()
        };
        let labels = [
            ("shop/web-1".to_string(), mk("shop", "web")),
            ("shop/db-0".to_string(), mk("shop", "db")),
            ("pay/web-1".to_string(), mk("pay", "web")),
        ];
        Inventory { labels: labels.into(), ..Default::default() }
    }

    /// What the policy with this spec does, as the UI shows it.
    fn effect(kind: PolicyKind, spec: Value) -> String {
        let o = json!({"metadata": {"name": "p", "namespace": "shop"}, "spec": spec});
        let p = parse(kind, &o, &inventory()).unwrap();
        [p.ingress.describe("in"), p.egress.describe("out")].into_iter().flatten().collect::<Vec<_>>().join("; ")
    }

    #[test]
    fn what_network_policies_do() {
        let np = |spec| effect(PolicyKind::NetworkPolicy, spec);
        // Both directions with one egress rule: all ingress is denied.
        assert_eq!(
            np(json!({"policyTypes": ["Ingress", "Egress"], "egress": [{"to": [{"podSelector": {}}]}]})),
            "in: nothing allowed; out: 1 allow"
        );
        assert_eq!(np(json!({"policyTypes": ["Ingress"], "ingress": [{}]})), "in: everything allowed");
        assert_eq!(np(json!({"policyTypes": ["Ingress"], "ingress": [{"ports": [{"port": 80}]}]})), "in: 1 allow");
        assert_eq!(np(json!({"policyTypes": ["Egress"]})), "out: nothing allowed");
        // Without policyTypes: always ingress, and egress if it has rules.
        assert_eq!(np(json!({})), "in: nothing allowed");
        assert_eq!(np(json!({"egress": [{"to": []}]})), "in: nothing allowed; out: everything allowed");
        // Rules for a direction it doesn't cover count for nothing.
        assert_eq!(np(json!({"policyTypes": ["Ingress"], "egress": [{}]})), "in: nothing allowed");
    }

    #[test]
    fn what_cilium_policies_do() {
        let cnp = |spec| effect(PolicyKind::CiliumNetworkPolicy, spec);
        // The same YAML that allows everything in a NetworkPolicy.
        assert_eq!(cnp(json!({"ingress": [{}]})), "in: nothing allowed");
        assert_eq!(cnp(json!({"ingress": [{"fromEndpoints": [{}]}]})), "in: 1 allow");
        assert_eq!(cnp(json!({"egress": [{"toEntities": ["all"]}]})), "out: everything allowed");
        assert_eq!(cnp(json!({"egress": [{"toEntities": ["all"], "toPorts": [{}]}]})), "out: 1 allow");
        assert_eq!(cnp(json!({"egressDeny": [{"toEntities": ["world"]}]})), "out: nothing allowed, 1 deny");
        assert_eq!(
            cnp(json!({"enableDefaultDeny": {"egress": false}, "egress": [{"toEntities": ["world"]}]})),
            "out: 1 allow, no default deny"
        );
        // Cilium rejects a rule without any direction.
        assert_eq!(cnp(json!({"ingress": []})), "");
    }

    #[test]
    fn host_network_pods_are_not_covered() {
        let mut inv = inventory();
        inv.host_network.insert("shop/db-0".into());
        let o = json!({"metadata": {"name": "all", "namespace": "shop"}, "spec": {"podSelector": {}}});
        let p = parse(PolicyKind::NetworkPolicy, &o, &inv).unwrap();
        assert_eq!((p.selected, p.host_network), (vec!["shop/web-1".to_string()], vec!["shop/db-0".to_string()]));
    }

    #[test]
    fn stores_the_objects_for_the_yaml_view() {
        let s = AppState::new(false, 10);
        let o = |name: &str| json!({"metadata": {"name": name, "resourceVersion": "7"}, "spec": {"nodeSelector": {}}});
        let kind = PolicyKind::CiliumClusterwideNetworkPolicy;
        store(&s, vec![(kind, o("b")), (kind, o("a"))], &inventory());
        let list: Vec<PolicyInfo> = serde_json::from_slice(&s.policies.read().unwrap().body).unwrap();
        assert_eq!(list.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(list[0].version, "7");
        assert_eq!(s.policy_objects.read().unwrap()["CCNP/-/b"], o("b"));
    }

    #[test]
    fn cnp_selects_only_its_namespace() {
        let o = json!({
            "metadata": {"name": "web", "namespace": "shop", "managedFields": [{}]},
            "spec": {"endpointSelector": {"matchLabels": {"k8s:app": "web"}},
                     "ingress": [{"fromEndpoints": [{}]}, {"fromEntities": ["host"]}],
                     "egressDeny": [{"toEntities": ["world"]}]},
            "status": {"conditions": [{"type": "Valid", "status": "True"}]}
        });
        let p = parse(PolicyKind::CiliumNetworkPolicy, &o, &inventory()).unwrap();
        assert_eq!(p.selected, vec!["shop/web-1"]);
        assert_eq!((p.ingress.allow, p.egress.deny), (2, 1));
        assert_eq!(p.valid, Some(true));
        assert!(!to_yaml(&o).contains("managedFields"));
    }

    #[test]
    fn ccnp_spans_namespaces_and_specs() {
        let o = json!({
            "metadata": {"name": "all-web"},
            "specs": [
                {"endpointSelector": {"matchLabels": {"app": "web"}}, "egress": [{}]},
                {"nodeSelector": {}, "ingress": [{}]}
            ]
        });
        let p = parse(PolicyKind::CiliumClusterwideNetworkPolicy, &o, &inventory()).unwrap();
        assert_eq!(p.selected, vec!["pay/web-1", "shop/web-1"]);
        assert!(p.host_policy);
        assert_eq!(p.namespace, None);
        assert_eq!(p.selector, "app=web | nodes: (all)");
    }

    #[test]
    fn netpol_empty_selector_selects_namespace() {
        let o = json!({
            "metadata": {"name": "deny", "namespace": "shop"},
            "spec": {"podSelector": {}, "policyTypes": ["Ingress"]}
        });
        let p = parse(PolicyKind::NetworkPolicy, &o, &inventory()).unwrap();
        assert_eq!(p.selected, vec!["shop/db-0", "shop/web-1"]);
    }
}
