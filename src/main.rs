mod context;
mod image;
mod mapping;
mod runtime;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Parser)]
#[command(about = "Build OCI images and run them in FreeBSD jails")]
struct Cli {
    #[arg(long, global = true, default_value = "/var/db/shert")]
    root: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    Version,
    Pull {
        reference: String,
    },
    Push {
        reference: String,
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
        context: PathBuf,
    },
    Run {
        #[arg(long)]
        rm: bool,
        #[command(flatten)]
        network: NetworkArgs,
        image: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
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

#[derive(Clone, Copy, ValueEnum)]
enum NetworkMode {
    None,
    Bridge,
}

#[derive(Args)]
struct NetworkArgs {
    #[arg(long, value_enum, default_value = "none")]
    network: NetworkMode,
    /// Nameserver for --network bridge (repeatable).
    #[arg(long, value_name = "IP")]
    dns: Vec<Ipv4Addr>,
}

impl NetworkArgs {
    fn into_network(self) -> Result<runtime::Network> {
        match self.network {
            NetworkMode::None => {
                ensure!(self.dns.is_empty(), "--dns requires --network bridge");
                Ok(runtime::Network::None)
            }
            NetworkMode::Bridge => Ok(runtime::Network::Bridge { dns: self.dns }),
        }
    }
}

/// Docker semantics: `KEY=VALUE`, or `KEY` alone takes the caller's
/// environment value and is skipped when unset. A later value wins.
fn build_args(
    args: &[String],
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for arg in args {
        let (key, value) = match arg.split_once('=') {
            Some((key, value)) => (key, Some(OsString::from(value))),
            None => (arg.as_str(), lookup(arg)),
        };
        ensure!(!key.is_empty(), "--build-arg needs a nonempty KEY: {arg:?}");
        let Some(value) = value else { continue };
        let value = value.into_string().map_err(|_| {
            anyhow::anyhow!("environment value of build argument {key} is not UTF-8")
        })?;
        values.insert(key.to_owned(), value);
    }
    Ok(values)
}

#[derive(Serialize)]
struct Request<'a> {
    version: u32,
    operation: &'a str,
    recipe: &'a str,
    env: &'a [String],
    workdir: &'a str,
    patterns: &'a str,
    paths: &'a [String],
    build_args: &'a BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Response {
    version: u32,
    #[serde(default)]
    base: String,
    #[serde(default)]
    instructions: Vec<Instruction>,
    #[serde(default)]
    included: Vec<String>,
    #[serde(default)]
    unused_build_args: Vec<String>,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
struct Instruction {
    op: String,
    line: usize,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    shell: bool,
}

fn frontend(request: Request<'_>) -> Result<Response> {
    let helper = std::env::current_exe()?.with_file_name("shert-dockerfile");
    let mut child = Command::new(&helper)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("launch installed helper {}", helper.display()))?;
    let input = serde_json::to_vec(&request)?;
    let write = child
        .stdin
        .take()
        .context("parser stdin unavailable")?
        .write_all(&input);
    let output = child.wait_with_output()?;
    write.context("send request to Dockerfile helper")?;
    ensure!(
        output.status.success(),
        "Dockerfile helper exited with {}",
        output.status
    );
    let response: Response =
        serde_json::from_slice(&output.stdout).context("decode Dockerfile helper response")?;
    ensure!(
        response.version == 2,
        "incompatible Dockerfile helper protocol"
    );
    ensure!(response.error.is_empty(), "{}", response.error);
    Ok(response)
}

fn shell_args(mut args: Vec<String>, shell: bool) -> Vec<String> {
    if shell {
        let mut argv = vec!["/bin/sh".to_string(), "-c".to_string()];
        argv.append(&mut args);
        argv
    } else {
        args
    }
}

/// The local base image, pulled when absent.
fn base_image(root: &Path, reference: &str) -> Result<image::Image> {
    match image::resolve(root, reference) {
        Err(error) if error.downcast_ref::<image::MissingImage>().is_some() => {
            image::pull(root, reference).with_context(|| format!("pull base image {reference}"))?;
            image::resolve(root, reference)
        }
        other => other,
    }
}

fn build(
    root: &Path,
    context: &Path,
    file: Option<&Path>,
    tag: &str,
    build_args: &BTreeMap<String, String>,
    network: runtime::Network,
) -> Result<String> {
    let context = context.canonicalize().context("resolve build context")?;
    ensure!(context.is_dir(), "build context is not a directory");
    let recipe_path = context::recipe(&context, file)?;
    let recipe = std::fs::read_to_string(&recipe_path)
        .with_context(|| format!("read {}", recipe_path.display()))?;
    let request = |operation| Request {
        version: 2,
        operation,
        recipe: &recipe,
        env: &[],
        workdir: "",
        patterns: "",
        paths: &[],
        build_args,
    };
    let parsed = frontend(request("parse")).with_context(|| recipe_path.display().to_string())?;
    ensure!(
        !parsed.base.is_empty(),
        "Dockerfile helper returned no base image"
    );
    if !parsed.unused_build_args.is_empty() {
        eprintln!(
            "warning: build argument(s) {} were not consumed",
            parsed.unused_build_args.join(", ")
        );
    }
    let mut annotations = BTreeMap::new();
    let base = match mapping::resolve(&context, &parsed.base)? {
        Some(mapped) => {
            eprintln!(
                "mapped {} -> {} ({})",
                mapped.requested, mapped.target, mapped.platform
            );
            let base = base_image(root, &mapped.target)?;
            for (key, value) in [
                ("requested", mapped.requested),
                ("resolved", mapped.target),
                ("platform", mapped.platform),
                ("revision", mapped.revision),
            ] {
                annotations.insert(format!("dev.shert.mapping.{key}"), value);
            }
            base
        }
        None => match base_image(root, &parsed.base) {
            Err(error) if error.downcast_ref::<image::NotFreeBsd>().is_some() => {
                let mapped = mapping::mapped_references(&context)?;
                let mapped = if mapped.is_empty() {
                    "none".to_owned()
                } else {
                    mapped.join(", ")
                };
                return Err(error.context(format!(
                    "no mapping rule matches {}; mapped references: {mapped}",
                    parsed.base
                )));
            }
            other => other?,
        },
    };
    let mut config = base.config.clone();
    if config.workdir.is_empty() {
        config.workdir = "/".into();
    }
    if !config.env.iter().any(|value| value.starts_with("PATH=")) {
        config
            .env
            .push("PATH=/sbin:/bin:/usr/sbin:/usr/bin:/usr/local/sbin:/usr/local/bin".into());
    }
    let plan = frontend(Request {
        env: &config.env,
        workdir: &config.workdir,
        ..request("resolve")
    })
    .with_context(|| recipe_path.display().to_string())?;
    let included = if plan.instructions.iter().any(|step| step.op == "COPY") {
        let patterns = context::ignore_rules(&context, &recipe_path)?;
        let paths = context::paths(&context)?;
        frontend(Request {
            recipe: "",
            patterns: &patterns,
            paths: &paths,
            ..request("ignore")
        })?
        .included
    } else {
        Vec::new()
    };
    let instance = runtime::Instance::new(root, true, runtime::Kind::Build, network)?;
    let result = (|| {
        // Both materializations are private. A RUN can never mutate the image store.
        let before = instance.rootfs.with_file_name("before");
        std::fs::create_dir(&before)?;
        image::unpack(root, &base, &before)?;
        image::unpack(root, &base, &instance.rootfs)?;
        for step in plan.instructions {
            let outcome = match step.op.as_str() {
                "ENV" => {
                    for value in step.args {
                        let (key, _) = value
                            .split_once('=')
                            .context("parser returned invalid ENV")?;
                        config
                            .env
                            .retain(|old| old.split_once('=').is_none_or(|(name, _)| name != key));
                        config.env.push(value);
                    }
                    Ok(())
                }
                "WORKDIR" => {
                    let first = step
                        .args
                        .first()
                        .context("Dockerfile helper returned no WORKDIR")?;
                    context::workdir(&instance.rootfs, first)?;
                    config.workdir = first.clone();
                    Ok(())
                }
                "COPY" => context::copy(
                    &context,
                    &instance.rootfs,
                    &included,
                    &config.workdir,
                    &step.args,
                ),
                "RUN" => {
                    let args = shell_args(step.args, step.shell);
                    let status = instance.execute(&args, &config.env, &config.workdir)?;
                    if status == 0 {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("RUN exited with status {status}"))
                    }
                }
                "CMD" => {
                    config.cmd = shell_args(step.args, step.shell);
                    Ok(())
                }
                _ => bail!("Dockerfile helper returned unknown instruction {}", step.op),
            };
            outcome
                .with_context(|| format!("{}:{} {}", recipe_path.display(), step.line, step.op))?;
        }
        // The injected resolv.conf must never reach the layer diff.
        instance.restore_dns()?;
        image::prepare_commit(
            root,
            tag,
            &base,
            &before,
            &instance.rootfs,
            config,
            annotations,
        )
    })();
    finish(result, instance.finish(None))?.publish(root)
}

