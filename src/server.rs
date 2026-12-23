//! REST API, live event stream and embedded dashboard.

use std::{
    net::IpAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket},
        DefaultBodyLimit, Path as UrlPath, Query, Request, State, WebSocketUpgrade,
    },
    http::{header, HeaderMap, Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rust_embed::RustEmbed;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use tokio::sync::{
    broadcast::{self, error::RecvError},
    Notify,
};

use crate::{model::*, store::Store};

const POLL: Duration = Duration::from_millis(150);
/// While no dashboard is open, so that a server left running costs next to nothing.
const IDLE_POLL: Duration = Duration::from_secs(1);
const CLEANUP: Duration = Duration::from_secs(60 * 60);

#[derive(RustEmbed)]
#[folder = "ui/dist"]
struct Ui;

#[derive(Clone)]
struct App {
    store: Arc<Mutex<Store>>,
    /// A second connection, so that reads don't queue behind a write that is
    /// waiting for another process.
    reader: Arc<Mutex<Store>>,
    live: broadcast::Sender<String>,
    hosts: Arc<Hosts>,
    delete_after_days: Option<u32>,
    database: Arc<str>,
    background: bool,
    stop: Arc<Notify>,
}

pub struct Options {
    pub hosts: Hosts,
    pub delete_after_days: Option<u32>,
    /// Reported so that a newer version knows it may replace this server.
    pub background: bool,
    /// Notified when the server should stop.
    pub stop: Arc<Notify>,
}

/// Which Host headers to accept. A hostile site can point its own domain at
/// this machine (DNS rebinding), so names must be known in advance.
pub struct Hosts {
    pub loopback_only: bool,
    pub names: Vec<String>,
}

impl Hosts {
    fn allows(&self, host: &str) -> bool {
        let name = match host.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or(""),
            None => host.split(':').next().unwrap_or(""),
        };
        match name.parse::<IpAddr>() {
            Ok(ip) => !self.loopback_only || ip.is_loopback(),
            Err(_) => {
                name.eq_ignore_ascii_case("localhost")
                    || self.names.iter().any(|n| n.eq_ignore_ascii_case(name))
            }
        }
    }
}

impl App {
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> std::result::Result<T, ApiError> {
        with(self.store.clone(), f).await
    }

    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
    ) -> std::result::Result<T, ApiError> {
        with(self.reader.clone(), f).await
    }
}

async fn with<T: Send + 'static>(
    store: Arc<Mutex<Store>>,
    f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    tokio::task::spawn_blocking(move || {
        // A panic rolls its transaction back, so the store is still usable.
        f(&mut store.lock().unwrap_or_else(|e| e.into_inner()))
    })
    .await
    .map_err(|_| ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into()))?
    .map_err(ApiError::from)
}

