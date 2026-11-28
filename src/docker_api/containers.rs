use std::{net::IpAddr, path::Path, time::Duration};

use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::*;
use crate::{container, image, runtime};

pub(super) fn handle(
    root: &Path,
    method: &Method,
    path: &[&str],
    query: &Query,
    body: &Value,
) -> ApiResult<Reply> {
    match (method, path) {
        (&Method::GET, ["containers", "json"]) => list(root, query),
        (&Method::GET, ["containers", id, "json"]) => inspect(root, id),
        (&Method::POST, ["containers", "create"]) => create(root, query, body),
        (&Method::POST, ["containers", id, "start"]) => {
            let view = runtime::container_view(root, id)?;
            if matches!(view.state, runtime::Status::Running) {
                return Ok(empty(StatusCode::NOT_MODIFIED));
            }
            validate_fields(body, &[], "container start")?;
            let status = runtime::start(root, &view.id, false)?;
            if status != 0 {
                return Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("container {id} failed to start (exit {status})"),
                ));
            }
            Ok(empty(StatusCode::NO_CONTENT))
        }
        (&Method::POST, ["containers", id, "stop"]) => {
            let view = runtime::container_view(root, id)?;
            if !active(&view.state) {
                return Ok(empty(StatusCode::NOT_MODIFIED));
            }
            if query
                .get("signal")
                .is_some_and(|signal| !matches!(signal.as_str(), "" | "SIGTERM" | "TERM"))
            {
                return Err(ApiError::bad("stop only supports SIGTERM"));
            }
            let timeout = query
                .get("t")
                .map_or(Ok(10_u64), |value| value.parse())
                .map_err(|_| ApiError::bad("unsupported container stop timeout"))?;
            runtime::stop_graceful(root, &view.id, Duration::from_secs(timeout.min(3600)))?;
            Ok(empty(StatusCode::NO_CONTENT))
        }
        (&Method::POST, ["containers", id, "kill"]) => {
            let signal = match query.get("signal").map(String::as_str) {
                None | Some("" | "SIGKILL" | "KILL" | "9") => libc::SIGKILL,
                Some("SIGTERM" | "TERM" | "15") => libc::SIGTERM,
                Some("SIGINT" | "INT" | "2") => libc::SIGINT,
                Some(_) => return Err(ApiError::bad("unsupported container kill signal")),
            };
            runtime::kill(root, id, signal)?;
            Ok(empty(StatusCode::NO_CONTENT))
        }
        (&Method::DELETE, ["containers", id]) => {
            let view = runtime::container_view(root, id)?;
            if bool_param(query, "link", false)? {
                return Err(ApiError::bad("container link removal is unsupported"));
            }
            if active(&view.state) {
                if !bool_param(query, "force", false)? {
                    return Err(ApiError::conflict(format!("container {id} is running")));
                }
                runtime::stop_graceful(root, &view.id, Duration::ZERO)?;
            }
            // Docker's v flag only removes anonymous volumes.
            runtime::remove(root, &view.id)?;
            Ok(empty(StatusCode::NO_CONTENT))
        }
        _ => Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "container operation is outside Shert's Docker API subset",
        )),
    }
}

pub(super) fn active(state: &runtime::Status) -> bool {
    matches!(
        state,
        runtime::Status::Starting | runtime::Status::Running | runtime::Status::Stopping
    )
}

fn state(status: &runtime::Status) -> &'static str {
    match status {
        runtime::Status::Created => "created",
        runtime::Status::Starting => "created",
        runtime::Status::Running | runtime::Status::Stopping => "running",
        runtime::Status::Exited | runtime::Status::Failed | runtime::Status::Interrupted => {
            "exited"
        }
    }
}

pub(super) fn name(view: &runtime::ContainerView) -> &str {
    view.launch.name.as_deref().unwrap_or(&view.id)
}

fn image_ref(view: &runtime::ContainerView) -> &str {
    if view.launch.metadata.image_ref.is_empty() {
        &view.launch.image
    } else {
        &view.launch.metadata.image_ref
    }
}

