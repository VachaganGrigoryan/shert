use std::{net::IpAddr, path::Path};

use hyper::{Method, StatusCode};
use serde_json::{Value, json};

use super::*;
use crate::{image, runtime};

pub(super) fn handle(
    root: &Path,
    method: &Method,
    path: &[&str],
    query: &Query,
    body: &Value,
) -> ApiResult<Reply> {
    match (method, path) {
        (&Method::GET, ["networks"]) => network_list(root, query),
        (&Method::GET, ["networks", id]) => {
            let network = runtime::network_info(root, id)?;
            Ok(ok(network_json(root, &network)?))
        }
        (&Method::POST, ["networks", "create"]) => network_create(root, body),
        (&Method::DELETE, ["networks", id]) => {
            let name = runtime::network_info(root, id)?.name;
            runtime::network_rm(root, &name)?;
            Ok(empty(StatusCode::NO_CONTENT))
        }
        (&Method::GET, ["volumes"]) => {
            let filters = filters(query, &["label", "name", "driver"])?;
            let volumes = runtime::volume_infos(root)?
                .into_iter()
                .filter(|volume| {
                    matches_filters(&volume.name, "", "local", &volume.metadata.labels, &filters)
                })
                .map(|volume| volume_json(&volume))
                .collect::<Vec<_>>();
            Ok(ok(json!({"Volumes": volumes, "Warnings": []})))
        }
        (&Method::GET, ["volumes", name]) => {
            let volume = runtime::volume_info(root, name)?;
            Ok(ok(volume_json(&volume)))
        }
        (&Method::POST, ["volumes", "create"]) => volume_create(root, body),
        (&Method::DELETE, ["volumes", name]) => {
            runtime::volume_rm(root, name)?;
            Ok(empty(StatusCode::NO_CONTENT))
        }
        (&Method::GET, ["images", "json"]) => images(root, query),
        (&Method::GET, ["images", reference @ .., "json"]) if !reference.is_empty() => {
            let reference = reference.join("/");
            let (image, tags) = lookup_image(root, &reference)?;
            let (os, arch) = image.platform();
            let ports = &image.config.exposed_ports;
            Ok(ok(json!({
                "Id": image.config_digest(), "RepoTags": tags,
                "RepoDigests": [], "Size": 0, "Os": os, "Architecture": arch,
                "Config": {
                    "Entrypoint": image.config.entrypoint,
                    "Cmd": image.config.cmd,
                    "Env": image.config.env,
                    "WorkingDir": image.config.workdir,
                    "User": image.config.user,
                    "ExposedPorts": ports,
                    "Labels": image.config.labels,
                },
                "RootFS": {"Type": "layers", "Layers": image.diff_ids()},
            })))
        }
        _ => Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "resource operation is outside Shert's Docker API subset",
        )),
    }
}

pub(super) fn info(root: &Path) -> ApiResult<Reply> {
    let containers = runtime::container_views(root)?;
    let running = containers
        .iter()
        .filter(|view| containers::active(&view.state))
        .count();
    Ok(ok(json!({
        "Name": "shert", "ID": "shert", "ServerVersion": env!("CARGO_PKG_VERSION"),
        "OSType": "freebsd", "OperatingSystem": "FreeBSD",
        "Architecture": std::env::consts::ARCH,
        "Driver": "shert", "DockerRootDir": root,
        "Containers": containers.len(), "ContainersRunning": running,
        "ContainersPaused": 0, "ContainersStopped": containers.len() - running,
        "Images": image::list(root)?.len(),
        "Swarm": {"LocalNodeState": "inactive"},
        "Plugins": {"Network": ["bridge"], "Volume": ["local"], "Log": []},
        "Warnings": [],
    })))
}

fn matches_filters(
    name: &str,
    id: &str,
    driver: &str,
    labels: &Labels,
    filters: &BTreeMap<String, Vec<String>>,
) -> bool {
    filters.iter().all(|(key, values)| match key.as_str() {
        "label" => labels_match(labels, values),
        "id" => values.iter().any(|prefix| id.starts_with(prefix)),
        "name" => values.iter().any(|needle| name.contains(needle)),
        "driver" => values.iter().any(|candidate| driver == candidate),
        "scope" => values.iter().any(|scope| scope == "local"),
        _ => false,
    })
}

