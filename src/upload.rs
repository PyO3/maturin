//! The uploading logic was mostly reverse engineered; I wrote it down as
//! documentation at https://warehouse.readthedocs.io/api-reference/legacy/#upload-api

use crate::util::{hash_file, normalize_pep503_name};
use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytesize::ByteSize;
use configparser::ini::Ini;
use fs_err as fs;

use once_cell::sync::Lazy;
use regex::Regex;
use serde::Deserialize;
use std::collections::HashMap;
use std::env;
#[cfg(any(feature = "native-tls", feature = "rustls"))]
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tracing::debug;

/// Internal Clap argument definition for [`PublishOpt`].
#[derive(clap::Args)]
struct PublishOptArgs {
    /// The repository (package index) to upload the package to. Should be a section in the config file.
    ///
    /// Can also be set via MATURIN_REPOSITORY environment variable.
    #[arg(short = 'r', long, env = "MATURIN_REPOSITORY", default_value = "pypi")]
    repository: String,
    /// The URL of the registry where the wheels are uploaded to. This overrides --repository.
    ///
    /// Can also be set via MATURIN_REPOSITORY_URL environment variable.
    #[arg(long, env = "MATURIN_REPOSITORY_URL", overrides_with = "repository")]
    repository_url: Option<String>,
    /// Username for pypi or your custom registry.
    ///
    /// Can also be set via MATURIN_USERNAME environment variable.
    ///
    /// Set MATURIN_PYPI_TOKEN variable to use token-based authentication instead.
    /// `--username` and `--password` given on the command line take precedence over it.
    #[arg(short, long, env = "MATURIN_USERNAME")]
    username: Option<String>,
    /// Password for pypi or your custom registry.
    ///
    /// Can also be set via MATURIN_PASSWORD environment variable.
    #[arg(short, long, env = "MATURIN_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// Continue uploading files if one already exists.
    /// (Only valid when uploading to PyPI. Other implementations may not support this.)
    #[arg(long)]
    skip_existing: bool,
    /// Do not interactively prompt for username/password if the required credentials are missing.
    ///
    /// Can also be set via MATURIN_NON_INTERACTIVE environment variable.
    #[arg(long, env = "MATURIN_NON_INTERACTIVE")]
    non_interactive: bool,
}

/// An account with a registry, possibly incomplete
pub struct PublishOpt {
    repository: String,
    repository_url: Option<String>,
    username: Option<String>,
    password: Option<String>,
    skip_existing: bool,
    non_interactive: bool,
    username_from_cli: bool,
    password_from_cli: bool,
}

impl PublishOpt {
    fn from_args_and_matches(args: PublishOptArgs, matches: &clap::ArgMatches) -> Self {
        Self {
            repository: args.repository,
            repository_url: args.repository_url,
            username: args.username,
            password: args.password,
            skip_existing: args.skip_existing,
            non_interactive: args.non_interactive,
            username_from_cli: matches.value_source("username")
                == Some(clap::parser::ValueSource::CommandLine),
            password_from_cli: matches.value_source("password")
                == Some(clap::parser::ValueSource::CommandLine),
        }
    }
}

impl clap::FromArgMatches for PublishOpt {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let args = PublishOptArgs::from_arg_matches(matches)?;
        Ok(Self::from_args_and_matches(args, matches))
    }

    fn from_arg_matches_mut(matches: &mut clap::ArgMatches) -> Result<Self, clap::Error> {
        let username_from_cli =
            matches.value_source("username") == Some(clap::parser::ValueSource::CommandLine);
        let password_from_cli =
            matches.value_source("password") == Some(clap::parser::ValueSource::CommandLine);
        let args = PublishOptArgs::from_arg_matches_mut(matches)?;
        Ok(Self {
            repository: args.repository,
            repository_url: args.repository_url,
            username: args.username,
            password: args.password,
            skip_existing: args.skip_existing,
            non_interactive: args.non_interactive,
            username_from_cli,
            password_from_cli,
        })
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        let username_from_cli =
            matches.value_source("username") == Some(clap::parser::ValueSource::CommandLine);
        let password_from_cli =
            matches.value_source("password") == Some(clap::parser::ValueSource::CommandLine);
        let mut args = PublishOptArgs {
            repository: std::mem::take(&mut self.repository),
            repository_url: self.repository_url.take(),
            username: self.username.take(),
            password: self.password.take(),
            skip_existing: self.skip_existing,
            non_interactive: self.non_interactive,
        };
        args.update_from_arg_matches(matches)?;
        self.repository = args.repository;
        self.repository_url = args.repository_url;
        self.username = args.username;
        self.password = args.password;
        self.skip_existing = args.skip_existing;
        self.non_interactive = args.non_interactive;
        self.username_from_cli |= username_from_cli;
        self.password_from_cli |= password_from_cli;
        Ok(())
    }

    fn update_from_arg_matches_mut(
        &mut self,
        matches: &mut clap::ArgMatches,
    ) -> Result<(), clap::Error> {
        let username_from_cli =
            matches.value_source("username") == Some(clap::parser::ValueSource::CommandLine);
        let password_from_cli =
            matches.value_source("password") == Some(clap::parser::ValueSource::CommandLine);
        let mut args = PublishOptArgs {
            repository: std::mem::take(&mut self.repository),
            repository_url: self.repository_url.take(),
            username: self.username.take(),
            password: self.password.take(),
            skip_existing: self.skip_existing,
            non_interactive: self.non_interactive,
        };
        args.update_from_arg_matches_mut(matches)?;
        self.repository = args.repository;
        self.repository_url = args.repository_url;
        self.username = args.username;
        self.password = args.password;
        self.skip_existing = args.skip_existing;
        self.non_interactive = args.non_interactive;
        self.username_from_cli |= username_from_cli;
        self.password_from_cli |= password_from_cli;
        Ok(())
    }
}

impl clap::Args for PublishOpt {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        PublishOptArgs::augment_args(cmd)
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        PublishOptArgs::augment_args_for_update(cmd)
    }
}

impl clap::CommandFactory for PublishOpt {
    fn command() -> clap::Command {
        <Self as clap::Args>::augment_args(clap::Command::new(env!("CARGO_PKG_NAME")))
    }

    fn command_for_update() -> clap::Command {
        <Self as clap::Args>::augment_args_for_update(clap::Command::new(env!("CARGO_PKG_NAME")))
    }
}

impl clap::Parser for PublishOpt {}

impl std::fmt::Debug for PublishOpt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishOpt")
            .field("repository", &self.repository)
            .field("repository_url", &self.repository_url)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("skip_existing", &self.skip_existing)
            .field("non_interactive", &self.non_interactive)
            .finish()
    }
}

