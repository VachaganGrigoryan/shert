use crate::{build, container, context, image, runtime};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand, ValueEnum};
use image::ImagePlatform;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct Options {
    #[arg(short = 'f', long = "file")]
    files: Vec<PathBuf>,
    #[arg(short = 'p', long = "project-name", global = true)]
    name: Option<String>,
    #[arg(long = "env-file", global = true)]
    env_files: Vec<PathBuf>,
    #[arg(long = "profile", global = true)]
    profiles: Vec<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    Config {
        #[arg(long, value_enum, default_value = "yaml")]
        format: Format,
    },
    Up {
        #[arg(short, long)]
        detach: bool,
        #[arg(long)]
        build: bool,
    },
    Logs {
        #[arg(short, long)]
        follow: bool,
        services: Vec<String>,
    },
    Down {
        #[arg(short = 'v', long)]
        volumes: bool,
    },
    /// Start the existing containers of a prepared project.
    Start,
    /// Stop a prepared project and keep its containers, networks, and volumes.
    Stop,
    /// List containers and health for a prepared project.
    Ps {
        #[arg(short = 'a', long)]
        all: bool,
        services: Vec<String>,
    },
    /// Run a command in a running project service.
    Exec {
        #[arg(short = 'T', long)]
        no_tty: bool,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        interactive: bool,
        service: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Yaml,
    Json,
}

#[derive(Serialize)]
struct Request<'a> {
    version: u32,
    files: &'a [PathBuf],
    env_files: &'a [PathBuf],
    profiles: &'a [String],
    name: Option<&'a str>,
    format: &'a str,
    execution: bool,
}

#[derive(Deserialize)]
struct Response {
    version: u32,
    #[serde(default)]
    config: String,
    project: Option<Value>,
    #[serde(default)]
    healthchecks: BTreeMap<String, container::HealthOverride>,
    #[serde(default)]
    error: String,
}

impl Options {
    pub fn is_config(&self) -> bool {
        matches!(self.action, Action::Config { .. })
    }

    pub fn reads_prepared(&self) -> bool {
        matches!(self.action, Action::Ps { .. } | Action::Exec { .. })
    }

    pub fn saved_project(&self) -> Result<Option<&str>> {
        if !matches!(self.action, Action::Start | Action::Stop) {
            return Ok(None);
        }
        let name = self
            .name
            .as_deref()
            .context("compose start and stop require -p PROJECT")?;
        validate_project(name)?;
        ensure!(
            self.files.is_empty() && self.env_files.is_empty() && self.profiles.is_empty(),
            "compose start and stop use saved launches; omit -f, --env-file, and --profile"
        );
        Ok(Some(name))
    }

