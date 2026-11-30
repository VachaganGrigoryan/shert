use crate::{context, image, mapping, runtime};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub struct Options<'a> {
    pub file: Option<&'a Path>,
    pub tag: &'a str,
    pub context: &'a Path,
    pub arguments: BTreeMap<String, String>,
    pub network: runtime::Network,
    pub target: Option<&'a str>,
    pub platform: Option<&'a str>,
    pub no_cache: bool,
    pub named_contexts: Vec<String>,
}

/// Docker semantics: `KEY=VALUE`, or `KEY` alone takes the caller's
/// environment value and is skipped when unset. A later value wins.
pub fn build_args(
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

#[derive(Default, Serialize)]
struct Request<'a> {
    version: u32,
    operation: &'a str,
    recipe: &'a str,
    env: &'a [String],
    workdir: &'a str,
    patterns: &'a str,
    paths: &'a [String],
    build_args: Option<&'a BTreeMap<String, String>>,
    platform: &'a str,
    stage: usize,
    inherited_args: Option<&'a BTreeMap<String, String>>,
    symbolic_mode: &'a str,
    input_modes: &'a [u16],
}

#[derive(Deserialize)]
struct Response {
    version: u32,
    #[serde(default)]
    stages: Vec<Stage>,
    #[serde(default)]
    stage_args: BTreeMap<String, String>,
    #[serde(default)]
    instructions: Vec<Instruction>,
    #[serde(default)]
    included: Vec<String>,
    #[serde(default)]
    unused_build_args: Vec<String>,
    #[serde(default)]
    modes: BTreeMap<u16, u16>,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize, Serialize)]
struct Instruction {
    op: String,
    line: usize,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    shell: bool,
    #[serde(default)]
    from: String,
    #[serde(default)]
    run_args: BTreeMap<String, String>,
    #[serde(default)]
    mounts: Vec<BuildMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<u16>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    symbolic_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<context::CopyOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health: Option<image::HealthConfig>,
}

#[derive(Deserialize, Serialize)]
struct BuildMount {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    source: String,
    target: PathBuf,
    #[serde(default)]
    id: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct Stage {
    name: String,
    base: String,
    line: usize,
    #[serde(default)]
    dependencies: Vec<String>,
}

fn frontend(request: Request<'_>) -> Result<Response> {
    call_frontend(&crate::frontend::resolve()?, request)
}

pub(crate) fn check_frontend(helper: &Path) -> Result<()> {
    let platform = image::ImagePlatform::freebsd_host()?.to_string();
    let parsed = call_frontend(
        helper,
        Request {
            version: PROTOCOL,
            operation: "parse",
            recipe: "FROM scratch\n",
            platform: &platform,
            ..Request::default()
        },
    )?;
    ensure!(
        parsed.stages.len() == 1 && parsed.stages[0].base == "scratch",
        "unexpected frontend parse response"
    );
    Ok(())
}

fn call_frontend(helper: &Path, request: Request<'_>) -> Result<Response> {
    let mut child = Command::new(helper)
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
        response.version == PROTOCOL,
        "incompatible Dockerfile helper protocol v{} (expected v{PROTOCOL}); install matching Shert binaries",
        response.version
    );
    ensure!(response.error.is_empty(), "{}", response.error);
    Ok(response)
}

fn shell_args(mut args: Vec<String>, shell: bool, configured: &[String]) -> Vec<String> {
    if shell {
        let mut argv = if configured.is_empty() {
            vec!["/bin/sh".to_string(), "-c".to_string()]
        } else {
            configured.to_vec()
        };
        argv.append(&mut args);
        argv
    } else {
        args
    }
}

