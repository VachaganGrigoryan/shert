use crate::image::ImagePlatform;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Child,
    thread,
    time::{Duration, Instant},
};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) mod darwin;
pub(crate) mod doctor;
mod freebsd;
mod health;
mod host;
mod lifecycle;
mod managed;
mod network;
mod relay;
mod streams;
mod volume;

use freebsd::{ensure_safe_to_erase, launch, prepare, restore_dns};

pub use health::{HealthSpec, HealthStatus, HealthView, health_probe};
pub use launch::jail_launch;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use lifecycle::await_darwin_generation;
pub(crate) use lifecycle::prepare_run_for_platform;
pub(crate) use lifecycle::project_container_views;
pub use lifecycle::{
    ContainerView, Launch, LaunchMetadata, PreparedContainer, attach, container_view,
    container_views, create, exec, kill, ps, restart, spawn_exec, start, stop_graceful, supervise,
    validate_launch, wait,
};
pub(crate) use lifecycle::{exec_generation, start_generation, stop_graceful_generation};
pub use managed::{
    NetworkInfo, network_create, network_create_with, network_info, network_infos, network_inspect,
    network_ls, network_rm, network_rm_owned, network_selection,
};
pub use network::Network;
pub use streams::{LogMode, LogPoll, LogReader, event_cursor, events_after, log_reader};
pub use volume::{
    MountSpec, VolumeInfo, validate_mounts, volume_create, volume_create_with, volume_info,
    volume_infos, volume_inspect, volume_ls, volume_rm, volume_rm_owned,
};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResourceMetadata {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

pub(crate) fn darwin_port(spec: &str) -> Result<u16> {
    let spec = spec.strip_suffix("/tcp").unwrap_or(spec);
    let mut fields = spec.split(':');
    ensure!(
        fields.next() == Some("127.0.0.1"),
        "Darwin requires an explicit 127.0.0.1 port binding"
    );
    let host: u16 = fields.next().context("missing Darwin host port")?.parse()?;
    let target: u16 = fields
        .next()
        .context("missing Darwin target port")?
        .parse()?;
    ensure!(
        fields.next().is_none() && host != 0 && target != 0,
        "invalid Darwin TCP port binding"
    );
    Ok(host)
}

pub fn mount_source_active(source: &Path) -> Result<bool> {
    Ok(host::mounts_in(Path::new("/"))?
        .iter()
        .any(|mount| mount.source == source))
}

const OWNER: &str = "owner.lock";
const ACTION: &str = "action.lock";
const RECORD: &str = "state.json";
const STDOUT_LOG: &str = "stdout.log";
const STDERR_LOG: &str = "stderr.log";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Build,
    Container,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Created,
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
    Interrupted,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Devfs {
    #[default]
    Clear,
    Pending,
    Mounted([i32; 2]),
}

/// Host side of the jail's epair. `Pending` is journaled before creation,
/// when only the ownership description identifies the interface.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Epair {
    #[default]
    Clear,
    Pending,
    Created(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    id: String,
    token: String,
    kind: Kind,
    status: Status,
    exit_code: Option<i32>,
    auto_remove: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    darwin: bool,
    jail_pending: bool,
    devfs: Devfs,
    /// Requested `--network bridge`, for inspect.
    #[serde(default)]
    bridge: bool,
    #[serde(default)]
    epair: Epair,
    /// Reserved bridge address; other instances skip it while it is set.
    #[serde(default)]
    address: Option<Ipv4Addr>,
    /// Pending restore of the image's /etc/resolv.conf.
    #[serde(default)]
    dns: Option<network::Saved>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launch: Option<Launch>,
    #[serde(default)]
    requested_network: Network,
    #[serde(default)]
    network_lease_pending: bool,
    #[serde(default)]
    mounts: Vec<volume::Mounted>,
    #[serde(default)]
    temporary_dev: bool,
    #[serde(default)]
    dev_parent_mtime: Option<(i64, i64)>,
    #[serde(default)]
    created: Option<u64>,
    #[serde(default)]
    started: Option<u64>,
    #[serde(default)]
    finished: Option<u64>,
    #[serde(default)]
    generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health: Option<HealthView>,
}

impl Record {
    fn read(directory: &Path, id: &str) -> Result<Self> {
        let state: Self = serde_json::from_reader(File::open(directory.join(RECORD))?)
            .context("invalid Shert runtime record")?;
        ensure!(
            state.id == id && valid_id(&state.token),
            "invalid runtime ownership"
        );
        Ok(state)
    }

    fn save(&self, directory: &Path) -> Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(temporary.as_file_mut(), self)?;
        temporary.as_file().sync_all()?;
        temporary.persist(directory.join(RECORD))?;
        File::open(directory)?.sync_all()?;
        Ok(())
    }

    fn disposable(&self) -> bool {
        self.kind == Kind::Build || self.auto_remove
    }

    fn jail_name(&self) -> String {
        format!("shert-{}", self.id)
    }

    fn network_clear(&self) -> bool {
        matches!(self.epair, Epair::Clear)
            && self.address.is_none()
            && self.dns.is_none()
            && !self.network_lease_pending
    }
}

