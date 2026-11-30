mod build;
mod compose;
mod container;
mod context;
mod docker_api;
mod frontend;
mod image;
mod mapping;
mod runtime;

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use image::ImagePlatform;

#[derive(Parser)]
#[command(about = "Build and run native OCI workloads")]
struct Cli {
    /// Override the platform's default local Shert store.
    #[arg(long, global = true)]
    #[cfg_attr(target_os = "freebsd", arg(default_value = "/var/db/shert"))]
    root: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    Version,
    /// Check host readiness without modifying the system or store.
    Doctor {
        #[arg(long, value_parser = ["bridge"])]
        network: Option<String>,
    },
    Compose(compose::Options),
    Serve {
        #[arg(long)]
        socket: PathBuf,
    },
    Pull {
        reference: String,
    },
    Push {
        reference: String,
    },
    Images,
    Tag {
        source: String,
        target: String,
    },
    Rmi {
        reference: String,
    },
    Save {
        #[arg(short, long)]
        output: Option<PathBuf>,
        reference: String,
    },
    Load {
        #[arg(short, long)]
        input: Option<PathBuf>,
    },
    Login {
        #[arg(short, long)]
        username: String,
        #[arg(long, required = true)]
        password_stdin: bool,
        registry: String,
    },
    Logout {
        registry: String,
    },
    Manifest {
        #[command(subcommand)]
        action: ManifestAction,
    },
    Build {
        #[arg(short = 'f')]
        file: Option<PathBuf>,
        #[arg(short = 't')]
        tag: String,
        /// KEY=VALUE, or KEY to take the value from the environment.
        #[arg(long = "build-arg", value_name = "KEY[=VALUE]")]
        build_args: Vec<String>,
        #[command(flatten)]
        network: NetworkArgs,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        platform: Option<String>,
        #[arg(long)]
        no_cache: bool,
        #[arg(long = "build-context", value_name = "NAME=PATH")]
        named_contexts: Vec<String>,
        context: PathBuf,
    },
    Run(ContainerArgs),
    Create(ContainerArgs),
    Start {
        #[arg(short, long)]
        attach: bool,
        id: String,
    },
    Restart {
        id: String,
    },
    Kill {
        #[arg(short, long, default_value = "KILL")]
        signal: String,
        id: String,
    },
    Ps {
        #[arg(short, long)]
        all: bool,
        #[arg(short, long)]
        filter: Vec<String>,
    },
    Exec {
        #[arg(short, long)]
        interactive: bool,
        #[arg(short, long)]
        tty: bool,
        id: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    Attach {
        id: String,
    },
    Wait {
        id: String,
    },
    Volume {
        #[command(subcommand)]
        action: ResourceAction,
    },
    Network {
        #[command(subcommand)]
        action: NetworkAction,
    },
    #[command(name = "__supervise", hide = true)]
    Supervise {
        id: String,
    },
    #[command(name = "__jail-launch", hide = true)]
    JailLaunch,
    #[command(name = "__health-probe", hide = true)]
    HealthProbe,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[command(name = "__darwin-guardian", hide = true)]
    DarwinGuardian,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[command(name = "__darwin-payload", hide = true)]
    DarwinPayload,
    Inspect {
        id: String,
    },
    Logs {
        id: String,
    },
    Stop {
        id: String,
    },
    Rm {
        id: String,
    },
}

#[derive(Subcommand)]
enum ManifestAction {
    Create {
        destination: String,
        #[arg(required = true)]
        sources: Vec<String>,
    },
    Inspect {
        reference: String,
    },
    Push {
        destination: String,
    },
}

#[derive(Subcommand)]
enum ResourceAction {
    Create { name: String },
    Ls,
    Inspect { name: String },
    Rm { name: String },
}

#[derive(Subcommand)]
enum NetworkAction {
    Create {
        #[arg(long)]
        subnet: String,
        #[arg(long)]
        ipv6_subnet: Option<String>,
        name: String,
    },
    Ls,
    Inspect {
        name: String,
    },
    Rm {
        name: String,
    },
}

#[derive(Args)]
struct NetworkArgs {
    #[arg(long, default_value = "none")]
    network: String,
    /// Upstream nameserver for --network bridge (repeatable).
    #[arg(long, value_name = "IP")]
    dns: Vec<Ipv4Addr>,
}

impl NetworkArgs {
    fn into_network(self, ports: Vec<String>) -> Result<runtime::Network> {
        runtime::network_selection(self.network, self.dns, ports)
    }

