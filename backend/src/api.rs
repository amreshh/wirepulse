//! HTTP API, WebSocket push and static file serving.

use crate::feed::Feed;
use crate::hosts::{strip_port, AllowedHosts};
use crate::state::{encode_flows, encode_older, encode_skipped, AppState, FlowBatch, JsonBody, Push};
use crate::state::{DEFAULT_SNAPSHOT, MAX_PENDING};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use common::flow::{ClientMsg, Skipped, MAX_CLIENT_MESSAGE};
use common::{ConfigView, FlowDetail, FlowEvent, Graph, Info};
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use tracing::warn;

pub fn router(state: Arc<AppState>, static_dir: &Path, hosts: AllowedHosts) -> Router {
    let hosts = Arc::new(hosts);
    let spa = ServeDir::new(static_dir).fallback(ServeFile::new(static_dir.join("index.html")));
    Router::new()
        .route("/api/info", get(info))
        .route("/api/graph", get(graph))
        .route("/api/flows", get(flows))
        .route("/api/flows/{id}", get(flow_detail))
        .route("/api/policies", get(policies))
        .route("/api/policies/{kind}/{namespace}/{name}", get(policy_yaml))
        .route("/api/config", get(config))
        .route("/api/endpoints", get(endpoints))
        .route("/api/endpoints/{namespace}/{name}", get(endpoint_yaml))
        .route("/api/ws", get(ws))
        .route("/healthz", get(|| async { "ok" }))
        .fallback_service(spa)
        .layer(CompressionLayer::new())
        .layer(Extension(hosts.clone()))
        .layer(middleware::from_fn_with_state(hosts, check_host))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Refuses requests addressed to a host name we don't answer to (see
/// `hosts`). Health checks are exempt so probes never depend on it.
async fn check_host(State(hosts): State<Arc<AllowedHosts>>, req: Request, next: Next) -> Response {
    let host = match req.headers().get(header::HOST) {
        Some(h) => h.to_str().ok().map(str::to_string),
        // HTTP/2 carries the host in the URI instead.
        None => req.uri().authority().map(|a| a.as_str().to_string()),
    };
    let allowed = match &host {
        Some(h) => hosts.allows(h),
        // Present but not text: refuse. Absent (HTTP/1.0): not a browser.
        None => !req.headers().contains_key(header::HOST),
    };
    if allowed || req.uri().path() == "/healthz" {
        return next.run(req).await;
    }
    warn!(host = ?host, path = %req.uri().path(), "rejected request for a host name not in --allowed-hosts");
    (
        StatusCode::FORBIDDEN,
        format!(
            "wirepulse does not answer to host {:?}. Add it with --allowed-hosts \
             (WIREPULSE_ALLOWED_HOSTS) if you reach wirepulse by that name.\n",
            host.as_deref().map(strip_port).unwrap_or_default()
        ),
    )
        .into_response()
}

async fn info(State(s): State<Arc<AppState>>) -> Json<Info> {
    let mut info = s.info.clone();
    info.cluster_name = s
        .config
        .read()
        .unwrap()
        .entries
        .iter()
        .find(|e| e.key == "cluster-name")
        .map(|e| e.value.clone())
        .unwrap_or_default();
    Json(info)
}

async fn graph(State(s): State<Arc<AppState>>) -> Json<Graph> {
    Json(s.build_graph())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FlowsParams {
    /// How many of the newest flows (at most what the server keeps).
    limit: Option<usize>,
}

/// The newest flows, oldest first. The UI fetches more of them when its
/// "Keep" setting goes up.
async fn flows(State(s): State<Arc<AppState>>, Query(p): Query<FlowsParams>) -> Json<Vec<FlowEvent>> {
    Json(s.recent_flows(p.limit.unwrap_or(DEFAULT_SNAPSHOT), None))
}

async fn flow_detail(
    State(s): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<u64>,
) -> Result<Json<FlowDetail>, axum::http::StatusCode> {
    s.flow_detail(id).map(Json).ok_or(axum::http::StatusCode::NOT_FOUND)
}

/// The answer, or 304 when the page has this version of it already.
fn json_body(b: JsonBody, headers: &HeaderMap) -> Response {
    let known = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.split(',').any(|t| t.trim() == b.etag));
    let tags = [(header::ETAG, b.etag), (header::CACHE_CONTROL, "no-cache".to_string())];
    if known {
        return (StatusCode::NOT_MODIFIED, tags).into_response();
    }
    (tags, [(header::CONTENT_TYPE, "application/json")], b.body).into_response()
}

/// Every policy, without the YAML.
async fn policies(State(s): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let body = s.policies.read().unwrap().clone();
    json_body(body, &headers)
}

/// A policy's object as YAML; the path is its `PolicyInfo::key`.
async fn policy_yaml(
    State(s): State<Arc<AppState>>,
    axum::extract::Path((kind, namespace, name)): axum::extract::Path<(String, String, String)>,
) -> Result<String, StatusCode> {
    let object = s.policy_objects.read().unwrap().get(&format!("{kind}/{namespace}/{name}")).cloned();
    object.map(|o| crate::policy::to_yaml(&o)).ok_or(StatusCode::NOT_FOUND)
}

async fn endpoints(State(s): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let body = s.endpoints.read().unwrap().clone();
    json_body(body, &headers)
}

/// The endpoint's object as YAML.
async fn endpoint_yaml(
    State(s): State<Arc<AppState>>,
    axum::extract::Path((namespace, name)): axum::extract::Path<(String, String)>,
) -> Result<String, axum::http::StatusCode> {
    // Rendered after the lock is released.
    let object = s.endpoint_objects.read().unwrap().get(&format!("{namespace}/{name}")).cloned();
    object.and_then(|o| o.to_value()).map(|v| crate::policy::to_yaml(&v)).ok_or(axum::http::StatusCode::NOT_FOUND)
}

async fn config(State(s): State<Arc<AppState>>) -> Json<ConfigView> {
    Json(s.config.read().unwrap().clone())
}

/// What a page asks for when it opens the WebSocket.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WsParams {
    /// How many recent flows to start with (at most what the server keeps).
    flows: Option<usize>,
    /// The server run the page's flows came from, and the newest flow id it
    /// has: a page that reconnects to the same run gets only what it missed.
    instance: Option<u64>,
    after: Option<u64>,
}

