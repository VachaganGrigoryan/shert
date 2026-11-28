//! Opt-in VNET bridge networking: pure host-output parsing, address
//! allocation and the symlink-safe `/etc/resolv.conf` injection used by
//! `--network bridge`. Host mutations live in `host.rs`.

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{AtFlags, Mode, OFlags, Timespec, Timestamps, UTIME_OMIT, futimens, openat, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::collections::HashSet;
use std::{
    fs::{self, File, Permissions},
    io::{self, Write},
    net::Ipv4Addr,
    os::unix::fs::{MetadataExt, PermissionsExt, fchown},
    path::Path,
};

/// How an instance's jail reaches the network.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Network {
    /// No network stack (`ip4=disable ip6=disable`), the M1 behavior.
    #[default]
    None,
    /// A VNET jail on bridge `shert0` behind pf NAT. An empty `dns` list
    /// uses the host's non-loopback IPv4 nameservers.
    Bridge { dns: Vec<Ipv4Addr> },
    Managed {
        name: String,
        dns: Vec<Ipv4Addr>,
        ports: Vec<super::managed::Port>,
    },
}

pub(super) const BRIDGE: &str = "shert0";
pub(super) const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 88, 0, 1);
#[cfg(target_os = "freebsd")]
pub(super) const NAT_ANCHOR: &str = "shert/nat";
#[cfg(any(target_os = "freebsd", test))]
const ANCHOR_REFERENCE: &str = "nat-anchor \"shert/*\"";
#[cfg(test)]
const FIRST: Ipv4Addr = Ipv4Addr::new(10, 88, 0, 2);
#[cfg(test)]
const LAST: Ipv4Addr = Ipv4Addr::new(10, 88, 255, 254);

/// Lowest free address in 10.88.0.2–10.88.255.254.
#[cfg(test)]
pub(super) fn allocate(used: &HashSet<Ipv4Addr>) -> Option<Ipv4Addr> {
    (u32::from(FIRST)..=u32::from(LAST))
        .map(Ipv4Addr::from)
        .find(|address| !used.contains(address))
}

#[cfg(any(target_os = "freebsd", test))]
pub(super) fn owner_description(token: &str) -> String {
    format!("shert:{token}")
}

/// The `description:` of a single-interface `ifconfig NAME` listing.
pub(super) fn description(ifconfig: &str) -> Option<&str> {
    ifconfig
        .lines()
        .find_map(|line| line.trim().strip_prefix("description: "))
}

/// Whether `ifconfig NAME` shows a bridge, and whether it carries the gateway.
#[cfg(any(target_os = "freebsd", test))]
pub(super) fn bridge_state(ifconfig: &str) -> (bool, bool) {
    let gateway = format!("inet {GATEWAY} netmask 0xffff0000");
    let mut lines = ifconfig.lines().map(str::trim);
    let bridge = lines.clone().any(|line| {
        line.strip_prefix("groups:")
            .is_some_and(|groups| groups.split_whitespace().any(|group| group == "bridge"))
    });
    (bridge, lines.any(|line| line.starts_with(&gateway)))
}

