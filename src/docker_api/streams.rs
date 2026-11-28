use std::{
    io::Read,
    os::fd::AsFd,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use hyper::upgrade::OnUpgrade;
use tokio::io::AsyncWriteExt;

use super::*;
use crate::runtime;

const MUX: &str = "application/vnd.docker.multiplexed-stream";
const RAW: &str = "application/vnd.docker.raw-stream";
const POLL: Duration = Duration::from_millis(25);
const QUEUE: usize = 16;
const MAX_EXECS: usize = 128;
const EXEC_TTL: Duration = Duration::from_secs(300);

#[derive(Clone, Copy)]
struct Output {
    stdout: bool,
    stderr: bool,
    tty: bool,
    timestamps: bool,
    since: Option<u64>,
    until: Option<u64>,
}

impl Output {
    fn from_query(query: &Query, tty: bool) -> ApiResult<Self> {
        let stdout = bool_param(query, "stdout", false)?;
        let stderr = bool_param(query, "stderr", false)?;
        if !stdout && !stderr {
            return Err(ApiError::bad("select stdout, stderr, or both"));
        }
        Ok(Self {
            stdout,
            stderr,
            tty,
            timestamps: bool_param(query, "timestamps", false)?,
            since: parse_time(query.get("since"))?,
            until: parse_time(query.get("until"))?,
        })
    }

    fn mime(self) -> &'static str {
        if self.tty { RAW } else { MUX }
    }
}

fn parse_time(value: Option<&String>) -> ApiResult<Option<u64>> {
    let Some(value) = value.filter(|value| !value.is_empty() && *value != "0") else {
        return Ok(None);
    };
    let (seconds, nanos) = match value.split_once('.') {
        Some((seconds, nanos)) => (seconds, Some(nanos)),
        None => (value.as_str(), None),
    };
    if let Ok(seconds) = seconds.parse::<u64>() {
        let nanos = match nanos {
            None => Some(0),
            Some(nanos) if !nanos.is_empty() && nanos.len() <= 9 => {
                nanos.parse::<u64>().ok().and_then(|nanos_value| {
                    nanos_value.checked_mul(10_u64.pow((9 - nanos.len()) as u32))
                })
            }
            Some(_) => None,
        }
        .ok_or_else(|| ApiError::bad("invalid timestamp fraction"))?;
        return seconds
            .checked_mul(1_000_000_000)
            .and_then(|seconds| seconds.checked_add(nanos))
            .map(Some)
            .ok_or_else(|| ApiError::bad("timestamp exceeds range"));
    }
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .and_then(|time| time.timestamp_nanos_opt())
        .and_then(|time| u64::try_from(time).ok())
        .map(Some)
        .ok_or_else(|| ApiError::bad("invalid timestamp"))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

fn frame(stream: u8, data: &[u8], raw: bool) -> Bytes {
    if raw {
        return Bytes::copy_from_slice(data);
    }
    let mut packet = Vec::with_capacity(data.len() + 8);
    packet.extend_from_slice(&[stream, 0, 0, 0]);
    packet.extend_from_slice(&(data.len() as u32).to_be_bytes());
    packet.extend_from_slice(data);
    Bytes::from(packet)
}

pub(super) async fn logs(server: Arc<Server>, id: &str, query: &Query) -> ApiResult<Reply> {
    if query
        .get("tail")
        .is_some_and(|tail| !matches!(tail.as_str(), "" | "all"))
    {
        return Err(ApiError::bad("only tail=all is supported"));
    }
    let follow = bool_param(query, "follow", false)?;
    let mode = if follow {
        runtime::LogMode::Follow
    } else {
        runtime::LogMode::Snapshot
    };
    let (reader, output) = log_setup(&server, id, query, mode).await?;
    let receiver = log_stream(&server, reader, output)?;
    Ok(reply(StatusCode::OK, output.mime(), stream_body(receiver)))
}

async fn log_setup(
    server: &Arc<Server>,
    id: &str,
    query: &Query,
    mode: runtime::LogMode,
) -> ApiResult<(runtime::LogReader, Output)> {
    let query = query.clone();
    let id = id.to_owned();
    server
        .engine(move |root| {
            let view = runtime::container_view(root, &id)?;
            let output = Output::from_query(&query, view.launch.tty)?;
            let reader = runtime::log_reader(root, &view.id, mode)?;
            Ok((reader, output))
        })
        .await
}

fn log_stream(
    server: &Server,
    mut reader: runtime::LogReader,
    output: Output,
) -> ApiResult<mpsc::Receiver<io::Result<Bytes>>> {
    let permit = server
        .streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| unavailable())?;
    let (sender, receiver) = mpsc::channel(QUEUE);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut starts_line = [true; 2];
        while !sender.is_closed() {
            match reader.poll() {
                Ok(runtime::LogPoll::Chunk(chunk)) => {
                    if !((!output.stdout && !chunk.stderr)
                        || (!output.stderr && chunk.stderr)
                        || output
                            .since
                            .is_some_and(|since| chunk.timestamp.is_none_or(|time| time < since))
                        || output
                            .until
                            .is_some_and(|until| chunk.timestamp.is_some_and(|time| time > until)))
                    {
                        let mut data = chunk.data;
                        if output.timestamps && chunk.timestamp.is_some() {
                            let start = &mut starts_line[usize::from(chunk.stderr)];
                            let stamp = timestamp(chunk.timestamp);
                            let mut formatted = Vec::new();
                            for line in data.split_inclusive(|byte| *byte == b'\n') {
                                if *start {
                                    formatted.extend_from_slice(stamp.as_bytes());
                                    formatted.push(b' ');
                                }
                                formatted.extend_from_slice(line);
                                *start = line.last() == Some(&b'\n');
                            }
                            data = formatted;
                        }
                        let packet = frame(if chunk.stderr { 2 } else { 1 }, &data, output.tty);
                        if sender.blocking_send(Ok(packet)).is_err() {
                            break;
                        }
                    }
                }
                Ok(runtime::LogPoll::Pending) => {
                    if output.until.is_some_and(|limit| now() >= limit) {
                        break;
                    }
                    std::thread::sleep(POLL);
                }
                Ok(runtime::LogPoll::End) => break,
                Err(error) => {
                    let _ = sender.blocking_send(Err(io::Error::other(error)));
                    break;
                }
            }
        }
    });
    Ok(receiver)
}

