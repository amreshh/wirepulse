//! Cilium agent configuration: the `cilium-config` ConfigMap plus any
//! `CiliumNodeConfig` overrides.

use crate::k8s::reason;
use crate::state::{AppState, Source};
use common::selector::LabelSelector;
use common::{config_category, ConfigEntry, ConfigView, NodeConfigOverride};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::{ApiResource, DynamicObject, GroupVersionKind, ListParams};
use kube::{Api, Client};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

/// How long an answer may take: without one, the config shown gets old.
const TIMEOUT: Duration = Duration::from_secs(30);

pub async fn refresh_loop(client: Client, state: Arc<AppState>, namespace: String, name: String) {
    let cms: Api<ConfigMap> = Api::namespaced(client.clone(), &namespace);
    let source = format!("{namespace}/{name}");
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        tick.tick().await;
        let config = async { cms.get(&name).await.map(|cm| cm.data.unwrap_or_default()).map_err(|e| reason(&e)) };
        let (config, overrides) = tokio::join!(in_time(config), in_time(load_node_configs(&client)));
        store(&state, &source, config, overrides);
    }
}

async fn in_time<T>(answer: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::time::timeout(TIMEOUT, answer).await.unwrap_or_else(|_| Err("timed out".into()))
}

/// Saves what could be read. What couldn't stays as it was, and the status
/// says why: neither is gone because it can't be read, and one can work
/// without the other.
fn store(
    state: &AppState,
    source: &str,
    config: Result<BTreeMap<String, String>, String>,
    overrides: Result<Vec<NodeConfigOverride>, String>,
) {
    let (config_state, overrides_state) = {
        let mut view = state.config.write().unwrap();
        let config = config.map(|data| {
            view.source = source.to_string();
            view.entries = entries(data.iter());
        });
        let read = if view.source.is_empty() { "not read yet" } else { "showing what was last read" };
        let config = config.map_err(|e| format!("reading the ConfigMap {source} ({read}): {e}"));
        let overrides = overrides.map(|o| view.overrides = o).map_err(|e| format!("listing CiliumNodeConfig: {e}"));
        (config, overrides)
    };
    for problem in [&config_state, &overrides_state].into_iter().filter_map(|r| r.as_ref().err()) {
        warn!("{problem}");
    }
    state.update_health(|h| {
        h.set(Source::Config, config_state);
        h.set(Source::NodeConfigs, overrides_state);
    });
}

async fn load_node_configs(client: &Client) -> Result<Vec<NodeConfigOverride>, String> {
    // CiliumNodeConfig moved from v2alpha1 to v2; try the newer one first.
    for version in ["v2", "v2alpha1"] {
        let ar = ApiResource::from_gvk(&GroupVersionKind::gvk("cilium.io", version, "CiliumNodeConfig"));
        let api: Api<DynamicObject> = Api::all_with(client.clone(), &ar);
        match api.list(&ListParams::default()).await {
            Ok(list) => {
                let objects = list.items.iter().filter_map(|o| serde_json::to_value(o).ok());
                return Ok(objects.filter_map(|v| parse_node_config(&v)).collect());
            }
            Err(kube::Error::Api(s)) if s.is_not_found() => continue,
            Err(e) => return Err(reason(&e)),
        }
    }
    Ok(Vec::new())
}

pub fn build_view(source: String, data: &BTreeMap<String, String>, overrides: Vec<NodeConfigOverride>) -> ConfigView {
    ConfigView { source, entries: entries(data.iter()), overrides }
}

fn entries<'a>(it: impl Iterator<Item = (&'a String, &'a String)>) -> Vec<ConfigEntry> {
    let mut v: Vec<ConfigEntry> = it
        .map(|(k, v)| ConfigEntry { key: k.clone(), value: v.clone(), category: config_category(k).into() })
        .collect();
    v.sort_by(|a, b| a.key.cmp(&b.key));
    v
}

pub fn parse_node_config(obj: &Value) -> Option<NodeConfigOverride> {
    let meta = obj.get("metadata")?;
    let spec = obj.get("spec")?;
    let defaults: BTreeMap<String, String> = spec
        .get("defaults")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), String::from))).collect())
        .unwrap_or_default();
    let selector: LabelSelector =
        spec.get("nodeSelector").and_then(|s| serde_json::from_value(s.clone()).ok()).unwrap_or_default();
    Some(NodeConfigOverride {
        namespace: meta.get("namespace").and_then(Value::as_str).unwrap_or_default().into(),
        name: meta.get("name")?.as_str()?.into(),
        node_selector: selector.describe(),
        entries: entries(defaults.iter()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn what_cannot_be_read_stays_and_says_why() {
        let s = AppState::new(false, 10);
        s.update_health(|h| h.k8s_ready = true);
        let data = |v: &str| Ok(BTreeMap::from([("cluster-name".to_string(), v.to_string())]));
        let over = |name: &str| NodeConfigOverride {
            namespace: "kube-system".into(),
            name: name.into(),
            node_selector: String::new(),
            entries: vec![],
        };
        let problem = || {
            let s = s.status.read().unwrap();
            (s.k8s_connected, s.config_problem.clone())
        };
        let view = || s.config.read().unwrap().clone();

        // Never read: the overrides show all the same.
        store(&s, "ns/cm", Err("forbidden".into()), Ok(vec![over("gpu")]));
        assert_eq!(problem(), (false, "reading the ConfigMap ns/cm (not read yet): forbidden".into()));
        assert_eq!((view().entries.len(), view().overrides.len(), s.cluster_name()), (0, 1, None));
        store(&s, "ns/cm", data("prod"), Ok(vec![over("gpu"), over("arm")]));
        assert_eq!(problem(), (true, String::new()));
        // Both away later.
        store(&s, "ns/cm", Err("away".into()), Err("away".into()));
        assert_eq!((view().entries[0].value.as_str(), view().overrides.len()), ("prod", 2));
        assert_eq!(
            problem().1,
            "reading the ConfigMap ns/cm (showing what was last read): away\nlisting CiliumNodeConfig: away"
        );
    }

    #[test]
    fn node_config() {
        let o = json!({
            "metadata": {"name": "gpu", "namespace": "kube-system"},
            "spec": {"nodeSelector": {"matchLabels": {"pool": "gpu"}},
                     "defaults": {"enable-bpf-masquerade": "false", "mtu": "9000"}}
        });
        let n = parse_node_config(&o).unwrap();
        assert_eq!(n.node_selector, "pool=gpu");
        assert_eq!(n.entries.len(), 2);
        assert_eq!(n.entries[0].key, "enable-bpf-masquerade");
    }
}