    fn load(&self, format: &str, execution: bool) -> Result<Response> {
        let helper = crate::frontend::resolve()?;
        let input = serde_json::to_vec(&Request {
            version: 2,
            files: &self.files,
            env_files: &self.env_files,
            profiles: &self.profiles,
            name: self.name.as_deref(),
            format,
            execution,
        })?;
        // Compose interpolation uses the caller's environment. This is a separate
        // helper mode from the environment-cleared Dockerfile parser protocol.
        let mut child = Command::new(&helper)
            .arg("compose")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("launch paired helper {}", helper.display()))?;
        let wrote = child
            .stdin
            .take()
            .context("missing Compose helper stdin")?
            .write_all(&input);
        let output = child.wait_with_output()?;
        wrote.context("send Compose helper request")?;
        ensure!(
            output.status.success(),
            "Compose helper exited with {}",
            output.status
        );
        let parsed: Response =
            serde_json::from_slice(&output.stdout).context("decode Compose helper response")?;
        ensure!(
            parsed.version == 2,
            "incompatible Compose helper protocol {} from {}; expected v2, install matching Shert executables",
            parsed.version,
            helper.display()
        );
        ensure!(parsed.error.is_empty(), "{}", parsed.error);
        Ok(parsed)
    }

    pub fn config(&self) -> Result<i32> {
        let Action::Config { format } = self.action else {
            unreachable!()
        };
        let format = match format {
            Format::Yaml => "yaml",
            Format::Json => "json",
        };
        print!("{}", self.load(format, false)?.config);
        Ok(0)
    }

    pub(crate) fn execute_for_platform(self, root: &Path, platform: ImagePlatform) -> Result<i32> {
        match self.action {
            Action::Up { build, detach } => {
                let response = self.load("json", true)?;
                let mut project: Project =
                    serde_json::from_value(response.project.context("missing Compose project")?)?;
                project.healthchecks = response.healthchecks;
                project.up(root, build, detach, platform)?;
            }
            Action::Down { volumes } => {
                let name = self.project_name()?;
                State::down(root, &name, volumes, platform)?;
            }
            Action::Start | Action::Stop => {
                let name = self
                    .saved_project()?
                    .context("missing saved project name")?;
                let lock = ProjectLock::open(root, name, false)?;
                let state = lock.load()?;
                ensure!(
                    !state.order.is_empty(),
                    "Compose project {name} has no saved launches; run compose up first"
                );
                runtime::recover_project(root, name)?;
                if matches!(self.action, Action::Start) {
                    state.start(root, name, platform)?;
                } else {
                    state.stop(root, name, platform)?;
                }
            }
            Action::Logs {
                follow,
                ref services,
            } => {
                let name = self.project_name()?;
                State::logs(root, &name, follow, services)?;
            }
            Action::Ps { all, ref services } => {
                State::ps(root, &self.project_name()?, all, services)?
            }
            Action::Exec {
                no_tty,
                interactive,
                ref service,
                ref command,
            } => {
                let tty = !no_tty
                    && interactive
                    && io::stdout().is_terminal()
                    && io::stdin().is_terminal();
                ensure!(
                    platform != ImagePlatform::DarwinArm64 || !tty,
                    "Darwin Compose exec requires -T when using a terminal"
                );
                return State::exec(
                    root,
                    &self.project_name()?,
                    service,
                    command,
                    interactive,
                    tty,
                );
            }
            Action::Config { .. } => unreachable!(),
        }
        Ok(0)
    }

    fn project_name(&self) -> Result<String> {
        if let Some(name) = &self.name {
            validate_project(name)?;
            return Ok(name.clone());
        }
        let response = self.load("json", false)?;
        let config: Value = serde_json::from_str(&response.config)?;
        let name = config["name"]
            .as_str()
            .context("missing Compose project name")?;
        validate_project(name)?;
        Ok(name.to_owned())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    name: String,
    services: BTreeMap<String, Value>,
    #[serde(default)]
    networks: BTreeMap<String, ProjectNetwork>,
    #[serde(default)]
    volumes: BTreeMap<String, ProjectVolume>,
    #[serde(skip)]
    healthchecks: BTreeMap<String, container::HealthOverride>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    image: Option<String>,
    build: Option<LocalBuild>,
    command: Option<Vec<String>>,
    entrypoint: Option<Vec<String>>,
    working_dir: Option<String>,
    user: Option<String>,
    #[serde(default)]
    environment: BTreeMap<String, Option<String>>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    networks: BTreeMap<String, Option<Endpoint>>,
    network_mode: Option<String>,
    #[serde(default)]
    volumes: Vec<Mount>,
    #[serde(default)]
    ports: Vec<Port>,
    #[serde(default)]
    depends_on: BTreeMap<String, Dependency>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dependency {
    condition: String,
    #[serde(default)]
    restart: bool,
    required: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    #[serde(default)]
    aliases: Vec<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectNetwork {
    name: String,
    #[serde(default)]
    driver: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    ipam: Ipam,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ipam {
    #[serde(default)]
    driver: String,
    #[serde(default)]
    config: Vec<Pool>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pool {
    subnet: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectVolume {
    name: String,
    #[serde(default)]
    driver: String,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalBuild {
    context: PathBuf,
    dockerfile: Option<PathBuf>,
    target: Option<String>,
    #[serde(default)]
    args: BTreeMap<String, Option<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mount {
    #[serde(rename = "type")]
    kind: String,
    source: String,
    target: PathBuf,
    #[serde(default)]
    read_only: bool,
    bind: Option<Bind>,
    volume: Option<NamedMount>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bind {
    #[serde(default, rename = "create_host_path")]
    _create_host_path: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NamedMount {
    #[serde(default)]
    nocopy: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Port {
    target: u16,
    published: String,
    protocol: String,
    host_ip: Option<std::net::IpAddr>,
    mode: String,
}

impl Port {
    fn binding(&self) -> Result<String> {
        ensure!(
            self.mode == "ingress" || self.mode == "host",
            "unsupported port mode"
        );
        let published = self
            .published
            .parse::<u16>()
            .context("port must have a fixed published port")?;
        ensure!(published != 0 && self.target != 0, "ports must be nonzero");
        let host = match self.host_ip {
            Some(std::net::IpAddr::V6(address)) => format!("[{address}]:"),
            Some(address) => format!("{address}:"),
            None => String::new(),
        };
        Ok(format!(
            "{host}{published}:{}/{}",
            self.target, self.protocol
        ))
    }
}

struct Desired {
    options: container::CreateOptions,
    network: runtime::Network,
    darwin_publish: Option<u16>,
    build: Option<LocalBuild>,
    dependencies: Vec<String>,
    healthy_dependencies: Vec<String>,
}

struct Prepared {
    launch: runtime::Launch,
    image: image::Image,
    network: runtime::Network,
    fingerprint: String,
}

impl Project {
    fn up(
        mut self,
        root: &Path,
        rebuild: bool,
        detach: bool,
        platform: ImagePlatform,
    ) -> Result<()> {
        validate_project(&self.name)?;
        let desired = self.desired(platform)?;
        ensure!(!desired.is_empty(), "no Compose services selected");
        let order = dependency_order(&desired)?;
        let owner = self.name.as_str();
        let _signals = Signals::install()?;
        let lock = ProjectLock::new(root, owner)?;
        let mut state = lock.load()?;
        let networks = self
            .networks
            .iter()
            .map(|(key, network)| Ok((key.clone(), fingerprint(network)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        ensure!(
            state
                .networks
                .iter()
                .all(|(name, value)| networks.get(name) == Some(value)),
            "project network definitions changed; run compose down first"
        );
        ensure!(
            state.order.iter().all(|name| desired.contains_key(name)),
            "project services were removed; run compose down first"
        );
        self.check_resource_owners(root, platform)?;
        let mut existing = runtime::container_views(root)?;
        for service in desired.values() {
            let name = service.options.name.as_deref();
            ensure!(
                existing
                    .iter()
                    .all(|view| view.launch.name.as_deref() != name
                        || view.launch.metadata.owner.as_deref() == Some(owner)),
                "container name {} belongs to another owner",
                name.unwrap_or_default()
            );
        }

        // Build definitions can provide a tag used by an image-only service.
        for name in &order {
            let service = &desired[name];
            if let Some(spec) = &service.build {
                let tag = &service.options.reference;
                let missing = match image::resolve_for_platform(root, tag, platform) {
                    Ok(_) => false,
                    Err(error) if error.is::<image::MissingImage>() => true,
                    Err(error) => return Err(error),
                };
                if rebuild || missing {
                    let explicit = spec.dockerfile.as_ref().map(|path| spec.context.join(path));
                    let file = context::compose_recipe(&spec.context, explicit.as_deref())
                        .with_context(|| format!("select build file for Compose service {name}"))?;
                    build::build_for_platform(
                        root,
                        build::Options {
                            file: Some(&file),
                            tag,
                            context: &spec.context,
                            arguments: spec
                                .args
                                .iter()
                                .filter_map(|(key, value)| {
                                    value.as_ref().map(|value| (key.clone(), value.clone()))
                                })
                                .collect(),
                            network: runtime::Network::None,
                            target: spec.target.as_deref(),
                            platform: None,
                            no_cache: false,
                            named_contexts: Vec::new(),
                        },
                        platform,
                    )
                    .with_context(|| format!("build Compose service {name}"))?;
                }
            }
        }
        let healthy_dependencies: BTreeMap<_, _> = desired
            .iter()
            .filter(|(_, spec)| !spec.healthy_dependencies.is_empty())
            .map(|(name, spec)| (name.clone(), spec.healthy_dependencies.clone()))
            .collect();
        let mut prepared = BTreeMap::new();
        for (name, spec) in desired {
            let reference = &spec.options.reference;
            if !reference.starts_with("sha256:")
                && let Err(error) = image::resolve_for_platform(root, reference, platform)
            {
                if !error.is::<image::MissingImage>() {
                    return Err(error);
                }
                if platform == ImagePlatform::DarwinArm64
                    && reference
                        .parse::<oci_client::Reference>()?
                        .digest()
                        .is_none()
                {
                    return Err(error).context(format!(
                        "Compose service {name}: pull or build the Darwin image locally, or pin it by digest"
                    ));
                }
                image::pull(root, reference, platform)
                    .with_context(|| format!("pull Compose service {name}"))?;
            }
            let (mut launch, image) = container::resolve_for_platform(root, spec.options, platform)
                .with_context(|| format!("resolve Compose service {name}"))?;
            if platform == ImagePlatform::DarwinArm64 {
                launch.metadata.darwin_publish = spec.darwin_publish;
            }
            runtime::validate_launch(&launch).with_context(|| format!("service {name}"))?;
            let fingerprint = fingerprint(&(&launch, &spec.network))?;
            prepared.insert(
                name,
                Prepared {
                    launch,
                    image,
                    network: spec.network,
                    fingerprint,
                },
            );
        }
        validate_health_edges(&order, &healthy_dependencies, |name| {
            prepared
                .get(name)
                .is_some_and(|service| service.launch.health.is_some())
        })?;

        // Record intent before touching resources. Authoritative ownership lives
        // with the resources, so retry can find allocations made before a crash.
        state.networks = networks;
        state.order.clone_from(&order);
        state.healthy_dependencies = healthy_dependencies;
        lock.save(&state)?;
        for (key, network) in &self.networks {
            runtime::network_create_with(
                root,
                &network.name,
                network.ipam.config.first().map(|pool| pool.subnet.as_str()),
                None,
                metadata(owner, "network", key, &network.labels),
            )
            .with_context(|| format!("create Compose network {key}"))?;
        }
        for (key, volume) in &self.volumes {
            runtime::volume_create_with(
                root,
                &volume.name,
                metadata(owner, "volume", key, &volume.labels),
            )
            .with_context(|| format!("create Compose volume {key}"))?;
        }

        let mut sessions = Vec::new();
        let mut containers = BTreeMap::new();
        for name in &order {
            let service = prepared.remove(name).context("missing prepared service")?;
            let position = existing
                .iter()
                .position(|view| view.launch.name == service.launch.name);
            let prior = position.map(|index| existing.swap_remove(index));
            let prior = match prior {
                Some(view)
                    if fingerprint(&(&view.launch, &view.network))? != service.fingerprint =>
                {
                    runtime::stop_graceful(root, &view.id, GRACE)?;
                    runtime::remove_owned(root, &view.id, owner)?;
                    None
                }
                other => other,
            };
            let (id, generation) = match prior {
                Some(view) => (
                    view.id,
                    (view.state == runtime::Status::Running).then_some(view.generation),
                ),
                None => {
                    let id = runtime::prepare_run_for_platform(
                        root,
                        false,
                        service.network,
                        service.launch,
                        |path| image::unpack(root, &service.image, path),
                        platform,
                    )?
                    .id()
                    .to_owned();
                    (id, None)
                }
            };
            if !detach {
                let mode = runtime::LogMode::Attach { history: false };
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                let mode = match (platform, generation) {
                    (ImagePlatform::DarwinArm64, Some(generation)) => {
                        runtime::LogMode::AttachGeneration {
                            generation,
                            history: false,
                        }
                    }
                    _ => mode,
                };
                sessions.push(Session::open(root, name, &id, mode)?);
            }
            containers.insert(name.clone(), (id, generation));
        }
        let darwin_foreground = platform == ImagePlatform::DarwinArm64 && !detach;
        let Some(generations) = state.start_services(
            root,
            &containers,
            platform,
            darwin_foreground.then_some(sessions.as_mut_slice()),
        )?
        else {
            return Ok(());
        };
        drop(lock);
        if !detach {
            let result = stream(&mut sessions, true);
            if INTERRUPTED.load(Ordering::Relaxed) || (darwin_foreground && result.is_err()) {
                let _lock = ProjectLock::new(root, owner)?;
                let mut stop_result = Ok(());
                for name in order.iter().rev() {
                    let (id, _) = &containers[name];
                    if let Err(error) =
                        runtime::stop_graceful_generation(root, id, GRACE, generations[name])
                        && stop_result.is_ok()
                    {
                        stop_result = Err(error);
                    }
                }
                stop_result?;
                if result.is_ok() {
                    stream(&mut sessions, false)?;
                }
            }
            result?;
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            if darwin_foreground {
                for (name, generation) in generations {
                    runtime::await_darwin_generation(root, &containers[&name].0, generation)
                        .with_context(|| format!("verify Compose service {name} teardown"))?;
                }
            }
        }
        Ok(())
    }

    fn check_resource_owners(&self, root: &Path, platform: ImagePlatform) -> Result<()> {
        let networks = if platform == ImagePlatform::DarwinArm64 {
            Vec::new()
        } else {
            runtime::network_infos(root)?
        };
        let volumes = runtime::volume_infos(root)?;
        for (key, network) in &self.networks {
            if let Some(existing) = networks.iter().find(|entry| entry.name == network.name) {
                ensure!(
                    existing.metadata == metadata(&self.name, "network", key, &network.labels),
                    "network {} belongs to another owner or has different labels",
                    network.name
                );
            }
        }
        for (key, volume) in &self.volumes {
            if let Some(existing) = volumes.iter().find(|entry| entry.name == volume.name) {
                ensure!(
                    existing.metadata == metadata(&self.name, "volume", key, &volume.labels),
                    "volume {} belongs to another owner or has different labels",
                    volume.name
                );
            }
        }
        Ok(())
    }

    fn desired(&mut self, platform: ImagePlatform) -> Result<BTreeMap<String, Desired>> {
        let darwin = platform == ImagePlatform::DarwinArm64;
        ensure!(
            !darwin || self.networks.is_empty(),
            "Darwin Compose does not support project networks"
        );
        let mut resource_names = BTreeSet::new();
        for (key, network) in &self.networks {
            validate_resource(&network.name)?;
            ensure!(
                !matches!(network.name.as_str(), "bridge" | "none"),
                "network {key}: reserved name"
            );
            ensure!(
                resource_names.insert(&network.name),
                "duplicate network name {}",
                network.name
            );
            ensure!(
                matches!(network.driver.as_str(), "" | "bridge"),
                "network {key}: only the bridge driver is supported"
            );
            ensure!(
                matches!(network.ipam.driver.as_str(), "" | "default")
                    && network.ipam.config.len() <= 1,
                "network {key}: one IPv4 subnet is supported"
            );
            validate_labels(&network.labels).with_context(|| format!("network {key}"))?;
        }
        resource_names.clear();
        for (key, volume) in &self.volumes {
            validate_resource(&volume.name)?;
            ensure!(
                resource_names.insert(&volume.name),
                "duplicate volume name {}",
                volume.name
            );
            ensure!(
                matches!(volume.driver.as_str(), "" | "local"),
                "volume {key}: only the local driver is supported"
            );
            validate_labels(&volume.labels).with_context(|| format!("volume {key}"))?;
        }
        let mut desired = BTreeMap::new();
        let mut aliases = BTreeSet::new();
        let mut project_ports = Vec::new();
        let mut darwin_ports = BTreeSet::new();
        for (name, data) in &self.services {
            let service: Service =
                serde_json::from_value(data.clone()).with_context(|| format!("service {name}"))?;
            let ports = service
                .ports
                .iter()
                .map(Port::binding)
                .collect::<Result<Vec<_>>>()
                .with_context(|| format!("service {name}: ports"))?;
            let (network, names, darwin_publish) = if darwin {
                ensure!(
                    service.network_mode.as_deref() == Some("none") && service.networks.is_empty(),
                    "service {name}: Darwin Compose requires network_mode: none"
                );
                ensure!(
                    ports.len() <= 1,
                    "service {name}: Darwin Compose supports one published port per service"
                );
                let publish = ports
                    .first()
                    .map(|port| runtime::darwin_port(port))
                    .transpose()
                    .with_context(|| format!("service {name}: ports"))?;
                if let Some(port) = publish {
                    ensure!(darwin_ports.insert(port), "duplicate Darwin port {port}");
                }
                (runtime::Network::None, Vec::new(), publish)
            } else {
                ensure!(
                    service.network_mode.is_none() && service.networks.len() == 1,
                    "service {name}: exactly one bridge network is supported"
                );
                let (network_key, endpoint) = service
                    .networks
                    .into_iter()
                    .next()
                    .context("missing network")?;
                let network_name = &self
                    .networks
                    .get(&network_key)
                    .context("unknown service network")?
                    .name;
                let mut names = endpoint
                    .map(|endpoint| endpoint.aliases)
                    .unwrap_or_default();
                names.push(name.clone());
                for alias in &mut names {
                    alias.make_ascii_lowercase();
                    validate_alias(alias).with_context(|| format!("service {name}"))?;
                }
                names.sort();
                names.dedup();
                for alias in &names {
                    ensure!(
                        aliases.insert((network_name, alias.clone())),
                        "network {network_name}: duplicate alias {alias}"
                    );
                }
                project_ports.extend(ports.iter().cloned());
                let network = runtime::network_selection(network_name.clone(), Vec::new(), ports)?;
                (network, names, None)
            };
            let mounts = service
                .volumes
                .into_iter()
                .map(|item| match item.kind.as_str() {
                    "bind" if darwin => bail!("Darwin Compose does not support host bind mounts"),
                    "bind" if item.volume.is_none() => {
                        let _bind_options = item.bind;
                        runtime::MountSpec::bind(item.source.into(), item.target, item.read_only)
                    }
                    "volume" if item.bind.is_none() => {
                        let volume = self
                            .volumes
                            .get(&item.source)
                            .context("unknown named volume")?;
                        runtime::MountSpec::named(
                            &volume.name,
                            item.target,
                            item.read_only,
                            !item.volume.is_some_and(|opts| opts.nocopy),
                        )
                    }
                    _ => bail!("unsupported service mount type or options {}", item.kind),
                })
                .collect::<Result<Vec<_>>>()
                .with_context(|| format!("service {name}: volumes"))?;
            runtime::validate_mounts(&mounts)?;
            let mut dependencies = Vec::new();
            let mut healthy_dependencies = Vec::new();
            for (key, dependency) in service.depends_on {
                ensure!(
                    matches!(
                        dependency.condition.as_str(),
                        "service_started" | "service_healthy"
                    ) && dependency.required
                        && !dependency.restart,
                    "service {name}: depends_on {key} requires service_started or service_healthy without restart"
                );
                ensure!(
                    self.services.contains_key(&key),
                    "service {name} requires inactive or missing service {key}"
                );
                if dependency.condition == "service_healthy" {
                    healthy_dependencies.push(key.clone());
                }
                dependencies.push(key);
            }
            validate_labels(&service.labels).with_context(|| format!("service {name}"))?;
            let mut labels = service.labels;
            labels.insert("com.docker.compose.project".into(), self.name.clone());
            labels.insert("com.docker.compose.service".into(), name.clone());
            let container_name = format!("{}-{name}-1", self.name);
            validate_resource(&container_name)?;
            let reference = match service.image {
                Some(value) => value,
                None if service.build.is_some() => format!("{}-{name}:latest", self.name),
                None => bail!("service {name} requires image or build"),
            };
            if let Some(spec) = &service.build {
                ensure!(
                    spec.context.is_absolute() && spec.context.is_dir(),
                    "service {name}: build context must be a local directory"
                );
            }
            let healthcheck = self.healthchecks.remove(name);
            ensure!(
                !darwin || service.user.as_deref().is_none_or(str::is_empty),
                "service {name}: Darwin Compose does not support user overrides"
            );
            let options = container::CreateOptions {
                name: Some(container_name),
                reference,
                command: service.command,
                entrypoint: service.entrypoint,
                env: service.environment,
                workdir: service.working_dir,
                user: service.user,
                mounts,
                labels,
                owner: Some(self.name.clone()),
                aliases: names,
                healthcheck,
                ..Default::default()
            };
            desired.insert(
                name.clone(),
                Desired {
                    options,
                    network,
                    darwin_publish,
                    build: service.build,
                    dependencies,
                    healthy_dependencies,
                },
            );
        }
        if !darwin {
            runtime::network_selection("compose-preflight".into(), Vec::new(), project_ports)
                .context("project port bindings")?;
        }
        Ok(desired)
    }
}

fn dependency_order(services: &BTreeMap<String, Desired>) -> Result<Vec<String>> {
    let mut visited = BTreeSet::new();
    let mut order = Vec::new();
    while order.len() < services.len() {
        let old = order.len();
        for (name, service) in services {
            if !visited.contains(name)
                && service.dependencies.iter().all(|key| visited.contains(key))
            {
                visited.insert(name.clone());
                order.push(name.clone());
            }
        }
        ensure!(
            old != order.len(),
            "Compose dependency cycle or missing service"
        );
    }
    Ok(order)
}

fn metadata(
    owner: &str,
    kind: &str,
    key: &str,
    custom: &BTreeMap<String, String>,
) -> runtime::ResourceMetadata {
    let mut labels = custom.clone();
    labels.insert("com.docker.compose.project".into(), owner.into());
    labels.insert(format!("com.docker.compose.{kind}"), key.into());
    runtime::ResourceMetadata {
        labels,
        owner: Some(owner.into()),
    }
}

fn validate_labels(labels: &BTreeMap<String, String>) -> Result<()> {
    ensure!(
        !labels
            .keys()
            .any(|key| key.starts_with("com.docker.compose.")),
        "reserved Compose label"
    );
    Ok(())
}

fn validate_project(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 63
            && name
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_')),
        "invalid Compose project name {name:?}"
    );
    Ok(())
}

fn validate_resource(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 63
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')),
        "invalid Compose resource name {name:?}"
    );
    Ok(())
}

fn validate_alias(name: &str) -> Result<()> {
    ensure!(
        name.len() <= 63
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "invalid DNS alias {name:?}"
    );
    Ok(())
}

fn fingerprint(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

const GRACE: Duration = Duration::from_secs(10);

#[derive(Default, Serialize, Deserialize)]
struct State {
    order: Vec<String>,
    networks: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    healthy_dependencies: BTreeMap<String, Vec<String>>,
}

fn validate_health_edges(
    order: &[String],
    edges: &BTreeMap<String, Vec<String>>,
    has_probe: impl Fn(&str) -> bool,
) -> Result<()> {
    let positions: BTreeMap<_, _> = order
        .iter()
        .enumerate()
        .map(|(i, name)| (name, i))
        .collect();
    for (service, dependencies) in edges {
        let position = positions
            .get(service)
            .with_context(|| format!("missing Compose service {service}"))?;
        for dependency in dependencies {
            ensure!(
                positions
                    .get(dependency)
                    .is_some_and(|index| index < position),
                "Compose service {service} has invalid saved dependency {dependency}"
            );
            ensure!(
                has_probe(dependency),
                "Compose service {service} requires healthy {dependency}, which has no enabled health check"
            );
        }
    }
    Ok(())
}

#[derive(Debug)]
struct StartupInterrupted;

impl std::fmt::Display for StartupInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Compose startup interrupted")
    }
}

impl std::error::Error for StartupInterrupted {}

fn poll_startup(sessions: &mut Option<&mut [Session]>) -> Result<()> {
    ensure!(!INTERRUPTED.load(Ordering::Relaxed), StartupInterrupted);
    if let Some(sessions) = sessions {
        stream_once(sessions)?;
    }
    Ok(())
}

fn wait_healthy(
    root: &Path,
    id: &str,
    generation: u64,
    platform: ImagePlatform,
    sessions: &mut Option<&mut [Session]>,
) -> Result<()> {
    let view = runtime::container_view(root, id)?;
    let budget = view
        .launch
        .health
        .context("dependency has no enabled health check")?
        .wait_budget_for(platform)?;
    let started = Instant::now();
    loop {
        poll_startup(sessions)?;
        let view = runtime::container_view(root, id)?;
        ensure!(
            view.generation == generation,
            "dependency was replaced or restarted"
        );
        ensure!(
            view.state == runtime::Status::Running,
            "dependency stopped before becoming healthy (exit {:?})",
            view.exit_code
        );
        if let Some(health) = view.health {
            match health.status {
                runtime::HealthStatus::Healthy => return Ok(()),
                runtime::HealthStatus::Unhealthy => {
                    bail!("dependency is unhealthy: {}", health.output.trim())
                }
                runtime::HealthStatus::Starting => {}
            }
        }
        ensure!(
            started.elapsed() < budget,
            "dependency health check deadline elapsed after {budget:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct ProjectLock {
    dir: PathBuf,
    _lock: File,
}

impl ProjectLock {
    fn new(root: &Path, name: &str) -> Result<Self> {
        Self::open(root, name, true)
    }

    fn open(root: &Path, name: &str, create: bool) -> Result<Self> {
        validate_project(name)?;
        let projects = root.join("compose");
        let dir = projects.join(name);
        for path in [&projects, &dir] {
            if create {
                match DirBuilder::new().mode(0o700).create(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let meta = fs::symlink_metadata(path)
                .with_context(|| format!("open Compose project {name} at {}", path.display()))?;
            ensure!(
                meta.is_dir()
                    && meta.uid() == rustix::process::geteuid().as_raw()
                    && meta.mode() & 0o077 == 0,
                "unsafe project directory {}",
                path.display()
            );
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join("lock"))?;
        ensure!(lock.metadata()?.is_file(), "invalid Compose project lock");
        lock.lock()?;
        Ok(Self { dir, _lock: lock })
    }

    fn load(&self) -> Result<State> {
        match fs::read(self.dir.join("state.json")) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn save(&self, state: &State) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer(file.as_file_mut(), state)?;
        file.as_file().sync_all()?;
        file.persist(self.dir.join("state.json"))?;
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}

impl State {
    fn ordered_services(
        &self,
        root: &Path,
        name: &str,
    ) -> Result<Vec<(String, runtime::ContainerView)>> {
        let mut services = Self::owned_services(root, name)?;
        services.sort_by_key(|(service, _)| self.order.iter().position(|entry| entry == service));
        Ok(services)
    }

    fn start(&self, root: &Path, name: &str, platform: ImagePlatform) -> Result<()> {
        let _signals = Signals::install()?;
        let services = self.ordered_services(root, name)?;
        let recorded = self.order.iter().collect::<BTreeSet<_>>();
        ensure!(
            recorded.len() == self.order.len()
                && services.len() == self.order.len()
                && self
                    .order
                    .iter()
                    .zip(&services)
                    .all(|(expected, (actual, _))| expected == actual),
            "Compose project {name} has incomplete or unexpected saved launches; run compose up first"
        );
        for (service, view) in &services {
            ensure!(
                !matches!(
                    view.state,
                    runtime::Status::Starting | runtime::Status::Stopping
                ),
                "Compose service {service} is changing state; retry after it settles"
            );
            runtime::validate_launch(&view.launch)
                .with_context(|| format!("validate saved launch for Compose service {service}"))?;
        }
        validate_health_edges(&self.order, &self.healthy_dependencies, |name| {
            services
                .iter()
                .any(|(service, view)| service == name && view.launch.health.is_some())
        })?;
        let containers = services
            .into_iter()
            .map(|(service, view)| {
                (
                    service,
                    (
                        view.id,
                        (view.state == runtime::Status::Running).then_some(view.generation),
                    ),
                )
            })
            .collect();
        self.start_services(root, &containers, platform, None)?;
        Ok(())
    }

    fn start_services(
        &self,
        root: &Path,
        containers: &BTreeMap<String, (String, Option<u64>)>,
        platform: ImagePlatform,
        mut sessions: Option<&mut [Session]>,
    ) -> Result<Option<BTreeMap<String, u64>>> {
        let mut started = Vec::new();
        let mut generations = BTreeMap::new();
        let result: Result<_> = (|| {
            for name in &self.order {
                poll_startup(&mut sessions)?;
                if let Some(dependencies) = self.healthy_dependencies.get(name) {
                    for dep in dependencies {
                        let (id, _) = &containers[dep];
                        wait_healthy(root, id, generations[dep], platform, &mut sessions)
                            .with_context(|| {
                                format!("start Compose service {name}: waiting for healthy {dep}")
                            })?;
                    }
                }
                let (id, running) = &containers[name];
                let generation = if let Some(generation) = running {
                    *generation
                } else {
                    let generation = runtime::start_generation(root, id)
                        .with_context(|| format!("start Compose service {name}"))?;
                    started.push((name.as_str(), id.as_str(), Some(generation)));
                    generation
                };
                if let Some(session) = sessions
                    .as_deref()
                    .and_then(|sessions| sessions.iter().find(|session| &session.service == name))
                {
                    ensure!(
                        session.reader.generation() == generation,
                        "Compose service {name} changed generation before foreground attachment"
                    );
                }
                generations.insert(name.clone(), generation);
            }
            if sessions.is_some() {
                poll_startup(&mut sessions)?;
            }
            Ok(generations)
        })();
        match result {
            Ok(generations) => Ok(Some(generations)),
            Err(error) => match Self::stop_services(root, started.into_iter().rev()) {
                Ok(()) if sessions.is_some() && error.is::<StartupInterrupted>() => Ok(None),
                Ok(()) => Err(error),
                Err(cleanup) => Err(error.context(format!("rollback failed: {cleanup:#}"))),
            },
        }
    }

    fn stop(&self, root: &Path, name: &str, platform: ImagePlatform) -> Result<()> {
        let services = self.ordered_services(root, name)?;
        let darwin = platform == ImagePlatform::DarwinArm64;
        Self::stop_services(
            root,
            services.iter().rev().map(|(service, view)| {
                (
                    service.as_str(),
                    view.id.as_str(),
                    darwin.then_some(view.generation),
                )
            }),
        )
    }

    fn stop_services<'a>(
        root: &Path,
        services: impl Iterator<Item = (&'a str, &'a str, Option<u64>)>,
    ) -> Result<()> {
        let mut failures = Vec::new();
        for (service, id, generation) in services {
            let result = match generation {
                Some(generation) => runtime::stop_graceful_generation(root, id, GRACE, generation),
                None => runtime::container_view(root, id).and_then(|view| {
                    ensure!(
                        view.state != runtime::Status::Starting,
                        "container {id} is still starting"
                    );
                    runtime::stop_graceful(root, id, GRACE)
                }),
            };
            if let Err(error) = result {
                failures.push(format!("{service}: {error:#}"));
            }
        }
        ensure!(
            failures.is_empty(),
            "stop Compose services failed: {}",
            failures.join("; ")
        );
        Ok(())
    }

    fn down(root: &Path, name: &str, volumes: bool, platform: ImagePlatform) -> Result<()> {
        let lock = ProjectLock::new(root, name)?;
        let state = lock.load()?;
        let mut containers = Self::containers(root, name)?;
        containers
            .sort_by_key(|(service, _)| state.order.iter().position(|entry| entry == service));
        for (_, id) in containers.into_iter().rev() {
            runtime::stop_graceful(root, &id, GRACE)?;
            runtime::remove_owned(root, &id, name)?;
        }
        if platform != ImagePlatform::DarwinArm64 {
            for network in runtime::network_infos(root)? {
                if network.metadata.owner.as_deref() == Some(name) {
                    runtime::network_rm_owned(root, &network.name, name)?;
                }
            }
        }
        if volumes {
            for volume in runtime::volume_infos(root)? {
                if volume.metadata.owner.as_deref() == Some(name) {
                    runtime::volume_rm_owned(root, &volume.name, name)?;
                }
            }
        }
        lock.save(&Self::default())
    }

    fn containers(root: &Path, name: &str) -> Result<Vec<(String, String)>> {
        Ok(Self::owned_services(root, name)?
            .into_iter()
            .map(|(service, view)| (service, view.id))
            .collect())
    }

    fn owned_services(root: &Path, name: &str) -> Result<Vec<(String, runtime::ContainerView)>> {
        Ok(runtime::project_container_views(root, name)?
            .into_iter()
            .filter_map(|view| {
                if view.launch.metadata.owner.as_deref() != Some(name) {
                    return None;
                }
                let service = view
                    .launch
                    .metadata
                    .labels
                    .get("com.docker.compose.service")?;
                Some((service.clone(), view))
            })
            .collect())
    }

    fn ps(root: &Path, name: &str, all: bool, selected: &[String]) -> Result<()> {
        let mut services = Self::owned_services(root, name)?;
        services.sort_by(|(left, _), (right, _)| left.cmp(right));
        for name in selected {
            ensure!(
                services.iter().any(|(service, _)| service == name),
                "unknown Compose service {name}"
            );
        }
        println!("NAME\tSERVICE\tSTATE\tHEALTH\tEXIT CODE");
        for (service, view) in services {
            if (!all && view.state != runtime::Status::Running)
                || (!selected.is_empty() && !selected.contains(&service))
            {
                continue;
            }
            let state = format!("{:?}", view.state).to_ascii_lowercase();
            let health = view
                .health
                .map_or_else(|| "-".into(), |health| health.status.to_string());
            let exit = view
                .exit_code
                .map_or_else(|| "-".into(), |code| code.to_string());
            println!(
                "{}\t{service}\t{state}\t{health}\t{exit}",
                view.launch.name.as_deref().unwrap_or(&view.id)
            );
        }
        Ok(())
    }

    fn exec(
        root: &Path,
        name: &str,
        service: &str,
        command: &[String],
        interactive: bool,
        tty: bool,
    ) -> Result<i32> {
        let services = Self::owned_services(root, name)?;
        let mut matching = services
            .iter()
            .filter(|(candidate, _)| candidate == service);
        let (_, view) = matching
            .next()
            .with_context(|| format!("unknown Compose service {service}"))?;
        ensure!(
            matching.next().is_none(),
            "ambiguous Compose service {service}"
        );
        ensure!(
            view.state == runtime::Status::Running,
            "Compose service {service} is not running"
        );
        runtime::exec_generation(root, &view.id, command, interactive, tty, view.generation)
    }

    fn logs(root: &Path, name: &str, follow: bool, services: &[String]) -> Result<()> {
        let _signals = if follow {
            Some(Signals::install()?)
        } else {
            None
        };
        let mut sessions = Vec::new();
        for (service, id) in Self::containers(root, name)? {
            if services.is_empty() || services.contains(&service) {
                let mode = if follow {
                    runtime::LogMode::Follow
                } else {
                    runtime::LogMode::Snapshot
                };
                sessions.push(Session::open(root, &service, &id, mode)?);
            }
        }
        for service in services {
            ensure!(
                sessions.iter().any(|s| s.service == *service),
                "unknown Compose service {service}"
            );
        }
        stream(&mut sessions, follow)
    }
}

struct Session {
    service: String,
    reader: runtime::LogReader,
    line_start: [bool; 2],
    done: bool,
}

impl Session {
    fn open(root: &Path, service: &str, id: &str, mode: runtime::LogMode) -> Result<Self> {
        Ok(Self {
            service: service.to_owned(),
            reader: runtime::log_reader(root, id, mode)?,
            line_start: [true; 2],
            done: false,
        })
    }

    fn write(&mut self, data: &[u8], stderr: bool) -> io::Result<()> {
        let mut out: Box<dyn Write> = if stderr {
            Box::new(io::stderr().lock())
        } else {
            Box::new(io::stdout().lock())
        };
        let line_start = &mut self.line_start[usize::from(stderr)];
        for part in data.split_inclusive(|&b| b == b'\n') {
            if *line_start {
                write!(out, "{}-1 | ", self.service)?;
            }
            out.write_all(part)?;
            *line_start = part.ends_with(b"\n");
        }
        out.flush()
    }
}

fn stream(sessions: &mut [Session], interruptible: bool) -> Result<()> {
    while (!interruptible || !INTERRUPTED.load(Ordering::Relaxed))
        && sessions.iter().any(|session| !session.done)
    {
        if !stream_once(sessions)? {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    Ok(())
}

fn stream_once(sessions: &mut [Session]) -> Result<bool> {
    let mut progress = false;
    for session in sessions.iter_mut().filter(|session| !session.done) {
        match session.reader.poll()? {
            runtime::LogPoll::Chunk(chunk) => {
                session.write(&chunk.data, chunk.stderr)?;
                progress = true;
            }
            runtime::LogPoll::Pending => {}
            runtime::LogPoll::End => session.done = true,
        }
    }
    Ok(progress)
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupted(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

struct Signals(Vec<(libc::c_int, libc::sigaction)>);

impl Signals {
    fn install() -> Result<Self> {
        INTERRUPTED.store(false, Ordering::Relaxed);
        let mut result = Self(Vec::new());
        for number in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: sigaction is a C plain-data structure. Both pointers
            // refer to live structures and the handler only stores an atomic.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = interrupted as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut action.sa_mask);
                let mut old = std::mem::zeroed();
                if libc::sigaction(number, &action, &mut old) != 0 {
                    return Err(io::Error::last_os_error().into());
                }
                result.0.push((number, old));
            }
        }
        Ok(result)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (number, action) in &self.0 {
            // SAFETY: Restore an action returned by sigaction earlier.
            unsafe { libc::sigaction(*number, action, std::ptr::null_mut()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct ComposeCli {
        #[command(flatten)]
        options: Options,
    }

    #[test]
    fn boot_commands_require_an_explicit_project_without_source_options() {
        for subcommand in ["start", "stop"] {
            let parse = |args: &[&str]| {
                ComposeCli::try_parse_from([&["compose", subcommand], args].concat())
                    .map(|cli| cli.options)
            };
            assert_eq!(
                parse(&["-p", "demo"]).unwrap().saved_project().unwrap(),
                Some("demo")
            );
            for args in [
                &[][..],
                &["-p", "../demo"],
                &["-p", "demo", "-f", "compose.yaml"],
                &["-p", "demo", "--env-file", "test.env"],
                &["-p", "demo", "--profile", "debug"],
            ] {
                assert!(
                    parse(args)
                        .ok()
                        .is_none_or(|options| options.saved_project().is_err())
                );
            }
            let explicit = ComposeCli::try_parse_from([
                "compose",
                "-f",
                "compose.yaml",
                subcommand,
                "-p",
                "demo",
            ])
            .unwrap()
            .options;
            assert!(explicit.saved_project().is_err());
        }
    }

    #[test]
    fn exec_passes_flags_after_the_command_as_arguments() -> Result<()> {
        let options = ComposeCli::try_parse_from([
            "compose",
            "-p",
            "demo",
            "exec",
            "-T",
            "--interactive=false",
            "web",
            "/fixture",
            "--profile",
            "--interactive=true",
            "-f",
        ])?
        .options;
        let Action::Exec {
            no_tty,
            interactive,
            service,
            command,
        } = options.action
        else {
            panic!("expected compose exec");
        };
        assert!(no_tty && !interactive && service == "web");
        assert_eq!(
            command,
            ["/fixture", "--profile", "--interactive=true", "-f"]
        );
        assert!(options.profiles.is_empty());
        Ok(())
    }

    #[test]
    fn compose_logs_disambiguates_project_file_and_follow() -> Result<()> {
        let options =
            ComposeCli::try_parse_from(["compose", "-f", "compose.yaml", "logs", "-f", "web"])?
                .options;
        assert_eq!(options.files, [PathBuf::from("compose.yaml")]);
        assert!(
            matches!(options.action, Action::Logs { follow: true, services } if services == ["web"])
        );
        Ok(())
    }

    #[test]
    fn opening_a_missing_saved_project_does_not_create_it() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert!(ProjectLock::open(root.path(), "demo", false).is_err());
        assert!(!root.path().join("compose").exists());
        Ok(())
    }

    fn darwin_project(service: Value) -> Result<Project> {
        Ok(serde_json::from_value(serde_json::json!({
            "name": "demo",
            "services": {"web": service},
            "volumes": {"state": {"name": "demo_state"}}
        }))?)
    }

    #[test]
    fn darwin_compose_preflight_accepts_loopback_and_named_volume() -> Result<()> {
        let mut project = darwin_project(serde_json::json!({
            "image": "hello-darwin",
            "network_mode": "none",
            "ports": [{
                "target": 8080, "published": "44000", "protocol": "tcp",
                "host_ip": "127.0.0.1", "mode": "ingress"
            }],
            "volumes": [{"type": "volume", "source": "state", "target": "/data"}]
        }))?;
        let desired = project.desired(ImagePlatform::DarwinArm64)?;
        let web = &desired["web"];
        assert_eq!(web.network, runtime::Network::None);
        assert_eq!(web.darwin_publish, Some(44000));
        assert_eq!(web.options.mounts[0].volume_name(), Some("demo_state"));
        assert!(web.options.aliases.is_empty());
        Ok(())
    }

    #[test]
    fn darwin_compose_preflight_rejects_unsupported_capabilities() -> Result<()> {
        for (overrides, expected) in [
            (
                serde_json::json!({"network_mode": "bridge"}),
                "network_mode: none",
            ),
            (
                serde_json::json!({"networks": {"default": null}}),
                "network_mode: none",
            ),
            (
                serde_json::json!({
                    "ports": [{
                        "target": 8080, "published": "44000", "protocol": "tcp",
                        "host_ip": "0.0.0.0", "mode": "ingress"
                    }]
                }),
                "explicit 127.0.0.1",
            ),
            (
                serde_json::json!({
                    "volumes": [{"type": "bind", "source": "/does-not-exist", "target": "/data"}]
                }),
                "does not support host bind mounts",
            ),
        ] {
            let mut service = serde_json::json!({"image": "hello-darwin", "network_mode": "none"});
            service
                .as_object_mut()
                .unwrap()
                .extend(overrides.as_object().unwrap().clone());
            let error = darwin_project(service)?
                .desired(ImagePlatform::DarwinArm64)
                .err()
                .with_context(|| format!("expected rejection of {overrides}"))?;
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
        Ok(())
    }

    #[test]
    fn darwin_compose_down_retains_named_volumes_by_default() -> Result<()> {
        let root = tempfile::tempdir()?;
        let volume = runtime::volume_create_with(
            root.path(),
            "demo_state",
            metadata("demo", "volume", "state", &BTreeMap::new()),
        )?;
        let payload = volume.mountpoint.join("marker");
        fs::write(&payload, b"keep")?;

        State::down(root.path(), "demo", false, ImagePlatform::DarwinArm64)?;
        assert_eq!(fs::read(payload)?, b"keep");
        State::down(root.path(), "demo", true, ImagePlatform::DarwinArm64)?;
        assert!(runtime::volume_infos(root.path())?.is_empty());
        Ok(())
    }
}