fn image_id(root: &Path, view: &runtime::ContainerView) -> String {
    image::resolve_digest(root, &view.launch.image).map_or_else(
        |_| view.launch.image.clone(),
        |image| image.config_digest().to_owned(),
    )
}

pub(super) fn network_name(network: &runtime::Network) -> &str {
    match network {
        runtime::Network::None => "none",
        runtime::Network::Bridge { .. } => "bridge",
        runtime::Network::Managed { name, .. } => name,
    }
}

fn publish_bindings(network: &runtime::Network) -> (Map<String, Value>, Vec<Value>) {
    let mut bindings = Map::new();
    let mut ports = Vec::new();
    if let runtime::Network::Managed {
        ports: published, ..
    } = network
    {
        for port in published {
            let protocol = if port.udp { "udp" } else { "tcp" };
            let key = format!("{}/{protocol}", port.target);
            let ip = port
                .host
                .map_or_else(|| "0.0.0.0".into(), |ip| ip.to_string());
            let entry = bindings.entry(key).or_insert_with(|| json!([]));
            if let Some(values) = entry.as_array_mut() {
                values.push(json!({"HostIp": ip, "HostPort": port.published.to_string()}));
            }
            ports.push(json!({"IP": ip, "PrivatePort": port.target, "PublicPort": port.published, "Type": protocol}));
        }
    }
    (bindings, ports)
}

pub(super) fn endpoint(root: &Path, view: &runtime::ContainerView) -> Value {
    let network = network_name(&view.network);
    let info = if matches!(network, "none" | "bridge") {
        None
    } else {
        runtime::network_info(root, network).ok()
    };
    let active = view.ipv4.is_some() || view.ipv6.is_some();
    let network_id = info.as_ref().map_or(network, |network| network.id.as_str());
    let ip4 = view.ipv4.map(|ip| ip.to_string()).unwrap_or_default();
    let ip6 = view.ipv6.map(|ip| ip.to_string()).unwrap_or_default();
    let gateway = info
        .as_ref()
        .filter(|_| active)
        .and_then(|info| u32::from(info.subnet).checked_add(1))
        .map(std::net::Ipv4Addr::from)
        .map(|ip| ip.to_string())
        .unwrap_or_default();
    json!({
        "NetworkID": network_id, "EndpointID": if active { view.id.as_str() } else { "" },
        "Aliases": view.launch.metadata.aliases,
        "IPAMConfig": null, "Links": null, "DriverOpts": null, "MacAddress": "",
        "Gateway": gateway, "IPAddress": ip4,
        "IPPrefixLen": if view.ipv4.is_none() { 0 } else { info.as_ref().map_or(24, |network| network.prefix) },
        "GlobalIPv6Address": ip6,
        "GlobalIPv6PrefixLen": if view.ipv6.is_some() { 64 } else { 0 },
    })
}

fn mount_details(root: &Path, launch: &runtime::Launch) -> Vec<Value> {
    launch
        .mounts
        .iter()
        .map(|mount| {
            let mut value = json!({
                "Type": "tmpfs", "Source": "", "Destination": mount.target(),
                "Mode": if mount.read_only() { "ro" } else { "rw" },
                "RW": !mount.read_only(), "Propagation": "",
            });
            if let Some(name) = mount.volume_name() {
                value["Type"] = json!("volume");
                value["Name"] = json!(name);
                value["Driver"] = json!("local");
                if let Ok(info) = runtime::volume_info(root, name) {
                    value["Source"] = json!(info.mountpoint);
                }
            } else if let Some(source) = mount.bind_source() {
                value["Type"] = json!("bind");
                value["Source"] = json!(source);
            }
            value
        })
        .collect()
}

