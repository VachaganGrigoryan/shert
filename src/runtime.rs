use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Child,
    thread,
    time::{Duration, Instant},
};

mod host;
mod network;

pub use network::Network;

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
enum Status {
    Created,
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
        matches!(self.epair, Epair::Clear) && self.address.is_none() && self.dns.is_none()
    }
}

pub struct Instance {
    pub id: String,
    pub rootfs: PathBuf,
    directory: PathBuf,
    network: Network,
    _owner: File,
}

impl Instance {
    pub fn new(root: &Path, removable: bool, kind: Kind, network: Network) -> Result<Self> {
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
            jail_pending: false,
            devfs: Devfs::Clear,
            bridge: matches!(network, Network::Bridge { .. }),
            epair: Epair::Clear,
            address: None,
            dns: None,
        }
        .save(&directory)?;
        File::open(&instances)?.sync_all()?;
        Ok(Self {
            id,
            rootfs,
            directory,
            network,
            _owner: owner,
        })
    }

    pub fn execute(&self, command: &[String], env: &[String], workdir: &str) -> Result<i32> {
        ensure!(
            !command.is_empty() && !command[0].is_empty(),
            "no container command"
        );
        ensure!(
            Path::new(workdir).is_absolute(),
            "jail workdir must be absolute"
        );
        let signals = host::Signals::install()?;

        let (mut child, stdout_file, stderr_file) = {
            let action = action_lock(&self.directory)?;
            let mut state = Record::read(&self.directory, &self.id)?;
            ensure!(
                state.status == Status::Created,
                "instance is unavailable for execution"
            );
            let stdout_file = append_log(&self.directory, STDOUT_LOG)?;
            let stderr_file = append_log(&self.directory, STDERR_LOG)?;
            prepare(
                &self.directory,
                &self.rootfs,
                &self.network,
                &action,
                &mut state,
            )?;
            // Publish running under the same lock used by stop. Once the lock
            // is released, the workload has been spawned and stop may proceed.
            state.status = Status::Running;
            state.save(&self.directory)?;
            let child = host::execute(&state.jail_name(), command, env, workdir, state.kind)?;
            (child, stdout_file, stderr_file)
        };

        let stdout_pipe = child.stdout.take().context("missing jail stdout pipe")?;
        let stderr_pipe = child.stderr.take().context("missing jail stderr pipe")?;
        let stdout = thread::spawn(move || copy_output(stdout_pipe, stdout_file, io::stdout()));
        let stderr = thread::spawn(move || copy_output(stderr_pipe, stderr_file, io::stderr()));

        let exited = wait_for_payload(&mut child, &signals, self);
        let cleaned = self.with_resources(|state, action| {
            cleanup(&self.directory, &self.rootfs, action, state)?;
            if state.kind == Kind::Build {
                state.status = Status::Created;
                state.save(&self.directory)?;
            }
            Ok(())
        });

        // If cleanup fails, a background jailed process could still hold a
        // pipe open. Keep the ownership journal and let recovery retry.
        cleaned?;
        let stdout_result = stdout
            .join()
            .map_err(|_| anyhow::anyhow!("stdout relay panicked"))?;
        let stderr_result = stderr
            .join()
            .map_err(|_| anyhow::anyhow!("stderr relay panicked"))?;
        stdout_result?;
        stderr_result?;
        exited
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
        self.with_resources(|state, _| {
            ensure!(!state.jail_pending, "instance jail is still active");
            restore_dns(&self.directory, &self.rootfs, state)
        })
    }

    pub fn finish(self, status: Option<i32>) -> Result<()> {
        self.with_resources(|state, action| {
            cleanup(&self.directory, &self.rootfs, action, state)?;
            if state.disposable() {
                erase(&self.directory, &self.id)
            } else {
                state.status = if status.is_some() {
                    Status::Exited
                } else {
                    Status::Failed
                };
                state.exit_code = status;
                state.save(&self.directory)
            }
        })
    }
}

pub fn recover(root: &Path) -> Result<()> {
    let instances = instances_directory(root)?;
    let paths = {
        let _registration = registration_lock(&instances)?;
        fs::read_dir(&instances)?.collect::<io::Result<Vec<_>>>()?
    };
    for entry in paths {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let directory = entry.path();
        let recovered = if name.strip_prefix(".removed-").is_some_and(valid_id) {
            recover_removed(&directory)
        } else if valid_id(name) {
            recover_instance(&directory, name)
        } else {
            continue;
        };
        if let Err(error) = recovered {
            eprintln!("shert: recovery of instance {name} pending: {error:#}");
        }
    }
    Ok(())
}

