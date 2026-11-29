use crate::runtime::*;
use std::process::{Command, Stdio};

#[derive(Serialize, Deserialize)]
struct Payload {
    jid: i32,
    command: Vec<String>,
    env: Vec<String>,
    workdir: String,
    user: String,
    tty: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub(in crate::runtime) struct Failure {
    pub(in crate::runtime) status: i32,
    detail: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "launch jailed command: {}", self.detail)
    }
}

impl std::error::Error for Failure {}

#[cfg(any(target_os = "freebsd", test))]
fn exec_status(error: &io::Error) -> i32 {
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR) => 127,
        _ => 126,
    }
}

pub(in crate::runtime) fn spawn(
    jid: i32,
    command: &[String],
    env: &[String],
    workdir: &str,
    user: &str,
    tty: bool,
    stdio: [Stdio; 3],
) -> Result<Child> {
    spawn_payload(
        Payload {
            jid,
            command: command.to_vec(),
            env: env.to_vec(),
            workdir: workdir.to_owned(),
            user: user.to_owned(),
            tty,
        },
        stdio,
        Duration::from_secs(15),
    )
}

#[cfg(target_os = "freebsd")]
pub(in crate::runtime) fn probe(
    jid: i32,
    command: Vec<String>,
    env: Vec<String>,
    workdir: String,
    user: String,
    stdio: [Stdio; 3],
    timeout: Duration,
) -> Result<Child> {
    spawn_payload(
        Payload {
            jid,
            command,
            env,
            workdir,
            user,
            tty: false,
        },
        stdio,
        timeout.min(Duration::from_secs(15)),
    )
}

