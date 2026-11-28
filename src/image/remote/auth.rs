use super::*;
use http_auth::ChallengeParser;
use oci_client::token_cache::{RegistryToken, RegistryTokenType};
use reqwest::{StatusCode, Url, header::WWW_AUTHENTICATE};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::time::Duration;

#[derive(Deserialize, Serialize)]
struct Credentials {
    username: String,
    password: String,
}

fn registry_reference(registry: &str) -> Result<Reference> {
    ensure!(
        !registry.is_empty()
            && registry
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b)),
        "expected a registry hostname with an optional port"
    );
    let url = Url::parse(&format!("https://{registry}/"))?;
    let host = url.host_str().context("registry is missing a host")?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None if registry.ends_with(":443") => format!("{host}:443"),
        None => host.to_owned(),
    };
    let reference: Reference = format!("{authority}/shert-auth-check:latest").parse()?;
    ensure!(
        reference.registry() == authority,
        "expected a registry hostname"
    );
    Ok(reference)
}

fn credential_path(root: &Path, reference: &Reference) -> Result<PathBuf> {
    let key = sha256(reference.resolve_registry().as_bytes());
    Ok(root.join("auth").join(digest_hex(&key)?))
}

fn open_auth(root: &Path, create: bool) -> Result<File> {
    let dir = root.join("auth");
    if create {
        fs::create_dir_all(root)?;
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => sync_parent(&dir)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&dir)?;
    require_private(&file)?;
    Ok(file)
}

fn require_private(file: &File) -> Result<()> {
    let metadata = file.metadata()?;
    // SAFETY: geteuid does not access caller memory or mutate process state.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.uid() == uid && metadata.mode() & 0o077 == 0,
        "registry credentials must be private and owned by the current user"
    );
    Ok(())
}

pub fn login(root: &Path, registry: &str, username: &str, password: &str) -> Result<()> {
    ensure!(
        !username.is_empty() && !username.contains(':') && !username.chars().any(char::is_control),
        "invalid registry username"
    );
    ensure!(!password.is_empty(), "registry password is empty");
    let reference = registry_reference(registry)?;
    let credentials = Credentials {
        username: username.into(),
        password: password.into(),
    };
    let record = serde_json::to_vec(&credentials)?;
    ensure!(
        record.len() <= 32 * 1024,
        "registry credential record exceeds 32 KiB"
    );
    tokio::runtime::Runtime::new()?.block_on(authenticate(&reference, &credentials, None))?;
    let dir = open_auth(root, true)?;
    dir.lock()?;
    let path = credential_path(root, &reference)?;
    let parent = path.parent().context("credential path has no parent")?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(&record)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(&path)?;
    dir.sync_all()?;
    Ok(())
}

pub fn logout(root: &Path, registry: &str) -> Result<()> {
    let reference = registry_reference(registry)?;
    let dir = match open_auth(root, false) {
        Ok(dir) => dir,
        Err(error) if is_not_found(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    dir.lock()?;
    match fs::remove_file(credential_path(root, &reference)?) {
        Ok(()) => dir.sync_all()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn read_credentials(root: &Path, reference: &Reference) -> Result<Option<Credentials>> {
    let dir = match open_auth(root, false) {
        Ok(dir) => dir,
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    dir.lock_shared()?;
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(credential_path(root, reference)?)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    require_private(&file)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= 32 * 1024,
        "invalid registry credential file"
    );
    let credentials = serde_json::from_reader(file)
        .map_err(|_| anyhow::anyhow!("invalid registry credential record"))?;
    Ok(Some(credentials))
}

pub(super) async fn authorized_client(
    root: &Path,
    reference: &Reference,
    operation: RegistryOperation,
) -> Result<Client> {
    let Some(credentials) = read_credentials(root, reference)? else {
        let client = client(reference, false)?;
        client
            .auth(reference, &RegistryAuth::Anonymous, operation)
            .await
            .with_context(|| format!("anonymous registry authentication for {reference}"))?;
        return Ok(client);
    };
    let client = client(reference, true)?;
    let token = authenticate(reference, &credentials, Some(operation)).await?;
    // OCI-client checks for an auth store entry before consulting its token cache.
    // An anonymous fallback keeps the stored secret out of automatic challenge handling.
    client
        .store_auth_if_needed(reference.resolve_registry(), &RegistryAuth::Anonymous)
        .await;
    // Config/layer reads and post-push verification use pull authorization.
    if operation == RegistryOperation::Push {
        client
            .tokens
            .insert(reference, RegistryOperation::Pull, token.clone())
            .await;
    }
    client.tokens.insert(reference, operation, token).await;
    Ok(client)
}

async fn authenticate(
    reference: &Reference,
    credentials: &Credentials,
    operation: Option<RegistryOperation>,
) -> Result<RegistryTokenType> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()?;
    let endpoint = format!("https://{}/v2/", reference.resolve_registry());
    let response = client.get(&endpoint).send().await?;
    if response.status().is_success() {
        return Ok(RegistryTokenType::Basic(
            credentials.username.clone(),
            credentials.password.clone(),
        ));
    }
    ensure!(
        response.status() == StatusCode::UNAUTHORIZED,
        "registry version check returned {}",
        response.status()
    );
    let mut basic = false;
    for header in response.headers().get_all(WWW_AUTHENTICATE) {
        for challenge in ChallengeParser::new(header.to_str()?) {
            let Ok(challenge) = challenge else { continue };
            if challenge.scheme.eq_ignore_ascii_case("Basic") {
                basic = true;
            }
            if challenge.scheme.eq_ignore_ascii_case("Bearer") {
                let mut realm = None;
                let mut service = None;
                for (key, value) in challenge.params {
                    if key.eq_ignore_ascii_case("realm") {
                        realm = Some(value.to_unescaped());
                    } else if key.eq_ignore_ascii_case("service") {
                        service = Some(value.to_unescaped());
                    }
                }
                let realm = Url::parse(&realm.context("registry Bearer challenge has no realm")?)?;
                ensure!(
                    realm.scheme() == "https"
                        && realm.username().is_empty()
                        && realm.password().is_none(),
                    "registry Bearer realm must be an HTTPS URL without credentials"
                );
                let mut request = client
                    .get(realm)
                    .basic_auth(&credentials.username, Some(&credentials.password));
                if let Some(service) = service {
                    request = request.query(&[("service", service)]);
                }
                if let Some(operation) = operation {
                    let action = match operation {
                        RegistryOperation::Pull => "pull",
                        RegistryOperation::Push => "pull,push",
                    };
                    request = request.query(&[(
                        "scope",
                        format!("repository:{}:{action}", reference.repository()),
                    )]);
                }
                let response = request
                    .send()
                    .await
                    .map_err(|_| anyhow::anyhow!("registry token request failed"))?;
                ensure!(
                    response.status().is_success(),
                    "registry token request returned {}",
                    response.status()
                );
                let token: RegistryToken = response
                    .json()
                    .await
                    .map_err(|_| anyhow::anyhow!("invalid registry token response"))?;
                ensure!(
                    !token.token().is_empty(),
                    "registry returned an empty token"
                );
                return Ok(RegistryTokenType::Bearer(token));
            }
        }
    }
    ensure!(basic, "registry offered no supported authentication scheme");
    let response = client
        .get(endpoint)
        .basic_auth(&credentials.username, Some(&credentials.password))
        .send()
        .await?;
    ensure!(
        response.status().is_success(),
        "registry rejected credentials ({})",
        response.status()
    );
    Ok(RegistryTokenType::Basic(
        credentials.username.clone(),
        credentials.password.clone(),
    ))
}