const DEPRECATION_WARNING: &str = r#"
⚠️  Warning: The maturin upload and publish commands are deprecated and will be removed in the future
    Migrate to `uv publish` instead: https://docs.astral.sh/uv/guides/package/#publishing-your-package
    For more information see: https://github.com/PyO3/maturin/issues/2334
"#;

impl PublishOpt {
    // Here we omit trailing slashes from the repository URL, which we'll add back in `complete_registry`
    const DEFAULT_REPOSITORY_URL: &'static str = "https://upload.pypi.org/legacy";
    const TEST_REPOSITORY_URL: &'static str = "https://test.pypi.org/legacy";

    /// Set to non interactive mode if we're running on CI
    pub fn non_interactive_on_ci(&mut self) {
        eprintln!("{DEPRECATION_WARNING}");
        if env::var("GITHUB_ACTIONS")
            .map(|v| v == "true")
            .unwrap_or_default()
        {
            // Also emit a warning annotation on the GH action
            for line in DEPRECATION_WARNING.trim().lines() {
                eprintln!("::warning::{line}");
            }
        }

        if !self.non_interactive && env::var("CI").map(|v| v == "true").unwrap_or_default() {
            eprintln!("🎛️ Running in non-interactive mode on CI");
            self.non_interactive = true;
        }
    }
}