fn inspect(root: &Path, id: &str) -> ApiResult<Reply> {
    let view = runtime::container_view(root, id)?;
    let launch = &view.launch;
    let network = network_name(&view.network);
    let (ports, _) = publish_bindings(&view.network);
    let status = state(&view.state);
    let created = timestamp(view.created);
    let mut addresses = Map::new();
    addresses.insert(network.into(), endpoint(root, &view));
    Ok(ok(json!({
        "Id": view.id, "Name": format!("/{}", name(&view)), "Created": created,
        "Path": launch.command.first(), "Args": launch.command.get(1..).unwrap_or_default(),
        "Image": image_id(root, &view),
        "State": {
            "Status": status,
            "Running": active(&view.state),
            "Paused": false, "Restarting": false, "OOMKilled": false, "Dead": false,
            "ExitCode": view.exit_code.unwrap_or_default(), "Error": "",
            "StartedAt": timestamp(view.started), "FinishedAt": timestamp(view.finished),
        },
        "Config": {
            "Image": image_ref(&view), "Entrypoint": launch.metadata.entrypoint,
            "Cmd": launch.metadata.cmd, "Env": launch.env, "WorkingDir": launch.workdir,
            "Tty": launch.tty, "OpenStdin": launch.interactive, "User": launch.user,
            "Labels": launch.metadata.labels,
        },
        "HostConfig": {"NetworkMode": network, "PortBindings": ports,
            "RestartPolicy": {"Name": "no", "MaximumRetryCount": 0}, "AutoRemove": false},
        "NetworkSettings": {"Networks": addresses, "Ports": ports},
        "Mounts": mount_details(root, launch),
        "Platform": "freebsd",
    })))
}

fn list(root: &Path, query: &Query) -> ApiResult<Reply> {
    let all = bool_param(query, "all", false)?;
    if bool_param(query, "size", false)? {
        return Err(ApiError::bad("container size accounting is unsupported"));
    }
    let filters = filters(query, &["label", "name", "id", "status", "network"])?;
    let limit = query
        .get("limit")
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<usize>())
        .transpose()
        .map_err(|_| ApiError::bad("invalid container limit"))?;
    let mut containers = runtime::container_views(root)?;
    containers.sort_by_key(|view| std::cmp::Reverse(view.created));
    let results = containers.into_iter().filter(|view| {
        (all || limit.is_some() || active(&view.state)) && filters.iter().all(|(kind, matches)| {
            if kind == "label" {
                return labels_match(&view.launch.metadata.labels, matches);
            }
            matches.iter().any(|pattern| match kind.as_str() {
                "name" => name(view).contains(pattern.trim_start_matches('/')),
                "id" => view.id.starts_with(pattern),
                "status" => state(&view.state) == pattern,
                "network" => network_name(&view.network) == pattern,
                _ => false,
            })
        })
    }).take(limit.unwrap_or(usize::MAX)).map(|view| {
        let (_, ports) = publish_bindings(&view.network);
        let mut networks = Map::new();
        networks.insert(network_name(&view.network).into(), endpoint(root, &view));
        let state = state(&view.state);
        let status = match state {
            "exited" => format!("Exited ({})", view.exit_code.unwrap_or_default()),
            "running" => "Up".into(),
            _ => "Created".into(),
        };
        json!({
            "Id": view.id, "Names": [format!("/{}", name(&view))], "Image": image_ref(&view),
            "ImageID": image_id(root, &view), "Command": view.launch.command.join(" "),
            "Created": view.created.unwrap_or_default() / 1_000_000_000,
            "Ports": ports, "Labels": view.launch.metadata.labels, "State": state, "Status": status,
            "HostConfig": {"NetworkMode": network_name(&view.network)},
            "NetworkSettings": {"Networks": networks}, "Mounts": mount_details(root, &view.launch),
        })
    }).collect::<Vec<_>>();
    Ok(ok(json!(results)))
}

