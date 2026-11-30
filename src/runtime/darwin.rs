use super::*;
use std::{
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Command, ExitStatus, Stdio},
};

mod guardian;
mod relay;

pub(super) use guardian::CleanupPending;

const LAUNCH_ENV: &str = "SHERT_PRIVATE_DARWIN_LAUNCH_FD";
const JOURNAL_ENV: &str = "SHERT_PRIVATE_DARWIN_JOURNAL";
const PAYLOAD_ENV: &str = "SHERT_PRIVATE_DARWIN_PAYLOAD";
const READY_ENV: &str = "SHERT_PRIVATE_DARWIN_READY_FD";
const SANDBOX: &str = "/usr/bin/sandbox-exec";
const PROFILE: &str = r#"
(version 1)
(deny default)
(import "dyld-support.sb")
(allow process-fork)
(allow process-exec file-map-executable (subpath (param "ROOT")) (literal (param "ENGINE")))
(allow file-read* (subpath (param "ROOT")) (literal (param "ENGINE")))
(allow file-read* (subpath "/usr/lib") (subpath "/System/Library/dyld"))
(allow file-write* (subpath (param "STATE")))
(allow file-read* (subpath (param "STATE")))
(allow sysctl-read
       (sysctl-name "security.mac.lockdown_mode_state" "kern.bootargs"
                    "kern.ostype" "kern.osrelease" "kern.usrstack64" "hw.machine" "hw.pagesize_compat"))
(allow syscall-unix)
(deny syscall-unix (syscall-number SYS_setsid SYS_setpgid SYS_posix_spawn))
"#;

#[derive(Serialize, Deserialize)]
struct Payload {
    command: Vec<String>,
    env: BTreeMap<String, String>,
    workdir: PathBuf,
    listener: Option<i32>,
}

#[derive(Serialize, Deserialize)]
struct Request {
    payload: Payload,
    rootfs: PathBuf,
    writable: PathBuf,
    volumes: Vec<(PathBuf, bool)>,
}

pub(crate) fn restore_child_waiting() -> Result<()> {
    // SAFETY: The Darwin runtime must own waitable children even if its
    // caller ignored SIGCHLD. Installing a new disposition also clears
    // SA_NOCLDWAIT, so the process-group anchor remains reserved until reaped.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error()).context("protect Darwin child ownership");
        }
    }
    Ok(())
}

pub(super) fn check_launcher() -> Result<String> {
    ensure!(
        cfg!(target_arch = "aarch64"),
        "Darwin requires Apple Silicon"
    );
    ensure!(
        !rustix::process::geteuid().is_root(),
        "Darwin requires a regular user"
    );
    ensure!(
        Path::new(SANDBOX).is_file(),
        "Seatbelt launcher is unavailable"
    );
    let status = Command::new(SANDBOX)
        .args([
            "-p",
            "(version 1) (allow default) (deny syscall-unix (syscall-number SYS_posix_spawn))",
            "/usr/bin/true",
        ])
        .status()
        .context("probe Darwin Seatbelt")?;
    ensure!(status.success(), "Darwin Seatbelt probe failed: {status}");
    Ok("native Apple Silicon Seatbelt launcher available (developer preview)".into())
}

fn image_path(rootfs: &Path, requested: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let mut path = rootfs.to_owned();
    for component in requested.components() {
        match component {
            Component::RootDir | Component::CurDir => (),
            Component::Normal(name) => path.push(name),
            _ => bail!("unsupported Darwin image path {}", requested.display()),
        }
    }
    let path = path.canonicalize()?;
    ensure!(path.starts_with(rootfs), "Darwin image path escapes root");
    Ok(path)
}

fn program_path(rootfs: &Path, workdir: &Path, requested: &str) -> Result<PathBuf> {
    let path = Path::new(requested);
    let program = if path.is_absolute() {
        image_path(rootfs, path)?
    } else if path.components().count() > 1 {
        let working_from_root = workdir.strip_prefix(rootfs)?;
        image_path(rootfs, &working_from_root.join(path))?
    } else {
        ["/usr/local/bin", "/usr/bin", "/bin"]
            .iter()
            .filter_map(|directory| image_path(rootfs, &Path::new(directory).join(path)).ok())
            .find(|candidate| candidate.is_file())
            .with_context(|| format!("Darwin image executable {requested:?} is missing"))?
    };
    let mut header = [0u8; 8];
    File::open(&program)?.read_exact(&mut header)?;
    ensure!(
        header == [0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01],
        "Darwin image entrypoint must be a native arm64 Mach-O executable"
    );
    Ok(program)
}