    fn into_network_for(
        self,
        platform: ImagePlatform,
        ports: Vec<String>,
    ) -> Result<runtime::Network> {
        if platform == ImagePlatform::DarwinArm64 {
            ensure!(
                self.network == "none" && self.dns.is_empty() && ports.is_empty(),
                "the macOS preview requires --network none, without --dns or --publish"
            );
        }
        self.into_network(ports)
    }
}

#[derive(Args)]
struct ContainerArgs {
    #[arg(long)]
    rm: bool,
    #[arg(short, long)]
    detach: bool,
    #[arg(short, long)]
    interactive: bool,
    #[arg(short, long)]
    tty: bool,
    #[arg(long)]
    name: Option<String>,
    #[arg(short, long)]
    env: Vec<String>,
    #[arg(long)]
    env_file: Vec<PathBuf>,
    #[arg(short, long)]
    workdir: Option<String>,
    #[arg(short, long)]
    user: Option<String>,
    #[arg(long)]
    entrypoint: Option<String>,
    #[arg(long = "mount")]
    mounts: Vec<String>,
    #[arg(short = 'v', long = "volume")]
    volumes: Vec<String>,
    #[arg(short, long)]
    publish: Vec<String>,
    #[command(flatten)]
    network: NetworkArgs,
    image: String,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

fn container_env(
    files: &[PathBuf],
    overrides: &[String],
) -> Result<BTreeMap<String, Option<String>>> {
    let mut values = BTreeMap::new();
    let mut insert = |entry: &str| -> Result<()> {
        let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
        ensure!(
            !name.is_empty() && !name.contains(['\0', '\r', '\n']),
            "invalid environment name"
        );
        if entry.contains('=') {
            values.insert(name.to_owned(), Some(value.to_owned()));
        } else {
            values.insert(name.to_owned(), std::env::var(name).ok());
        }
        Ok(())
    };
    for file in files {
        for line in std::fs::read_to_string(file)?.lines() {
            let line = line.trim_start();
            if !line.is_empty() && !line.starts_with('#') {
                insert(line)?;
            }
        }
    }
    for entry in overrides {
        insert(entry)?;
    }
    Ok(values)
}

fn container_options(
    root: &Path,
    args: ContainerArgs,
    platform: ImagePlatform,
) -> Result<(runtime::Network, runtime::Launch, image::Image)> {
    let network = args.network.into_network_for(platform, args.publish)?;
    let mounts = args
        .mounts
        .iter()
        .map(|value| runtime::MountSpec::parse_mount(value))
        .chain(
            args.volumes
                .iter()
                .map(|value| runtime::MountSpec::parse_volume(value)),
        )
        .collect::<Result<Vec<_>>>()?;
    let (launch, image) = container::resolve_for_platform(
        root,
        container::CreateOptions {
            name: args.name,
            reference: args.image,
            command: (!args.command.is_empty()).then_some(args.command),
            entrypoint: args.entrypoint.map(|value| {
                if value.is_empty() {
                    Vec::new()
                } else {
                    vec![value]
                }
            }),
            env: container_env(&args.env_file, &args.env)?,
            workdir: args.workdir,
            user: args.user,
            interactive: args.interactive,
            tty: args.tty,
            mounts,
            ..Default::default()
        },
        platform,
    )?;
    Ok((network, launch, image))
}

fn create(root: &Path, args: ContainerArgs, platform: ImagePlatform) -> Result<String> {
    let auto_remove = args.rm;
    let (network, launch, image) = container_options(root, args, platform)?;
    let prepared = runtime::prepare_run_for_platform(
        root,
        auto_remove,
        network,
        launch,
        |path| image::unpack(root, &image, path),
        platform,
    )?;
    Ok(prepared.id().to_owned())
}

fn signal(value: &str) -> Result<i32> {
    let name = value.to_ascii_uppercase();
    let name = name.strip_prefix("SIG").unwrap_or(&name);
    Ok(match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "KILL" => libc::SIGKILL,
        "TERM" => libc::SIGTERM,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "STOP" => libc::SIGSTOP,
        "CONT" => libc::SIGCONT,
        _ => {
            let number: i32 = name.parse().context("unsupported signal")?;
            ensure!((1..=31).contains(&number), "unsupported signal {number}");
            number
        }
    })
}

fn show(value: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn native_platform() -> Result<ImagePlatform> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Ok(ImagePlatform::DarwinArm64);
    }
    ensure!(
        cfg!(target_os = "freebsd"),
        "Shert requires FreeBSD 15.1 or native Apple Silicon macOS"
    );
    ImagePlatform::freebsd_host()
}