pub struct Instance {
    pub id: String,
    pub rootfs: PathBuf,
    directory: PathBuf,
    network: Network,
    darwin: bool,
    _owner: File,
}

impl Instance {
    fn store(&self) -> Option<&Path> {
        self.directory.parent().and_then(Path::parent)
    }

    #[cfg(test)]
    pub fn new(root: &Path, removable: bool, kind: Kind, network: Network) -> Result<Self> {
        Self::new_for_platform(
            root,
            removable,
            kind,
            network,
            ImagePlatform::freebsd_host()?,
        )
    }

    pub(crate) fn new_for_platform(
        root: &Path,
        removable: bool,
        kind: Kind,
        network: Network,
        platform: ImagePlatform,
    ) -> Result<Self> {
        let darwin = platform == ImagePlatform::DarwinArm64;
        ensure!(
            !darwin || network == Network::None,
            "Darwin requires --network none"
        );
        let instances = instances_directory(root)?;
        let _registration = registration_lock(&instances)?;
        let id = random_id()?;
        let directory = instances.join(&id);
        create_private(&directory)?;
        let owner = open_lock(&directory.join(OWNER), true)?;
        owner.lock()?;
        open_lock(&directory.join(ACTION), true)?;
        for name in [STDOUT_LOG, STDERR_LOG] {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(directory.join(name))?;
        }
        let rootfs = directory.join("rootfs");
        fs::create_dir(&rootfs)?;
        Record {
            id: id.clone(),
            token: random_id()?,
            kind,
            status: Status::Created,
            exit_code: None,
            auto_remove: removable,
            darwin,
            jail_pending: false,
            devfs: Devfs::Clear,
            bridge: !matches!(network, Network::None),
            epair: Epair::Clear,
            address: None,
            dns: None,
            launch: None,
            network_lease_pending: false,
            requested_network: network.clone(),
            mounts: Vec::new(),
            temporary_dev: false,
            dev_parent_mtime: None,
            created: Some(streams::now()),
            started: None,
            finished: None,
            generation: 0,
            health: None,
        }
        .save(&directory)?;
        File::open(&instances)?.sync_all()?;
        Ok(Self {
            id,
            rootfs,
            directory,
            network,
            darwin,
            _owner: owner,
        })
    }

    pub fn execute_build(
        &self,
        command: &[String],
        env: &[String],
        workdir: &str,
        user: &str,
        mounts: &[MountSpec],
    ) -> Result<i32> {
        let spec = lifecycle::PayloadSpec {
            command,
            env,
            workdir,
            user,
            mounts,
            interactive: false,
            tty: false,
        };
        lifecycle::execute_instance(self, spec, true, false)
    }

    fn with_resources<T>(&self, apply: impl FnOnce(&mut Record, &File) -> Result<T>) -> Result<T> {
        let action = action_lock(&self.directory)?;
        let mut state = Record::read(&self.directory, &self.id)?;
        apply(&mut state, &action)
    }

    /// Put back the image's `/etc/resolv.conf` after `--network bridge`.
    ///
    /// The build path must call this before diffing the rootfs
    /// (`image::prepare_commit`). Every `execute` already restores it during
    /// cleanup, so this is an idempotent guard; `finish` also restores it.
    pub fn restore_dns(&self) -> Result<()> {
        if self.darwin {
            return Ok(());
        }
        self.with_resources(|state, _| {
            ensure!(!state.jail_pending, "instance jail is still active");
            restore_dns(&self.directory, &self.rootfs, state)
        })
    }