struct ApiError(StatusCode, String);

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        let code = match e {
            Error::NotFound(_) => StatusCode::NOT_FOUND,
            Error::Invalid(_) => StatusCode::BAD_REQUEST,
            Error::Conflict(_) => StatusCode::CONFLICT,
            Error::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError(code, e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type Reply = std::result::Result<Json<Value>, ApiError>;

fn body<T: DeserializeOwned>(bytes: &Bytes) -> std::result::Result<T, ApiError> {
    // Lets endpoints whose fields are all optional be called with no body.
    let raw: &[u8] = if bytes.is_empty() { b"{}" } else { bytes };
    serde_json::from_slice(raw).map_err(|e| {
        ApiError(
            StatusCode::BAD_REQUEST,
            format!("invalid request body: {e}"),
        )
    })
}

/// Lets `agentplan start` tell whether a running server uses the same data.
pub fn database_id(db: &Path) -> String {
    let path = std::fs::canonicalize(db).unwrap_or_else(|_| db.to_path_buf());
    path.display().to_string()
}

/// Builds the router and starts the task that feeds live events. Agents write
/// from other processes, so new events are found by polling the event log.
pub fn router(db: &Path, options: Options) -> Result<Router> {
    let delete_after_days = options.delete_after_days;
    let store = Store::open(db)?;
    let mut tail = Store::open(db)?;
    let mut last = tail.last_event_id()?;
    let (live, _) = broadcast::channel(1024);
    let tx = live.clone();
    std::thread::spawn(move || {
        let mut cleaned: Option<Instant> = None;
        loop {
            let watched = tx.receiver_count() > 0;
            std::thread::sleep(if watched { POLL } else { IDLE_POLL });
            // Errors here are transient (e.g. a busy database); try again next time.
            let _ = tail.sweep();
            if let Some(days) = delete_after_days {
                if cleaned.is_none_or(|t| t.elapsed() >= CLEANUP) {
                    cleaned = Some(Instant::now());
                    match tail.delete_untouched(Duration::from_secs(u64::from(days) * 86400)) {
                        Ok(0) => {}
                        Ok(n) => println!("Deleted {n} project(s) untouched for {days} days"),
                        Err(e) => eprintln!("could not delete old projects: {e}"),
                    }
                }
            }
            for mut e in tail.events_after(last).unwrap_or_default() {
                last = e.id;
                e.data = Value::Null;
                let _ = tx.send(json!(e).to_string());
            }
        }
    });

    let app = App {
        store: Arc::new(Mutex::new(store)),
        reader: Arc::new(Mutex::new(Store::open(db)?)),
        live,
        hosts: Arc::new(options.hosts),
        delete_after_days,
        database: database_id(db).into(),
        background: options.background,
        stop: options.stop,
    };
    Ok(Router::new()
        .route("/api/health", get(health))
        .route("/api/shutdown", post(shutdown))
        .route("/api/projects", get(list_projects).post(create_project))
        .route("/api/projects/{id}", get(get_plan).delete(delete_project))
        .route("/api/projects/{id}/ready", get(get_ready))
        .route("/api/projects/{id}/tasks", post(create_tasks))
        .route("/api/projects/{id}/changes", post(update_plan))
        .route("/api/projects/{id}/events", get(list_events))
        .route("/api/tasks/{id}", get(get_task))
        .route("/api/tasks/{id}/claim", post(claim))
        .route("/api/tasks/{id}/complete", post(complete))
        .route("/api/tasks/{id}/approve", post(approve))
        .route("/api/tasks/{id}/release", post(release))
        .route("/api/live", get(live_events))
        .fallback(assets)
        .layer(DefaultBodyLimit::max(8 << 20))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app))
}

/// There is no login, so keep other websites out: a page the user visits must
/// not be able to reach this server through their browser.
async fn guard(State(app): State<App>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = req
        .uri()
        .authority()
        .map(|a| a.as_str())
        .or_else(|| headers.get(header::HOST).and_then(|h| h.to_str().ok()))
        .unwrap_or("");
    let deny = |m: &str| ApiError(StatusCode::FORBIDDEN, m.into()).into_response();
    if !app.hosts.allows(host) {
        return deny("unexpected Host header; see `agentplan start --allow-host`");
    }
    let is_ws = headers.contains_key(header::UPGRADE);
    if is_ws || !matches!(*req.method(), Method::GET | Method::HEAD) {
        if let Some(origin) = headers.get(header::ORIGIN) {
            let origin = origin.to_str().unwrap_or("");
            if origin.split_once("://").map(|(_, h)| h) != Some(host) {
                return deny("cross-origin request refused");
            }
        }
    }
    next.run(req).await
}

async fn health(State(app): State<App>) -> Json<Value> {
    Json(
        json!({ "service": "agentplan", "version": env!("CARGO_PKG_VERSION"),
                 "delete_after_days": app.delete_after_days, "database": &*app.database,
                 "background": app.background }),
    )
}

async fn shutdown(State(app): State<App>) -> Json<Value> {
    tokio::spawn(async move {
        // Leaves time to send the reply.
        tokio::time::sleep(Duration::from_millis(100)).await;
        app.stop.notify_one();
    });
    Json(json!({ "stopping": true }))
}

async fn list_projects(State(app): State<App>) -> Reply {
    Ok(Json(json!(app.read(|s| s.projects(None)).await?)))
}

fn default_actor() -> String {
    "api".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectBody {
    goal: String,
    workspace: Option<String>,
    #[serde(default = "default_actor")]
    actor: String,
}

async fn create_project(State(app): State<App>, b: Bytes) -> Reply {
    let b: ProjectBody = body(&b)?;
    let p = app
        .run(move |s| s.create_project(&b.goal, b.workspace.as_deref(), &b.actor))
        .await?;
    Ok(Json(json!(p)))
}

async fn get_plan(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Reply {
    Ok(Json(json!(app.read(move |s| s.plan(&id)).await?)))
}

async fn delete_project(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Reply {
    app.run(move |s| s.delete_project(&id, "human")).await?;
    Ok(Json(json!({ "deleted": true })))
}

async fn get_ready(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Reply {
    let mut plan = app.read(move |s| s.plan(&id)).await?;
    plan.tasks.retain(|t| t.status == Status::Ready);
    Ok(Json(json!(plan)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TasksBody {
    tasks: Vec<NewTask>,
    #[serde(default)]
    dependencies: Vec<Dependency>,
    #[serde(default = "default_actor")]
    actor: String,
}

async fn create_tasks(State(app): State<App>, UrlPath(id): UrlPath<String>, b: Bytes) -> Reply {
    let b: TasksBody = body(&b)?;
    let tasks = app
        .run(move |s| s.create_tasks(&id, &b.tasks, &b.dependencies, &b.actor))
        .await?;
    Ok(Json(json!(tasks)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangesBody {
    changes: Vec<Change>,
    #[serde(default = "default_actor")]
    actor: String,
}

async fn update_plan(State(app): State<App>, UrlPath(id): UrlPath<String>, b: Bytes) -> Reply {
    let b: ChangesBody = body(&b)?;
    let (plan, _) = app
        .run(move |s| s.update_plan(&id, &b.changes, &b.actor))
        .await?;
    Ok(Json(json!(plan)))
}

#[derive(Deserialize)]
struct EventsQuery {
    task_id: Option<String>,
    before: Option<i64>,
    limit: Option<i64>,
    /// Leave out `data`, which can hold whole results.
    #[serde(default)]
    brief: bool,
}

async fn list_events(
    State(app): State<App>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<EventsQuery>,
) -> Reply {
    let mut events = app
        .read(move |s| s.events(&id, q.task_id.as_deref(), q.before, q.limit.unwrap_or(100)))
        .await?;
    if q.brief {
        events.iter_mut().for_each(|e| e.data = Value::Null);
    }
    Ok(Json(json!(events)))
}

async fn get_task(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Reply {
    Ok(Json(json!(app.read(move |s| s.task(&id)).await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimBody {
    #[serde(default = "default_actor")]
    worker: String,
    lease_seconds: Option<i64>,
    claim_token: Option<String>,
}

async fn claim(State(app): State<App>, UrlPath(id): UrlPath<String>, b: Bytes) -> Reply {
    let b: ClaimBody = body(&b)?;
    let c = app
        .run(move |s| s.claim(&id, &b.worker, b.lease_seconds, b.claim_token.as_deref()))
        .await?;
    Ok(Json(json!(c)))
}

async fn complete(State(app): State<App>, UrlPath(id): UrlPath<String>, b: Bytes) -> Reply {
    let b: Completion = body(&b)?;
    Ok(Json(json!(app.run(move |s| s.complete(&id, &b)).await?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveBody {
    seen: Option<Seen>,
}

async fn approve(State(app): State<App>, UrlPath(id): UrlPath<String>, b: Bytes) -> Reply {
    let b: ApproveBody = body(&b)?;
    let t = app
        .run(move |s| s.approve(&id, b.seen.as_ref(), "human"))
        .await?;
    Ok(Json(json!(t)))
}

async fn release(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Reply {
    let t = app.run(move |s| s.force_release(&id, "human")).await?;
    Ok(Json(json!(t)))
}

async fn live_events(State(app): State<App>, ws: WebSocketUpgrade) -> Response {
    let rx = app.live.subscribe();
    ws.on_upgrade(move |socket| stream(socket, rx))
}

async fn stream(mut socket: WebSocket, mut rx: broadcast::Receiver<String>) {
    loop {
        let text = tokio::select! {
            event = rx.recv() => match event {
                Ok(text) => text,
                Err(RecvError::Lagged(_)) => json!({ "kind": "resync" }).to_string(),
                Err(RecvError::Closed) => return,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(_)) => continue,
                _ => return,
            },
        };
        if socket.send(Message::Text(text.into())).await.is_err() {
            return;
        }
    }
}

async fn assets(uri: Uri, method: Method) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") || !matches!(method, Method::GET | Method::HEAD) {
        return ApiError(StatusCode::NOT_FOUND, "no such endpoint".into()).into_response();
    }
    let path = if path.is_empty() { "index.html" } else { path };
    let Some(file) = Ui::get(path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let mut headers = HeaderMap::new();
    if let Ok(v) = file.metadata.mimetype().parse() {
        headers.insert(header::CONTENT_TYPE, v);
    }
    // Vite puts a content hash in the name of everything under assets/.
    let cache = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(cache),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(
            "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'",
        ),
    );
    (headers, file.data).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    async fn send(
        r: &Router,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        b: &str,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path);
        if !headers.iter().any(|(k, _)| *k == "host") {
            req = req.header("host", "localhost:7842");
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let res = r
            .clone()
            .oneshot(req.body(Body::from(b.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn router(db: &Path, hosts: Hosts, delete_after_days: Option<u32>) -> Result<Router> {
        super::router(
            db,
            Options {
                hosts,
                delete_after_days,
                background: false,
                stop: Default::default(),
            },
        )
    }

    fn hosts(loopback_only: bool) -> Hosts {
        Hosts {
            loopback_only,
            names: vec!["plans.lan".into()],
        }
    }

    #[test]
    fn known_hosts() {
        let check = |only, list: &[(&str, bool)]| {
            for (host, ok) in list {
                assert_eq!(hosts(only).allows(host), *ok, "{host} {only}");
            }
        };
        check(
            true,
            &[
                ("localhost:1", true),
                ("127.0.0.1:1", true),
                ("[::1]:1", true),
                ("192.168.1.5:1", false),
                ("plans.lan:1", true),
                ("evil.test:1", false),
                ("", false),
            ],
        );
        check(
            false,
            &[
                ("192.168.1.5:1", true),
                ("[fe80::1]:1", true),
                ("PLANS.lan", true),
                ("evil.test:1", false),
                ("127.0.0.1.evil.test", false),
            ],
        );
    }

    #[tokio::test]
    async fn rest_flow_and_error_codes() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(&dir.path().join("t.db"), hosts(true), None).unwrap();
        let (_, p) = send(&r, "POST", "/api/projects", &[], r#"{"goal":"g"}"#).await;
        let p = p["id"].as_str().unwrap().to_string();
        let tasks = r#"{"tasks":[{"key":"a","title":"A"},{"key":"b","title":"B"}],"dependencies":[{"task":"b","depends_on":"a"}]}"#;
        assert_eq!(
            send(&r, "POST", &format!("/api/projects/{p}/tasks"), &[], tasks)
                .await
                .0,
            200
        );
        let (_, ready) = send(&r, "GET", &format!("/api/projects/{p}/ready"), &[], "").await;
        assert_eq!(ready["tasks"].as_array().unwrap().len(), 1);
        let claim = format!("/api/tasks/{p}.a/claim");
        let (_, c) = send(&r, "POST", &claim, &[], "").await;
        assert_eq!(send(&r, "POST", &claim, &[], "").await.0, 409);
        let (_, t) = send(&r, "GET", &format!("/api/tasks/{p}.a"), &[], "").await;
        assert!(t.get("claim_token").is_none());
        let b = json!({"claim_token": c["claim_token"], "result": {"n": 1}}).to_string();
        let (code, done) = send(&r, "POST", &format!("/api/tasks/{p}.a/complete"), &[], &b).await;
        assert_eq!(
            (code.as_u16(), &done["newly_ready"][0]),
            (200, &json!(format!("{p}.b")))
        );
        let path = format!("/api/projects/{p}");
        let evil = [("origin", "http://evil.test")];
        assert_eq!(send(&r, "DELETE", &path, &evil, "").await.0, 403);
        assert_eq!(send(&r, "DELETE", &path, &[], "").await.0, 200);
        assert_eq!(send(&r, "GET", &path, &[], "").await.0, 404);
        assert_eq!(send(&r, "GET", "/api/projects/nope", &[], "").await.0, 404);
        assert_eq!(send(&r, "GET", "/api/nope", &[], "").await.0, 404);
        assert_eq!(send(&r, "POST", "/api/projects", &[], "{").await.0, 400);
    }

    #[tokio::test]
    async fn refuses_other_websites() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(&dir.path().join("t.db"), hosts(true), None).unwrap();
        let goal = r#"{"goal":"g"}"#;
        assert_eq!(
            send(
                &r,
                "GET",
                "/api/projects",
                &[("host", "evil.test:7842")],
                ""
            )
            .await
            .0,
            403
        );
        assert_eq!(
            send(
                &r,
                "POST",
                "/api/projects",
                &[("origin", "http://evil.test")],
                goal
            )
            .await
            .0,
            403
        );
        assert_eq!(
            send(
                &r,
                "GET",
                "/api/live",
                &[("upgrade", "websocket"), ("origin", "http://evil.test")],
                ""
            )
            .await
            .0,
            403
        );
        assert_eq!(
            send(
                &r,
                "POST",
                "/api/projects",
                &[("origin", "http://localhost:7842")],
                goal
            )
            .await
            .0,
            200
        );
        assert_eq!(
            send(&r, "GET", "/api/projects", &[("host", "[::1]:7842")], "")
                .await
                .0,
            200
        );
    }

    #[tokio::test]
    async fn only_the_exact_origin_may_write() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(&dir.path().join("t.db"), hosts(true), None).unwrap();
        for origin in [
            "http://localhost.evil.test",
            "http://localhost:7842.evil.test",
            "http://localhost:3000",
            "null",
        ] {
            for (method, path, upgrade) in [
                ("POST", "/api/projects", None),
                ("DELETE", "/api/projects/p", None),
                ("POST", "/api/shutdown", None),
                ("GET", "/api/live", Some(("upgrade", "websocket"))),
            ] {
                let mut headers = vec![("origin", origin)];
                headers.extend(upgrade);
                let (code, _) = send(&r, method, path, &headers, r#"{"goal":"g"}"#).await;
                assert_eq!(code, 403, "{method} {origin}");
            }
        }
    }

    #[tokio::test]
    async fn stale_approvals_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(&dir.path().join("t.db"), hosts(true), None).unwrap();
        let (_, p) = send(&r, "POST", "/api/projects", &[], r#"{"goal":"g"}"#).await;
        let p = p["id"].as_str().unwrap();
        let tasks = r#"{"tasks":[{"key":"a","title":"A","requires_approval":true}]}"#;
        send(&r, "POST", &format!("/api/projects/{p}/tasks"), &[], tasks).await;
        let path = format!("/api/tasks/{p}.a/approve");
        let old = r#"{"seen":{"title":"Old"}}"#;
        assert_eq!(send(&r, "POST", &path, &[], old).await.0, 409);
        let now = r#"{"seen":{"title":"A","description":"","depends_on":[]}}"#;
        let (code, t) = send(&r, "POST", &path, &[], now).await;
        assert_eq!((code.as_u16(), &t["status"]), (200, &json!("ready")));
    }

    #[test]
    fn old_projects_are_deleted_only_when_asked() {
        for days in [None, Some(1)] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("t.db");
            let mut s = Store::open(&db).unwrap();
            let age = |id: &str, hours: i64| {
                let at = crate::store::now_ms() - hours * 3_600_000;
                rusqlite::Connection::open(&db)
                    .unwrap()
                    .execute(
                        "UPDATE projects SET updated_at=?2 WHERE id=?1",
                        rusqlite::params![id, at],
                    )
                    .unwrap();
            };
            let old = s.create_project("old", None, "t").unwrap().id;
            let recent = s.create_project("recent", None, "t").unwrap().id;
            age(&old, 48);
            age(&recent, 2);
            let _router = router(&db, hosts(true), days).unwrap();
            let deadline =
                Instant::now() + Duration::from_secs(if days.is_some() { 10 } else { 2 });
            while s.plan(&old).is_ok() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(s.plan(&old).is_err(), days.is_some());
            assert!(s.plan(&recent).is_ok());
        }
    }

    #[test]
    fn other_processes_changes_reach_the_live_stream() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = rt.block_on(async {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let r = router(&db, hosts(true), None).unwrap();
            tokio::spawn(async move { axum::serve(l, r).await });
            addr
        });
        let tcp = std::net::TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let (mut ws, _) = tungstenite::client(format!("ws://{addr}/api/live"), tcp).unwrap();
        let mut next = |kind: &str| -> Value {
            loop {
                let text = ws.read().unwrap().into_text().unwrap();
                let e: Value = serde_json::from_str(&text).unwrap();
                if e["kind"] == kind {
                    return e;
                }
            }
        };
        let mut s = Store::open(&db).unwrap();
        let p = s.create_project("g", None, "t").unwrap().id;
        let e = next("project_created");
        assert_eq!(e["project_id"], json!(p));
        assert!(e.get("data").is_none());
        let task = |key: &str, requires_approval| NewTask {
            key: Some(key.into()),
            title: "T".into(),
            requires_approval,
            ..Default::default()
        };
        s.create_tasks(&p, &[task("a", false), task("b", true)], &[], "t")
            .unwrap();
        s.approve(&format!("{p}.b"), None, "human").unwrap();
        assert_eq!(next("task_approved")["task_id"], json!(format!("{p}.b")));
        s.claim(&format!("{p}.a"), "w", None, None).unwrap();
        next("task_claimed");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE tasks SET lease_expires_at=1 WHERE status='running'",
                [],
            )
            .unwrap();
        // Nobody else touches the database, so the server has to notice.
        next("lease_expired");
        rt.shutdown_background();
    }

    #[tokio::test]
    async fn reads_do_not_wait_for_blocked_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let r = router(&db, hosts(true), None).unwrap();
        let other = rusqlite::Connection::open(&db).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let write = tokio::spawn({
            let r = r.clone();
            async move { send(&r, "POST", "/api/projects", &[], r#"{"goal":"g"}"#).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let read = send(&r, "GET", "/api/projects", &[], "");
        let (code, _) = tokio::time::timeout(Duration::from_secs(3), read)
            .await
            .expect("the read waited for the write");
        assert_eq!(code, 200);
        assert!(!write.is_finished());
        other.execute_batch("ROLLBACK").unwrap();
        assert_eq!(write.await.unwrap().0, 200);
    }

    #[tokio::test]
    async fn brief_events_leave_out_data() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(&dir.path().join("t.db"), hosts(true), None).unwrap();
        let (_, p) = send(&r, "POST", "/api/projects", &[], r#"{"goal":"g"}"#).await;
        let path = format!("/api/projects/{}/events", p["id"].as_str().unwrap());
        let (_, full) = send(&r, "GET", &path, &[], "").await;
        assert_eq!(full[0]["data"]["goal"], "g");
        let (_, brief) = send(&r, "GET", &format!("{path}?brief=true"), &[], "").await;
        assert_eq!(brief[0]["kind"], "project_created");
        assert!(brief[0].get("data").is_none());
    }
}