fn finish<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (result, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("cleanup also failed: {cleanup:#}")))
        }
    }
}

fn run(
    root: &Path,
    reference: &str,
    override_cmd: &[String],
    auto_remove: bool,
    network: runtime::Network,
) -> Result<i32> {
    let image = image::resolve(root, reference)?;
    let instance = runtime::Instance::new(root, auto_remove, runtime::Kind::Container, network)?;
    eprintln!("container_id={}", instance.id);
    let result = (|| {
        image::unpack(root, &image, &instance.rootfs)?;
        let mut argv = image.config.entrypoint.clone();
        argv.extend(
            if override_cmd.is_empty() {
                &image.config.cmd
            } else {
                override_cmd
            }
            .iter()
            .cloned(),
        );
        ensure!(
            !argv.is_empty() && !argv[0].is_empty(),
            "image has no command"
        );
        let mut env = image.config.env.clone();
        if !env.iter().any(|value| value.starts_with("PATH=")) {
            env.push("PATH=/sbin:/bin:/usr/sbin:/usr/bin:/usr/local/sbin:/usr/local/bin".into());
        }
        let workdir = if image.config.workdir.is_empty() {
            "/"
        } else {
            &image.config.workdir
        };
        instance.execute(&argv, &env, workdir)
    })();
    let status = result.as_ref().ok().copied();
    finish(result, instance.finish(status))
}