    pub fn finish(self, status: Option<i32>) -> Result<()> {
        self.with_resources(|state, action| {
            cleanup(&self.directory, &self.rootfs, action, state)?;
            if state.kind == Kind::Build {
                return erase(&self.directory, &self.id);
            }
            let first_exit = state.finished.is_none();
            state.status = if status.is_some() {
                Status::Exited
            } else {
                Status::Failed
            };
            state.exit_code = status;
            if first_exit {
                state.finished = Some(streams::now());
            }
            state.save(&self.directory)?;
            if first_exit && let Some(root) = self.store() {
                streams::record_event(root, state, "die");
            }
            if state.disposable() {
                erase(&self.directory, &self.id)?;
                if let Some(root) = self.store() {
                    streams::record_event(root, state, "destroy");
                }
            }
            Ok(())
        })
    }
}

fn cleanup(directory: &Path, rootfs: &Path, action: &File, state: &mut Record) -> Result<()> {
    if state.darwin {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        return darwin::ensure_drained(directory);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        bail!("Darwin runtime belongs on Apple Silicon macOS");
    }
    freebsd::cleanup(directory, rootfs, action, state)
}

pub fn recover(root: &Path) -> Result<()> {
    recover_matching(root, None)
}

pub(crate) fn recover_project(root: &Path, project: &str) -> Result<()> {
    recover_matching(root, Some(project))
}

fn recover_matching(root: &Path, project: Option<&str>) -> Result<()> {
    let instances = instances_directory(root)?;
    let paths = {
        let _registration = registration_lock(&instances)?;
        fs::read_dir(&instances)?.collect::<io::Result<Vec<_>>>()?
    };
    for entry in paths {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let directory = entry.path();
        let recovered = if project.is_none() && name.strip_prefix(".removed-").is_some_and(valid_id)
        {
            recover_removed(&directory)
        } else if valid_id(name) {
            recover_instance(&directory, name, project)
        } else {
            continue;
        };
        if let Err(error) = recovered {
            eprintln!("shert: recovery of instance {name} pending: {error:#}");
        }
    }
    Ok(())
}

fn recover_instance(directory: &Path, id: &str, project: Option<&str>) -> Result<()> {
    if let Err(error) = check_private(directory) {
        if is_missing(&error) {
            return Ok(());
        }
        return Err(error);
    }
    let Some(owner) = optional_owner(directory)? else {
        if project.is_some() || !directory.try_exists()? {
            return Ok(());
        }
        ensure!(
            !directory.join(RECORD).try_exists()?,
            "missing runtime owner lock"
        );
        return erase(directory, id);
    };
    let Some(_owner) = try_lock(owner)? else {
        return Ok(());
    };
    let action = match action_lock(directory) {
        Ok(action) => action,
        Err(error) if is_missing(&error) && !directory.join(RECORD).try_exists()? => {
            // Registration is finished. No host resource can be created
            // before the initial record is durable.
            return if project.is_none() {
                erase(directory, id)
            } else {
                Ok(())
            };
        }
        Err(error) => return Err(error),
    };
    let mut state = match Record::read(directory, id) {
        Ok(state) => state,
        Err(error) if is_missing(&error) => {
            return if project.is_none() {
                erase(directory, id)
            } else {
                Ok(())
            };
        }
        Err(error) => return Err(error),
    };
    if let Some(project) = project
        && (state.kind != Kind::Container
            || state
                .launch
                .as_ref()
                .and_then(|launch| launch.metadata.owner.as_deref())
                != Some(project))
    {
        return Ok(());
    }
    let resources_clear = !state.jail_pending
        && matches!(state.devfs, Devfs::Clear)
        && state.network_clear()
        && state.mounts.is_empty()
        && !state.temporary_dev;
    let resources_clear = resources_clear && (!state.darwin || darwin_resources_clear(directory));
    // M4 timestamps the initial record before unpack. Legacy containers can
    // have retained history without a launch record or a creation timestamp.
    let incomplete =
        state.created.is_some() && state.status == Status::Created && state.launch.is_none();
    if resources_clear
        && !state.disposable()
        && ((state.status == Status::Created && state.launch.is_some())
            || matches!(
                state.status,
                Status::Exited | Status::Failed | Status::Interrupted
            ))
    {
        return Ok(());
    }
    cleanup(directory, &directory.join("rootfs"), &action, &mut state)?;
    if state.disposable() || incomplete {
        erase(directory, id)?;
        if let Some(root) = directory.parent().and_then(Path::parent) {
            streams::record_event(root, &state, "destroy");
        }
        Ok(())
    } else {
        state.status = Status::Interrupted;
        state.exit_code = None;
        state.finished = Some(streams::now());
        state.save(directory)?;
        if let Some(root) = directory.parent().and_then(Path::parent) {
            streams::record_event(root, &state, "die");
        }
        Ok(())
    }
}

