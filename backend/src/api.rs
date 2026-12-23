//! HTTP API, WebSocket push and static file serving.

use crate::feed::Feed;
use crate::hosts::{strip_port, AllowedHosts};
use crate::labels::LabelledFlow;
use crate::state::{encode_flows, encode_labels, encode_older, encode_skipped, AppState, FlowBatch, JsonBody, Push};
use crate::state::{CHUNK, DEFAULT_SNAPSHOT, MAX_PENDING};
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use common::flow::{ClientMsg, Skipped, MAX_CLIENT_MESSAGE};
use common::{ConfigView, FlowDetail, FlowEvent, Graph, Info, WS_PROTOCOL};
use futures::{Stream, StreamExt};
use serde::Deserialize;
use std::convert::Infallible;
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

/// The newest flows, oldest first. Written a chunk at a time, as fast as the
/// client takes them: a long history is a lot to hold twice.
async fn flows(State(s): State<Arc<AppState>>, Query(p): Query<FlowsParams>) -> Response {
    let chunks = flows_json(s, p.limit.unwrap_or(DEFAULT_SNAPSHOT));
    ([(header::CONTENT_TYPE, "application/json")], Body::from_stream(chunks)).into_response()
}

fn flows_json(s: Arc<AppState>, limit: usize) -> impl Stream<Item = Result<Bytes, Infallible>> {
    let (after, upto) = s.newest_flows(limit, None);
    // The id to go on from; `None` after the closing bracket.
    futures::stream::unfold((Some(after), true), move |(after, first)| {
        let chunk = after.map(|after| s.flows_after(after, upto));
        async move {
            let chunk = chunk?;
            let last = chunk.last().map(|f| f.event.id);
            Some((Ok(Bytes::from(json_part(&chunk, first))), (last, false)))
        }
    })
    // The compression asks once more after the end.
    .fuse()
}

/// The next part of a JSON array of flows: its start with the `first`, its
/// end when there are none left.
fn json_part(chunk: &[LabelledFlow], first: bool) -> String {
    let events: Vec<&FlowEvent> = chunk.iter().map(|f| &f.event).collect();
    let array = serde_json::to_string(&events).unwrap_or_else(|_| "[]".into());
    let items = &array[1..array.len() - 1];
    match (first, items.is_empty()) {
        (true, true) => "[]".into(),
        (true, false) => format!("[{items}"),
        (false, true) => "]".into(),
        (false, false) => format!(",{items}"),
    }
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
    /// See `WS_PROTOCOL`; 0 from pages of older servers.
    protocol: u32,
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
        .on_upgrade(move |socket| async move {
            let _ = client(socket, s, limit, after, p.protocol >= WS_PROTOCOL).await;
        })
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

async fn send(socket: &mut WebSocket, msgs: impl IntoIterator<Item = Arc<str>>) -> Result<(), axum::Error> {
    for msg in msgs {
        socket.send(Message::Text(msg.as_ref().into())).await?;
    }
    Ok(())
}

/// Serves one page until it goes away. `current`: it understands deltas and
/// label sets.
async fn client(
    mut socket: WebSocket,
    state: Arc<AppState>,
    limit: usize,
    after: Option<u64>,
    current: bool,
) -> Result<(), axum::Error> {
    // Subscribe first so nothing is missed between the snapshot and the
    // stream. The status goes first: it tells the page which run the ids
    // belong to.
    let mut rx = state.tx.subscribe();
    let (mut sent, newest) = state.newest_flows(limit, after);
    let mut page = Page { feed: Feed::new(limit, newest), graph: 0, current };
    let graph = page.whole_graph(&state);
    send(&mut socket, [state.status_msg(), graph]).await?;
    loop {
        let chunk = state.flows_after(sent, newest);
        let Some(last) = chunk.last() else { break };
        sent = last.event.id;
        let events: Vec<&FlowEvent> = chunk.iter().map(|f| &f.event).collect();
        let labels = page.new_labels(&chunk);
        send(&mut socket, labels.into_iter().chain([encode_flows(&events)])).await?;
    }
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let msgs = match msg {
                    Ok(Push::Message(m)) => vec![m],
                    Ok(Push::Graph { seq, delta }) => page.graph_msgs(&state, seq, delta),
                    Ok(Push::Flows(batch)) => batch_msgs(&state, &mut page, &batch),
                    Err(RecvError::Lagged(_)) => catch_up(&state, &mut page),
                    Err(RecvError::Closed) => return Ok(()),
                };
                send(&mut socket, msgs).await?;
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    // Anything else it could say is from another version of
                    // the UI, and ignored.
                    if let Ok(ClientMsg::Watch(w)) = serde_json::from_str(&text) {
                        let look = page.feed.set(w);
                        let searches = [look.any.then_some(true), look.wanted.then_some(false)];
                        for any in searches.into_iter().flatten() {
                            let mut search = Search::new(&page, any);
                            loop {
                                let msgs = search.next(&state, &mut page).await;
                                if msgs.is_empty() {
                                    break;
                                }
                                send(&mut socket, msgs).await?;
                            }
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Ok(()),
                _ => {}
            }
        }
    }
}