fn validate_darwin_action(action: &Action) -> Result<()> {
    let unsupported = match action {
        Action::Serve { .. } => Some("Docker API socket"),
        Action::Manifest {
            action: ManifestAction::Create { .. } | ManifestAction::Push { .. },
        } => Some("publishing multi-architecture indexes"),
        Action::Network { .. } => Some("managed networks"),
        Action::JailLaunch | Action::HealthProbe => Some("FreeBSD helpers"),
        Action::Exec { tty: true, .. } => Some("TTY exec"),
        _ => None,
    };
    if let Some(capability) = unsupported {
        anyhow::bail!("the macOS preview does not support {capability}");
    }
    Ok(())
}

fn store_path(requested: Option<PathBuf>, platform: ImagePlatform) -> Result<PathBuf> {
    if let Some(path) = requested {
        return Ok(path);
    }
    if platform != ImagePlatform::DarwinArm64 {
        return Ok(PathBuf::from("/var/db/shert"));
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("set HOME to an absolute path or use --root with a private directory")?;
    Ok(home.join("Library/Application Support/Shert"))
}

fn save_image(
    root: &Path,
    reference: &str,
    output: impl io::Write,
    platform: ImagePlatform,
) -> Result<()> {
    if platform == ImagePlatform::DarwinArm64 {
        image::save_for_platform(root, reference, output, platform)
    } else {
        image::save(root, reference, output)
    }
}

fn load_image(root: &Path, input: impl Read, platform: ImagePlatform) -> Result<String> {
    if platform == ImagePlatform::DarwinArm64 {
        image::load_for_platform(root, input, platform)
    } else {
        image::load(root, input)
    }
}

fn execute(cli: Cli) -> Result<i32> {
    if matches!(cli.command, Action::Version) {
        println!("shert {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    if let Action::Doctor { network } = &cli.command {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if cfg!(target_arch = "aarch64") {
            ensure!(
                network.is_none(),
                "the macOS preview does not support FreeBSD bridge networking"
            );
            let root = store_path(cli.root, ImagePlatform::DarwinArm64)?;
            return Ok(runtime::doctor::run_darwin(&root));
        }
        return Ok(runtime::doctor::run(
            cli.root
                .as_deref()
                .unwrap_or_else(|| Path::new("/var/db/shert")),
            network.is_some(),
        ));
    }
    if let Action::Compose(options) = &cli.command
        && options.is_config()
    {
        return options.config();
    }
    let platform = native_platform()?;
    let darwin = platform == ImagePlatform::DarwinArm64;
    if darwin {
        ensure!(
            !rustix::process::geteuid().is_root(),
            "the macOS preview requires the invoking user's identity, without sudo"
        );
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        match cli.command {
            Action::DarwinGuardian => return runtime::darwin::guard(),
            Action::DarwinPayload => return runtime::darwin::payload(),
            _ => {}
        }
        ensure!(
            std::env::var_os("SHERT_EXPERIMENTAL_DARWIN").as_deref()
                == Some(std::ffi::OsStr::new("1")),
            "set SHERT_EXPERIMENTAL_DARWIN=1 to use the macOS developer preview"
        );
        validate_darwin_action(&cli.command)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        runtime::darwin::restore_child_waiting()?;
    } else {
        if matches!(cli.command, Action::JailLaunch) {
            return runtime::jail_launch();
        }
        ensure!(
            rustix::process::geteuid().is_root(),
            "this command requires root"
        );
        if matches!(cli.command, Action::HealthProbe) {
            return runtime::health_probe();
        }
    }
    let requested_root = store_path(cli.root, platform)?;
    let saved_project = match &cli.command {
        Action::Compose(options) => options.saved_project()?.is_some(),
        _ => false,
    };
    let reads_prepared =
        matches!(&cli.command, Action::Compose(options) if options.reads_prepared());
    if saved_project || reads_prepared {
        ensure!(
            requested_root.is_dir(),
            "no prepared Compose project in {}",
            requested_root.display()
        );
    } else if darwin {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&requested_root)
            .context("create private macOS Shert store")?;
    } else {
        fs::create_dir_all(&requested_root)?;
    }
    if darwin {
        validate_darwin_store(&requested_root)?;
    }
    let root = requested_root
        .canonicalize()
        .context("resolve Shert store")?;
    if darwin {
        if reads_prepared {
            let marker = root.join(DARWIN_STORE_MARKER);
            verify_darwin_store_marker(&marker, fs::symlink_metadata(&marker)?)?;
        } else {
            mark_darwin_store(&root)?;
        }
    } else {
        validate_store(&root)?;
    }
    if let Action::Supervise { ref id } = cli.command {
        return runtime::supervise(&root, id);
    }
    if !saved_project && !reads_prepared {
        runtime::recover(&root)?;
    }
    match cli.command {
        Action::Version | Action::Doctor { .. } => unreachable!(),
        Action::Compose(options) => return options.execute_for_platform(&root, platform),
        Action::Serve { socket } => docker_api::serve(&root, &socket)?,
        Action::Pull { reference } => println!("{}", image::pull(&root, &reference, platform)?),
        Action::Push { reference } => println!("{}", image::push(&root, &reference, platform)?),
        Action::Images => {
            println!("REFERENCE\tDIGEST");
            for (reference, digest) in image::list(&root)? {
                println!("{reference}\t{digest}");
            }
        }
        Action::Tag { source, target } => {
            if darwin {
                image::tag_for_platform(&root, &source, &target, platform)?;
            } else {
                image::tag(&root, &source, &target)?;
            }
        }
        Action::Rmi { reference } => image::remove(&root, &reference)?,
        Action::Save { output, reference } => match output {
            Some(path) => {
                let parent = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let mut archive = tempfile::NamedTempFile::new_in(parent)?;
                save_image(&root, &reference, archive.as_file_mut(), platform)?;
                archive.as_file().sync_all()?;
                archive.persist(path)?;
            }
            None => save_image(&root, &reference, io::stdout().lock(), platform)?,
        },
        Action::Load { input } => {
            let reference = match input {
                Some(path) => load_image(&root, File::open(path)?, platform)?,
                None => load_image(&root, io::stdin().lock(), platform)?,
            };
            println!("{reference}");
        }
        Action::Login {
            registry,
            username,
            password_stdin: _,
        } => {
            let mut password = String::new();
            io::stdin().take(65537).read_to_string(&mut password)?;
            ensure!(password.len() <= 65536, "registry password exceeds 64 KiB");
            image::login(
                &root,
                &registry,
                &username,
                password.trim_end_matches(['\r', '\n']),
            )?;
        }
        Action::Logout { registry } => image::logout(&root, &registry)?,
        Action::Manifest { action } => match action {
            ManifestAction::Create {
                destination,
                sources,
            } => println!("{}", image::manifest_create(&root, &destination, &sources)?),
            ManifestAction::Inspect { reference } => {
                println!("{}", image::manifest_inspect(&root, &reference)?)
            }
            ManifestAction::Push { destination } => {
                println!("{}", image::manifest_push(&root, &destination)?)
            }
        },
        Action::Build {
            context,
            file,
            tag,
            build_args: args,
            network,
            target,
            platform: requested_platform,
            no_cache,
            named_contexts,
        } => {
            let arguments = build::build_args(&args, |key| std::env::var_os(key))?;
            let network = network.into_network_for(platform, Vec::new())?;
            println!(
                "{}",
                build::build_for_platform(
                    &root,
                    build::Options {
                        file: file.as_deref(),
                        tag: &tag,
                        context: &context,
                        arguments,
                        network,
                        target: target.as_deref(),
                        platform: requested_platform.as_deref(),
                        no_cache,
                        named_contexts,
                    },
                    platform,
                )?
            )
        }
        Action::Run(args) => {
            let (detach, auto_remove) = (args.detach, args.rm);
            let (network, launch, image) = container_options(&root, args, platform)?;
            let prepared: runtime::PreparedContainer = runtime::prepare_run_for_platform(
                &root,
                auto_remove,
                network,
                launch,
                |path| image::unpack(&root, &image, path),
                platform,
            )?;
            let id = prepared.id().to_owned();
            if !detach {
                eprintln!("container_id={id}");
                return prepared.start(true);
            }
            let code = prepared.start(false)?;
            if code != 0 {
                return Ok(code);
            }
            println!("{id}");
        }
        Action::Create(args) => {
            ensure!(
                !args.detach && !args.rm,
                "create does not accept --detach or --rm"
            );
            println!("{}", create(&root, args, platform)?);
        }
        Action::Start { id, attach } => {
            if attach {
                return runtime::start(&root, &id, true);
            }
            let state = runtime::inspect(&root, &id)?;
            let resolved = state["id"].as_str().context("missing container ID")?;
            let code = runtime::start(&root, &id, false)?;
            if code != 0 {
                return Ok(code);
            }
            println!("{resolved}");
        }
        Action::Restart { id } => return runtime::restart(&root, &id),
        Action::Kill { id, signal: value } => runtime::kill(&root, &id, signal(&value)?)?,
        Action::Attach { id } => return runtime::attach(&root, &id),
        Action::Wait { id } => println!("{}", runtime::wait(&root, &id)?),
        Action::Exec {
            id,
            command,
            interactive,
            tty,
        } => return runtime::exec(&root, &id, &command, interactive, tty),
        Action::Ps { all, filter } => {
            let (mut name, mut status) = (None, None);
            for item in &filter {
                match item.split_once('=') {
                    Some(("name", value)) => name = Some(value),
                    Some(("status", value)) => status = Some(value),
                    _ => anyhow::bail!("unsupported filter {item:?}"),
                }
            }
            show(&runtime::ps(&root, all, name, status)?)?;
        }
        Action::Volume { action } => match action {
            ResourceAction::Create { name } => {
                runtime::volume_create(&root, &name)?;
                println!("{name}");
            }
            ResourceAction::Ls => show(&runtime::volume_ls(&root)?)?,
            ResourceAction::Inspect { name } => show(&runtime::volume_inspect(&root, &name)?)?,
            ResourceAction::Rm { name } => runtime::volume_rm(&root, &name)?,
        },
        Action::Network { action } => match action {
            NetworkAction::Create {
                subnet,
                ipv6_subnet,
                name,
            } => {
                runtime::network_create(&root, &name, &subnet, ipv6_subnet.as_deref())?;
                println!("{name}");
            }
            NetworkAction::Ls => show(&runtime::network_ls(&root)?)?,
            NetworkAction::Inspect { name } => show(&runtime::network_inspect(&root, &name)?)?,
            NetworkAction::Rm { name } => runtime::network_rm(&root, &name)?,
        },
        Action::Supervise { .. } | Action::JailLaunch | Action::HealthProbe => unreachable!(),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Action::DarwinGuardian | Action::DarwinPayload => unreachable!(),
        Action::Inspect { id } => println!(
            "{}",
            serde_json::to_string_pretty(&runtime::inspect(&root, &id)?)?
        ),
        Action::Logs { id } => runtime::logs(&root, &id)?,
        Action::Stop { id } => runtime::stop(&root, &id)?,
        Action::Rm { id } => runtime::remove(&root, &id)?,
    }
    Ok(0)
}