fn check_upgrade(request: &Request<Incoming>) -> ApiResult<()> {
    let connection = request
        .headers()
        .get(header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|tokens| {
            tokens
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        });
    if !connection
        || request
            .headers()
            .get(header::UPGRADE)
            .is_none_or(|value| value != "tcp")
    {
        return Err(ApiError::bad("HTTP Upgrade: tcp is required"));
    }
    Ok(())
}

fn upgraded(mime: &'static str) -> Reply {
    let mut reply = reply(StatusCode::SWITCHING_PROTOCOLS, mime, full(""));
    reply.headers_mut().insert(
        header::CONNECTION,
        header::HeaderValue::from_static("Upgrade"),
    );
    reply
        .headers_mut()
        .insert(header::UPGRADE, header::HeaderValue::from_static("tcp"));
    reply
}

pub(super) async fn attach(
    server: Arc<Server>,
    id: &str,
    query: &Query,
    mut request: Request<Incoming>,
) -> ApiResult<Reply> {
    check_upgrade(&request)?;
    if bool_param(query, "stdin", false)? || !bool_param(query, "stream", true)? {
        return Err(ApiError::bad("attach requires an output-only live stream"));
    }
    let mode = runtime::LogMode::Attach {
        history: bool_param(query, "logs", false)?,
    };
    let (reader, output) = log_setup(&server, id, query, mode).await?;
    let receiver = log_stream(&server, reader, output)?;
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let _ = copy_upgraded(upgrade, receiver).await;
    });
    Ok(upgraded(output.mime()))
}

async fn copy_upgraded(
    upgrade: OnUpgrade,
    mut receiver: mpsc::Receiver<io::Result<Bytes>>,
) -> io::Result<()> {
    let parts = upgrade
        .await
        .map_err(io::Error::other)?
        .downcast::<TokioIo<tokio::net::UnixStream>>()
        .map_err(|_| io::Error::other("expected a Unix stream upgrade"))?;
    let mut socket = parts.io.into_inner();
    #[cfg(target_vendor = "apple")]
    rustix::net::sockopt::set_socket_nosigpipe(&socket, true)?;
    let mut watch_peer = tokio::time::interval(Duration::from_millis(250));
    watch_peer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let item = tokio::select! {
            item = receiver.recv() => item,
            _ = watch_peer.tick() => {
                if peer_closed(&socket)? { break; }
                continue;
            }
        };
        let Some(item) = item else { break };
        let data = item?;
        tokio::time::timeout(Duration::from_secs(15), socket.write_all(&data)).await??;
    }
    socket.shutdown().await
}

