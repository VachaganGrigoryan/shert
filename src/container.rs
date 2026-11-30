use crate::{image, runtime};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

#[derive(Default)]
pub struct CreateOptions {
    pub name: Option<String>,
    pub reference: String,
    pub command: Option<Vec<String>>,
    pub entrypoint: Option<Vec<String>>,
    pub env: BTreeMap<String, Option<String>>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    pub tty: bool,
    pub interactive: bool,
    pub mounts: Vec<runtime::MountSpec>,
    pub labels: BTreeMap<String, String>,
    pub owner: Option<String>,
    pub aliases: Vec<String>,
    pub healthcheck: Option<HealthOverride>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthOverride {
    test: Option<Vec<String>>,
    interval: Option<i64>,
    timeout: Option<i64>,
    start_period: Option<i64>,
    start_interval: Option<i64>,
    retries: Option<u64>,
    #[serde(default)]
    disable: bool,
}

fn health_spec(
    config: &image::Config,
    over: Option<HealthOverride>,
    platform: image::ImagePlatform,
) -> Result<Option<runtime::HealthSpec>> {
    let mut check = config.healthcheck.clone().unwrap_or_default();
    if let Some(over) = over {
        if over.disable {
            return Ok(None);
        }
        if let Some(test) = over.test {
            check.test = test;
        }
        check.interval = over.interval.unwrap_or(check.interval);
        check.timeout = over.timeout.unwrap_or(check.timeout);
        check.start_period = over.start_period.unwrap_or(check.start_period);
        check.start_interval = over.start_interval.unwrap_or(check.start_interval);
        if let Some(retries) = over.retries {
            check.retries = retries
                .try_into()
                .context("healthcheck retries out of range")?;
        }
    }
    let command = match check.test.split_first() {
        None => return Ok(None),
        Some((mode, [])) if mode == "NONE" => return Ok(None),
        Some((mode, args)) if mode == "CMD" && !args.is_empty() => args.to_vec(),
        Some((mode, [script])) if mode == "CMD-SHELL" && !script.is_empty() => {
            ensure!(
                platform != image::ImagePlatform::DarwinArm64,
                "Darwin health checks require an exec-form CMD with a native Mach-O executable"
            );
            let mut shell = config.shell.clone();
            if shell.is_empty() {
                shell = vec!["/bin/sh".into(), "-c".into()];
            }
            shell.push(script.clone());
            shell
        }
        _ => anyhow::bail!("invalid healthcheck test command"),
    };
    fn timing(name: &str, nanos: i64, default_seconds: u64) -> Result<Duration> {
        let nanos = u64::try_from(nanos).with_context(|| format!("negative healthcheck {name}"))?;
        Ok(if nanos == 0 {
            Duration::from_secs(default_seconds)
        } else {
            Duration::from_nanos(nanos)
        })
    }
    Ok(Some(runtime::HealthSpec {
        command,
        interval: timing("interval", check.interval, 30)?,
        timeout: timing("timeout", check.timeout, 30)?,
        start_period: timing("start period", check.start_period, 0)?,
        start_interval: timing("start interval", check.start_interval, 5)?,
        retries: if check.retries == 0 {
            3
        } else {
            check
                .retries
                .try_into()
                .context("healthcheck retries out of range")?
        },
    }))
}

pub fn resolve(root: &Path, options: CreateOptions) -> Result<(runtime::Launch, image::Image)> {
    resolve_for_platform(root, options, image::ImagePlatform::freebsd_host()?)
}

pub(crate) fn resolve_for_platform(
    root: &Path,
    options: CreateOptions,
    platform: image::ImagePlatform,
) -> Result<(runtime::Launch, image::Image)> {
    let image = if options.reference.starts_with("sha256:") {
        image::resolve_digest_for_platform(root, &options.reference, platform)?
    } else {
        image::resolve_for_platform(root, &options.reference, platform)?
    };
    let config = &image.config;
    let health = health_spec(config, options.healthcheck, platform)?;
    if platform == image::ImagePlatform::DarwinArm64 {
        ensure!(!options.tty, "the macOS preview does not support a TTY");
        ensure!(
            config.user.is_empty() && options.user.as_deref().is_none_or(str::is_empty),
            "the macOS preview runs as the invoking user and does not support USER or --user"
        );
    }
    let has_entrypoint = options.entrypoint.is_some();
    let entrypoint = options
        .entrypoint
        .unwrap_or_else(|| config.entrypoint.clone());
    let cmd = options.command.unwrap_or_else(|| {
        if has_entrypoint {
            Vec::new()
        } else {
            config.cmd.clone()
        }
    });
    let mut env = BTreeMap::new();
    for entry in &config.env {
        let (name, value) = entry.split_once('=').context("invalid image environment")?;
        env.insert(name.to_owned(), value.to_owned());
    }
    for (name, value) in options.env {
        ensure!(
            !name.is_empty() && !name.contains(['=', '\0', '\r', '\n']),
            "invalid environment name"
        );
        if let Some(value) = value {
            ensure!(!value.contains('\0'), "environment value contains NUL");
            env.insert(name, value);
        } else {
            env.remove(&name);
        }
    }
    let command = entrypoint.iter().chain(&cmd).cloned().collect();
    let metadata = runtime::LaunchMetadata {
        image_ref: options.reference,
        labels: options.labels,
        owner: options.owner,
        entrypoint,
        cmd,
        aliases: options.aliases,
        darwin_publish: None,
    };
    Ok((
        runtime::Launch {
            name: options.name,
            image: image.digest.clone(),
            command,
            env: env
                .into_iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect(),
            workdir: options.workdir.unwrap_or_else(|| {
                if config.workdir.is_empty() {
                    "/".into()
                } else {
                    config.workdir.clone()
                }
            }),
            user: options.user.unwrap_or_else(|| config.user.clone()),
            interactive: options.interactive,
            tty: options.tty,
            mounts: options.mounts,
            metadata,
            health,
        },
        image,
    ))
}

pub fn create(root: &Path, network: runtime::Network, options: CreateOptions) -> Result<String> {
    let (launch, image) = resolve(root, options)?;
    runtime::create(root, false, network, launch, |path| {
        image::unpack(root, &image, path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImagePlatform::DarwinArm64;

    #[test]
    fn darwin_health_validates_the_effective_test() -> Result<()> {
        let mut image = image::Config::default();
        image.healthcheck = Some(image::HealthConfig {
            test: vec!["CMD-SHELL".into(), "echo ready".into()],
            ..Default::default()
        });
        assert!(health_spec(&image, None, DarwinArm64).is_err());

        let disabled = serde_json::from_str(r#"{"disable":true}"#)?;
        assert!(health_spec(&image, Some(disabled), DarwinArm64)?.is_none());

        let exec = serde_json::from_str(r#"{"test":["CMD","/bin/check"],"retries":2}"#)?;
        let health = health_spec(&image, Some(exec), DarwinArm64)?.context("missing health")?;
        assert_eq!(health.command, ["/bin/check"]);
        assert_eq!(health.retries, 2);
        Ok(())
    }
}