async fn ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    Query(p): Query<WsParams>,
    Extension(hosts): Extension<Arc<AllowedHosts>>,
    State(s): State<Arc<AppState>>,
) -> Response {
    if !same_origin(&headers, &hosts) {
        warn!(
            origin = ?headers.get(header::ORIGIN),
            host = ?headers.get(header::HOST),
            "rejected WebSocket from another origin"
        );
        return StatusCode::FORBIDDEN.into_response();
    }
    let limit = p.flows.unwrap_or(DEFAULT_SNAPSHOT);
    // Ids start over in every run, so `after` only means something to the
    // run that handed it out.
    let after = p.after.filter(|_| p.instance == Some(s.instance));
    ws.max_message_size(MAX_CLIENT_MESSAGE)
        .max_frame_size(MAX_CLIENT_MESSAGE)
        .on_upgrade(move |socket| client(socket, s, limit, after))
        .into_response()
}

/// Browsers let any web page open a WebSocket to any address, and the
/// same-origin policy does not protect the stream. Without this check, a site
/// the user happens to visit could read the cluster's flows through, say, a
/// `kubectl port-forward` on localhost. So the `Origin` must match the host
/// the UI was served from (`Host`, or `X-Forwarded-Host` behind a proxy,
/// which pages cannot set), or be a name listed with `--allowed-hosts` (for
/// proxies that rewrite `Host` and add nothing). Clients that send no
/// `Origin` are not browsers and are allowed.
fn same_origin(headers: &HeaderMap, hosts: &AllowedHosts) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    // `scheme://host[:port]`; anything else (e.g. `null`) is rejected.
    let Some((scheme, origin_host)) = origin.to_str().ok().and_then(|o| o.split_once("://")) else {
        return false;
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") { ":443" } else { ":80" };
    let normalize = |h: &str| {
        let h = h.trim().to_ascii_lowercase();
        h.strip_suffix(default_port).map(str::to_string).unwrap_or(h)
    };
    let origin_host = normalize(origin_host);
    [header::HOST, HeaderName::from_static("x-forwarded-host")]
        .iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|host| normalize(host) == origin_host)
        || hosts.lists(strip_port(&origin_host))
}