fn peer_closed(socket: &impl AsFd) -> io::Result<bool> {
    use rustix::io::Errno;
    use rustix::net::{SendFlags, send};

    // Docker clients may half-close their request side while still consuming
    // output. A zero-byte write probes the peer without adding stream data.
    let flags = SendFlags::DONTWAIT;
    #[cfg(not(target_vendor = "apple"))]
    let flags = flags | SendFlags::NOSIGNAL;
    match send(socket, b"", flags) {
        Ok(_) | Err(Errno::AGAIN | Errno::INTR) => Ok(false),
        Err(Errno::PIPE | Errno::CONNRESET | Errno::NOTCONN) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

pub(super) async fn events(server: Arc<Server>, query: Query) -> ApiResult<Reply> {
    let filters = filters(&query, &["type", "label", "container", "event"])?;
    let since = parse_time(query.get("since"))?;
    let until = parse_time(query.get("until"))?;
    let permit = server
        .streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| unavailable())?;
    let root = server.root.clone();
    let mut cursor = if since.is_some() {
        0
    } else {
        server
            .engine(|root| Ok(runtime::event_cursor(root)?))
            .await?
    };
    let (sender, receiver) = mpsc::channel(QUEUE);
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        while !sender.is_closed() {
            let events = match runtime::events_after(&root, cursor) {
                Ok(events) => events,
                Err(error) => {
                    let _ = sender.blocking_send(Err(io::Error::other(error)));
                    return;
                }
            };
            for event in events {
                cursor = event.sequence;
                if since.is_some_and(|since| event.timestamp < since)
                    || until.is_some_and(|until| event.timestamp > until)
                    || !filters.iter().all(|(key, options)| match key.as_str() {
                        "type" => options.iter().any(|option| option == "container"),
                        "event" => options.iter().any(|option| option == &event.action),
                        "container" => options
                            .iter()
                            .any(|option| event.id.starts_with(option) || option == &event.name),
                        "label" => labels_match(&event.labels, options),
                        _ => false,
                    })
                {
                    continue;
                }
                let mut attributes = event.labels;
                attributes.insert("name".into(), event.name);
                if let Some(code) = event.exit_code {
                    attributes.insert("exitCode".into(), code.to_string());
                }
                let packet = json!({
                    "Type": "container", "Action": event.action, "scope": "local",
                    "Actor": {"ID": event.id, "Attributes": attributes},
                    "time": event.timestamp / 1_000_000_000, "timeNano": event.timestamp,
                });
                if sender
                    .blocking_send(Ok(Bytes::from(format!("{packet}\n"))))
                    .is_err()
                {
                    return;
                }
            }
            if until.is_some_and(|until| now() >= until) {
                break;
            }
            std::thread::sleep(POLL);
        }
    });
    Ok(reply(
        StatusCode::OK,
        "application/json",
        stream_body(receiver),
    ))
}

pub(super) async fn wait(server: Arc<Server>, id: &str, query: &Query) -> ApiResult<Reply> {
    let condition = query.get("condition").map(String::as_str);
    if !matches!(condition, None | Some("" | "not-running")) {
        return Err(ApiError::bad(
            "only the not-running wait condition is supported",
        ));
    }
    let permit = server
        .streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| unavailable())?;
    let reference = id.to_owned();
    let view = server
        .engine(move |root| Ok(runtime::container_view(root, &reference)?))
        .await?;
    let (sender, receiver) = mpsc::channel(1);
    let root = server.root.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut view = view;
        while !sender.is_closed() {
            if !containers::active(&view.state) {
                match runtime::owner_released(&root, &view.id) {
                    Ok(true) => {
                        let packet = match (view.exit_code, view.state) {
                            (Some(code), _) => json!({"StatusCode": code}),
                            (None, runtime::Status::Created) => json!({"StatusCode": 0}),
                            _ => {
                                json!({"StatusCode": 125, "Error": {"Message": "container has no recorded exit status"}})
                            }
                        };
                        let _ = sender.blocking_send(Ok(Bytes::from(packet.to_string())));
                        break;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        let packet =
                            json!({"StatusCode": 125, "Error": {"Message": format!("{error:#}")}});
                        let _ = sender.blocking_send(Ok(Bytes::from(packet.to_string())));
                        break;
                    }
                }
            }
            std::thread::sleep(POLL);
            match runtime::container_view(&root, &view.id) {
                Ok(current) => view = current,
                Err(error) => {
                    let packet =
                        json!({"StatusCode": 125, "Error": {"Message": format!("{error:#}")}});
                    let _ = sender.blocking_send(Ok(Bytes::from(packet.to_string())));
                    break;
                }
            }
        }
    });
    Ok(reply(
        StatusCode::OK,
        "application/json",
        stream_body(receiver),
    ))
}