fn recover_instance(directory: &Path, id: &str) -> Result<()> {
    if let Err(error) = check_private(directory) {
        if is_missing(&error) {
            return Ok(());
        }
        return Err(error);
    }
    let Some(owner) = optional_owner(directory)? else {
        if !directory.try_exists()? {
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
            return erase(directory, id);
        }
        Err(error) => return Err(error),
    };
    let mut state = match Record::read(directory, id) {
        Ok(state) => state,
        Err(error) if is_missing(&error) => return erase(directory, id),
        Err(error) => return Err(error),
    };
    if matches!(
        state.status,
        Status::Exited | Status::Failed | Status::Interrupted
    ) && !state.disposable()
        && !state.jail_pending
        && matches!(state.devfs, Devfs::Clear)
        && state.network_clear()
    {
        return Ok(());
    }
    cleanup(directory, &directory.join("rootfs"), &action, &mut state)?;
    if state.disposable() {
        erase(directory, id)
    } else {
        state.status = Status::Interrupted;
        state.exit_code = None;
        state.save(directory)
    }
}

pub fn inspect(root: &Path, id: &str) -> Result<serde_json::Value> {
    let directory = container_directory(root, id)?;
    let state = container_record(&directory, id)?;
    Ok(serde_json::json!({
        "id": state.id,
        "kind": state.kind,
        "state": state.status,
        "exit_code": state.exit_code,
        "auto_remove": state.auto_remove,
        "network": if state.bridge { "bridge" } else { "none" },
    }))
}

pub fn logs(root: &Path, id: &str) -> Result<()> {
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
    let directory = container_directory(root, id)?;
    let action = action_lock(&directory)?;
    let mut state = container_record(&directory, id)?;
    match state.status {
        Status::Running | Status::Stopping => {
            state.status = Status::Stopping;
            state.save(&directory)?;
            cleanup(&directory, &directory.join("rootfs"), &action, &mut state)
        }
        Status::Created => bail!("container {id} is still starting"),
        _ => Ok(()),
    }
}

pub fn remove(root: &Path, id: &str) -> Result<()> {
    let directory = container_directory(root, id)?;
    let owner = open_lock(&directory.join(OWNER), false)?;
    let Some(_owner) = try_lock(owner)? else {
        bail!("container {id} is active")
    };
    let action = action_lock(&directory)?;
    let mut state = container_record(&directory, id)?;
    cleanup(&directory, &directory.join("rootfs"), &action, &mut state)?;
    erase(&directory, id)
}

fn prepare(
    directory: &Path,
    rootfs: &Path,
    network: &Network,
    action: &File,
    state: &mut Record,
) -> Result<()> {
    ensure!(
        rootfs.canonicalize()? == rootfs,
        "unexpected jail root path"
    );
    let dev = rootfs.join("dev");
    ensure!(
        fs::symlink_metadata(&dev)
            .with_context(|| format!("missing jail device directory {}", dev.display()))?
            .is_dir(),
        "jail device path must be a real directory"
    );
    ensure!(
        host::mounts_in(rootfs)?.is_empty(),
        "unexpected mount inside jail root"
    );
    host::ensure_no_jails(rootfs)?;
    state.devfs = Devfs::Pending;
    state.save(directory)?;
    host::mount_devfs(&dev, action)?;
    let mounts = host::mounts_in(rootfs)?;
    ensure!(
        mounts.len() == 1 && mounts[0].path == dev && mounts[0].kind == "devfs",
        "could not verify jail devfs"
    );
    state.devfs = Devfs::Mounted(mounts[0].fsid);
    state.jail_pending = true;
    state.save(directory)?;
    let Network::Bridge { dns } = network else {
        return host::create_jail(&state.jail_name(), &state.token, rootfs, None, action);
    };
    let interface = attach_network(directory, rootfs, dns, action, state)?;
    let address = state.address.context("missing bridge address")?;
    host::create_jail(
        &state.jail_name(),
        &state.token,
        rootfs,
        Some(&interface),
        action,
    )?;
    host::configure_jail_network(&state.jail_name(), &interface, address, action)
}

/// Inject DNS and attach an epair to `shert0`, journaling each resource
/// before it exists. Returns the jail side of the epair.
fn attach_network(
    directory: &Path,
    rootfs: &Path,
    dns: &[Ipv4Addr],
    action: &File,
    state: &mut Record,
) -> Result<String> {
    ensure!(state.network_clear(), "stale instance network state");
    let servers = network::nameservers(dns)?;
    host::check_network()?;
    let instances = directory.parent().context("invalid runtime directory")?;
    {
        let store = instances.parent().context("invalid runtime directory")?;
        let shared = open_lock(&store.join("network.lock"), true)?;
        shared.lock()?;
        host::ensure_shared(&shared)?;
    }
    state.dns = Some(network::save_resolv(rootfs, directory)?);
    state.save(directory)?;
    network::write_resolv(rootfs, &servers)?;
    {
        // Allocation and the journal entry share the registration lock, so
        // concurrent instances always observe each other's reservation.
        let _registration = registration_lock(instances)?;
        let used = used_addresses(instances)?;
        state.address =
            Some(network::allocate(&used).context("bridge network address pool is exhausted")?);
        state.epair = Epair::Pending;
        state.save(directory)?;
    }
    let host_side = host::create_epair(&state.token, action)?;
    state.epair = Epair::Created(host_side.clone());
    state.save(directory)?;
    host::attach_epair(&host_side, action)?;
    Ok(network::peer(&host_side))
}