fn volume_json(volume: &runtime::VolumeInfo) -> Value {
    json!({
        "Name": volume.name, "Driver": "local", "Mountpoint": volume.mountpoint,
        "Labels": volume.metadata.labels, "Scope": "local", "Options": {},
    })
}

fn volume_create(root: &Path, body: &Value) -> ApiResult<Reply> {
    validate_fields(body, &["Name", "Driver", "Labels"], "volume")?;
    let name = value_as::<String>(body, "Name")?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::bad("a named volume is required"))?;
    if !matches!(body["Driver"].as_str(), None | Some("" | "local")) {
        return Err(ApiError::bad("only the local volume driver is supported"));
    }
    let metadata = runtime::ResourceMetadata {
        labels: value_default(body, "Labels")?,
        owner: None,
    };
    let volume = runtime::volume_create_with(root, &name, metadata)?;
    Ok(json_reply(StatusCode::CREATED, volume_json(&volume)))
}

fn network_json(root: &Path, info: &runtime::NetworkInfo) -> ApiResult<Value> {
    let mut attached = Map::new();
    for view in runtime::container_views(root)? {
        if containers::network_name(&view.network) != info.name || !containers::active(&view.state)
        {
            continue;
        }
        let ip4 = view
            .ipv4
            .map(|addr| format!("{addr}/{}", info.prefix))
            .unwrap_or_default();
        let ip6 = view
            .ipv6
            .map(|addr| format!("{addr}/64"))
            .unwrap_or_default();
        attached.insert(
            view.id.clone(),
            json!({
                "Name": containers::name(&view), "EndpointID": view.id,
                "IPv4Address": ip4, "IPv6Address": ip6, "MacAddress": "",
            }),
        );
    }
    let gateway = std::net::Ipv4Addr::from(u32::from(info.subnet).saturating_add(1));
    Ok(json!({
        "Name": info.name, "Id": info.id, "Driver": "bridge", "Scope": "local",
        "EnableIPv6": true, "EnableIPv4": true, "Attachable": false, "Internal": false,
        "Ingress": false, "ConfigOnly": false, "Options": {}, "Labels": info.metadata.labels,
        "Containers": attached, "IPAM": {
            "Driver": "default", "Config": [
                {"Subnet": format!("{}/{}", info.subnet, info.prefix), "Gateway": gateway},
                {"Subnet": format!("{}/64", info.ipv6)}
            ],
        },
    }))
}

fn network_list(root: &Path, query: &Query) -> ApiResult<Reply> {
    let filters = filters(query, &["label", "name", "driver", "id", "scope"])?;
    let networks = runtime::network_infos(root)?
        .into_iter()
        .filter(|network| {
            matches_filters(
                &network.name,
                &network.id,
                "bridge",
                &network.metadata.labels,
                &filters,
            )
        })
        .map(|network| network_json(root, &network))
        .collect::<ApiResult<Vec<_>>>()?;
    Ok(ok(json!(networks)))
}