#[derive(Default)]
pub(super) struct Execs {
    entries: BTreeMap<String, ExecEntry>,
}

struct ExecEntry {
    container: String,
    generation: u64,
    touched: Instant,
    spec: ExecSpec,
    status: ExecStatus,
}

#[derive(Clone)]
struct ExecSpec {
    args: Vec<String>,
    env: Vec<String>,
    workdir: Option<String>,
    user: Option<String>,
    output: Output,
}

enum ExecStatus {
    Created,
    Running,
    Exited(i32),
}

fn execs(server: &Server) -> ApiResult<std::sync::MutexGuard<'_, Execs>> {
    server
        .execs
        .lock()
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "exec state unavailable"))
}

pub(super) async fn exec_create(server: Arc<Server>, id: &str, body: Value) -> ApiResult<Reply> {
    validate_fields(
        &body,
        &[
            "AttachStdout",
            "AttachStderr",
            "Cmd",
            "Env",
            "WorkingDir",
            "User",
            "DetachKeys",
        ],
        "exec",
    )?;
    let args = value_default::<Vec<String>>(&body, "Cmd")?;
    if args.first().is_none_or(String::is_empty) || args.iter().any(|value| value.contains('\0')) {
        return Err(ApiError::bad("exec requires a valid command"));
    }
    let spec = ExecSpec {
        args,
        env: value_default(&body, "Env")?,
        workdir: value_as::<String>(&body, "WorkingDir")?.filter(|path| !path.is_empty()),
        user: value_as::<String>(&body, "User")?.filter(|user| !user.is_empty()),
        output: Output {
            stdout: value_default(&body, "AttachStdout")?,
            stderr: value_default(&body, "AttachStderr")?,
            tty: false,
            timestamps: false,
            since: None,
            until: None,
        },
    };
    let id = id.to_owned();
    let view = server
        .engine(move |root| Ok(runtime::container_view(root, &id)?))
        .await?;
    if !matches!(view.state, runtime::Status::Running) {
        return Err(ApiError::conflict("container is not running"));
    }
    let mut execs = execs(&server)?;
    execs.entries.retain(|_, entry| {
        matches!(entry.status, ExecStatus::Running) || entry.touched.elapsed() < EXEC_TTL
    });
    if execs.entries.len() >= MAX_EXECS {
        if let Some(oldest) = execs
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.status, ExecStatus::Exited(_)))
            .min_by_key(|(_, entry)| entry.touched)
            .map(|(id, _)| id.clone())
        {
            execs.entries.remove(&oldest);
        } else {
            return Err(unavailable());
        }
    }
    let id = tempfile::Builder::new()
        .prefix("")
        .rand_bytes(24)
        .tempfile_in(&server.root)
        .map_err(|error| ApiError::from(anyhow::Error::from(error)))?;
    let id = id
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    execs.entries.insert(
        id.clone(),
        ExecEntry {
            container: view.id,
            generation: view.generation,
            touched: Instant::now(),
            spec,
            status: ExecStatus::Created,
        },
    );
    Ok(json_reply(StatusCode::CREATED, json!({"Id": id})))
}

pub(super) fn exec_inspect(server: &Server, id: &str) -> ApiResult<Reply> {
    let execs = execs(server)?;
    let entry = execs
        .entries
        .get(id)
        .ok_or_else(|| ApiError::missing("no such exec instance"))?;
    let (running, code) = match entry.status {
        ExecStatus::Created => (false, None),
        ExecStatus::Running => (true, None),
        ExecStatus::Exited(code) => (false, Some(code)),
    };
    Ok(ok(json!({
        "ID": id, "ContainerID": entry.container, "Running": running, "ExitCode": code,
        "OpenStdin": false, "OpenStdout": entry.spec.output.stdout, "OpenStderr": entry.spec.output.stderr,
        "ProcessConfig": {"tty": false, "entrypoint": entry.spec.args[0], "arguments": entry.spec.args.get(1..).unwrap_or_default(), "user": entry.spec.user},
    })))
}