/// The interface of `route -n get -inet default`.
pub(super) fn route_interface(route: &str) -> Option<&str> {
    route
        .lines()
        .find_map(|line| line.trim().strip_prefix("interface:"))
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

#[cfg(any(target_os = "freebsd", test))]
fn valid_interface(name: &str) -> bool {
    (1..16).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_'))
}

#[cfg(any(target_os = "freebsd", test))]
pub(super) fn nat_rule(egress: &str) -> Result<String> {
    ensure!(
        valid_interface(egress),
        "unexpected default route interface {egress:?}"
    );
    Ok(format!(
        "nat on {egress} inet from 10.88.0.0/16 to any -> ({egress})\n"
    ))
}

/// Whether `pfctl -s nat` shows the main ruleset evaluating `shert/*`.
#[cfg(any(target_os = "freebsd", test))]
pub(super) fn references_anchor(nat: &str) -> bool {
    nat.lines().any(|line| {
        line.trim()
            .strip_prefix(ANCHOR_REFERENCE)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

pub(super) fn references_filter_anchor(rules: &str) -> bool {
    rules.lines().any(|line| {
        line.trim()
            .strip_prefix("anchor \"shert/*\"")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })
}

/// Whether `pfctl -s info` reports pf as enabled.
#[cfg(any(target_os = "freebsd", test))]
pub(super) fn pf_enabled(info: &str) -> bool {
    info.lines()
        .any(|line| line.trim().starts_with("Status: Enabled"))
}

/// `epairNa` printed by `ifconfig epair create`.
#[cfg(any(target_os = "freebsd", test))]
pub(super) fn epair_name(output: &str) -> Result<String> {
    let name = output.trim();
    ensure!(is_epair_a(name), "unexpected epair name {name:?}");
    Ok(name.to_owned())
}

#[cfg(any(target_os = "freebsd", test))]
pub(super) fn is_epair_a(name: &str) -> bool {
    name.strip_prefix("epair")
        .and_then(|rest| rest.strip_suffix('a'))
        .is_some_and(|unit| !unit.is_empty() && unit.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The jail side of an epair.
pub(super) fn peer(a_side: &str) -> String {
    let mut name = a_side.to_owned();
    name.pop();
    name.push('b');
    name
}

/// Non-loopback IPv4 `nameserver` entries; the jail has no IPv6.
pub(super) fn parse_nameservers(resolv: &str) -> Vec<Ipv4Addr> {
    resolv
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("nameserver"))
                .then(|| words.next()?.parse::<Ipv4Addr>().ok())
                .flatten()
        })
        .filter(|address| !address.is_loopback() && !address.is_unspecified())
        .collect()
}

pub(super) fn nameservers(explicit: &[Ipv4Addr]) -> Result<Vec<Ipv4Addr>> {
    if !explicit.is_empty() {
        ensure!(
            explicit
                .iter()
                .all(|address| !address.is_loopback() && !address.is_unspecified()),
            "--dns needs addresses reachable from the jail, not loopback"
        );
        return Ok(explicit.to_vec());
    }
    let host = match fs::read_to_string("/etc/resolv.conf") {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("read host /etc/resolv.conf"),
    };
    let servers = parse_nameservers(&host);
    ensure!(
        !servers.is_empty(),
        "host /etc/resolv.conf has no non-loopback IPv4 nameserver the jail can reach; pass --dns <IP>"
    );
    Ok(servers)
}

const RESOLV: &str = "resolv.conf";
const BACKUP: &str = "resolv.conf.orig";

/// Journal of the image's resolv.conf. The original bytes live in the
/// private instance directory as `resolv.conf.orig`.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Saved {
    original: Option<Original>,
    etc_mtime: (i64, i64),
}

#[derive(Debug, Serialize, Deserialize)]
struct Original {
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: (i64, i64),
}

fn open_etc(rootfs: &Path) -> Result<File> {
    let etc = openat(
        rustix::fs::CWD,
        rootfs.join("etc"),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("image /etc must be a real directory, not a symlink")?;
    Ok(File::from(etc))
}

fn mtime(file: &File) -> Result<(i64, i64)> {
    let meta = file.metadata()?;
    Ok((meta.mtime(), meta.mtime_nsec()))
}

fn set_mtime(file: &File, (seconds, nanoseconds): (i64, i64)) -> Result<()> {
    futimens(
        file,
        &Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
            last_modification: Timespec {
                tv_sec: seconds,
                tv_nsec: nanoseconds,
            },
        },
    )?;
    Ok(())
}

fn unlink(etc: &File) -> Result<()> {
    match unlinkat(etc, RESOLV, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error).context("remove jail /etc/resolv.conf"),
    }
}

/// Copy the image's resolv.conf aside. The caller journals the result
/// before calling [`write_resolv`].
pub(super) fn save_resolv(rootfs: &Path, directory: &Path) -> Result<Saved> {
    let etc = open_etc(rootfs)?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let original = match openat(&etc, RESOLV, flags, Mode::empty()) {
        Err(Errno::NOENT) => None,
        Err(error) => {
            return Err(error)
                .context("image /etc/resolv.conf must be a regular file, not a symlink");
        }
        Ok(file) => {
            let mut file = File::from(file);
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && meta.nlink() == 1,
                "image /etc/resolv.conf must be a regular file without hard links"
            );
            let mut backup = tempfile::NamedTempFile::new_in(directory)?;
            io::copy(&mut file, backup.as_file_mut())?;
            backup.as_file().sync_all()?;
            backup.persist(directory.join(BACKUP))?;
            Some(Original {
                mode: meta.mode() & 0o7777,
                uid: meta.uid(),
                gid: meta.gid(),
                mtime: (meta.mtime(), meta.mtime_nsec()),
            })
        }
    };
    Ok(Saved {
        original,
        etc_mtime: mtime(&etc)?,
    })
}

pub(super) fn write_resolv(rootfs: &Path, servers: &[Ipv4Addr]) -> Result<()> {
    write_resolver(rootfs, servers, false)
}

pub(super) fn write_named_resolv(rootfs: &Path, servers: &[Ipv4Addr]) -> Result<()> {
    write_resolver(rootfs, servers, true)
}

