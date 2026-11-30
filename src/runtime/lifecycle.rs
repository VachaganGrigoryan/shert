use super::*;
use std::{
    io::{BufRead, BufReader},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{PermissionsExt, symlink},
            net::{SocketAddr as UnixSocketAddr, UnixListener, UnixStream},
            process::{CommandExt, ExitStatusExt},
        },
    },
    process::{ChildStdout, Command, Stdio},
    sync::mpsc::{self, SyncSender, TrySendError},
};

const CONTROL: &str = "control.sock";

fn control_path(directory: &Path, darwin: bool) -> PathBuf {
    directory.join(if darwin { "ctl" } else { CONTROL })
}

fn open_control<T>(
    directory: &Path,
    darwin: bool,
    open: impl FnOnce(&Path) -> io::Result<T>,
) -> Result<T> {
    let path = control_path(directory, darwin);
    if !cfg!(target_os = "macos") || !darwin || UnixSocketAddr::from_pathname(&path).is_ok() {
        return Ok(open(&path)?);
    }
    ensure!(
        directory.is_absolute(),
        "control directory must be absolute"
    );
    check_private(directory)?;
    // The pathname passed to bind/connect is bounded, but the kernel
    // resolves the symlink to the original private instance directory.
    // Only the socket inode in that directory needs lifecycle cleanup.
    let alias = tempfile::Builder::new()
        .prefix("shert-ctl.")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/private/tmp")
        .context("create private control socket alias directory")?;
    let link = alias.path().join("instance");
    symlink(directory, &link).context("link private container control directory")?;
    Ok(open(&control_path(&link, true))?)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Launch {
    pub name: Option<String>,
    pub image: String,
    pub command: Vec<String>,
    pub env: Vec<String>,
    pub workdir: String,
    pub user: String,
    pub interactive: bool,
    pub tty: bool,
    pub mounts: Vec<MountSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthSpec>,
    #[serde(default)]
    pub metadata: LaunchMetadata,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LaunchMetadata {
    pub labels: BTreeMap<String, String>,
    pub owner: Option<String>,
    pub image_ref: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub darwin_publish: Option<u16>,
}

pub(super) struct PayloadSpec<'a> {
    pub command: &'a [String],
    pub env: &'a [String],
    pub workdir: &'a str,
    pub user: &'a str,
    pub mounts: &'a [MountSpec],
    pub interactive: bool,
    pub tty: bool,
}

impl Launch {
    fn payload(&self) -> PayloadSpec<'_> {
        PayloadSpec {
            command: &self.command,
            env: &self.env,
            workdir: &self.workdir,
            user: &self.user,
            mounts: &self.mounts,
            interactive: self.interactive,
            tty: self.tty,
        }
    }
}

pub fn create(
    root: &Path,
    auto_remove: bool,
    network: Network,
    launch: Launch,
    unpack: impl FnOnce(&Path) -> Result<()>,
) -> Result<String> {
    Ok(prepare_run(root, auto_remove, network, launch, unpack)?
        .id()
        .to_owned())
}

/// Keeps the owner lock alive from record creation through supervision, so a
/// disposable container can be reaped as soon as its creator disappears.
pub struct PreparedContainer {
    instance: Instance,
    launch: Launch,
}

impl PreparedContainer {
    pub fn id(&self) -> &str {
        &self.instance.id
    }

    pub fn start(self, attached: bool) -> Result<i32> {
        start_prepared(self.instance, self.launch, attached)
    }
}

pub fn prepare_run(
    root: &Path,
    auto_remove: bool,
    network: Network,
    launch: Launch,
    unpack: impl FnOnce(&Path) -> Result<()>,
) -> Result<PreparedContainer> {
    prepare_run_for_platform(
        root,
        auto_remove,
        network,
        launch,
        unpack,
        ImagePlatform::freebsd_host()?,
    )
}

pub(crate) fn prepare_run_for_platform(
    root: &Path,
    auto_remove: bool,
    network: Network,
    launch: Launch,
    unpack: impl FnOnce(&Path) -> Result<()>,
    platform: ImagePlatform,
) -> Result<PreparedContainer> {
    validate_launch(&launch)?;
    if platform == ImagePlatform::DarwinArm64 {
        ensure!(network == Network::None, "Darwin requires --network none");
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        darwin::validate(&launch.payload())?;
    }
    let _network_lock = managed::reserve_network(root, &network)?;
    let instance =
        Instance::new_for_platform(root, auto_remove, Kind::Container, network, platform)?;
    let id = instance.id.clone();
    let created = (|| -> Result<()> {
        unpack(&instance.rootfs)?;
        let _volumes = if launch.mounts.is_empty() {
            None
        } else {
            Some(volume::lock(root)?)
        };
        volume::prepare_references(root, &launch.mounts)?;
        let instances = instances_directory(root)?;
        let _registration = registration_lock(&instances)?;
        if let Some(name) = &launch.name {
            ensure!(
                !records_unlocked(&instances)?.iter().any(|record| record
                    .launch
                    .as_ref()
                    .and_then(|l| l.name.as_ref())
                    == Some(name)),
                "container name {name:?} is already in use"
            );
        }
        let mut state = Record::read(&instance.directory, &id)?;
        state.launch = Some(launch.clone());
        state.save(&instance.directory)?;
        streams::record_event(root, &state, "create");
        Ok(())
    })();
    if let Err(error) = created {
        return match erase(&instance.directory, &id) {
            Ok(()) => Err(error),
            Err(cleanup) => {
                Err(error.context(format!("container creation cleanup failed: {cleanup:#}")))
            }
        };
    }
    Ok(PreparedContainer { instance, launch })
}

pub fn validate_launch(launch: &Launch) -> Result<()> {
    validate_payload(&launch.payload())?;
    volume::validate_mounts(&launch.mounts)?;
    if let Some(health) = &launch.health {
        health.validate()?;
    }
    if let Some(name) = &launch.name {
        ensure!(
            !valid_id(name)
                && !name.is_empty()
                && name.len() <= 63
                && name.as_bytes()[0].is_ascii_alphanumeric()
                && name
                    .bytes()
                    .all(|ch| matches!(ch, b'.' | b'_' | b'-') || ch.is_ascii_alphanumeric()),
            "invalid container name {name:?}"
        );
    }
    for alias in &launch.metadata.aliases {
        ensure!(managed::dns_label(alias), "invalid network alias {alias:?}");
    }
    Ok(())
}

pub(super) fn resolve_id(root: &Path, name: &str) -> Result<String> {
    if valid_id(name) {
        return Ok(name.to_owned());
    }
    let instances = instances_directory(root)?;
    let records = records(&instances)?;
    if let Some(record) = records
        .iter()
        .find(|record| record.launch.as_ref().and_then(|l| l.name.as_deref()) == Some(name))
    {
        return Ok(record.id.clone());
    }
    if !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        let mut matches = records
            .into_iter()
            .filter(|record| record.id.starts_with(name));
        if let Some(record) = matches.next() {
            ensure!(matches.next().is_none(), "ambiguous container ID {name}");
            return Ok(record.id);
        }
    }
    bail!("unknown container {name:?}")
}

#[derive(Debug)]
pub struct ContainerView {
    pub id: String,
    pub launch: Launch,
    pub state: Status,
    pub exit_code: Option<i32>,
    pub network: Network,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<std::net::Ipv6Addr>,
    pub created: Option<u64>,
    pub started: Option<u64>,
    pub finished: Option<u64>,
    pub generation: u64,
    pub health: Option<HealthView>,
}

fn active(status: Status) -> bool {
    matches!(
        status,
        Status::Starting | Status::Running | Status::Stopping
    )
}

fn view(directory: &Path, mut record: Record, observe_liveness: bool) -> Result<ContainerView> {
    if active(record.status)
        && (observe_liveness
            || record
                .launch
                .as_ref()
                .is_some_and(|launch| launch.health.is_some()))
    {
        let owner = optional_owner(directory)?.context("container has no owner lock")?;
        let inactive = try_lock(owner)?;
        // Refresh the record after checking the owner. A just-finished owner
        // may have published its terminal state since the snapshot was read.
        record = container_record(directory, &record.id)?;
        if inactive.is_some() && active(record.status) {
            record.status = Status::Interrupted;
        }
    }
    let ipv6 = if record.network_lease_pending {
        managed::read_lease(&record.token)?.map(|lease| lease.address6)
    } else {
        None
    };
    let launch = record
        .launch
        .take()
        .context("container has no saved launch configuration; recreate it")?;
    Ok(ContainerView {
        id: record.id,
        launch,
        state: record.status,
        exit_code: record.exit_code,
        network: record.requested_network,
        ipv4: record.address,
        ipv6,
        created: record.created,
        started: record.started,
        finished: record.finished,
        generation: record.generation,
        health: if record.status == Status::Running {
            record.health
        } else {
            None
        },
    })
}

