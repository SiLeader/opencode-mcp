use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::{io::AsyncReadExt, process::Command, time::timeout};
use uuid::Uuid;

use super::scope::{Scope, validate_path};
use crate::{
    domain::task::Mode,
    error::{Error, Result},
};

const SCAN_LIMIT: usize = 4 * 1024 * 1024;

pub struct Worktree {
    pub path: PathBuf,
    pub common: PathBuf,
    metadata_dir: PathBuf,
}

pub struct Snapshot {
    pub tree: String,
    pub paths: Vec<String>,
}

fn git() -> Command {
    let mut command = Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.quotePath=true",
        ])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

const COMMAND_TIMEOUT: Duration = Duration::from_secs(25);

async fn run(cmd: Command, limit: usize) -> Result<Vec<u8>> {
    run_for(cmd, limit, COMMAND_TIMEOUT).await
}

/// The user's global ignore file. Other global Git settings stay disabled.
pub async fn user_excludes() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let configured = Command::new("/usr/bin/git")
        .args([
            "config",
            "--global",
            "--type=path",
            "--get",
            "core.excludesFile",
        ])
        .current_dir("/")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|path| PathBuf::from(path.trim_end_matches('\n')));
    let path = configured.unwrap_or_else(|| {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|path| !path.is_empty())
            .map_or_else(|| home.join(".config"), PathBuf::from)
            .join("git/ignore")
    });
    path.is_file().then_some(path)
}

fn exclude(command: &mut Command, excludes: Option<&Path>) {
    if let Some(path) = excludes {
        let mut setting = std::ffi::OsString::from("core.excludesFile=");
        setting.push(path);
        command.arg("-c").arg(setting);
    }
}

async fn run_for(mut cmd: Command, limit: usize, duration: Duration) -> Result<Vec<u8>> {
    let failure = || Error::new("INTERNAL_ERROR", "Git operation failed");
    let mut child = cmd.spawn().map_err(|_| failure())?;
    let stdout = child.stdout.take().ok_or_else(failure)?;
    let (code, bytes) = timeout(duration, async {
        let mut bytes = Vec::new();
        stdout
            .take(u64::try_from(limit + 1).unwrap_or(u64::MAX))
            .read_to_end(&mut bytes)
            .await?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, bytes))
    })
    .await
    .map_err(|_| failure())?
    .map_err(|_| failure())?;
    if bytes.len() > limit {
        return Err(Error::new(
            "ARTIFACT_TOO_LARGE",
            "Git output exceeds configured limit",
        ));
    }
    if !code.success() {
        return Err(failure());
    }
    Ok(bytes)
}

fn at(path: &Path) -> Command {
    let mut command = git();
    command.arg("-C").arg(path);
    command
}

fn is_full_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn path_from_output(output: &[u8]) -> Result<PathBuf> {
    let value = std::str::from_utf8(output).map_err(|_| Error::internal())?;
    let value = value.strip_suffix('\n').ok_or_else(Error::internal)?;
    let path = PathBuf::from(value);
    if !path.is_absolute() || value.chars().any(char::is_control) {
        return Err(Error::invalid(
            "Repository path cannot be represented safely",
        ));
    }
    Ok(path)
}

async fn check_config(root: &Path) -> Result<()> {
    let mut command = at(root);
    command.args([
        "config",
        "--local",
        "--no-includes",
        "--name-only",
        "--list",
        "-z",
    ]);
    for key in run(command, SCAN_LIMIT).await?.split(|byte| *byte == 0) {
        let key = String::from_utf8_lossy(key).to_ascii_lowercase();
        if key.starts_with("filter.")
            || key.starts_with("include.")
            || key.starts_with("includeif.")
        {
            return Err(Error::new(
                "PERMISSION_DENIED",
                "Project Git configuration contains executable filters or includes",
            ));
        }
    }
    Ok(())
}

pub async fn baseline(root: &Path, revision: &str) -> Result<String> {
    let (sha, dirty) = inspect_baseline(root, revision, None).await?;
    if dirty {
        return Err(Error::invalid("Project worktree must be clean"));
    }
    Ok(sha)
}

