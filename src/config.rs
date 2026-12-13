use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

const MAX_INSTANCES: u32 = 16;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub opencode: OpenCode,
    pub models: BTreeMap<String, Model>,
    pub projects: BTreeMap<String, Project>,
    #[serde(default)]
    pub verification_profiles: BTreeMap<String, VerificationProfile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    #[serde(default)]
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
    #[serde(default = "default_agent")]
    pub agent: String,
    /// Executable started by this server.
    #[serde(default = "default_binary")]
    pub binary: String,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::new(),
            max_concurrent_tasks: one(),
            max_queued_tasks: queue_size(),
            max_queue_wait_secs: queue_wait(),
            result_max_bytes: result_size(),
            artifact_max_bytes: artifact_size(),
            retention_days: retention_days(),
            shutdown_timeout_secs: shutdown_timeout(),
        }
    }
}

impl Default for OpenCode {
    fn default() -> Self {
        Self {
            agent: default_agent(),
            binary: default_binary(),
        }
    }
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
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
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

fn default_agent() -> String {
    "build".into()
}
fn default_binary() -> String {
    "opencode".into()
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

fn check_private_directory(path: &Path) -> Result<()> {
    let metadata = path
        .symlink_metadata()
        .context("cannot inspect data directory")?;
    ensure!(
        metadata.is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0,
        "data directory must be accessible only to the current user"
    );
    Ok(())
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        ensure!(
            std::env::var_os("LOCAL_DELEGATION_WORKER").is_none(),
            "delegation workers cannot start this service"
        );
        let input = fs::read_to_string(path).context("cannot read configuration")?;
        // A parser report may contain the configuration's raw text.
        let mut config: Self = toml::from_str(&input)
            .map_err(|_| anyhow::anyhow!("invalid configuration syntax or fields"))?;
        // Other users may not change the commands and executable this file selects.
        let metadata = path.metadata().context("cannot inspect configuration")?;
        ensure!(
            metadata.uid() == rustix::process::geteuid().as_raw() && metadata.mode() & 0o002 == 0,
            "configuration must be owned by the current user and not world-writable"
        );
        config.apply_defaults()?;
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

    fn apply_defaults(&mut self) -> Result<()> {
        if self.server.data_dir.as_os_str().is_empty() {
            let state = std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| {
                    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
                })
                .context("set server.data_dir or HOME")?;
            self.server.data_dir = state.join("local-agent-mcp");
        }
        let only_model = (self.models.len() == 1)
            .then(|| self.models.keys().next().cloned())
            .flatten();
        for project in self.projects.values_mut() {
            if project.default_model.is_empty() {
                project.default_model = only_model
                    .clone()
                    .context("default_model is required when several models are registered")?;
            }
            if project.verification_profile.is_empty() {
                project.verification_profile = "none".into();
                self.verification_profiles
                    .entry("none".into())
                    .or_insert(VerificationProfile { steps: Vec::new() });
            }
        }
        Ok(())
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
            valid_id(&self.opencode.agent) && !self.opencode.binary.is_empty(),
            "invalid OpenCode settings"
        );
        self.validate_registrations()
    }

    fn validate_registrations(&self) -> Result<()> {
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
                    && (profile.steps.iter().any(|step| step.required)
                        || (name == "none" && profile.steps.is_empty())),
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

    /// A server is started for each client session, so each takes the first free
    /// instance directory.
    pub fn lock_instance(&mut self) -> Result<File> {
        use std::os::unix::fs::DirBuilderExt;
        let base = self.server.data_dir.clone();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&base)
            .context("cannot create data directory")?;
        let base = base
            .canonicalize()
            .context("cannot resolve data directory")?;
        for index in 0..MAX_INSTANCES {
            self.server.data_dir = base.join(format!("instance-{index}"));
            if let Some(lock) = self.try_lock_data_directory()? {
                return Ok(lock);
            }
        }
        anyhow::bail!("too many servers are using this data directory")
    }

    fn try_lock_data_directory(&self) -> Result<Option<File>> {
        let path = &self.server.data_dir;
        if !path.exists() {
            let mut builder = fs::DirBuilder::new();
            use std::os::unix::fs::DirBuilderExt;
            builder
                .mode(0o700)
                .create(path)
                .context("cannot create data directory")?;
        }
        check_private_directory(path)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path.join("server.lock"))
            .context("cannot open exclusive server lock")?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(lock)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error).context("cannot lock data directory"),
        }
    }
}

impl VerificationStep {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }
}