fn network_create(root: &Path, body: &Value) -> ApiResult<Reply> {
    validate_fields(
        body,
        &[
            "Name",
            "Driver",
            "Labels",
            "IPAM",
            "EnableIPv6",
            "EnableIPv4",
            "CheckDuplicate",
        ],
        "network",
    )?;
    let name = value_as::<String>(body, "Name")?
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::bad("network Name is required"))?;
    if !matches!(body["Driver"].as_str(), None | Some("" | "bridge")) {
        return Err(ApiError::bad("only the bridge network driver is supported"));
    }
    if value_as::<bool>(body, "EnableIPv4")? == Some(false) {
        return Err(ApiError::bad("IPv4 allocation cannot be disabled"));
    }
    let ipam = &body["IPAM"];
    validate_fields(ipam, &["Driver", "Config"], "IPAM")?;
    if !matches!(ipam["Driver"].as_str(), None | Some("" | "default")) {
        return Err(ApiError::bad("only default IPAM is supported"));
    }
    let mut subnet = None;
    let mut subnet6 = None;
    for entry in value_default::<Vec<Value>>(ipam, "Config")? {
        validate_fields(&entry, &["Subnet"], "IPAM.Config")?;
        let cidr = value_as::<String>(&entry, "Subnet")?
            .filter(|cidr| !cidr.is_empty())
            .ok_or_else(|| ApiError::bad("IPAM Subnet is required"))?;
        let addr = cidr
            .split_once('/')
            .and_then(|(addr, _)| addr.parse::<IpAddr>().ok())
            .ok_or_else(|| ApiError::bad("invalid IPAM subnet"))?;
        let field = if addr.is_ipv4() {
            &mut subnet
        } else {
            &mut subnet6
        };
        if field.replace(cidr).is_some() {
            return Err(ApiError::bad(
                "at most one subnet per address family is supported",
            ));
        }
    }
    if value_as::<bool>(body, "EnableIPv6")? == Some(false) && subnet6.is_some() {
        return Err(ApiError::bad("IPv6 subnet given with IPv6 disabled"));
    }
    let metadata = runtime::ResourceMetadata {
        labels: value_default(body, "Labels")?,
        owner: None,
    };
    let info =
        runtime::network_create_with(root, &name, subnet.as_deref(), subnet6.as_deref(), metadata)?;
    Ok(json_reply(
        StatusCode::CREATED,
        json!({"Id": info.id, "Warning": ""}),
    ))
}

fn lookup_image(root: &Path, reference: &str) -> ApiResult<(image::Image, Vec<String>)> {
    let tags = image::list(root)?;
    let image = match image::resolve(root, reference) {
        Ok(image) => image,
        Err(error) if reference.starts_with("sha256:") || is_hex(reference) => {
            let prefix = reference.strip_prefix("sha256:").unwrap_or(reference);
            let mut found: Option<image::Image> = None;
            for (_, digest) in &tags {
                if found.as_ref().is_some_and(|image| image.digest == *digest) {
                    continue;
                }
                let candidate = image::resolve_digest(root, digest)?;
                if candidate
                    .config_digest()
                    .strip_prefix("sha256:")
                    .is_some_and(|value| value.starts_with(prefix))
                    || candidate
                        .digest
                        .strip_prefix("sha256:")
                        .is_some_and(|value| value.starts_with(prefix))
                {
                    if found.is_some() {
                        return Err(ApiError::conflict("ambiguous image ID"));
                    }
                    found = Some(candidate);
                }
            }
            found.ok_or_else(|| ApiError::missing(format!("no such image {reference}: {error}")))?
        }
        Err(error) => return Err(error.into()),
    };
    let tags = tags
        .into_iter()
        .filter_map(|(tag, digest)| (digest == image.digest).then_some(tag))
        .collect();
    Ok((image, tags))
}

fn is_hex(value: &str) -> bool {
    value.len() >= 4 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn images(root: &Path, query: &Query) -> ApiResult<Reply> {
    let filters = filters(query, &["reference"])?;
    let mut by_digest = BTreeMap::<String, Vec<String>>::new();
    for (tag, digest) in image::list(root)? {
        by_digest.entry(digest).or_default().push(tag);
    }
    let mut values = Vec::with_capacity(by_digest.len());
    for (digest, tags) in by_digest {
        if let Some(patterns) = filters.get("reference")
            && !patterns.iter().any(|pattern| {
                tags.iter().any(|tag| {
                    if let (Ok(left), Ok(right)) = (
                        pattern.parse::<oci_client::Reference>(),
                        tag.parse::<oci_client::Reference>(),
                    ) {
                        left.whole() == right.whole()
                    } else {
                        glob::Pattern::new(pattern).is_ok_and(|pattern| pattern.matches(tag))
                    }
                })
            })
        {
            continue;
        }
        let image = image::resolve_digest(root, &digest)?;
        let (os, arch) = image.platform();
        values.push(json!({
            "Id": image.config_digest(), "RepoTags": tags, "RepoDigests": [],
            "Size": 0, "Created": 0, "Containers": -1, "Labels": image.config.labels,
            "Os": os, "Architecture": arch,
        }));
    }
    Ok(ok(json!(values)))
}
