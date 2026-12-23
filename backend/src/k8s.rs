//! Live inventory of namespaces and pods, kept in memory by kube-rs reflectors.

use crate::state::{AppState, Inventory, Source};
use common::{Node, NodeKind};
use futures::{Stream, StreamExt};
use k8s_openapi::api::core::v1::{Namespace, Pod, PodSpec, PodStatus};
use kube::api::ListParams;
use kube::runtime::{reflector, watcher, WatchStreamExt};
use kube::{Api, Client, Resource, ResourceExt};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Debug;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Pods that haven't finished: completed ones aren't on the map (see
/// `pod_node`), so the API server can leave them out.
const UNFINISHED_PODS: &str = "status.phase!=Succeeded,status.phase!=Failed";

/// How long a watch that failed has to go without another error before it's
/// worth checking whether it works again. It retries at most 30 s apart.
const QUIET: Duration = Duration::from_secs(90);

pub async fn run_inventory(client: Client, state: Arc<AppState>) {
    let (pods, pods_w) = reflector::store::<Pod>();
    let (nss, nss_w) = reflector::store::<Namespace>();

    let (pod_api, ns_api) = (Api::<Pod>::all(client.clone()), Api::<Namespace>::all(client));
    let pod_stream = watcher(pod_api.clone(), watcher::Config::default().fields(UNFINISHED_PODS))
        .default_backoff()
        .modify(slim_pod)
        .reflect(pods_w);
    let ns_stream = watcher(ns_api.clone(), watcher::Config::default())
        .default_backoff()
        .modify(|ns| {
            ns.metadata.managed_fields = None;
            ns.metadata.annotations = None;
        })
        .reflect(nss_w);
    tokio::spawn(drain(pod_stream, Source::Pods, QUIET, move || can_list(pod_api.clone()), state.clone()));
    tokio::spawn(drain(ns_stream, Source::Namespaces, QUIET, move || can_list(ns_api.clone()), state.clone()));

    if pods.wait_until_ready().await.is_err() || nss.wait_until_ready().await.is_err() {
        warn!("kubernetes watchers stopped before becoming ready");
        return;
    }
    info!(pods = pods.state().len(), "kubernetes inventory ready");

    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        let inv = build_inventory(&pods.state(), &nss.state(), state.cluster_name().as_deref());
        *state.inventory.write().unwrap() = inv;
        // Only now: the policies wait for it to look for their pods.
        state.update_health(|h| h.k8s_ready = true);
    }
}

/// What went wrong, for the status: the API server's own words when it
/// answered, without the rest of the answer.
pub fn reason(e: &kube::Error) -> String {
    match e {
        kube::Error::Api(s) if !s.message.is_empty() => s.message.clone(),
        e => e.to_string(),
    }
}

async fn can_list<K>(api: Api<K>) -> bool
where
    K: Clone + Debug + serde::de::DeserializeOwned,
{
    let list = tokio::time::timeout(Duration::from_secs(10), api.list(&ListParams::default().limit(1))).await;
    matches!(list, Ok(Ok(_)))
}

/// Runs a watch, and keeps `Status` up to date on whether it works.
///
/// After an error, the next event shows that it does again. But a watch that
/// only lost its connection carries on where it was, without an event until
/// something changes, which for namespaces can take days. So once no error
/// has followed for `quiet`, `works` asks the API server.
async fn drain<K, S, F>(stream: S, source: Source, quiet: Duration, works: impl Fn() -> F, state: Arc<AppState>)
where
    S: Stream<Item = Result<watcher::Event<K>, watcher::Error>>,
    F: Future<Output = bool>,
{
    let mut stream = std::pin::pin!(stream);
    let mut failing = false;
    loop {
        let item = if failing {
            match tokio::time::timeout(quiet, stream.next()).await {
                Ok(item) => item,
                Err(_) => {
                    if works().await {
                        failing = false;
                        state.update_health(|h| h.fixed(source));
                    }
                    continue;
                }
            }
        } else {
            stream.next().await
        };
        match item {
            None => return,
            // Only says that it's about to list everything again.
            Some(Ok(watcher::Event::Init)) => {}
            Some(Ok(_)) => {
                if failing {
                    failing = false;
                    state.update_health(|h| h.fixed(source));
                }
            }
            Some(Err(e)) => {
                warn!(error = %e, ?source, "kubernetes watch error");
                failing = true;
                let what = if source == Source::Pods { "pods" } else { "namespaces" };
                state.update_health(|h| h.problem(source, format!("watching {what}: {e}")));
            }
        }
    }
}

/// Keeps only what the inventory reads: labels, owners, node, service
/// account, host network, phase and IP. Every pod in the cluster is held in memory, and the
/// rest (managedFields, annotations, container specs and statuses) is most of
/// a pod's size.
fn slim_pod(p: &mut Pod) {
    p.metadata.managed_fields = None;
    p.metadata.annotations = None;
    p.spec = p.spec.take().map(|s| PodSpec {
        node_name: s.node_name,
        service_account_name: s.service_account_name,
        host_network: s.host_network,
        ..PodSpec::default()
    });
    p.status = p.status.take().map(|s| PodStatus { phase: s.phase, pod_ip: s.pod_ip, ..PodStatus::default() });
}