fn write_resolver(rootfs: &Path, servers: &[Ipv4Addr], named: bool) -> Result<()> {
    let etc = open_etc(rootfs)?;
    let flags = OFlags::WRONLY
        | OFlags::CREATE
        | OFlags::TRUNC
        | OFlags::NOFOLLOW
        | OFlags::NONBLOCK
        | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH;
    let mut file = File::from(openat(&etc, RESOLV, flags, mode)?);
    ensure!(
        file.metadata()?.is_file(),
        "jail /etc/resolv.conf is not a regular file"
    );
    let mut text = String::from("# Written by Shert for --network bridge\n");
    if named {
        text.push_str("search shert\n");
    }
    for server in servers {
        text.push_str(&format!("nameserver {server}\n"));
    }
    file.write_all(text.as_bytes())?;
    Ok(())
}

/// Put back the image's resolv.conf, or remove the injected one. Runs only
/// once no jail process remains, and is safe to repeat after a crash: the
/// backup stays until the caller has journaled completion and calls
/// [`remove_backup`].
pub(super) fn restore_resolv(rootfs: &Path, directory: &Path, saved: &Saved) -> Result<()> {
    // A RUN that replaced /etc itself took the injected file with it, and
    // there is no directory left to restore into without following links.
    if !fs::symlink_metadata(rootfs.join("etc")).is_ok_and(|meta| meta.is_dir()) {
        return Ok(());
    }
    let etc = open_etc(rootfs)?;
    let replaced = match &saved.original {
        None => {
            unlink(&etc)?;
            true
        }
        Some(original) => {
            let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            // Rewrite in place when the RUN left our file alone, so /etc
            // keeps any timestamp change the RUN made legitimately.
            let existing = openat(&etc, RESOLV, flags, Mode::empty())
                .ok()
                .map(File::from)
                .filter(|file| {
                    file.metadata()
                        .is_ok_and(|meta| meta.is_file() && meta.nlink() == 1)
                });
            let (mut file, replaced) = match existing {
                Some(file) => {
                    file.set_len(0)?;
                    (file, false)
                }
                None => {
                    unlink(&etc)?;
                    let create = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | flags;
                    let file = openat(&etc, RESOLV, create, Mode::RUSR | Mode::WUSR)?;
                    (File::from(file), true)
                }
            };
            io::copy(&mut File::open(directory.join(BACKUP))?, &mut file)?;
            fchown(&file, Some(original.uid), Some(original.gid))?;
            file.set_permissions(Permissions::from_mode(original.mode))?;
            set_mtime(&file, original.mtime)?;
            replaced
        }
    };
    if replaced {
        set_mtime(&etc, saved.etc_mtime)?;
    }
    Ok(())
}

