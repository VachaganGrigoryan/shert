use crate::{image, runtime};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeMap;
use std::path::Path;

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
}

pub fn resolve(root: &Path, options: CreateOptions) -> Result<(runtime::Launch, image::Image)> {
    let image = if options.reference.starts_with("sha256:") {
        image::resolve_digest(root, &options.reference)?
    } else {
        image::resolve(root, &options.reference)?
    };
    let config = &image.config;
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