async fn client(mut socket: WebSocket, state: Arc<AppState>, limit: usize, after: Option<u64>) {
    // Subscribe first so nothing is missed between the snapshot and the
    // stream. The status goes first: it tells the page which run the ids
    // belong to.
    let mut rx = state.tx.subscribe();
    let (snapshot, newest) = state.snapshot_msg(limit, after);
    let mut feed = Feed::new(limit, newest);
    let mut out = vec![state.status_msg(), state.latest_graph_msg(), snapshot];
    loop {
        for msg in out.drain(..) {
            if socket.send(Message::Text(msg.as_ref().into())).await.is_err() {
                return;
            }
        }
        out = tokio::select! {
            msg = rx.recv() => match msg {
                Ok(Push::Message(m)) => vec![m],
                Ok(Push::Flows(batch)) => batch_msgs(&state, &mut feed, &batch),
                Err(RecvError::Lagged(_)) => catch_up(&state, &mut feed),
                Err(RecvError::Closed) => return,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => watch(&state, &mut feed, &text).await,
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                _ => Vec::new(),
            }
        };
    }
}

/// The page says what it's looking for. Anything else it could say is from
/// another version of the UI, and ignored.
async fn watch(state: &AppState, feed: &mut Feed, text: &str) -> Vec<Arc<str>> {
    match serde_json::from_str(text) {
        Ok(ClientMsg::Watch(w)) => {
            if feed.set(w) {
                older_msgs(state, feed).await
            } else {
                Vec::new()
            }
        }
        Err(_) => Vec::new(),
    }
}

/// What a page gets of a flush.
fn batch_msgs(state: &AppState, feed: &mut Feed, batch: &FlowBatch) -> Vec<Arc<str>> {
    // Most pages want nothing in particular: they share one message.
    let all_new = batch.flows.first().is_none_or(|f| f.id > feed.covered);
    if all_new && !feed.wants_some() {
        let (picked, skipped) = feed.select(&batch.flows, &Default::default());
        let skipped = Skipped { unchecked: batch.overflow, lost: batch.lost, ..skipped };
        let flows = (!picked.is_empty()).then(|| batch.sample.clone());
        return flows.into_iter().chain((!skipped.is_empty()).then(|| encode_skipped(skipped))).collect();
    }
    flow_msgs(state, feed, &batch.flows, batch.overflow, batch.lost)
}

fn flow_msgs(state: &AppState, feed: &mut Feed, flows: &[FlowEvent], unchecked: u64, lost: u64) -> Vec<Arc<str>> {
    let labels = state.label_index.read().unwrap().clone();
    let (picked, skipped) = feed.select(flows, &labels);
    let skipped = Skipped { unchecked, lost, ..skipped };
    let flows = (!picked.is_empty()).then(|| encode_flows(&picked));
    flows.into_iter().chain((!skipped.is_empty()).then(|| encode_skipped(skipped))).collect()
}

/// A slow page missed some messages: the status as it is now, and the flows
/// since the last ones it got. The next graph is never far away.
fn catch_up(state: &AppState, feed: &mut Feed) -> Vec<Arc<str>> {
    let flows = state.recent_flows(MAX_PENDING, Some(feed.covered));
    let unchecked = flows.first().map_or(0, |f| f.id - feed.covered - 1);
    let mut msgs = vec![state.status_msg()];
    msgs.extend(flow_msgs(state, feed, &flows, unchecked, 0));
    msgs
}