/// `cluster` is Cilium's name for the cluster, when it's known.
pub fn build_inventory(pods: &[Arc<Pod>], namespaces: &[Arc<Namespace>], cluster: Option<&str>) -> Inventory {
    let ns_labels: HashMap<String, BTreeMap<String, String>> =
        namespaces.iter().map(|n| (n.name_any(), n.labels().clone())).collect();
    let mut inv = Inventory::default();
    for p in pods {
        let Some(node) = pod_node(p) else { continue };
        inv.labels.insert(node.id.clone(), policy_labels(p, ns_labels.get(&node.namespace), cluster));
        if p.spec.as_ref().and_then(|s| s.host_network) == Some(true) {
            inv.host_network.insert(node.id.clone());
        }
        inv.nodes.push(node);
    }
    inv.nodes.sort_by(|a, b| a.id.cmp(&b.id));
    inv
}

fn pod_node(p: &Pod) -> Option<Node> {
    let ns = p.namespace()?;
    let name = p.name_any();
    let status = p.status.as_ref();
    let phase = status.and_then(|s| s.phase.clone()).unwrap_or_default();
    // Completed job pods would clutter the map.
    if phase == "Succeeded" || phase == "Failed" {
        return None;
    }
    Some(Node {
        id: format!("{ns}/{name}"),
        kind: NodeKind::Pod,
        workload: workload_of(p),
        namespace: ns,
        name,
        node_name: p.spec.as_ref().and_then(|s| s.node_name.clone()).unwrap_or_default(),
        ip: status.and_then(|s| s.pod_ip.clone()).unwrap_or_default(),
        phase,
    })
}

/// `Deployment/api`, `StatefulSet/db`, `DaemonSet/cilium`, `CronJob/backup`, `Pod/x`.
pub fn workload_of(p: &Pod) -> String {
    let Some(owner) = p.owner_references().iter().find(|o| o.controller == Some(true)) else {
        return format!("Pod/{}", p.name_any());
    };
    match owner.kind.as_str() {
        "ReplicaSet" => {
            if let Some(hash) = p.labels().get("pod-template-hash") {
                if let Some(base) = owner.name.strip_suffix(&format!("-{hash}")) {
                    return format!("Deployment/{base}");
                }
            }
            format!("ReplicaSet/{}", owner.name)
        }
        "Job" => match owner.name.rsplit_once('-') {
            // CronJobs name their jobs `<cronjob>-<minutes since epoch>`.
            Some((base, ts)) if ts.len() >= 8 && ts.chars().all(|c| c.is_ascii_digit()) => {
                format!("CronJob/{base}")
            }
            _ => format!("Job/{}", owner.name),
        },
        kind => format!("{kind}/{}", owner.name),
    }
}