fn used_addresses(instances: &Path) -> Result<HashSet<Ipv4Addr>> {
    let mut used = HashSet::new();
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|name| valid_id(name)) else {
            continue;
        };
        // shortcut: an unreadable record's reservation is ignored; recovery
        // reports it. Upgrade if corrupt records with live epairs appear.
        if let Ok(Record {
            address: Some(address),
            ..
        }) = Record::read(&entry.path(), id)
        {
            used.insert(address);
        }
    }
    Ok(used)
}

fn restore_dns(directory: &Path, rootfs: &Path, state: &mut Record) -> Result<()> {
    if let Some(saved) = &state.dns {
        network::restore_resolv(rootfs, directory, saved)?;
        state.dns = None;
        state.save(directory)?;
        network::remove_backup(directory)?;
    }
    Ok(())
}

fn cleanup(directory: &Path, rootfs: &Path, action: &File, state: &mut Record) -> Result<()> {
    if state.jail_pending {
        let name = state.jail_name();
        if let Some(jail) = host::jail_state(&name, rootfs, &state.token)? {
            if jail == host::JailState::Active
                && let Err(error) = host::stop_jail(directory, &name, action)
                && host::jail_state(&name, rootfs, &state.token)? == Some(host::JailState::Active)
            {
                return Err(error);
            }
            // A VNET jail can outlive its processes while FreeBSD drains TCP
            // connections. Keep its resources until the jail is gone.
            let (timeout, interval) = if state.bridge { (300, 250) } else { (2, 50) };
            let timeout = Duration::from_secs(timeout);
            let interval = Duration::from_millis(interval);
            let deadline = Instant::now() + timeout;
            while host::jail_state(&name, rootfs, &state.token)?.is_some() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !remaining.is_zero(),
                    "jail {name} still exists after {} seconds",
                    timeout.as_secs()
                );
                thread::sleep(remaining.min(interval));
            }
        }
        state.jail_pending = false;
        state.save(directory)?;
    }

    if !matches!(state.epair, Epair::Clear) || state.address.is_some() {
        // A vanished or retagged interface is not ours to destroy.
        let owned = match &state.epair {
            Epair::Clear => Vec::new(),
            Epair::Pending => host::owned_epairs(&state.token)?,
            Epair::Created(name) if host::owns_epair(name, &state.token)? => vec![name.clone()],
            Epair::Created(_) => Vec::new(),
        };
        for name in owned {
            host::destroy_epair(&name, action)?;
        }
        state.epair = Epair::Clear;
        state.address = None;
        state.save(directory)?;
    }

    if !matches!(state.devfs, Devfs::Clear) {
        let dev = rootfs.join("dev");
        let mounts = host::mounts_in(rootfs)?;
        if !mounts.is_empty() {
            host::ensure_no_jails(rootfs)?;
            ensure!(
                mounts.len() == 1 && mounts[0].path == dev && mounts[0].kind == "devfs",
                "unexpected mount inside Shert jail root"
            );
            if let Devfs::Mounted(expected) = state.devfs {
                ensure!(mounts[0].fsid == expected, "jail devfs was replaced");
            }
            // A pending mount was journaled only after observing the private
            // path unmounted. The native mount may have finished before its
            // fsid could be recorded, so reconcile the exact devfs mount.
            host::unmount_devfs(&dev, action)?;
            ensure!(
                host::mounts_in(rootfs)?.is_empty(),
                "jail devfs still mounted"
            );
        }
        state.devfs = Devfs::Clear;
        state.save(directory)?;
    }
    restore_dns(directory, rootfs, state)
}

fn wait_for_payload(
    child: &mut Child,
    signals: &host::Signals,
    instance: &Instance,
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
        thread::sleep(Duration::from_millis(20));
    }
}

fn copy_output(mut pipe: impl Read, mut log: File, mut output: impl Write) -> io::Result<()> {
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
            copy_error = log.write_all(&bytes[..count]).err();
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
    ensure!(
        host::mounts_in(directory)?.is_empty(),
        "refusing to delete a mounted instance"
    );
    host::ensure_no_jails(directory)?;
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
    ensure!(
        host::mounts_in(directory)?.is_empty(),
        "refusing to delete a mounted instance"
    );
    host::ensure_no_jails(directory)?;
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

        recover(store.path())?;
        assert_eq!(inspect(store.path(), &live.id)?["state"], "created");
        assert_eq!(inspect(store.path(), &lost_id)?["state"], "interrupted");
        assert!(remove(store.path(), &live.id).is_err());
        remove(store.path(), &lost_id)?;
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
        recover(store.path())?;
        assert!(!path.try_exists()?);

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