fn spawn_payload(payload: Payload, stdio: [Stdio; 3], timeout: Duration) -> Result<Child> {
    use std::os::{
        fd::AsRawFd,
        unix::{net::UnixStream, process::CommandExt},
    };
    let [stdin, stdout, stderr] = stdio;
    let (mut channel, child_channel) = UnixStream::pair()?;
    channel.set_read_timeout(Some(timeout))?;
    channel.set_write_timeout(Some(timeout))?;
    let fd = child_channel.as_raw_fd();
    let executable = std::env::current_exe()?;
    let mut launch = Command::new(executable);
    launch
        .arg("__jail-launch")
        .env_clear()
        .env("SHERT_PRIVATE_LAUNCH_FD", fd.to_string())
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    // SAFETY: The descriptor is the still-live private socket; the closure
    // only calls fcntl in the forked child.
    unsafe {
        launch.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = launch.spawn().context("spawn native jail launcher")?;
    drop(child_channel);
    let result = (|| -> Result<()> {
        serde_json::to_writer(&mut channel, &payload)?;
        channel.shutdown(std::net::Shutdown::Write)?;
        let mut failure = Vec::new();
        channel.take(32768).read_to_end(&mut failure)?;
        if !failure.is_empty() {
            let failure: Failure =
                serde_json::from_slice(&failure).context("decode jail launcher failure")?;
            ensure!(
                matches!(failure.status, 125..=127),
                "invalid launcher exit status"
            );
            return Err(failure.into());
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

#[cfg(not(target_os = "freebsd"))]
pub fn jail_launch() -> Result<i32> {
    bail!("jail execution requires FreeBSD 15.1");
}

#[cfg(target_os = "freebsd")]
pub fn jail_launch() -> Result<i32> {
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::net::UnixStream,
    };
    // SAFETY: geteuid observes process credentials.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "jail launcher requires root"
    );
    let fd: i32 = std::env::var("SHERT_PRIVATE_LAUNCH_FD")
        .context("missing jail launcher channel")?
        .parse()?;
    ensure!(fd > 2, "invalid jail launcher channel");
    // SAFETY: This entry point is a fresh CLI process. Only the parent-created,
    // inherited descriptor named by the private environment is owned here.
    let mut channel = unsafe { UnixStream::from_raw_fd(fd) };
    let status = (|| -> Result<()> {
        // SAFETY: channel owns a live descriptor. Close it atomically on
        // successful exec so EOF is the readiness acknowledgement.
        ensure!(
            unsafe { libc::fcntl(channel.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
            "could not protect jail launcher descriptor"
        );
        let payload: Payload = serde_json::from_reader((&mut channel).take(1024 * 1024))?;
        run(payload)
    })();
    let failure = match status {
        Ok(()) => Failure {
            status: 125,
            detail: "jail launcher returned without executing the payload".into(),
        },
        Err(error) => match error.downcast::<Failure>() {
            Ok(failure) => Failure {
                detail: failure.detail.chars().take(2048).collect(),
                ..failure
            },
            Err(error) => Failure {
                status: 125,
                detail: format!("{error:#}").chars().take(2048).collect(),
            },
        },
    };
    serde_json::to_writer(&mut channel, &failure)?;
    Ok(failure.status)
}

#[cfg(target_os = "freebsd")]
fn run(payload: Payload) -> Result<()> {
    use std::os::unix::process::CommandExt;
    ensure!(payload.jid > 0, "invalid jail ID");
    ensure!(
        Path::new(&payload.workdir).is_absolute(),
        "jail working directory must be absolute"
    );
    let (program, args) = payload
        .command
        .split_first()
        .context("missing jailed command")?;
    // SAFETY: jailed launch runs in its own process. Stdin is the inherited
    // slave PTY when requested and stays open during session setup.
    if payload.tty {
        result(unsafe { libc::setsid() }, "create terminal session")?;
        result(
            unsafe { libc::ioctl(0, libc::TIOCSCTTY, 0) },
            "set controlling terminal",
        )?;
    }
    // SAFETY: the owner verified this positive JID while holding the action
    // lock. No host filesystem descriptors pass to the jailed payload.
    result(unsafe { libc::jail_attach(payload.jid) }, "attach to jail")?;
    set_identity(&payload.user)?;
    std::env::set_current_dir(&payload.workdir).context("enter container working directory")?;
    let mut command = Command::new(program);
    command.env_clear().args(args);
    let mut has_path = false;
    for item in payload.env {
        let (name, value) = item
            .split_once('=')
            .filter(|(key, _)| !key.is_empty())
            .context("invalid container environment")?;
        has_path |= name == "PATH";
        command.env(name, value);
    }
    if !has_path {
        command.env(
            "PATH",
            "/sbin:/bin:/usr/sbin:/usr/bin:/usr/local/sbin:/usr/local/bin",
        );
    }
    let error = command.exec();
    Err(Failure {
        status: exec_status(&error),
        detail: format!("execute {program:?}: {error}"),
    }
    .into())
}

#[cfg(target_os = "freebsd")]
fn result(code: libc::c_int, operation: &str) -> Result<()> {
    if code < 0 {
        return Err(io::Error::last_os_error()).with_context(|| operation.to_owned());
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn set_identity(spec: &str) -> Result<()> {
    use std::ffi::{CStr, CString};
    let (user, group) = spec
        .split_once(':')
        .map(|(u, g)| (u, Some(g)))
        .unwrap_or((spec, None));
    ensure!(group.is_none_or(|g| !g.is_empty()), "empty container group");
    let (uid, default_gid, name) = if user.is_empty() {
        (0, 0, None)
    } else {
        let user_c = CString::new(user)?;
        let numeric = user.parse::<libc::uid_t>().ok();
        ensure!(numeric != Some(libc::uid_t::MAX), "invalid UID");
        // SAFETY: NSS runs after jail attachment. The launcher is
        // single-threaded and copies data before another NSS call.
        let entry = unsafe {
            match numeric {
                Some(uid) => libc::getpwuid(uid),
                None => libc::getpwnam(user_c.as_ptr()),
            }
            .as_ref()
        };
        match entry {
            Some(entry) => {
                // SAFETY: a returned passwd entry supplies a NUL-terminated name.
                let name = unsafe { CStr::from_ptr(entry.pw_name) }.to_owned();
                (entry.pw_uid, entry.pw_gid, Some(name))
            }
            None => (
                numeric.with_context(|| format!("unknown container user {user:?}"))?,
                0,
                None,
            ),
        }
    };
    let gid = if let Some(group) = group {
        match group.parse::<libc::gid_t>() {
            Ok(id) => id,
            Err(_) => {
                let group_c = CString::new(group)?;
                // SAFETY: group_c is a NUL-terminated name and returned
                // data is read once before any other libc group call.
                unsafe { libc::getgrnam(group_c.as_ptr()).as_ref() }
                    .with_context(|| format!("unknown container group {group:?}"))?
                    .gr_gid
            }
        }
    } else {
        default_gid
    };
    ensure!(
        uid != libc::uid_t::MAX && gid != libc::gid_t::MAX,
        "invalid container identity"
    );
    // SAFETY: supplementary groups are set before dropping privileges. With
    // an explicit group or unknown numeric user, clear all inherited groups.
    unsafe {
        match (group, name) {
            (None, Some(name)) => result(
                libc::initgroups(name.as_ptr(), gid),
                "set supplementary groups",
            )?,
            _ => result(
                libc::setgroups(0, std::ptr::null()),
                "clear supplementary groups",
            )?,
        }
        result(libc::setgid(gid), "set container GID")?;
        result(libc::setuid(uid), "set container UID")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_missing_command_and_unexecutable_command() {
        for errno in [libc::ENOENT, libc::ENOTDIR] {
            assert_eq!(exec_status(&io::Error::from_raw_os_error(errno)), 127);
        }
        for errno in [libc::EACCES, libc::ENOEXEC] {
            assert_eq!(exec_status(&io::Error::from_raw_os_error(errno)), 126);
        }
    }
}