/// The local base image, pulled when absent.
fn base_image(
    root: &Path,
    reference: &str,
    platform: image::ImagePlatform,
) -> Result<image::Image> {
    match image::resolve_for_platform(root, reference, platform) {
        Err(error) if error.downcast_ref::<image::MissingImage>().is_some() => {
            if platform == image::ImagePlatform::DarwinArm64
                && reference
                    .parse::<oci_client::Reference>()?
                    .digest()
                    .is_none()
            {
                return Err(error).context("pull the Darwin base explicitly or pin it by digest");
            }
            image::pull(root, reference, platform)
                .with_context(|| format!("pull base image {reference}"))?;
            image::resolve_for_platform(root, reference, platform)
        }
        other => other,
    }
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

pub(crate) const PROTOCOL: u32 = 4;
const DEFAULT_PATH: &str = "PATH=/sbin:/bin:/usr/sbin:/usr/bin:/usr/local/sbin:/usr/local/bin";

type Variables = BTreeMap<String, String>;

struct Product {
    image: image::Image,
    arguments: Variables,
    annotations: Variables,
}

struct Build<'a> {
    root: &'a Path,
    platform: image::ImagePlatform,
    recipe: String,
    recipe_path: PathBuf,
    project: PathBuf,
    contexts: BTreeMap<String, PathBuf>,
    options: Options<'a>,
    stages: Vec<Stage>,
    aliases: BTreeMap<String, usize>,
    stages_built: BTreeMap<usize, Product>,
}

pub(crate) fn build_for_platform(
    root: &Path,
    options: Options<'_>,
    platform: image::ImagePlatform,
) -> Result<String> {
    let output: oci_client::Reference = options.tag.parse().context("invalid build output tag")?;
    ensure!(output.digest().is_none(), "build output must be tagged");
    if platform == image::ImagePlatform::DarwinArm64 {
        ensure!(
            options.network == runtime::Network::None,
            "Darwin requires --network none"
        );
    }
    let platform_name = platform.to_string();
    if let Some(requested) = options.platform {
        ensure!(
            requested == platform_name,
            "unsupported build platform {requested:?}; expected native {platform}"
        );
    }
    let project = options
        .context
        .canonicalize()
        .context("resolve build context")?;
    ensure!(project.is_dir(), "build context is not a directory");
    let recipe_path = context::recipe(&project, options.file)?;
    let recipe = fs::read_to_string(&recipe_path)
        .with_context(|| format!("read {}", recipe_path.display()))?;
    let parsed = frontend(Request {
        version: PROTOCOL,
        operation: "parse",
        recipe: &recipe,
        build_args: Some(&options.arguments),
        platform: &platform_name,
        ..Request::default()
    })
    .with_context(|| recipe_path.display().to_string())?;
    ensure!(
        !parsed.stages.is_empty(),
        "Dockerfile helper returned no stages"
    );
    let aliases: BTreeMap<_, _> = parsed
        .stages
        .iter()
        .enumerate()
        .filter(|(_, stage)| !stage.name.is_empty())
        .map(|(index, stage)| (stage.name.to_ascii_lowercase(), index))
        .collect();
    let target = if let Some(name) = options.target {
        *aliases
            .get(&name.to_ascii_lowercase())
            .with_context(|| format!("unknown build target {name:?}"))?
    } else {
        parsed.stages.len() - 1
    };
    let contexts = named_contexts(&options.named_contexts, &aliases)?;
    if !parsed.unused_build_args.is_empty() {
        eprintln!(
            "warning: build argument(s) {} were not consumed",
            parsed.unused_build_args.join(", ")
        );
    }
    let mut build = Build {
        root,
        platform,
        recipe,
        recipe_path,
        project,
        contexts,
        options,
        stages: parsed.stages,
        aliases,
        stages_built: BTreeMap::new(),
    };
    for index in build.reachable(target)? {
        let product = build.stage(index).with_context(|| {
            let stage = &build.stages[index];
            format!(
                "{}:{} stage {}",
                build.recipe_path.display(),
                stage.line,
                if stage.name.is_empty() {
                    stage.base.as_str()
                } else {
                    stage.name.as_str()
                }
            )
        })?;
        build.stages_built.insert(index, product);
    }
    image::publish_stage(root, build.options.tag, &build.stages_built[&target].image)
}

