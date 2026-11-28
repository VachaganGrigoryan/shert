//! Docker client compatibility for one local Shert store.
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::stream;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Frame, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{
    net::UnixListener,
    sync::{Semaphore, mpsc},
};

mod containers;
mod resources;
mod streams;

const API_VERSION: &str = "1.44";
const JSON_LIMIT: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 128;
const MAX_STREAMS: usize = 32;
const MAX_OPERATIONS: usize = 16;
type Body = UnsyncBoxBody<Bytes, io::Error>;
type Reply = Response<Body>;
type ApiResult<T> = std::result::Result<T, ApiError>;
type Query = BTreeMap<String, String>;
type Labels = BTreeMap<String, String>;

struct Server {
    root: PathBuf,
    work: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    execs: Mutex<streams::Execs>,
}

impl Server {
    fn new(root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            root,
            work: Arc::new(Semaphore::new(MAX_OPERATIONS)),
            streams: Arc::new(Semaphore::new(MAX_STREAMS)),
            execs: Mutex::new(streams::Execs::default()),
        })
    }

    async fn engine<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Path) -> ApiResult<T> + Send + 'static,
    ) -> ApiResult<T> {
        let permit = self
            .work
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| unavailable())?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work(&root)
        })
        .await
        .map_err(worker_error)?
    }
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    fn missing(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        let message = format!("{error:#}");
        let status = if error.is::<crate::image::MissingImage>()
            || error.chain().any(|cause| {
                cause
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
            })
            || [
                "unknown container",
                "unknown network",
                "no such container",
                "no such network",
            ]
            .iter()
            .any(|prefix| message.starts_with(prefix))
            || (message.starts_with("network ") && message.ends_with(" not found"))
        {
            StatusCode::NOT_FOUND
        } else if [
            "already exists",
            "exists",
            "in use",
            "not running",
            "is active",
            "ambiguous",
        ]
        .iter()
        .any(|part| message.contains(part))
        {
            StatusCode::CONFLICT
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        Self::new(status, message)
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct SocketIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl SocketIdentity {
    fn read(path: &Path) -> Result<Self> {
        let info = fs::symlink_metadata(path)?;
        ensure!(
            info.file_type().is_socket() && info.uid() == 0,
            "refusing unrelated socket path {}",
            path.display()
        );
        Ok(Self {
            path: path.into(),
            device: info.dev(),
            inode: info.ino(),
        })
    }
}

struct SocketGuard {
    identity: SocketIdentity,
    marker: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if SocketIdentity::read(&self.identity.path)
            .as_ref()
            .is_ok_and(|id| *id == self.identity)
        {
            let _ = fs::remove_file(&self.identity.path);
        }
        let _ = fs::remove_file(&self.marker);
    }
}

fn bind(
    root: &Path,
    socket: &Path,
) -> Result<(std::os::unix::net::UnixListener, File, SocketGuard)> {
    ensure!(socket.is_absolute(), "--socket requires an absolute path");
    let parent = socket
        .parent()
        .context("socket path requires a directory")?;
    match DirBuilder::new().mode(0o700).create(parent) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).context("create private socket directory"),
    }
    let directory = fs::symlink_metadata(parent)?;
    ensure!(
        parent.canonicalize()? == parent
            && directory.is_dir()
            && directory.uid() == 0
            && directory.mode() & 0o077 == 0,
        "socket directory must be private and owned by root"
    );
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root.join("docker-api.lock"))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o077 == 0,
        "invalid API lock"
    );
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!("a Shert socket already serves this store"),
        Err(error) => return Err(error.into()),
    }
    let marker = root.join("docker-api.socket");
    match SocketIdentity::read(socket) {
        Ok(identity) => {
            let previous = fs::read(&marker).context("refusing to replace an unrelated socket")?;
            ensure!(
                serde_json::from_slice::<SocketIdentity>(&previous)? == identity,
                "refusing to replace an unrelated socket"
            );
            fs::remove_file(socket)?;
        }
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
        Err(error) => return Err(error),
    }
    let listener = std::os::unix::net::UnixListener::bind(socket)
        .with_context(|| format!("bind {}", socket.display()))?;
    let guard = SocketGuard {
        identity: SocketIdentity::read(socket)?,
        marker,
    };
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut file, &guard.identity)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(&guard.marker)?;
    File::open(root)?.sync_all()?;
    listener.set_nonblocking(true)?;
    Ok((listener, lock, guard))
}