pub(super) async fn exec_start(
    server: Arc<Server>,
    id: &str,
    mut request: Request<Incoming>,
) -> ApiResult<Reply> {
    check_upgrade(&request)?;
    let upgrade = hyper::upgrade::on(&mut request);
    let body = body(request).await?;
    validate_fields(&body, &[], "exec start")?;
    let permit = server
        .streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| unavailable())?;
    let (container, generation, spec) = {
        let mut execs = execs(&server)?;
        let entry = execs
            .entries
            .get_mut(id)
            .ok_or_else(|| ApiError::missing("no such exec instance"))?;
        if !matches!(entry.status, ExecStatus::Created) {
            return Err(ApiError::conflict("exec instance has already started"));
        }
        entry.status = ExecStatus::Running;
        (
            entry.container.clone(),
            entry.generation,
            entry.spec.clone(),
        )
    };
    let (sender, receiver) = mpsc::channel(QUEUE);
    let exec_id = id.to_owned();
    let root = server.root.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let child = runtime::container_view(&root, &container).and_then(|view| {
            ensure!(
                view.generation == generation,
                "container restarted before exec started"
            );
            runtime::spawn_exec(
                &root,
                &container,
                &spec.args,
                &spec.env,
                spec.workdir.as_deref(),
                spec.user.as_deref(),
            )
        });
        let code = match child {
            Ok(child) => relay_exec(child, &sender, spec.output),
            Err(error) => {
                let _ = sender.blocking_send(Ok(frame(3, format!("{error:#}").as_bytes(), false)));
                126
            }
        };
        if let Ok(mut execs) = execs(&server)
            && let Some(entry) = execs.entries.get_mut(&exec_id)
        {
            entry.status = ExecStatus::Exited(code);
            entry.touched = Instant::now();
        }
    });
    tokio::spawn(async move {
        let _ = copy_upgraded(upgrade, receiver).await;
    });
    Ok(upgraded(MUX))
}

fn relay_exec(
    mut child: std::process::Child,
    sender: &mpsc::Sender<io::Result<Bytes>>,
    output: Output,
) -> i32 {
    let stdout = child
        .stdout
        .take()
        .map(|pipe| exec_pipe(pipe, sender.clone(), 1, output.stdout));
    let stderr = child
        .stderr
        .take()
        .map(|pipe| exec_pipe(pipe, sender.clone(), 2, output.stderr));
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                use std::os::unix::process::ExitStatusExt;
                break status
                    .code()
                    .unwrap_or_else(|| status.signal().map_or(125, |signal| 128 + signal));
            }
            Ok(None) => {
                if sender.is_closed() {
                    let _ = child.kill();
                }
                std::thread::sleep(POLL);
            }
            Err(_) => break 125,
        }
    };
    for worker in [stdout, stderr].into_iter().flatten() {
        let _ = worker.join();
    }
    code
}

fn exec_pipe(
    mut pipe: impl Read + AsFd + Send + 'static,
    sender: mpsc::Sender<io::Result<Bytes>>,
    stream: u8,
    enabled: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
        let flags =
            fcntl_getfl(&pipe).and_then(|flags| fcntl_setfl(&pipe, flags | OFlags::NONBLOCK));
        if let Err(error) = flags {
            let _ = sender.blocking_send(Err(error.into()));
            return;
        }
        let mut buffer = [0; 8192];
        while !sender.is_closed() {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => {
                    if enabled
                        && sender
                            .blocking_send(Ok(frame(stream, &buffer[..size], false)))
                            .is_err()
                    {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(POLL),
                Err(error) => {
                    let _ = sender.blocking_send(Err(error));
                    break;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_frame_keeps_binary_bytes_and_channel() {
        assert_eq!(
            frame(2, b"a\0b", false),
            &[2, 0, 0, 0, 0, 0, 0, 3, 97, 0, 98][..]
        );
        assert_eq!(frame(1, b"\x00\xff", true), &[0, 255][..]);
    }

    #[test]
    fn accepts_engine_log_timestamps() {
        assert_eq!(
            parse_time(Some(&"1.05".into())).ok(),
            Some(Some(1_050_000_000))
        );
        assert_eq!(
            parse_time(Some(&"1970-01-01T00:00:01.05Z".into())).ok(),
            Some(Some(1_050_000_000))
        );
        assert!(parse_time(Some(&"1.invalid".into())).is_err());
    }

    #[test]
    fn distinguishes_an_output_only_client_from_a_disconnected_client() {
        use std::{net::Shutdown, os::unix::net::UnixStream};
        let (server, client) = UnixStream::pair().unwrap();
        #[cfg(target_vendor = "apple")]
        rustix::net::sockopt::set_socket_nosigpipe(&server, true).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert!(!peer_closed(&server).unwrap());
        drop(client);
        assert!(peer_closed(&server).unwrap());
    }
}