fn named_contexts(
    specs: &[String],
    aliases: &BTreeMap<String, usize>,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut contexts = BTreeMap::new();
    for spec in specs {
        let (name, dir) = spec
            .split_once('=')
            .context("--build-context expects NAME=DIR")?;
        let name = name.to_ascii_lowercase();
        ensure!(
            !name.is_empty()
                && name.as_bytes()[0].is_ascii_lowercase()
                && name.bytes().all(|byte| byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')),
            "invalid build context name {name:?}"
        );
        ensure!(
            !aliases.contains_key(&name),
            "build context {name:?} conflicts with a stage"
        );
        ensure!(
            !dir.is_empty(),
            "build context {name:?} needs a local directory"
        );
        let path = Path::new(dir)
            .canonicalize()
            .with_context(|| format!("resolve build context {name:?}"))?;
        ensure!(
            path.is_dir(),
            "build context {name:?} must be a local directory"
        );
        ensure!(
            contexts.insert(name.clone(), path).is_none(),
            "duplicate build context {name:?}"
        );
    }
    Ok(contexts)
}

impl Build<'_> {
    fn reachable(&self, target: usize) -> Result<BTreeSet<usize>> {
        let mut pending = vec![target];
        let mut result = BTreeSet::new();
        while let Some(index) = pending.pop() {
            if !result.insert(index) {
                continue;
            }
            let stage = &self.stages[index];
            if let Some(&base) = self.aliases.get(&stage.base.to_ascii_lowercase())
                && base < index
            {
                pending.push(base);
            }
            for source in &stage.dependencies {
                if let Some(dep) = self.source_stage(source) {
                    ensure!(dep < index, "source stage must precede its use");
                    pending.push(dep);
                }
            }
        }
        Ok(result)
    }

    fn source_stage(&self, name: &str) -> Option<usize> {
        name.parse()
            .ok()
            .or_else(|| self.aliases.get(&name.to_ascii_lowercase()).copied())
    }

    fn stage(&self, index: usize) -> Result<Product> {
        let stage = &self.stages[index];
        let inherited = self
            .aliases
            .get(&stage.base.to_ascii_lowercase())
            .filter(|&&parent| parent < index)
            .and_then(|dep| self.stages_built.get(dep));
        let mut annotations = inherited
            .map(|product| product.annotations.clone())
            .unwrap_or_default();
        let local_base;
        let base = if let Some(product) = inherited {
            &product.image
        } else {
            local_base = self.resolve_base(&stage.base, &mut annotations)?;
            &local_base
        };
        let mut config = base.config.clone();
        if config.workdir.is_empty() {
            config.workdir = "/".into();
        }
        if !config.env.iter().any(|entry| entry.starts_with("PATH=")) {
            config.env.push(DEFAULT_PATH.into());
        }
        let plan = frontend(Request {
            version: PROTOCOL,
            operation: "resolve",
            recipe: &self.recipe,
            env: &config.env,
            workdir: &config.workdir,
            build_args: Some(&self.options.arguments),
            platform: &self.platform.to_string(),
            stage: index,
            inherited_args: inherited.map(|product| &product.arguments),
            ..Request::default()
        })?;

        let instance = runtime::Instance::new_for_platform(
            self.root,
            true,
            runtime::Kind::Build,
            self.options.network.clone(),
            self.platform,
        )?;
        let result = self.execute_stage(
            &instance,
            (&stage.base, base),
            config,
            &plan.instructions,
            &mut annotations,
        );
        let (image, cache) = finish(result, instance.finish(None))?;
        if let Some(cache_path) = cache {
            store_cache(&cache_path, &image.digest)?;
        }
        Ok(Product {
            image,
            arguments: plan.stage_args,
            annotations,
        })
    }

    fn resolve_base(&self, name: &str, annotations: &mut Variables) -> Result<image::Image> {
        if name.eq_ignore_ascii_case("scratch") {
            return Ok(image::scratch(self.platform));
        }
        if self.platform == image::ImagePlatform::DarwinArm64 {
            return base_image(self.root, name, self.platform);
        }
        if let Some(mapped) = mapping::resolve(&self.project, name)? {
            eprintln!(
                "mapped {} -> {} ({})",
                mapped.requested, mapped.target, mapped.platform
            );
            let base = base_image(self.root, &mapped.target, self.platform)?;
            for (key, value) in [
                ("requested", mapped.requested),
                ("resolved", mapped.target),
                ("platform", mapped.platform),
                ("revision", mapped.revision),
            ] {
                annotations.insert(format!("dev.shert.mapping.{key}"), value);
            }
            return Ok(base);
        }
        match base_image(self.root, name, self.platform) {
            Err(error) if error.downcast_ref::<image::NotFreeBsd>().is_some() => {
                let mapped = mapping::mapped_references(&self.project)?;
                let mapped = if mapped.is_empty() {
                    "none".to_owned()
                } else {
                    mapped.join(", ")
                };
                Err(error.context(format!(
                    "no mapping rule matches {name}; mapped references: {mapped}"
                )))
            }
            other => other,
        }
    }

    fn execute_stage(
        &self,
        instance: &runtime::Instance,
        parent: (&str, &image::Image),
        mut config: image::Config,
        instructions: &[Instruction],
        annotations: &mut Variables,
    ) -> Result<(image::Image, Option<PathBuf>)> {
        let mut needed: BTreeMap<&str, InputUses<'_>> = BTreeMap::new();
        for step in instructions {
            if step.op == "COPY" {
                let uses = needed.entry(step.from.as_str()).or_default();
                uses.copies.push(&step.args);
                uses.preserve_special |= step.owner.is_some() || !step.symbolic_mode.is_empty();
            }
            for bind in step.mounts.iter().filter(|spec| spec.kind == "bind") {
                needed
                    .entry(bind.from.as_str())
                    .or_default()
                    .mounts
                    .push(&bind.source);
            }
        }
        let mut inputs = BTreeMap::new();
        for (index, (name, uses)) in needed.into_iter().enumerate() {
            let source = self.materialize_source(
                name,
                &uses,
                instance.rootfs.with_file_name(format!("input-{index}")),
                annotations,
            )?;
            inputs.insert(name, source);
        }
        let (base_name, base) = parent;
        let cache = self.cache_path(
            (base_name, &base.digest),
            instructions,
            &inputs,
            annotations,
        )?;
        if let Some(path) = &cache
            && !self.options.no_cache
            && let Some(cached) = read_cache(self.root, path, self.platform)?
        {
            eprintln!(
                "cached stage sha256:{}",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            return Ok((cached, None));
        }
        let before = instance.rootfs.with_file_name("before");
        fs::create_dir(&before)?;
        image::unpack(self.root, base, &before)?;
        image::unpack(self.root, base, &instance.rootfs)?;
        let mut cmd_set = false;
        for step in instructions {
            self.instruction(instance, step, &inputs, &mut config, &mut cmd_set)
                .with_context(|| {
                    format!("{}:{} {}", self.recipe_path.display(), step.line, step.op)
                })?;
        }
        instance.restore_dns()?;
        let image = image::prepare_stage(
            self.root,
            base,
            &before,
            &instance.rootfs,
            config,
            annotations.clone(),
        )?;
        Ok((image, cache))
    }

    fn materialize_source(
        &self,
        name: &str,
        uses: &InputUses<'_>,
        dest: PathBuf,
        annotations: &mut Variables,
    ) -> Result<Source> {
        fs::create_dir(&dest)?;
        if let Some(context) = self.contexts.get(&name.to_ascii_lowercase()) {
            return self.copy_snapshot(context, None, dest, uses);
        }
        if name.is_empty() {
            return self.copy_snapshot(&self.project, Some(&self.recipe_path), dest, uses);
        }
        let image;
        let input_image = if let Some(index) = self.source_stage(name) {
            let product = self
                .stages_built
                .get(&index)
                .context("source stage was not built")?;
            for (key, value) in &product.annotations {
                if let Some(key) = key.strip_prefix("dev.shert.mapping.") {
                    annotations.insert(
                        format!("dev.shert.mapping.stage.{index}.{key}"),
                        value.clone(),
                    );
                }
            }
            &product.image
        } else {
            image = base_image(self.root, name, self.platform)?;
            &image
        };
        image::unpack(self.root, input_image, &dest)?;
        let paths = context::paths(&dest)?;
        Ok(Source {
            path: dest,
            paths,
            digest: input_image.digest.clone(),
        })
    }

    fn copy_snapshot(
        &self,
        source: &Path,
        recipe: Option<&Path>,
        dest: PathBuf,
        uses: &InputUses<'_>,
    ) -> Result<Source> {
        let patterns = if let Some(recipe) = recipe {
            context::ignore_rules(source, recipe)?
        } else {
            match fs::read_to_string(source.join(".dockerignore")) {
                Ok(patterns) => patterns,
                Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
                Err(error) => return Err(error.into()),
            }
        };
        let store = self.root.canonicalize()?;
        ensure!(
            store != source,
            "the build context cannot be the image store"
        );
        let excluded = store
            .strip_prefix(source)
            .ok()
            .filter(|path| !path.as_os_str().is_empty());
        let paths = context::paths_excluding(source, excluded)?;
        let included = frontend(Request {
            version: PROTOCOL,
            operation: "ignore",
            patterns: &patterns,
            paths: &paths,
            ..Request::default()
        })?
        .included;
        let paths = context::snapshot_paths(&included, &uses.copies, &uses.mounts)?;
        context::copy(
            source,
            &dest,
            &paths,
            "/",
            &[".".into(), "/".into()],
            &context::CopyAttributes {
                preserve_special: uses.preserve_special,
                ..Default::default()
            },
        )?;
        let digest = context::snapshot_digest(&dest)?;
        Ok(Source {
            path: dest,
            paths,
            digest,
        })
    }

    fn cache_path(
        &self,
        parent: (&str, &str),
        instructions: &[Instruction],
        inputs: &BTreeMap<&str, Source>,
        annotations: &Variables,
    ) -> Result<Option<PathBuf>> {
        if self.options.network != runtime::Network::None
            || instructions
                .iter()
                .any(|step| step.mounts.iter().any(|spec| spec.kind == "cache"))
        {
            return Ok(None);
        }
        let sources: BTreeMap<_, _> = inputs
            .iter()
            .map(|(name, source)| (*name, &source.digest))
            .collect();
        let key = image::sha256(&serde_json::to_vec(&(
            PROTOCOL,
            self.platform.to_string(),
            parent,
            instructions,
            sources,
            annotations,
        ))?);
        Ok(Some(
            self.root
                .join("build-cache")
                .join(key.trim_start_matches("sha256:")),
        ))
    }

    fn instruction(
        &self,
        instance: &runtime::Instance,
        step: &Instruction,
        inputs: &BTreeMap<&str, Source>,
        config: &mut image::Config,
        cmd_set: &mut bool,
    ) -> Result<()> {
        match step.op.as_str() {
            "ENV" => {
                for value in &step.args {
                    let (key, _) = assignment(value)?;
                    config
                        .env
                        .retain(|old| old.split_once('=').is_none_or(|(name, _)| name != key));
                    config.env.push(value.clone());
                }
            }
            "WORKDIR" => {
                config.workdir = one_arg(step)?.to_owned();
                context::workdir(&instance.rootfs, &config.workdir)?;
            }
            "COPY" => {
                ensure!(
                    self.platform != image::ImagePlatform::DarwinArm64 || step.owner.is_none(),
                    "Darwin COPY does not support --chown"
                );
                let source = inputs
                    .get(step.from.as_str())
                    .context("missing COPY input")?;
                let mode = if let Some(bits) = step.mode {
                    context::CopyMode::Octal(bits)
                } else if step.symbolic_mode.is_empty() {
                    context::CopyMode::Preserve
                } else {
                    let inputs = context::copy_modes(&source.path, &source.paths, &step.args)?;
                    let result = frontend(Request {
                        version: PROTOCOL,
                        operation: "modes",
                        symbolic_mode: &step.symbolic_mode,
                        input_modes: &inputs,
                        ..Request::default()
                    })?;
                    context::CopyMode::Symbolic(result.modes)
                };
                context::copy(
                    &source.path,
                    &instance.rootfs,
                    &source.paths,
                    &config.workdir,
                    &step.args,
                    &context::CopyAttributes {
                        mode,
                        owner: step.owner,
                        ..Default::default()
                    },
                )?;
            }
            "RUN" => {
                ensure!(
                    self.platform != image::ImagePlatform::DarwinArm64
                        || (!step.shell && step.mounts.is_empty()),
                    "Darwin requires exec-form RUN without mounts"
                );
                let args = shell_args(step.args.clone(), step.shell, &config.shell);
                let env =
                    step.run_args
                        .iter()
                        .map(|(key, value)| format!("{key}={value}"))
                        .filter(|assignment| {
                            let (key, _) = assignment.split_once('=').unwrap_or_default();
                            !config.env.iter().any(|entry| {
                                entry.split_once('=').is_some_and(|(name, _)| name == key)
                            })
                        })
                        .chain(config.env.iter().cloned())
                        .collect::<Vec<_>>();
                let (_locks, mounts) = self.mounts(&step.mounts, inputs)?;
                let status =
                    instance.execute_build(&args, &env, &config.workdir, &config.user, &mounts)?;
                ensure!(status == 0, "RUN exited with status {status}");
            }
            "CMD" => {
                config.cmd = shell_args(step.args.clone(), step.shell, &config.shell);
                *cmd_set = true;
            }
            "ENTRYPOINT" => {
                config.entrypoint = shell_args(step.args.clone(), step.shell, &config.shell);
                if !*cmd_set {
                    config.cmd.clear();
                }
            }
            "SHELL" => {
                ensure!(
                    step.args
                        .first()
                        .is_some_and(|executable| !executable.is_empty()),
                    "SHELL requires a nonempty executable"
                );
                config.shell.clone_from(&step.args);
            }
            "HEALTHCHECK" => {
                config.healthcheck = Some(
                    step.health
                        .clone()
                        .context("missing HEALTHCHECK configuration")?,
                );
            }
            "USER" => config.user = one_arg(step)?.to_owned(),
            "LABEL" => {
                for value in &step.args {
                    let (key, value) = assignment(value)?;
                    config.labels.insert(key.to_owned(), value.to_owned());
                }
            }
            "EXPOSE" => {
                ensure!(!step.args.is_empty(), "EXPOSE requires a port");
                for endpoint in &step.args {
                    let (ports, protocol) = endpoint.split_once('/').unwrap_or((endpoint, "tcp"));
                    ensure!(
                        matches!(protocol, "tcp" | "udp"),
                        "unsupported EXPOSE protocol {protocol:?}"
                    );
                    let (first, last) = ports.split_once('-').unwrap_or((ports, ports));
                    let first: u16 = first.parse().context("invalid EXPOSE port")?;
                    let last: u16 = last.parse().context("invalid EXPOSE port")?;
                    ensure!(first != 0 && first <= last, "invalid EXPOSE port range");
                    for port in first..=last {
                        config
                            .exposed_ports
                            .insert(format!("{port}/{protocol}"), serde_json::json!({}));
                    }
                }
            }
            _ => bail!("Dockerfile helper returned unknown instruction {}", step.op),
        }
        Ok(())
    }

    fn mounts(
        &self,
        specs: &[BuildMount],
        inputs: &BTreeMap<&str, Source>,
    ) -> Result<(Vec<File>, Vec<runtime::MountSpec>)> {
        let cache_ids: BTreeSet<_> = specs
            .iter()
            .filter(|spec| spec.kind == "cache")
            .map(|spec| self.mount_id(spec))
            .collect();
        let mut locks = Vec::new();
        let mut cache_sources = BTreeMap::new();
        for id in cache_ids {
            let dir = self.root.join("build-mounts").join(id);
            fs::create_dir_all(&dir)?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .truncate(false)
                .open(dir.join("lock"))?;
            lock.lock()?;
            let data = dir.join("data");
            if let Err(error) = fs::create_dir(&data)
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error.into());
            }
            ensure!(
                data.symlink_metadata()?.is_dir(),
                "invalid build cache mount directory"
            );
            let data = data.canonicalize()?;
            ensure!(
                !runtime::mount_source_active(&data)?,
                "build cache mount still active at {}",
                data.display()
            );
            locks.push(lock);
            cache_sources.insert(
                dir.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                data,
            );
        }
        let mounts = specs
            .iter()
            .map(|spec| match spec.kind.as_str() {
                "bind" => {
                    let source = inputs
                        .get(spec.from.as_str())
                        .context("missing bind input")?;
                    let source = context::mount_source(&source.path, &spec.source)?;
                    runtime::MountSpec::bind(source, spec.target.clone(), true)
                }
                "tmpfs" if spec.size > 0 => {
                    runtime::MountSpec::tmpfs_sized(spec.target.clone(), spec.size)
                }
                "tmpfs" => runtime::MountSpec::tmpfs(spec.target.clone()),
                "cache" => {
                    let source = cache_sources
                        .get(&self.mount_id(spec))
                        .context("missing locked cache mount source")?;
                    runtime::MountSpec::bind(source.clone(), spec.target.clone(), false)
                }
                _ => bail!("unsupported build mount type {:?}", spec.kind),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((locks, mounts))
    }

    fn mount_id(&self, spec: &BuildMount) -> String {
        let id = if spec.id.is_empty() {
            spec.target.to_string_lossy()
        } else {
            spec.id.as_str().into()
        };
        let digest = image::sha256(format!("{}:{id}", self.platform).as_bytes());
        digest.trim_start_matches("sha256:").to_owned()
    }
}

#[derive(Default)]
struct InputUses<'a> {
    copies: Vec<&'a [String]>,
    mounts: Vec<&'a str>,
    preserve_special: bool,
}

struct Source {
    path: PathBuf,
    paths: Vec<String>,
    digest: String,
}

fn one_arg(step: &Instruction) -> Result<&str> {
    ensure!(
        step.args.len() == 1 && !step.args[0].is_empty(),
        "expected one nonempty argument"
    );
    Ok(&step.args[0])
}

fn assignment(value: &str) -> Result<(&str, &str)> {
    let (key, value) = value.split_once('=').context("expected NAME=VALUE")?;
    ensure!(!key.is_empty(), "expected a nonempty name");
    Ok((key, value))
}

fn read_cache(
    root: &Path,
    path: &Path,
    platform: image::ImagePlatform,
) -> Result<Option<image::Image>> {
    match fs::read_to_string(path) {
        Ok(digest) => image::resolve_digest_for_platform(root, digest.trim(), platform).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
    .with_context(|| format!("read stage cache {}", path.display()))
}

fn store_cache(path: &Path, digest: &str) -> Result<()> {
    let parent = path.parent().context("missing stage cache directory")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(temp, "{digest}")?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}