/// What one page has, and wants.
struct Page {
    feed: Feed,
    /// Number of the graph it has.
    graph: u64,
    /// See `WS_PROTOCOL`.
    current: bool,
}

impl Page {
    fn whole_graph(&mut self, state: &AppState) -> Arc<str> {
        let (msg, seq) = state.graph_msg();
        self.graph = seq;
        msg
    }

    /// The change that made graph `seq`, or all of it when the page doesn't
    /// have the one before.
    fn graph_msgs(&mut self, state: &AppState, seq: u64, delta: Arc<str>) -> Vec<Arc<str>> {
        if seq <= self.graph {
            return Vec::new();
        }
        if self.current && seq == self.graph + 1 {
            self.graph = seq;
            return vec![delta];
        }
        vec![self.whole_graph(state)]
    }

    /// The label sets in `flows` that the page doesn't have.
    fn new_labels<'a>(&mut self, flows: impl IntoIterator<Item = &'a LabelledFlow>) -> Option<Arc<str>> {
        self.feed.labels.update(flows).filter(|_| self.current).map(encode_labels)
    }
}

/// What a page gets of a flush.
fn batch_msgs(state: &AppState, page: &mut Page, batch: &FlowBatch) -> Vec<Arc<str>> {
    // Most pages want nothing in particular: they share one message.
    let all_new = batch.flows.first().is_none_or(|f| f.event.id > page.feed.covered);
    if all_new && !page.feed.wants_some() {
        let (picked, skipped) = page.feed.select(&batch.flows, &Default::default());
        let skipped = Skipped { unchecked: batch.overflow, lost: batch.lost, ..skipped };
        let flows = (!picked.is_empty()).then(|| batch.sample.clone());
        let labels = page.new_labels(picked);
        return labels.into_iter().chain(flows).chain((!skipped.is_empty()).then(|| encode_skipped(skipped))).collect();
    }
    flow_msgs(state, page, &batch.flows, batch.overflow, batch.lost)
}

fn flow_msgs(state: &AppState, page: &mut Page, flows: &[LabelledFlow], unchecked: u64, lost: u64) -> Vec<Arc<str>> {
    let index = state.label_index.read().unwrap().clone();
    let (picked, skipped) = page.feed.select(flows, &index);
    let skipped = Skipped { unchecked, lost, ..skipped };
    let events: Vec<&FlowEvent> = picked.iter().map(|f| &f.event).collect();
    let flows = (!events.is_empty()).then(|| encode_flows(&events));
    let labels = page.new_labels(picked);
    labels.into_iter().chain(flows).chain((!skipped.is_empty()).then(|| encode_skipped(skipped))).collect()
}

/// A slow page missed some messages: the status as it is now, and the flows
/// since the last ones it got. The next graph is never far away, and comes
/// whole.
fn catch_up(state: &AppState, page: &mut Page) -> Vec<Arc<str>> {
    let covered = page.feed.covered;
    let (mut after, upto) = state.newest_flows(MAX_PENDING, Some(covered));
    let mut flows = Vec::new();
    loop {
        let chunk = state.flows_after(after, upto);
        let Some(last) = chunk.last() else { break };
        after = last.event.id;
        flows.extend(chunk);
    }
    let unchecked = flows.first().map_or(0, |f| f.event.id - covered - 1);
    let mut msgs = vec![state.status_msg()];
    msgs.extend(flow_msgs(state, page, &flows, unchecked, 0));
    msgs
}

/// Goes back through the server's history, up to where the stream takes over,
/// for flows a page now wants: the newest first, a chunk at a time.
struct Search {
    /// Every flow, not only those the page is looking for.
    any: bool,
    /// How many the page still has room for.
    room: usize,
    upto: u64,
}

impl Search {
    fn new(page: &Page, any: bool) -> Self {
        Self { any, room: page.feed.keep(), upto: page.feed.covered }
    }

    /// The next chunk; nothing when that was all.
    async fn next(&mut self, state: &AppState, page: &mut Page) -> Vec<Arc<str>> {
        let index = state.label_index.read().unwrap().clone();
        let feed = &page.feed;
        let want = |f: &FlowEvent, src: &[String], dst: &[String]| self.any || feed.wants(f, src, dst, &index);
        let flows = state.older_flows(self.room.min(CHUNK), self.upto, want).await;
        let Some(first) = flows.first() else { return Vec::new() };
        self.room -= flows.len();
        self.upto = first.event.id - 1;
        let labels = page.new_labels(&flows);
        labels.into_iter().chain([encode_older(flows.into_iter().map(|f| f.event).collect())]).collect()
    }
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

