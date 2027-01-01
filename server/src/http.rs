// Copyright 2026 OpenObserve Inc.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! The HTTP API, whose addresses for writing are those of OpenObserve.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Extension, Form, Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, RawQuery, Request, State},
    http::{Extensions, HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use futures::StreamExt;
use hmac::{Hmac, Mac};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower_http::decompression::RequestDecompressionLayer;

use crate::{
    clusters::{self, Clusters},
    config::{Config, GATEWAY, Gateway},
    engine::{Data, Engine, Kept, Unwritten, clean_name, now},
    logins::{Attempts, Ended},
    metrics::{self, Labels, Metrics, Summary},
    promql::{self, Output, Series},
    quotas::Quotas,
    record::{self, MAX_CHUNK, Refused, TIME},
    search::{self, Search},
    serve::Peer,
};

const SECOND: i64 = 1_000_000;
const COOKIE: &str = "edge_session";
const SESSION_SECONDS: i64 = 7 * 86_400;
const MAX_LOGIN: usize = 4096;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BODY: usize = 32 << 20;
/// Enough for the largest request, as its body and then as records.
const WRITE_MEMORY: usize = MAX_BODY + MAX_CHUNK + (2 << 10);
/// How much of it the requests of one login can have, so that none keeps the others out.
const LOGIN_MEMORY: usize = MAX_CHUNK + (2 << 10);
/// One login cannot have them all.
const PARSERS: usize = 2;
/// How long a client can send nothing in the middle of a request.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// The time for a body, and a second more for each so many bytes of it.
const BODY_TIME: Duration = Duration::from_secs(60);
const BODY_SPEED: usize = 16 << 10;
const MAX_ROWS: usize = 100_000;

#[derive(RustEmbed)]
#[folder = "../web/dist/"]
#[allow_missing = true]
struct Assets;

#[derive(Clone)]
struct App {
    engine: Arc<Engine>,
    config: Arc<Config>,
    clusters: Option<Arc<Clusters>>,
    attempts: Arc<Attempts>,
    ended: Arc<Ended>,
    quotas: Option<Arc<Quotas>>,
    /// The KB that requests to write can still have in the memory.
    memory: Arc<Semaphore>,
    /// How many of them can be parsed at once.
    parsers: Arc<Semaphore>,
    shares: Arc<Mutex<HashMap<Login, Arc<Share>>>>,
}

/// What the requests of one login can have at most.
struct Share {
    memory: Arc<Semaphore>,
    parsers: Arc<Semaphore>,
}

/// Memory for a request, both of its login and of all.
struct Reserved {
    share: Arc<Share>,
    own: OwnedSemaphorePermit,
    all: OwnedSemaphorePermit,
}

impl Reserved {
    fn new(app: &App, share: Arc<Share>, bytes: usize) -> Result<Self, Failure> {
        let size = (bytes >> 10) as u32 + 1;
        let take = |memory: &Arc<Semaphore>| memory.clone().try_acquire_many_owned(size);
        let (Ok(own), Ok(all)) = (take(&share.memory), take(&app.memory)) else {
            return Err(is_busy());
        };
        Ok(Self { share, own, all })
    }

    /// Has enough for so many bytes from now on.
    fn grow(&mut self, app: &App, bytes: usize) -> Result<(), Failure> {
        let missing = (bytes >> 10) + 1 - self.all.num_permits();
        if missing > 0 {
            let more = Self::new(app, self.share.clone(), (missing - 1) << 10)?;
            self.own.merge(more.own);
            self.all.merge(more.all);
        }
        Ok(())
    }
}

/// Who sends a request.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Login {
    Main,
    /// Can only write, and only as this cluster.
    Cluster(String),
}

impl Login {
    fn cluster(&self) -> Option<&str> {
        match self {
            Self::Main => None,
            Self::Cluster(name) => Some(name),
        }
    }
}

#[derive(Debug)]
struct Failure(StatusCode, String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let body = json!({ "code": self.0.as_u16(), "message": self.1 });
        (self.0, Json(body)).into_response()
    }
}

impl From<lance_core::Error> for Failure {
    fn from(error: lance_core::Error) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
    }
}

fn bad_request(message: impl Into<String>) -> Failure {
    Failure(StatusCode::BAD_REQUEST, message.into())
}

type Reply = Result<Json<Value>, Failure>;

pub fn router(engine: Arc<Engine>, config: Config) -> io::Result<Router> {
    Ok(routes(app(engine, config)?))
}

fn app(engine: Arc<Engine>, config: Config) -> io::Result<App> {
    let clusters = match (&config.clusters_file, &config.clusters) {
        (Some(path), _) => Some(Clusters::open(path.clone(), &config.user)?),
        (None, Some(text)) => {
            let clusters = Clusters::from_text(text, &config.user);
            Some(clusters.map_err(|e| io::Error::other(format!("MINOBSERVE_CLUSTERS: {e}")))?)
        }
        (None, None) => None,
    };
    Ok(App {
        engine,
        clusters: clusters.map(Arc::new),
        attempts: Arc::default(),
        ended: Arc::new(Ended::open(config.data_dir.join("ended_sessions"))?),
        quotas: config.cluster_quota.map(|q| Arc::new(Quotas::new(q))),
        config: Arc::new(config),
        memory: Arc::new(Semaphore::new(WRITE_MEMORY >> 10)),
        parsers: Arc::new(Semaphore::new(PARSERS)),
        shares: Arc::default(),
    })
}

fn routes(app: App) -> Router {
    let prometheus = Router::new()
        .route("/query", get(query).post(query_form))
        .route("/query_range", get(query_range).post(query_range_form))
        .route("/labels", get(labels))
        .route("/label/{name}/values", get(label_values))
        .route("/series", get(series))
        .route("/metadata", get(metadata));
    let read = Router::new()
        .route("/organizations", get(organizations))
        .route("/{org}/streams", get(streams))
        .route("/{org}/_query", post(search))
        .nest("/{org}/prometheus/api/v1", prometheus)
        .layer(RequestDecompressionLayer::new())
        .layer(middleware::from_fn_with_state(app.clone(), main_only));
    let write = Router::new()
        .route("/{org}/{stream}/_json", post(write_logs))
        .route("/{org}/{stream}/_multi", post(write_logs))
        .layer(RequestDecompressionLayer::new())
        // not below the layer above, which refuses the snappy that remote write announces
        .route("/{org}/prometheus/api/v1/write", post(write_metrics))
        .layer(middleware::from_fn_with_state(app.clone(), main_or_cluster));
    let api = read.merge(write).layer(DefaultBodyLimit::max(MAX_BODY));
    Router::new()
        .nest("/api", api)
        .route("/auth/login", post(log_in))
        .route("/config/logout", get(log_out))
        .route("/healthz", get(health))
        .route("/writez", get(ready))
        .route("/", get(|| async { Redirect::temporary("web/") }))
        .route("/web", get(|| async { Redirect::temporary("web/") }))
        .fallback(get(asset))
        .layer(middleware::map_response(protect))
        .with_state(app)
}

impl App {
    fn signature(&self, text: &str) -> Hmac<Sha256> {
        let key = format!("{}\0{}", self.config.user, self.config.password);
        let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("any key length");
        mac.update(text.as_bytes());
        mac
    }