pub(super) fn remove_backup(directory: &Path) -> Result<()> {
    match fs::remove_file(directory.join(BACKUP)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn allocates_lowest_free_address() {
        let mut used = HashSet::new();
        assert_eq!(allocate(&used), Some(FIRST));
        used.insert(FIRST);
        used.insert(Ipv4Addr::new(10, 88, 0, 3));
        assert_eq!(allocate(&used), Some(Ipv4Addr::new(10, 88, 0, 4)));
        let all: HashSet<_> = (u32::from(FIRST)..=u32::from(LAST))
            .map(Ipv4Addr::from)
            .collect();
        assert_eq!(allocate(&all), None);
    }

    #[test]
    fn parses_ifconfig_and_route() {
        let epair = "epair3a: flags=1008843<UP,BROADCAST,RUNNING> metric 0 mtu 1500\n\tdescription: shert:abc\n\toptions=8<VLAN_MTU>\n\tgroups: epair\n";
        assert_eq!(description(epair), Some("shert:abc"));
        assert_eq!(description("lo0: flags=8049<UP>\n\tgroups: lo\n"), None);
        assert_eq!(owner_description("abc"), "shert:abc");

        let bridge = "shert0: flags=8843<UP> mtu 1500\n\tinet 10.88.0.1 netmask 0xffff0000 broadcast 10.88.255.255\n\tgroups: bridge\n";
        assert_eq!(bridge_state(bridge), (true, true));
        assert_eq!(
            bridge_state("shert0: flags=0\n\tgroups: bridgefoo\n"),
            (false, false)
        );

        let route = "   route to: default\ndestination: default\n    gateway: 192.168.64.1\n  interface: vtnet0\n      flags: <UP,GATEWAY,DONE,STATIC>\n";
        assert_eq!(route_interface(route), Some("vtnet0"));
        assert_eq!(route_interface("route to: default\n"), None);

        assert_eq!(epair_name("epair12a\n").unwrap(), "epair12a");
        assert!(epair_name("epair12b").is_err());
        assert!(epair_name("epaira").is_err());
        assert!(!is_epair_a("em0"));
        assert_eq!(peer("epair12a"), "epair12b");
    }

    #[test]
    fn renders_nat_and_detects_pf_state() {
        assert_eq!(
            nat_rule("vtnet0").unwrap(),
            "nat on vtnet0 inet from 10.88.0.0/16 to any -> (vtnet0)\n"
        );
        assert!(nat_rule("em0; pass all").is_err());
        assert!(nat_rule("").is_err());

        assert!(references_anchor(
            "nat on em0 all -> (em0)\nnat-anchor \"shert/*\" all\n"
        ));
        assert!(!references_anchor("nat-anchor \"shert/*x\" all\n"));
        assert!(!references_anchor("nat-anchor \"other/*\" all\n"));

        assert!(pf_enabled(
            "Status: Enabled for 0 days 00:01:02           Debug: Urgent\n"
        ));
        assert!(!pf_enabled("Status: Disabled for 0 days\n"));
    }

    #[test]
    fn keeps_reachable_ipv4_nameservers() -> Result<()> {
        let resolv = "# comment\nsearch lan\nnameserver 127.0.0.1\nnameserver ::1\nnameserver 192.168.1.1 \n;nameserver 8.8.8.8\nnameserver 0.0.0.0\nnameserver 1.1.1.1\n";
        assert_eq!(
            parse_nameservers(resolv),
            [Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(1, 1, 1, 1)]
        );
        let explicit = [Ipv4Addr::new(9, 9, 9, 9)];
        assert_eq!(nameservers(&explicit)?, explicit);
        assert!(nameservers(&[Ipv4Addr::LOCALHOST]).is_err());
        Ok(())
    }

    fn etc_of(rootfs: &Path) -> std::path::PathBuf {
        rootfs.join("etc")
    }

    #[test]
    fn restores_original_resolv_conf() -> Result<()> {
        let store = tempfile::tempdir()?;
        let rootfs = store.path().join("rootfs");
        let directory = store.path().join("private");
        fs::create_dir_all(etc_of(&rootfs))?;
        fs::create_dir(&directory)?;
        let file = etc_of(&rootfs).join(RESOLV);
        fs::write(&file, b"nameserver 10.0.0.1\n")?;
        fs::set_permissions(&file, Permissions::from_mode(0o640))?;
        set_mtime(&File::open(&file)?, (1_000_000, 0))?;
        set_mtime(&open_etc(&rootfs)?, (2_000_000, 0))?;

        let saved = save_resolv(&rootfs, &directory)?;
        write_resolv(&rootfs, &[Ipv4Addr::new(1, 1, 1, 1)])?;
        assert!(fs::read_to_string(&file)?.contains("nameserver 1.1.1.1\n"));

        // The RUN swapped the file for a symlink; restore must not follow it.
        let outside = store.path().join("outside");
        fs::write(&outside, b"keep")?;
        fs::remove_file(&file)?;
        symlink(&outside, &file)?;
        restore_resolv(&rootfs, &directory, &saved)?;
        restore_resolv(&rootfs, &directory, &saved)?;
        remove_backup(&directory)?;

        let meta = fs::symlink_metadata(&file)?;
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o7777, 0o640);
        assert_eq!(meta.mtime(), 1_000_000);
        assert_eq!(fs::read(&file)?, b"nameserver 10.0.0.1\n");
        assert_eq!(fs::metadata(etc_of(&rootfs))?.mtime(), 2_000_000);
        assert_eq!(fs::read(&outside)?, b"keep");
        assert!(!directory.join(BACKUP).try_exists()?);
        Ok(())
    }

    #[test]
    fn removes_injected_resolv_conf() -> Result<()> {
        let store = tempfile::tempdir()?;
        let rootfs = store.path().join("rootfs");
        fs::create_dir_all(etc_of(&rootfs))?;
        set_mtime(&open_etc(&rootfs)?, (3_000_000, 0))?;

        let saved = save_resolv(&rootfs, store.path())?;
        write_resolv(&rootfs, &[Ipv4Addr::new(1, 1, 1, 1)])?;
        restore_resolv(&rootfs, store.path(), &saved)?;
        assert!(!etc_of(&rootfs).join(RESOLV).try_exists()?);
        assert_eq!(fs::metadata(etc_of(&rootfs))?.mtime(), 3_000_000);
        Ok(())
    }

    #[test]
    fn refuses_symlinked_resolv_conf_and_etc() -> Result<()> {
        let store = tempfile::tempdir()?;
        let rootfs = store.path().join("rootfs");
        fs::create_dir_all(etc_of(&rootfs))?;
        symlink("/etc/hosts", etc_of(&rootfs).join(RESOLV))?;
        assert!(save_resolv(&rootfs, store.path()).is_err());

        let linked = store.path().join("linked");
        fs::create_dir(&linked)?;
        symlink(etc_of(&rootfs), linked.join("etc"))?;
        assert!(save_resolv(&linked, store.path()).is_err());
        Ok(())
    }
}
