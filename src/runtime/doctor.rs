use anyhow::{Context, Result, ensure};
use rustix::fs::{Access, AtFlags, CWD, StatVfsMountFlags, accessat, statvfs};
use std::{fs, io, path::Path};

#[derive(Default)]
struct Report {
    failed: bool,
}

impl Report {
    fn check(&mut self, name: &str, remedy: &str, result: Result<String>) -> bool {
        match result {
            Ok(detail) => {
                println!("PASS {name}: {detail}");
                true
            }
            Err(error) => {
                println!("FAIL {name}: {error:#}. {remedy}");
                self.failed = true;
                false
            }
        }
    }
}

pub(crate) fn run(root: &Path, bridge: bool) -> i32 {
    let mut report = Report::default();
    check_frontend(&mut report);
    check_host(&mut report, bridge);
    report.check(
        "store",
        "Use --root to select a root-owned, writable store",
        store(root, crate::validate_store),
    );
    if report.failed { 125 } else { 0 }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn run_darwin(root: &Path) -> i32 {
    let mut report = Report::default();
    report.check(
        "Darwin",
        "Use a regular user on Apple Silicon macOS with the Seatbelt launcher available",
        super::darwin::check_launcher(),
    );
    check_frontend(&mut report);
    report.check(
        "macOS store",
        "Use --root to select an empty or initialized private Darwin store",
        store(root, crate::check_darwin_store),
    );
    if report.failed { 125 } else { 0 }
}

fn check_frontend(report: &mut Report) {
    report.check(
        "frontend",
        "Install the matching Shert frontend beside shert",
        (|| {
            let helper = crate::frontend::resolve()?;
            crate::build::check_frontend(&helper)
                .with_context(|| format!("probe {}", helper.display()))?;
            Ok(format!(
                "{} (build protocol v{})",
                helper.display(),
                crate::build::PROTOCOL
            ))
        })(),
    );
}

fn store(root: &Path, validate: impl FnOnce(&Path) -> Result<()>) -> Result<String> {
    let requested = std::path::absolute(root)?;
    let mut candidate = requested.as_path();
    loop {
        match fs::symlink_metadata(candidate) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                candidate = candidate.parent().context("no existing store parent")?;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", candidate.display()));
            }
        }
    }
    let existing = candidate
        .canonicalize()
        .with_context(|| format!("resolve {}", candidate.display()))?;
    if candidate == requested {
        validate(&requested)?;
    } else {
        ensure!(
            existing.is_dir(),
            "{} is not a directory",
            existing.display()
        );
    }
    ensure!(
        !statvfs(&existing)?
            .f_flag
            .contains(StatVfsMountFlags::RDONLY),
        "{} is on a read-only filesystem",
        existing.display()
    );
    accessat(
        CWD,
        &existing,
        Access::READ_OK | Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    )
    .with_context(|| {
        format!(
            "read, write and search permissions for {}",
            existing.display()
        )
    })?;
    if candidate == requested {
        Ok(existing.display().to_string())
    } else {
        Ok(format!(
            "{} can be created under {}",
            requested.display(),
            existing.display()
        ))
    }
}

#[cfg(not(target_os = "freebsd"))]
fn check_host(report: &mut Report, _: bool) {
    report.check(
        "host",
        "Run on a FreeBSD 15.1 host",
        Err(anyhow::anyhow!("found {}", std::env::consts::OS)),
    );
    println!("SKIP jail and network probes: FreeBSD host required");
}

#[cfg(target_os = "freebsd")]
fn check_host(report: &mut Report, bridge: bool) {
    let host = report.check(
        "host",
        "Run on the FreeBSD host outside a jail",
        sysctl_is("security.jail.jailed", "0"),
    );
    let root = report.check(
        "privileges",
        "Run shert doctor as root",
        (|| {
            ensure!(
                rustix::process::geteuid().is_root(),
                "jail operations require root"
            );
            Ok("running as root".into())
        })(),
    );
    if !host || !root {
        println!("SKIP jail and network probes: FreeBSD host root privileges required");
        return;
    }
    report.check(
        "jails",
        "Check that the FreeBSD jail utilities and kernel are available",
        probe(
            "/usr/sbin/jls",
            &["--libxo=json", "-d", "name", "jid"],
            |_| true,
            "jail inventory available",
        ),
    );
    report.check(
        "devfs",
        "Restore the default FreeBSD devfs ruleset 4",
        probe(
            "/sbin/devfs",
            &["rule", "-s", "4", "show"],
            |s| !s.trim().is_empty(),
            "devfs ruleset 4 loaded",
        ),
    );
    if bridge {
        check_bridge(report);
    }
}

#[cfg(target_os = "freebsd")]
fn check_bridge(report: &mut Report) {
    use super::network;
    report.check(
        "VIMAGE",
        "Use a kernel with VIMAGE",
        sysctl_is("kern.features.vimage", "1"),
    );
    report.check(
        "interface cloners",
        "Load if_bridge and if_epair and configure kld_list for boot",
        probe(
            "/sbin/ifconfig",
            &["-C"],
            |s| {
                let mut names = s.split_whitespace();
                names.clone().any(|name| name == "bridge") && names.any(|name| name == "epair")
            },
            "bridge and epair cloners available",
        ),
    );
    report.check(
        "IPv4 forwarding",
        "Enable IPv4 forwarding and set gateway_enable in rc.conf",
        sysctl_is("net.inet.ip.forwarding", "1"),
    );
    report.check(
        "IPv4 default route",
        "Configure the host IPv4 default route",
        probe(
            "/sbin/route",
            &["-n", "get", "-inet", "default"],
            |s| network::route_interface(s).is_some(),
            "IPv4 default route available",
        ),
    );
    report.check(
        "PF",
        "Enable PF and set pf_enable in rc.conf",
        probe(
            "/sbin/pfctl",
            &["-s", "info"],
            network::pf_enabled,
            "PF enabled",
        ),
    );
    report.check(
        "PF NAT anchor",
        "Add nat-anchor \"shert/*\" to pf.conf and reload PF",
        probe(
            "/sbin/pfctl",
            &["-s", "nat"],
            network::references_anchor,
            "Shert NAT anchor loaded",
        ),
    );
    report.check(
        "PF filter anchor",
        "Add anchor \"shert/*\" to pf.conf and reload PF",
        probe(
            "/sbin/pfctl",
            &["-s", "rules"],
            network::references_filter_anchor,
            "Shert filter anchor loaded",
        ),
    );
}

#[cfg(target_os = "freebsd")]
fn read(program: &str, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .env_clear()
        .output()
        .with_context(|| format!("run {program} {args:?}"))?;
    ensure!(
        output.status.success(),
        "{program} {args:?} returned {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout).with_context(|| format!("read output from {program}"))
}

#[cfg(target_os = "freebsd")]
fn sysctl_is(name: &str, expected: &str) -> Result<String> {
    let output = read("/sbin/sysctl", &["-n", name])?;
    let value = output.trim();
    ensure!(value == expected, "{name} is {value}, expected {expected}");
    Ok(format!("{name}={value}"))
}

#[cfg(target_os = "freebsd")]
fn probe(
    program: &str,
    args: &[&str],
    accept: impl FnOnce(&str) -> bool,
    detail: &str,
) -> Result<String> {
    let output = read(program, args)?;
    ensure!(
        accept(&output),
        "{program} {args:?} did not confirm {detail}"
    );
    Ok(detail.into())
}