    /// Compares in a time that does not depend on where they differ.
    fn is_same(&self, given: &str, right: &str) -> bool {
        let right = self.signature(right).finalize().into_bytes();
        self.signature(given).verify(&right).is_ok()
    }

    fn is_main(&self, user: &str, password: &str) -> bool {
        let right = format!("{}\0{}", self.config.user, self.config.password);
        self.is_same(&format!("{user}\0{password}"), &right)
    }

    /// The logins that can only write, or nothing for every other name. Somebody who guesses can
    /// keep out an agent only if it has the same address and has not sent anything yet.
    fn writer_login(
        &self,
        address: IpAddr,
        user: &str,
        password: &str,
        headers: &HeaderMap,
    ) -> Option<Result<Login, Failure>> {
        let clusters = self.clusters.as_ref();
        let of_cluster = clusters.and_then(|clusters| clusters.password(user));
        let gateway = self.config.gateway.as_ref().filter(|_| user == GATEWAY);
        if of_cluster.is_none() && gateway.is_none() {
            return None;
        }
        let attempts = &self.attempts;
        if attempts.is_blocked(address, Some(user)) && !attempts.is_known(address, user) {
            attempts.report(address, user);
            return Some(Err(too_many_tries()));
        }
        let is_cluster = of_cluster.is_some_and(|right| self.is_same(password, &right));
        let is_gateway = gateway.is_some_and(|gateway| self.is_same(password, &gateway.password));
        if !is_cluster && !is_gateway {
            let is_blocked = attempts.is_blocked(address, Some(user));
            attempts.failed(address, Some(user));
            attempts.report(address, user);
            return Some(Err(if is_blocked {
                too_many_tries()
            } else {
                is_wrong()
            }));
        }
        attempts.worked(address, user);
        let login = match gateway.filter(|_| !is_cluster) {
            Some(gateway) => named_by(gateway, headers).map(Login::Cluster),
            None => Some(Login::Cluster(user.to_string())),
        };
        Some(login.ok_or_else(is_wrong))
    }

    fn main_login(&self, address: IpAddr, user: &str, password: &str) -> Result<Login, Failure> {
        if self.attempts.is_blocked(address, None) {
            self.attempts.report(address, user);
            return Err(too_many_tries());
        }
        if self.is_main(user, password) {
            return Ok(Login::Main);
        }
        self.attempts.failed(address, None);
        self.attempts.report(address, user);
        Err(is_wrong())
    }

    /// The address of the client, as far as it is known.
    fn address(&self, headers: &HeaderMap, extensions: &Extensions) -> IpAddr {
        let header = self.config.client_ip_header.as_ref();
        let named = header.and_then(|name| {
            // a client can send some of its own, but the proxy adds the last one
            let last = headers.get_all(name).iter().next_back()?.to_str().ok()?;
            last.rsplit(',').next()?.trim().parse().ok()
        });
        let peer = extensions.get().map(|Peer(address)| *address);
        named.or(peer).unwrap_or(Ipv4Addr::UNSPECIFIED.into())
    }

    fn session(&self) -> String {
        let end = now() / SECOND + SESSION_SECONDS;
        let text = format!("{end}.{}", uuid::Uuid::new_v4().simple());
        let signature = self.signature(&text).finalize().into_bytes();
        format!("{text}.{}", BASE64_STANDARD.encode(signature))
    }

    /// The end and the ID of a session that is valid.
    fn check_session<'a>(&self, session: &'a str) -> Option<(i64, &'a str)> {
        let (text, signature) = session.rsplit_once('.')?;
        let signature = BASE64_STANDARD.decode(signature).ok()?;
        self.signature(text).verify_slice(&signature).ok()?;
        let (end, id) = text.split_once('.')?;
        let end = end.parse().ok()?;
        (end > now() / SECOND && !self.ended.contains(id)).then_some((end, id))
    }

    fn sessions<'a>(&self, headers: &'a HeaderMap) -> impl Iterator<Item = (i64, &'a str)> {
        let cookies = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
        cookies
            .unwrap_or_default()
            .split("; ")
            .filter_map(|cookie| {
                let value = cookie.strip_prefix(COOKIE)?.strip_prefix('=')?;
                self.check_session(value)
            })
    }

    fn find_login(&self, request: &Request) -> Result<Login, Failure> {
        let headers = request.headers();
        let basic = headers.get(header::AUTHORIZATION);
        let basic = basic.and_then(|value| value.to_str().ok()?.strip_prefix("Basic "));
        let Some(basic) = basic else {
            let session = self.sessions(headers).next();
            return session.map(|_| Login::Main).ok_or_else(please_log_in);
        };
        let decoded = BASE64_STANDARD.decode(basic).unwrap_or_default();
        let decoded = String::from_utf8(decoded).unwrap_or_default();
        let (user, password) = decoded.split_once(':').ok_or_else(please_log_in)?;
        let address = self.address(headers, request.extensions());
        let login = self.writer_login(address, user, password, headers);
        // every other name gets the same replies, so that nobody can find out the right one
        login.unwrap_or_else(|| self.main_login(address, user, password))
    }
}

fn too_many_tries() -> Failure {
    let message = "Too many wrong passwords. Try again in a minute".to_string();
    Failure(StatusCode::TOO_MANY_REQUESTS, message)
}

fn is_wrong() -> Failure {
    let message = "The name or password is wrong".to_string();
    Failure(StatusCode::UNAUTHORIZED, message)
}

/// The cluster that a gateway names.
fn named_by(gateway: &Gateway, headers: &HeaderMap) -> Option<String> {
    let mut names = headers.get_all(&gateway.header).iter();
    // a second one can come from a client, through a gateway that only adds its own
    let (Some(name), None) = (names.next(), names.next()) else {
        return None;
    };
    let name = name.to_str().ok().filter(|name| clusters::is_name(name));
    name.map(String::from)
}

async fn main_only(
    State(app): State<App>,
    request: Request,
    next: Next,
) -> Result<Response, Failure> {
    match app.find_login(&request)? {
        Login::Main => Ok(next.run(request).await),
        Login::Cluster(_) => {
            let message = "The login of a cluster can only write".to_string();
            Err(Failure(StatusCode::FORBIDDEN, message))
        }
    }
}

async fn main_or_cluster(
    State(app): State<App>,
    mut request: Request,
    next: Next,
) -> Result<Response, Failure> {
    let login = app.find_login(&request)?;
    request.extensions_mut().insert(login);
    Ok(next.run(request).await)
}

fn please_log_in() -> Failure {
    Failure(StatusCode::UNAUTHORIZED, "Please log in".into())
}

#[derive(Deserialize)]
struct LoginForm {
    name: String,
    password: String,
}

