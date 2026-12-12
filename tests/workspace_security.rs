use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

use local_agent_mcp::{
    domain::task::Mode,
    workspace::{git, scope::Scope},
};
use tempfile::TempDir;
use uuid::Uuid;

fn fixture_git(path: &Path, args: &[&str]) {
    let status = Command::new("/usr/bin/git")
        .arg("-C")
        .arg(path)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn dirty_sources_and_links_or_files_outside_scope_are_rejected() {
    let temp = TempDir::new().unwrap();
    let directory = temp.path().canonicalize().unwrap();
    let source = directory.join("source");
    let managed = directory.join("managed");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&managed).unwrap();
    fixture_git(&source, &["init", "-q", "--template="]);
    fs::write(source.join("tracked"), "base\n").unwrap();
    fixture_git(&source, &["add", "tracked"]);
    fixture_git(
        &source,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "Base",
        ],
    );
    fs::write(source.join("dirty"), "untracked\n").unwrap();
    assert_eq!(
        git::baseline(&source, "HEAD").await.unwrap_err().code,
        "INVALID_ARGUMENT"
    );
    fs::remove_file(source.join("dirty")).unwrap();
    let base = git::baseline(&source, "HEAD").await.unwrap();
    let worktree = git::open(&source, &managed, Uuid::new_v4(), &base, false)
        .await
        .unwrap();
    let scope = Scope::new(&["allowed".into()]).unwrap();

    fs::write(worktree.path.join("other"), "outside scope\n").unwrap();
    let result = worktree
        .snapshot(&base, &scope, Mode::Edit, &directory)
        .await;
    assert!(result.is_err_and(|error| error.code == "SCOPE_VIOLATION"));
    fs::remove_file(worktree.path.join("other")).unwrap();

    symlink(source.join("tracked"), worktree.path.join("allowed")).unwrap();
    let result = worktree
        .snapshot(&base, &scope, Mode::Edit, &directory)
        .await;
    assert!(result.is_err_and(|error| error.code == "SCOPE_VIOLATION"));
    assert_eq!(
        fs::read_to_string(source.join("tracked")).unwrap(),
        "base\n"
    );
    let tree = worktree.restore(&base, &directory).await.unwrap();
    let restored = worktree
        .snapshot(&base, &scope, Mode::Edit, &directory)
        .await
        .unwrap();
    assert_eq!(tree, restored.tree);
    assert!(restored.paths.is_empty());
    assert!(!worktree.path.join("allowed").exists());
    let rejected = fs::read_dir(directory.join("quarantine"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read_link(rejected.path().join("allowed")).unwrap(),
        source.join("tracked")
    );
}