fn execute(cli: Cli) -> Result<i32> {
    if matches!(cli.command, Action::Version) {
        println!("shert {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    ensure!(
        cfg!(target_os = "freebsd"),
        "Shert M1 requires FreeBSD 15.1"
    );
    ensure!(
        rustix::process::geteuid().is_root(),
        "this command requires root"
    );
    std::fs::create_dir_all(&cli.root)?;
    let root = cli.root.canonicalize().context("resolve Shert store")?;
    let meta = std::fs::metadata(&root)?;
    use std::os::unix::fs::MetadataExt;
    ensure!(
        meta.uid() == 0 && meta.permissions().mode() & 0o022 == 0,
        "Shert store must belong to root and exclude group/other writes"
    );
    runtime::recover(&root)?;
    match cli.command {
        Action::Version => unreachable!(),
        Action::Pull { reference } => println!("{}", image::pull(&root, &reference)?),
        Action::Push { reference } => println!("{}", image::push(&root, &reference)?),
        Action::Build {
            context,
            file,
            tag,
            build_args: args,
            network,
        } => {
            let args = build_args(&args, |key| std::env::var_os(key))?;
            let network = network.into_network()?;
            println!(
                "{}",
                build(&root, &context, file.as_deref(), &tag, &args, network)?
            )
        }
        Action::Run {
            image,
            command,
            rm,
            network,
        } => return run(&root, &image, &command, rm, network.into_network()?),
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
        let values = build_args(&args, |key| (key == "B").then(|| "from-env".into()))?;
        assert_eq!(
            values,
            BTreeMap::from([
                ("A".into(), "2".into()),
                ("B".into(), "from-env".into()),
                ("E".into(), String::new()),
            ])
        );
        assert!(build_args(&["=1".into()], |_| None).is_err());
        assert!(build_args(&[String::new()], |_| None).is_err());
        Ok(())
    }

    #[test]
    fn dns_requires_bridge() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["shert", "run"], args, &["image"]].concat())
                .expect("valid arguments");
            let Action::Run { network, .. } = cli.command else {
                unreachable!()
            };
            network.into_network()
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
}