/// Error type for different types of errors that can happen when uploading a
/// wheel.
#[derive(Error, Debug)]
#[error("Uploading to the registry failed")]
pub enum UploadError {
    /// Any ureq error
    #[error("Http error")]
    UreqError(#[source] Box<ureq::Error>),
    /// The registry returned a "403 Forbidden"
    #[error("Username or password are incorrect")]
    AuthenticationError(String),
    /// Reading the wheel failed
    #[error("IO Error")]
    IoError(#[source] io::Error),
    /// The registry returned something else than 200
    #[error("Failed to upload the wheel with status {0}: {1}")]
    StatusCodeError(String, String),
    /// File already exists
    #[error("File already exists: {0}")]
    FileExistsError(String),
    /// Read package metadata error
    #[error("Could not read the metadata from the package at {0}")]
    PkgInfoError(PathBuf, #[source] python_pkginfo::Error),
}

impl From<io::Error> for UploadError {
    fn from(error: io::Error) -> Self {
        UploadError::IoError(error)
    }
}

impl From<ureq::Error> for UploadError {
    fn from(error: ureq::Error) -> Self {
        UploadError::UreqError(Box::new(error))
    }
}

/// A pip registry such as pypi or testpypi with associated credentials, used
/// for uploading wheels
#[derive(Clone, Eq, PartialEq)]
pub struct Registry {
    /// The username
    pub username: String,
    /// The password
    pub password: String,
    /// The url endpoint for legacy uploading
    pub url: String,
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("url", &self.url)
            .finish()
    }
}

impl Registry {
    /// Creates a new registry
    pub fn new(username: String, password: String, url: String) -> Registry {
        Registry {
            username,
            password,
            url,
        }
    }
}

/// Tracks where credentials came from so keyring persistence and deletion only
/// operate on credentials that belong in the OS keyring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialSource {
    EnvToken,
    Cli,
    Oidc,
    PyPiRc,
    #[cfg_attr(not(feature = "keyring"), allow(dead_code))]
    Keyring,
    Prompt,
}

/// Build a registry-scoped keyring service identifier so tokens for different
/// indexes (e.g. PyPI vs TestPyPI vs private registries sharing `__token__`)
/// never collide.
#[cfg_attr(not(feature = "keyring"), allow(dead_code))]
fn keyring_service(registry_url: &str) -> String {
    format!(
        "{}:{}",
        env!("CARGO_PKG_NAME"),
        registry_url.trim_end_matches('/')
    )
}

#[cfg(feature = "keyring")]
fn keyring_entry(service: &str, username: &str) -> keyring_core::Result<keyring_core::Entry> {
    #[cfg(target_os = "macos")]
    let store: std::sync::Arc<keyring_core::CredentialStore> =
        apple_native_keyring_store::keychain::Store::new()?;
    #[cfg(target_os = "windows")]
    let store: std::sync::Arc<keyring_core::CredentialStore> =
        windows_native_keyring_store::Store::new()?;
    #[cfg(target_os = "linux")]
    let store: std::sync::Arc<keyring_core::CredentialStore> =
        linux_keyutils_keyring_store::Store::new()?;
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (service, username);
        return Err(keyring_core::Error::NoDefaultStore);
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    keyring_core::Entry::new_in_store(&store, service, username)
}

#[cfg(feature = "keyring")]
fn get_password_from_keyring(registry_url: &str, username: &str) -> Option<String> {
    let service = keyring_service(registry_url);
    if let Ok(password) = keyring_entry(&service, username).and_then(|entry| entry.get_password()) {
        return Some(password);
    }
    // Fall back read-only to the legacy unscoped `"maturin"` entry for default PyPI
    // so existing keyring users don't lose stored credentials on upgrade, without
    // risking sending a PyPI token to TestPyPI or another custom registry.
    if registry_url.trim_end_matches('/') == PublishOpt::DEFAULT_REPOSITORY_URL {
        return keyring_entry(env!("CARGO_PKG_NAME"), username)
            .and_then(|entry| entry.get_password())
            .ok();
    }
    None
}

/// Prompt interactively for the password.
fn prompt_password() -> Result<String> {
    match dialoguer::Password::new()
        .with_prompt("Please enter your password")
        .interact()
    {
        Ok(password) => Ok(password),
        Err(_) => {
            // Fallback for terminals without TTY echo control (e.g. PyCharm on Windows)
            let mut password = String::new();
            io::stdin()
                .read_line(&mut password)
                .context("Failed to read password from stdin")?;
            Ok(password.trim().to_string())
        }
    }
}

fn get_username() -> Result<String> {
    eprintln!("Please enter your username:");
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("Failed to read username from stdin")?;
    Ok(line.trim().to_string())
}

fn load_pypirc() -> Ini {
    let mut config = Ini::new();
    if let Some(mut config_path) = dirs::home_dir() {
        config_path.push(".pypirc");
        if let Ok(pypirc) = fs::read_to_string(config_path.as_path()) {
            let _ = config.read(pypirc);
        }
    }
    config
}

fn load_pypi_cred_from_config(config: &Ini, registry_name: &str) -> Option<(String, String)> {
    if let (Some(username), Some(password)) = (
        config.get(registry_name, "username"),
        config.get(registry_name, "password"),
    ) {
        return Some((username, password));
    }
    None
}

/// Gets the PyPI credentials from (in precedence order):
///
/// 1. `--username` + `--password` passed on the command line
/// 2. `MATURIN_PYPI_TOKEN` environment variable (non-empty)
/// 3. `MATURIN_USERNAME` + `MATURIN_PASSWORD` environment variables
/// 4. OIDC Trusted Publisher (on GitHub Actions)
/// 5. `.pypirc` config file
/// 6. OS password keyring (scoped by registry URL + username)
/// 7. Interactive prompt (unless `--non-interactive`)
fn resolve_pypi_cred(
    opt: &PublishOpt,
    config: &Ini,
    registry_name: Option<&str>,
    registry_url: &str,
) -> Result<(String, String, CredentialSource)> {
    resolve_pypi_cred_with_env(opt, config, registry_name, registry_url, |key| {
        env::var(key).ok()
    })
}

fn resolve_pypi_cred_with_env(
    opt: &PublishOpt,
    config: &Ini,
    registry_name: Option<&str>,
    registry_url: &str,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<(String, String, CredentialSource)> {
    // Clap records whether `--username`/`--password` came from the command line or an
    // environment variable (`ValueSource::CommandLine`), so explicit CLI credentials take
    // precedence over `MATURIN_PYPI_TOKEN` even when their values equal `MATURIN_USERNAME`
    // / `MATURIN_PASSWORD`.
    let cli_username = opt.username_from_cli;
    let cli_password = opt.password_from_cli;
    let has_cli_override = cli_username || cli_password;
    // Treat empty `MATURIN_USERNAME=""` / `MATURIN_PASSWORD=""` from the environment as
    // unset (e.g. GitHub Actions `MATURIN_PASSWORD: ${{ secrets.PYPI_API_TOKEN }}` after
    // migrating to Trusted Publishing), while keeping explicit CLI args intact.
    let effective_username = opt
        .username
        .clone()
        .filter(|u| cli_username || !u.is_empty());
    let effective_password = opt
        .password
        .clone()
        .filter(|p| cli_password || !p.is_empty());

    // 1. Command-line arguments override all environment variables (including MATURIN_PYPI_TOKEN)
    if has_cli_override
        && let (Some(username), Some(password)) =
            (effective_username.clone(), effective_password.clone())
    {
        return Ok((username, password, CredentialSource::Cli));
    }

    // 2. Non-empty API token from environment variable (unless CLI explicitly specified
    //    a password or a non-`__token__` username).
    if !cli_password
        && (!cli_username || effective_username.as_deref() == Some("__token__"))
        && let Some(token) = env_var("MATURIN_PYPI_TOKEN").filter(|token| !token.is_empty())
    {
        return Ok(("__token__".to_string(), token, CredentialSource::EnvToken));
    }

    // 3. `MATURIN_USERNAME` + `MATURIN_PASSWORD` (both non-empty) take precedence over OIDC/.pypirc
    if let (Some(username), Some(password)) =
        (effective_username.clone(), effective_password.clone())
    {
        return Ok((username, password, CredentialSource::Cli));
    }

    // 4. Try to get a token via OIDC exchange (only when no explicit password or
    //    non-`__token__` username was set; leftover `MATURIN_USERNAME=__token__` or
    //    empty `MATURIN_PASSWORD=""` in CI must not block Trusted Publishing).
    if !cli_username
        && !cli_password
        && effective_password.is_none()
        && effective_username
            .as_deref()
            .is_none_or(|u| u == "__token__")
    {
        match resolve_pypi_token_via_oidc(registry_url) {
            Ok(Some(token)) => {
                eprintln!("🔐 Using trusted publisher for upload");
                return Ok(("__token__".to_string(), token, CredentialSource::Oidc));
            }
            Ok(None) => {}
            Err(e) => eprintln!("⚠️ Warning: Failed to resolve PyPI token via OIDC: {e}"),
        }
    }

    // 5. .pypirc config file (when no username/password was set via CLI or non-empty env)
    if effective_username.is_none()
        && effective_password.is_none()
        && let Some((username, password)) =
            registry_name.and_then(|name| load_pypi_cred_from_config(config, name))
    {
        eprintln!("🔐 Using credential in pypirc for upload");
        return Ok((username, password, CredentialSource::PyPiRc));
    }

    // 6. Resolve username (CLI or prompt)
    let username = match effective_username {
        Some(username) => username,
        None => {
            if opt.non_interactive {
                bail!("Credentials not found and non-interactive mode is enabled");
            }
            get_username()?
        }
    };

    // 7. Resolve password (CLI -> keyring -> interactive prompt)
    if let Some(password) = effective_password {
        return Ok((username, password, CredentialSource::Cli));
    }

    #[cfg(feature = "keyring")]
    if let Some(password) = get_password_from_keyring(registry_url, &username) {
        return Ok((username, password, CredentialSource::Keyring));
    }

    if opt.non_interactive {
        bail!("Credentials not found and non-interactive mode is enabled");
    }

    let password = prompt_password()?;
    Ok((username, password, CredentialSource::Prompt))
}

#[derive(Debug, Deserialize)]
struct OidcAudienceResponse {
    audience: String,
}

#[derive(Debug, Deserialize)]
struct OidcTokenResponse {
    value: String,
}

#[derive(Debug, Deserialize)]
struct MintTokenResponse {
    token: String,
}

/// Build an OIDC endpoint URL relative to the registry's base path, preserving
/// any path prefix on self-hosted registries (e.g. `/pypi/legacy/` -> `/pypi/_/oidc/...`).
fn build_oidc_endpoint(registry_url: &url::Url, oidc_subpath: &str) -> url::Url {
    let mut endpoint = registry_url.clone();
    endpoint.set_query(None);
    endpoint.set_fragment(None);
    let path = endpoint.path().trim_end_matches('/');
    let base_path = path.strip_suffix("/legacy").unwrap_or(path);
    let joined = if base_path.is_empty() {
        format!("/{oidc_subpath}")
    } else {
        format!("{base_path}/{oidc_subpath}")
    };
    endpoint.set_path(&joined);
    endpoint
}

/// Trusted Publisher support for GitHub Actions
fn resolve_pypi_token_via_oidc(registry_url: &str) -> Result<Option<String>> {
    if env::var_os("GITHUB_ACTIONS").is_none() {
        return Ok(None);
    }
    if let (Ok(req_token), Ok(req_url)) = (
        env::var("ACTIONS_ID_TOKEN_REQUEST_TOKEN"),
        env::var("ACTIONS_ID_TOKEN_REQUEST_URL"),
    ) {
        return resolve_pypi_token_via_oidc_with(registry_url, &req_token, &req_url);
    }
    Ok(None)
}

fn resolve_pypi_token_via_oidc_with(
    registry_url: &str,
    req_token: &str,
    req_url: &str,
) -> Result<Option<String>> {
    let registry_url = url::Url::parse(registry_url)?;
    let audience_url = build_oidc_endpoint(&registry_url, "_/oidc/audience");
    debug!("Requesting OIDC audience from {}", audience_url);

    // `http_status_as_error(false)` lets us inspect non-2xx statuses explicitly
    // and fall back cleanly on 404 for registries that don't support OIDC.
    let agent = http_agent(Some(Duration::from_secs(30)))?;

    let mut audience_res = agent.get(audience_url.as_str()).call()?;
    let audience_status = audience_res.status();
    if audience_status == 404 {
        // OIDC is not enabled/supported on this registry
        return Ok(None);
    }
    if !audience_status.is_success() {
        let body = audience_res.body_mut().read_to_string().unwrap_or_default();
        bail!(
            "OIDC audience request to {audience_url} failed with status {audience_status}: {body}"
        );
    }
    let audience = audience_res
        .body_mut()
        .read_json::<OidcAudienceResponse>()
        .context("Failed to parse OIDC audience response")?
        .audience;

    debug!("Requesting OIDC token for {} from {}", audience, req_url);
    let mut token_res = agent
        .get(req_url)
        .query("audience", &audience)
        .header("Authorization", &format!("bearer {req_token}"))
        .call()?;
    let token_status = token_res.status();
    if !token_status.is_success() {
        let body = token_res.body_mut().read_to_string().unwrap_or_default();
        bail!("GitHub OIDC token request failed with status {token_status}: {body}");
    }
    let oidc_token = token_res
        .body_mut()
        .read_json::<OidcTokenResponse>()
        .context("Failed to parse GitHub OIDC token response")?
        .value;

    let mint_token_url = build_oidc_endpoint(&registry_url, "_/oidc/github/mint-token");
    debug!("Requesting API token from {}", mint_token_url);
    let mut mint_token_req = HashMap::new();
    mint_token_req.insert("token", oidc_token);
    let mut mint_res = agent
        .post(mint_token_url.as_str())
        .send_json(mint_token_req)?;
    let mint_status = mint_res.status();
    if !mint_status.is_success() {
        let body = mint_res.body_mut().read_to_string().unwrap_or_default();
        bail!("OIDC token minting at {mint_token_url} failed with status {mint_status}: {body}");
    }
    let mint_token_res = mint_res
        .body_mut()
        .read_json::<MintTokenResponse>()
        .context("Failed to parse OIDC mint-token response")?;
    Ok(Some(mint_token_res.token))
}

fn resolve_registry<'a>(opt: &'a PublishOpt, pypirc: &Ini) -> Result<(Option<&'a str>, String)> {
    if let Some(repository_url) = opt.repository_url.as_deref() {
        // to normalize URLs by removing trailing slashes
        Ok(match repository_url.trim_end_matches('/') {
            PublishOpt::DEFAULT_REPOSITORY_URL => (
                Some("pypi"),
                // Add trailing slash back
                format!("{}/", PublishOpt::DEFAULT_REPOSITORY_URL),
            ),
            PublishOpt::TEST_REPOSITORY_URL => (
                Some("testpypi"),
                // Add trailing slash back
                format!("{}/", PublishOpt::TEST_REPOSITORY_URL),
            ),
            _ => (None, repository_url.to_string()),
        })
    } else if let Some(url) = pypirc.get(&opt.repository, "repository") {
        Ok((Some(opt.repository.as_str()), url))
    } else if opt.repository == "pypi" {
        Ok((
            Some("pypi"),
            // Add trailing slash back
            format!("{}/", PublishOpt::DEFAULT_REPOSITORY_URL),
        ))
    } else if opt.repository == "testpypi" {
        Ok((
            Some("testpypi"),
            // Add trailing slash back
            format!("{}/", PublishOpt::TEST_REPOSITORY_URL),
        ))
    } else {
        bail!(
            "Failed to get registry {} in .pypirc. \
                Note: Your index didn't start with http:// or https://, \
                which is required for non-pypirc indices.",
            opt.repository
        );
    }
}

/// Asks for username and password for a registry account where missing.
fn complete_registry(opt: &PublishOpt) -> Result<(Registry, CredentialSource)> {
    // load creds from pypirc if found
    let pypirc = load_pypirc();
    let (registry_name, registry_url) = resolve_registry(opt, &pypirc)?;
    let (username, password, source) =
        resolve_pypi_cred(opt, &pypirc, registry_name, &registry_url)?;
    let registry = Registry::new(username, password, registry_url);

    Ok((registry, source))
}

#[cfg(any(feature = "native-tls", feature = "rustls"))]
fn tls_ca_bundle() -> Option<OsString> {
    env::var_os("MATURIN_CA_BUNDLE")
        .or_else(|| env::var_os("REQUESTS_CA_BUNDLE"))
        .or_else(|| env::var_os("CURL_CA_BUNDLE"))
}

// Prefer rustls if both native-tls and rustls features are enabled
/// Load certificates from a CA bundle file
#[cfg(any(feature = "native-tls", feature = "rustls"))]
fn load_ca_certs(
    ca_bundle: impl AsRef<std::path::Path>,
) -> Result<Vec<ureq::tls::Certificate<'static>>, UploadError> {
    use rustls_pki_types::pem::PemObject;