pub fn container_view(root: &Path, id: &str) -> Result<ContainerView> {
    let id = resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    view(&directory, container_record(&directory, &id)?, false)
}

pub fn container_views(root: &Path) -> Result<Vec<ContainerView>> {
    let instances = instances_directory(root)?;
    records(&instances)?
        .into_iter()
        .filter(|record| record.launch.is_some())
        .map(|record| view(&instances.join(&record.id), record, false))
        .collect()
}

pub(crate) fn project_container_views(root: &Path, project: &str) -> Result<Vec<ContainerView>> {
    let instances = root.join("instances");
    if let Err(error) = check_private(&instances) {
        return if is_missing(&error) {
            Ok(Vec::new())
        } else {
            Err(error)
        };
    }
    let registration = match open_lock(&instances.join("registration.lock"), false) {
        Ok(lock) => lock,
        Err(error) if is_missing(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    registration.lock_shared()?;
    records_unlocked(&instances)?
        .into_iter()
        .filter(|record| {
            record
                .launch
                .as_ref()
                .and_then(|launch| launch.metadata.owner.as_deref())
                == Some(project)
        })
        .map(|record| view(&instances.join(&record.id), record, true))
        .collect()
}

fn records(instances: &Path) -> Result<Vec<Record>> {
    let _registration = registration_lock(instances)?;
    records_unlocked(instances)
}

fn records_unlocked(instances: &Path) -> Result<Vec<Record>> {
    let mut result = Vec::new();
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename.to_str().filter(|entry| valid_id(entry)) else {
            continue;
        };
        check_private(&entry.path())?;
        let record = Record::read(&entry.path(), id)?;
        if record.kind == Kind::Container {
            result.push(record);
        }
    }
    Ok(result)
}

pub fn ps(
    root: &Path,
    all: bool,
    name: Option<&str>,
    status: Option<&str>,
) -> Result<serde_json::Value> {
    let status = status
        .map(|value| serde_json::from_value::<Status>(value.into()))
        .transpose()
        .context("invalid container status filter")?;
    let mut entries = Vec::new();
    for record in records(&instances_directory(root)?)? {
        let launch = record.launch.as_ref();
        let actual_name = launch.and_then(|l| l.name.as_deref());
        if (!all && record.status != Status::Running)
            || status.is_some_and(|required| record.status != required)
            || name.is_some_and(|name| actual_name.is_none_or(|actual| !actual.contains(name)))
        {
            continue;
        }
        entries.push(serde_json::json!({"id": record.id, "name": actual_name,
            "image": launch.map(|launch| &launch.image), "state": record.status, "exit_code": record.exit_code}));
    }
    entries.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(entries.into())
}

fn require_launch(record: &Record) -> Result<&Launch> {
    record
        .launch
        .as_ref()
        .context("container has no saved launch configuration; recreate it")
}

fn open_instance(root: &Path, id: &str, inherited: Option<File>) -> Result<(Instance, Launch)> {
    let directory = container_directory(root, id)?;
    let recorded = open_lock(&directory.join(OWNER), false)?;
    let owner = if let Some(owner) = inherited {
        let actual = owner.metadata()?;
        let expected = recorded.metadata()?;
        ensure!(
            actual.dev() == expected.dev() && actual.ino() == expected.ino(),
            "inherited supervisor lock does not belong to container {id}"
        );
        owner
    } else {
        recorded
    };
    let owner = try_lock(owner)?.with_context(|| format!("container {id} is active"))?;
    let state = container_record(&directory, id)?;
    let launch = require_launch(&state)?.clone();
    let rootfs = directory.join("rootfs");
    Ok((
        Instance {
            id: id.into(),
            rootfs,
            directory,
            network: state.requested_network,
            darwin: state.darwin,
            _owner: owner,
        },
        launch,
    ))
}

pub fn start(root: &Path, id: &str, attached: bool) -> Result<i32> {
    let id = resolve_id(root, id)?;
    let (instance, launch) = open_instance(root, &id, None)?;
    start_prepared(instance, launch, attached)
}

pub(crate) fn start_generation(root: &Path, id: &str) -> Result<u64> {
    let id = resolve_id(root, id)?;
    let (instance, launch) = open_instance(root, &id, None)?;
    // The owner lock survives into the detached supervisor, so no other
    // start can advance the generation between this read and execution.
    let generation = container_record(&instance.directory, &id)?
        .generation
        .checked_add(1)
        .context("container generation exhausted")?;
    let status = start_prepared(instance, launch, false)?;
    ensure!(status == 0, "start exited with status {status}");
    Ok(generation)
}

const OWNER_FD: &str = "SHERT_PRIVATE_OWNER_FD";

fn start_prepared(instance: Instance, launch: Launch, attached: bool) -> Result<i32> {
    if attached && !launch.tty {
        return run(instance, launch, false);
    }
    let id = instance.id.clone();
    let directory = instance.directory.clone();
    let state = container_record(&directory, &id)?;
    let logs = if attached {
        Some(open_logs(&directory)?)
    } else {
        None
    };
    ensure!(
        !matches!(
            state.status,
            Status::Starting | Status::Running | Status::Stopping
        ),
        "container {id} is active"
    );
    let root = directory
        .parent()
        .and_then(Path::parent)
        .context("invalid runtime directory")?;
    let fd = instance._owner.as_raw_fd();
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--root")
        .arg(root)
        .arg("__supervise")
        .arg(&id)
        .env(OWNER_FD, fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: these calls affect the forked process only. The parent still
    // owns the live lock descriptor when pre_exec runs.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 || libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("start container supervisor")?;
    drop(instance);
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .context("missing supervisor handshake")?,
    );
    let mut line = String::new();
    stdout.read_line(&mut line)?;
    if line.trim() != "ready" {
        let output = child.wait_with_output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(status @ (126 | 127)) = output.status.code() {
            eprintln!("shert: container {id} failed to start: {}", stderr.trim());
            return Ok(status);
        }
        bail!("container {id} failed to start: {}", stderr.trim());
    }
    // A socket server keeps its child supervisors for the lifetime of their
    // workloads. Reap them after exit without waiting in the start request.
    thread::spawn(move || {
        let _ = child.wait_with_output();
    });
    if let Some(logs) = logs {
        return follow(&directory, &id, &launch, logs, Some(stdout));
    }
    Ok(0)
}

pub fn supervise(root: &Path, id: &str) -> Result<i32> {
    let fd = std::env::var(OWNER_FD)
        .context("missing supervisor owner descriptor")?
        .parse::<i32>()?;
    ensure!(fd > 2, "invalid supervisor owner descriptor");
    // SAFETY: supervisor launch inherits this one descriptor from the
    // parent. Check it before taking ownership and mark it close-on-exec.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error()).context("protect supervisor owner descriptor");
    }
    // SAFETY: fd is the live inherited descriptor; no other Rust object in
    // the fresh supervisor process owns it.
    let owner = unsafe { File::from_raw_fd(fd) };
    let (instance, launch) = open_instance(root, id, Some(owner))?;
    run(instance, launch, true)
}

fn run(instance: Instance, launch: Launch, detached: bool) -> Result<i32> {
    let result = execute_instance(&instance, launch.payload(), !detached, detached);
    let status = match &result {
        Ok(status) => Some(*status),
        Err(error) => launcher_exit_status(error),
    };
    let cleanup = instance.finish(status);
    match (result, cleanup) {
        (Ok(status), Ok(())) => {
            if detached {
                let _ = writeln!(io::stdout().lock(), "exit {status}");
            }
            Ok(status)
        }
        (Err(error), Ok(())) => report_launch_error(error),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => Err(error.context(format!("cleanup failed: {cleanup:#}"))),
    }
}

fn launcher_exit_status(error: &anyhow::Error) -> Option<i32> {
    error
        .downcast_ref::<launch::Failure>()
        .map(|failure| failure.status)
        .filter(|status| matches!(status, 126 | 127))
}

fn report_launch_error(error: anyhow::Error) -> Result<i32> {
    let Some(status) = launcher_exit_status(&error) else {
        return Err(error);
    };
    eprintln!("shert: {error:#}");
    Ok(status)
}