/// Pod labels plus the synthetic labels Cilium adds to every endpoint, so
/// selectors such as `k8s:io.kubernetes.pod.namespace: shop` match.
pub fn policy_labels(
    p: &Pod,
    ns_labels: Option<&BTreeMap<String, String>>,
    cluster: Option<&str>,
) -> BTreeMap<String, String> {
    let mut l = p.labels().clone();
    let ns = p.meta().namespace.clone().unwrap_or_default();
    let sa = p.spec.as_ref().and_then(|s| s.service_account_name.clone()).unwrap_or_else(|| "default".into());
    l.insert("io.kubernetes.pod.namespace".into(), ns);
    l.insert("io.cilium.k8s.policy.serviceaccount".into(), sa);
    if let Some(c) = cluster {
        l.insert("io.cilium.k8s.policy.cluster".into(), c.into());
    }
    if let Some(nl) = ns_labels {
        for (k, v) in nl {
            l.insert(format!("io.cilium.k8s.namespace.labels.{k}"), v.clone());
        }
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};

    fn pod(name: &str, owner_kind: &str, owner: &str, hash: Option<&str>) -> Pod {
        let mut labels = BTreeMap::new();
        if let Some(h) = hash {
            labels.insert("pod-template-hash".to_string(), h.to_string());
        }
        Pod {
            metadata: ObjectMeta {
                name: Some(name.into()),
                namespace: Some("shop".into()),
                labels: Some(labels),
                owner_references: Some(vec![OwnerReference {
                    kind: owner_kind.into(),
                    name: owner.into(),
                    controller: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn reasons_are_short() {
        let status = |m: &str| Box::new(kube::core::Status::failure(m, "Forbidden").with_code(403));
        assert_eq!(reason(&kube::Error::Api(status("pods is forbidden: no"))), "pods is forbidden: no");
        assert!(!reason(&kube::Error::Api(status(""))).is_empty());
    }

    #[test]
    fn workloads() {
        assert_eq!(workload_of(&pod("api-5d8f-abcde", "ReplicaSet", "api-5d8f", Some("5d8f"))), "Deployment/api");
        assert_eq!(workload_of(&pod("db-0", "StatefulSet", "db", None)), "StatefulSet/db");
        assert_eq!(workload_of(&pod("backup-29000000-xyz", "Job", "backup-29000000", None)), "CronJob/backup");
    }

    #[test]
    fn synthetic_labels() {
        let p = pod("db-0", "StatefulSet", "db", None);
        let nl: BTreeMap<_, _> = [("team".to_string(), "core".to_string())].into();
        let l = policy_labels(&p, Some(&nl), Some("prod"));
        assert_eq!(l["io.kubernetes.pod.namespace"], "shop");
        assert_eq!(l["io.cilium.k8s.namespace.labels.team"], "core");
        assert_eq!(l["io.cilium.k8s.policy.serviceaccount"], "default");
        assert_eq!(l["io.cilium.k8s.policy.cluster"], "prod");
        assert!(!policy_labels(&p, None, None).contains_key("io.cilium.k8s.policy.cluster"), "not known yet");
    }

    fn watch_error() -> Result<watcher::Event<Pod>, watcher::Error> {
        Err(watcher::Error::NoResourceVersion)
    }

    #[tokio::test]
    async fn an_event_ends_a_watch_error() {
        let s = AppState::new(false, 10);
        s.update_health(|h| h.k8s_ready = true);
        let status = || s.status.read().unwrap().clone();
        let run = |events: Vec<Result<watcher::Event<Pod>, watcher::Error>>| {
            drain(futures::stream::iter(events), Source::Pods, QUIET, || async { false }, s.clone())
        };
        run(vec![watch_error()]).await;
        assert!(!status().k8s_connected);
        assert!(status().message.starts_with("watching pods: "), "{}", status().message);
        run(vec![watch_error(), Ok(watcher::Event::Init)]).await;
        assert!(!status().k8s_connected, "trying again isn't working again");
        run(vec![watch_error(), Ok(watcher::Event::Init), Ok(watcher::Event::InitDone)]).await;
        assert_eq!((status().k8s_connected, status().message.as_str()), (true, ""));
    }

    #[tokio::test]
    async fn a_quiet_watch_recovers_when_the_api_server_answers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let s = AppState::new(false, 10);
        s.update_health(|h| h.k8s_ready = true);
        // An error, then nothing: no namespace changes.
        let events = futures::stream::iter([watch_error()]).chain(futures::stream::pending());
        let asked = Arc::new(AtomicUsize::new(0));
        let works = {
            let asked = asked.clone();
            // The API server is still away the first time.
            move || std::future::ready(asked.fetch_add(1, Ordering::Relaxed) > 0)
        };
        let task = tokio::spawn(drain(events, Source::Namespaces, Duration::from_millis(5), works, s.clone()));
        let recovered = async {
            while asked.load(Ordering::Relaxed) < 2 || !s.status.read().unwrap().k8s_connected {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), recovered).await.expect("recovers");
        assert_eq!(s.status.read().unwrap().message, "");
        task.abort();
    }

    #[test]
    fn slimmed_pods_give_the_same_inventory() {
        use k8s_openapi::api::core::v1::{Container, PodCondition};
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::ManagedFieldsEntry;
        let mut p = pod("api-5d8f-abcde", "ReplicaSet", "api-5d8f", Some("5d8f"));
        p.metadata.annotations = Some([("big".to_string(), "x".repeat(10_000))].into());
        p.metadata.managed_fields = Some(vec![ManagedFieldsEntry::default()]);
        p.spec = Some(PodSpec {
            node_name: Some("worker-1".into()),
            service_account_name: Some("api".into()),
            host_network: Some(true),
            containers: vec![Container { name: "api".into(), ..Default::default() }],
            ..Default::default()
        });
        p.status = Some(PodStatus {
            phase: Some("Running".into()),
            pod_ip: Some("10.0.1.5".into()),
            conditions: Some(vec![PodCondition::default()]),
            ..Default::default()
        });
        let before = build_inventory(&[Arc::new(p.clone())], &[], None);
        slim_pod(&mut p);
        let after = build_inventory(&[Arc::new(p.clone())], &[], None);
        assert_eq!(before.nodes, after.nodes);
        assert_eq!(before.labels, after.labels);
        assert_eq!(before.host_network, after.host_network);
        assert!(after.host_network.contains("shop/api-5d8f-abcde"));
        assert_eq!((after.nodes[0].node_name.as_str(), after.nodes[0].ip.as_str()), ("worker-1", "10.0.1.5"));
        assert!(p.metadata.annotations.is_none() && p.metadata.managed_fields.is_none());
        assert!(p.spec.unwrap().containers.is_empty());
    }
}