/// Resolve a commit and report whether the source has uncommitted changes.
pub async fn inspect_baseline(
    root: &Path,
    revision: &str,
    excludes: Option<&Path>,
) -> Result<(String, bool)> {
    if revision != "HEAD" && !is_full_sha(revision) {
        return Err(Error::invalid("Baseline must be HEAD or a full commit SHA"));
    }
    let mut command = at(root);
    command.args(["rev-parse", "--show-toplevel"]);
    if path_from_output(&run(command, 8192).await?)? != root {
        return Err(Error::invalid(
            "Registered project must be the Git worktree root",
        ));
    }
    check_config(root).await?;
    let mut command = at(root);
    exclude(&mut command, excludes);
    command.args([
        "status",
        "--porcelain=v1",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ]);
    let dirty = !run(command, SCAN_LIMIT).await?.is_empty();
    let mut command = at(root);
    command.args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{revision}^{{commit}}"),
    ]);
    let result = run(command, 128)
        .await
        .map_err(|_| Error::invalid("Baseline does not resolve to a commit"))?;
    let result = String::from_utf8(result).map_err(|_| Error::internal())?;
    let sha = result.trim_end();
    if !is_full_sha(sha) {
        return Err(Error::internal());
    }
    Ok((sha.to_owned(), dirty))
}

pub async fn open(
    root: &Path,
    directory: &Path,
    task: Uuid,
    commit: &str,
    created: bool,
) -> Result<Worktree> {
    check_config(root).await?;
    let path = directory.join(task.to_string());
    let mut command = at(root);
    command.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let common = path_from_output(&run(command, 8192).await?)?;
    let metadata_dir = common.join("worktrees").join(task.to_string());
    if !created {
        let mut command = at(root);
        command
            .args(["worktree", "add", "--detach"])
            .arg(&path)
            .arg(commit);
        run_for(command, 8192, Duration::from_secs(120)).await?;
    }
    let result = Worktree {
        path,
        common,
        metadata_dir,
    };
    result.check_registration().await?;
    Ok(result)
}

impl Worktree {
    /// Replace a stopped task's worktree with a trusted tree, retaining the rejected files privately.
    pub async fn restore(&self, snapshot: &str, private_dir: &Path) -> Result<String> {
        self.check_registration().await?;
        if !is_full_sha(snapshot) {
            return Err(Error::internal());
        }
        let scratch = tempfile::tempdir_in(private_dir).map_err(|_| Error::internal())?;
        let index = scratch.path().join("index");
        let replacement = scratch.path().join("worktree");
        tokio::fs::create_dir(&replacement)
            .await
            .map_err(|_| Error::internal())?;
        let mut load = self.command();
        load.env("GIT_INDEX_FILE", &index)
            .args(["read-tree", snapshot]);
        run(load, 8192).await?;
        let mut tree = self.command();
        tree.env("GIT_INDEX_FILE", &index).arg("write-tree");
        let tree = String::from_utf8(run(tree, 128).await?).map_err(|_| Error::internal())?;
        let tree = tree.trim_end().to_owned();
        if !is_full_sha(&tree) {
            return Err(Error::internal());
        }
        let mut checkout = self.command();
        checkout
            .env("GIT_INDEX_FILE", &index)
            .args(["checkout-index", "--all"])
            .arg(format!("--prefix={}/", replacement.display()));
        run(checkout, 8192).await?;
        tokio::fs::write(
            replacement.join(".git"),
            format!("gitdir: {}\n", self.metadata_dir.display()),
        )
        .await
        .map_err(|_| Error::internal())?;

        let current = self.path.clone();
        let quarantine = private_dir.join("quarantine");
        tokio::task::spawn_blocking(move || {
            use std::fs;
            let error = |_| Error::internal();
            fs::create_dir_all(&quarantine).map_err(error)?;
            let rejected = quarantine.join(format!(
                "{}.{}",
                current
                    .file_name()
                    .ok_or_else(Error::internal)?
                    .to_string_lossy(),
                uuid::Uuid::new_v4()
            ));
            let parent = current.parent().ok_or_else(Error::internal)?;
            fs::rename(&current, &rejected).map_err(error)?;
            if fs::rename(&replacement, &current).is_err() {
                let _ = fs::rename(&rejected, &current);
                return Err(Error::internal());
            }
            for path in [parent, quarantine.as_path()] {
                fs::File::open(path)
                    .and_then(|directory| directory.sync_all())
                    .map_err(error)?;
            }
            drop(scratch);
            Ok(())
        })
        .await
        .map_err(|_| Error::internal())??;
        self.check_registration().await?;
        Ok(tree)
    }