    let certs = rustls_pki_types::CertificateDer::pem_file_iter(ca_bundle)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    Ok(certs
        .into_iter()
        .map(|cert| {
            let owned = cert.into_owned();
            ureq::tls::Certificate::from_der(owned.as_ref()).to_owned()
        })
        .collect())
}

#[cfg(any(feature = "native-tls", feature = "rustls"))]
fn tls_config() -> Result<ureq::tls::TlsConfig, UploadError> {
    let ca_bundle = tls_ca_bundle().map(PathBuf::from);
    tls_config_with_ca_bundle(ca_bundle.as_deref())
}

#[cfg(any(feature = "native-tls", feature = "rustls"))]
fn tls_config_with_ca_bundle(
    ca_bundle: Option<&Path>,
) -> Result<ureq::tls::TlsConfig, UploadError> {
    let mut builder = ureq::tls::TlsConfig::builder();

    #[cfg(all(feature = "native-tls", not(feature = "rustls")))]
    {
        builder = builder
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier);
    }

    if let Some(ca_bundle) = ca_bundle {
        let certs = load_ca_certs(ca_bundle)?;
        builder = builder.root_certs(ureq::tls::RootCerts::new_with_certs(&certs));
    }

    Ok(builder.build())
}

fn http_agent(timeout: Option<Duration>) -> Result<ureq::Agent, UploadError> {
    #[cfg_attr(
        not(any(feature = "rustls", feature = "native-tls")),
        allow(unused_mut)
    )]
    let mut builder = ureq::Agent::config_builder()
        .proxy(ureq::Proxy::try_from_env())
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_global(timeout);

    #[cfg(all(feature = "native-tls", not(feature = "rustls")))]
    {
        builder = builder.tls_config(tls_config()?);
    }

    #[cfg(feature = "rustls")]
    {
        if tls_ca_bundle().is_some() {
            builder = builder.tls_config(tls_config()?);
        }
    }

    Ok(builder.build().into())
}

