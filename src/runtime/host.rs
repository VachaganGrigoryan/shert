use anyhow::Result;
use std::{
    fs::File,
    net::Ipv4Addr,
    path::{Path, PathBuf},
};

pub(super) struct Mount {
    pub path: PathBuf,
    pub source: PathBuf,
    pub kind: String,
    pub fsid: [i32; 2],
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum JailState {
    Active,
    #[cfg(any(target_os = "freebsd", test))]
    Dying,
}

#[cfg(target_os = "freebsd")]
mod platform {
    use super::super::network;
    use super::*;
    use anyhow::{Context, ensure};
    use std::{
        ffi::OsStr,
        fs,
        io::{self, Write},
        mem::MaybeUninit,
        os::{
            fd::AsRawFd,
            unix::{ffi::OsStrExt, process::CommandExt},
        },
        process::{Command, Stdio},
    };

    const JAIL: &str = "/usr/sbin/jail";
    const JLS: &str = "/usr/sbin/jls";
    const IFCONFIG: &str = "/sbin/ifconfig";
    const ROUTE: &str = "/sbin/route";
    const PFCTL: &str = "/sbin/pfctl";
    const PATH: &str = "/sbin:/bin:/usr/sbin:/usr/bin:/usr/local/sbin:/usr/local/bin";

    fn command(binary: &str) -> Command {
        let mut command = Command::new(binary);
        command.env_clear().env("PATH", PATH).env("LC_ALL", "C");
        command
    }

    fn checked(command: &mut Command, lock: Option<&File>) -> Result<Vec<u8>> {
        checked_with(command, lock, None)
    }