pub fn restart(root: &Path, id: &str) -> Result<i32> {
    let id = resolve_id(root, id)?;
    let state = container_record(&container_directory(root, &id)?, &id)?;
    ensure!(
        !state.auto_remove,
        "cannot restart an auto-removing container"
    );
    require_launch(&state)?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if state.darwin {
        stop_with_generation(root, &id, Some(state.generation))?;
        let (instance, launch) = open_instance(root, &id, None)?;
        let current = container_record(&instance.directory, &id)?;
        ensure!(
            current.generation == state.generation,
            "container {id} restarted while waiting for its previous run"
        );
        darwin::ensure_drained(&instance.directory)?;
        return start_prepared(instance, launch, false);
    }
    stop(root, &id)?;
    start(root, &id, false)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) const DARWIN_STOP_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn await_darwin_generation(root: &Path, id: &str, generation: u64) -> Result<()> {
    let directory = container_directory(root, id)?;
    await_darwin_stop(
        &directory,
        id,
        generation,
        Instant::now() + DARWIN_STOP_TIMEOUT,
    )
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn darwin_stop_lock(
    directory: &Path,
    id: &str,
    generation: u64,
    deadline: Instant,
) -> Result<Option<File>> {
    loop {
        ensure!(
            Instant::now() < deadline,
            "Darwin process cleanup pending for container {id} generation {generation}"
        );
        let action = match open_lock(&directory.join(ACTION), false) {
            Ok(action) => action,
            Err(error) if is_missing(&error) && !directory.try_exists()? => return Ok(None),
            Err(error) => return Err(error),
        };
        if let Some(lock) = try_lock(action)? {
            return Ok(Some(lock));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) fn stop_darwin(
    directory: &Path,
    id: &str,
    generation: u64,
    deadline: Instant,
) -> Result<()> {
    let Some(action) = darwin_stop_lock(directory, id, generation, deadline)? else {
        return Ok(());
    };
    let mut state = container_record(directory, id)?;
    if state.generation != generation {
        return Ok(());
    }
    match state.status {
        Status::Starting => bail!("container {id} is still starting"),
        Status::Running | Status::Stopping => {
            state.status = Status::Stopping;
            state.save(directory)?;
            darwin::request_stop(directory)?;
        }
        _ => {}
    }
    drop(action);
    await_darwin_stop(directory, id, generation, deadline)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn await_darwin_stop(directory: &Path, id: &str, generation: u64, deadline: Instant) -> Result<()> {
    loop {
        {
            let Some(_action) = darwin_stop_lock(directory, id, generation, deadline)? else {
                return Ok(());
            };
            if container_record(directory, id)?.generation != generation {
                return Ok(());
            }
            let owner = optional_owner(directory)?.context("container has no owner lock")?;
            if let Some(_released) = try_lock(owner)?
                && darwin::ensure_drained(directory).is_ok()
            {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn await_owner_release(directory: &Path, id: &str) -> Result<()> {
    await_owner_release_for(directory, id, None)
}

pub(super) fn await_owner_release_for(
    directory: &Path,
    id: &str,
    generation: Option<u64>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(310);
    loop {
        let Some(owner) = optional_owner(directory)? else {
            ensure!(
                !directory.try_exists()?,
                "container {id} is missing its owner lock"
            );
            return Ok(());
        };
        if try_lock(owner)?.is_some() {
            return Ok(());
        }
        if let Some(expected) = generation {
            match container_record(directory, id) {
                Ok(record) if record.generation != expected => return Ok(()),
                Err(error) if is_missing(&error) => return Ok(()),
                result => {
                    result?;
                }
            }
        }
        ensure!(Instant::now() < deadline, "container {id} did not stop");
        thread::sleep(Duration::from_millis(20));
    }
}

#[derive(Serialize, Deserialize)]
enum Request {
    Signal(i32),
    Wait,
    Watch,
    Input(Vec<u8>),
    Resize { rows: u16, cols: u16 },
    Eof,
}

#[derive(Debug)]
struct InputQueueFull;

impl std::fmt::Display for InputQueueFull {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("container input queue is busy")
    }
}

impl std::error::Error for InputQueueFull {}

fn request(directory: &Path, request: Request, timeout: Option<Duration>) -> Result<String> {
    let darwin = directory
        .file_name()
        .and_then(|id| id.to_str())
        .and_then(|id| Record::read(directory, id).ok())
        .is_some_and(|state| state.darwin);
    let stream = open_control(directory, darwin, |path| UnixStream::connect(path))
        .context("connect to live container supervisor")?;
    request_on_stream(stream, request, timeout)
}

fn request_on_stream(
    mut stream: UnixStream,
    request: Request,
    timeout: Option<Duration>,
) -> Result<String> {
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(timeout)?;
    serde_json::to_writer(&mut stream, &request)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = String::new();
    stream.take(4096).read_to_string(&mut response)?;
    control_reply(&response)
}

fn control_reply(response: &str) -> Result<String> {
    if let Some(rest) = response.strip_prefix("ok ") {
        return Ok(rest.trim().into());
    }
    if response.trim_end() == "busy" {
        return Err(InputQueueFull.into());
    }
    bail!("container supervisor: {}", response.trim())
}

pub fn kill(root: &Path, id: &str, signal: i32) -> Result<()> {
    let id = resolve_id(root, id)?;
    ensure!((1..=31).contains(&signal), "unsupported signal {signal}");
    let directory = container_directory(root, &id)?;
    let state = container_record(&directory, &id)?;
    ensure!(
        state.status == Status::Running,
        "container {id} is not running"
    );
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if state.darwin {
        darwin::validate_signal(signal)?;
        ensure!(
            signal_generation(&directory, &id, state.generation, signal)?,
            "container {id} stopped or restarted before signal delivery"
        );
        return Ok(());
    }
    request(
        &directory,
        Request::Signal(signal),
        Some(Duration::from_secs(5)),
    )?;
    Ok(())
}

pub fn wait(root: &Path, id: &str) -> Result<i32> {
    let id = resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    let record = container_record(&directory, &id)?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if record.darwin {
        let generation = record.generation;
        let status = if matches!(record.status, Status::Running | Status::Stopping) {
            let result = (|| -> Result<i32> {
                let socket = darwin_generation_connection(&directory, &id, generation, true)?;
                let mut watch = DarwinWatch::start(socket)?;
                loop {
                    if let Some(status) = watch.poll()? {
                        return Ok(status);
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            })();
            result.or_else(|error| {
                container_record(&directory, &id)
                    .ok()
                    .filter(|record| record.generation == generation)
                    .and_then(|record| record.exit_code)
                    .ok_or(error)
            })?
        } else {
            record
                .exit_code
                .with_context(|| format!("container {id} has no recorded exit status"))?
        };
        await_darwin_stop(
            &directory,
            &id,
            generation,
            Instant::now() + DARWIN_STOP_TIMEOUT,
        )?;
        return Ok(status);
    }
    let status = if matches!(record.status, Status::Running | Status::Stopping) {
        match request(&directory, Request::Wait, None) {
            Ok(status) => status.parse()?,
            Err(error) => container_record(&directory, &id)
                .ok()
                .and_then(|state| state.exit_code)
                .ok_or(error)?,
        }
    } else {
        record
            .exit_code
            .with_context(|| format!("container {id} has no recorded exit status"))?
    };
    await_owner_release(&directory, &id)?;
    Ok(status)
}

pub fn stop_graceful(root: &Path, id: &str, grace: Duration) -> Result<()> {
    stop_graceful_checked(root, id, grace, None)
}

pub(crate) fn stop_graceful_generation(
    root: &Path,
    id: &str,
    grace: Duration,
    generation: u64,
) -> Result<()> {
    stop_graceful_checked(root, id, grace, Some(generation))
}

fn signal_generation(directory: &Path, id: &str, generation: u64, signal: i32) -> Result<bool> {
    let stream = {
        let _action = action_lock(directory)?;
        let state = container_record(directory, id)?;
        if state.generation != generation || state.status != Status::Running {
            return Ok(false);
        }
        // Connect while a new generation cannot replace the supervisor
        // socket, then let the old supervisor finish cleanup while we wait.
        open_control(directory, state.darwin, |path| UnixStream::connect(path))
            .context("connect to live container supervisor")?
    };
    request_on_stream(
        stream,
        Request::Signal(signal),
        Some(Duration::from_secs(5)),
    )?;
    Ok(true)
}

fn stop_graceful_checked(
    root: &Path,
    id: &str,
    grace: Duration,
    expected: Option<u64>,
) -> Result<()> {
    let id = resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let deadline = Instant::now() + DARWIN_STOP_TIMEOUT;
        let observed = container_record(&directory, &id)?;
        if observed.darwin {
            return stop_darwin(
                &directory,
                &id,
                expected.unwrap_or(observed.generation),
                deadline,
            );
        }
    }
    let initial = {
        let _action = action_lock(&directory)?;
        container_record(&directory, &id)?
    };
    if expected.is_some_and(|generation| generation != initial.generation)
        || !matches!(initial.status, Status::Running | Status::Stopping)
    {
        return Ok(());
    }
    let current = || container_record(&directory, &id);
    let active = |record: &Record| {
        record.generation == initial.generation
            && matches!(record.status, Status::Running | Status::Stopping)
    };
    let starting = Instant::now();
    if initial.status == Status::Running {
        let signal = if grace.is_zero() {
            libc::SIGKILL
        } else {
            libc::SIGTERM
        };
        if let Err(error) = signal_generation(&directory, &id, initial.generation, signal)
            && active(&current()?)
        {
            return Err(error);
        }
    }
    while active(&current()?) {
        if starting.elapsed() >= grace {
            if !grace.is_zero() {
                let result = signal_generation(&directory, &id, initial.generation, libc::SIGKILL);
                if !matches!(result, Ok(true)) && active(&current()?) {
                    stop_with_generation(root, &id, Some(initial.generation))?;
                }
            }
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    await_owner_release_for(&directory, &id, Some(initial.generation))?;
    let _action = action_lock(&directory)?;
    let state = current()?;
    if state.generation == initial.generation {
        streams::record_event(root, &state, "stop");
    }
    Ok(())
}

fn validate_payload(spec: &PayloadSpec<'_>) -> Result<()> {
    ensure!(
        spec.command.first().is_some_and(|cmd| !cmd.is_empty()),
        "no container command"
    );
    ensure!(
        Path::new(spec.workdir).is_absolute(),
        "jail working directory must be absolute"
    );
    ensure!(
        spec.command
            .iter()
            .chain(spec.env)
            .all(|value| !value.contains('\0')),
        "container command or environment contains a NUL byte"
    );
    ensure!(
        spec.env.iter().all(|value| value
            .split_once('=')
            .is_some_and(|(key, _)| !key.is_empty())),
        "invalid container environment"
    );
    Ok(())
}

pub(super) fn execute_instance(
    instance: &Instance,
    spec: PayloadSpec<'_>,
    forward: bool,
    detached: bool,
) -> Result<i32> {
    validate_payload(&spec)?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if instance.darwin {
        return execute_darwin(instance, &spec, forward, detached);
    }
    let signals = host::Signals::install()?;
    let (
        mut child,
        stdout_file,
        stderr_file,
        mut terminal,
        control,
        relay,
        recorder,
        generation,
        health,
    ) = {
        let action = action_lock(&instance.directory)?;
        let mut state = Record::read(&instance.directory, &instance.id)?;
        ensure!(
            matches!(
                state.status,
                Status::Created | Status::Exited | Status::Interrupted | Status::Failed
            ),
            "instance is unavailable for execution"
        );
        state.status = Status::Starting;
        state.exit_code = None;
        state.health = None;
        let health = state
            .launch
            .as_ref()
            .and_then(|launch| launch.health.clone());
        if let Some(health) = &health {
            health.validate()?;
        }
        if state.kind == Kind::Container {
            state.generation += 1;
            state.started = None;
            state.finished = None;
        }
        state.save(&instance.directory)?;
        let stdout_file = append_log(&instance.directory, STDOUT_LOG)?;
        let stderr_file = append_log(&instance.directory, STDERR_LOG)?;
        let recorder = if state.kind == Kind::Container {
            Some(streams::open_recorder(&instance.directory)?)
        } else {
            None
        };
        prepare(
            &instance.directory,
            &instance.rootfs,
            &instance.network,
            &action,
            &mut state,
            spec.mounts,
        )?;
        let relay = managed::start_relay(&state, &action)?;
        let jid = host::jail_id(&state.jail_name(), &instance.rootfs, &state.token)?;
        let control = if state.launch.is_some() {
            Some(Controller::new(&instance.directory, false)?)
        } else {
            None
        };
        let mut terminal = None;
        let stdio = if spec.tty {
            let (master, slave) = terminal_pair()?;
            terminal = Some(master);
            [
                Stdio::from(slave.try_clone()?),
                Stdio::from(slave.try_clone()?),
                Stdio::from(slave),
            ]
        } else {
            let stdin = if state.kind == Kind::Build {
                Stdio::null()
            } else if !detached {
                Stdio::inherit()
            } else if spec.interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            };
            [stdin, Stdio::piped(), Stdio::piped()]
        };
        let child = launch::spawn(
            jid,
            spec.command,
            spec.env,
            spec.workdir,
            spec.user,
            spec.tty,
            stdio,
        )?;
        state.status = Status::Running;
        state.health = health.as_ref().map(|_| HealthView::starting());
        if state.kind == Kind::Container {
            state.started = Some(streams::now());
        }
        state.save(&instance.directory)?;
        if let Some(root) = instance.store() {
            streams::record_event(root, &state, "start");
        }
        (
            child,
            stdout_file,
            stderr_file,
            terminal,
            control,
            relay,
            recorder,
            state.generation,
            health,
        )
    };
    let input = if let Some(master) = &terminal {
        Some(Input::start(master.try_clone()?))
    } else {
        child.stdin.take().map(Input::start)
    };
    let stdout_pipe: Box<dyn Read + Send> = match &terminal {
        Some(master) => Box::new(PtyReader(master.try_clone()?)),
        None => Box::new(child.stdout.take().context("missing jail stdout pipe")?),
    };
    let stderr_pipe = child.stderr.take();
    let stdout_recorder = recorder.clone();
    let stdout = thread::spawn(move || {
        output(
            stdout_pipe,
            stdout_file,
            forward,
            false,
            stdout_recorder,
            generation,
        )
    });
    let stderr = thread::spawn(move || {
        if let Some(pipe) = stderr_pipe {
            output(pipe, stderr_file, forward, true, recorder, generation)?;
        }
        Ok::<_, io::Error>(())
    });

    if detached {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "ready")?;
        stdout.flush()?;
    }
    let mut input = input;
    let mut waiters = Vec::new();
    let mut monitor = health.map(health::Monitor::new);
    let exited = wait_for_payload(&mut child, &signals, instance, |child, stopping| {
        if stopping {
            return health::stop_monitor(&mut monitor, instance, generation);
        }
        if let Some(control) = &control {
            control.service(
                |signal| {
                    // SAFETY: The supervisor still owns this unreaped child.
                    if unsafe { libc::kill(child.id() as i32, signal) } == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error().into())
                    }
                },
                &mut input,
                terminal.as_mut(),
                &mut waiters,
            )?;
        }
        if let Some(monitor) = &mut monitor {
            monitor.tick(instance, generation)?;
        }
        Ok(())
    });
    let stopped_health = health::stop_monitor(&mut monitor, instance, generation);
    // The supervisor owns the main child until wait reaps it. Close the
    // terminal master handles before joining output after jail teardown.
    drop(input);
    drop(terminal);
    drop(relay);
    instance.with_resources(|state, action| {
        cleanup(&instance.directory, &instance.rootfs, action, state)
    })?;
    let stdout = stdout
        .join()
        .map_err(|_| anyhow::anyhow!("stdout relay panicked"));
    let stderr = stderr
        .join()
        .map_err(|_| anyhow::anyhow!("stderr relay panicked"));
    instance.with_resources(|state, _| {
        state.status = if state.kind == Kind::Build {
            Status::Created
        } else if exited.is_ok() {
            Status::Exited
        } else {
            Status::Failed
        };
        state.exit_code = exited.as_ref().ok().copied();
        if state.kind == Kind::Container {
            state.finished = Some(streams::now());
        }
        state.save(&instance.directory)?;
        if let Some(root) = instance.store() {
            streams::record_event(root, state, "die");
        }
        Ok(())
    })?;
    stdout??;
    stderr??;
    stopped_health?;
    if let Ok(code) = &exited {
        for mut waiter in waiters {
            let _ = writeln!(waiter.stream, "ok {code}");
        }
    }
    exited
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn execute_darwin(
    instance: &Instance,
    spec: &PayloadSpec<'_>,
    forward: bool,
    detached: bool,
) -> Result<i32> {
    darwin::validate(spec)?;
    let signals = host::Signals::install()?;
    let (mut guard, control, stdout_file, stderr_file, recorder, generation, health) = {
        let action = action_lock(&instance.directory)?;
        let mut state = Record::read(&instance.directory, &instance.id)?;
        ensure!(
            matches!(
                state.status,
                Status::Created | Status::Exited | Status::Failed | Status::Interrupted
            ),
            "instance is unavailable for Darwin execution"
        );
        darwin::ensure_drained(&instance.directory)?;
        darwin::clear_stop(&instance.directory)?;
        state.status = Status::Starting;
        state.exit_code = None;
        state.finished = None;
        state.health = None;
        let health = state
            .launch
            .as_ref()
            .and_then(|launch| launch.health.clone());
        state.generation = state
            .generation
            .checked_add(1)
            .context("container generation exhausted")?;
        state.save(&instance.directory)?;
        let stdout_file = append_log(&instance.directory, STDOUT_LOG)?;
        let stderr_file = append_log(&instance.directory, STDERR_LOG)?;
        let control = state
            .launch
            .as_ref()
            .map(|_| Controller::new(&instance.directory, true))
            .transpose()?;
        let recorder = state
            .launch
            .as_ref()
            .map(|_| streams::open_recorder(&instance.directory))
            .transpose()?;
        let stdin = if state.kind == Kind::Build || !spec.interactive {
            Stdio::null()
        } else {
            Stdio::piped()
        };
        let guard = darwin::spawn(
            &instance.directory,
            &instance.rootfs,
            spec,
            [stdin, Stdio::piped(), Stdio::piped()],
            state.kind,
            state
                .launch
                .as_ref()
                .and_then(|launch| launch.metadata.darwin_publish),
        )?;
        state.status = Status::Running;
        state.started = Some(streams::now());
        state.health = health.as_ref().map(|_| HealthView::starting());
        state.save(&instance.directory)?;
        if let Some(root) = instance.store()
            && state.kind == Kind::Container
        {
            streams::record_event(root, &state, "start");
        }
        drop(action);
        (
            guard,
            control,
            stdout_file,
            stderr_file,
            recorder,
            state.generation,
            health,
        )
    };
    let mut input = guard.child.stdin.take().map(Input::start);
    if !detached && input.is_some() {
        relay_darwin_input(instance.directory.clone(), instance.id.clone(), generation);
    }
    let stdout = guard
        .child
        .stdout
        .take()
        .context("missing Darwin stdout pipe")?;
    let stderr = guard
        .child
        .stderr
        .take()
        .context("missing Darwin stderr pipe")?;
    let stdout_recorder = recorder.clone();
    let stdout = thread::spawn(move || {
        output(
            stdout,
            stdout_file,
            forward,
            false,
            stdout_recorder,
            generation,
        )
    });
    let stderr =
        thread::spawn(move || output(stderr, stderr_file, forward, true, recorder, generation));
    let mut waiters = Vec::new();
    let mut monitor = health.map(health::DarwinMonitor::new);
    let exited = (|| -> Result<i32> {
        if detached {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "ready")?;
            stdout.flush()?;
        }
        loop {
            if let Some(status) = guard.child.try_wait()? {
                return Ok(status
                    .code()
                    .or_else(|| status.signal().map(|n| 128 + n))
                    .unwrap_or(125));
            }
            if signals.pending() {
                let _action = action_lock(&instance.directory)?;
                let mut state = container_record(&instance.directory, &instance.id)?;
                if state.status == Status::Running {
                    state.status = Status::Stopping;
                    state.health = None;
                    state.save(&instance.directory)?;
                }
                darwin::request_stop(&instance.directory)?;
            }
            if let Some(control) = &control {
                control.service(
                    |signal| guard.signal(signal),
                    &mut input,
                    None,
                    &mut waiters,
                )?;
            }
            if !signals.pending()
                && let Some(monitor) = &mut monitor
            {
                monitor.tick(instance, generation)?;
            }
            thread::sleep(Duration::from_millis(20));
        }
    })();
    drop(input);
    {
        let _action = action_lock(&instance.directory)?;
        let mut state = Record::read(&instance.directory, &instance.id)?;
        state.status = Status::Stopping;
        state.health = None;
        state.save(&instance.directory)?;
        darwin::request_stop(&instance.directory)?;
    }
    if let Some(monitor) = &mut monitor {
        monitor.cancel();
    }
    if exited.is_err() {
        let _ = guard.stop();
    }
    darwin::wait_drained(&instance.directory)?;
    guard.reap_for(Duration::from_secs(1))?;
    instance.with_resources(|state, _| {
        if state.kind == Kind::Build && exited.is_ok() {
            state.status = Status::Created;
            state.save(&instance.directory)?;
        }
        Ok(())
    })?;
    stdout
        .join()
        .map_err(|_| anyhow::anyhow!("stdout relay panicked"))??;
    stderr
        .join()
        .map_err(|_| anyhow::anyhow!("stderr relay panicked"))??;
    if let Ok(status) = &exited {
        for mut waiter in waiters {
            let _ = writeln!(waiter.stream, "ok {status}");
        }
    }
    exited
}

fn output(
    pipe: impl Read,
    file: File,
    forward: bool,
    stderr: bool,
    recorder: Option<streams::Recorder>,
    generation: u64,
) -> io::Result<()> {
    let record = |chunk: &[u8]| {
        if let Some(recorder) = &recorder {
            streams::append_frame(recorder, stderr, generation, chunk)?;
        }
        Ok(())
    };
    if !forward {
        copy_output(pipe, file, io::sink(), record)
    } else if stderr {
        copy_output(pipe, file, io::stderr(), record)
    } else {
        copy_output(pipe, file, io::stdout(), record)
    }
}

struct Controller {
    listener: UnixListener,
    path: PathBuf,
}

struct Waiter {
    stream: UnixStream,
    watch: bool,
}

impl Waiter {
    fn connected(&mut self) -> bool {
        // Only Watch clients keep their write side open. EOF on a legacy
        // Wait request is its normal write half-close.
        !self.watch
            || matches!(
                self.stream.read(&mut [0]),
                Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
            )
    }
}

impl Controller {
    fn new(directory: &Path, darwin: bool) -> Result<Self> {
        let path = control_path(directory, darwin);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = open_control(directory, darwin, |path| UnixListener::bind(path))
            .context("bind container control socket")?;
        let controller = Self { listener, path };
        controller.listener.set_nonblocking(true)?;
        Ok(controller)
    }

    fn service(
        &self,
        mut signal_child: impl FnMut(i32) -> Result<()>,
        input: &mut Option<Input>,
        terminal: Option<&mut File>,
        waiters: &mut Vec<Waiter>,
    ) -> Result<()> {
        let mut terminal = terminal;
        waiters.retain_mut(Waiter::connected);
        // Limit requests per tick so an input or attach client cannot delay
        // exit detection or actions from another client indefinitely.
        for _ in 0..16 {
            let (mut client, _) = match self.listener.accept() {
                Ok(client) => client,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            };
            // Darwin accepts with the listener's nonblocking flag. Use a
            // blocking stream with deadlines while reading each request.
            #[cfg(target_os = "macos")]
            client.set_nonblocking(false)?;
            client.set_read_timeout(Some(Duration::from_millis(100)))?;
            client.set_write_timeout(Some(Duration::from_millis(100)))?;
            let mut frame = Vec::new();
            let request = BufReader::new((&mut client).take(64 * 1024))
                .read_until(b'\n', &mut frame)
                .context("read container control request")
                .and_then(|_| Ok(serde_json::from_slice::<Request>(&frame)?));
            let reply = match request {
                Ok(Request::Wait) if waiters.len() < 256 => {
                    waiters.push(Waiter {
                        stream: client,
                        watch: false,
                    });
                    continue;
                }
                Ok(Request::Watch) if waiters.len() < 256 => {
                    if client.write_all(b"W").is_ok() && client.set_nonblocking(true).is_ok() {
                        waiters.push(Waiter {
                            stream: client,
                            watch: true,
                        });
                    }
                    continue;
                }
                Ok(Request::Wait | Request::Watch) => {
                    Err(anyhow::anyhow!("too many active waiters"))
                }
                Ok(Request::Signal(signal)) if (1..=31).contains(&signal) => signal_child(signal),
                Ok(Request::Input(bytes)) => input
                    .as_ref()
                    .context("container stdin is closed")
                    .and_then(|input| {
                        input.sender.try_send(bytes).map_err(|error| match error {
                            TrySendError::Full(_) => InputQueueFull.into(),
                            TrySendError::Disconnected(_) => {
                                anyhow::anyhow!("container stdin is closed")
                            }
                        })
                    }),
                Ok(Request::Resize { rows, cols }) => terminal
                    .as_deref_mut()
                    .context("container has no terminal")
                    .and_then(|terminal| resize(terminal, rows, cols)),
                Ok(Request::Eof) => {
                    drop(input.take());
                    Ok(())
                }
                Ok(_) => Err(anyhow::anyhow!("invalid request")),
                Err(error) => Err(error),
            };
            let _ = match reply {
                Ok(()) => writeln!(client, "ok "),
                Err(error) if error.is::<InputQueueFull>() => writeln!(client, "busy"),
                Err(error) => writeln!(client, "{error:#}"),
            };
        }
        Ok(())
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct Input {
    sender: SyncSender<Vec<u8>>,
}

impl Input {
    fn start(mut writer: impl Write + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(16);
        thread::spawn(move || {
            while let Ok(bytes) = receiver.recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
        Self { sender }
    }
}

struct PtyReader(File);

impl Read for PtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            Err(error) if error.raw_os_error() == Some(libc::EIO) => Ok(0),
            other => other,
        }
    }
}

fn terminal_pair() -> Result<(File, File)> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: all non-null outputs are valid writable pointers. The remaining
    // optional settings are null, so the system uses default PTY settings.
    let code = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if code < 0 {
        return Err(io::Error::last_os_error()).context("allocate FreeBSD PTY");
    }
    // SAFETY: openpty returned two distinct, owned descriptors.
    let pair = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [master, slave] {
        // SAFETY: these are the live descriptors just allocated by openpty.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error()).context("protect PTY descriptor");
        }
    }
    Ok(pair)
}

fn resize(terminal: &File, rows: u16, cols: u16) -> Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: ioctl reads a winsize from the initialized buffer.
    if unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &size) } < 0 {
        return Err(io::Error::last_os_error()).context("resize container terminal");
    }
    Ok(())
}

struct TerminalMode(Option<libc::termios>);

impl TerminalMode {
    fn raw(enable: bool) -> Result<Self> {
        let mut old = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: isatty observes the process terminal, and tcgetattr
        // initializes old when it returns zero.
        if !enable || unsafe { libc::isatty(0) } != 1 {
            return Ok(Self(None));
        }
        if unsafe { libc::tcgetattr(0, old.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error()).context("read terminal attributes");
        }
        let old = unsafe { old.assume_init() };
        let mut raw = old;
        // SAFETY: raw is initialized. These calls mutate only local terminal settings.
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) } < 0 {
            return Err(io::Error::last_os_error()).context("set raw terminal mode");
        }
        Ok(Self(Some(old)))
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        if let Some(saved) = &self.0 {
            // SAFETY: saved was previously returned by tcgetattr for stdin.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, saved) };
        }
    }
}

