mod context;
mod image;
mod mapping;
mod runtime;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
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
        context: PathBuf,
    },
    Run {
        #[arg(long)]
        rm: bool,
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

#[derive(Serialize)]
struct Request<'a> {
    version: u32,
    operation: &'a str,
    recipe: &'a str,
    env: &'a [String],
    workdir: &'a str,
    patterns: &'a str,
    paths: &'a [String],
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
        response.version == 1,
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

fn build(root: &Path, context: &Path, file: Option<&Path>, tag: &str) -> Result<String> {
    let context = context.canonicalize().context("resolve build context")?;
    ensure!(context.is_dir(), "build context is not a directory");
    let recipe_path = context::recipe(&context, file)?;
    let recipe = std::fs::read_to_string(&recipe_path)
        .with_context(|| format!("read {}", recipe_path.display()))?;
    let request = |operation| Request {
        version: 1,
        operation,
        recipe: &recipe,
        env: &[],
        workdir: "",
        patterns: "",
        paths: &[],
    };
    let parsed = frontend(request("parse")).with_context(|| recipe_path.display().to_string())?;
    ensure!(
        !parsed.base.is_empty(),
        "Dockerfile helper returned no base image"
    );
    let base = match image::resolve(root, &parsed.base) {
        Ok(image) => image,
        Err(error) if error.downcast_ref::<image::MissingImage>().is_some() => {
            image::pull(root, &parsed.base)?;
            image::resolve(root, &parsed.base)?
        }
        Err(error) => return Err(error),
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
    let instance =
        runtime::Instance::new(root, true, runtime::Kind::Build, runtime::Network::None)?;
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
        image::prepare_commit(
            root,
            tag,
            &base,
            &before,
            &instance.rootfs,
            config,
            Default::default(),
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

fn run(root: &Path, reference: &str, override_cmd: &[String], auto_remove: bool) -> Result<i32> {
    let image = image::resolve(root, reference)?;
    let instance = runtime::Instance::new(
        root,
        auto_remove,
        runtime::Kind::Container,
        runtime::Network::None,
    )?;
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
        Action::Build { context, file, tag } => {
            println!("{}", build(&root, &context, file.as_deref(), &tag)?)
        }
        Action::Run { image, command, rm } => return run(&root, &image, &command, rm),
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
