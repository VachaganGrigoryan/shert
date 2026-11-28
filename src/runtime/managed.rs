//! Host-wide allocation and firewall state for named VNET networks.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

use super::network::{self, Network};
use super::{ResourceMetadata, check_private, create_private, lock_file, random_id};
use crate::image::sha256;

const HOST_STORE: &str = "/var/db/shert-networks";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Port {
    pub host: Option<IpAddr>,
    pub published: u16,
    pub target: u16,
    pub udp: bool,
}

impl Port {
    fn parse(input: &str) -> Result<Self> {
        let (binding, udp) = match input.split_once('/') {
            Some((binding, "udp")) => (binding, true),
            Some((binding, "tcp")) => (binding, false),
            None => (input, false),
            _ => bail!("unsupported transport in {input:?}"),
        };
        let (host, ports) = if let Some(binding) = binding.strip_prefix('[') {
            let (address, ports) = binding.split_once("]:").context("invalid IPv6 binding")?;
            (Some(IpAddr::V6(address.parse()?)), ports)
        } else if binding.matches(':').count() == 2 {
            let (address, ports) = binding.split_once(':').context("invalid port binding")?;
            (Some(IpAddr::V4(address.parse()?)), ports)
        } else {
            (None, binding)
        };
        let (published, target) = ports
            .split_once(':')
            .context("expected HOST_PORT:CONTAINER_PORT")?;
        let (published, target) = (published.parse()?, target.parse()?);
        ensure!(
            published != 0 && target != 0,
            "published and target ports must be positive"
        );
        if let Some(IpAddr::V6(address)) = host {
            ensure!(
                address.to_ipv4_mapped().is_none() && !address.is_unicast_link_local(),
                "use an unscoped IPv6 host address"
            );
        }
        Ok(Self {
            host,
            published,
            target,
            udp,
        })
    }
}

pub fn network_selection(name: String, dns: Vec<Ipv4Addr>, ports: Vec<String>) -> Result<Network> {
    let ports = ports
        .iter()
        .map(|value| Port::parse(value))
        .collect::<Result<Vec<_>>>()?;
    for (index, port) in ports.iter().enumerate() {
        ensure!(
            !ports[..index].iter().any(|other| {
                port.published == other.published
                    && port.udp == other.udp
                    && bindings_overlap(port.host, other.host)
            }),
            "duplicate published port {}",
            port.published
        );
    }
    match name.as_str() {
        "none" => {
            ensure!(
                dns.is_empty() && ports.is_empty(),
                "--dns and -p require a network"
            );
            Ok(Network::None)
        }
        "bridge" if ports.is_empty() => Ok(Network::Bridge { dns }),
        _ => {
            validate_name(&name)?;
            ensure!(
                dns.is_empty() || name == "bridge",
                "--dns is available on --network bridge"
            );
            Ok(Network::Managed { name, dns, ports })
        }
    }
}

fn bindings_overlap(left: Option<IpAddr>, right: Option<IpAddr>) -> bool {
    match (left, right) {
        (None, _) | (_, None) => true,
        (Some(a), Some(b)) => {
            a == b || (a.is_ipv4() == b.is_ipv4() && (a.is_unspecified() || b.is_unspecified()))
        }
    }
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 63
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "invalid network name {name:?}"
    );
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct NetworkSpec {
    pub name: String,
    key: String,
    store: PathBuf,
    subnet: Ipv4Addr,
    prefix: u8,
    ipv6: Ipv6Addr,
    routed: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    id: String,
    #[serde(default, skip_serializing_if = "resource_metadata_empty")]
    metadata: ResourceMetadata,
}

fn resource_metadata_empty(metadata: &ResourceMetadata) -> bool {
    *metadata == ResourceMetadata::default()
}

#[derive(Debug)]
pub struct NetworkInfo {
    pub name: String,
    pub id: String,
    pub subnet: Ipv4Addr,
    pub prefix: u8,
    pub ipv6: Ipv6Addr,
    pub metadata: ResourceMetadata,
}

impl From<NetworkSpec> for NetworkInfo {
    fn from(spec: NetworkSpec) -> Self {
        Self {
            name: spec.name,
            id: if spec.id.is_empty() {
                spec.key
            } else {
                spec.id
            },
            subnet: spec.subnet,
            prefix: spec.prefix,
            ipv6: spec.ipv6,
            metadata: spec.metadata,
        }
    }
}

fn prefix4(input: &str) -> Result<(Ipv4Addr, u8)> {
    let (addr, prefix) = input.split_once('/').context("expected an IPv4 CIDR")?;
    let address: Ipv4Addr = addr.parse()?;
    let prefix: u8 = prefix.parse()?;
    ensure!(
        (16..=29).contains(&prefix) && address.is_private(),
        "use a private IPv4 subnet with a /16 through /29 prefix"
    );
    ensure!(
        u32::from(address) & (u32::MAX >> prefix) == 0,
        "IPv4 subnet is not aligned"
    );
    Ok((address, prefix))
}