pub fn serve(root: &Path, socket: &Path) -> Result<()> {
    let (listener, _lock, _socket) = bind(root, socket)?;
    crate::runtime::recover(root)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(MAX_STREAMS * 3 + MAX_OPERATIONS + 8)
        .build()?;
    let server = Server::new(root.into());
    let result = runtime.block_on(serve_connections(listener, server));
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

async fn serve_connections(
    listener: std::os::unix::net::UnixListener,
    server: Arc<Server>,
) -> Result<()> {
    let listener = UnixListener::from_std(listener)?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        tokio::select! {
            _ = interrupt.recv() => return Ok(()),
            _ = terminate.recv() => return Ok(()),
            accepted = listener.accept() => {
                let (socket, _) = accepted?;
                let Ok(permit) = connections.clone().try_acquire_owned() else { continue };
                let server = server.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    serve_connection(socket, server).await;
                });
            }
        }
    }
}

async fn serve_connection(socket: tokio::net::UnixStream, server: Arc<Server>) {
    let service = service_fn(move |request| {
        let server = server.clone();
        async move {
            let response = match dispatch(server, request).await {
                Ok(reply) => reply,
                Err(e) => json_reply(e.status, json!({"message": e.message})),
            };
            Ok::<_, std::convert::Infallible>(response)
        }
    });
    let _ = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(15))
        .serve_connection(TokioIo::new(socket), service)
        .with_upgrades()
        .await;
}

async fn dispatch(server: Arc<Server>, request: Request<Incoming>) -> ApiResult<Reply> {
    let method = request.method().clone();
    let mut path = request.uri().path();
    let mut versioned = false;
    if let Some(version) = path
        .strip_prefix("/v")
        .and_then(|part| part.split_once('/'))
        .filter(|(version, _)| version.as_bytes().first().is_some_and(u8::is_ascii_digit))
    {
        if version.0 != API_VERSION {
            return Err(ApiError::bad(format!(
                "client API version {} is unsupported. Supported API version is {API_VERSION}",
                version.0
            )));
        }
        path = &path[path.len() - version.1.len() - 1..];
        versioned = true;
    }
    let query: Query =
        url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    if path == "/_ping" && matches!(method, Method::GET | Method::HEAD) {
        let mut result = reply(
            StatusCode::OK,
            "text/plain; charset=utf-8",
            full(if method == Method::HEAD { "" } else { "OK" }),
        );
        result
            .headers_mut()
            .insert("API-Version", header::HeaderValue::from_static(API_VERSION));
        result
            .headers_mut()
            .insert("OS-Type", header::HeaderValue::from_static("freebsd"));
        return Ok(result);
    }
    if path == "/version" && method == Method::GET {
        let version = env!("CARGO_PKG_VERSION");
        return Ok(ok(json!({
            "Platform": {"Name": "Shert"},
            "Components": [{"Name": "Shert", "Version": version}],
            "Version": version,
            "ApiVersion": API_VERSION,
            "MinAPIVersion": API_VERSION,
            "Os": "freebsd",
            "Arch": crate::image::architecture()?,
        })));
    }
    if !versioned {
        return Err(ApiError::missing("use the /v1.44 API prefix"));
    }
    let segments = path
        .trim_start_matches('/')
        .split('/')
        .map(|part| {
            percent_encoding::percent_decode_str(part)
                .decode_utf8()
                .map(|decoded| decoded.into_owned())
                .map_err(|_| ApiError::bad("invalid UTF-8 request path"))
        })
        .collect::<ApiResult<Vec<_>>>()?;
    let path: Vec<_> = segments.iter().map(String::as_str).collect();
    match (&method, path.as_slice()) {
        (&Method::GET, ["events"]) => streams::events(server, query).await,
        (&Method::GET, ["containers", id, "logs"]) => streams::logs(server, id, &query).await,
        (&Method::POST, ["containers", id, "attach"]) => {
            streams::attach(server, id, &query, request).await
        }
        (&Method::POST, ["containers", id, "wait"]) => streams::wait(server, id, &query).await,
        (&Method::POST, ["containers", id, "exec"]) => {
            streams::exec_create(server, id, body(request).await?).await
        }
        (&Method::POST, ["exec", id, "start"]) => streams::exec_start(server, id, request).await,
        (&Method::GET, ["exec", id, "json"]) => streams::exec_inspect(&server, id),
        _ => {
            let body = if method == Method::POST {
                body(request).await?
            } else {
                Value::Null
            };
            server
                .engine(move |root| {
                    let path: Vec<_> = segments.iter().map(String::as_str).collect();
                    match path.as_slice() {
                        ["containers", ..] => {
                            containers::handle(root, &method, &path, &query, &body)
                        }
                        ["networks" | "volumes" | "images", ..] => {
                            resources::handle(root, &method, &path, &query, &body)
                        }
                        ["info"] if method == Method::GET => resources::info(root),
                        _ => Err(ApiError::new(
                            StatusCode::NOT_IMPLEMENTED,
                            "operation is outside Shert's Docker API subset",
                        )),
                    }
                })
                .await
        }
    }
}