    fn page(keep: usize, covered: u64) -> Page {
        Page { feed: Feed::new(keep, covered), graph: 0, current: true }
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
        let mut page = page(100, 2000);
        assert!(page.feed.set(Watch { filter: "verdict=dropped".into(), scope: None, keep: 100 }).wanted);
        let mut search = Search::new(&page, false);
        let ServerMsg::Older(older) = &decode(&search.next(&s, &mut page).await)[0] else { panic!("not Older") };
        assert_eq!(ids(older), [5, 1999]);
        assert!(search.next(&s, &mut page).await.is_empty());
        // From then on drops are picked from every flow.
        let batch = FlowBatch {
            flows: (2001..=4000)
                .map(|id| FlowEvent {
                    id,
                    verdict: if id == 2002 { common::Verdict::Dropped } else { common::Verdict::Forwarded },
                    ..Default::default()
                })
                .map(|event| LabelledFlow { event, ..Default::default() })
                .collect(),
            overflow: 2,
            lost: 1,
            sample: "".into(),
        };
        let msgs = decode(&batch_msgs(&s, &mut page, &batch));
        let ServerMsg::Flows(flows) = &msgs[0] else { panic!("not Flows") };
        assert_eq!(ids(flows)[..2], [2002, 3601]);
        let skipped = Skipped { total: 1599, matching: Some(0), scoped: None, unchecked: 2, lost: 1 };
        assert_eq!(msgs[1], ServerMsg::Skipped(skipped));
    }

    #[tokio::test]
    async fn room_for_more_is_filled_in_chunks() {
        use common::ServerMsg;
        let s = AppState::new(true, 10_000);
        ingest(&s, 6000, &[]);
        let mut page = page(5000, 5900);
        let mut search = Search::new(&page, true);
        let mut got = Vec::new();
        loop {
            let msgs = decode(&search.next(&s, &mut page).await);
            let Some(ServerMsg::Older(older)) = msgs.first() else { break };
            assert!(older.len() <= CHUNK);
            got.push((older[0].id, older[older.len() - 1].id));
        }
        assert_eq!(got, [(3901, 5900), (1901, 3900), (901, 1900)]);
    }

    #[tokio::test]
    async fn the_flows_api_writes_one_array() {
        let get = |s: &Arc<AppState>, limit| flows(State(s.clone()), Query(FlowsParams { limit: Some(limit) }));
        let read = |r: Response| async {
            let body = axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<Vec<FlowEvent>>(&body).unwrap()
        };
        let s = AppState::new(true, 10_000);
        assert!(read(get(&s, 10).await).await.is_empty());
        ingest(&s, 5000, &[]);
        let all = read(get(&s, 4500).await).await;
        assert_eq!(ids(&all), (501..=5000).collect::<Vec<_>>());
        assert_eq!(ids(&read(get(&s, 2).await).await), [4999, 5000]);
        // Compressing it asks for more after the end.
        let mut chunks = std::pin::pin!(flows_json(s, 1));
        while chunks.next().await.is_some() {}
        assert!(chunks.next().await.is_none());
    }

    #[test]
    fn labels_come_before_the_flows_that_have_them() {
        use common::ServerMsg;
        let s = AppState::new(true, 100);
        let mut d = FlowDetail::default();
        d.source.labels = vec!["k8s:app=web".into()];
        s.ingest(d.clone());
        s.ingest(d);
        let first = decode(&catch_up(&s, &mut page(100, 1)));
        let ServerMsg::Labels(labels) = &first[1] else { panic!("not Labels") };
        let ServerMsg::Flows(flows) = &first[2] else { panic!("not Flows") };
        assert_eq!(labels.sets, [(flows[0].src_label_set, vec!["k8s:app=web".to_string()])]);
        // A page of an older server wouldn't know what to do with them.
        let mut old = Page { current: false, ..page(100, 1) };
        assert!(matches!(decode(&catch_up(&s, &mut old))[..], [ServerMsg::Status(_), ServerMsg::Flows(_)]));
    }

    #[test]
    fn a_page_that_missed_a_graph_gets_it_whole() {
        use common::ServerMsg;
        let s = AppState::new(true, 100);
        let _page = s.tx.subscribe();
        let mut page = page(100, 0);
        page.whole_graph(&s);
        let have = page.graph;
        let delta: Arc<str> = "delta".into();
        assert!(page.graph_msgs(&s, have, delta.clone()).is_empty(), "older than what it has");
        assert_eq!(page.graph_msgs(&s, have + 1, delta.clone()), std::slice::from_ref(&delta));
        assert!(matches!(decode(&page.graph_msgs(&s, have + 3, delta.clone()))[..], [ServerMsg::Graph(_)]));
        page.current = false;
        let next = page.graph + 1;
        assert!(matches!(decode(&page.graph_msgs(&s, next, delta))[..], [ServerMsg::Graph(_)]));
    }

    #[test]
    fn a_slow_page_catches_up() {
        use common::ServerMsg;
        let s = AppState::new(true, 300);
        ingest(&s, 1000, &[]);
        let mut page = page(100, 600);
        let msgs = decode(&catch_up(&s, &mut page));
        assert!(matches!(msgs[0], ServerMsg::Status(_)));
        let ServerMsg::Flows(flows) = &msgs[1] else { panic!("not Flows") };
        assert_eq!((flows[0].id, flows.len()), (701, 300));
        assert_eq!(msgs[2], ServerMsg::Skipped(Skipped { unchecked: 100, ..Default::default() }));
        assert_eq!(decode(&catch_up(&s, &mut page)).len(), 1, "nothing twice");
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