    fn checked_with(
        command: &mut Command,
        lock: Option<&File>,
        input: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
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
        let output = match input {
            None => command.output(),
            Some(input) => (|| {
                let mut child = command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(input)?;
                }
                child.wait_with_output()
            })(),
        }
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
        vnet: Option<&str>,
        lock: &File,
    ) -> Result<()> {
        let mut path = std::ffi::OsString::from("path=");
        path.push(root);
        let mut jail = command(JAIL);
        jail.args(["-c", "-q"])
            .arg(format!("name={name}"))
            .arg(path)
            .arg(format!("host.hostname={name}"))
            .arg(format!("meta.shert_token={token}"))
            .arg("persist");
        match vnet {
            Some(interface) => jail.arg("vnet").arg(format!("vnet.interface={interface}")),
            None => jail.args(["ip4=disable", "ip6=disable"]),
        };
        checked(
            jail.args([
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

    pub(in super::super) fn jail_state(
        name: &str,
        root: &Path,
        token: &str,
    ) -> Result<Option<JailState>> {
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
            return Ok(None);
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
                "dying",
            ]),
            None,
        );
        match candidate {
            Ok(data) => parse_jails(name, root, token, &data),
            Err(_) if find_id()?.is_none() => Ok(None),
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

    pub(in super::super) fn mount_volume(
        source: Option<&Path>,
        path: &Path,
        read_only: bool,
        size: Option<u64>,
        lock: &File,
    ) -> Result<()> {
        let mut mount = command("/sbin/mount");
        if let Some(source) = source {
            mount.args(["-t", "nullfs", "-o"]);
            mount.arg(if read_only {
                "ro,nosuid,nounixbypass"
            } else {
                "nosuid,nounixbypass"
            });
            mount.arg(source);
        } else {
            mount.args(["-t", "tmpfs", "-o"]);
            mount.arg(match size {
                Some(bytes) => format!("nosuid,size={bytes}"),
                None => "nosuid".into(),
            });
            mount.arg("tmpfs");
        }
        checked(mount.arg(path), Some(lock))?;
        Ok(())
    }

    pub(in super::super) fn jail_id(name: &str, root: &Path, token: &str) -> Result<i32> {
        let data = checked(
            command(JLS).args([
                "--libxo=json",
                "-j",
                name,
                "name",
                "path",
                "meta.shert_token",
                "dying",
                "jid",
            ]),
            None,
        )?;
        ensure!(
            parse_jails(name, root, token, &data)? == Some(JailState::Active),
            "owned jail {name} is not active"
        );
        let jails = jail_table(&data)?;
        jails
            .first()
            .and_then(|jail| jail.get("jid"))
            .and_then(serde_json::Value::as_str)
            .and_then(|id| id.parse().ok())
            .filter(|id| *id > 0)
            .context("invalid jail ID")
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
                // c_char is i8 on amd64 and u8 on arm64.
                .map(|&c| u8::from_ne_bytes(c.to_ne_bytes()))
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
                        source: PathBuf::from(OsStr::from_bytes(&c_string(&record.f_mntfromname))),
                        fsid,
                    });
                }
            }
            return Ok(mounts);
        }
    }

    fn text(output: Vec<u8>) -> Result<String> {
        String::from_utf8(output).context("non-UTF-8 output from a FreeBSD utility")
    }

    fn sysctl(name: &str) -> Option<String> {
        let output = checked(command("/sbin/sysctl").args(["-n", name]), None).ok()?;
        Some(text(output).ok()?.trim().to_owned())
    }

    fn interfaces() -> Result<Vec<String>> {
        let names = text(checked(command(IFCONFIG).arg("-l"), None)?)?;
        Ok(names.split_whitespace().map(str::to_owned).collect())
    }

    /// Host prerequisites for `--network bridge`. Shert never edits pf.conf
    /// or rc.conf; each failure says what the administrator must change.
    pub(in super::super) fn check_network() -> Result<()> {
        ensure!(
            sysctl("kern.features.vimage").as_deref() == Some("1"),
            "--network bridge needs a kernel with VIMAGE (kern.features.vimage=1)"
        );
        checked(
            command("/sbin/kldload").args(["-n", "if_bridge", "if_epair", "pf"]),
            None,
        )
        .context(
            "--network bridge needs the if_bridge, if_epair and pf kernel modules \
             (add them to kld_list in /etc/rc.conf)",
        )?;
        ensure!(
            sysctl("net.inet.ip.forwarding").as_deref() == Some("1"),
            "--network bridge needs IPv4 forwarding: run `sysctl net.inet.ip.forwarding=1` \
             and set gateway_enable=\"YES\" in /etc/rc.conf"
        );
        let info = checked(command(PFCTL).args(["-s", "info"]), None)
            .and_then(text)
            .unwrap_or_default();
        ensure!(
            network::pf_enabled(&info),
            "--network bridge needs pf enabled: run `pfctl -e` (or `service pf onestart`) \
             and set pf_enable=\"YES\" in /etc/rc.conf"
        );
        let nat = text(checked(command(PFCTL).args(["-s", "nat"]), None)?)?;
        ensure!(
            network::references_anchor(&nat),
            "--network bridge needs the main pf ruleset to contain `nat-anchor \"shert/*\"`: \
             add it to /etc/pf.conf and reload with `pfctl -f /etc/pf.conf`"
        );
        Ok(())
    }

    /// Create or reuse bridge shert0 and load the NAT anchor. The caller
    /// holds the store-wide network lock.
    pub(in super::super) fn ensure_shared(lock: &File) -> Result<()> {
        let bridge = network::BRIDGE;
        if !interfaces()?.iter().any(|name| name == bridge) {
            checked(
                command(IFCONFIG).args(["bridge", "create", "name", bridge]),
                Some(lock),
            )?;
        }
        let (is_bridge, has_gateway) =
            network::bridge_state(&text(checked(command(IFCONFIG).arg(bridge), None)?)?);
        ensure!(is_bridge, "interface {bridge} exists but is not a bridge");
        if !has_gateway {
            checked(
                command(IFCONFIG)
                    .args([bridge, "inet"])
                    .arg(format!("{}/16", network::GATEWAY))
                    .arg("alias"),
                Some(lock),
            )?;
        }
        checked(command(IFCONFIG).args([bridge, "up"]), Some(lock))?;
        let route = checked(command(ROUTE).args(["-n", "get", "-inet", "default"]), None)
            .context("--network bridge needs an IPv4 default route for NAT egress")?;
        let route = text(route)?;
        let egress =
            network::route_interface(&route).context("the default route has no interface")?;
        checked_with(
            command(PFCTL).args(["-a", network::NAT_ANCHOR, "-f", "-"]),
            Some(lock),
            Some(network::nat_rule(egress)?.as_bytes()),
        )?;
        Ok(())
    }

    /// Create an epair whose host side carries the ownership description.
    pub(in super::super) fn create_epair(token: &str, lock: &File) -> Result<String> {
        let output = checked(
            command(IFCONFIG)
                .args(["epair", "create", "description"])
                .arg(network::owner_description(token))
                .arg("up"),
            Some(lock),
        )?;
        network::epair_name(&text(output)?)
    }

    pub(in super::super) fn attach_epair(name: &str, lock: &File) -> Result<()> {
        checked(
            command(IFCONFIG).args([network::BRIDGE, "addm", name]),
            Some(lock),
        )?;
        Ok(())
    }

    pub(in super::super) fn owns_epair(name: &str, token: &str) -> Result<bool> {
        let present = || -> Result<bool> { Ok(interfaces()?.iter().any(|known| known == name)) };
        if !present()? {
            return Ok(false);
        }
        match checked(command(IFCONFIG).arg(name), None) {
            Ok(output) => Ok(network::description(&text(output)?)
                == Some(network::owner_description(token).as_str())),
            Err(_) if !present()? => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Host-side epairs tagged with this token, for a creation that was
    /// journaled as pending before its name was known.
    pub(in super::super) fn owned_epairs(token: &str) -> Result<Vec<String>> {
        let mut owned = Vec::new();
        for name in interfaces()? {
            if network::is_epair_a(&name) && owns_epair(&name, token)? {
                owned.push(name);
            }
        }
        Ok(owned)
    }

    pub(in super::super) fn destroy_epair(name: &str, lock: &File) -> Result<()> {
        checked(command(IFCONFIG).args([name, "destroy"]), Some(lock))?;
        Ok(())
    }

    /// Configure the jail's interfaces with the host's `ifconfig -j` and
    /// `route -j`, so setup never runs an image binary as root.
    pub(in super::super) fn configure_jail_network(
        jail: &str,
        interface: &str,
        address: Ipv4Addr,
        lock: &File,
    ) -> Result<()> {
        let address = format!("{address}/16");
        let gateway = network::GATEWAY.to_string();
        for arguments in [
            [interface, "inet", address.as_str(), "up"],
            ["lo0", "inet", "127.0.0.1/8", "up"],
        ] {
            checked(
                command(IFCONFIG).args(["-j", jail]).args(arguments),
                Some(lock),
            )?;
        }
        checked(
            command(ROUTE).args(["-j", jail, "-q", "add", "default", gateway.as_str()]),
            Some(lock),
        )?;
        Ok(())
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
fn parse_jails(name: &str, root: &Path, token: &str, data: &[u8]) -> Result<Option<JailState>> {
    use anyhow::{bail, ensure};
    use serde_json::Value;
    let mut found = None;
    for jail in jail_table(data)? {
        if jail.get("name").and_then(Value::as_str) == Some(name) {
            let path = jail.get("path").and_then(Value::as_str).map(Path::new);
            let owner = jail.get("meta.shert_token").and_then(Value::as_str);
            ensure!(
                found.is_none() && path == Some(root) && owner == Some(token),
                "jail {name} exists with different ownership"
            );
            found = Some(match jail.get("dying").and_then(Value::as_str) {
                Some("false") => JailState::Active,
                Some("true") => JailState::Dying,
                _ => bail!("invalid FreeBSD jail state for {name}"),
            });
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

    pub(in super::super) fn create_jail(
        _: &str,
        _: &str,
        _: &Path,
        _: Option<&str>,
        _: &File,
    ) -> Result<()> {
        bail!("jail execution requires FreeBSD 15.1")
    }

    pub(in super::super) fn check_network() -> Result<()> {
        bail!("bridge networking requires FreeBSD 15.1")
    }

    pub(in super::super) fn ensure_shared(_: &File) -> Result<()> {
        bail!("bridge networking requires FreeBSD 15.1")
    }

    pub(in super::super) fn create_epair(_: &str, _: &File) -> Result<String> {
        bail!("bridge networking requires FreeBSD 15.1")
    }

    pub(in super::super) fn attach_epair(_: &str, _: &File) -> Result<()> {
        bail!("bridge networking requires FreeBSD 15.1")
    }

    pub(in super::super) fn owns_epair(_: &str, _: &str) -> Result<bool> {
        bail!("bridge network cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn owned_epairs(_: &str) -> Result<Vec<String>> {
        bail!("bridge network cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn destroy_epair(_: &str, _: &File) -> Result<()> {
        bail!("bridge network cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn configure_jail_network(
        _: &str,
        _: &str,
        _: Ipv4Addr,
        _: &File,
    ) -> Result<()> {
        bail!("bridge networking requires FreeBSD 15.1")
    }

    pub(in super::super) fn jail_state(_: &str, _: &Path, _: &str) -> Result<Option<JailState>> {
        bail!("jail cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn ensure_no_jails(_: &Path) -> Result<()> {
        Ok(())
    }

    pub(in super::super) fn stop_jail(_: &Path, _: &str, _: &File) -> Result<()> {
        bail!("jail cleanup requires FreeBSD 15.1")
    }

    pub(in super::super) fn mount_volume(
        _: Option<&Path>,
        _: &Path,
        _: bool,
        _: Option<u64>,
        _: &File,
    ) -> Result<()> {
        bail!("jail mounting requires FreeBSD 15.1")
    }

    pub(in super::super) fn jail_id(_: &str, _: &Path, _: &str) -> Result<i32> {
        bail!("jail execution requires FreeBSD 15.1")
    }

    pub(in super::super) fn clear_flags(_: &Path) -> Result<()> {
        Ok(())
    }

    pub(in super::super) fn mounts_in(_: &Path) -> Result<Vec<Mount>> {
        Ok(Vec::new())
    }
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
use std::{
    io,
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
static SIGNALLED: AtomicBool = AtomicBool::new(false);
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
extern "C" fn signal_handler(_: libc::c_int) {
    SIGNALLED.store(true, Ordering::Relaxed);
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
pub(super) struct Signals(Vec<(libc::c_int, libc::sigaction)>);

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
impl Signals {
    pub(super) fn install() -> Result<Self> {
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

    pub(super) fn pending(&self) -> bool {
        SIGNALLED.load(Ordering::Relaxed)
    }
}

#[cfg(any(target_os = "freebsd", target_os = "macos"))]
impl Drop for Signals {
    fn drop(&mut self) {
        for (signum, action) in &self.0 {
            // SAFETY: this restores the initialized action returned by
            // sigaction for the same signal before the workload started.
            unsafe { libc::sigaction(*signum, action, std::ptr::null_mut()) };
        }
    }
}

#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
pub(super) struct Signals;

#[cfg(not(any(target_os = "freebsd", target_os = "macos")))]
impl Signals {
    pub(super) fn install() -> Result<Self> {
        bail!("jail execution requires FreeBSD 15.1")
    }

    pub(super) fn pending(&self) -> bool {
        false
    }
}

pub(super) use platform::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_matching_path_and_token() -> Result<()> {
        let list = br#"{"jail-information":{"jail":[{"name":"other","path":"/somewhere"},{"name":"shert-a","path":"/store/a","meta.shert_token":"secret","dying":"false"},{"name":"shert-dying","path":"/store/a","meta.shert_token":"secret","dying":"true"}]}}"#;
        let root = Path::new("/store/a");
        assert_eq!(
            parse_jails("shert-a", root, "secret", list)?,
            Some(JailState::Active)
        );
        assert_eq!(
            parse_jails("shert-dying", root, "secret", list)?,
            Some(JailState::Dying)
        );
        assert_eq!(parse_jails("shert-b", root, "secret", list)?, None);
        assert!(parse_jails("shert-a", Path::new("/store/b"), "secret", list).is_err());
        assert!(parse_jails("shert-a", Path::new("/store/a"), "wrong", list).is_err());
        Ok(())
    }
}