fn create(root: &Path, query: &Query, body: &Value) -> ApiResult<Reply> {
    validate_fields(
        body,
        &[
            "Image",
            "Entrypoint",
            "Cmd",
            "Env",
            "WorkingDir",
            "User",
            "Tty",
            "OpenStdin",
            "Labels",
            "HostConfig",
            "NetworkingConfig",
            "AttachStdout",
            "AttachStderr",
            "ExposedPorts",
        ],
        "container",
    )?;
    let reference = value_as::<String>(body, "Image")?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::bad("Image is required"))?;
    if let Some(platform) = query.get("platform").filter(|s| !s.is_empty())
        && platform != &format!("freebsd/{}", image::architecture()?)
    {
        return Err(ApiError::bad(format!("unsupported platform {platform}")));
    }
    let host = &body["HostConfig"];
    validate_fields(
        host,
        &[
            "NetworkMode",
            "PortBindings",
            "Mounts",
            "Binds",
            "RestartPolicy",
            "ConsoleSize",
            "LogConfig",
            "MemorySwappiness",
        ],
        "HostConfig",
    )?;
    if value_as::<[u16; 2]>(host, "ConsoleSize")?.is_some_and(|size| size != [0, 0]) {
        return Err(ApiError::bad("explicit console size is unsupported"));
    }
    validate_fields(&host["LogConfig"], &[], "LogConfig")?;
    if value_as::<i64>(host, "MemorySwappiness")?.is_some_and(|value| value != -1) {
        return Err(ApiError::bad("explicit memory swappiness is unsupported"));
    }
    let restart = &host["RestartPolicy"];
    validate_fields(restart, &["Name"], "RestartPolicy")?;
    if !matches!(restart["Name"].as_str(), None | Some("" | "no")) {
        return Err(ApiError::bad("restart policies are unsupported"));
    }
    let (network, aliases) = parse_network(root, host, &body["NetworkingConfig"])?;
    let mut mounts = Vec::new();
    for bind in value_default::<Vec<String>>(host, "Binds")? {
        mounts.push(
            runtime::MountSpec::parse_volume(&bind).map_err(|e| ApiError::bad(e.to_string()))?,
        );
    }
    for mount in value_default::<Vec<Value>>(host, "Mounts")? {
        mounts.push(parse_mount(&mount)?);
    }
    let options = container::CreateOptions {
        name: query.get("name").filter(|name| !name.is_empty()).cloned(),
        reference,
        command: value_as(body, "Cmd")?,
        entrypoint: value_as(body, "Entrypoint")?,
        env: env_map(value_default(body, "Env")?),
        workdir: value_as::<String>(body, "WorkingDir")?.filter(|directory| !directory.is_empty()),
        user: value_as::<String>(body, "User")?.filter(|user| !user.is_empty()),
        tty: value_default(body, "Tty")?,
        interactive: value_default(body, "OpenStdin")?,
        mounts,
        labels: value_default(body, "Labels")?,
        aliases,
        ..Default::default()
    };
    if options.interactive {
        return Err(ApiError::bad(
            "OpenStdin requires interactive attach, which is outside the Docker API subset",
        ));
    }
    if let Some(project) = options.labels.get("com.docker.compose.project") {
        if let runtime::Network::Managed { name, .. } = &network
            && name != "bridge"
        {
            let resource = runtime::network_info(root, name)?;
            check_compose_resource(project, name, &resource.metadata)?;
        }
        for name in options
            .mounts
            .iter()
            .filter_map(runtime::MountSpec::volume_name)
        {
            let resource = runtime::volume_info(root, name)?;
            check_compose_resource(project, name, &resource.metadata)?;
        }
    }
    let id = container::create(root, network, options)?;
    Ok(json_reply(
        StatusCode::CREATED,
        json!({"Id": id, "Warnings": []}),
    ))
}

fn check_compose_resource(
    project: &str,
    name: &str,
    resource: &runtime::ResourceMetadata,
) -> ApiResult<()> {
    if resource.owner.is_some()
        || resource
            .labels
            .get("com.docker.compose.project")
            .map(String::as_str)
            != Some(project)
    {
        return Err(ApiError::conflict(format!(
            "resource {name} belongs to a different project"
        )));
    }
    Ok(())
}

