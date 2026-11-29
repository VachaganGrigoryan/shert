use super::*;

use std::collections::HashSet;

pub(super) mod launch;

pub(super) fn ensure_safe_to_erase(directory: &Path) -> Result<()> {
    ensure!(
        host::mounts_in(directory)?.is_empty(),
        "refusing to delete a mounted instance"
    );
    host::ensure_no_jails(directory)
}

pub(super) fn prepare(
    directory: &Path,
    rootfs: &Path,
    network: &Network,
    action: &File,
    state: &mut Record,
    mount_specs: &[MountSpec],
) -> Result<()> {
    ensure!(
        rootfs.canonicalize()? == rootfs,
        "unexpected jail root path"
    );
    let dev = rootfs.join("dev");
    ensure!(
        host::mounts_in(rootfs)?.is_empty(),
        "unexpected mount inside jail root"
    );
    host::ensure_no_jails(rootfs)?;
    match fs::symlink_metadata(&dev) {
        Ok(metadata) => ensure!(
            metadata.is_dir(),
            "jail device path must be a real directory"
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = fs::symlink_metadata(rootfs)?;
            state.temporary_dev = true;
            state.dev_parent_mtime = Some((parent.mtime(), parent.mtime_nsec()));
            state.save(directory)?;
            fs::create_dir(&dev)?;
        }
        Err(error) => return Err(error.into()),
    }
    state.devfs = Devfs::Pending;
    state.save(directory)?;
    host::mount_devfs(&dev, action)?;
    let mounts = host::mounts_in(rootfs)?;
    ensure!(
        mounts.len() == 1 && mounts[0].path == dev && mounts[0].kind == "devfs",
        "could not verify jail devfs"
    );
    state.devfs = Devfs::Mounted(mounts[0].fsid);
    volume::apply(directory, rootfs, action, state, mount_specs)?;
    state.jail_pending = true;
    state.save(directory)?;
    let (name, dns, ports, managed) = match network {
        Network::None => {
            return host::create_jail(&state.jail_name(), &state.token, rootfs, None, action);
        }
        Network::Bridge { dns } => ("bridge", dns.as_slice(), &[][..], false),
        Network::Managed { name, dns, ports } => {
            (name.as_str(), dns.as_slice(), ports.as_slice(), true)
        }
    };
    let instances = directory.parent().context("invalid runtime directory")?;
    let store = instances.parent().context("invalid runtime directory")?;
    ensure!(state.network_clear(), "stale instance network state");
    host::check_network()?;
    let legacy = if name == "bridge" {
        used_addresses(instances)?
    } else {
        HashSet::new()
    };
    state.network_lease_pending = true;
    state.save(directory)?;
    let lease = managed::lease(
        store,
        &state.token,
        name,
        ports,
        &legacy,
        state
            .launch
            .as_ref()
            .and_then(|launch| launch.name.as_deref()),
        state
            .launch
            .as_ref()
            .map_or(&[], |launch| &launch.metadata.aliases),
    )?;
    let servers = if name == "bridge" {
        let shared = managed::host_lock()?;
        host::ensure_shared(&shared)?;
        if managed {
            managed::configure_bridge(&lease, &shared)?;
        }
        network::nameservers(dns)?
    } else {
        let shared = managed::host_lock()?;
        managed::configure_bridge(&lease, &shared)?;
        vec![managed::dns_server(&lease)?]
    };
    state.dns = Some(network::save_resolv(rootfs, directory)?);
    state.save(directory)?;
    if name == "bridge" {
        network::write_resolv(rootfs, &servers)?;
    } else {
        network::write_named_resolv(rootfs, &servers)?;
    }
    state.address = Some(lease.address);
    state.epair = Epair::Pending;
    state.save(directory)?;
    let host_side = host::create_epair(&state.token, action)?;
    state.epair = Epair::Created(host_side.clone());
    state.save(directory)?;
    if name == "bridge" {
        host::attach_epair(&host_side, action)?;
    } else {
        managed::attach(&lease, &host_side, action)?;
    }
    let interface = network::peer(&host_side);
    host::create_jail(
        &state.jail_name(),
        &state.token,
        rootfs,
        Some(&interface),
        action,
    )?;
    if managed {
        managed::configure_jail(&lease, &state.jail_name(), &interface, action)
    } else {
        host::configure_jail_network(&state.jail_name(), &interface, lease.address, action)
    }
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

pub(super) fn restore_dns(directory: &Path, rootfs: &Path, state: &mut Record) -> Result<()> {
    if let Some(saved) = &state.dns {
        network::restore_resolv(rootfs, directory, saved)?;
        state.dns = None;
        state.save(directory)?;
        network::remove_backup(directory)?;
    }
    Ok(())
}

pub(super) fn cleanup(
    directory: &Path,
    rootfs: &Path,
    action: &File,
    state: &mut Record,
) -> Result<()> {
    let lease = if state.network_lease_pending {
        managed::read_lease(&state.token)?
    } else {
        None
    };
    if let Some(lease) = &lease
        && matches!(state.requested_network, Network::Managed { .. })
    {
        managed::withdraw(lease, action)?;
    }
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

    if state.network_lease_pending {
        managed::release(&state.token)?;
        state.network_lease_pending = false;
        state.save(directory)?;
    }
    volume::cleanup(directory, rootfs, action, state)?;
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
    if state.temporary_dev {
        use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, utimensat};
        match fs::remove_dir(rootfs.join("dev")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if let Some((seconds, nanoseconds)) = state.dev_parent_mtime {
            utimensat(
                CWD,
                rootfs,
                &Timestamps {
                    last_access: Timespec {
                        tv_sec: 0,
                        tv_nsec: UTIME_OMIT,
                    },
                    last_modification: Timespec {
                        tv_sec: seconds,
                        tv_nsec: nanoseconds as _,
                    },
                },
                AtFlags::SYMLINK_NOFOLLOW,
            )?;
        }
        state.temporary_dev = false;
        state.dev_parent_mtime = None;
        state.save(directory)?;
    }
    restore_dns(directory, rootfs, state)
}
