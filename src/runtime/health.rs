use super::*;

const PROBE_SCHEDULING_SLACK: Duration = Duration::from_millis(100);
const HEALTH_OBSERVATION_SLACK: Duration = Duration::from_millis(100);
const DARWIN_DRAIN_BUDGET: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthSpec {
    pub command: Vec<String>,
    pub interval: Duration,
    pub timeout: Duration,
    pub start_period: Duration,
    pub start_interval: Duration,
    pub retries: u32,
}

impl HealthSpec {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.command.first().is_some_and(|value| !value.is_empty())
                && self.command.iter().all(|value| !value.contains('\0')),
            "invalid health check command"
        );
        ensure!(
            !self.interval.is_zero()
                && !self.timeout.is_zero()
                && !self.start_interval.is_zero()
                && self.retries > 0,
            "health check intervals, timeout and retries must be positive"
        );
        self.wait_budget()?;
        Ok(())
    }

    pub fn wait_budget(&self) -> Result<Duration> {
        self.wait_budget_with_cleanup(Duration::ZERO)
    }

    pub fn wait_budget_for(&self, platform: ImagePlatform) -> Result<Duration> {
        let cleanup = if platform == ImagePlatform::DarwinArm64 {
            DARWIN_DRAIN_BUDGET
        } else {
            Duration::ZERO
        };
        self.wait_budget_with_cleanup(cleanup)
    }

    fn wait_budget_with_cleanup(&self, cleanup: Duration) -> Result<Duration> {
        // A probe can finish after its grace period. Allow another round
        // plus the launch, supervisor and Compose observation polling delays.
        let interval = if self.start_period.is_zero() {
            self.interval
        } else {
            self.interval.max(self.start_interval)
        };
        let budget = interval
            .checked_add(self.timeout)
            .and_then(|round| round.checked_add(cleanup))
            .and_then(|round| round.checked_add(PROBE_SCHEDULING_SLACK))
            .and_then(|round| round.checked_mul(self.retries)?.checked_add(round))
            .and_then(|rounds| self.start_period.checked_add(rounds))
            .and_then(|budget| budget.checked_add(HEALTH_OBSERVATION_SLACK))
            .context("health check wait duration overflows")?;
        ensure!(
            Instant::now().checked_add(budget).is_some(),
            "health check wait duration is out of range"
        );
        Ok(budget)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Starting,
    Healthy,
    Unhealthy,
}

impl std::fmt::Display for HealthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Unhealthy => "unhealthy",
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthView {
    pub status: HealthStatus,
    pub output: String,
}

impl HealthView {
    pub(super) fn starting() -> Self {
        Self {
            status: HealthStatus::Starting,
            output: String::new(),
        }
    }
}

pub(super) fn stop_monitor(
    monitor: &mut Option<Monitor>,
    instance: &Instance,
    generation: u64,
) -> Result<()> {
    let Some(mut monitor) = monitor.take() else {
        return Ok(());
    };
    let stopped = instance.with_resources(|record, _| {
        if record.generation == generation && record.status == Status::Running {
            record.status = Status::Stopping;
            record.health = None;
            record.save(&instance.directory)?;
        }
        Ok(())
    });
    monitor.cancel();
    stopped
}

#[cfg(not(target_os = "freebsd"))]
pub fn health_probe() -> Result<i32> {
    bail!("health probes require FreeBSD 15.1");
}

#[cfg(not(target_os = "freebsd"))]
pub(super) struct Monitor;

#[cfg(not(target_os = "freebsd"))]
impl Monitor {
    pub(super) fn new(_: HealthSpec) -> Self {
        Self
    }

    pub(super) fn tick(&mut self, _: &Instance, _: u64) -> Result<()> {
        Ok(())
    }

    fn cancel(&mut self) {}
}

#[cfg(target_os = "freebsd")]
pub(super) use freebsd::Monitor;
#[cfg(target_os = "freebsd")]
pub use freebsd::health_probe;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod darwin;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(super) use darwin::DarwinMonitor;

#[cfg(any(
    target_os = "freebsd",
    all(target_os = "macos", target_arch = "aarch64")
))]
mod schedule {
    use super::*;
    use std::os::unix::net::UnixStream;

    pub(super) const OUTPUT_LIMIT: usize = 4096;
    pub(super) const TICK: Duration = Duration::from_millis(20);

    #[derive(Serialize, Deserialize)]
    pub(super) struct ProbeResult {
        pub(super) success: bool,
        pub(super) output: String,
    }