    async fn check_registration(&self) -> Result<()> {
        let meta = tokio::fs::symlink_metadata(&self.path)
            .await
            .map_err(|_| Error::internal())?;
        if !meta.is_dir() || !self.metadata_dir.is_dir() {
            return Err(Error::new(
                "PERMISSION_DENIED",
                "Managed worktree identity failed validation",
            ));
        }
        let pointer = tokio::fs::symlink_metadata(self.path.join(".git"))
            .await
            .map_err(|_| Error::internal())?;
        if !pointer.is_file()
            || pointer.len() > 8192
            || tokio::fs::read(self.path.join(".git"))
                .await
                .map_err(|_| Error::internal())?
                != format!("gitdir: {}\n", self.metadata_dir.display()).as_bytes()
        {
            return Err(Error::new(
                "PERMISSION_DENIED",
                "Worktree Git metadata did not match",
            ));
        }
        Ok(())
    }

    fn command(&self) -> Command {
        let mut command = git();
        command
            .arg("--git-dir")
            .arg(&self.metadata_dir)
            .arg("--work-tree")
            .arg(&self.path)
            .current_dir(&self.path);
        command
    }

    async fn inspect_changes(&self, base: &str, scope: &Scope, mode: Mode) -> Result<Vec<String>> {
        let mut commands = [self.command(), self.command()];
        commands[0].args([
            "diff",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            base,
            "--",
        ]);
        commands[1].args(["ls-files", "--others", "-z"]);
        let mut changes = std::collections::BTreeSet::new();
        for command in commands {
            for raw in run(command, SCAN_LIMIT)
                .await?
                .split(|byte| *byte == 0)
                .filter(|raw| !raw.is_empty())
            {
                let path = std::str::from_utf8(raw)
                    .map_err(|_| Error::new("SCOPE_VIOLATION", "Non-UTF-8 change path"))?;
                validate_path(path)
                    .map_err(|_| Error::new("SCOPE_VIOLATION", "Unsafe change path"))?;
                if mode == Mode::ReadOnly {
                    return Err(Error::new(
                        "SCOPE_VIOLATION",
                        "Read-only worktree was modified",
                    ));
                }
                scope.check(path)?;
                if !self.is_regular(path).await? {
                    return Err(Error::new(
                        "SCOPE_VIOLATION",
                        "Special files and links are not permitted",
                    ));
                }
                changes.insert(path.to_owned());
            }
        }
        let mut staged = self.command();
        staged.args([
            "diff",
            "--cached",
            "--name-only",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            base,
            "--",
        ]);
        if !run(staged, SCAN_LIMIT).await?.is_empty() {
            return Err(Error::new(
                "SCOPE_VIOLATION",
                "Unexpected staged or Git metadata changes",
            ));
        }
        Ok(changes.into_iter().collect())
    }

    pub async fn snapshot(
        &self,
        base: &str,
        scope: &Scope,
        mode: Mode,
        private_dir: &Path,
    ) -> Result<Snapshot> {
        self.check_registration().await?;
        let paths = self.inspect_changes(base, scope, mode).await?;
        self.write_tree(base, paths, private_dir).await
    }

    /// Snapshot only the permitted changes, returning the paths that were left out.
    /// Ignored files such as build output are not changes here.
    pub async fn snapshot_in_scope(
        &self,
        base: &str,
        scope: &Scope,
        mode: Mode,
        excludes: Option<&Path>,
        private_dir: &Path,
    ) -> Result<(Snapshot, Vec<String>)> {
        self.check_registration().await?;
        let mut diff = self.command();
        diff.args([
            "diff",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            base,
            "--",
        ]);
        let mut untracked = self.command();
        exclude(&mut untracked, excludes);
        untracked.args(["ls-files", "--others", "--exclude-standard", "-z"]);
        let mut paths = std::collections::BTreeSet::new();
        let mut dropped = std::collections::BTreeSet::new();
        for command in [diff, untracked] {
            for raw in run(command, SCAN_LIMIT)
                .await?
                .split(|byte| *byte == 0)
                .filter(|raw| !raw.is_empty())
            {
                let path = String::from_utf8_lossy(raw).into_owned();
                if mode == Mode::Edit
                    && path.as_bytes() == raw
                    && scope.check(&path).is_ok()
                    && self.is_regular(&path).await?
                {
                    paths.insert(path);
                } else {
                    dropped.insert(path);
                }
            }
        }
        let snapshot = self
            .write_tree(base, paths.into_iter().collect(), private_dir)
            .await?;
        Ok((snapshot, dropped.into_iter().collect()))
    }