/// HTTP agent for file uploads.
///
/// Only the connect timeout applies: a global timeout would also cover sending the
/// request body, so large wheels on slow links would be cut off mid-upload.
fn upload_agent() -> Result<ureq::Agent, UploadError> {
    http_agent(None)
}

/// Uploads a single wheel to the registry
pub fn upload(registry: &Registry, wheel_path: &Path) -> Result<(), UploadError> {
    let agent = upload_agent()?;
    upload_with_agent(&agent, registry, wheel_path)
}

fn build_upload_metadata(
    dist: &python_pkginfo::Distribution,
    hash_hex: String,
) -> Vec<(&'static str, String)> {
    let metadata = dist.metadata();

    let mut api_metadata = vec![
        (":action", "file_upload".to_string()),
        ("sha256_digest", hash_hex),
        ("protocol_version", "1".to_string()),
        ("metadata_version", metadata.metadata_version.clone()),
        ("name", normalize_pep503_name(&metadata.name)),
        ("version", metadata.version.clone()),
        ("pyversion", dist.python_version().to_string()),
        ("filetype", dist.r#type().to_string()),
    ];

    let mut add_option = |name, value: &Option<String>| {
        if let Some(some) = value.clone() {
            api_metadata.push((name, some));
        }
    };

    // https://github.com/pypa/warehouse/blob/75061540e6ab5aae3f8758b569e926b6355abea8/warehouse/forklift/legacy.py#L424
    add_option("summary", &metadata.summary);
    add_option("description", &metadata.description);
    add_option(
        "description_content_type",
        &metadata.description_content_type,
    );
    add_option("author", &metadata.author);
    add_option("author_email", &metadata.author_email);
    add_option("maintainer", &metadata.maintainer);
    add_option("maintainer_email", &metadata.maintainer_email);
    add_option("license", &metadata.license);
    add_option("keywords", &metadata.keywords);
    add_option("home_page", &metadata.home_page);
    add_option("download_url", &metadata.download_url);
    add_option("requires_python", &metadata.requires_python);

    if metadata.requires_python.is_none() {
        // GitLab PyPI repository API implementation requires this metadata field
        // and twine always includes it in the request, even when it's empty.
        api_metadata.push(("requires_python", "".to_string()));
    }

    let mut add_vec = |name, values: &[String]| {
        for i in values {
            api_metadata.push((name, i.clone()));
        }
    };

    add_vec("classifiers", &metadata.classifiers);
    add_vec("platform", &metadata.platforms);
    add_vec("requires_dist", &metadata.requires_dist);
    add_vec("provides_dist", &metadata.provides_dist);
    add_vec("obsoletes_dist", &metadata.obsoletes_dist);
    add_vec("requires_external", &metadata.requires_external);
    add_vec("project_urls", &metadata.project_urls);

    api_metadata
}

fn upload_with_agent(
    agent: &ureq::Agent,
    registry: &Registry,
    wheel_path: &Path,
) -> Result<(), UploadError> {
    let hash_hex = hash_file(wheel_path)?;

    let dist = python_pkginfo::Distribution::new(wheel_path)
        .map_err(|err| UploadError::PkgInfoError(wheel_path.to_owned(), err))?;
    let api_metadata = build_upload_metadata(&dist, hash_hex);

    let wheel_name = wheel_path
        .file_name()
        .ok_or_else(|| {
            UploadError::IoError(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Wheel path has no file name: {}", wheel_path.display()),
            ))
        })?
        .to_string_lossy();

    let mut form = ureq::unversioned::multipart::Form::new();
    for (key, value) in &api_metadata {
        form = form.text(key, value.as_str());
    }

    form = form.part(
        "content",
        ureq::unversioned::multipart::Part::file(wheel_path)?.file_name(&wheel_name),
    );

    let encoded = STANDARD.encode(format!("{}:{}", registry.username, registry.password));

    let mut response = agent
        .post(registry.url.as_str())
        .header(
            "User-Agent",
            &format!("{}/{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        )
        .header("Authorization", &format!("Basic {encoded}"))
        .send(form)?;

    let status = response.status();
    if status.is_success() {
        return Ok(());
    }

    let err_text = response.body_mut().read_to_string().unwrap_or_else(|e| {
        format!(
            "The registry should return some text, \
            even in case of an error, but didn't ({e})"
        )
    });
    debug!("Upload error response: {}", err_text);

    handle_upload_error(status.as_u16(), err_text)
}

/// Classify upload error based on status code and response text
fn handle_upload_error(status_code: u16, err_text: String) -> Result<(), UploadError> {
    // Detect FileExistsError the way twine does
    // https://github.com/pypa/twine/blob/87846e5777b380d4704704a69e1f9a7a1231451c/twine/commands/upload.py#L30
    match status_code {
        403 => {
            if err_text.contains("overwrite artifact") {
                // Artifactory (https://jfrog.com/artifactory/)
                Err(UploadError::FileExistsError(err_text))
            } else {
                Err(UploadError::AuthenticationError(err_text))
            }
        }
        409 => {
            // conflict, pypiserver (https://pypi.org/project/pypiserver)
            Err(UploadError::FileExistsError(err_text))
        }
        400 if is_file_exists_error(&err_text) => Err(UploadError::FileExistsError(err_text)),
        _ => Err(UploadError::StatusCodeError(
            status_code.to_string(),
            err_text,
        )),
    }
}

/// Check if error text indicates file already exists
fn is_file_exists_error(err_text: &str) -> bool {
    err_text.contains("already exists")        // PyPI / TestPyPI
        || err_text.contains("updating asset") // Nexus Repository OSS
        || err_text.contains("already been taken") // GitLab Enterprise Edition
}

fn auth_error_summary(msg: &str) -> &str {
    static TITLE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"<title>(.+?)</title>").unwrap());
    TITLE_RE
        .captures(msg)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or("Username and/or password are wrong")
}

#[cfg(feature = "keyring")]
fn is_ignorable_keyring_error(err: &keyring_core::Error, ignore_no_entry: bool) -> bool {
    matches!(
        err,
        keyring_core::Error::NoStorageAccess(_)
            | keyring_core::Error::PlatformFailure(_)
            | keyring_core::Error::NoDefaultStore
    ) || (ignore_no_entry && matches!(err, keyring_core::Error::NoEntry))
}

