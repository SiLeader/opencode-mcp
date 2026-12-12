use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::Deserialize;

pub const OPENCODE_VERSION: &str = "2.5.0";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub opencode: OpenCode,
    pub isolation: Isolation,
    pub models: BTreeMap<String, Model>,
    pub projects: BTreeMap<String, Project>,
    pub verification_profiles: BTreeMap<String, VerificationProfile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub data_dir: PathBuf,
    #[serde(default = "one")]
    pub max_concurrent_tasks: u32,
    #[serde(default = "queue_size")]
    pub max_queued_tasks: u32,
    #[serde(default = "queue_wait")]
    pub max_queue_wait_secs: u64,
    #[serde(default = "result_size")]
    pub result_max_bytes: usize,
    #[serde(default = "artifact_size")]
    pub artifact_max_bytes: usize,
    #[serde(default = "retention_days")]
    pub retention_days: u32,
    #[serde(default = "shutdown_timeout")]
    pub shutdown_timeout_secs: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenCode {
    pub base_url: String,
    pub api_generation: String,
    pub expected_version: String,
    pub agent: String,
    pub credential_env: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Isolation {
    pub mode: String,
    pub adapter: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default = "one")]
    pub max_concurrent_tasks: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub root: PathBuf,
    #[serde(default)]
    pub description: String,
    pub default_model: String,
    pub verification_profile: String,
    #[serde(default = "one")]
    pub max_concurrent_tasks: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationProfile {
    pub steps: Vec<VerificationStep>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationStep {
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub timeout_secs: u64,
    pub required: bool,
}

const fn one() -> u32 {
    1
}
const fn queue_size() -> u32 {
    32
}
const fn queue_wait() -> u64 {
    3600
}
const fn result_size() -> usize {
    16_384
}
const fn artifact_size() -> usize {
    4_194_304
}
const fn retention_days() -> u32 {
    7
}
const fn shutdown_timeout() -> u64 {
    30
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_env(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(|ch: char| ch.is_ascii_digit())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn private(path: &Path, directory: bool) -> Result<()> {
    let metadata = path
        .symlink_metadata()
        .context("cannot inspect private path")?;
    ensure!(
        if directory {
            metadata.is_dir()
        } else {
            metadata.is_file()
        },
        "private path has an unexpected type",
    );
    ensure!(
        metadata.uid() == rustix::process::geteuid().as_raw(),
        "private path has the wrong owner"
    );
    ensure!(
        metadata.mode() & 0o077 == 0,
        "private path is accessible to other users"
    );
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        ensure!(
            std::env::var_os("LOCAL_DELEGATION_WORKER").is_none(),
            "delegation workers cannot start this service"
        );
        private(path, false)?;
        let input = fs::read_to_string(path).context("cannot read configuration")?;
        // A parser report may contain the configuration's raw text.
        let mut config: Self = toml::from_str(&input)
            .map_err(|_| anyhow::anyhow!("invalid configuration syntax or fields"))?;
        config.validate()?;
        for project in config.projects.values_mut() {
            project.root = project
                .root
                .canonicalize()
                .context("cannot resolve project root")?;
            ensure!(project.root.is_dir(), "project root must be a directory");
        }
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.server.data_dir.is_absolute(),
            "data directory must be absolute"
        );
        ensure!(
            (1..=32).contains(&self.server.max_concurrent_tasks),
            "invalid concurrency limit"
        );
        ensure!(self.server.retention_days > 0, "invalid artifact retention");
        ensure!(
            (30..=300).contains(&self.server.shutdown_timeout_secs),
            "invalid shutdown timeout"
        );
        ensure!(
            (1..=32).contains(&self.server.max_queued_tasks),
            "invalid queue limit"
        );
        ensure!(self.server.max_queue_wait_secs > 0, "invalid queue wait");
        ensure!(
            (1024..=16_384).contains(&self.server.result_max_bytes),
            "invalid result limit"
        );
        ensure!(
            (1024..=4_194_304).contains(&self.server.artifact_max_bytes),
            "invalid artifact limit"
        );
        ensure!(
            self.opencode.api_generation == "v2"
                && self.opencode.expected_version == OPENCODE_VERSION,
            "OpenCode 2.5.0 is required"
        );
        ensure!(
            valid_id(&self.opencode.agent) && valid_env(&self.opencode.credential_env),
            "invalid OpenCode settings"
        );
        let url = Url::parse(&self.opencode.base_url).context("invalid OpenCode origin")?;
        let loopback = url
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|address| address.is_loopback());
        ensure!(
            (url.scheme() == "https" || (url.scheme() == "http" && loopback))
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "OpenCode URL must be an HTTPS or loopback HTTP origin",
        );
        ensure!(
            self.isolation.mode == "managed_sandbox" && self.isolation.adapter.is_absolute(),
            "a managed sandbox adapter is required"
        );
        ensure!(
            !self.projects.is_empty() && !self.models.is_empty(),
            "projects and models must be registered"
        );
        for (name, model) in &self.models {
            ensure!(
                valid_id(name)
                    && valid_id(&model.provider_id)
                    && !model.model_id.is_empty()
                    && model.model_id.len() <= 256
                    && !model.model_id.chars().any(char::is_control)
                    && model.max_concurrent_tasks > 0,
                "invalid model configuration"
            );
        }
        for (name, project) in &self.projects {
            ensure!(
                valid_id(name)
                    && project.root.is_absolute()
                    && project.max_concurrent_tasks > 0
                    && self.models.contains_key(&project.default_model)
                    && self
                        .verification_profiles
                        .contains_key(&project.verification_profile),
                "invalid project configuration"
            );
        }
        for (name, profile) in &self.verification_profiles {
            ensure!(
                valid_id(name)
                    && !profile.steps.is_empty()
                    && profile.steps.iter().any(|step| step.required),
                "invalid verification profile"
            );
            for step in &profile.steps {
                ensure!(
                    valid_id(&step.name)
                        && !step.program.is_empty()
                        && !step.program.contains('\0')
                        && step.timeout_secs > 0,
                    "invalid verification step"
                );
            }
        }
        Ok(())
    }

    pub fn lock_data_directory(&self) -> Result<File> {
        let path = &self.server.data_dir;
        if !path.exists() {
            let mut builder = fs::DirBuilder::new();
            use std::os::unix::fs::DirBuilderExt;
            builder
                .mode(0o700)
                .create(path)
                .context("cannot create data directory")?;
        }
        private(path, true)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path.join("server.lock"))
            .context("cannot open exclusive server lock")?;
        lock.try_lock().context("data directory already in use")?;
        Ok(lock)
    }
}

impl VerificationStep {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_secret_environment_names_have_distinct_grammars() {
        assert!(valid_id("local-coder.v2"));
        assert!(!valid_id("org/coder"));
        assert!(valid_env("OPENCODE_SERVER_PASSWORD"));
        assert!(!valid_env("9_TOKEN"));
        assert!(!valid_env("a-b"));
    }
}
