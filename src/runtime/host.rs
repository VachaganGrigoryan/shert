use super::Kind;
use anyhow::Result;
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Child,
};

pub(super) struct Mount {
    pub path: PathBuf,
    pub kind: String,
    pub fsid: [i32; 2],
}

#[cfg(target_os = "freebsd")]
mod platform {
    use super::*;
    use anyhow::{Context, ensure};
    use std::{
        ffi::OsStr,
        fs, io,
        mem::MaybeUninit,
        os::{
            fd::AsRawFd,
            unix::{ffi::OsStrExt, process::CommandExt},
        },
        process::{Command, Stdio},
        sync::atomic::{AtomicBool, Ordering},
    };

    const JAIL: &str = "/usr/sbin/jail";
    const JEXEC: &str = "/usr/sbin/jexec";
    const JLS: &str = "/usr/sbin/jls";
    const PATH: &str = "/sbin:/bin:/usr/sbin:/usr/bin:/usr/local/sbin:/usr/local/bin";

    fn command(binary: &str) -> Command {
        let mut command = Command::new(binary);
        command.env_clear().env("PATH", PATH).env("LC_ALL", "C");
        command
    }

    fn checked(command: &mut Command, lock: Option<&File>) -> Result<Vec<u8>> {
        if let Some(lock) = lock {
            let fd = lock.as_raw_fd();
            // SAFETY: pre_exec runs in the child between fork and exec. The
            // closure calls only async-signal-safe fcntl and propagates errno.
            // Inheriting this descriptor holds the lock if Shert dies before
            // the privileged jail/mount utility finishes a host mutation.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let output = command
            .output()
            .with_context(|| format!("launch {:?}", command.get_program()))?;
        ensure!(
            output.status.success(),
            "{:?} returned {}: {}",
            command.get_program(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    }

    pub(in super::super) fn mount_devfs(path: &Path, lock: &File) -> Result<()> {
        let rules = checked(
            command("/sbin/devfs").args(["rule", "-s", "4", "show"]),
            None,
        )?;
        ensure!(
            !rules.is_empty(),
            "the FreeBSD default devfs ruleset 4 is required"
        );
        checked(
            command("/sbin/mount")
                .args(["-t", "devfs", "-oruleset=4", "."])
                .arg(path),
            Some(lock),
        )?;
        ensure!(
            path.join("null").try_exists()?
                && path.join("zero").try_exists()?
                && !path.join("mem").try_exists()?
                && !path.join("kmem").try_exists()?
                && !path.join("pci").try_exists()?,
            "the FreeBSD devfs ruleset did not expose the expected restricted device set"
        );
        Ok(())
    }

    pub(in super::super) fn unmount_devfs(path: &Path, lock: &File) -> Result<()> {
        checked(command("/sbin/umount").arg(path), Some(lock))?;
        Ok(())
    }

    pub(in super::super) fn create_jail(
        name: &str,
        token: &str,
        root: &Path,
        lock: &File,
    ) -> Result<()> {
        let mut path = std::ffi::OsString::from("path=");
        path.push(root);
        checked(
            command(JAIL)
                .args(["-c", "-q"])
                .arg(format!("name={name}"))
                .arg(path)
                .arg(format!("host.hostname={name}"))
                .arg(format!("meta.shert_token={token}"))
                .args([
                    "persist",
                    "ip4=disable",
                    "ip6=disable",
                    "devfs_ruleset=4",
                    "enforce_statfs=2",
                    "children.max=0",
                    "allow.mount=0",
                    "allow.raw_sockets=0",
                    "allow.set_hostname=0",
                    "allow.reserved_ports=0",
                ]),
            Some(lock),
        )?;
        Ok(())
    }

    pub(in super::super) fn owns_jail(name: &str, root: &Path, token: &str) -> Result<bool> {
        let find_id = || -> Result<Option<i32>> {
            let data = checked(
                command(JLS).args(["--libxo=json", "-d", "name", "jid"]),
                None,
            )?;
            jail_table(&data)?
                .iter()
                .find(|jail| jail.get("name").and_then(serde_json::Value::as_str) == Some(name))
                .map(|jail| {
                    jail.get("jid")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|id| id.parse::<i32>().ok())
                        .filter(|id| *id > 0)
                        .context("invalid FreeBSD jail ID")
                })
                .transpose()
        };
        let Some(id) = find_id()? else {
            return Ok(false);
        };
        // Foreign jails can lack the custom parameter. Request it only on
        // the candidate jail. A dying jail may only be addressable by JID.
        let candidate = checked(
            command(JLS).args([
                "--libxo=json",
                "-d",
                "-j",
                &id.to_string(),
                "name",
                "path",
                "meta.shert_token",
            ]),
            None,
        );
        match candidate {
            Ok(data) => parse_jails(name, root, token, &data),
            Err(_) if find_id()?.is_none() => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(in super::super) fn ensure_no_jails(root: &Path) -> Result<()> {
        let data = checked(
            command(JLS).args(["--libxo=json", "-d", "name", "path"]),
            None,
        )?;
        for jail in jail_table(&data)? {
            let path = jail
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(Path::new)
                .context("missing FreeBSD jail root")?;
            ensure!(
                !path.starts_with(root),
                "refusing to modify {} while another jail uses {}",
                root.display(),
                path.display()
            );
        }
        Ok(())
    }

    pub(in super::super) fn stop_jail(directory: &Path, name: &str, lock: &File) -> Result<()> {
        let config = directory.join("stop.conf");
        fs::write(&config, format!("{name} {{ stop.timeout = 10; }}\n"))?;
        checked(
            command(JAIL).args(["-r", "-q", "-f"]).arg(config).arg(name),
            Some(lock),
        )?;
        Ok(())
    }

    pub(in super::super) fn execute(
        name: &str,
        payload: &[String],
        env: &[String],
        workdir: &str,
        kind: Kind,
    ) -> Result<Child> {
        let mut launch = command(JEXEC);
        launch
            .args(["-d", workdir, name, "/usr/bin/env", "-i", "--"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if kind == Kind::Build {
                Stdio::null()
            } else {
                Stdio::inherit()
            });
        if !env.iter().any(|entry| entry.starts_with("PATH=")) {
            launch.arg(format!("PATH={PATH}"));
        }
        for entry in env {
            ensure!(
                entry
                    .split_once('=')
                    .is_some_and(|(key, _)| !key.is_empty()),
                "invalid image environment entry"
            );
            launch.arg(entry);
        }
        // env treats any word with '=' as an assignment. A fixed script
        // passes such executable names through the command boundary unchanged.
        if payload[0].contains('=') {
            launch.args(["/bin/sh", "-c", "exec -- \"$@\"", "sh"]);
        }
        launch.args(payload);
        launch.spawn().context("start jailed workload")
    }

    pub(in super::super) fn clear_flags(path: &Path) -> Result<()> {
        checked(
            command("/bin/chflags")
                .args(["-R", "-P", "-x", "0"])
                .arg(path),
            None,
        )?;
        Ok(())
    }

    pub(in super::super) fn mounts_in(path: &Path) -> Result<Vec<Mount>> {
        fn c_string(value: &[libc::c_char]) -> Vec<u8> {
            value
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect()
        }
        // SAFETY: NULL with size zero is the getfsstat sizing query.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        ensure!(
            count > 0,
            "read FreeBSD mount table: {}",
            io::Error::last_os_error()
        );
        let mut capacity = count as usize + 16;
        loop {
            let mut records = vec![MaybeUninit::<libc::statfs>::uninit(); capacity];
            let bytes = (records.len() * std::mem::size_of::<libc::statfs>()) as libc::c_long;
            // SAFETY: records is a valid buffer of bytes, correctly aligned
            // for statfs, and sized for the maximum number of kernel writes.
            let used =
                unsafe { libc::getfsstat(records.as_mut_ptr().cast(), bytes, libc::MNT_NOWAIT) };
            ensure!(
                used >= 0,
                "read FreeBSD mount table: {}",
                io::Error::last_os_error()
            );
            if used as usize >= capacity {
                capacity *= 2;
                continue;
            }
            let mut mounts = Vec::new();
            for record in records.into_iter().take(used as usize) {
                // SAFETY: getfsstat initialized the first used records.
                let record = unsafe { record.assume_init() };
                let name = c_string(&record.f_mntonname);
                let mount_path = Path::new(OsStr::from_bytes(&name));
                if mount_path.starts_with(path) {
                    // SAFETY: FreeBSD fsid_t contains two 32-bit integers;
                    // all of their bit patterns are valid i32 values.
                    let fsid =
                        unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(record.f_fsid) };
                    mounts.push(Mount {
                        path: mount_path.to_owned(),
                        kind: String::from_utf8(c_string(&record.f_fstypename))?,
                        fsid,
                    });
                }
            }
            return Ok(mounts);
        }
    }

    static SIGNALLED: AtomicBool = AtomicBool::new(false);
    extern "C" fn signal_handler(_: libc::c_int) {
        SIGNALLED.store(true, Ordering::Relaxed);
    }

    pub(in super::super) struct Signals(Vec<(libc::c_int, libc::sigaction)>);

    impl Signals {
        pub(in super::super) fn install() -> Result<Self> {
            SIGNALLED.store(false, Ordering::Relaxed);
            let mut guard = Self(Vec::new());
            for signum in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: zero is a valid initial representation for sa_flags
                // and the mask, which sigemptyset initializes before use.
                let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
                action.sa_sigaction = signal_handler as *const () as libc::sighandler_t;
                let mut old = MaybeUninit::<libc::sigaction>::uninit();
                // SAFETY: both pointers refer to appropriately sized local
                // storage, and signal_handler is an extern C function.
                unsafe {
                    libc::sigemptyset(&mut action.sa_mask);
                    if libc::sigaction(signum, &action, old.as_mut_ptr()) == -1 {
                        return Err(io::Error::last_os_error().into());
                    }
                    guard.0.push((signum, old.assume_init()));
                }
            }
            Ok(guard)
        }

        pub(in super::super) fn pending(&self) -> bool {
            SIGNALLED.load(Ordering::Relaxed)
        }
    }

    impl Drop for Signals {
        fn drop(&mut self) {
            for (signum, action) in &self.0 {
                // SAFETY: this restores the initialized action returned by
                // sigaction for the same signal before the workload started.
                unsafe { libc::sigaction(*signum, action, std::ptr::null_mut()) };
            }
        }
    }
}

#[cfg(any(target_os = "freebsd", test))]
fn jail_table(data: &[u8]) -> Result<Vec<serde_json::Value>> {
    use anyhow::Context;
    use serde_json::Value;
    let mut decoded: Value = serde_json::from_slice(data).context("decode FreeBSD jail table")?;
    let information = decoded
        .get_mut("jail-information")
        .and_then(Value::as_object_mut)
        .context("invalid FreeBSD jail table")?;
    match information.remove("jail") {
        None => Ok(Vec::new()),
        Some(Value::Array(jails)) => Ok(jails),
        _ => anyhow::bail!("invalid FreeBSD jail list"),
    }
}

#[cfg(any(target_os = "freebsd", test))]
fn parse_jails(name: &str, root: &Path, token: &str, data: &[u8]) -> Result<bool> {
    use anyhow::ensure;
    use serde_json::Value;
    let mut found = false;
    for jail in jail_table(data)? {
        if jail.get("name").and_then(Value::as_str) == Some(name) {
            let path = jail.get("path").and_then(Value::as_str).map(Path::new);
            let owner = jail.get("meta.shert_token").and_then(Value::as_str);
            ensure!(
                !found && path == Some(root) && owner == Some(token),
                "jail {name} exists with different ownership"
            );
            found = true;
        }
    }
    Ok(found)
}

#[cfg(not(target_os = "freebsd"))]
mod platform {
    use super::*;
    use anyhow::bail;

    pub(in super::super) fn mount_devfs(_: &Path, _: &File) -> Result<()> {
        bail!("jail execution requires FreeBSD 15.1")
    }

    pub(in super::super) fn unmount_devfs(_: &Path, _: &File) -> Result<()> {
        bail!("jail cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn create_jail(_: &str, _: &str, _: &Path, _: &File) -> Result<()> {
        bail!("jail execution requires FreeBSD 15.1")
    }

    pub(in super::super) fn owns_jail(_: &str, _: &Path, _: &str) -> Result<bool> {
        bail!("jail cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn ensure_no_jails(_: &Path) -> Result<()> {
        Ok(())
    }

    pub(in super::super) fn stop_jail(_: &Path, _: &str, _: &File) -> Result<()> {
        bail!("jail cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn execute(
        _: &str,
        _: &[String],
        _: &[String],
        _: &str,
        _: Kind,
    ) -> Result<Child> {
        bail!("jail execution requires FreeBSD 15.1")
    }

    pub(in super::super) fn clear_flags(_: &Path) -> Result<()> {
        Ok(())
    }

    pub(in super::super) fn mounts_in(_: &Path) -> Result<Vec<Mount>> {
        Ok(Vec::new())
    }

    pub(in super::super) struct Signals;

    impl Signals {
        pub(in super::super) fn install() -> Result<Self> {
            bail!("jail execution requires FreeBSD 15.1")
        }

        pub(in super::super) fn pending(&self) -> bool {
            false
        }
    }
}

pub(super) use platform::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_matching_path_and_token() -> Result<()> {
        let list = br#"{"jail-information":{"jail":[{"name":"other","path":"/somewhere"},{"name":"shert-a","path":"/store/a","meta.shert_token":"secret"}]}}"#;
        assert!(parse_jails(
            "shert-a",
            Path::new("/store/a"),
            "secret",
            list
        )?);
        assert!(!parse_jails(
            "shert-b",
            Path::new("/store/a"),
            "secret",
            list
        )?);
        assert!(parse_jails("shert-a", Path::new("/store/b"), "secret", list).is_err());
        assert!(parse_jails("shert-a", Path::new("/store/a"), "wrong", list).is_err());
        Ok(())
    }
}