const DARWIN_STORE_MARKER: &str = ".darwin-store";
const DARWIN_STORE_VERSION: &[u8] = b"darwin/arm64 1\n";

fn mark_darwin_store(root: &Path) -> Result<()> {
    use std::io::Write;
    let marker = root.join(DARWIN_STORE_MARKER);
    let store = fs::File::open(root)?;
    store.lock()?;
    if !marker.try_exists()? {
        ensure!(
            fs::read_dir(root)?.next().transpose()?.is_none(),
            "Darwin requires a separate empty store for initialization"
        );
        let mut temporary = tempfile::NamedTempFile::new_in(root)?;
        temporary.write_all(DARWIN_STORE_VERSION)?;
        temporary.as_file().sync_all()?;
        temporary.persist_noclobber(&marker)?;
        store.sync_all()?;
    }
    verify_darwin_store_marker(&marker, fs::symlink_metadata(&marker)?)
}

fn verify_darwin_store_marker(marker: &Path, metadata: fs::Metadata) -> Result<()> {
    ensure!(metadata.is_file(), "invalid Darwin store marker");
    ensure!(
        metadata.len() == DARWIN_STORE_VERSION.len() as u64
            && fs::read(marker)? == DARWIN_STORE_VERSION,
        "unsupported Darwin store format"
    );
    Ok(())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn check_darwin_store(root: &Path) -> Result<()> {
    validate_darwin_store(root)?;
    let marker = root.join(DARWIN_STORE_MARKER);
    match fs::symlink_metadata(&marker) {
        Ok(metadata) => verify_darwin_store_marker(&marker, metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure!(
                fs::read_dir(root)?.next().transpose()?.is_none(),
                "Darwin requires a separate empty store for initialization"
            );
            Ok(())
        }
        Err(error) => Err(error).context("inspect Darwin store marker"),
    }
}

fn validate_store(root: &Path) -> Result<()> {
    ensure!(
        !root.join(DARWIN_STORE_MARKER).try_exists()?,
        "Darwin store cannot be used by FreeBSD"
    );
    let meta = fs::metadata(root)?;
    ensure!(
        meta.is_dir() && meta.uid() == 0 && meta.permissions().mode() & 0o022 == 0,
        "Shert store must be a directory owned by root without group/other writes"
    );
    Ok(())
}

fn validate_darwin_store(root: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(root)?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.permissions().mode() & 0o7777 == 0o700,
        "macOS Shert store must be a real directory owned by the invoking user with mode 0700"
    );
    Ok(())
}