async fn body(request: Request<Incoming>) -> ApiResult<Value> {
    parse_body(request.into_body()).await
}

async fn parse_body(body: Incoming) -> ApiResult<Value> {
    let bytes = tokio::time::timeout(
        Duration::from_secs(15),
        Limited::new(body, JSON_LIMIT).collect(),
    )
    .await
    .map_err(|_| ApiError::bad("request body timed out"))?
    .map_err(|e| ApiError::bad(e.to_string()))?
    .to_bytes();
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    let payload: Value =
        serde_json::from_slice(&bytes).map_err(|e| ApiError::bad(e.to_string()))?;
    if !payload.is_object() {
        return Err(ApiError::bad("expected a JSON object"));
    }
    Ok(payload)
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Shert API capacity exhausted",
    )
}

fn worker_error(error: tokio::task::JoinError) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

fn full(value: impl Into<Bytes>) -> Body {
    Full::new(value.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn stream_body(receiver: mpsc::Receiver<io::Result<Bytes>>) -> Body {
    let frames = stream::unfold(receiver, |mut receiver| async {
        receiver
            .recv()
            .await
            .map(|item| (item.map(Frame::data), receiver))
    });
    StreamBody::new(frames).boxed_unsync()
}

fn reply(status: StatusCode, mime: &'static str, body: Body) -> Reply {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, header::HeaderValue::from_static(mime));
    response
}

fn empty(status: StatusCode) -> Reply {
    let mut response = Response::new(full(""));
    *response.status_mut() = status;
    response
}

fn json_reply(status: StatusCode, value: Value) -> Reply {
    reply(status, "application/json", full(value.to_string()))
}

fn ok(value: Value) -> Reply {
    json_reply(StatusCode::OK, value)
}

fn validate_fields(value: &Value, supported: &[&str], context: &str) -> ApiResult<()> {
    if value.is_null() {
        return Ok(());
    }
    let fields = value
        .as_object()
        .ok_or_else(|| ApiError::bad(format!("{context} must be an object")))?;
    for (key, value) in fields {
        if !supported.contains(&key.as_str()) && !default_value(value) {
            return Err(ApiError::bad(format!("unsupported {context}.{key}")));
        }
    }
    Ok(())
}

fn default_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(string) => string.is_empty(),
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::Array(values) => values.is_empty(),
        Value::Object(values) => values.is_empty(),
        Value::Bool(true) => false,
    }
}

fn value_as<T: serde::de::DeserializeOwned>(value: &Value, field: &str) -> ApiResult<Option<T>> {
    let Some(value) = value.get(field).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|e| ApiError::bad(format!("invalid {field}: {e}")))
}

fn value_default<T: serde::de::DeserializeOwned + Default>(
    value: &Value,
    field: &str,
) -> ApiResult<T> {
    Ok(value_as(value, field)?.unwrap_or_default())
}