    impl ProbeResult {
        pub(super) fn failure(message: String) -> Self {
            Self {
                success: false,
                output: bounded_text(message.as_bytes()),
            }
        }
    }

    pub(super) struct Schedule {
        pub(super) spec: HealthSpec,
        started: Instant,
        pub(super) next: Instant,
        status: HealthStatus,
        failures: u32,
    }

    impl Schedule {
        pub(super) fn new(spec: HealthSpec) -> Self {
            let started = Instant::now();
            let initial_delay = if spec.start_period.is_zero() {
                spec.interval
            } else {
                spec.start_interval
            };
            Self {
                spec,
                started,
                next: started + initial_delay,
                status: HealthStatus::Starting,
                failures: 0,
            }
        }

        pub(super) fn observe(
            &mut self,
            instance: &Instance,
            generation: u64,
            began: Instant,
            result: ProbeResult,
        ) -> Result<()> {
            if result.success {
                self.status = HealthStatus::Healthy;
                self.failures = 0;
            } else if self.status != HealthStatus::Starting
                || began.duration_since(self.started) >= self.spec.start_period
            {
                self.failures = self.failures.saturating_add(1);
                if self.failures >= self.spec.retries {
                    self.status = HealthStatus::Unhealthy;
                }
            }
            let completed = Instant::now();
            let delay = if self.status == HealthStatus::Starting
                && completed.duration_since(self.started) < self.spec.start_period
            {
                self.spec.start_interval
            } else {
                self.spec.interval
            };
            self.next = completed + delay;
            instance.with_resources(|record, _| {
                if record.generation == generation && record.status == Status::Running {
                    record.health = Some(HealthView {
                        status: self.status,
                        output: result.output,
                    });
                    record.save(&instance.directory)?;
                }
                Ok(())
            })
        }
    }

