//! Live updates from the backend over a WebSocket, with reconnect. The page
//! tells the server which flows it's looking for, and gets those first.

use crate::app::Ctx;
use crate::store::FlowStore;
use crate::util::{set_timeout, window};
use common::flow::{ClientMsg, Watch, MAX_CLIENT_MESSAGE};
use common::{ServerMsg, WS_PROTOCOL};
use leptos::prelude::*;
use send_wrapper::SendWrapper;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;
use web_sys::{MessageEvent, WebSocket};

/// The message for `w`. A selection too big for the server to take is left
/// out: the traffic panel then shows what it finds in the sample.
fn encode(mut w: Watch) -> Option<String> {
    let text = serde_json::to_string(&ClientMsg::Watch(w.clone())).ok()?;
    if text.len() <= MAX_CLIENT_MESSAGE {
        return Some(text);
    }
    w.scope = None;
    serde_json::to_string(&ClientMsg::Watch(w)).ok().filter(|t| t.len() <= MAX_CLIENT_MESSAGE)
}

/// Tells the server about the filter, the selection on the map and the "Keep"
/// setting: on every connection, and whenever they change.
pub fn watch(ctx: Ctx, keep: Memo<usize>) {
    let wanted = Memo::new(move |_| Watch { filter: ctx.filter.get(), scope: ctx.scope.get(), keep: keep.get() });
    Effect::new(move |_| {
        let Some(ws) = ctx.socket.get() else { return };
        if let Some(text) = encode(wanted.get()) {
            // A closing socket refuses; the next one gets it all again.
            let _ = ws.send_with_str(&text);
        }
    });
}

pub fn connect(ctx: Ctx) {
    let loc = window().location();
    let scheme = if loc.protocol().as_deref() == Ok("https:") { "wss" } else { "ws" };
    // Start with as many flows as the tables keep, or, back on the same
    // server run, with just the ones missed while away.
    let (limit, resume) = ctx.store.with_untracked(|s| (s.limit(), s.resume_point()));
    let mut url = format!("{scheme}://{}/api/ws?flows={limit}&protocol={WS_PROTOCOL}", loc.host().unwrap_or_default());
    if let Some((instance, after)) = resume {
        url.push_str(&format!("&instance={instance}&after={after}"));
    }
    let Ok(ws) = WebSocket::new(&url) else {
        set_timeout(move || connect(ctx), 3000);
        return;
    };

    let opened = SendWrapper::new(ws.clone());
    let on_open = Closure::<dyn FnMut()>::new(move || {
        ctx.connected.set(true);
        ctx.socket.set(Some(opened.clone()));
        ctx.store.update_untracked(FlowStore::reconnected);
        // A server too old to say which run it is may have restarted, and
        // then the kept flows' ids name other flows: start over.
        if ctx.store.with_untracked(FlowStore::run_unknown) {
            let paused = ctx.paused.get_untracked();
            ctx.store.update(|s| s.server_restarted(paused));
        }
    });
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
        let Some(text) = e.data().as_string() else { return };
        match serde_json::from_str::<ServerMsg>(&text) {
            Ok(ServerMsg::Graph(g)) => ctx.graph.set(g),
            Ok(ServerMsg::GraphDelta(d)) => ctx.graph.update(|g| g.apply(d)),
            // The flows that have them come next, and bring the tables up to date.
            Ok(ServerMsg::Labels(l)) => ctx.store.update_untracked(|s| s.update_labels(l)),
            // Each connection starts with the status, which names the server
            // run; a new one numbers its flows from 1 again.
            Ok(ServerMsg::Status(s)) => {
                let instance = s.instance;
                ctx.status.set(s);
                if instance != 0 && ctx.store.with_untracked(FlowStore::instance) != instance {
                    let paused = ctx.paused.get_untracked();
                    ctx.store.update(|st| st.set_instance(instance, paused));
                }
            }
            Ok(ServerMsg::Flows(batch)) => {
                if ctx.paused.get_untracked() {
                    return;
                }
                ctx.index.with_untracked(|ix| ctx.store.update(|s| s.push(batch, ix)));
            }
            // These are older than what the tables have, paused or not.
            Ok(ServerMsg::Older(flows)) => {
                ctx.index.with_untracked(|ix| ctx.store.update(|s| s.backfill(flows, ix)));
            }
            Ok(ServerMsg::Skipped(n)) => {
                if !ctx.paused.get_untracked() {
                    ctx.store.update(|s| s.count_skipped(&n));
                }
            }
            Err(err) => leptos::logging::warn!("bad message: {err}"),
        }
    });
    let on_close = Closure::<dyn FnMut()>::new(move || {
        ctx.connected.set(false);
        ctx.socket.set(None);
        set_timeout(move || connect(ctx), 2000);
    });

    ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    // The socket keeps the handlers alive; a few bytes leak per reconnect.
    on_open.forget();
    on_message.forget();
    on_close.forget();
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::flow::Scope;

    #[test]
    fn a_huge_selection_is_left_out() {
        let scope = |n: usize| Scope {
            key: "policy|x".into(),
            label: "x".into(),
            ids: (0..n).map(|i| format!("namespace/some-deployment-7d9f8b6c5d-{i}")).collect(),
            peer: None,
        };
        let watch = |n| Watch { filter: "ns=a".into(), scope: Some(scope(n)), keep: 5000 };
        let decode = |w| match serde_json::from_str(&encode(w).unwrap()).unwrap() {
            ClientMsg::Watch(w) => w,
        };
        assert_eq!(decode(watch(1000)), watch(1000));
        assert_eq!(decode(watch(50_000)), Watch { scope: None, ..watch(0) });
        assert!(encode(Watch { filter: "x".repeat(MAX_CLIENT_MESSAGE), ..Watch::default() }).is_none());
    }
}