    /// Whether a changed path is absent or reached only through directories and regular files.
    async fn is_regular(&self, path: &str) -> Result<bool> {
        let mut absolute = self.path.clone();
        for element in Path::new(path).components() {
            absolute.push(element);
            match tokio::fs::symlink_metadata(&absolute).await {
                Ok(metadata) if metadata.is_file() || metadata.is_dir() => {}
                Ok(_) => return Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => return Err(Error::internal()),
            }
        }
        Ok(true)
    }

    async fn write_tree(
        &self,
        base: &str,
        paths: Vec<String>,
        private_dir: &Path,
    ) -> Result<Snapshot> {
        let scratch = tempfile::tempdir_in(private_dir).map_err(|_| Error::internal())?;
        let index = scratch.path().join("index");
        let mut load_index = self.command();
        load_index
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", base]);
        run(load_index, 8192).await?;
        for chunk in paths.chunks(64) {
            let mut add = self.command();
            add.env("GIT_INDEX_FILE", &index)
                .env("GIT_LITERAL_PATHSPECS", "1")
                .args(["add", "-A", "-f", "--"])
                .args(chunk);
            run(add, 8192).await?;
        }
        let mut tree = self.command();
        tree.env("GIT_INDEX_FILE", index).args(["write-tree"]);
        let output = run(tree, 128).await?;
        let tree = std::str::from_utf8(&output)
            .map_err(|_| Error::internal())?
            .trim_end();
        if !is_full_sha(tree) {
            return Err(Error::internal());
        }
        Ok(Snapshot {
            tree: tree.to_owned(),
            paths,
        })
    }

    pub async fn diff(
        &self,
        from: &str,
        to: &str,
        path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let mut cmd = self.command();
        cmd.env("GIT_LITERAL_PATHSPECS", "1").args([
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            from,
            to,
            "--",
        ]);
        if let Some(path) = path {
            cmd.arg(path);
        }
        let bytes = run(cmd, limit).await?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| Error::new("SCOPE_VIOLATION", "Binary changes are not permitted"))?;
        if text.lines().any(|line| {
            line.starts_with("Binary files ")
                || matches!(
                    line,
                    "new file mode 160000"
                        | "deleted file mode 160000"
                        | "new mode 160000"
                        | "old mode 160000"
                )
                || line.starts_with("+Subproject commit ")
                || line.starts_with("-Subproject commit ")
        }) {
            return Err(Error::new(
                "SCOPE_VIOLATION",
                "Binary and submodule changes are not permitted",
            ));
        }
        Ok(bytes)
    }

    pub async fn names(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let mut command = self.command();
        command.args([
            "diff",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "-z",
            from,
            to,
            "--",
        ]);
        let output = run(command, SCAN_LIMIT).await?;
        output
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| {
                let path = std::str::from_utf8(path).map_err(|_| Error::internal())?;
                validate_path(path)?;
                Ok(path.to_owned())
            })
            .collect()
    }
}

pub async fn cleanup(root: &Path, directory: &Path, task: Uuid) -> Result<()> {
    let path = directory.join(task.to_string());
    let mut common = at(root);
    common.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let common = path_from_output(&run(common, 8192).await?)?;
    let registered = common.join("worktrees").join(task.to_string());
    if !registered.exists() && !path.exists() {
        return Ok(());
    }
    let gitdir = tokio::fs::read_to_string(registered.join("gitdir"))
        .await
        .map_err(|_| {
            Error::new(
                "PERMISSION_DENIED",
                "Worktree is not registered for this task",
            )
        })?;
    if Path::new(gitdir.trim_end_matches('\n')) != path.join(".git") {
        return Err(Error::new(
            "PERMISSION_DENIED",
            "Worktree registration does not match this task",
        ));
    }
    let mut remove = at(root);
    remove
        .args(["worktree", "remove", "--force", "--"])
        .arg(path);
    run_for(remove, 8192, Duration::from_secs(50)).await?;
    Ok(())
}

/// Delete files set aside while restoring this task's worktree.
pub async fn discard_quarantine(private_dir: &Path, task: Uuid) -> Result<()> {
    let quarantine = private_dir.join("quarantine");
    tokio::task::spawn_blocking(move || {
        let entries = match std::fs::read_dir(quarantine) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let prefix = format!("{task}.");
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| Error::internal())?
    .map_err(|_| Error::internal())
}
