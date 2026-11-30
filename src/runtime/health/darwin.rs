use super::*;
use crate::runtime::{darwin as launcher, lifecycle::PayloadSpec};
use schedule::{OUTPUT_LIMIT, ProbeResult, Schedule, TICK, bounded_text, read_available};
use std::{
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::Stdio,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
};

pub(in crate::runtime) struct DarwinMonitor {
    schedule: Schedule,
    current: Option<(Instant, Probe)>,
}

impl DarwinMonitor {
    pub(in crate::runtime) fn new(spec: HealthSpec) -> Self {
        Self {
            schedule: Schedule::new(spec),
            current: None,
        }
    }

    pub(in crate::runtime) fn cancel(&mut self) {
        self.current = None;
    }

    pub(in crate::runtime) fn tick(&mut self, instance: &Instance, generation: u64) -> Result<()> {
        if let Some((began, probe)) = &self.current {
            let result = match probe.result.try_recv() {
                Ok(result) => result?,
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => bail!("Darwin health probe worker exited"),
            };
            let began = *began;
            self.current = None;
            if let Some(result) = result {
                self.schedule.observe(instance, generation, began, result)?;
            }
            return Ok(());
        }
        let began = Instant::now();
        if began < self.schedule.next {
            return Ok(());
        }
        match Probe::start(instance, generation, &self.schedule.spec, began) {
            Ok(probe) => self.current = Some((began, probe)),
            Err(error) => self.schedule.observe(
                instance,
                generation,
                began,
                ProbeResult::failure(format!("launch health check: {error:#}")),
            )?,
        }
        Ok(())
    }
}

struct Probe {
    // The receiver disconnects even if the supervisor drops the monitor early.
    _owner: Sender<()>,
    result: Receiver<Result<Option<ProbeResult>>>,
}

impl Probe {
    fn start(
        instance: &Instance,
        generation: u64,
        spec: &HealthSpec,
        began: Instant,
    ) -> Result<Self> {
        let directory = instance.directory.clone();
        let rootfs = instance.rootfs.clone();
        let id = instance.id.clone();
        let command = spec.command.clone();
        let deadline = began
            .checked_add(spec.timeout)
            .context("Darwin health probe timeout is out of range")?;
        let (owner, cancel) = mpsc::channel();
        let (finish, result) = mpsc::channel();
        thread::Builder::new()
            .name("shert-darwin-health".into())
            .spawn(move || {
                let result = (|| {
                    let (mut output, pipe) = UnixStream::pair()?;
                    output.set_nonblocking(true)?;
                    let stderr = Stdio::from(OwnedFd::from(pipe.try_clone()?));
                    let stdout = Stdio::from(OwnedFd::from(pipe));
                    let guard = {
                        let _action = action_lock(&directory)?;
                        let record = container_record(&directory, &id)?;
                        if record.generation != generation
                            || record.status != Status::Running
                            || cancelled(&cancel)
                        {
                            return Ok(None);
                        }
                        if Instant::now() >= deadline {
                            return Ok(Some(ProbeResult::failure("health probe timed out".into())));
                        }
                        let launch = record
                            .launch
                            .context("missing Darwin health check launch")?;
                        let payload = PayloadSpec {
                            command: &command,
                            env: &launch.env,
                            workdir: &launch.workdir,
                            user: &launch.user,
                            mounts: &launch.mounts,
                            interactive: false,
                            tty: false,
                        };
                        // Register the guardian before releasing the generation lock.
                        // Stop either sees its journal or precedes this admission.
                        launcher::begin_spawn(
                            &directory,
                            &rootfs,
                            &payload,
                            [Stdio::null(), stdout, stderr],
                            Kind::Container,
                            None,
                        )
                    };
                    match guard {
                        Ok(guard) => run_probe(guard, &mut output, &cancel, deadline),
                        Err(error) if error.is::<launcher::CleanupPending>() => Err(error),
                        Err(error) => Ok(Some(ProbeResult::failure(format!(
                            "launch health check: {error:#}"
                        )))),
                    }
                })();
                let _ = finish.send(result);
            })?;
        Ok(Self {
            _owner: owner,
            result,
        })
    }
}

fn cancelled(cancel: &Receiver<()>) -> bool {
    !matches!(cancel.try_recv(), Err(TryRecvError::Empty))
}

enum End {
    Cancelled,
    Failure(String),
}

fn run_probe(
    mut guard: launcher::Guard,
    output: &mut UnixStream,
    cancel: &Receiver<()>,
    deadline: Instant,
) -> Result<Option<ProbeResult>> {
    let mut bytes = Vec::new();
    let mut ready = false;
    let mut ending = None;
    loop {
        if ending.is_none() {
            let now = Instant::now();
            let reason = if cancelled(cancel) {
                Some(End::Cancelled)
            } else if now >= deadline {
                Some(End::Failure("health probe timed out".into()))
            } else if !ready {
                match guard.poll_ready() {
                    Ok(started) => {
                        ready = started;
                        None
                    }
                    Err(error) => Some(End::Failure(format!("launch health check: {error:#}"))),
                }
            } else {
                None
            };
            if let Some(reason) = reason {
                let _ = guard.stop();
                ending = Some((reason, now + DARWIN_DRAIN_BUDGET));
            }
        }
        if let Err(error) = read_available(output, &mut bytes, OUTPUT_LIMIT)
            && ending.is_none()
        {
            let _ = guard.stop();
            ending = Some((
                End::Failure(format!("read health probe: {error:#}")),
                Instant::now() + DARWIN_DRAIN_BUDGET,
            ));
        }
        if let Some(status) = guard.child.try_wait()? {
            guard.ensure_drained()?;
            // A drained guardian has no surviving writers. Read any final
            // bytes it wrote between the nonblocking poll and the exit.
            if bytes.len() < OUTPUT_LIMIT {
                read_available(output, &mut bytes, OUTPUT_LIMIT)?;
            }
            let details = bounded_text(&bytes);
            return Ok(match ending {
                Some((End::Cancelled, _)) => None,
                Some((End::Failure(error), _)) => {
                    Some(ProbeResult::failure(format!("{error}\n{details}")))
                }
                None if ready && status.success() => Some(ProbeResult {
                    success: true,
                    output: details,
                }),
                None => Some(ProbeResult::failure(format!(
                    "health probe {status}\n{details}"
                ))),
            });
        }
        let wait_until = match &ending {
            Some((_, drain_deadline)) => {
                ensure!(
                    Instant::now() < *drain_deadline,
                    "Darwin health probe cleanup pending"
                );
                *drain_deadline
            }
            None => deadline,
        };
        thread::sleep(TICK.min(wait_until.saturating_duration_since(Instant::now())));
    }
}