fn local_size() -> Option<(u16, u16)> {
    let mut size = std::mem::MaybeUninit::<libc::winsize>::uninit();
    // SAFETY: ioctl initializes the buffer on success. Stdin may be a pipe.
    if unsafe { libc::ioctl(0, libc::TIOCGWINSZ, size.as_mut_ptr()) } < 0 {
        return None;
    }
    let size = unsafe { size.assume_init() };
    Some((size.ws_row, size.ws_col))
}

fn open_logs(directory: &Path) -> Result<(File, File)> {
    Ok((
        File::open(directory.join(STDOUT_LOG))?,
        File::open(directory.join(STDERR_LOG))?,
    ))
}

pub fn attach(root: &Path, id: &str) -> Result<i32> {
    let id = resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    let state = container_record(&directory, &id)?;
    let launch = require_launch(&state)?;
    ensure!(
        matches!(state.status, Status::Running | Status::Stopping),
        "container {id} is not running"
    );
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if state.darwin {
        return attach_darwin(root, &directory, &id, state.generation, launch.interactive);
    }
    follow(&directory, &id, launch, open_logs(&directory)?, None)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn darwin_generation_connection(
    directory: &Path,
    id: &str,
    generation: u64,
    stopping: bool,
) -> Result<UnixStream> {
    let _action = action_lock(directory)?;
    let state = container_record(directory, id)?;
    ensure!(
        state.generation == generation
            && (state.status == Status::Running || stopping && state.status == Status::Stopping),
        "container {id} generation {generation} is no longer running"
    );
    open_control(directory, true, |path| UnixStream::connect(path))
        .context("connect to selected Darwin container supervisor")
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
struct DarwinWatch {
    socket: UnixStream,
    reply: Vec<u8>,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl DarwinWatch {
    fn start(mut socket: UnixStream) -> Result<Self> {
        socket.set_write_timeout(Some(Duration::from_secs(2)))?;
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        serde_json::to_writer(&mut socket, &Request::Watch)?;
        socket.write_all(b"\n")?;
        let mut ack = [0];
        socket
            .read_exact(&mut ack)
            .context("watch selected Darwin container supervisor")?;
        ensure!(
            ack == *b"W",
            "Darwin container supervisor rejected the watch"
        );
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            reply: Vec::new(),
        })
    }

    fn poll(&mut self) -> Result<Option<i32>> {
        let mut bytes = [0; 64];
        match self.socket.read(&mut bytes) {
            Ok(0) => bail!("selected Darwin container supervisor disconnected"),
            Ok(count) => self.reply.extend_from_slice(&bytes[..count]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        ensure!(self.reply.len() <= 64, "invalid Darwin watch response");
        if self.reply.ends_with(b"\n") {
            Ok(Some(
                control_reply(std::str::from_utf8(&self.reply)?)?.parse()?,
            ))
        } else {
            Ok(None)
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn attach_darwin(
    root: &Path,
    directory: &Path,
    id: &str,
    generation: u64,
    interactive: bool,
) -> Result<i32> {
    let signals = host::Signals::install()?;
    let socket = darwin_generation_connection(directory, id, generation, true)?;
    let mut watch = DarwinWatch::start(socket)?;
    let mut logs = streams::log_reader(
        root,
        id,
        streams::LogMode::AttachGeneration {
            generation,
            history: true,
        },
    )?;
    if interactive {
        relay_darwin_input(directory.to_owned(), id.to_owned(), generation);
    }

    let mut completion = None;
    loop {
        if signals.pending() {
            return Ok(130);
        }
        if completion.is_none() {
            completion = watch.poll().transpose();
        }
        match logs.poll()? {
            streams::LogPoll::Chunk(chunk) => {
                if chunk.stderr {
                    let mut output = io::stderr().lock();
                    output.write_all(&chunk.data)?;
                    output.flush()?;
                } else {
                    let mut output = io::stdout().lock();
                    output.write_all(&chunk.data)?;
                    output.flush()?;
                }
            }
            streams::LogPoll::Pending | streams::LogPoll::End => {
                if let Some(status) = completion {
                    await_darwin_stop(
                        directory,
                        id,
                        generation,
                        Instant::now() + DARWIN_STOP_TIMEOUT,
                    )?;
                    return status.or_else(|error| {
                        let state = container_record(directory, id)?;
                        (state.generation == generation)
                            .then_some(state.exit_code)
                            .flatten()
                            .ok_or(error)
                    });
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn relay_darwin_input(directory: PathBuf, id: String, generation: u64) {
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut bytes = [0; 1024];
        loop {
            let count = match input.read(&mut bytes) {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            loop {
                let request = if count == 0 {
                    Request::Eof
                } else {
                    Request::Input(bytes[..count].to_vec())
                };
                match darwin_generation_connection(&directory, &id, generation, false).and_then(
                    |stream| request_on_stream(stream, request, Some(Duration::from_secs(2))),
                ) {
                    Ok(_) => break,
                    Err(error) if error.is::<InputQueueFull>() => {
                        thread::sleep(Duration::from_millis(20))
                    }
                    Err(_) => return,
                }
            }
            if count == 0 {
                return;
            }
        }
    });
}

fn follow(
    directory: &Path,
    id: &str,
    launch: &Launch,
    logs: (File, File),
    supervisor: Option<BufReader<ChildStdout>>,
) -> Result<i32> {
    let (mut stdout, mut stderr) = logs;
    let signals = host::Signals::install()?;
    let _terminal = TerminalMode::raw(launch.tty)?;
    let (detach, detached) = mpsc::channel();
    if launch.interactive {
        let directory = directory.to_owned();
        let tty = launch.tty;
        thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut input = [0; 1024];
            let mut prefix = false;
            loop {
                let count = match stdin.read(&mut input) {
                    Ok(0) => {
                        if !tty {
                            let _ = request(&directory, Request::Eof, Some(Duration::from_secs(1)));
                        }
                        break;
                    }
                    Ok(count) => count,
                    Err(_) => break,
                };
                let mut buffer = Vec::with_capacity(count);
                for &byte in &input[..count] {
                    if tty && prefix {
                        prefix = false;
                        if byte == 17 {
                            if !buffer.is_empty() {
                                let _ = request(
                                    &directory,
                                    Request::Input(buffer),
                                    Some(Duration::from_secs(1)),
                                );
                            }
                            let _ = detach.send(());
                            return;
                        }
                        buffer.push(16);
                    }
                    if tty && byte == 16 {
                        prefix = true;
                    } else {
                        buffer.push(byte);
                    }
                }
                if !buffer.is_empty()
                    && request(
                        &directory,
                        Request::Input(buffer),
                        Some(Duration::from_secs(1)),
                    )
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    let wait_dir = directory.to_owned();
    let (result, completed) = mpsc::channel();
    thread::spawn(move || {
        let result_value = if let Some(mut supervisor) = supervisor {
            let mut line = String::new();
            supervisor
                .read_line(&mut line)
                .map_err(anyhow::Error::from)
                .and_then(|_| {
                    line.strip_prefix("exit ")
                        .context("container supervisor exited without status")
                })
                .and_then(|code| Ok(code.trim().parse()?))
        } else {
            request(&wait_dir, Request::Wait, None).and_then(|code| Ok(code.parse::<i32>()?))
        };
        let _ = result.send(result_value);
    });
    let mut previous_size = None;
    loop {
        io::copy(&mut stdout, &mut io::stdout().lock())?;
        io::copy(&mut stderr, &mut io::stderr().lock())?;
        if detached.try_recv().is_ok() {
            return Ok(0);
        }
        if signals.pending() {
            return Ok(130);
        }
        if let Ok(result) = completed.try_recv() {
            io::copy(&mut stdout, &mut io::stdout().lock())?;
            io::copy(&mut stderr, &mut io::stderr().lock())?;
            let status = result.or_else(|error| {
                container_record(directory, id)
                    .ok()
                    .and_then(|state| state.exit_code)
                    .ok_or(error)
            })?;
            await_owner_release(directory, id)?;
            return Ok(status);
        }
        if launch.tty {
            let current_size = local_size();
            if current_size != previous_size
                && let Some((rows, cols)) = current_size
            {
                let _ = request(
                    directory,
                    Request::Resize { rows, cols },
                    Some(Duration::from_secs(1)),
                );
            }
            previous_size = current_size;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn spawn_exec(
    root: &Path,
    id: &str,
    command: &[String],
    env: &[String],
    workdir: Option<&str>,
    user: Option<&str>,
) -> Result<Child> {
    let id = resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    let _action = action_lock(&directory)?;
    let state = container_record(&directory, &id)?;
    ensure!(
        state.status == Status::Running,
        "container {id} is not running"
    );
    let launch = require_launch(&state)?;
    let mut environment = BTreeMap::new();
    for entry in &launch.env {
        let (key, value) = entry
            .split_once('=')
            .context("invalid saved environment entry")?;
        environment.insert(key, value);
    }
    for entry in env {
        if let Some((key, value)) = entry.split_once('=') {
            environment.insert(key, value);
        } else {
            environment.remove(entry.as_str());
        }
    }
    let env: Vec<_> = environment
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    let workdir = workdir.unwrap_or(&launch.workdir);
    let user = user.unwrap_or(&launch.user);
    validate_payload(&PayloadSpec {
        command,
        env: &env,
        workdir,
        user,
        mounts: &[],
        interactive: false,
        tty: false,
    })?;
    let jid = host::jail_id(&state.jail_name(), &directory.join("rootfs"), &state.token)?;
    launch::spawn(
        jid,
        command,
        &env,
        workdir,
        user,
        false,
        [Stdio::null(), Stdio::piped(), Stdio::piped()],
    )
}

pub fn exec(
    root: &Path,
    id: &str,
    command: &[String],
    interactive: bool,
    tty: bool,
) -> Result<i32> {
    exec_checked(root, id, command, interactive, tty, None)
}

pub(crate) fn exec_generation(
    root: &Path,
    id: &str,
    command: &[String],
    interactive: bool,
    tty: bool,
    generation: u64,
) -> Result<i32> {
    exec_checked(root, id, command, interactive, tty, Some(generation))
}

fn exec_checked(
    root: &Path,
    id: &str,
    command: &[String],
    interactive: bool,
    tty: bool,
    expected: Option<u64>,
) -> Result<i32> {
    let id = resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    let mut child;
    let mut terminal = None;
    {
        let _action = action_lock(&directory)?;
        let state = container_record(&directory, &id)?;
        ensure!(
            state.status == Status::Running,
            "container {id} is not running"
        );
        ensure!(
            expected.is_none_or(|generation| state.generation == generation),
            "container {id} restarted before exec"
        );
        let launch = require_launch(&state)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if state.darwin {
            let owner = optional_owner(&directory)?.context("container has no owner lock")?;
            ensure!(
                try_lock(owner)?.is_none(),
                "container {id} has no live supervisor"
            );
            let spec = PayloadSpec {
                command,
                env: &launch.env,
                workdir: &launch.workdir,
                user: &launch.user,
                mounts: &launch.mounts,
                interactive,
                tty,
            };
            validate_payload(&spec)?;
            let stdin = if interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            };
            let socket = open_control(&directory, true, |path| UnixStream::connect(path))
                .context("connect exec to selected Darwin container supervisor")?;
            let guard = darwin::begin_spawn(
                &directory,
                &directory.join("rootfs"),
                &spec,
                [stdin, Stdio::piped(), Stdio::piped()],
                Kind::Container,
                None,
            )?;
            drop(_action);
            return exec_darwin(guard, socket, &directory, &id, state.generation);
        }
        let jid = host::jail_id(&state.jail_name(), &directory.join("rootfs"), &state.token)?;
        let stdio = if tty {
            let (master, slave) = terminal_pair()?;
            if let Some((rows, cols)) = local_size() {
                resize(&master, rows, cols)?;
            }
            terminal = Some(master);
            [
                Stdio::from(slave.try_clone()?),
                Stdio::from(slave.try_clone()?),
                Stdio::from(slave),
            ]
        } else {
            [
                if interactive {
                    Stdio::inherit()
                } else {
                    Stdio::null()
                },
                Stdio::inherit(),
                Stdio::inherit(),
            ]
        };
        child = match launch::spawn(
            jid,
            command,
            &launch.env,
            &launch.workdir,
            &launch.user,
            tty,
            stdio,
        ) {
            Ok(child) => child,
            Err(error) => return report_launch_error(error),
        };
    }
    let _mode = TerminalMode::raw(tty)?;
    let output = if let Some(master) = terminal {
        let mut output = PtyReader(master.try_clone()?);
        if interactive {
            thread::spawn(move || {
                let _ = io::copy(&mut io::stdin().lock(), &mut &master);
            });
        }
        Some(thread::spawn(move || {
            io::copy(&mut output, &mut io::stdout().lock())
        }))
    } else {
        None
    };
    let status = child.wait()?;
    if let Some(output) = output {
        output
            .join()
            .map_err(|_| anyhow::anyhow!("exec terminal relay panicked"))??;
    }
    Ok(status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(125))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn exec_darwin(
    mut guard: darwin::Guard,
    socket: UnixStream,
    directory: &Path,
    id: &str,
    generation: u64,
) -> Result<i32> {
    // Keep host redirections outside the sandbox. Some runtimes inspect
    // their standard descriptors before executing any application code.
    if let Some(mut stdin) = guard.child.stdin.take() {
        thread::spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut stdin);
        });
    }
    let mut stdout = guard
        .child
        .stdout
        .take()
        .context("missing Darwin exec stdout")?;
    let mut stderr = guard
        .child
        .stderr
        .take()
        .context("missing Darwin exec stderr")?;
    let stdout = thread::spawn(move || {
        let mut sink = io::stdout().lock();
        io::copy(&mut stdout, &mut sink)?;
        sink.flush()
    });
    let stderr = thread::spawn(move || {
        let mut sink = io::stderr().lock();
        io::copy(&mut stderr, &mut sink)?;
        sink.flush()
    });
    let ready_deadline = Instant::now() + Duration::from_secs(15);
    let ensure_generation = || -> Result<()> {
        let record = container_record(directory, id)?;
        ensure!(
            record.generation == generation && record.status == Status::Running,
            "container {id} generation {generation} stopped during exec"
        );
        Ok(())
    };
    let result = (|| -> Result<i32> {
        let mut watch = DarwinWatch::start(socket)?;
        loop {
            ensure_generation()?;
            ensure!(
                watch
                    .poll()
                    .with_context(|| {
                        format!("container {id} generation {generation} stopped during exec")
                    })?
                    .is_none(),
                "container {id} generation {generation} stopped during exec"
            );
            if guard.poll_ready()? {
                if let Some(status) = guard.child.try_wait()? {
                    guard.ensure_drained()?;
                    ensure_generation()?;
                    return Ok(status
                        .code()
                        .or_else(|| status.signal().map(|signal| 128 + signal))
                        .unwrap_or(125));
                }
            } else {
                ensure!(
                    Instant::now() < ready_deadline,
                    "Darwin exec readiness deadline elapsed"
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    })();
    if let Err(error) = &result {
        let _ = guard.stop();
        guard
            .reap_for(DARWIN_STOP_TIMEOUT)
            .and_then(|_| guard.ensure_drained())
            .with_context(|| format!("could not drain exec after {error:#}"))?;
    }
    let status = result?;
    stdout
        .join()
        .map_err(|_| anyhow::anyhow!("Darwin exec stdout relay panicked"))??;
    stderr
        .join()
        .map_err(|_| anyhow::anyhow!("Darwin exec stderr relay panicked"))??;
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_view_suppresses_health_after_supervisor_loss() -> Result<()> {
        let store = tempfile::tempdir()?;
        let instance = Instance::new(store.path(), false, Kind::Container, Network::None)?;
        instance.with_resources(|state, _| {
            state.generation = 3;
            state.status = Status::Running;
            state.health = Some(HealthView {
                status: HealthStatus::Healthy,
                output: "ready".into(),
            });
            state.launch = Some(Launch {
                name: None,
                image: "sha256:example".into(),
                command: vec!["/bin/sh".into()],
                env: Vec::new(),
                workdir: "/".into(),
                user: String::new(),
                interactive: false,
                tty: false,
                mounts: Vec::new(),
                health: Some(HealthSpec {
                    command: vec!["/bin/true".into()],
                    interval: Duration::from_secs(1),
                    timeout: Duration::from_secs(1),
                    start_period: Duration::ZERO,
                    start_interval: Duration::from_secs(1),
                    retries: 1,
                }),
                metadata: LaunchMetadata {
                    owner: Some("fixture".into()),
                    ..LaunchMetadata::default()
                },
            });
            state.save(&instance.directory)
        })?;
        let live = project_container_views(store.path(), "fixture")?
            .pop()
            .unwrap();
        assert_eq!(live.health.unwrap().status, HealthStatus::Healthy);
        let id = instance.id.clone();
        let directory = instance.directory.clone();
        drop(instance);
        let stale = project_container_views(store.path(), "fixture")?
            .pop()
            .unwrap();
        assert_eq!(stale.generation, 3);
        assert_eq!(stale.state, Status::Interrupted);
        assert!(stale.health.is_none());
        assert_eq!(
            container_view(store.path(), &id)?.state,
            Status::Interrupted
        );
        assert_eq!(container_record(&directory, &id)?.status, Status::Running);
        Ok(())
    }

    #[test]
    fn stale_generation_cannot_signal_or_force_stop_its_replacement() -> Result<()> {
        let store = tempfile::tempdir()?;
        let instance = Instance::new(store.path(), false, Kind::Container, Network::None)?;
        instance.with_resources(|state, _| {
            state.generation = 2;
            state.status = Status::Running;
            state.save(&instance.directory)
        })?;
        assert!(!signal_generation(
            &instance.directory,
            &instance.id,
            1,
            libc::SIGTERM
        )?);
        stop_with_generation(store.path(), &instance.id, Some(1))?;
        stop_graceful_generation(store.path(), &instance.id, Duration::ZERO, 1)?;
        let state = container_record(&instance.directory, &instance.id)?;
        assert_eq!(state.generation, 2);
        assert_eq!(state.status, Status::Running);
        Ok(())
    }

    #[test]
    fn project_recovery_leaves_unlisted_containers_and_incomplete_builds_alone() -> Result<()> {
        let store = tempfile::tempdir()?;
        let interrupted = |owner: &str| -> Result<String> {
            let instance = Instance::new(store.path(), false, Kind::Container, Network::None)?;
            instance.with_resources(|state, _| {
                state.status = Status::Running;
                state.launch = Some(Launch {
                    name: None,
                    image: "sha256:example".into(),
                    command: vec!["/bin/sh".into()],
                    env: Vec::new(),
                    workdir: "/".into(),
                    user: "".into(),
                    interactive: false,
                    tty: false,
                    mounts: Vec::new(),
                    health: None,
                    metadata: LaunchMetadata {
                        owner: Some(owner.into()),
                        ..Default::default()
                    },
                });
                state.save(&instance.directory)
            })?;
            Ok(instance.id.clone())
        };
        let selected = interrupted("selected")?;
        let unlisted = interrupted("unlisted")?;
        let build = Instance::new(store.path(), true, Kind::Build, Network::None)?;
        let build_path = build.directory.clone();
        drop(build);
        recover_project(store.path(), "selected")?;
        assert_eq!(
            container_view(store.path(), &selected)?.state,
            Status::Interrupted
        );
        assert_eq!(
            container_view(store.path(), &unlisted)?.state,
            Status::Running
        );
        assert!(build_path.is_dir());
        Ok(())
    }

    #[test]
    fn created_launch_survives_recovery_and_keeps_named_volume() -> Result<()> {
        let store = tempfile::tempdir()?;
        let store = store.path().canonicalize()?;
        let spec = Launch {
            name: Some("api".into()),
            image: "sha256:example".into(),
            command: vec!["/bin/sh".into()],
            env: Vec::new(),
            workdir: "/".into(),
            user: "".into(),
            interactive: false,
            tty: false,
            mounts: vec![MountSpec::parse_volume("data:/data:rw")?],
            health: None,
            metadata: LaunchMetadata::default(),
        };
        let id = create(&store, false, Network::None, spec.clone(), |_| Ok(()))?;
        assert!(create(&store, false, Network::None, spec, |_| Ok(())).is_err());
        recover(&store)?;
        assert_eq!(inspect(&store, "api")?["id"], id);
        assert_eq!(inspect(&store, "api")?["state"], "created");
        assert_eq!(
            ps(&store, true, Some("api"), Some("created"))?
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(volume_rm(&store, "data").is_err());
        let data = volume_inspect(&store, "data")?["mountpoint"]
            .as_str()
            .unwrap()
            .to_owned();
        fs::write(Path::new(&data).join("persist.txt"), "persistent")?;
        remove(&store, "api")?;
        assert_eq!(
            fs::read_to_string(Path::new(&data).join("persist.txt"))?,
            "persistent"
        );
        volume_rm(&store, "data")?;
        assert!(volume_inspect(&store, "data").is_err());
        Ok(())
    }

    #[test]
    fn wait_does_not_return_before_finished_owner_releases_lock() -> Result<()> {
        let store = tempfile::tempdir()?;
        let store = store.path().canonicalize()?;
        let instance = Instance::new(&store, false, Kind::Container, Network::None)?;
        let id = instance.id.clone();
        instance.with_resources(|state, _| {
            state.status = Status::Exited;
            state.exit_code = Some(7);
            state.save(&instance.directory)
        })?;
        let (tx, rx) = mpsc::channel();
        let waiter = {
            let store = store.clone();
            let id = id.clone();
            thread::spawn(move || {
                let _ = tx.send(wait(&store, &id));
            })
        };
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        drop(instance);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))??, 7);
        waiter
            .join()
            .map_err(|_| anyhow::anyhow!("wait thread panicked"))?;
        remove(&store, &id)
    }

    #[test]
    fn recovery_reaps_a_disposable_creation_after_owner_is_lost() -> Result<()> {
        let store = tempfile::tempdir()?;
        let store = store.path().canonicalize()?;
        let spec = Launch {
            name: None,
            image: "sha256:example".into(),
            command: vec!["/bin/sh".into()],
            env: Vec::new(),
            workdir: "/".into(),
            user: "".into(),
            interactive: false,
            tty: false,
            mounts: Vec::new(),
            health: None,
            metadata: LaunchMetadata::default(),
        };
        let prepared = prepare_run(&store, true, Network::None, spec, |_| Ok(()))?;
        let id = prepared.id().to_owned();
        let supervisor = prepared.instance._owner.try_clone()?;
        recover(&store)?;
        assert_eq!(inspect(&store, &id)?["state"], "created");
        drop(prepared);
        let (instance, _) = open_instance(&store, &id, Some(supervisor))?;
        recover(&store)?;
        assert_eq!(inspect(&store, &id)?["state"], "created");
        drop(instance);
        recover(&store)?;
        assert!(inspect(&store, &id).is_err());
        Ok(())
    }
}