pub(super) fn validate(spec: &lifecycle::PayloadSpec<'_>) -> Result<()> {
    ensure!(!spec.tty, "Darwin does not support a PTY");
    ensure!(
        spec.user.is_empty(),
        "Darwin does not support USER overrides"
    );
    volume::validate_darwin_mounts(spec.mounts)
}

pub(super) struct Guard {
    pub(super) child: Child,
    control: UnixStream,
    journal: PathBuf,
    pending: Vec<u8>,
    sent: usize,
    ready: bool,
    _relay: Option<relay::Relay>,
}

impl Guard {
    pub(super) fn poll_ready(&mut self) -> Result<bool> {
        if self.ready {
            return Ok(true);
        }
        while self.sent < self.pending.len() {
            match self.control.write(&self.pending[self.sent..]) {
                Ok(0) => bail!("Darwin guardian closed launch channel"),
                Ok(size) => self.sent += size,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("submit Darwin launch request"),
            }
        }
        let mut ready = [0];
        loop {
            match self.control.read(&mut ready) {
                Ok(1) if ready == *b"R" => {
                    self.control.set_nonblocking(false)?;
                    self.pending = Vec::new();
                    self.ready = true;
                    return Ok(true);
                }
                Ok(_) => bail!("Darwin guardian did not acknowledge exec"),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("read Darwin guardian readiness"),
            }
        }
    }

    pub(super) fn ensure_drained(&self) -> Result<()> {
        if self.journal.try_exists()? {
            return Err(CleanupPending(anyhow::anyhow!(
                "Darwin guardian journal remains at {}",
                self.journal.display()
            ))
            .into());
        }
        Ok(())
    }

    pub(super) fn stop(&mut self) -> Result<()> {
        self.control
            .shutdown(std::net::Shutdown::Write)
            .context("close Darwin guardian control")
    }

    pub(super) fn reap_for(&mut self, timeout: Duration) -> Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            ensure!(Instant::now() < deadline, "Darwin guardian cleanup pending");
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn signal(&mut self, signal: i32) -> Result<()> {
        validate_signal(signal)?;
        ensure!(self.ready, "Darwin workload is not ready for signals");
        let mut reply = [0];
        let acknowledged = self
            .control
            .write_all(&[signal as u8])
            .and_then(|()| self.control.read_exact(&mut reply));
        if let Err(error) = acknowledged {
            // A late acknowledgement cannot be reused for a later command.
            let _ = self.stop();
            return Err(error).context("send signal to Darwin guardian");
        }
        ensure!(reply == *b"Y", "Darwin guardian did not deliver signal");
        Ok(())
    }
}

pub(super) fn validate_signal(signal: i32) -> Result<()> {
    ensure!(
        matches!(
            signal,
            libc::SIGTERM
                | libc::SIGKILL
                | libc::SIGINT
                | libc::SIGHUP
                | libc::SIGUSR1
                | libc::SIGUSR2
        ),
        "Darwin supports TERM, KILL, INT, HUP, USR1 and USR2"
    );
    Ok(())
}

fn journals(directory: &Path) -> PathBuf {
    directory.join("darwin-guardians")
}