fn prefix6(input: &str) -> Result<Ipv6Addr> {
    let (addr, prefix) = input
        .split_once('/')
        .context("expected a routed IPv6 /64")?;
    let address: Ipv6Addr = addr.parse()?;
    let [first, ..] = address.octets();
    ensure!(
        prefix == "64" && first & 0xe0 == 0x20 && u128::from(address) as u64 == 0,
        "use an aligned global-unicast IPv6 /64"
    );
    Ok(address)
}

pub(super) fn host_lock() -> Result<File> {
    lock_file(&host_dir()?.join("lock"))
}

fn host_dir() -> Result<PathBuf> {
    ensure!(
        cfg!(target_os = "freebsd"),
        "managed networks require FreeBSD"
    );
    let path = PathBuf::from(HOST_STORE);
    match create_private(&path) {
        Ok(()) => File::open(path.parent().context("missing host store parent")?)?.sync_all()?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    check_private(&path)?;
    Ok(path)
}

fn key(root: &Path, name: &str) -> String {
    let mut bytes = root.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(name.as_bytes());
    sha256(&bytes)[7..].to_owned()
}

fn save<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, value)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(dir.join(name))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn records<T: serde::de::DeserializeOwned>(dir: &Path, kind: &str) -> Result<Vec<T>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(kind))
        {
            items.push(
                serde_json::from_reader(File::open(entry.path())?)
                    .with_context(|| format!("read {}", entry.path().display()))?,
            );
        }
    }
    Ok(items)
}

pub fn network_create(root: &Path, name: &str, subnet: &str, ipv6: Option<&str>) -> Result<()> {
    create_network(
        root,
        name,
        Some(subnet),
        ipv6,
        ResourceMetadata::default(),
        false,
    )?;
    Ok(())
}

pub fn network_create_with(
    root: &Path,
    name: &str,
    subnet: Option<&str>,
    ipv6: Option<&str>,
    metadata: ResourceMetadata,
) -> Result<NetworkInfo> {
    create_network(root, name, subnet, ipv6, metadata, true)
}

fn create_network(
    root: &Path,
    name: &str,
    subnet: Option<&str>,
    ipv6: Option<&str>,
    metadata: ResourceMetadata,
    reuse: bool,
) -> Result<NetworkInfo> {
    validate_name(name)?;
    ensure!(
        !matches!(name, "none" | "bridge"),
        "reserved network {name}"
    );
    let range = subnet.map(prefix4).transpose()?;
    let routed = ipv6.is_some();
    let id = key(root, name);
    let ipv6 = match ipv6 {
        Some(range) => prefix6(range)?,
        None => {
            let random = random_id()?;
            let bits = u64::from_str_radix(&random[..14], 16)?;
            Ipv6Addr::from(u128::from((0xfd_u64 << 56) | bits) << 64)
        }
    };
    let dir = host_dir()?;
    let _lock = lock_file(&dir.join("lock"))?;
    let path = format!("network-{id}");
    if dir.join(&path).try_exists()? {
        let existing = spec(&dir, root, name)?;
        ensure!(
            reuse
                && existing.metadata == metadata
                && range.is_none_or(|range| range == (existing.subnet, existing.prefix))
                && existing.routed == routed
                && (!routed || ipv6 == existing.ipv6),
            "network {name} exists with incompatible ownership or settings"
        );
        return Ok(existing.into());
    }
    let networks = records::<NetworkSpec>(&dir, "network-")?;
    for existing in &networks {
        ensure!(
            ipv6 != existing.ipv6,
            "IPv6 subnet overlaps {}",
            existing.name
        );
    }
    let routes = host_routes()?;
    let check = |subnet: Ipv4Addr, prefix: u8| -> Result<()> {
        ensure!(
            u32::from(subnet) >> 16 != u32::from(network::GATEWAY) >> 16,
            "subnet overlaps the built-in bridge"
        );
        for existing in &networks {
            let mask = u32::MAX << (32 - prefix.min(existing.prefix));
            ensure!(
                u32::from(subnet) & mask != u32::from(existing.subnet) & mask,
                "IPv4 subnet overlaps {}",
                existing.name
            );
        }
        check_routes(&routes, subnet, prefix, ipv6, None)
    };
    let (subnet, prefix) = match range {
        Some((subnet, prefix)) => {
            check(subnet, prefix)?;
            (subnet, prefix)
        }
        None => (28..32)
            .flat_map(|second| (0..=255).map(move |third| Ipv4Addr::new(172, second, third, 0)))
            .find(|subnet| check(*subnet, 24).is_ok())
            .map(|subnet| (subnet, 24))
            .context("no available subnet in 172.28.0.0/14")?,
    };
    let network = NetworkSpec {
        name: name.into(),
        key: id,
        store: root.into(),
        subnet,
        prefix,
        ipv6,
        routed,
        id: random_id()?,
        metadata,
    };
    save(&dir, &path, &network)?;
    Ok(network.into())
}