/// Handles authentication and keyring integration for uploading packages
pub fn upload_ui(items: &[PathBuf], publish: &PublishOpt) -> Result<()> {
    let (registry, cred_source) = complete_registry(publish)?;
    let agent = upload_agent()?;

    eprintln!("🚀 Uploading {} packages", items.len());

    for i in items {
        let upload_result = upload_with_agent(&agent, &registry, i);

        match upload_result {
            Ok(()) => (),
            Err(UploadError::AuthenticationError(msg)) => {
                eprintln!("⛔ {}", auth_error_summary(&msg));

                #[cfg(feature = "keyring")]
                if cred_source == CredentialSource::Keyring {
                    // Only delete from keyring if the failing credential came from the keyring
                    let service = keyring_service(&registry.url);
                    match keyring_entry(&service, &registry.username)
                        .and_then(|keyring| keyring.delete_credential())
                    {
                        Ok(()) => {
                            eprintln!("🔑 Removed wrong password from keyring")
                        }
                        Err(ref err) if is_ignorable_keyring_error(err, true) => {}
                        Err(err) => {
                            eprintln!("⚠️ Warning: Failed to remove password from keyring: {err}")
                        }
                    }
                }

                bail!("Username and/or password are possibly wrong");
            }
            Err(err) => {
                let filename = i.file_name().unwrap_or(i.as_os_str());
                if let UploadError::FileExistsError(_) = err
                    && publish.skip_existing
                {
                    eprintln!("⚠️ Note: Skipping {filename:?} because it appears to already exist");
                    continue;
                }
                let filesize = fs::metadata(i)
                    .map(|x| ByteSize(x.len()).to_string())
                    .unwrap_or_else(|e| format!("Failed to get the filesize of {i:?}: {e}"));
                return Err(err).context(format!("💥 Failed to upload {filename:?} ({filesize})"));
            }
        }
    }

    eprintln!("✨ Packages uploaded successfully");

    #[cfg(feature = "keyring")]
    if cred_source == CredentialSource::Prompt {
        // Only persist interactively entered credentials, scoped to the registry URL
        let service = keyring_service(&registry.url);
        match keyring_entry(&service, &registry.username)
            .and_then(|keyring| keyring.set_password(&registry.password))
        {
            Ok(()) => {}
            Err(ref err) if is_ignorable_keyring_error(err, false) => {}
            Err(err) => {
                eprintln!("⚠️ Warning: Failed to store the password in the keyring: {err:?}");
            }
        }
    }

    #[cfg(not(feature = "keyring"))]
    let _ = cred_source;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_debug_redacts_password() {
        let reg = Registry::new(
            "__token__".to_string(),
            "pypi-super-secret-token".to_string(),
            "https://upload.pypi.org/legacy/".to_string(),
        );
        let formatted = format!("{reg:?}");
        assert!(!formatted.contains("pypi-super-secret-token"));
        assert!(formatted.contains("[REDACTED]"));
        assert!(formatted.contains("__token__"));
    }

    #[test]
    fn keyring_service_is_scoped_by_registry_url() {
        let pypi = keyring_service("https://upload.pypi.org/legacy/");
        let testpypi = keyring_service("https://test.pypi.org/legacy/");
        let custom = keyring_service("https://pypi.internal.example/simple/");
        assert_ne!(pypi, testpypi);
        assert_ne!(pypi, custom);
        assert_eq!(pypi, keyring_service("https://upload.pypi.org/legacy"));
    }

    #[test]
    fn build_oidc_endpoint_preserves_custom_base_path() {
        let pypi = url::Url::parse("https://upload.pypi.org/legacy/").unwrap();
        assert_eq!(
            build_oidc_endpoint(&pypi, "_/oidc/audience").as_str(),
            "https://upload.pypi.org/_/oidc/audience"
        );
        let custom = url::Url::parse("https://corp.example.com/pypi/legacy/").unwrap();
        assert_eq!(
            build_oidc_endpoint(&custom, "_/oidc/github/mint-token").as_str(),
            "https://corp.example.com/pypi/_/oidc/github/mint-token"
        );
    }

    #[test]
    fn cli_credentials_take_precedence_over_pypirc() {
        let mut ini = Ini::new();
        ini.read("[pypi]\nusername = rc_user\npassword = rc_pass\n".to_string())
            .unwrap();
        let opt = PublishOpt {
            repository: "pypi".to_string(),
            repository_url: None,
            username: Some("cli_user".to_string()),
            password: Some("cli_pass".to_string()),
            skip_existing: false,
            non_interactive: true,
            username_from_cli: true,
            password_from_cli: true,
        };
        let (user, pass, source) = resolve_pypi_cred_with_env(
            &opt,
            &ini,
            Some("pypi"),
            "https://upload.pypi.org/legacy/",
            |_| None,
        )
        .unwrap();
        assert_eq!(user, "cli_user");
        assert_eq!(pass, "cli_pass");
        assert_eq!(source, CredentialSource::Cli);
    }

    fn opt_with_credentials(
        username: &str,
        password: &str,
        username_from_cli: bool,
        password_from_cli: bool,
    ) -> PublishOpt {
        PublishOpt {
            repository: "pypi".to_string(),
            repository_url: None,
            username: Some(username.to_string()),
            password: Some(password.to_string()),
            skip_existing: false,
            non_interactive: true,
            username_from_cli,
            password_from_cli,
        }
    }

    fn resolve_with_env(
        opt: &PublishOpt,
        env: &[(&str, &str)],
    ) -> (String, String, CredentialSource) {
        resolve_pypi_cred_with_env(
            opt,
            &Ini::new(),
            Some("pypi"),
            "https://upload.pypi.org/legacy/",
            |key| {
                env.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            },
        )
        .unwrap()
    }

    #[test]
    fn command_line_credentials_take_precedence_over_env_token() {
        let opt = opt_with_credentials("cli_user", "cli_pass", true, true);
        let (user, pass, source) = resolve_with_env(&opt, &[("MATURIN_PYPI_TOKEN", "pypi-env")]);
        assert_eq!((user.as_str(), pass.as_str()), ("cli_user", "cli_pass"));
        assert_eq!(source, CredentialSource::Cli);
    }

    #[test]
    fn command_line_credentials_win_even_when_equal_to_env_credentials() {
        use clap::Parser as _;

        #[derive(clap::Parser)]
        struct FlattenedUpload {
            #[command(flatten)]
            publish: PublishOpt,
        }

        let parsed = FlattenedUpload::try_parse_from([
            "upload",
            "-u",
            "same_user",
            "-p",
            "same_pass",
            "--non-interactive",
        ])
        .unwrap();
        let opt = parsed.publish;
        assert!(opt.username_from_cli);
        assert!(opt.password_from_cli);
        let env = [
            ("MATURIN_USERNAME", "same_user"),
            ("MATURIN_PASSWORD", "same_pass"),
            ("MATURIN_PYPI_TOKEN", "stale-env-token"),
        ];
        let (user, pass, source) = resolve_with_env(&opt, &env);
        assert_eq!((user.as_str(), pass.as_str()), ("same_user", "same_pass"));
        assert_eq!(source, CredentialSource::Cli);
    }

    #[test]
    fn env_token_takes_precedence_over_env_credentials() {
        let opt = opt_with_credentials("env_user", "env_pass", false, false);
        let env = [
            ("MATURIN_USERNAME", "env_user"),
            ("MATURIN_PASSWORD", "env_pass"),
            ("MATURIN_PYPI_TOKEN", "pypi-env"),
        ];
        let (user, pass, source) = resolve_with_env(&opt, &env);
        assert_eq!((user.as_str(), pass.as_str()), ("__token__", "pypi-env"));
        assert_eq!(source, CredentialSource::EnvToken);
    }

    #[test]
    fn empty_env_token_is_ignored() {
        let opt = opt_with_credentials("env_user", "env_pass", false, false);
        let env = [
            ("MATURIN_USERNAME", "env_user"),
            ("MATURIN_PASSWORD", "env_pass"),
            ("MATURIN_PYPI_TOKEN", ""),
        ];
        let (user, _, source) = resolve_with_env(&opt, &env);
        assert_eq!(user, "env_user");
        assert_eq!(source, CredentialSource::Cli);
    }

    #[test]
    fn cli_password_overrides_env_token_even_when_username_from_env() {
        let opt = opt_with_credentials("__token__", "cli-new-token", false, true);
        let env = [
            ("MATURIN_USERNAME", "__token__"),
            ("MATURIN_PYPI_TOKEN", "old-env-token"),
        ];
        let (user, pass, source) = resolve_with_env(&opt, &env);
        assert_eq!(
            (user.as_str(), pass.as_str()),
            ("__token__", "cli-new-token")
        );
        assert_eq!(source, CredentialSource::Cli);
    }

    #[test]
    fn cli_token_username_flag_still_uses_env_token() {
        let opt = PublishOpt {
            repository: "pypi".to_string(),
            repository_url: None,
            username: Some("__token__".to_string()),
            password: None,
            skip_existing: false,
            non_interactive: true,
            username_from_cli: true,
            password_from_cli: false,
        };
        let (user, pass, source) = resolve_with_env(&opt, &[("MATURIN_PYPI_TOKEN", "pypi-env")]);
        assert_eq!((user.as_str(), pass.as_str()), ("__token__", "pypi-env"));
        assert_eq!(source, CredentialSource::EnvToken);
    }

    #[test]
    fn empty_env_password_is_not_used_as_credentials() {
        let opt = opt_with_credentials("__token__", "", false, false);
        let env = [("MATURIN_USERNAME", "__token__"), ("MATURIN_PASSWORD", "")];
        let err = resolve_pypi_cred_with_env(
            &opt,
            &Ini::new(),
            Some("pypi"),
            "https://upload.pypi.org/legacy/",
            |key| {
                env.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("non-interactive"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn publish_opt_debug_redacts_password() {
        let opt = opt_with_credentials("alice", "top-secret-password", true, true);
        let debug_str = format!("{opt:?}");
        assert!(!debug_str.contains("top-secret-password"));
        assert!(debug_str.contains("[REDACTED]"));
    }

    #[test]
    fn resolve_registry_normalizes_trailing_slash_and_reads_pypirc() {
        let mut pypirc = Ini::new();
        pypirc
            .read("[custom]\nrepository = https://custom.example/simple/\n".to_string())
            .unwrap();

        let make_opt = |repository: &str, repository_url: Option<&str>| PublishOpt {
            repository: repository.to_string(),
            repository_url: repository_url.map(String::from),
            username: None,
            password: None,
            skip_existing: false,
            non_interactive: true,
            username_from_cli: false,
            password_from_cli: false,
        };

        assert_eq!(
            resolve_registry(&make_opt("pypi", None), &pypirc).unwrap(),
            (Some("pypi"), "https://upload.pypi.org/legacy/".to_string())
        );
        assert_eq!(
            resolve_registry(&make_opt("testpypi", None), &pypirc).unwrap(),
            (
                Some("testpypi"),
                "https://test.pypi.org/legacy/".to_string()
            )
        );
        for url in [
            "https://upload.pypi.org/legacy",
            "https://upload.pypi.org/legacy/",
        ] {
            assert_eq!(
                resolve_registry(&make_opt("pypi", Some(url)), &pypirc).unwrap(),
                (Some("pypi"), "https://upload.pypi.org/legacy/".to_string())
            );
        }
        for url in [
            "https://test.pypi.org/legacy",
            "https://test.pypi.org/legacy/",
        ] {
            assert_eq!(
                resolve_registry(&make_opt("pypi", Some(url)), &pypirc).unwrap(),
                (
                    Some("testpypi"),
                    "https://test.pypi.org/legacy/".to_string()
                )
            );
        }
        assert_eq!(
            resolve_registry(
                &make_opt("pypi", Some("https://private.example/simple")),
                &pypirc
            )
            .unwrap(),
            (None, "https://private.example/simple".to_string())
        );
        assert_eq!(
            resolve_registry(&make_opt("custom", None), &pypirc).unwrap(),
            (Some("custom"), "https://custom.example/simple/".to_string())
        );
        let err = resolve_registry(&make_opt("unknown-repo", None), &pypirc).unwrap_err();
        assert!(
            err.to_string()
                .contains("Failed to get registry unknown-repo in .pypirc"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn resolve_pypi_cred_loads_from_pypirc_by_repository_name() {
        let mut ini = Ini::new();
        ini.read(
            "[myrepo]\nusername = rc_user\npassword = rc_pass\n\
             [other]\nusername = wrong\npassword = wrong\n"
                .to_string(),
        )
        .unwrap();
        let opt = PublishOpt {
            repository: "myrepo".to_string(),
            repository_url: None,
            username: None,
            password: None,
            skip_existing: false,
            non_interactive: true,
            username_from_cli: false,
            password_from_cli: false,
        };
        let (user, pass, source) = resolve_pypi_cred_with_env(
            &opt,
            &ini,
            Some("myrepo"),
            "https://custom.example/simple/",
            |_| None,
        )
        .unwrap();
        assert_eq!((user.as_str(), pass.as_str()), ("rc_user", "rc_pass"));
        assert_eq!(source, CredentialSource::PyPiRc);
    }

    fn write_synthetic_wheel(
        dir: &Path,
        filename: &str,
        dist_info: &str,
        metadata: &str,
    ) -> PathBuf {
        use std::io::Write as _;

        let path = dir.join(filename);
        let file = fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file(format!("{dist_info}/METADATA"), options)
            .unwrap();
        zip.write_all(metadata.as_bytes()).unwrap();
        zip.finish().unwrap();
        path
    }

    #[test]
    fn build_upload_metadata_emits_single_summary_and_gitlab_requires_python() {
        let tmp = tempfile::tempdir().unwrap();

        let wheel_no_req_py = write_synthetic_wheel(
            tmp.path(),
            "my_cool_pkg-0.1.0-py3-none-any.whl",
            "my_cool_pkg-0.1.0.dist-info",
            "Metadata-Version: 2.1\n\
             Name: My.Cool__Pkg\n\
             Version: 0.1.0\n\
             Summary: A summary\n\
             Classifier: Programming Language :: Rust\n",
        );
        let dist = python_pkginfo::Distribution::new(&wheel_no_req_py).unwrap();
        let fields = build_upload_metadata(&dist, "deadbeef".to_string());

        assert_eq!(
            fields
                .iter()
                .filter(|(k, v)| *k == "summary" && v == "A summary")
                .count(),
            1
        );
        assert_eq!(
            fields
                .iter()
                .filter(|(k, v)| *k == "requires_python" && v.is_empty())
                .count(),
            1
        );
        assert!(fields.contains(&("name", "my-cool-pkg".to_string())));
        assert!(fields.contains(&("classifiers", "Programming Language :: Rust".to_string())));

        let wheel_with_req_py = write_synthetic_wheel(
            tmp.path(),
            "my_cool_pkg-0.2.0-py3-none-any.whl",
            "my_cool_pkg-0.2.0.dist-info",
            "Metadata-Version: 2.1\n\
             Name: my-cool-pkg\n\
             Version: 0.2.0\n\
             Requires-Python: >=3.10\n",
        );
        let dist = python_pkginfo::Distribution::new(&wheel_with_req_py).unwrap();
        let fields = build_upload_metadata(&dist, "cafebabe".to_string());
        let req_py: Vec<&str> = fields
            .iter()
            .filter(|(k, _)| *k == "requires_python")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(req_py, [">=3.10"]);
    }

    #[test]
    fn resolve_pypi_token_via_oidc_handles_404_and_surfaces_500() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let spawn_once = |response: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                stream.write_all(response.as_bytes()).unwrap();
                req
            });
            (addr, handle)
        };

        let (addr_404, handle_404) =
            spawn_once("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let result = resolve_pypi_token_via_oidc_with(
            &format!("http://{addr_404}/legacy/"),
            "tok",
            "http://127.0.0.1:1/unused",
        )
        .unwrap();
        assert_eq!(result, None);
        let req = handle_404.join().unwrap();
        assert!(req.starts_with("GET /_/oidc/audience HTTP/"), "req: {req}");

        let (addr_500, handle_500) = spawn_once(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom",
        );
        let err = resolve_pypi_token_via_oidc_with(
            &format!("http://{addr_500}/legacy/"),
            "tok",
            "http://127.0.0.1:1/unused",
        )
        .unwrap_err();
        let _ = handle_500.join().unwrap();
        assert!(
            err.to_string().contains("500") && err.to_string().contains("boom"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn handle_upload_error_and_auth_error_summary() {
        match handle_upload_error(403, "<title>403 Invalid API token</title>".to_string()) {
            Err(UploadError::AuthenticationError(body)) => {
                assert_eq!(body, "<title>403 Invalid API token</title>");
            }
            other => panic!("expected AuthenticationError, got {other:?}"),
        }
        assert!(matches!(
            handle_upload_error(403, "Cannot overwrite artifact".to_string()),
            Err(UploadError::FileExistsError(_))
        ));
        assert!(matches!(
            handle_upload_error(409, "conflict".to_string()),
            Err(UploadError::FileExistsError(_))
        ));
        assert!(matches!(
            handle_upload_error(400, "File already exists".to_string()),
            Err(UploadError::FileExistsError(_))
        ));

        assert_eq!(
            auth_error_summary("<html><title>403 Invalid API token</title></html>"),
            "403 Invalid API token"
        );
        assert_eq!(
            auth_error_summary("plain forbidden body"),
            "Username and/or password are wrong"
        );
    }

    #[cfg(all(feature = "native-tls", not(feature = "rustls")))]
    #[test]
    fn native_tls_uses_platform_verifier_root_certs() {
        let cfg = tls_config_with_ca_bundle(None).unwrap();
        assert_eq!(cfg.provider(), ureq::tls::TlsProvider::NativeTls);
        assert!(matches!(
            cfg.root_certs(),
            ureq::tls::RootCerts::PlatformVerifier
        ));
    }

    #[cfg(feature = "keyring")]
    #[test]
    fn is_ignorable_keyring_error_ignores_platform_failure() {
        let platform_err =
            keyring_core::Error::PlatformFailure(Box::new(io::Error::other("no secret service")));
        let storage_err =
            keyring_core::Error::NoStorageAccess(Box::new(io::Error::other("locked keychain")));
        assert!(is_ignorable_keyring_error(&platform_err, true));
        assert!(is_ignorable_keyring_error(&platform_err, false));
        assert!(is_ignorable_keyring_error(&storage_err, true));
        assert!(is_ignorable_keyring_error(&storage_err, false));
        assert!(is_ignorable_keyring_error(
            &keyring_core::Error::NoDefaultStore,
            true
        ));
        assert!(is_ignorable_keyring_error(
            &keyring_core::Error::NoDefaultStore,
            false
        ));
        assert!(is_ignorable_keyring_error(
            &keyring_core::Error::NoEntry,
            true
        ));
        assert!(!is_ignorable_keyring_error(
            &keyring_core::Error::NoEntry,
            false
        ));
        assert!(!is_ignorable_keyring_error(
            &keyring_core::Error::TooLong("pw".to_string(), 10),
            true
        ));
    }

    #[cfg(all(
        feature = "keyring",
        any(target_os = "macos", target_os = "windows", target_os = "linux")
    ))]
    #[test]
    fn keyring_entry_creates_specifier_on_supported_platforms() {
        let service = keyring_service(PublishOpt::DEFAULT_REPOSITORY_URL);
        match keyring_entry(&service, "__token__") {
            Ok(entry) => assert_eq!(
                entry.get_specifiers(),
                Some((service, "__token__".to_string()))
            ),
            // Docker's default seccomp profile blocks `keyctl` on Linux, causing
            // `linux-keyutils-keyring-store` to return `NoStorageAccess`.
            Err(keyring_core::Error::NoStorageAccess(_)) if cfg!(target_os = "linux") => {}
            Err(err) => panic!("unexpected keyring_entry error: {err:?}"),
        }
    }
}