pub fn inspect(root: &Path, id: &str) -> Result<serde_json::Value> {
    let id = lifecycle::resolve_id(root, id)?;
    let id = id.as_str();
    let directory = container_directory(root, id)?;
    let state = container_record(&directory, id)?;
    Ok(serde_json::json!({
        "id": state.id,
        "kind": state.kind,
        "state": state.status,
        "exit_code": state.exit_code,
        "auto_remove": state.auto_remove,
        "network": match &state.requested_network {
            Network::Managed { name, .. } => name.as_str(),
            _ if state.bridge => "bridge",
            _ => "none",
        },
        "name": state.launch.as_ref().and_then(|spec| spec.name.as_deref()),
        "image": state.launch.as_ref().map(|spec| spec.image.as_str()),
    }))
}

pub fn logs(root: &Path, id: &str) -> Result<()> {
    let id = lifecycle::resolve_id(root, id)?;
    let id = id.as_str();
    let directory = container_directory(root, id)?;
    container_record(&directory, id)?;
    let stdout = File::open(directory.join(STDOUT_LOG))?;
    let stderr = File::open(directory.join(STDERR_LOG))?;
    let stdout_size = stdout.metadata()?.len();
    let stderr_size = stderr.metadata()?.len();
    io::copy(&mut stdout.take(stdout_size), &mut io::stdout().lock())?;
    io::copy(&mut stderr.take(stderr_size), &mut io::stderr().lock())?;
    Ok(())
}

pub fn stop(root: &Path, id: &str) -> Result<()> {
    stop_with_generation(root, id, None)
}

fn stop_with_generation(root: &Path, id: &str, generation: Option<u64>) -> Result<()> {
    let id = lifecycle::resolve_id(root, id)?;
    let id = id.as_str();
    let directory = container_directory(root, id)?;
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let deadline = Instant::now() + lifecycle::DARWIN_STOP_TIMEOUT;
        let observed = container_record(&directory, id)?;
        if observed.darwin {
            return lifecycle::stop_darwin(
                &directory,
                id,
                generation.unwrap_or(observed.generation),
                deadline,
            );
        }
    }
    let action = action_lock(&directory)?;
    let mut state = container_record(&directory, id)?;
    if generation.is_some_and(|expected| expected != state.generation) {
        return Ok(());
    }
    match state.status {
        Status::Running | Status::Stopping => {
            state.status = Status::Stopping;
            state.save(&directory)?;
            cleanup(&directory, &directory.join("rootfs"), &action, &mut state)?;
        }
        Status::Starting => bail!("container {id} is still starting"),
        Status::Created => return Ok(()),
        _ => {}
    }
    // The supervisor needs the action lock to publish the final status.
    // Release it before waiting for the owner lock so removal can follow.
    drop(action);
    lifecycle::await_owner_release_for(&directory, id, generation)
}

fn darwin_resources_clear(directory: &Path) -> bool {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return darwin::ensure_drained(directory).is_ok();
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        let _ = directory;
        false
    }
}

pub fn remove(root: &Path, id: &str) -> Result<()> {
    remove_with(root, id, None)
}

pub fn owner_released(root: &Path, id: &str) -> Result<bool> {
    let id = lifecycle::resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    let owner = open_lock(&directory.join(OWNER), false)?;
    Ok(try_lock(owner)?.is_some())
}

pub fn remove_owned(root: &Path, id: &str, owner: &str) -> Result<()> {
    remove_with(root, id, Some(owner))
}