async fn log_in(State(app): State<App>, request: Request) -> Result<Response, Failure> {
    let address = app.address(request.headers(), request.extensions());
    // browsers send this with each POST. Without HTTPS they would not keep a cookie with Secure
    let origin = request.headers().get(header::ORIGIN);
    let is_https = origin.is_some_and(|origin| origin.as_bytes().starts_with(b"https://"));
    // other sites can send only other types without asking, and could use up the tries of a user
    let kind = request.headers().get(header::CONTENT_TYPE);
    if !kind.is_some_and(|kind| kind.as_bytes().starts_with(b"application/json")) {
        let message = "The type of the body has to be application/json".to_string();
        return Err(Failure(StatusCode::UNSUPPORTED_MEDIA_TYPE, message));
    }
    // nobody is logged in yet, so this must neither take long nor need much memory
    let reading = axum::body::to_bytes(request.into_body(), MAX_LOGIN);
    let body = tokio::time::timeout(LOGIN_TIMEOUT, reading).await;
    let body = body.map_err(|e| Failure(StatusCode::REQUEST_TIMEOUT, e.to_string()))?;
    let body = body.map_err(|e| bad_request(e.to_string()))?;
    let login: LoginForm = serde_json::from_slice(&body).map_err(|e| bad_request(e.to_string()))?;
    app.main_login(address, &login.name, &login.password)?;
    let cookie = format!(
        "{COOKIE}={}; Path=/; HttpOnly; SameSite=Strict; Max-Age={SESSION_SECONDS}{}",
        app.session(),
        if is_https { "; Secure" } else { "" }
    );
    let status = Json(json!({ "status": true }));
    Ok(([(header::SET_COOKIE, cookie)], status).into_response())
}

async fn log_out(State(app): State<App>, headers: HeaderMap) -> Response {
    for (end, id) in app.sessions(&headers) {
        if let Err(error) = app.ended.add(id, end, now() / SECOND) {
            eprintln!("A session that has ended would work again after a restart: {error}");
        }
    }
    let cookie = format!("{COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    let status = Json(json!({ "status": true }));
    ([(header::SET_COOKIE, cookie)], status).into_response()
}

/// The reason is only in the log, since this needs no login.
fn write_status(is_ok: bool) -> Json<Value> {
    Json(json!({ "status": if is_ok { "ok" } else { "writes fail" } }))
}

/// Whether the server runs. While writes fail, it still does, and a restart would not help.
async fn health(State(app): State<App>) -> Json<Value> {
    write_status(app.engine.write_error().is_none())
}

/// Whether the last write has worked.
async fn ready(State(app): State<App>) -> Response {
    let is_ok = app.engine.write_error().is_none();
    let status = match is_ok {
        true => StatusCode::OK,
        false => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, write_status(is_ok)).into_response()
}

/// Keeps the UI out of the frames of other sites, and browsers from guessing types.
async fn protect(mut response: Response) -> Response {
    for (name, value) in [
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' \
             'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; \
             base-uri 'self'; form-action 'self'",
        ),
    ] {
        let value = HeaderValue::from_static(value);
        response.headers_mut().insert(name, value);
    }
    // what is not a file of the UI can have records
    let cache = response.headers_mut().entry(header::CACHE_CONTROL);
    cache.or_insert(HeaderValue::from_static("no-store"));
    response
}

async fn asset(uri: Uri) -> Response {
    let path = uri.path().strip_prefix("/web/").unwrap_or("-");
    let path = if path.is_empty() { "index.html" } else { path };
    let Some(file) = Assets::get(path) else {
        return Failure(StatusCode::NOT_FOUND, "Not found".into()).into_response();
    };
    let kind = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    };
    let cache = match path.starts_with("assets/") {
        true => "public, max-age=31536000, immutable",
        false => "no-cache",
    };
    let headers = [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, cache)];
    if path == "index.html" {
        // works below any path that a proxy adds
        let page = String::from_utf8_lossy(&file.data);
        let page = page.replace("<base href=\"/\" />", "<base href=\"./\" />");
        return (headers, page).into_response();
    }
    (headers, Body::from(file.data)).into_response()
}

async fn organizations(State(app): State<App>) -> Json<Value> {
    let orgs = app.engine.orgs().into_iter();
    let orgs: Vec<Value> = orgs
        .map(|org| json!({ "identifier": org, "name": org }))
        .collect();
    Json(json!({ "data": orgs }))
}

fn is_busy() -> Failure {
    let message = "Too many records at once. Send them again later".to_string();
    Failure(StatusCode::SERVICE_UNAVAILABLE, message)
}

impl From<Refused> for Failure {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Invalid(message) => bad_request(message),
            Refused::TooLarge => {
                let message = "The request is too large. Send fewer records at once".to_string();
                Self(StatusCode::PAYLOAD_TOO_LARGE, message)
            }
        }
    }
}

fn has_no_quota() -> Failure {
    let message = "This cluster has written too much today. Send it again later";
    Failure(StatusCode::TOO_MANY_REQUESTS, message.into())
}

impl App {
    fn share(&self, login: &Login) -> Arc<Share> {
        let mut shares = self.shares.lock().unwrap();
        // those that no request uses any more
        shares.retain(|_, share| Arc::strong_count(share) > 1);
        let share = shares.entry(login.clone()).or_insert_with(|| {
            Arc::new(Share {
                memory: Arc::new(Semaphore::new(LOGIN_MEMORY >> 10)),
                parsers: Arc::new(Semaphore::new(PARSERS - 1)),
            })
        });
        share.clone()
    }

    fn reserve(&self, login: &Login, bytes: usize) -> Result<Reserved, Failure> {
        Reserved::new(self, self.share(login), bytes)
    }

    /// Reads a body, with its place in the memory that all requests share.
    async fn read(&self, login: &Login, body: Body) -> Result<(Vec<u8>, Reserved), Failure> {
        let (mut bytes, mut reserved) = (vec![], self.reserve(login, 0)?);
        let start = std::time::Instant::now();
        let mut stream = body.into_data_stream();
        loop {
            let end = start + BODY_TIME + Duration::from_secs((bytes.len() / BODY_SPEED) as u64);
            let wait = end.saturating_duration_since(std::time::Instant::now());
            let part = tokio::time::timeout(wait.min(BODY_TIMEOUT), stream.next()).await;
            let part = part.map_err(|_| {
                Failure(
                    StatusCode::REQUEST_TIMEOUT,
                    "The body is not complete".into(),
                )
            })?;
            let Some(part) = part else {
                return Ok((bytes, reserved));
            };
            let part = part.map_err(|e| bad_request(format!("The body cannot be read: {e}")))?;
            if bytes.len() + part.len() > MAX_BODY {
                return Err(Refused::TooLarge.into());
            }
            bytes.extend_from_slice(&part);
            reserved.grow(self, bytes.len())?;
        }
    }

    /// Reads and parses a body, on a thread that no other request needs. Also returns the memory
    /// that is reserved for the result.
    async fn parse<T: Send + 'static>(
        &self,
        login: &Login,
        body: Body,
        parse: impl FnOnce(Vec<u8>) -> Result<(T, usize), Refused> + Send + 'static,
    ) -> Result<(T, Reserved), Failure> {
        let quota = self.quotas.as_ref().zip(login.cluster());
        if quota.is_some_and(|(quotas, cluster)| quotas.is_used_up(cluster)) {
            return Err(has_no_quota());
        }
        let (body, reserved) = self.read(login, body).await?;
        let own = reserved.share.parsers.clone().acquire_owned().await;
        let parser = self.parsers.clone().acquire_owned().await;
        // it goes on without the client, so it has to hold the permits
        let parsing = tokio::task::spawn_blocking(move || {
            let _held = (reserved, own, parser);
            parse(body)
        });
        let parsed = parsing
            .await
            .map_err(|e| Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let (value, bytes) = parsed?;
        Ok((value, self.reserve(login, bytes)?))
    }
}