fn main() -> ExitCode {
    match execute(Cli::parse()) {
        Ok(status) => ExitCode::from(u8::try_from(status).unwrap_or(125)),
        Err(error) => {
            eprintln!("shert: {error:#}");
            ExitCode::from(125)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_args_follow_docker_rules() -> Result<()> {
        let args = ["A=1", "B", "C", "A=2", "E="].map(String::from);
        let values = build::build_args(&args, |key| (key == "B").then(|| "from-env".into()))?;
        assert_eq!(
            values,
            BTreeMap::from([
                ("A".into(), "2".into()),
                ("B".into(), "from-env".into()),
                ("E".into(), String::new()),
            ])
        );
        assert!(build::build_args(&["=1".into()], |_| None).is_err());
        assert!(build::build_args(&[String::new()], |_| None).is_err());
        Ok(())
    }

    #[test]
    fn dns_requires_bridge() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["shert", "run"], args, &["image"]].concat())
                .expect("valid arguments");
            let Action::Run(args) = cli.command else {
                unreachable!()
            };
            args.network.into_network(args.publish)
        };
        assert_eq!(parse(&[]).ok(), Some(runtime::Network::None));
        assert!(parse(&["--dns", "1.1.1.1"]).is_err());
        assert_eq!(
            parse(&["--network", "bridge", "--dns", "1.1.1.1"]).ok(),
            Some(runtime::Network::Bridge {
                dns: vec![Ipv4Addr::new(1, 1, 1, 1)]
            })
        );
    }

    #[test]
    fn darwin_preview_rejects_unavailable_capabilities() -> Result<()> {
        for args in [
            vec!["shert", "serve", "--socket", "sock"],
            vec!["shert", "manifest", "push", "image"],
            vec!["shert", "exec", "-t", "container", "./bin/tool"],
        ] {
            assert!(validate_darwin_action(&Cli::try_parse_from(args)?.command).is_err());
        }
        let cli = Cli::try_parse_from(["shert", "run", "--network", "bridge", "image"])?;
        let Action::Run(args) = cli.command else {
            unreachable!()
        };
        assert!(
            args.network
                .into_network_for(ImagePlatform::DarwinArm64, args.publish)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn darwin_store_requires_private_real_directory() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let store = parent.path().join("store");
        DirBuilder::new().mode(0o700).create(&store)?;
        validate_darwin_store(&store)?;

        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&store, &link)?;
        assert!(validate_darwin_store(&link).is_err());

        fs::set_permissions(&store, fs::Permissions::from_mode(0o750))?;
        assert!(validate_darwin_store(&store).is_err());
        Ok(())
    }
}
