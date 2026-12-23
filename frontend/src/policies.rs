//! Deployed policies: list, details, YAML, and "show on map".

use crate::app::{load_policies, use_ctx, Ctx, Tab};
use crate::util::{get_yaml, namespace_of, short_name};
use crate::yaml::Yaml;
use common::{Direction, PolicyInfo, PolicyKind};
use leptos::prelude::*;
use leptos::task::spawn_local;

/// What the policy does, e.g. `ingress: nothing allowed · egress: 1 allow`.
fn rules_summary(ingress: Direction, egress: Direction) -> String {
    let parts: Vec<String> = [ingress.describe("ingress"), egress.describe("egress")].into_iter().flatten().collect();
    if parts.is_empty() {
        "no rules".into()
    } else {
        parts.join(" · ")
    }
}

#[component]
pub fn PoliciesTab() -> impl IntoView {
    let ctx = use_ctx();
    let q = RwSignal::new(String::new());
    let kind = RwSignal::new(None::<PolicyKind>);
    let open = RwSignal::new(None::<String>);

    let list = Memo::new(move |_| {
        let q = q.get().trim().to_lowercase();
        let k = kind.get();
        ctx.policies.with(|ps| {
            ps.iter()
                .filter(|p| k.is_none_or(|k| p.kind == k))
                .filter(|p| {
                    q.is_empty()
                        || p.name.to_lowercase().contains(&q)
                        || p.namespace.as_deref().unwrap_or("").to_lowercase().contains(&q)
                        || p.selector.to_lowercase().contains(&q)
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    // A memo, so the details are only built again when this policy changes.
    let opened = Memo::new(move |_| {
        let key = open.get()?;
        ctx.policies.with(|ps| ps.iter().find(|p| p.key() == key).cloned())
    });

    // Whether the list is all there is.
    let problem = Memo::new(move |_| ctx.status.with(|s| s.policy_problem.clone()));
    let unread = Memo::new(move |_| {
        ctx.policies.with(Vec::is_empty) && ctx.status.with(|s| !s.policy_problem.is_empty() || !s.k8s_connected)
    });

    let kind_btn = move |k: Option<PolicyKind>, label: &'static str| {
        view! {
            <button class:active=move || kind.get() == k on:click=move |_| kind.set(k)>
                {label}
            </button>
        }
    };

    view! {
        <div class="tab-body policies-body">
            <div class="toolbar">
                <input
                    type="search"
                    class="search"
                    placeholder="Search name, namespace or selector"
                    prop:value=move || q.get()
                    on:input=move |ev| q.set(event_target_value(&ev))
                />
                <div class="seg">
                    {kind_btn(None, "All")} {kind_btn(Some(PolicyKind::CiliumNetworkPolicy), "CNP")}
                    {kind_btn(Some(PolicyKind::CiliumClusterwideNetworkPolicy), "CCNP")}
                    {kind_btn(Some(PolicyKind::NetworkPolicy), "NetworkPolicy")}
                </div>
                <button class="btn" on:click=move |_| load_policies(ctx)>
                    "Refresh"
                </button>
                <span class="muted">{move || format!("{} policies", list.with(Vec::len))}</span>
            </div>
            <div class="split" class:has-open=move || open.get().is_some()>
                <div class="list">
                    {move || {
                        let p = problem.get();
                        (!p.is_empty()).then(|| view! { <p class="note warn">{format!("Not up to date. {p}")}</p> })
                    }}
                    {move || {
                        let items = list.get();
                        if items.is_empty() {
                            let text = if unread.get() {
                                "The policies couldn't be read."
                            } else {
                                "No policies found."
                            };
                            return view! { <p class="empty">{text}</p> }.into_any();
                        }
                        items
                            .into_iter()
                            .map(|p| {
                                let key = p.key();
                                let key_active = key.clone();
                                view! {
                                    <div
                                        class="card"
                                        class:active=move || open.get().as_deref() == Some(key_active.as_str())
                                        on:click=move |_| open.set(Some(key.clone()))
                                    >
                                        <div class="card-head">
                                            <span class=format!(
                                                "kind k-{}",
                                                p.kind.short().to_lowercase(),
                                            )>{p.kind.short()}</span>
                                            <span class="pname">{p.name.clone()}</span>
                                            {p.namespace.clone().map(|n| view! { <span class="muted">{n}</span> })}
                                            {(p.valid == Some(false))
                                                .then(|| view! { <span class="badge bad">"invalid"</span> })}
                                            {p.host_policy.then(|| view! { <span class="badge">"host"</span> })}
                                        </div>
                                        <code class="sel">{p.selector.clone()}</code>
                                        <div class="card-foot">
                                            <span>{rules_summary(p.ingress, p.egress)}</span>
                                            <span class="muted">{format!("selects {} pods", p.selected.len())}</span>
                                        </div>
                                    </div>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </div>
                <div class="detail">
                    {move || opened.get().map(|p| view! { <PolicyDetail p=p on_close=move || open.set(None) /> })}
                </div>
            </div>
        </div>
    }
}

#[component]
fn PolicyDetail(p: PolicyInfo, on_close: impl Fn() + Send + Sync + 'static) -> impl IntoView {
    let ctx = use_ctx();
    let key = p.key();
    let selected = p.selected.clone();
    let host_network = p.host_network.clone();
    let yaml = RwSignal::new(None::<String>);
    let path = format!("/api/policies/{key}");
    spawn_local(async move {
        let text = get_yaml(&path).await;
        // The panel may be gone by now.
        let _ = yaml.try_set(Some(text));
    });
    view! {
        <div class="detail-head">
            <button class="btn back" on:click=move |_| on_close()>
                "← Back"
            </button>
            <div>
                <div class="title">{p.name.clone()}</div>
                <div class="sub">
                    {format!("{:?}", p.kind)} {p.namespace.clone().map(|n| format!(" · {n}"))}
                    {(!p.created.is_empty()).then(|| format!(" · created {}", p.created))}
                </div>
            </div>
            <button
                class="btn primary"
                on:click=move |_| {
                    ctx.highlight.set(Some(key.clone()));
                    ctx.selected.set(None);
                    ctx.tab.set(Tab::Map);
                }
            >
                "Show on map"
            </button>
        </div>
        <div class="kv">
            <span>"selector"</span>
            <b class="mono">{p.selector.clone()}</b>
            <span>"rules"</span>
            <b>{rules_summary(p.ingress, p.egress)}</b>
            <span>"status"</span>
            <b>
                {match p.valid {
                    Some(true) => "valid",
                    Some(false) => "invalid",
                    None => "not reported",
                }}
            </b>
        </div>
        <p class="muted small">
            "Policies add up: another one that selects the same pods can allow what this one doesn't."
        </p>
        <h4>{format!("Selected pods ({})", selected.len())}</h4>
        {if selected.is_empty() {
            view! {
                <p class="muted">
                    {if p.host_policy { "Applies to nodes, not pods." } else { "No running pods match right now." }}
                </p>
            }
                .into_any()
        } else {
            view! { <ul class="pods">{pod_items(ctx, selected)}</ul> }.into_any()
        }}
        {(!host_network.is_empty())
            .then(|| {
                view! {
                    <h4>{format!("Not covered: host network ({})", host_network.len())}</h4>
                    <p class="muted small">
                        "The selector matches these pods, but they use their node's network, where only host policies (nodeSelector) apply."
                    </p>
                    <ul class="pods">{pod_items(ctx, host_network)}</ul>
                }
            })}
        <h4>"YAML"</h4>
        {move || match yaml.get() {
            Some(text) => view! { <Yaml text=text /> }.into_any(),
            None => view! { <pre class="yaml">"Loading…"</pre> }.into_any(),
        }}
    }
}

fn pod_items(ctx: Ctx, ids: Vec<String>) -> impl IntoView {
    ids.into_iter()
        .map(|id| {
            let ns = namespace_of(&id).to_string();
            let name = short_name(&id).to_string();
            view! { <li on:click=move |_| ctx.show_on_map(&id)>{name} <small>{ns}</small></li> }
        })
        .collect_view()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_say_what_is_blocked() {
        let isolates = Direction { isolates: true, ..Default::default() };
        let none = Direction::default();
        assert_eq!(rules_summary(isolates, none), "ingress: nothing allowed");
        assert_eq!(
            rules_summary(isolates, Direction { allow: 2, ..isolates }),
            "ingress: nothing allowed · egress: 2 allow"
        );
        assert_eq!(rules_summary(none, none), "no rules");
    }
}