fn parse_mount(mount: &Value) -> ApiResult<runtime::MountSpec> {
    validate_fields(
        mount,
        &[
            "Type",
            "Source",
            "Target",
            "ReadOnly",
            "BindOptions",
            "VolumeOptions",
        ],
        "mount",
    )?;
    let source: String =
        value_as(mount, "Source")?.ok_or_else(|| ApiError::bad("mount Source is required"))?;
    let target: PathBuf =
        value_as(mount, "Target")?.ok_or_else(|| ApiError::bad("mount Target is required"))?;
    let read_only = value_default(mount, "ReadOnly")?;
    let bind = &mount["BindOptions"];
    let volume = &mount["VolumeOptions"];
    match mount["Type"].as_str() {
        Some("volume") => {
            validate_fields(bind, &[], "BindOptions")?;
            validate_fields(volume, &["NoCopy"], "VolumeOptions")?;
            runtime::MountSpec::named(
                &source,
                target,
                read_only,
                !value_default::<bool>(volume, "NoCopy")?,
            )
        }
        Some("bind") => {
            validate_fields(volume, &[], "VolumeOptions")?;
            validate_fields(bind, &["Propagation"], "BindOptions")?;
            if !matches!(
                bind["Propagation"].as_str(),
                None | Some("" | "rprivate" | "private")
            ) {
                return Err(ApiError::bad("unsupported bind mount propagation"));
            }
            runtime::MountSpec::bind(source.into(), target, read_only)
        }
        _ => return Err(ApiError::bad("unsupported mount type")),
    }
    .map_err(|e| ApiError::bad(e.to_string()))
}

fn parse_network(
    root: &Path,
    host: &Value,
    network: &Value,
) -> ApiResult<(runtime::Network, Vec<String>)> {
    validate_fields(network, &["EndpointsConfig"], "NetworkingConfig")?;
    let mut name = value_default::<String>(host, "NetworkMode")?;
    if name.is_empty() || name == "default" {
        name = "bridge".into();
    }
    let mut aliases = Vec::new();
    let endpoints = value_default::<BTreeMap<String, Value>>(network, "EndpointsConfig")?;
    if endpoints.len() > 1 {
        return Err(ApiError::bad("one network attachment is supported"));
    }
    if let Some((endpoint_name, endpoint)) = endpoints.into_iter().next() {
        validate_fields(&endpoint, &["Aliases", "NetworkID"], "endpoint")?;
        let endpoint_name = if endpoint_name == "default" {
            "bridge".into()
        } else {
            endpoint_name
        };
        if !matches!(name.as_str(), "bridge" | "none")
            && name != endpoint_name
            && endpoint["NetworkID"].as_str() != Some(name.as_str())
        {
            return Err(ApiError::bad("network mode differs from endpoint"));
        }
        name = endpoint_name;
        aliases = value_default(&endpoint, "Aliases")?;
    }
    if !matches!(name.as_str(), "none" | "bridge") {
        name = runtime::network_info(root, &name)?.name;
    }
    let ports = parse_ports(&host["PortBindings"])?;
    let result = runtime::network_selection(name, vec![], ports)
        .map_err(|e| ApiError::bad(e.to_string()))?;
    Ok((result, aliases))
}

fn parse_ports(value: &Value) -> ApiResult<Vec<String>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let entries = value
        .as_object()
        .ok_or_else(|| ApiError::bad("PortBindings must be an object"))?;
    let mut ports = Vec::new();
    for (target, bindings) in entries {
        let bindings = bindings
            .as_array()
            .ok_or_else(|| ApiError::bad("port bindings must be a list"))?;
        for binding in bindings {
            validate_fields(binding, &["HostIp", "HostPort"], "port binding")?;
            let address = value_default::<String>(binding, "HostIp")?;
            let host = if address.is_empty() {
                String::new()
            } else {
                match address
                    .parse::<IpAddr>()
                    .map_err(|_| ApiError::bad("invalid publish address"))?
                {
                    IpAddr::V4(ip) => format!("{ip}:"),
                    IpAddr::V6(ip) => format!("[{ip}]:"),
                }
            };
            let published = value_as::<String>(binding, "HostPort")?
                .filter(|port| !port.is_empty())
                .ok_or_else(|| ApiError::bad("a fixed HostPort is required"))?;
            ports.push(format!("{host}{published}:{target}"));
        }
    }
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_default_endpoint_uses_the_builtin_bridge() {
        let root = Path::new("/unused-shert-store");
        let host = json!({"NetworkMode": "default"});
        for networking in [Value::Null, json!({"EndpointsConfig": {"default": {}}})] {
            let (network, aliases) = parse_network(root, &host, &networking).unwrap();
            assert!(matches!(network, runtime::Network::Bridge { .. }));
            assert!(aliases.is_empty());
        }
    }
}
