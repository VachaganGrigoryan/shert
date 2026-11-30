use anyhow::{Context, Result, bail, ensure};
use rustix::io::{FdFlags, fcntl_getfd, fcntl_setfd};
use std::io::{self, Read, Write};
use std::os::unix::{
    net::UnixStream,
    process::{CommandExt, ExitStatusExt},
};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(in crate::runtime) struct CleanupPending(pub(super) anyhow::Error);

impl std::fmt::Display for CleanupPending {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("workload group cleanup pending")
    }
}

impl std::error::Error for CleanupPending {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Run in the trusted guardian process. The caller builds the sandbox-launch
/// command with the workload's stdio and closes control to cancel it. The
/// caller's startup callback acknowledges the payload over a separate channel.
pub(super) fn supervise(
    mut payload: Command,
    mut control: UnixStream,
    on_started: impl FnOnce() -> Result<()>,
) -> Result<i32> {
    fcntl_setfd(&control, fcntl_getfd(&control)? | FdFlags::CLOEXEC)?;
    control.set_nonblocking(true)?;
    ensure!(
        matches!(directive(&mut control)?, Directive::Pending),
        "workload launch cancelled"
    );

    // SAFETY: This entry point is called in the trusted guardian process.
    // Give its workload group a separate session from the user's terminal.
    let started = unsafe { libc::getsid(0) == libc::getpid() || libc::setsid() > 0 };
    if !started {
        return Err(io::Error::last_os_error()).context("create guardian session");
    }
    super::restore_child_waiting()?;
    let mut group = Group::new()?;
    let mut child = match payload
        .process_group(group.id)
        .spawn()
        .context("start sandbox launcher in owned process group")
    {
        Ok(child) => child,
        Err(error) => {
            group.drain(None).map_err(CleanupPending)?;
            return Err(error);
        }
    };
    drop(payload);

    let result = on_started().and_then(|()| wait_until_finished(&mut child, &mut control, &group));
    group.drain(Some(&mut child)).map_err(CleanupPending)?;
    result?;
    let status = child.wait().context("read drained workload exit status")?;
    Ok(status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(125))
}

fn wait_until_finished(child: &mut Child, control: &mut UnixStream, group: &Group) -> Result<()> {
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        match directive(control)? {
            Directive::Stop => {
                group.signal(libc::SIGTERM)?;
                let deadline = Instant::now() + STOP_GRACE;
                while Instant::now() < deadline {
                    if child.try_wait()?.is_some() {
                        return Ok(());
                    }
                    thread::sleep(POLL);
                }
                return Ok(());
            }
            Directive::Signal(signal) => {
                let delivered = super::validate_signal(signal).is_ok() && {
                    // SAFETY: try_wait above proved this direct child had not
                    // exited. If it exits before kill, its unreaped PID is
                    // still reserved. Never signal the group's anchor here.
                    unsafe { libc::kill(child.id() as libc::pid_t, signal) == 0 }
                };
                control.write_all(if delivered { b"Y" } else { b"N" })?;
            }
            Directive::Pending => {}
        }
        ensure!(
            !group.anchor_exited()?,
            "workload group anchor exited unexpectedly"
        );
        thread::sleep(POLL);
    }
}

enum Directive {
    Pending,
    Stop,
    Signal(i32),
}

fn directive(control: &mut UnixStream) -> io::Result<Directive> {
    loop {
        let mut byte = [0];
        match control.read(&mut byte) {
            Ok(0) => return Ok(Directive::Stop),
            Ok(_) => return Ok(Directive::Signal(i32::from(byte[0]))),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Ok(Directive::Pending);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

struct Group {
    id: libc::pid_t,
    anchor: Child,
}

impl Group {
    fn new() -> Result<Self> {
        let anchor = Command::new("/bin/sleep")
            .arg("2147483647")
            .process_group(0)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("reserve workload process group")?;
        // Child::id on Darwin is the positive signed pid_t returned by spawn.
        let id = libc::pid_t::try_from(anchor.id()).context("invalid workload group ID")?;
        ensure!(id > 1, "invalid workload group ID");
        Ok(Self { id, anchor })
    }

    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        // SAFETY: This group was created with the ID of this guardian's
        // direct child. We never reap that child until the final census.
        if unsafe { libc::killpg(self.id, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        Err(error)
    }

    fn anchor_exited(&self) -> io::Result<bool> {
        // SAFETY: Zero is the required initial si_pid for the WNOHANG
        // query. The kernel writes at most one complete siginfo_t.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: The ID belongs to our direct child. WNOWAIT leaves its
        // PID reserved whether or not it has exited.
        let status = unsafe {
            libc::waitid(
                libc::P_PID,
                self.id as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: waitid returned success, and si_pid was zero-initialized
        // for the case where nothing was available to wait for.
        Ok(unsafe { info.si_pid() } == self.id)
    }

    fn only_anchor_remains(&self) -> bool {
        let mut pids = [0 as libc::pid_t; 64];
        let bytes = std::mem::size_of_val(&pids) as libc::c_int;
        // SAFETY: The array is writable for the entire supplied byte count.
        // Darwin returns process IDs including zombies under its process
        // list lock. A singleton containing our waitable, exited anchor
        // proves absence of other members without per-PID lookup races.
        let count = unsafe { libc::proc_listpgrppids(self.id, pids.as_mut_ptr().cast(), bytes) };
        count == 1 && pids[0] == self.id
    }

    fn drain(&mut self, mut payload: Option<&mut Child>) -> Result<()> {
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        loop {
            // Repeat as a fork in flight during the first signal can have
            // joined the same group. Never use an unowned PID to clean up.
            let signal = self.signal(libc::SIGKILL);
            let payload_finished = match payload.as_deref_mut() {
                Some(child) => child
                    .try_wait()
                    .context("reap workload launcher")?
                    .is_some(),
                None => true,
            };
            if payload_finished && self.anchor_exited()? && self.only_anchor_remains() {
                self.anchor.wait().context("reap workload group anchor")?;
                return Ok(());
            }
            if Instant::now() >= deadline {
                signal.context("signal owned workload process group")?;
                bail!(
                    "could not verify that workload process group {} drained",
                    self.id
                );
            }
            thread::sleep(POLL);
        }
    }
}