    pub(super) fn read_available(
        pipe: &mut UnixStream,
        captured: &mut Vec<u8>,
        limit: usize,
    ) -> Result<bool> {
        let mut bytes = [0_u8; 4096];
        // Bound each poll so a chatty probe cannot delay cancellation.
        for _ in 0..16 {
            match pipe.read(&mut bytes) {
                Ok(0) => return Ok(true),
                Ok(count) => {
                    let retain = limit.saturating_sub(captured.len()).min(count);
                    captured.extend_from_slice(&bytes[..retain]);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    pub(super) fn bounded_text(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        text[..text.floor_char_boundary(OUTPUT_LIMIT.min(text.len()))].to_owned()
    }
}

#[cfg(target_os = "freebsd")]
mod freebsd {
    use super::*;
    use rustix::process::{WaitOptions, set_reaper_status, wait};
    use schedule::{OUTPUT_LIMIT, ProbeResult, Schedule, TICK, bounded_text, read_available};
    use std::{
        io::{BufRead, BufReader},
        os::{
            fd::{FromRawFd, OwnedFd},
            unix::{net::UnixStream, process::ExitStatusExt},
        },
        process::{Command, ExitStatus, Stdio},
    };

    const RESULT_LIMIT: usize = 32768;

    #[derive(Serialize, Deserialize)]
    struct Request {
        jid: i32,
        command: Vec<String>,
        env: Vec<String>,
        workdir: String,
        user: String,
        timeout: Duration,
    }

    pub(in crate::runtime) struct Monitor {
        schedule: Schedule,
        current: Option<(Instant, Probe)>,
    }

    impl Monitor {
        pub(in crate::runtime) fn new(spec: HealthSpec) -> Self {
            Self {
                schedule: Schedule::new(spec),
                current: None,
            }
        }

        pub(super) fn cancel(&mut self) {
            self.current = None;
        }

        pub(in crate::runtime) fn tick(
            &mut self,
            instance: &Instance,
            generation: u64,
        ) -> Result<()> {
            if let Some((began, probe)) = &mut self.current {
                let began = *began;
                let result = match probe.poll() {
                    Ok(None) => return Ok(()),
                    Ok(Some(result)) => result,
                    Err(error) => ProbeResult::failure(format!("read health probe: {error:#}")),
                };
                self.current = None;
                self.schedule.observe(instance, generation, began, result)?;
                return Ok(());
            }
            if Instant::now() < self.schedule.next {
                return Ok(());
            }

            let began = Instant::now();
            let attempt = instance.with_resources(|record, _| {
                if record.generation != generation || record.status != Status::Running {
                    return Ok(None);
                }
                let launch = record
                    .launch
                    .as_ref()
                    .context("missing health check launch")?;
                let jid = host::jail_id(&record.jail_name(), &instance.rootfs, &record.token)?;
                // Hold the action lock through the reaper's acknowledgment.
                // A numeric JID must still refer to this jail at attachment.
                Probe::start(Request {
                    jid,
                    command: self.schedule.spec.command.clone(),
                    env: launch.env.clone(),
                    workdir: launch.workdir.clone(),
                    user: launch.user.clone(),
                    timeout: self.schedule.spec.timeout,
                })
                .map(Some)
            });
            match attempt {
                Ok(Some(probe)) => self.current = Some((began, probe)),
                Ok(None) => (),
                Err(error) => self.schedule.observe(
                    instance,
                    generation,
                    began,
                    ProbeResult::failure(format!("launch health probe: {error:#}")),
                )?,
            }
            Ok(())
        }
    }

    struct Probe {
        child: Child,
        control: Option<UnixStream>,
        result: Vec<u8>,
    }

    impl Probe {
        fn start(request: Request) -> Result<Self> {
            let (control, channel) = UnixStream::pair()?;
            let handshake = request.timeout.min(Duration::from_secs(15));
            control.set_read_timeout(Some(handshake + Duration::from_secs(1)))?;
            control.set_write_timeout(Some(handshake))?;
            let child = Command::new(std::env::current_exe()?)
                .arg("__health-probe")
                .env_clear()
                .stdin(Stdio::from(OwnedFd::from(channel)))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            let mut probe = Self {
                child,
                control: Some(control),
                result: Vec::new(),
            };
            let control = probe
                .control
                .as_mut()
                .context("missing health probe channel")?;
            serde_json::to_writer(&mut *control, &request)?;
            control.write_all(b"\n")?;
            let mut ready = [0_u8; 1];
            control
                .read_exact(&mut ready)
                .context("await health probe launcher")?;
            ensure!(
                matches!(ready[0], b'R' | b'F'),
                "invalid health probe acknowledgment"
            );
            control.set_nonblocking(true)?;
            Ok(probe)
        }

        fn poll(&mut self) -> Result<Option<ProbeResult>> {
            let control = self
                .control
                .as_mut()
                .context("missing health probe channel")?;
            let done = read_available(control, &mut self.result, RESULT_LIMIT)?;
            let exit = self.child.try_wait()?;
            if done && let Some(status) = exit {
                ensure!(status.success(), "health reaper exited with {status}");
                return Ok(Some(serde_json::from_slice(&self.result)?));
            }
            Ok(None)
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            if let Some(control) = self.control.take() {
                let _ = control.shutdown(std::net::Shutdown::Both);
            }
            let _ = self.child.wait();
        }
    }

    pub fn health_probe() -> Result<i32> {
        // SAFETY: This private entry point runs in a fresh process whose stdin
        // is the socket created by Probe::start. No stdio reader also owns it.
        let mut control = UnixStream::from(unsafe { OwnedFd::from_raw_fd(0) });
        control.set_read_timeout(Some(Duration::from_secs(15)))?;
        control.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut request = Vec::new();
        BufReader::new((&mut control).take(1024 * 1024)).read_until(b'\n', &mut request)?;
        ensure!(request.last() == Some(&b'\n'), "incomplete health request");
        let request: Request = serde_json::from_slice(&request)?;
        let deadline = Instant::now()
            .checked_add(request.timeout)
            .context("health probe timeout is out of range")?;
        set_reaper_status(true)?;
        let (mut output, pipe) = UnixStream::pair()?;
        output.set_nonblocking(true)?;
        let stderr = Stdio::from(OwnedFd::from(pipe.try_clone()?));
        let stdout = Stdio::from(OwnedFd::from(pipe));
        let mut child = match launch::probe(
            request.jid,
            request.command,
            request.env,
            request.workdir,
            request.user,
            [Stdio::null(), stdout, stderr],
            request.timeout,
        ) {
            Ok(child) => child,
            Err(error) => {
                reap_all()?;
                control.write_all(b"F")?;
                serde_json::to_writer(
                    &mut control,
                    &ProbeResult::failure(format!("launch health check: {error:#}")),
                )?;
                return Ok(0);
            }
        };

        let mut bytes = Vec::new();
        let result = (|| -> Result<Option<ProbeEnd>> {
            control.write_all(b"R")?;
            control.set_nonblocking(true)?;
            wait_probe(&mut child, &mut control, &mut output, &mut bytes, deadline)
        })();
        // Kill the entire subtree even if the probe command exited normally.
        // A probe can leave background descendants running after it exits.
        reap_all()?;
        read_available(&mut output, &mut bytes, OUTPUT_LIMIT)?;
        let Some(end) = result? else {
            return Ok(0);
        };
        let details = bounded_text(&bytes);
        let result = match end {
            ProbeEnd::TimedOut => {
                ProbeResult::failure(format!("health probe timed out\n{details}"))
            }
            ProbeEnd::Exited(status) if status.success() => ProbeResult {
                success: true,
                output: details,
            },
            ProbeEnd::Exited(status) => {
                let ending = status.code().map_or_else(
                    || format!("signal {}", status.signal().unwrap_or_default()),
                    |code| format!("exit {code}"),
                );
                ProbeResult::failure(format!("health probe {ending}\n{details}"))
            }
        };
        control.set_nonblocking(false)?;
        serde_json::to_writer(&mut control, &result)?;
        Ok(0)
    }

    enum ProbeEnd {
        TimedOut,
        Exited(ExitStatus),
    }

    fn wait_probe(
        child: &mut Child,
        control: &mut UnixStream,
        output: &mut UnixStream,
        bytes: &mut Vec<u8>,
        deadline: Instant,
    ) -> Result<Option<ProbeEnd>> {
        let mut cancel = [0_u8; 1];
        loop {
            match control.read(&mut cancel) {
                Ok(_) => return Ok(None),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
            read_available(output, bytes, OUTPUT_LIMIT)?;
            if let Some(status) = child.try_wait()? {
                return Ok(Some(ProbeEnd::Exited(status)));
            }
            if Instant::now() >= deadline {
                return Ok(Some(ProbeEnd::TimedOut));
            }
            thread::sleep(TICK.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    fn reap_all() -> Result<()> {
        kill_descendants()?;
        loop {
            match wait(WaitOptions::empty()) {
                Ok(Some(_)) | Err(rustix::io::Errno::INTR) => {}
                Ok(None) | Err(rustix::io::Errno::CHILD) => return Ok(()),
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn kill_descendants() -> Result<()> {
        // FreeBSD's procctl_reaper_kill returns -1 for no failed PID. The
        // Rustix version in use interprets that sentinel as a process ID.
        #[repr(C)]
        struct ReaperKill {
            signal: libc::c_int,
            flags: libc::c_uint,
            subtree: libc::pid_t,
            killed: libc::c_uint,
            first_failed: libc::pid_t,
            pad: [libc::c_uint; 15],
        }
        let mut request = ReaperKill {
            signal: libc::SIGKILL,
            flags: 0,
            subtree: 0,
            killed: 0,
            first_failed: -1,
            pad: [0; 15],
        };
        // SAFETY: ReaperKill matches FreeBSD 15.1's procctl_reaper_kill.
        // P_PID and zero select this process and its own reaper subtree.
        let status = unsafe {
            libc::procctl(
                libc::P_PID,
                0,
                libc::PROC_REAP_KILL,
                std::ptr::from_mut(&mut request).cast(),
            )
        };
        if status < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error).context("kill health probe descendants");
            }
        }
        ensure!(
            request.first_failed <= 0,
            "could not kill health probe descendant {}",
            request.first_failed
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_budget_includes_grace_and_last_probe_timeout() -> Result<()> {
        let mut spec = HealthSpec {
            command: vec!["/bin/true".into()],
            interval: Duration::from_secs(2),
            timeout: Duration::from_secs(3),
            start_period: Duration::from_secs(5),
            start_interval: Duration::from_secs(4),
            retries: 2,
        };
        spec.validate()?;
        assert_eq!(spec.wait_budget()?, Duration::from_millis(26_400));
        assert_eq!(
            spec.wait_budget_for(ImagePlatform::DarwinArm64)?,
            Duration::from_millis(50_400)
        );
        spec.start_period = Duration::ZERO;
        assert_eq!(spec.wait_budget()?, Duration::from_millis(15_400));
        spec.interval = Duration::from_millis(1);
        spec.timeout = Duration::from_millis(1);
        assert_eq!(spec.wait_budget()?, Duration::from_millis(406));
        spec.interval = Duration::MAX;
        assert!(spec.validate().is_err());
        Ok(())
    }
}