/// The flows the server still has that match what the page now looks for,
/// up to where the stream takes over.
async fn older_msgs(state: &AppState, feed: &Feed) -> Vec<Arc<str>> {
    let labels = state.label_index.read().unwrap().clone();
    let flows = state.older_flows(feed.keep(), feed.covered, |f| feed.wants(f, &labels)).await;
    if flows.is_empty() {
        return Vec::new();
    }
    vec![encode_older(flows)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap())).collect()
    }

    fn ingest(s: &AppState, n: u64, drops: &[u64]) {
        for i in 1..=n {
            let mut d = FlowDetail::default();
            if drops.contains(&i) {
                d.event.verdict = common::Verdict::Dropped;
            }
            s.ingest(d);
        }
    }

    fn decode(msgs: &[Arc<str>]) -> Vec<common::ServerMsg> {
        msgs.iter().map(|m| serde_json::from_str(m).unwrap()).collect()
    }

    fn ids(flows: &[FlowEvent]) -> Vec<u64> {
        flows.iter().map(|f| f.id).collect()
    }

    #[tokio::test]
    async fn a_filter_finds_what_the_sample_left_out() {
        use common::flow::Watch;
        use common::ServerMsg;
        let s = AppState::new(true, 5000);
        ingest(&s, 2000, &[5, 1999]);
        // The page got the last flows only; its new filter also brings back
        // the first drop.
        let mut feed = Feed::new(100, 2000);
        assert!(feed.set(Watch { filter: "verdict=dropped".into(), scope: None, keep: 100 }));
        let ServerMsg::Older(older) = &decode(&older_msgs(&s, &feed).await)[0] else { panic!("not Older") };
        assert_eq!(ids(older), [5, 1999]);
        // From then on drops are picked from every flow.
        let batch = FlowBatch {
            flows: (2001..=4000)
                .map(|id| FlowEvent {
                    id,
                    verdict: if id == 2002 { common::Verdict::Dropped } else { common::Verdict::Forwarded },
                    ..Default::default()
                })
                .collect(),
            overflow: 2,
            lost: 1,
            sample: "".into(),
        };
        let msgs = decode(&batch_msgs(&s, &mut feed, &batch));
        let ServerMsg::Flows(flows) = &msgs[0] else { panic!("not Flows") };
        assert_eq!(ids(flows)[..2], [2002, 3601]);
        let skipped = Skipped { total: 1599, matching: Some(0), scoped: None, unchecked: 2, lost: 1 };
        assert_eq!(msgs[1], ServerMsg::Skipped(skipped));
    }

    #[test]
    fn a_slow_page_catches_up() {
        use common::ServerMsg;
        let s = AppState::new(true, 300);
        ingest(&s, 1000, &[]);
        let mut feed = Feed::new(100, 600);
        let msgs = decode(&catch_up(&s, &mut feed));
        assert!(matches!(msgs[0], ServerMsg::Status(_)));
        let ServerMsg::Flows(flows) = &msgs[1] else { panic!("not Flows") };
        assert_eq!((flows[0].id, flows.len()), (701, 300));
        assert_eq!(msgs[2], ServerMsg::Skipped(Skipped { unchecked: 100, ..Default::default() }));
        assert_eq!(decode(&catch_up(&s, &mut feed)).len(), 1, "nothing twice");
    }

    #[test]
    fn unchanged_answers_are_not_sent_again() {
        let b = JsonBody::new(&vec![1]);
        let first = json_body(b.clone(), &HeaderMap::new());
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(first.headers()[header::CONTENT_TYPE], "application/json");
        let again = json_body(b.clone(), &headers(&[("if-none-match", &format!("\"x\", {}", b.etag))]));
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(json_body(b, &headers(&[("if-none-match", "\"x\"")])).status(), StatusCode::OK);
    }

    #[test]
    fn websocket_origin_from_a_listed_proxy_name() {
        // A proxy that rewrites Host and sets no X-Forwarded-Host.
        let h = headers(&[("origin", "https://wp.example.com"), ("host", "wirepulse.wirepulse.svc")]);
        assert!(!same_origin(&h, &AllowedHosts::default()));
        assert!(same_origin(&h, &AllowedHosts::new(&["wp.example.com", "wirepulse.wirepulse.svc"])));
        // `*` turns off the Host check but never vouches for an Origin.
        let evil = headers(&[("origin", "https://evil.example"), ("host", "localhost:8080")]);
        assert!(!same_origin(&evil, &AllowedHosts::new(&["*"])));
    }

    #[test]
    fn websocket_origin_must_match_host() {
        let ok = |h: &[(&str, &str)]| same_origin(&headers(h), &AllowedHosts::default());
        // Non-browser clients send no Origin.
        assert!(ok(&[("host", "localhost:8080")]));
        assert!(ok(&[("origin", "http://localhost:8080"), ("host", "localhost:8080")]));
        assert!(ok(&[("origin", "https://WirePulse.example.com"), ("host", "wirepulse.example.com:443")]));
        assert!(ok(&[("origin", "http://[::1]:8080"), ("host", "[::1]:8080")]));
        // Behind a proxy that rewrites Host.
        assert!(ok(&[
            ("origin", "https://wp.example.com"),
            ("host", "wirepulse.wirepulse.svc:80"),
            ("x-forwarded-host", "wp.example.com"),
        ]));

        // Another site, or the same host on another port.
        assert!(!ok(&[("origin", "https://evil.example"), ("host", "localhost:8080")]));
        assert!(!ok(&[("origin", "http://localhost:3000"), ("host", "localhost:8080")]));
        assert!(!ok(&[("origin", "null"), ("host", "localhost:8080")]));
        assert!(!ok(&[("origin", "http://localhost:8080")]));
    }
}