fn remove_with(root: &Path, id: &str, expected_owner: Option<&str>) -> Result<()> {
    let id = lifecycle::resolve_id(root, id)?;
    let id = id.as_str();
    let directory = container_directory(root, id)?;
    let owner = open_lock(&directory.join(OWNER), false)?;
    let Some(_owner) = try_lock(owner)? else {
        bail!("container {id} is active")
    };
    let action = action_lock(&directory)?;
    let mut state = container_record(&directory, id)?;
    if let Some(owner) = expected_owner {
        ensure!(
            state
                .launch
                .as_ref()
                .and_then(|launch| launch.metadata.owner.as_deref())
                == Some(owner),
            "container {id} belongs to another owner"
        );
    }
    cleanup(&directory, &directory.join("rootfs"), &action, &mut state)?;
    erase(&directory, id)?;
    streams::record_event(root, &state, "destroy");
    Ok(())
}

pub(super) fn network_referenced(root: &Path, name: &str) -> Result<bool> {
    let instances = instances_directory(root)?;
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename.to_str().filter(|name| valid_id(name)) else {
            continue;
        };
        let state = match Record::read(&entry.path(), id) {
            Ok(state) => state,
            Err(err) if is_missing(&err) => continue,
            Err(err) => return Err(err),
        };
        if matches!(&state.requested_network, Network::Managed { name: value, .. } if value == name)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn lock_file(path: &Path) -> Result<File> {
    let lock = open_lock(path, true)?;
    lock.lock()?;
    Ok(lock)
}

fn wait_for_payload(
    child: &mut Child,
    signals: &host::Signals,
    instance: &Instance,
    mut handle: impl FnMut(&mut Child, bool) -> Result<()>,
) -> Result<i32> {
    use std::os::unix::process::ExitStatusExt;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status
                .code()
                .or_else(|| status.signal().map(|n| 128 + n))
                .unwrap_or(125));
        }
        if signals.pending() {
            handle(child, true)?;
            let cleanup_result = instance.with_resources(|state, action| {
                cleanup(&instance.directory, &instance.rootfs, action, state)
            });
            if cleanup_result.is_err() {
                let _ = child.kill();
            }
            let status = child.wait()?;
            cleanup_result?;
            return Ok(status
                .code()
                .or_else(|| status.signal().map(|n| 128 + n))
                .unwrap_or(125));
        }
        handle(child, false)?;
        thread::sleep(Duration::from_millis(20));
    }
}

fn copy_output(
    mut pipe: impl Read,
    mut log: File,
    mut output: impl Write,
    mut record: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut bytes = [0; 16 * 1024];
    let mut copy_error = None;
    let mut forward = true;
    loop {
        let count = pipe.read(&mut bytes)?;
        if count == 0 {
            return match copy_error {
                Some(error) => Err(error),
                None => Ok(()),
            };
        }
        if copy_error.is_none() {
            copy_error = log
                .write_all(&bytes[..count])
                .and_then(|()| record(&bytes[..count]))
                .err();
        }
        if forward {
            forward = output
                .write_all(&bytes[..count])
                .and_then(|()| output.flush())
                .is_ok();
        }
    }
}

fn append_log(directory: &Path, name: &str) -> Result<File> {
    Ok(OpenOptions::new().append(true).open(directory.join(name))?)
}

fn container_directory(root: &Path, id: &str) -> Result<PathBuf> {
    ensure!(valid_id(id), "invalid container ID");
    let directory = instances_directory(root)?.join(id);
    check_private(&directory).with_context(|| format!("unknown container {id}"))?;
    Ok(directory)
}

fn container_record(directory: &Path, id: &str) -> Result<Record> {
    let state = Record::read(directory, id)?;
    ensure!(state.kind == Kind::Container, "unknown container {id}");
    Ok(state)
}