fn spec(dir: &Path, root: &Path, name: &str) -> Result<NetworkSpec> {
    validate_name(name)?;
    if name == "bridge" {
        return Ok(NetworkSpec {
            name: name.into(),
            key: "bridge".into(),
            store: root.into(),
            subnet: Ipv4Addr::new(10, 88, 0, 0),
            prefix: 16,
            ipv6: "fd73:6865:7274:1::".parse()?,
            routed: false,
            id: String::new(),
            metadata: ResourceMetadata::default(),
        });
    }
    serde_json::from_reader(
        File::open(dir.join(format!("network-{}", key(root, name))))
            .with_context(|| format!("network {name} not found"))?,
    )
    .context("read network definition")
}

pub fn network_ls(root: &Path) -> Result<serde_json::Value> {
    Ok(serde_json::to_value(network_specs(root)?)?)
}

fn network_specs(root: &Path) -> Result<Vec<NetworkSpec>> {
    let dir = host_dir()?;
    let _lock = lock_file(&dir.join("lock"))?;
    let mut items = vec![spec(&dir, root, "bridge")?];
    items.extend(
        records::<NetworkSpec>(&dir, "network-")?
            .into_iter()
            .filter(|n| n.store == root),
    );
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(items)
}

pub fn network_infos(root: &Path) -> Result<Vec<NetworkInfo>> {
    Ok(network_specs(root)?
        .into_iter()
        .map(NetworkInfo::from)
        .collect())
}

pub fn network_info(root: &Path, name_or_id: &str) -> Result<NetworkInfo> {
    ensure!(!name_or_id.is_empty(), "network name or ID is empty");
    let items = network_infos(root)?;
    if let Some(by_name) = items.iter().position(|network| network.name == name_or_id) {
        return Ok(items
            .into_iter()
            .nth(by_name)
            .expect("position from the same list"));
    }
    let mut matches = items
        .into_iter()
        .filter(|network| network.id.starts_with(name_or_id));
    let info = matches
        .next()
        .with_context(|| format!("network {name_or_id} not found"))?;
    ensure!(
        matches.next().is_none(),
        "ambiguous network ID {name_or_id}"
    );
    Ok(info)
}

pub fn network_inspect(root: &Path, name: &str) -> Result<serde_json::Value> {
    let dir = host_dir()?;
    let _lock = lock_file(&dir.join("lock"))?;
    Ok(serde_json::to_value(spec(&dir, root, name)?)?)
}

pub fn network_rm(root: &Path, name: &str) -> Result<()> {
    remove_network(root, name, None)
}

pub fn network_rm_owned(root: &Path, name: &str, owner: &str) -> Result<()> {
    remove_network(root, name, Some(owner))
}