fn bool_param(query: &Query, field: &str, default: bool) -> ApiResult<bool> {
    match query.get(field).map(String::as_str) {
        None | Some("") => Ok(default),
        Some("true" | "True" | "1" | "t") => Ok(true),
        Some("false" | "False" | "0" | "f") => Ok(false),
        Some(_) => Err(ApiError::bad(format!("invalid boolean {field}"))),
    }
}

fn filters(query: &Query, allowed: &[&str]) -> ApiResult<BTreeMap<String, Vec<String>>> {
    let Some(encoded) = query.get("filters") else {
        return Ok(BTreeMap::new());
    };
    let fields: Map<String, Value> = serde_json::from_str(encoded)
        .map_err(|e| ApiError::bad(format!("invalid filters: {e}")))?;
    fields
        .into_iter()
        .map(|(key, values)| {
            if !allowed.contains(&key.as_str()) {
                return Err(ApiError::bad(format!("unsupported filter {key}")));
            }
            let entries = match values {
                Value::Array(_) => serde_json::from_value(values)
                    .map_err(|_| ApiError::bad(format!("invalid filter {key}")))?,
                Value::Object(values) => {
                    if values.values().any(|v| !v.is_boolean()) {
                        return Err(ApiError::bad(format!("invalid filter {key}")));
                    }
                    values
                        .into_iter()
                        .filter_map(|(k, v)| (v == true).then_some(k))
                        .collect()
                }
                _ => return Err(ApiError::bad(format!("invalid filter {key}"))),
            };
            Ok((key, entries))
        })
        .collect()
}

fn labels_match(labels: &Labels, patterns: &[String]) -> bool {
    patterns
        .iter()
        .all(|pattern| match pattern.split_once('=') {
            Some((key, value)) => labels.get(key).is_some_and(|actual| actual == value),
            None => labels.contains_key(pattern),
        })
}

fn env_map(values: Vec<String>) -> BTreeMap<String, Option<String>> {
    values
        .into_iter()
        .map(|entry| match entry.split_once('=') {
            Some((key, value)) => (key.to_owned(), Some(value.to_owned())),
            None => (entry, None),
        })
        .collect()
}

fn timestamp(value: Option<u64>) -> String {
    let Some(value) = value.and_then(|n| i64::try_from(n).ok()) else {
        return "0001-01-01T00:00:00Z".into();
    };
    chrono::DateTime::from_timestamp_nanos(value)
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn request(server: Arc<Server>, head: &str) -> String {
        let (mut client, socket) = tokio::net::UnixStream::pair().unwrap();
        let task = tokio::spawn(serve_connection(socket, server));
        client.write_all(head.as_bytes()).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        task.await.unwrap();
        response
    }

    #[tokio::test]
    async fn negotiates_and_rejects_an_unsupported_version() {
        let directory = tempfile::tempdir().unwrap();
        let server = Server::new(directory.path().into());
        let ping = request(
            server.clone(),
            "HEAD /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n",
        )
        .await;
        let ping = ping.to_ascii_lowercase();
        assert!(ping.starts_with("http/1.1 200"));
        assert!(ping.contains("api-version: 1.44\r\n"));
        assert!(ping.contains("os-type: freebsd\r\n"));
        let rejected = request(
            server,
            "GET /v1.45/version HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(rejected.starts_with("HTTP/1.1 400"));
        assert!(rejected.contains(r#""message":"client API version 1.45 is unsupported"#));
    }

    #[test]
    fn compose_filters_require_each_label() {
        let query = Query::from([(
            "filters".into(),
            r#"{"label":{"project=demo":true,"hash":true},"type":["container"]}"#.into(),
        )]);
        let filters = filters(&query, &["label", "type"]).unwrap();
        let mut labels = Labels::from([("project".into(), "demo".into())]);
        assert!(!labels_match(&labels, &filters["label"]));
        labels.insert("hash".into(), String::new());
        assert!(labels_match(&labels, &filters["label"]));
    }

    #[test]
    fn distinguishes_empty_and_unset_environment() {
        let env = env_map(vec!["ABSENT".into(), "EMPTY=".into(), "VALUE=a=b".into()]);
        assert_eq!(env["ABSENT"], None);
        assert_eq!(env["EMPTY"], Some(String::new()));
        assert_eq!(env["VALUE"].as_deref(), Some("a=b"));
    }
}