async fn write_logs(
    State(app): State<App>,
    Extension(login): Extension<Login>,
    Path((org, stream)): Path<(String, String)>,
    body: Body,
) -> Reply {
    let sender = login.clone();
    let parse = move |body: Vec<u8>| {
        let (chunk, failed) = record::parse(&body, now(), sender.cluster())?;
        let bytes = chunk.bytes;
        Ok(((chunk, failed), bytes))
    };
    let ((chunk, failed), reserved) = app.parse(&login, body, parse).await?;
    let stream = clean_name(&stream);
    let count = chunk.rows.len();
    let status = json!([{ "name": stream, "successful": count, "failed": failed }]);
    if count > 0 {
        let data = Data::Logs { stream, chunk };
        let _: Kept = write(&app, &login, &org, data, reserved).await?;
    }
    Ok(Json(json!({ "code": 200, "status": status })))
}

async fn write_metrics(
    State(app): State<App>,
    Extension(login): Extension<Login>,
    Path(org): Path<String>,
    body: Body,
) -> Result<StatusCode, Failure> {
    let sender = login.clone();
    let parse = move |body: Vec<u8>| {
        // the log keeps the body, so that a restart finds the name of the cluster too
        let body = match sender.cluster() {
            Some(cluster) => metrics::set_cluster(&body, cluster)?,
            None => body,
        };
        let chunk = match sender.cluster() {
            Some(_) => metrics::parse_marked(&body)?,
            None => metrics::parse(&body)?,
        };
        // the body stays in the memory until it is in the log
        let bytes = chunk.bytes + body.len();
        if bytes > MAX_CHUNK {
            return Err(Refused::TooLarge);
        }
        Ok(((chunk, body), bytes))
    };
    let ((chunk, body), reserved) = app.parse(&login, body, parse).await?;
    let data = Data::Metrics { chunk, body };
    let _: Kept = write(&app, &login, &org, data, reserved).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The status tells clients to send the data again.
async fn write(
    app: &App,
    login: &Login,
    org: &str,
    data: Data,
    reserved: Reserved,
) -> Result<Kept, Failure> {
    let (app, org, login) = (app.clone(), clean_name(org), login.clone());
    let bytes = data.size();
    // others of the cluster may have used it up since this request began
    let quota = app.quotas.clone().zip(login.cluster().map(str::to_string));
    if quota
        .as_ref()
        .is_some_and(|(quotas, cluster)| !quotas.take(cluster, bytes))
    {
        return Err(has_no_quota());
    }
    // it goes on without the client, which must not get around the limits by hanging up
    let writing = tokio::spawn(async move {
        let cluster = login.cluster().unwrap_or_default();
        let result = app.engine.write(cluster, org, data).await;
        if let Some((quotas, cluster)) = quota.filter(|_| result.is_err()) {
            quotas.give_back(&cluster, bytes);
        }
        drop(reserved);
        result
    });
    let result = writing.await;
    let result = result.unwrap_or_else(|e| Err(Unwritten::Failed(e.to_string())));
    result.map_err(|e| match e {
        Unwritten::Full(message) => Failure(StatusCode::TOO_MANY_REQUESTS, message),
        Unwritten::Failed(message) => Failure(StatusCode::SERVICE_UNAVAILABLE, message),
    })
}

#[derive(Deserialize)]
struct Kind {
    #[serde(rename = "type", default)]
    kind: String,
}

const MB: f64 = (1 << 20) as f64;

async fn streams(
    State(app): State<App>,
    Path(org): Path<String>,
    Query(Kind { kind }): Query<Kind>,
) -> Reply {
    let list = match kind.as_str() {
        "metrics" => metric_streams(&app, &org).await?,
        _ => log_streams(&app, &org),
    };
    Ok(Json(json!({ "list": list })))
}

fn log_streams(app: &App, org: &str) -> Vec<Value> {
    let streams = app.engine.logs(org).into_iter().map(|logs| {
        let snapshot = logs.snapshot();
        let infos = || snapshot.segments.iter().map(|segment| &segment.info);
        let sum = |f: fn(&crate::table::Info) -> u64| infos().map(f).sum::<u64>() as f64;
        let rows = || snapshot.chunks.iter().flat_map(|chunk| &chunk.rows);
        let last = infos()
            .map(|info| info.end)
            .chain(rows().map(|(time, _)| *time))
            .max();
        let memory: usize = snapshot.chunks.iter().map(|chunk| chunk.bytes).sum();
        let (fields, extra) = logs.fields();
        let field = |name: &str, kind: String| json!({ "name": name, "type": kind });
        let mut schema = vec![field(TIME, "Int64".into())];
        schema.extend(
            fields
                .iter()
                .map(|(name, kind)| field(name, kind.data_type().to_string())),
        );
        schema.extend(extra.iter().map(|name| field(name, "Utf8".into())));
        json!({
            "name": logs.name,
            "stream_type": "logs",
            "stats": {
                "doc_num": sum(|info| info.rows) + rows().count() as f64,
                "doc_time_max": last.unwrap_or(0),
                "storage_size": (sum(|info| info.raw) + memory as f64) / MB,
                "compressed_size": sum(|info| info.bytes) / MB,
                "index_size": sum(|info| info.index_bytes) / MB,
            },
            "schema": schema,
        })
    });
    streams.collect()
}

async fn metric_streams(app: &App, org: &str) -> Result<Vec<Value>, Failure> {
    let Some(metrics) = app.engine.metrics(org) else {
        return Ok(vec![]);
    };
    let summaries = metrics.summaries(i64::MIN, i64::MAX).await?;
    let total: u64 = summaries.iter().map(|summary| summary.samples).sum();
    let bytes_per_sample = metrics.table.bytes() as f64 / total.max(1) as f64;
    let mut by_name: BTreeMap<&str, (u64, i64, BTreeSet<String>)> = BTreeMap::new();
    for summary in &summaries {
        let (samples, end, names) = by_name.entry(&summary.name).or_default();
        *samples += summary.samples;
        *end = (*end).max(summary.end);
        names.extend(parse_labels(summary).into_keys());
    }
    let descriptions = metrics.descriptions();
    let streams = by_name.into_iter().map(|(name, (samples, end, names))| {
        let names = names
            .iter()
            .map(|name| json!({ "name": name, "type": "Utf8" }));
        let description = descriptions.get(name).and_then(|all| all.first());
        json!({
            "name": name,
            "stream_type": "metrics",
            "stats": {
                "doc_num": samples,
                "doc_time_max": end,
                "storage_size": samples as f64 * 16.0 / MB,
                "compressed_size": samples as f64 * bytes_per_sample / MB,
            },
            "schema": names.collect::<Vec<_>>(),
            "metrics_meta": description.map(|d| json!({ "metric_type": d.kind, "help": d.help })),
        })
    });
    Ok(streams.collect())
}

fn parse_labels(summary: &Summary) -> Labels {
    let mut labels: Labels = serde_json::from_str(&summary.labels).unwrap_or_default();
    labels.insert("__name__".to_string(), summary.name.clone());
    labels
}

#[derive(Deserialize)]
struct SearchRequest {
    stream: String,
    #[serde(default)]
    search: String,
    /// Microseconds, and the end is not included.
    start: i64,
    end: i64,
    #[serde(default)]
    from: usize,
    #[serde(default = "default_size")]
    size: usize,
    /// Counts the records per this many seconds instead.
    step: Option<i64>,
    /// Counts the records per value of this field instead.
    by: Option<String>,
}

fn default_size() -> usize {
    100
}

async fn search(
    State(app): State<App>,
    Path(org): Path<String>,
    Json(request): Json<SearchRequest>,
) -> Reply {
    let logs = app.engine.log_stream(&org, &request.stream);
    let not_found = || format!("There is no log stream {}", request.stream);
    let logs = logs.ok_or_else(|| Failure(StatusCode::NOT_FOUND, not_found()))?;
    let notice = search::notice(&logs, &request.search);
    let search = Search::new(&logs, &request.search, request.start, request.end);
    if request.step.is_some() || request.by.is_some() {
        let step = request.step.map(|step| step.clamp(1, 1 << 30) * SECOND);
        let find = |name: &str| logs.field_name(name).unwrap_or(record::clean_field(name));
        let by = request.by.as_deref().map(find);
        let counts = search.count(step, by.as_deref()).await?;
        let counts = counts
            .into_iter()
            .map(|((time, value), count)| json!([time, value, count]));
        let counts: Vec<_> = counts.collect();
        return Ok(Json(json!({ "counts": counts, "notice": notice })));
    }
    if request.from.saturating_add(request.size) > MAX_ROWS {
        return Err(bad_request(format!(
            "Only the first {MAX_ROWS} records can be read"
        )));
    }
    let hits = search.records(request.from, request.size).await?;
    Ok(Json(json!({ "hits": hits, "notice": notice })))
}

/// A time as Prometheus accepts it: seconds since 1970, or RFC 3339.
fn parse_time(text: &str) -> Result<i64, Failure> {
    if let Ok(seconds) = text.parse::<f64>() {
        return Ok((seconds * 1e6).round() as i64);
    }
    let time = chrono::DateTime::parse_from_rfc3339(text);
    let time = time.map_err(|_| bad_request(format!("{text} is not a time")))?;
    Ok(time.timestamp_micros())
}

fn parse_step(text: &str) -> Result<i64, Failure> {
    if let Ok(seconds) = text.parse::<f64>() {
        return Ok((seconds * 1e6) as i64);
    }
    let step = promql_parser::util::parse_duration(text).map_err(bad_request)?;
    Ok(step.as_micros() as i64)
}

fn success(data: Value) -> Json<Value> {
    Json(json!({ "status": "success", "data": data }))
}

fn promql_failure(message: String) -> Response {
    let body = json!({ "status": "error", "errorType": "bad_data", "error": message });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}

fn format_value(value: f64) -> String {
    match value {
        f64::INFINITY => "+Inf".to_string(),
        f64::NEG_INFINITY => "-Inf".to_string(),
        value => value.to_string(),
    }
}

#[derive(Deserialize)]
struct Instant {
    query: String,
    time: Option<String>,
}

async fn query(state: State<App>, path: Path<String>, Query(request): Query<Instant>) -> Response {
    query_form(state, path, Form(request)).await
}

async fn query_form(
    State(app): State<App>,
    Path(org): Path<String>,
    Form(request): Form<Instant>,
) -> Response {
    let time = match request.time.as_deref().map_or(Ok(now()), parse_time) {
        Ok(time) => time,
        Err(failure) => return failure.into_response(),
    };
    let metrics = app.engine.metrics(&org);
    let output = promql::query(metrics.as_deref(), &request.query, &[time]).await;
    let seconds = time as f64 / 1e6;
    let result = match output {
        Ok(Output::Scalar(values)) => {
            json!({ "resultType": "scalar", "result": [seconds, format_value(values[0])] })
        }
        Ok(Output::Text(text)) => json!({ "resultType": "string", "result": [seconds, text] }),
        Ok(Output::Vector(series)) => {
            let result = series.into_iter().filter_map(|series| {
                let value = format_value(series.values[0]?);
                Some(json!({ "metric": series.labels, "value": [seconds, value] }))
            });
            json!({ "resultType": "vector", "result": result.collect::<Vec<_>>() })
        }
        Err(message) => return promql_failure(message),
    };
    success(result).into_response()
}

#[derive(Deserialize)]
struct Range {
    query: String,
    start: String,
    end: String,
    step: String,
}

async fn query_range(
    state: State<App>,
    path: Path<String>,
    Query(request): Query<Range>,
) -> Response {
    query_range_form(state, path, Form(request)).await
}

async fn query_range_form(
    State(app): State<App>,
    Path(org): Path<String>,
    Form(request): Form<Range>,
) -> Response {
    let parsed = (
        parse_time(&request.start),
        parse_time(&request.end),
        parse_step(&request.step),
    );
    let (Ok(start), Ok(end), Ok(step)) = parsed else {
        return promql_failure("The start, end or step is not valid".to_string());
    };
    let times = match promql::steps(start, end, step) {
        Ok(times) => times,
        Err(message) => return promql_failure(message),
    };
    let metrics = app.engine.metrics(&org);
    let series = match promql::query(metrics.as_deref(), &request.query, &times).await {
        Ok(Output::Vector(series)) => series,
        Ok(Output::Scalar(values)) => vec![Series {
            labels: Labels::new(),
            values: values.into_iter().map(Some).collect(),
        }],
        Ok(Output::Text(_)) => return promql_failure("The result is a text".to_string()),
        Err(message) => return promql_failure(message),
    };
    let result = series.into_iter().map(|series| {
        let values = times.iter().zip(series.values);
        let values = values
            .filter_map(|(time, value)| Some(json!([*time as f64 / 1e6, format_value(value?)])));
        json!({ "metric": series.labels, "values": values.collect::<Vec<_>>() })
    });
    let result: Vec<Value> = result.collect();
    success(json!({ "resultType": "matrix", "result": result })).into_response()
}

/// The labels of the series that `match[]` selects, or of all series.
async fn selected(app: &App, org: &str, query: Option<String>) -> Result<Vec<Labels>, Failure> {
    let Some(metrics) = app.engine.metrics(org) else {
        return Ok(vec![]);
    };
    let pairs: Vec<(String, String)> = match Query::try_from_uri(
        &format!("/?{}", query.unwrap_or_default())
            .parse()
            .map_err(|_| bad_request("The query is not valid"))?,
    ) {
        Ok(Query(pairs)) => pairs,
        Err(error) => return Err(bad_request(error.to_string())),
    };
    let (mut matchers, mut start, mut end) = (vec![], i64::MIN, i64::MAX);
    for (name, value) in pairs {
        match name.as_str() {
            "match[]" => matchers.push(promql::parse_selector(&value).map_err(bad_request)?),
            "start" => start = parse_time(&value)?,
            "end" => end = parse_time(&value)?,
            _ => {}
        }
    }
    let summaries = metrics.summaries(start, end).await?;
    let mut found = BTreeSet::new();
    for summary in &summaries {
        let labels = parse_labels(summary);
        let is_match = |m| metrics::matches(m, &summary.name, &labels);
        if matchers.is_empty() || matchers.iter().any(is_match) {
            found.insert(labels);
        }
    }
    Ok(found.into_iter().collect())
}

async fn labels(
    State(app): State<App>,
    Path(org): Path<String>,
    RawQuery(query): RawQuery,
) -> Reply {
    let series = selected(&app, &org, query).await?;
    let names: BTreeSet<String> = series.into_iter().flat_map(Labels::into_keys).collect();
    Ok(success(json!(names)))
}

async fn label_values(
    State(app): State<App>,
    Path((org, name)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Reply {
    let series = selected(&app, &org, query).await?;
    let values = series
        .into_iter()
        .filter_map(|mut labels| labels.remove(&name));
    Ok(success(json!(values.collect::<BTreeSet<_>>())))
}

async fn series(
    State(app): State<App>,
    Path(org): Path<String>,
    RawQuery(query): RawQuery,
) -> Reply {
    Ok(success(json!(selected(&app, &org, query).await?)))
}

async fn metadata(State(app): State<App>, Path(org): Path<String>) -> Json<Value> {
    let descriptions = app
        .engine
        .metrics(&org)
        .as_deref()
        .map(Metrics::descriptions);
    let descriptions = descriptions.into_iter().flatten().map(|(name, all)| {
        let all = all.iter().map(|description| {
            let kind = description.kind.to_lowercase();
            json!({ "type": kind, "help": description.help, "unit": "" })
        });
        (name, Value::Array(all.collect()))
    });
    success(descriptions.collect())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderName;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn takes_requests_with_the_headers_of_vector() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let engine = Engine::open(config.clone()).await.unwrap();
        let router = router(engine.clone(), config).unwrap();
        let send = async |uri: &str, encoding: Option<&str>, body: Vec<u8>| {
            let mut request = axum::http::Request::post(uri).header(
                header::AUTHORIZATION,
                format!("Basic {}", BASE64_STANDARD.encode("u:p")),
            );
            if let Some(encoding) = encoding {
                request = request.header(header::CONTENT_ENCODING, encoding);
            }
            let request = request.body(Body::from(body)).unwrap();
            router.clone().oneshot(request).await.unwrap().status()
        };
        let chunk = metrics::Chunk::for_test("m", [(now(), 1.0)].into_iter());
        let body = metrics::encode_for_test(&chunk);
        let uri = "/api/o/prometheus/api/v1/write";
        assert_eq!(
            send(uri, Some("snappy"), body).await,
            StatusCode::NO_CONTENT
        );
        assert!(engine.metrics("o").is_some());

        let body = br#"[{"n":1}]"#.to_vec();
        let packed = zstd::encode_all(&body[..], 1).unwrap();
        for (encoding, body) in [(None, body), (Some("zstd"), packed)] {
            assert_eq!(send("/api/o/s/_json", encoding, body).await, StatusCode::OK);
        }
        let logs = engine.log_stream("o", "s").unwrap();
        let records = Search::new(&logs, "", 0, i64::MAX).records(0, 10).await;
        assert_eq!(records.unwrap().len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cluster_can_only_write_as_itself() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("clusters");
        std::fs::write(&list, "berlin:berlin-secret\nparis:paris-secret\n").unwrap();
        let mut config = Config::for_test(dir.path());
        config.clusters_file = Some(list);
        let engine = Engine::open(config.clone()).await.unwrap();
        let router = router(engine.clone(), config).unwrap();
        let send = async |method: &str, uri: &str, login: &str, body: Vec<u8>| {
            let login = format!("Basic {}", BASE64_STANDARD.encode(login));
            let request = axum::http::Request::builder().method(method).uri(uri);
            let request = request
                .header(header::AUTHORIZATION, login)
                .header(header::CONTENT_TYPE, "application/json");
            let request = request.body(Body::from(body)).unwrap();
            router.clone().oneshot(request).await.unwrap().status()
        };
        let logs = br#"[{"n":1,"Cluster":"paris"},{"n":2}]"#.to_vec();
        let uri = "/api/o/s/_json";
        assert_eq!(
            send("POST", uri, "berlin:berlin-secret", logs.clone()).await,
            StatusCode::OK
        );
        for login in ["berlin:paris-secret", "rome:", "berlin:", "berlin", "u:b"] {
            let status = send("POST", uri, login, logs.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{login}");
        }
        let stream = engine.log_stream("o", "s").unwrap();
        for (text, expected) in [
            ("cluster=berlin", 2),
            ("cluster=paris", 0),
            ("cluster_=paris", 1),
        ] {
            let search = Search::new(&stream, text, 0, i64::MAX);
            assert_eq!(
                search.records(0, 10).await.unwrap().len(),
                expected,
                "{text}"
            );
        }

        let chunk = metrics::Chunk::for_test("m", [(now(), 1.0)].into_iter());
        let body = metrics::encode_for_test(&chunk);
        let uri = "/api/o/prometheus/api/v1/write";
        assert_eq!(
            send("POST", uri, "paris:paris-secret", body).await,
            StatusCode::NO_CONTENT
        );

        for (method, uri) in [
            ("GET", "/api/organizations"),
            ("GET", "/api/o/streams?type=logs"),
            ("POST", "/api/o/_query"),
            ("GET", "/api/o/prometheus/api/v1/query?query=m"),
            ("GET", "/api/o/prometheus/api/v1/labels"),
        ] {
            let status = send(method, uri, "berlin:berlin-secret", vec![]).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            let status = send(method, uri, "x:y", vec![]).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }
        let form = br#"{"name":"berlin","password":"berlin-secret"}"#.to_vec();
        let status = send("POST", "/auth/login", "berlin:berlin-secret", form).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    async fn send(app: &App, request: axum::http::request::Builder, body: &str) -> Response {
        let request = request.body(Body::from(body.to_string())).unwrap();
        routes(app.clone()).oneshot(request).await.unwrap()
    }

    fn log_in_from(origin: &str, password: &str) -> (axum::http::request::Builder, String) {
        let request = axum::http::Request::post("/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, origin);
        (
            request,
            format!(r#"{{"name":"u","password":"{password}"}}"#),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_ends_with_the_logout() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let engine = Engine::open(config.clone()).await.unwrap();
        let app1 = app(engine.clone(), config.clone()).unwrap();
        let cookie = async |origin: &str| {
            let (request, body) = log_in_from(origin, "p");
            let reply = send(&app1, request, &body).await;
            assert_eq!(reply.status(), StatusCode::OK);
            assert_eq!(reply.headers()[header::X_FRAME_OPTIONS], "DENY");
            assert_eq!(reply.headers()[header::CACHE_CONTROL], "no-store");
            let cookie = reply.headers()[header::SET_COOKIE].to_str().unwrap();
            cookie.to_string()
        };
        let (first, second) = (cookie("https://a").await, cookie("http://a").await);
        assert!(first.ends_with("; Secure") && !second.contains("Secure"));
        let get = async |app: &App, uri: &str, cookie: &str| {
            let cookie = cookie.split(';').next().unwrap();
            let request = axum::http::Request::get(uri).header(header::COOKIE, cookie);
            send(app, request, "").await.status()
        };
        let uri = "/api/organizations";
        assert_eq!(get(&app1, uri, &first).await, StatusCode::OK);
        assert_eq!(get(&app1, "/config/logout", &first).await, StatusCode::OK);
        // also after a restart
        for app in [&app1, &app(engine, config).unwrap()] {
            assert_eq!(get(app, uri, &first).await, StatusCode::UNAUTHORIZED);
            assert_eq!(get(app, uri, &second).await, StatusCode::OK);
        }
        let changed = second.replacen('=', "=9", 1);
        assert_eq!(get(&app1, uri, &changed).await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wrong_passwords_do_not_keep_agents_out() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::for_test(dir.path());
        std::fs::write(dir.path().join("clusters"), "berlin:berlin-secret\n").unwrap();
        config.clusters_file = Some(dir.path().join("clusters"));
        config.client_ip_header = Some(HeaderName::from_static("x-real-ip"));
        let engine = Engine::open(config.clone()).await.unwrap();
        let app = app(engine, config).unwrap();
        let try_from = async |addresses: &str, password: &str| {
            let (request, body) = log_in_from("http://a", password);
            let request = request.header("x-real-ip", addresses);
            send(&app, request, &body).await.status()
        };
        for n in 0..10 {
            // what the client adds itself does not count
            let status = try_from(&format!("10.1.1.{n}, 10.0.0.1"), "x").await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        // what a form of another site can send does not count either
        for _ in 0..20 {
            let request = axum::http::Request::post("/auth/login")
                .header(header::CONTENT_TYPE, "text/plain")
                .header("x-real-ip", "10.0.0.2");
            let status = send(&app, request, &log_in_from("http://a", "x").1)
                .await
                .status();
            assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let blocked = StatusCode::TOO_MANY_REQUESTS;
        assert_eq!(try_from("10.0.0.1", "p").await, blocked);
        assert_eq!(try_from("10.0.0.2", "p").await, StatusCode::OK);
        // none of the wrong names is special
        for (host, name) in ["u", "v", "berlin", "gateway"].iter().enumerate() {
            for n in 0..12 {
                let login = format!("Basic {}", BASE64_STANDARD.encode(format!("{name}:x")));
                let request = axum::http::Request::get("/api/organizations")
                    .header(header::AUTHORIZATION, login)
                    .header("x-real-ip", format!("10.9.0.{host}"));
                let status = send(&app, request, "").await.status();
                let expected = if n < 10 {
                    StatusCode::UNAUTHORIZED
                } else {
                    blocked
                };
                assert_eq!(status, expected, "{name} {n}");
            }
        }
        for (login, expected) in [("u:p", blocked), ("berlin:berlin-secret", StatusCode::OK)] {
            let login = format!("Basic {}", BASE64_STANDARD.encode(login));
            let request = axum::http::Request::post("/api/o/s/_json")
                .header(header::AUTHORIZATION, login)
                .header("x-real-ip", "10.0.0.1");
            assert_eq!(send(&app, request, "{}").await.status(), expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn nobody_can_guess_the_password_of_a_cluster() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::for_test(dir.path());
        config.clusters = Some("berlin:berlin-secret paris:paris-secret".into());
        config.gateway = Some(Gateway {
            password: "gateway-secret".into(),
            header: HeaderName::from_static("x-mo-cluster"),
        });
        config.client_ip_header = Some(HeaderName::from_static("x-real-ip"));
        let engine = Engine::open(config.clone()).await.unwrap();
        let app = app(engine, config).unwrap();
        let write = async |address: &str, login: &str| {
            let request = axum::http::Request::post("/api/o/s/_json")
                .header(
                    header::AUTHORIZATION,
                    format!("Basic {}", BASE64_STANDARD.encode(login)),
                )
                .header("x-mo-cluster", "rome")
                .header("x-real-ip", address);
            send(&app, request, "{}").await.status()
        };
        let (ok, wrong) = (StatusCode::OK, StatusCode::UNAUTHORIZED);
        let blocked = StatusCode::TOO_MANY_REQUESTS;
        assert_eq!(write("10.0.0.1", "berlin:berlin-secret").await, ok);
        let expected = [[wrong; 10], [blocked; 10]].concat();
        for (address, name) in [("1", "berlin"), ("2", "berlin"), ("2", "gateway")] {
            for (n, expected) in expected.iter().enumerate() {
                let status = write(&format!("10.0.0.{address}"), &format!("{name}:{n}")).await;
                assert_eq!(status, *expected);
            }
        }
        // the right one tells nothing to somebody who guesses, but an agent goes on
        assert_eq!(write("10.0.0.2", "berlin:berlin-secret").await, blocked);
        assert_eq!(write("10.0.0.2", "gateway:gateway-secret").await, blocked);
        assert_eq!(write("10.0.0.1", "berlin:berlin-secret").await, ok);
        // neither others at the same address nor the same login from elsewhere have to wait
        assert_eq!(write("10.0.0.2", "paris:paris-secret").await, ok);
        assert_eq!(write("10.0.0.2", "u:p").await, ok);
        assert_eq!(write("10.0.0.3", "berlin:berlin-secret").await, ok);
        assert_eq!(write("10.0.0.3", "gateway:gateway-secret").await, ok);
    }

    #[test]
    fn the_page_can_run_with_its_policy() {
        let page = include_str!("../../web/index.html");
        let scripts = page.matches("<script").count();
        let files = page
            .matches(r#"<script type="module" src="assets/"#)
            .count();
        assert_eq!((scripts, files), (1, 1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cluster_can_use_up_only_its_own_quota() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::for_test(dir.path());
        std::fs::write(
            dir.path().join("clusters"),
            "berlin:berlin-secret\nparis:paris-secret\nrome:rome-secret1\noslo:oslo-secret1\n",
        )
        .unwrap();
        config.clusters_file = Some(dir.path().join("clusters"));
        config.cluster_quota = Some(1000);
        config.sync_delay = Duration::from_millis(300);
        let engine = Engine::open(config.clone()).await.unwrap();
        let app = app(engine, config).unwrap();
        let write = async |login: &str, body: &str| {
            let login = format!("Basic {}", BASE64_STANDARD.encode(login));
            let request = axum::http::Request::post("/api/o/s/_json");
            let request = request.header(header::AUTHORIZATION, login);
            send(&app, request, body).await.status()
        };
        let long = format!(r#"{{"message":"{}"}}"#, "x".repeat(2000));
        assert_eq!(
            write("berlin:berlin-secret", "{").await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(write("berlin:berlin-secret", &long).await, StatusCode::OK);
        let used_up = StatusCode::TOO_MANY_REQUESTS;
        assert_eq!(write("berlin:berlin-secret", "{}").await, used_up);
        for login in ["paris:paris-secret", "u:p", "u:p"] {
            assert_eq!(write(login, &long).await, StatusCode::OK);
        }
        // a client that hangs up before the reply
        let all = app.memory.available_permits();
        let hung_up = tokio::time::timeout(
            Duration::from_millis(100),
            write("rome:rome-secret1", &long),
        );
        assert!(hung_up.await.is_err());
        assert!(app.memory.available_permits() < all);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(app.memory.available_permits(), all);
        assert_eq!(write("rome:rome-secret1", "{}").await, used_up);
        // agents that send at the same time
        let replies =
            futures::future::join_all([&long; 4].map(|long| write("oslo:oslo-secret1", long)));
        let replies = replies.await;
        assert_eq!(replies.iter().filter(|s| **s == StatusCode::OK).count(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn names_work_as_the_client_spells_them() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let engine = Engine::open(config.clone()).await.unwrap();
        let app = app(engine.clone(), config).unwrap();
        let ask = async |method: &str, uri: &str, body: &str| {
            let login = format!("Basic {}", BASE64_STANDARD.encode("u:p"));
            let request = axum::http::Request::builder().method(method).uri(uri);
            let request = request.header(header::CONTENT_TYPE, "application/json");
            let reply = send(&app, request.header(header::AUTHORIZATION, login), body).await;
            assert_eq!(reply.status(), StatusCode::OK, "{uri} {body}");
            let body = axum::body::to_bytes(reply.into_body(), 1 << 20).await;
            serde_json::from_slice::<Value>(&body.unwrap()).unwrap()
        };
        let records = r#"[{"User.Name":"bob"},{"User.Name":"eve"},{"User.Name":"eve"}]"#;
        ask("POST", "/api/Prod/My.App/_json", records).await;
        // some names change again if they are cleaned twice
        let records = r#"[{"message":"app kubernetes io name web trace id t1"},
            {"app.kubernetes.io/name":"web","trace:id":"t1","İd":"alice","i_d":"bob"}]"#;
        ask("POST", "/api/Prod/Names/_json", records).await;
        for _ in 0..2 {
            for org in ["Prod", "prod"] {
                let uri = format!("/api/{org}/streams?type=logs");
                assert_eq!(ask("GET", &uri, "").await["list"][0]["name"], "my_app");
                let uri = format!("/api/{org}/_query");
                for field in ["User.Name", "user_name"] {
                    let query =
                        json!({"stream": "My.App", "start": 0, "end": i64::MAX, "by": field});
                    let counts = ask("POST", &uri, &query.to_string()).await["counts"].take();
                    let mut counts: Vec<_> = counts.as_array().unwrap().clone();
                    counts.sort_by_key(|count| count[2].as_i64());
                    let values: Vec<_> = counts.iter().map(|c| (&c[1], &c[2])).collect();
                    assert_eq!(
                        values,
                        [(&json!("bob"), &json!(1)), (&json!("eve"), &json!(2))]
                    );
                }
            }
            let names = json!({"stream": "names", "start": 0, "end": i64::MAX});
            let ask_names = async |key: &str, value: &str| {
                let mut query = names.clone();
                query[key] = value.into();
                ask("POST", "/api/prod/_query", &query.to_string()).await
            };
            let record = ask_names("search", "i_d=bob").await["hits"][0].take();
            let stored = record.as_object().unwrap().keys();
            let stored = stored.map(|name| (name.as_str(), record[name].as_str()));
            let sent = [
                ("app.kubernetes.io/name", Some("web")),
                ("trace:id", Some("t1")),
                ("İd", Some("alice")),
            ];
            for (name, value) in stored.chain(sent) {
                let Some(value) = value else { continue };
                let reply = ask_names("search", &format!("{name}={value}")).await;
                assert_eq!(reply["hits"], json!([record]), "{name}");
                assert_eq!(reply["notice"], Value::Null, "{name}");
                let counts = ask_names("by", name).await["counts"].take();
                assert!(counts.to_string().contains(value), "{name}: {counts}");
            }
            let reply = ask_names("search", "\"trace:id=t1\"").await;
            assert_eq!(
                reply["hits"][0]["message"],
                "app kubernetes io name web trace id t1"
            );
            engine.flush(&mut None).await.unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_to_write_share_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::for_test(dir.path());
        let engine = Engine::open(config.clone()).await.unwrap();
        let app = app(engine, config).unwrap();
        let send = async |uri: &str, body: Vec<u8>| {
            let login = format!("Basic {}", BASE64_STANDARD.encode("u:p"));
            let request = axum::http::Request::post(uri).header(header::AUTHORIZATION, login);
            let request = request.body(Body::from(body)).unwrap();
            let reply = routes(app.clone()).oneshot(request).await.unwrap();
            let status = reply.status();
            let body = axum::body::to_bytes(reply.into_body(), 1 << 20).await;
            (status, String::from_utf8(body.unwrap().to_vec()).unwrap())
        };
        let (logs, metrics) = ("/api/o/s/_json", "/api/o/prometheus/api/v1/write");
        // the agent has to know that this comes from the server
        let refused = r#"{"code":413,"#;
        for (uri, body) in [
            (logs, vec![b' '; MAX_BODY + 1]),
            (logs, format!("[{}{{}}]", "{},".repeat(5_000_000)).into()),
            (metrics, vec![0; MAX_BODY + 1]),
        ] {
            let (status, text) = send(uri, body).await;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
            assert!(text.starts_with(refused), "{text}");
        }
        assert_eq!(send(logs, b"{".to_vec()).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(send(logs, vec![b' '; MAX_BODY]).await.0, StatusCode::OK);
        // all of it has been given back
        assert_eq!(app.memory.available_permits(), WRITE_MEMORY >> 10);
        let size = |bytes: usize| bytes - (8 << 10);
        let held = app.reserve(&Login::Main, size(LOGIN_MEMORY)).unwrap();
        assert_eq!(send(logs, b"{}".to_vec()).await.0, StatusCode::OK);
        let (status, _) = send(logs, vec![b' '; 1 << 20]).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        // which does not keep another login out
        let other = Login::Cluster("a".into());
        let held_too = app.reserve(&other, size(WRITE_MEMORY - LOGIN_MEMORY));
        assert!(held_too.is_ok());
        assert!(app.reserve(&other, 1 << 20).is_err());
        drop(held);
        drop(held_too);
        assert_eq!(app.memory.available_permits(), WRITE_MEMORY >> 10);
        assert_eq!(send(logs, vec![b' '; 1 << 20]).await.0, StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_gateway_can_name_a_cluster() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::for_test(dir.path());
        let engine = Engine::open(config.clone()).await.unwrap();
        let without = router(engine.clone(), config.clone()).unwrap();
        config.gateway = Some(Gateway {
            password: "gateway-secret".into(),
            header: HeaderName::from_static("x-mo-cluster"),
        });
        let with = router(engine.clone(), config).unwrap();
        let send = async |router: &Router, uri: &str, login: &str, names: &[&str]| {
            let login = format!("Basic {}", BASE64_STANDARD.encode(login));
            let mut request = axum::http::Request::post(uri).header(header::AUTHORIZATION, login);
            for name in names {
                request = request.header("X-Mo-Cluster", *name);
            }
            let request = request.body(Body::from(r#"[{"n":1}]"#)).unwrap();
            router.clone().oneshot(request).await.unwrap().status()
        };
        let uri = "/api/o/s/_json";
        assert_eq!(
            send(&with, uri, "gateway:gateway-secret", &["berlin-3"]).await,
            StatusCode::OK
        );
        // the main login has no cluster, whatever the header says
        assert_eq!(send(&with, uri, "u:p", &["paris"]).await, StatusCode::OK);
        for (router, login, names) in [
            (&without, "gateway:gateway-secret", &["berlin-3"][..]),
            (&with, "gateway:x", &["berlin-3"]),
            (&with, "berlin-3:g", &["berlin-3"]),
            (&with, "gateway:gateway-secret", &[]),
            (&with, "gateway:gateway-secret", &[""]),
            (&with, "gateway:gateway-secret", &["paris", "berlin-3"]),
            (&with, "gateway:gateway-secret", &["paris, berlin-3"]),
            (&with, "gateway:gateway-secret", &["CN=berlin-3"]),
        ] {
            let status = send(router, uri, login, names).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{login} {names:?}");
        }
        let status = send(
            &with,
            "/api/o/_query",
            "gateway:gateway-secret",
            &["berlin-3"],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let stream = engine.log_stream("o", "s").unwrap();
        for (text, expected) in [("", 2), ("cluster=berlin-3", 1), ("cluster=paris", 0)] {
            let search = Search::new(&stream, text, 0, i64::MAX);
            let found = search.records(0, 10).await.unwrap().len();
            assert_eq!(found, expected, "{text}");
        }
    }
}