fn remove_network(root: &Path, name: &str, owner: Option<&str>) -> Result<()> {
    ensure!(
        !matches!(name, "none" | "bridge"),
        "cannot remove built-in network {name}"
    );
    let dir = host_dir()?;
    // Global lock precedes the store lock in network create and network rm.
    let _lock = lock_file(&dir.join("lock"))?;
    let network = spec(&dir, root, name)?;
    ensure!(
        owner.is_none() || network.metadata.owner.as_deref() == owner,
        "network {name} belongs to another owner"
    );
    ensure!(
        !super::network_referenced(root, name)?,
        "network {name} is referenced by a container"
    );
    ensure!(
        !records::<Lease>(&dir, "lease-")?
            .iter()
            .any(|lease| lease.network == network.key),
        "network {name} has an active lease"
    );
    remove_network_devices(&network, &_lock)?;
    fs::remove_file(dir.join(format!("network-{}", network.key)))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Lease {
    network: String,
    pub address: Ipv4Addr,
    pub address6: Ipv6Addr,
    pub bridge: String,
    prefix: u8,
    gateway: Ipv4Addr,
    gateway6: Ipv6Addr,
    routed: bool,
    label: String,
    pubs: Vec<Port>,
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    aliases: Vec<String>,
}

impl Lease {
    fn dns_names(&self) -> impl Iterator<Item = &str> {
        self.hostname
            .iter()
            .chain(&self.aliases)
            .map(String::as_str)
    }
}

fn lease_path(token: &str) -> String {
    format!("lease-{token}")
}

pub(super) fn lease(
    root: &Path,
    token: &str,
    name: &str,
    ports: &[Port],
    legacy: &std::collections::HashSet<Ipv4Addr>,
    hostname: Option<&str>,
    aliases: &[String],
) -> Result<Lease> {
    let dir = host_dir()?;
    let _lock = lock_file(&dir.join("lock"))?;
    let spec = spec(&dir, root, name)?;
    let active = records::<Lease>(&dir, "lease-")?;
    let hostname = hostname
        .filter(|name| dns_label(name))
        .map(str::to_ascii_lowercase);
    let mut aliases = aliases
        .iter()
        .map(|alias| {
            ensure!(dns_label(alias), "invalid network alias {alias:?}");
            Ok(alias.to_ascii_lowercase())
        })
        .collect::<Result<Vec<_>>>()?;
    aliases.sort_unstable();
    aliases.dedup();
    aliases.retain(|alias| Some(alias) != hostname.as_ref());
    for live in &active {
        ensure!(
            live.network != spec.key
                || !live.dns_names().any(|name| {
                    hostname.as_deref() == Some(name) || aliases.iter().any(|alias| alias == name)
                }),
            "duplicate DNS name on network {name}"
        );

        for port in ports {
            ensure!(
                !live
                    .pubs
                    .iter()
                    .any(|other| other.published == port.published
                        && other.udp == port.udp
                        && bindings_overlap(port.host, other.host)),
                "published port {} is already reserved",
                port.published
            );
        }
    }
    let base = u32::from(spec.subnet);
    let gateway = Ipv4Addr::from(base + 1);
    let offset = (2..((1 << (32 - spec.prefix)) - 1))
        .find(|offset| {
            let candidate = Ipv4Addr::from(base + offset);
            !legacy.contains(&candidate) && !active.iter().any(|live| live.address == candidate)
        })
        .context("network address pool exhausted")?;
    let lease = Lease {
        network: spec.key.clone(),
        address: Ipv4Addr::from(base + offset),
        address6: Ipv6Addr::from(u128::from(spec.ipv6) + u128::from(offset)),
        gateway,
        gateway6: Ipv6Addr::from(u128::from(spec.ipv6) + 1),
        prefix: spec.prefix,
        routed: spec.routed,
        bridge: if name == "bridge" {
            network::BRIDGE.into()
        } else {
            format!("sh{}", &spec.key[..12])
        },
        label: format!("sh{}", random_id()?),
        pubs: ports.to_vec(),
        hostname,
        aliases,
    };
    ensure!(
        !dir.join(lease_path(token)).try_exists()?,
        "stale managed-network lease"
    );
    save(&dir, &lease_path(token), &lease)?;
    Ok(lease)
}

pub(super) fn reserve_network(root: &Path, network: &Network) -> Result<Option<File>> {
    if let Network::Managed { name, .. } = network {
        let dir = host_dir()?;
        let lock = lock_file(&dir.join("lock"))?;
        spec(&dir, root, name)?;
        return Ok(Some(lock));
    }
    Ok(None)
}

pub(super) fn read_lease(token: &str) -> Result<Option<Lease>> {
    let dir = host_dir()?;
    match File::open(dir.join(lease_path(token))) {
        Ok(file) => Ok(Some(serde_json::from_reader(file)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn release(token: &str) -> Result<()> {
    let dir = host_dir()?;
    let _lock = lock_file(&dir.join("lock"))?;
    if let Some(lease) = read_lease(token)?
        && lease.network != "bridge"
        && dns_config(&dir, &lease.network).exists()
        && dns_control(&dir, &lease.network, &["status"]).is_ok()
    {
        for name in lease.dns_names() {
            dns_control(
                &dir,
                &lease.network,
                &["local_data_remove", &format!("{name}.shert.")],
            )?;
        }
    }
    match fs::remove_file(dir.join(lease_path(token))) {
        Ok(()) => File::open(dir)?.sync_all()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

fn remove_network_devices(spec: &NetworkSpec, lock: &File) -> Result<()> {
    let dir = host_dir()?;
    if dns_config(&dir, &spec.key).exists() {
        if dns_control(&dir, &spec.key, &["status"]).is_ok() {
            dns_control(&dir, &spec.key, &["stop"])?;
        }
        fs::remove_file(dns_config(&dir, &spec.key))?;
    }
    let bridge = format!("sh{}", &spec.key[..12]);
    remove_rules(&format!("shert/shn{}", &spec.key[..12]), lock)?;
    if command(IFCONFIG, &["-l"])?
        .split_whitespace()
        .any(|name| name == bridge)
    {
        let owner = format!("shert-net:{}", spec.key);
        ensure!(
            network::description(&command(IFCONFIG, &[&bridge])?) == Some(owner.as_str()),
            "interface {bridge} was replaced"
        );
        locked_command(IFCONFIG, &[&bridge, "destroy"], Some(lock))?;
    }
    Ok(())
}

fn command(binary: &str, args: &[&str]) -> Result<String> {
    locked_command(binary, args, None)
}

fn locked_command(binary: &str, args: &[&str], lock: Option<&File>) -> Result<String> {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};

    let mut command = std::process::Command::new(binary);
    command
        .env_clear()
        .env("PATH", "/sbin:/bin:/usr/sbin:/usr/bin")
        .env("LC_ALL", "C")
        .args(args);
    if let Some(lock) = lock {
        let fd = lock.as_raw_fd();
        // The native mutation keeps the lock through exec, even if its caller dies.
        // fcntl is async-signal-safe and the borrowed lock stays alive during spawn.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let result = command
        .output()
        .with_context(|| format!("run {binary} {args:?}"))?;
    ensure!(
        result.status.success(),
        "{binary} {args:?}: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(String::from_utf8(result.stdout)?)
}

const IFCONFIG: &str = "/sbin/ifconfig";
const PFCTL: &str = "/sbin/pfctl";
const ROUTE: &str = "/sbin/route";

fn anchor(path: &str, rules: &str, lock: &File) -> Result<()> {
    let dir = host_dir()?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(rules.as_bytes())?;
    let config = file
        .path()
        .to_str()
        .context("invalid pf configuration path")?;
    command(PFCTL, &["-n", "-a", path, "-f", config])?;
    locked_command(PFCTL, &["-a", path, "-f", config], Some(lock))?;
    Ok(())
}

pub(super) fn configure_bridge(lease: &Lease, lock: &File) -> Result<()> {
    let set = |args: &[&str]| locked_command(IFCONFIG, args, Some(lock));
    let bridge = &lease.bridge;
    if lease.network != "bridge" {
        let description = format!("shert-net:{}", lease.network);
        if !command(IFCONFIG, &["-l"])?
            .split_whitespace()
            .any(|name| name == bridge)
        {
            command(
                IFCONFIG,
                &[
                    "bridge",
                    "create",
                    "name",
                    bridge,
                    "description",
                    &description,
                ],
            )?;
        }
        ensure!(
            network::description(&command(IFCONFIG, &[bridge])?) == Some(description.as_str()),
            "interface {bridge} is owned by another network"
        );
    }
    if lease.network != "bridge" {
        let subnet4 = Ipv4Addr::from(u32::from(lease.gateway) - 1);
        let subnet6 = Ipv6Addr::from(u128::from(lease.gateway6) - 1);
        check_host_routes(subnet4, lease.prefix, subnet6, Some(bridge))?;
    }
    let interfaces = command(IFCONFIG, &[bridge])?;
    let group = bridge_group(lease);
    if !interfaces.lines().any(|line| {
        line.trim_start()
            .strip_prefix("groups:")
            .is_some_and(|groups| groups.split_whitespace().any(|item| item == group))
    }) {
        set(&[bridge, "group", &group])?;
    }
    if !has_address(&interfaces, lease.gateway.into()) {
        set(&[
            bridge,
            "inet",
            &format!("{}/{}", lease.gateway, lease.prefix),
            "alias",
        ])?;
    }
    if !has_address(&interfaces, lease.gateway6.into()) {
        set(&[
            bridge,
            "inet6",
            &format!("{}/64", lease.gateway6),
            "-ifdisabled",
            "alias",
        ])?;
    }
    set(&[bridge, "up"])?;
    wait_ipv6(None, bridge, lease.gateway6)?;
    if lease.network != "bridge" {
        let route = command(ROUTE, &["-n", "get", "-inet", "default"])?;
        let egress =
            network::route_interface(&route).context("IPv4 default route has no interface")?;
        let mask = u32::MAX << (32 - lease.prefix);
        let subnet = Ipv4Addr::from(u32::from(lease.gateway) & mask);
        anchor(
            &format!("shert/shn{}", &lease.network[..12]),
            &format!(
                "nat on {egress} inet from {subnet}/{} to any -> ({egress})\n",
                lease.prefix
            ),
            lock,
        )?;
    }
    Ok(())
}

fn has_address(output: &str, address: IpAddr) -> bool {
    output.lines().any(|line| {
        let mut fields = line.split_whitespace();
        matches!(fields.next(), Some("inet" | "inet6"))
            && fields.next().and_then(|value| value.parse().ok()) == Some(address)
    })
}

fn wait_ipv6(jail: Option<&str>, interface: &str, address: Ipv6Addr) -> Result<()> {
    let mut arguments = Vec::new();
    if let Some(jail) = jail {
        arguments.extend(["-j", jail]);
    }
    arguments.push(interface);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let output = command(IFCONFIG, &arguments)?;
        let address = address.to_string();
        if let Some(line) = output.lines().find(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some("inet6") && fields.next() == Some(address.as_str())
        }) {
            ensure!(
                !line.split_whitespace().any(|word| word == "duplicated"),
                "duplicate IPv6 address {address}"
            );
            if !line.split_whitespace().any(|word| word == "tentative") {
                return Ok(());
            }
        }
        ensure!(
            std::time::Instant::now() < deadline,
            "IPv6 address {address} is not ready"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

pub(super) fn attach(lease: &Lease, host_epair: &str, lock: &File) -> Result<()> {
    locked_command(
        IFCONFIG,
        &[host_epair, "group", &bridge_group(lease)],
        Some(lock),
    )?;
    locked_command(
        IFCONFIG,
        &[&lease.bridge, "addm", host_epair, "up"],
        Some(lock),
    )?;
    Ok(())
}

fn bridge_group(lease: &Lease) -> String {
    // PF can filter on the ingress bridge member, the bridge, or both.
    // Include only this network's host interfaces and use a valid group suffix.
    format!("{}m", lease.bridge)
}

pub(super) fn configure_jail(lease: &Lease, jail: &str, epair: &str, lock: &File) -> Result<()> {
    let command = |binary: &str, args: &[&str]| locked_command(binary, args, Some(lock));
    command(IFCONFIG, &["-j", jail, "lo0", "inet", "127.0.0.1/8", "up"])?;
    command(
        IFCONFIG,
        &[
            "-j",
            jail,
            epair,
            "inet",
            &format!("{}/{}", lease.address, lease.prefix),
            "up",
        ],
    )?;
    command(
        IFCONFIG,
        &[
            "-j",
            jail,
            epair,
            "inet6",
            &format!("{}/64", lease.address6),
            "-ifdisabled",
        ],
    )?;
    wait_ipv6(Some(jail), epair, lease.address6)?;
    command(
        ROUTE,
        &[
            "-j",
            jail,
            "add",
            "-inet",
            "default",
            &lease.gateway.to_string(),
        ],
    )?;
    command(
        ROUTE,
        &[
            "-j",
            jail,
            "add",
            "-inet6",
            "default",
            &lease.gateway6.to_string(),
        ],
    )?;
    Ok(())
}

fn remove_rules(name: &str, lock: &File) -> Result<()> {
    locked_command(PFCTL, &["-a", name, "-F", "nat"], Some(lock))?;
    locked_command(PFCTL, &["-a", name, "-F", "rules"], Some(lock))?;
    Ok(())
}

pub(super) fn withdraw(lease: &Lease, lock: &File) -> Result<()> {
    remove_rules(&format!("shert/{}", lease.label), lock)?;
    locked_command(PFCTL, &["-k", "label", "-k", &lease.label], Some(lock))?;
    Ok(())
}

fn addresses() -> Result<Vec<(String, IpAddr)>> {
    let output = command(IFCONFIG, &["-a"])?;
    let mut list = Vec::new();
    for block in output
        .split_inclusive('\n')
        .collect::<Vec<_>>()
        .chunk_by(|_, following| following.starts_with(char::is_whitespace))
    {
        let Some((interface, _)) = block[0].split_once(':') else {
            continue;
        };
        if interface == network::BRIDGE
            || block.iter().any(|line| {
                let line = line.trim();
                line.starts_with("description: shert:")
                    || line.starts_with("description: shert-net:")
            })
        {
            continue;
        }
        for line in block.iter().skip(1) {
            let mut fields = line.split_whitespace();
            if matches!(fields.next(), Some("inet" | "inet6"))
                && let Some(field) = fields.next()
                && let Ok(address) = field.parse::<IpAddr>()
                && !fields.any(|field| matches!(field, "tentative" | "duplicated"))
            {
                list.push((interface.to_owned(), address));
            }
        }
    }
    Ok(list)
}

fn route_destination(value: &str, ipv6: bool) -> Option<(u128, u8)> {
    let (address, prefix) = value
        .split_once('/')
        .unwrap_or((value, if ipv6 { "128" } else { "32" }));
    let prefix: u8 = prefix.parse().ok()?;
    if ipv6 {
        let address: Ipv6Addr = address.split('%').next()?.parse().ok()?;
        (prefix <= 128).then_some((u128::from(address), prefix))
    } else {
        let mut octets = [0; 4];
        let mut parsed = address.split('.');
        for byte in &mut octets {
            let Some(word) = parsed.next() else { break };
            *byte = word.parse().ok()?;
        }
        if parsed.next().is_some() || prefix > 32 {
            return None;
        }
        Some((u128::from(u32::from(Ipv4Addr::from(octets))) << 96, prefix))
    }
}

fn check_host_routes(v4: Ipv4Addr, prefix4: u8, v6: Ipv6Addr, own: Option<&str>) -> Result<()> {
    check_routes(&host_routes()?, v4, prefix4, v6, own)
}

struct HostRoute {
    ipv6: bool,
    address: u128,
    prefix: u8,
    destination: String,
    interface: String,
}

fn host_routes() -> Result<Vec<HostRoute>> {
    let mut routes = Vec::new();
    for (family, ipv6) in [("inet", false), ("inet6", true)] {
        let mut interface_column = None;
        for line in command("/usr/bin/netstat", &["-rnW", "-f", family])?.lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.first() == Some(&"Destination") {
                interface_column = fields.iter().position(|field| *field == "Netif");
                continue;
            }
            let Some(interface) = interface_column.and_then(|column| fields.get(column)) else {
                continue;
            };
            let destination = fields[0];
            let Some((address, prefix)) = route_destination(destination, ipv6) else {
                continue;
            };
            if prefix != 0 {
                routes.push(HostRoute {
                    ipv6,
                    address,
                    prefix,
                    destination: destination.into(),
                    interface: (*interface).into(),
                });
            }
        }
    }
    Ok(routes)
}

fn check_routes(
    routes: &[HostRoute],
    v4: Ipv4Addr,
    prefix4: u8,
    v6: Ipv6Addr,
    own: Option<&str>,
) -> Result<()> {
    for route in routes {
        if own == Some(route.interface.as_str()) {
            continue;
        }
        let (ip, prefix, offset) = if route.ipv6 {
            (u128::from(v6), 64, 1)
        } else {
            (u128::from(u32::from(v4)) << 96, prefix4, 1 << 96)
        };
        // FreeBSD also publishes a host route through lo0 for the bridge gateway.
        if own.is_some() && route.interface == "lo0" && route.address == ip + offset {
            continue;
        }
        let host_bits = 128 - prefix.min(route.prefix);
        ensure!(
            ip >> host_bits != route.address >> host_bits,
            "network overlaps host route {} on {}",
            route.destination,
            route.interface
        );
    }
    Ok(())
}

pub(super) fn enable(lease: &Lease, lock: &File) -> Result<super::relay::Relay> {
    let filter = command(PFCTL, &["-sr"])?;
    ensure!(
        super::network::references_filter_anchor(&filter),
        "managed networking requires the pf filter anchor shert/*"
    );
    let forwarding = command("/sbin/sysctl", &["-n", "net.inet6.ip6.forwarding"])?;
    let needs_forwarding = lease.routed
        || lease
            .pubs
            .iter()
            .any(|port| !port.host.is_some_and(|ip| ip.is_ipv4() || ip.is_loopback()));
    ensure!(
        !needs_forwarding || forwarding.trim() == "1",
        "enable net.inet6.ip6.forwarding for routed IPv6 or external IPv6 port publishing"
    );
    let mut rules = String::new();
    let mut bindings = Vec::new();
    let addresses = addresses()?;
    let egress4 = command(ROUTE, &["-n", "get", "-inet", "default"]).ok();
    let egress6 = command(ROUTE, &["-n", "get", "-inet6", "default"]).ok();
    let ingress4 = egress4.as_deref().and_then(network::route_interface);
    let ingress6 = egress6
        .as_deref()
        .and_then(network::route_interface)
        .or(ingress4);
    for port in &lease.pubs {
        let mut found = false;
        for (interface, address) in &addresses {
            let address = *address;
            let eligible = match port.host {
                None => true,
                Some(ip) if ip.is_unspecified() => ip.is_ipv4() == address.is_ipv4(),
                Some(ip) => ip == address,
            };
            if !eligible
                || bindings.iter().any(|(addr, proto, _)| {
                    *addr == std::net::SocketAddr::new(address, port.published)
                        && *proto == port.udp
                })
            {
                continue;
            }
            found = true;
            let (family, target) = if address.is_ipv4() {
                ("inet", IpAddr::V4(lease.address))
            } else {
                ("inet6", IpAddr::V6(lease.address6))
            };
            if !address.is_loopback() {
                let protocol = if port.udp { "udp" } else { "tcp" };
                rules.push_str(&format!(
                    "pass in quick on {interface} {family} proto {protocol} from any to {address} port {} rdr-to {target} port {} keep state label \"{}\"\n",
                    port.published, port.target, lease.label
                ));
            }
            bindings.push((
                std::net::SocketAddr::new(address, port.published),
                port.udp,
                std::net::SocketAddr::new(target, port.target),
            ));
        }
        ensure!(
            found,
            "no eligible host address for published port {}",
            port.published
        );
    }
    // Quick scoped rules leave existing unrelated host filtering in place.
    // State created by the publication exceptions above permits reply traffic.
    let group = bridge_group(lease);
    rules.push_str(&format!(
        "block in quick on ! {group} inet to {}\nblock in quick on ! {group} inet6 to {}\n",
        lease.address, lease.address6
    ));
    if !lease.routed
        && let Some(egress) = ingress6
    {
        rules.push_str(&format!(
            "block out quick on {egress} inet6 from {}\n",
            lease.address6
        ));
    }
    let relay = super::relay::Relay::start(&bindings, &addresses)?;
    anchor(&format!("shert/{}", lease.label), &rules, lock)?;
    Ok(relay)
}

pub(super) fn start_relay(
    state: &super::Record,
    lock: &File,
) -> Result<Option<super::relay::Relay>> {
    if !matches!(state.requested_network, Network::Managed { .. }) {
        return Ok(None);
    }
    let lease = read_lease(&state.token)?.context("missing managed-network lease")?;
    Ok(Some(enable(&lease, lock)?))
}

pub(super) fn dns_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn dns_config(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("dns-{}.conf", &key[..12]))
}

fn dns_control(dir: &Path, key: &str, action: &[&str]) -> Result<String> {
    let config = dns_config(dir, key);
    let mut args = vec![
        "-c",
        config.to_str().context("invalid DNS configuration path")?,
    ];
    args.extend(action);
    command("/usr/sbin/local-unbound-control", &args)
}

pub(super) fn dns_server(lease: &Lease) -> Result<Ipv4Addr> {
    let dir = host_dir()?;
    let config = dns_config(&dir, &lease.network);
    if dns_control(&dir, &lease.network, &["status"]).is_err() {
        let sock = dir.join(format!("dns-{}.sock", &lease.network[..12]));
        let pid = dir.join(format!("dns-{}.pid", &lease.network[..12]));
        let mask = u32::MAX << (32 - lease.prefix);
        let subnet = Ipv4Addr::from(u32::from(lease.gateway) & mask);
        let mut text = format!(
            "server:\n  interface: {}\n  access-control: {subnet}/{} allow\n  chroot: \"\"\n  directory: \"\"\n  username: \"unbound\"\n  pidfile: \"{}\"\n  use-syslog: yes\n  local-zone: \"shert.\" static\nremote-control:\n  control-enable: yes\n  control-interface: \"{}\"\n  control-use-cert: no\n",
            lease.gateway,
            lease.prefix,
            pid.display(),
            sock.display()
        );
        if let Ok(upstreams) = network::nameservers(&[]) {
            text.push_str("forward-zone:\n  name: \".\"\n");
            for upstream in upstreams {
                text.push_str(&format!("  forward-addr: {upstream}\n"));
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        file.write_all(text.as_bytes())?;
        file.persist(&config)?;
        let config = config.to_str().context("invalid DNS configuration path")?;
        command("/usr/sbin/local-unbound-checkconf", &[config])?;
        command("/usr/sbin/local-unbound", &["-c", config])?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while let Err(error) = dns_control(&dir, &lease.network, &["status"]) {
            if std::time::Instant::now() >= deadline {
                return Err(error);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    for live in records::<Lease>(&dir, "lease-")?
        .into_iter()
        .filter(|live| live.network == lease.network)
    {
        for name in live.dns_names() {
            for record in [
                format!("{name}.shert. 0 IN A {}", live.address),
                format!("{name}.shert. 0 IN AAAA {}", live.address6),
            ] {
                dns_control(&dir, &lease.network, &["local_data", &record])?;
            }
        }
    }
    Ok(lease.gateway)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_addresses_and_protocol_scope() -> Result<()> {
        let v6 = Port::parse("[::1]:5353:53/udp")?;
        assert_eq!(v6.host, Some(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(v6.udp);
        assert_eq!(v6.target, 53);
        let v4 = Port::parse("0.0.0.0:5353:53")?;
        assert!(!v4.udp);
        assert!(!bindings_overlap(v6.host, v4.host));
        assert!(bindings_overlap(None, v6.host));
        assert!(Port::parse("53:0").is_err());
        assert!(Port::parse("::1:5353:53").is_err());
        assert!(
            network_selection(
                "bridge".into(),
                vec![],
                vec!["5353:53/udp".into(), "127.0.0.1:5353:53/udp".into()],
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn parses_freebsd_abbreviated_routes_and_scoped_v6() {
        assert_eq!(
            route_destination("10.242.137/29", false),
            Some((u128::from(0x0af28900_u32) << 96, 29))
        );
        assert_eq!(
            route_destination("fe80::%vtnet0/64", true),
            Some((0xfe80 << 112, 64))
        );
        assert_eq!(route_destination("default", true), None);
        assert!(prefix4("10.242.137.2/29").is_err());
        assert!(prefix6("fd00::/64").is_err());
    }
}