pub(super) fn ensure_drained(directory: &Path) -> Result<()> {
    match fs::read_dir(journals(directory)) {
        Ok(mut entries) => ensure!(
            entries.next().transpose()?.is_none(),
            "Darwin process cleanup pending in {}",
            directory.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn stop_path(directory: &Path) -> PathBuf {
    directory.join("darwin-stop")
}

pub(super) fn clear_stop(directory: &Path) -> Result<()> {
    match fs::remove_file(stop_path(directory)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn request_stop(directory: &Path) -> Result<()> {
    open_lock(&stop_path(directory), true)?;
    Ok(())
}

pub(super) fn wait_drained(directory: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match ensure_drained(directory) {
            Ok(()) => return Ok(()),
            Err(error) if Instant::now() > deadline => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

pub(super) fn spawn(
    directory: &Path,
    supplied_rootfs: &Path,
    spec: &lifecycle::PayloadSpec<'_>,
    stdio: [Stdio; 3],
    kind: Kind,
    port: Option<u16>,
) -> Result<Guard> {
    let mut launched = begin_spawn(directory, supplied_rootfs, spec, stdio, kind, port)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let ready = loop {
        match launched.poll_ready() {
            Ok(true) => return Ok(launched),
            Ok(false) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(false) => break anyhow::anyhow!("Darwin guardian readiness deadline elapsed"),
            Err(error) => break error,
        }
    };
    let _ = launched.stop();
    drop(launched.child.stdout.take());
    let status = launched.reap_for(Duration::from_secs(8)).with_context(|| {
        format!("Darwin process cleanup pending after launch failure: {ready:#}")
    })?;
    let mut diagnostics = Vec::new();
    if launched.ensure_drained().is_ok()
        && let Some(stderr) = launched.child.stderr.take()
    {
        stderr.take(32 * 1024).read_to_end(&mut diagnostics)?;
    }
    Err(ready).context(format!(
        "launch Darwin payload ({status}): {}",
        String::from_utf8_lossy(&diagnostics).trim()
    ))
}

pub(super) fn begin_spawn(
    directory: &Path,
    supplied_rootfs: &Path,
    spec: &lifecycle::PayloadSpec<'_>,
    stdio: [Stdio; 3],
    kind: Kind,
    port: Option<u16>,
) -> Result<Guard> {
    validate(spec)?;
    let rootfs = supplied_rootfs.canonicalize()?;
    ensure!(rootfs == supplied_rootfs, "unexpected Darwin image root");
    let writable = if kind == Kind::Build {
        rootfs.clone()
    } else {
        directory.join("work")
    };
    match create_private(&writable) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    if kind != Kind::Build {
        check_private(&writable)?;
    }
    let store = directory
        .parent()
        .and_then(Path::parent)
        .context("missing Darwin store")?;
    let volumes = volume::darwin_mounts(store, &rootfs, spec.mounts)?;
    let workdir = image_path(&rootfs, Path::new(spec.workdir))?;
    ensure!(workdir.is_dir(), "Darwin workdir is not a directory");
    let (first, arguments) = spec
        .command
        .split_first()
        .context("missing Darwin command")?;
    let program = program_path(&rootfs, &workdir, first)?;
    let command = std::iter::once(
        program
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Darwin executable path is not UTF-8"))?,
    )
    .chain(arguments.iter().cloned())
    .collect();
    let mut env = BTreeMap::new();
    for entry in spec.env {
        let (key, value) = entry
            .split_once('=')
            .context("invalid Darwin environment")?;
        ensure!(
            !key.starts_with("DYLD_") && !key.starts_with("SHERT_PRIVATE_"),
            "unsupported Darwin environment variable {key:?}"
        );
        if !matches!(key, "HOME" | "PATH" | "TMPDIR") {
            env.insert(key.to_owned(), value.to_owned());
        }
    }
    env.insert("HOME".to_owned(), writable.to_string_lossy().into_owned());
    env.insert("TMPDIR".to_owned(), writable.to_string_lossy().into_owned());
    env.insert(
        "PATH".to_owned(),
        ["/usr/local/bin", "/usr/bin", "/bin"]
            .map(|path| {
                rootfs
                    .join(path.trim_start_matches('/'))
                    .display()
                    .to_string()
            })
            .join(":"),
    );
    ensure!(
        !env.contains_key("SHERT_LISTEN_FD"),
        "SHERT_LISTEN_FD is reserved"
    );
    let (relay, listener) = match port {
        Some(port) => {
            let (relay, listener) = relay::Relay::start(port)?;
            env.insert("SHERT_LISTEN_FD".into(), listener.as_raw_fd().to_string());
            (Some(relay), Some(listener))
        }
        None => (None, None),
    };
    let (control, inherited) = UnixStream::pair()?;
    control.set_read_timeout(Some(Duration::from_secs(1)))?;
    control.set_write_timeout(Some(Duration::from_secs(1)))?;
    control.set_nonblocking(true)?;
    let dir = journals(directory);
    match create_private(&dir) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    check_private(&dir)?;
    let marker = tempfile::NamedTempFile::new_in(&dir)?;
    let request = Request {
        payload: Payload {
            command,
            env,
            workdir,
            listener: listener.as_ref().map(AsRawFd::as_raw_fd),
        },
        rootfs,
        writable,
        volumes,
    };
    let mut bytes = serde_json::to_vec(&request)?;
    ensure!(
        bytes.len() <= 96 * 1024,
        "Darwin launch request is too large"
    );
    bytes.push(b'\n');
    let [stdin, stdout, stderr] = stdio;
    let mut helper = Command::new(std::env::current_exe()?);
    helper
        .arg("__darwin-guardian")
        .env_clear()
        .env(LAUNCH_ENV, inherited.as_raw_fd().to_string())
        .env(JOURNAL_ENV, marker.path())
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    inherit_fd(&mut helper, &inherited);
    if let Some(listener) = &listener {
        inherit_fd(&mut helper, listener);
    }
    marker.as_file().sync_all()?;
    File::open(&dir)?.sync_all()?;
    let journal = marker.into_temp_path().keep()?;
    let child = match helper.spawn() {
        Ok(child) => child,
        Err(error) => {
            fs::remove_file(journal).map_err(|e| CleanupPending(e.into()))?;
            return Err(error).context("start Darwin guardian");
        }
    };
    drop(inherited);
    drop(listener);
    Ok(Guard {
        child,
        control,
        journal,
        pending: bytes,
        sent: 0,
        ready: false,
        _relay: relay,
    })
}

fn inherit_fd(command: &mut Command, stream: &impl AsRawFd) {
    let fd = stream.as_raw_fd();
    // SAFETY: The caller keeps its owned stream open through spawn. Only
    // fcntl runs here, in the forked child.
    unsafe {
        command.pre_exec(move || protect_fd(fd, 0));
    }
}

fn protect_fd(fd: i32, flags: i32) -> io::Result<()> {
    // SAFETY: fcntl reads or changes descriptor flags without dereferencing pointers.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn take_channel(key: &str) -> Result<UnixStream> {
    let fd = std::env::var(key)?.parse::<i32>()?;
    ensure!(fd > 2, "invalid inherited Darwin descriptor");
    protect_fd(fd, libc::FD_CLOEXEC)?;
    // SAFETY: This private entry point owns the inherited descriptor and
    // has set CLOEXEC before passing it to any exec path.
    Ok(unsafe { UnixStream::from_raw_fd(fd) })
}

// Run in the fresh, trusted guardian before opening any other descriptors or
// starting its watcher. An inherited FD can be above the current soft limit.
fn close_ambient_fds(control: i32, listener: Option<i32>) -> Result<()> {
    let mut capacity = 64usize;
    let entry_size = std::mem::size_of::<libc::proc_fdinfo>();
    loop {
        let mut entries = vec![
            libc::proc_fdinfo {
                proc_fd: -1,
                proc_fdtype: 0
            };
            capacity
        ];
        let bytes = i32::try_from(capacity * entry_size)?;
        // SAFETY: This queries the current PID and writes at most bytes into
        // the live, initialized array of proc_fdinfo entries.
        let found = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                entries.as_mut_ptr().cast(),
                bytes,
            )
        };
        ensure!(
            found > 0 && found <= bytes && (found as usize).is_multiple_of(entry_size),
            "could not enumerate Darwin guardian descriptors"
        );
        if found == bytes {
            capacity *= 2;
            continue;
        }
        for entry in entries.into_iter().take(found as usize / entry_size) {
            let fd = entry.proc_fd;
            if fd > 2 && fd != control && Some(fd) != listener {
                // SAFETY: The fresh guardian is single-threaded here, and
                // owns no descriptor except the explicitly retained handles.
                ensure!(
                    unsafe { libc::close(fd) } == 0,
                    "close inherited Darwin descriptor {fd}"
                );
            }
        }
        return Ok(());
    }
}

pub(crate) fn guard() -> Result<i32> {
    ensure!(
        !rustix::process::geteuid().is_root(),
        "Darwin guardian requires a regular user"
    );
    let control = take_channel(LAUNCH_ENV)?;
    let journal = PathBuf::from(std::env::var_os(JOURNAL_ENV).context("missing guardian journal")?);
    let journal_dir = journal
        .parent()
        .context("missing Darwin guardian journal directory")?;
    let directory = journal_dir
        .parent()
        .context("missing Darwin instance directory")?;
    ensure!(
        journal_dir
            .file_name()
            .is_some_and(|name| name == "darwin-guardians"),
        "invalid Darwin guardian journal directory"
    );
    check_private(directory)?;
    check_private(journal_dir)?;
    let result = guard_request(control, directory);
    if !matches!(&result, Err(error) if error.is::<CleanupPending>()) {
        fs::remove_file(&journal)?;
        File::open(journal_dir)?.sync_all()?;
    }
    result
}

fn guard_request(control: UnixStream, directory: &Path) -> Result<i32> {
    use std::io::{BufRead, BufReader};
    let mut bytes = Vec::new();
    BufReader::new((&control).take(96 * 1024 + 1)).read_until(b'\n', &mut bytes)?;
    ensure!(bytes.ends_with(b"\n"), "invalid Darwin guardian request");
    let request: Request = serde_json::from_slice(&bytes)?;
    close_ambient_fds(control.as_raw_fd(), request.payload.listener)?;
    ensure!(
        request.rootfs == directory.join("rootfs"),
        "invalid Darwin guardian image directory"
    );
    if stop_path(directory).try_exists()? {
        return Ok(137);
    }
    let stop = stop_path(directory);
    let watcher = control.try_clone()?;
    thread::spawn(move || {
        loop {
            if !matches!(stop.try_exists(), Ok(false)) {
                let _ = watcher.shutdown(std::net::Shutdown::Read);
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    });
    let engine = std::env::current_exe()?.canonicalize()?;
    let (ack, inherited) = UnixStream::pair()?;
    ack.set_read_timeout(Some(Duration::from_secs(5)))?;
    let profile = PROFILE.to_owned()
        + &request
            .volumes
            .iter()
            .enumerate()
            .map(|(i, (_, ro))| {
                let operations = if *ro {
                    "file-read*"
                } else {
                    "file-read* file-write*"
                };
                format!("(allow {operations} (subpath (param \"V{i}\")))\n")
            })
            .collect::<String>();
    let mut command = Command::new(SANDBOX);
    command
        .env_clear()
        .env(READY_ENV, inherited.as_raw_fd().to_string())
        .env(PAYLOAD_ENV, serde_json::to_string(&request.payload)?)
        .args(["-p", &profile, "-D"])
        .arg(format!("ROOT={}", request.rootfs.display()))
        .arg("-D")
        .arg(format!("STATE={}", request.writable.display()))
        .arg("-D")
        .arg(format!("ENGINE={}", engine.display()));
    for (i, (path, _)) in request.volumes.iter().enumerate() {
        let path = path.to_str().context("Darwin volume path is not UTF-8")?;
        command.arg("-D").arg(format!("V{i}={path}"));
    }
    command.arg(&engine).arg("__darwin-payload");
    if let Some(fd) = request.payload.listener {
        ensure!(fd > 2, "invalid Darwin relay descriptor");
        // SAFETY: The engine has transferred its Unix listener descriptor.
        let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
        protect_fd(fd, libc::FD_CLOEXEC)?;
        inherit_fd(&mut command, &listener);
        return supervise_request(command, control, inherited, ack, Some(listener));
    }
    supervise_request(command, control, inherited, ack, None)
}

fn supervise_request(
    mut command: Command,
    control: UnixStream,
    inherited: UnixStream,
    mut ack: UnixStream,
    listener: Option<std::os::unix::net::UnixListener>,
) -> Result<i32> {
    inherit_fd(&mut command, &inherited);
    let mut supervisor = control.try_clone()?;
    supervisor.set_write_timeout(Some(Duration::from_secs(1)))?;
    guardian::supervise(command, control, move || {
        drop(inherited);
        drop(listener);
        let mut marker = Vec::new();
        (&mut ack).take(2).read_to_end(&mut marker)?;
        ensure!(marker == b"S", "Darwin payload failed before exec");
        supervisor.write_all(b"R")?;
        Ok(())
    })
}

pub(crate) fn payload() -> Result<i32> {
    ensure!(
        !rustix::process::geteuid().is_root(),
        "Darwin payload requires a regular user"
    );
    let mut ready = take_channel(READY_ENV)?;
    let payload: Payload = serde_json::from_str(&std::env::var(PAYLOAD_ENV)?)?;
    let (program, args) = payload
        .command
        .split_first()
        .context("empty Darwin payload")?;
    // SAFETY: sysconf obtains a process limit. Closing descriptors other
    // than stdio and the readiness socket happens in this fresh helper.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    ensure!(
        limit > 0 && limit <= i32::MAX.into(),
        "invalid descriptor limit"
    );
    for fd in 3..(limit as i32) {
        if fd != ready.as_raw_fd() && Some(fd) != payload.listener {
            // SAFETY: This process has no other users of ambient descriptors.
            unsafe { libc::close(fd) };
        }
    }
    ready.write_all(b"S")?;
    let error = Command::new(program)
        .args(args)
        .env_clear()
        .envs(payload.env)
        .current_dir(payload.workdir)
        .exec();
    let _ = ready.write_all(b"F");
    Err(error).context("exec Darwin image")
}