fn instances_directory(root: &Path) -> Result<PathBuf> {
    let root = root.canonicalize()?;
    let directory = root.join("instances");
    match create_private(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    check_private(&directory)?;
    Ok(directory)
}

fn check_private(directory: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    // SAFETY: geteuid does not dereference memory or change process state.
    let euid = unsafe { libc::geteuid() };
    ensure!(
        metadata.is_dir() && metadata.uid() == euid && metadata.mode() & 0o077 == 0,
        "runtime directory is not private: {}",
        directory.display()
    );
    Ok(())
}

fn create_private(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

fn registration_lock(instances: &Path) -> Result<File> {
    let lock = open_lock(&instances.join("registration.lock"), true)?;
    lock.lock()?;
    Ok(lock)
}

fn action_lock(directory: &Path) -> Result<File> {
    let lock = open_lock(&directory.join(ACTION), false)?;
    lock.lock()?;
    Ok(lock)
}

fn open_lock(path: &Path, create: bool) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

fn optional_owner(directory: &Path) -> Result<Option<File>> {
    match open_lock(&directory.join(OWNER), false) {
        Ok(owner) => Ok(Some(owner)),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn try_lock(file: File) -> Result<Option<File>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn erase(directory: &Path, id: &str) -> Result<()> {
    let parent = directory.parent().context("invalid runtime directory")?;
    let _registration = registration_lock(parent)?;
    if !directory.try_exists()? {
        return Ok(());
    }
    ensure_safe_to_erase(directory)?;
    host::clear_flags(directory)?;
    let tombstone = parent.join(format!(".removed-{id}"));
    fs::rename(directory, &tombstone)?;
    File::open(parent)?.sync_all()?;
    fs::remove_dir_all(&tombstone)?;
    Ok(())
}

fn recover_removed(directory: &Path) -> Result<()> {
    let parent = directory.parent().context("invalid runtime directory")?;
    let _registration = registration_lock(parent)?;
    let Some(owner) = optional_owner(directory)? else {
        // A prior remove_dir_all may already have removed the owner file.
        if !directory.try_exists()? {
            return Ok(());
        }
        return erase_tombstone(directory);
    };
    let Some(_owner) = try_lock(owner)? else {
        return Ok(());
    };
    erase_tombstone(directory)
}

fn erase_tombstone(directory: &Path) -> Result<()> {
    ensure_safe_to_erase(directory)?;
    Ok(fs::remove_dir_all(directory)?)
}

fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn random_id() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_skips_owner_and_recovers_interruption() -> Result<()> {
        let store = tempfile::tempdir()?;
        let live = Instance::new(store.path(), false, Kind::Container, Network::None)?;
        let lost = Instance::new(store.path(), false, Kind::Container, Network::None)?;
        let lost_id = lost.id.clone();
        drop(lost);
        let legacy = Instance::new(store.path(), false, Kind::Container, Network::None)?;
        let legacy_id = legacy.id.clone();
        legacy.with_resources(|state, _| {
            state.created = None;
            state.save(&legacy.directory)
        })?;
        drop(legacy);

        recover(store.path())?;
        assert_eq!(inspect(store.path(), &live.id)?["state"], "created");
        assert_eq!(inspect(store.path(), &legacy_id)?["state"], "interrupted");
        assert!(remove(store.path(), &live.id).is_err());
        remove(store.path(), &legacy_id)?;
        assert!(inspect(store.path(), &lost_id).is_err());

        let live_id = live.id.clone();
        live.finish(Some(3))?;
        assert_eq!(inspect(store.path(), &live_id)?["exit_code"], 3);
        remove(store.path(), &live_id)
    }

    #[test]
    fn disposable_instances_and_tombstones_are_removed() -> Result<()> {
        let store = tempfile::tempdir()?;
        let build = Instance::new(store.path(), true, Kind::Build, Network::None)?;
        let path = build.directory.clone();
        drop(build);
        // A concurrently spawned native test helper may hold inherited
        // CLOEXEC descriptors until its exec completes.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            recover(store.path())?;
            if !path.try_exists()? {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "abandoned build was not recovered"
            );
            thread::sleep(Duration::from_millis(20));
        }

        let temporary = Instance::new(store.path(), true, Kind::Container, Network::None)?;
        let id = temporary.id.clone();
        temporary.finish(None)?;
        assert!(inspect(store.path(), &id).is_err());
        Ok(())
    }

    #[test]
    fn unrecoverable_record_does_not_block_other_instances() -> Result<()> {
        let store = tempfile::tempdir()?;
        let malformed = Instance::new(store.path(), true, Kind::Build, Network::None)?;
        let corrupt = malformed.directory.join(RECORD);
        fs::write(&corrupt, b"not a runtime record")?;
        drop(malformed);
        let abandoned = Instance::new(store.path(), true, Kind::Build, Network::None)?;
        let abandoned_path = abandoned.directory.clone();
        drop(abandoned);

        recover(store.path())?;
        assert!(corrupt.try_exists()?);
        assert!(!abandoned_path.try_exists()?);
        Ok(())
    }

    #[test]
    fn id_must_be_canonical() {
        assert!(!valid_id("../00000000000000000000000000000"));
        assert!(!valid_id("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"));
        assert!(valid_id("ab0123456789abcdef0123456789abcd"));
    }
}
