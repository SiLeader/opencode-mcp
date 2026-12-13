use std::{
    io::Write,
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    error::{Error, Result},
    persistence::CompletedArtifact,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    #[default]
    Baseline,
    PreviousAttempt,
}

impl Comparison {
    pub const fn filename(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::PreviousAttempt => "previous_attempt",
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub kind: &'static str,
    pub added: usize,
    pub deleted: usize,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    start: usize,
    end: usize,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    sha256: String,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    task: Uuid,
    attempt: u32,
    comparison: Comparison,
    sha256: String,
    path: Option<String>,
    offset: usize,
}

pub struct Patch {
    text: Vec<u8>,
    manifest: Manifest,
}

impl Patch {
    pub fn new(text: Vec<u8>, ordered_paths: &[String]) -> Result<Self> {
        let text_str = std::str::from_utf8(&text).map_err(|_| Error::internal())?;
        let mut position = 0;
        let mut sections = Vec::new();
        for line in text_str.split_inclusive('\n') {
            if line.starts_with("diff --git ") {
                sections.push(position);
            }
            position += line.len();
        }
        if sections.len() != ordered_paths.len() {
            return Err(Error::new(
                "API_INCOMPATIBLE",
                "Git patch index does not match the recorded changes",
            ));
        }
        let entries = ordered_paths
            .iter()
            .enumerate()
            .map(|(index, path)| Entry {
                path: path.clone(),
                start: sections[index],
                end: sections.get(index + 1).copied().unwrap_or(text.len()),
            })
            .collect();
        Ok(Self {
            manifest: Manifest {
                sha256: hex::encode(Sha256::digest(&text)),
                entries,
            },
            text,
        })
    }

    pub fn metadata(&self, comparison: Comparison) -> CompletedArtifact {
        CompletedArtifact {
            comparison: comparison.filename(),
            bytes: self.text.len(),
            sha256: self.manifest.sha256.clone(),
        }
    }

    pub fn changes(&self) -> Vec<Change> {
        self.manifest
            .entries
            .iter()
            .map(|entry| {
                let text =
                    std::str::from_utf8(&self.text[entry.start..entry.end]).unwrap_or_default();
                let mut kind = "modified";
                let mut added = 0;
                let mut deleted = 0;
                let mut is_hunk = false;
                for line in text.lines() {
                    if line.starts_with("@@ ") {
                        is_hunk = true;
                    }
                    if is_hunk {
                        added += usize::from(line.starts_with('+'));
                        deleted += usize::from(line.starts_with('-'));
                    } else if line.starts_with("new file mode ") {
                        kind = "added";
                    } else if line.starts_with("deleted file mode ") {
                        kind = "deleted";
                    }
                }
                Change {
                    path: entry.path.clone(),
                    kind,
                    added,
                    deleted,
                }
            })
            .collect()
    }
}

pub struct Artifacts {
    data: PathBuf,
}

pub struct PageQuery {
    pub task: Uuid,
    pub attempt: u32,
    pub comparison: Comparison,
    pub path: Option<String>,
    pub cursor: Option<String>,
    pub max_bytes: usize,
}

#[derive(Serialize)]
pub struct DiffPage {
    diff: String,
    next_cursor: Option<String>,
    truncated: bool,
    sha256: String,
}

impl Artifacts {
    pub fn new(data: &Path) -> Self {
        Self {
            data: data.join("artifacts"),
        }
    }

    fn dir(&self, id: Uuid, attempt: u32) -> PathBuf {
        self.data.join(id.to_string()).join(attempt.to_string())
    }

    pub fn patch_path(&self, id: Uuid, attempt: u32) -> PathBuf {
        self.dir(id, attempt).join("baseline.patch")
    }

    pub async fn saved_snapshots(&self) -> Result<Vec<(Uuid, u32)>> {
        let data = self.data.clone();
        tokio::task::spawn_blocking(move || {
            let entries = match std::fs::read_dir(data) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(_) => return Err(Error::internal()),
            };
            let mut snapshots = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|_| Error::internal())?;
                let name = entry.file_name();
                let Some(id) = name.to_str().and_then(|name| Uuid::parse_str(name).ok()) else {
                    continue;
                };
                if !entry.file_type().map_err(|_| Error::internal())?.is_dir()
                    || name != id.to_string().as_str()
                {
                    continue;
                }
                for attempt in 1..=5 {
                    let dir = entry.path().join(attempt.to_string());
                    match dir.symlink_metadata() {
                        Ok(metadata) if metadata.is_dir() => snapshots.push((id, attempt)),
                        Ok(_) => return Err(Error::internal()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(_) => return Err(Error::internal()),
                    }
                }
            }
            Ok(snapshots)
        })
        .await
        .map_err(|_| Error::internal())?
    }

    pub async fn previous_tree(&self, id: Uuid, attempt: u32) -> Result<String> {
        let content = tokio::fs::read_to_string(self.dir(id, attempt).join("tree"))
            .await
            .map_err(|_| Error::internal())?;
        if !matches!(content.len(), 40 | 64)
            || !content.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Error::internal());
        }
        Ok(content)
    }

    pub async fn expire(&self, id: Uuid) -> Result<()> {
        let task_dir = self.data.join(id.to_string());
        tokio::task::spawn_blocking(move || {
            for attempt in 1..=5 {
                let dir = task_dir.join(attempt.to_string());
                if !dir.try_exists().map_err(|_| Error::internal())? {
                    continue;
                }
                for comparison in [Comparison::Baseline, Comparison::PreviousAttempt] {
                    let name = comparison.filename();
                    for extension in ["patch", "json"] {
                        match std::fs::remove_file(dir.join(format!("{name}.{extension}"))) {
                            Ok(()) => {}
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(_) => return Err(Error::internal()),
                        }
                    }
                }
                std::fs::File::open(dir)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|_| Error::internal())?;
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::internal())?
    }

    pub async fn save(
        &self,
        task: Uuid,
        attempt: u32,
        tree: String,
        patches: Vec<(Comparison, Patch)>,
    ) -> Result<()> {
        let destination = self.dir(task, attempt);
        tokio::task::spawn_blocking(move || {
            let error = |_| Error::internal();
            let parent = destination.parent().ok_or_else(Error::internal)?;
            std::fs::create_dir_all(parent).map_err(error)?;
            if destination.exists() {
                return Err(Error::new("CONFLICT", "Attempt artifacts already exist"));
            }
            let temp = tempfile::tempdir_in(parent).map_err(error)?;
            for (comparison, patch) in patches {
                let name = comparison.filename();
                save_file(&temp.path().join(format!("{name}.patch")), &patch.text)?;
                let manifest =
                    serde_json::to_vec(&patch.manifest).map_err(|_| Error::internal())?;
                save_file(&temp.path().join(format!("{name}.json")), &manifest)?;
            }
            save_file(&temp.path().join("tree"), tree.as_bytes())?;
            std::fs::File::open(temp.path())
                .and_then(|dir| dir.sync_all())
                .map_err(error)?;
            std::fs::rename(temp.path(), &destination).map_err(error)?;
            std::fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(error)?;
            Ok(())
        })
        .await
        .map_err(|_| Error::internal())?
    }

    pub async fn page(&self, query: PageQuery, artifact_sha256: &str) -> Result<DiffPage> {
        let dir = self.dir(query.task, query.attempt);
        let name = query.comparison.filename();
        let manifest = tokio::fs::read(dir.join(format!("{name}.json")))
            .await
            .map_err(|_| unavailable())?;
        let manifest: Manifest =
            serde_json::from_slice(&manifest).map_err(|_| Error::internal())?;
        let content = tokio::fs::read(dir.join(format!("{name}.patch")))
            .await
            .map_err(|_| unavailable())?;
        if manifest.sha256 != artifact_sha256
            || hex::encode(Sha256::digest(&content)) != artifact_sha256
        {
            return Err(Error::internal());
        }
        let content = std::str::from_utf8(&content).map_err(|_| Error::internal())?;
        let content = match &query.path {
            Some(path) => match manifest.entries.iter().find(|entry| &entry.path == path) {
                Some(entry) => content
                    .get(entry.start..entry.end)
                    .ok_or_else(Error::internal)?,
                None => "",
            },
            None => content,
        };
        paginate(content, &query, manifest.sha256)
    }
}

fn unavailable() -> Error {
    Error::new("NOT_READY", "The selected diff is unavailable")
}

fn save_file(path: &Path, content: &[u8]) -> Result<()> {
    let mut file = std::fs::File::create_new(path).map_err(|_| Error::internal())?;
    file.write_all(content)
        .and_then(|_| file.sync_all())
        .map_err(|_| Error::internal())
}

fn paginate(text: &str, query: &PageQuery, sha256: String) -> Result<DiffPage> {
    let invalid = || Error::invalid("Invalid diff cursor");
    let offset = if let Some(encoded) = &query.cursor {
        if encoded.len() > 8192 {
            return Err(invalid());
        }
        let decoded = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
        let cursor: Cursor = serde_json::from_slice(&decoded).map_err(|_| invalid())?;
        if cursor.task != query.task
            || cursor.attempt != query.attempt
            || cursor.comparison != query.comparison
            || cursor.sha256 != sha256
            || cursor.path != query.path
            || !text.is_char_boundary(cursor.offset)
        {
            return Err(invalid());
        }
        cursor.offset
    } else {
        0
    };
    let end = text.floor_char_boundary(text.len().min(offset.saturating_add(query.max_bytes)));
    let truncated = end < text.len();
    let next_cursor = if truncated {
        let next = Cursor {
            task: query.task,
            attempt: query.attempt,
            comparison: query.comparison,
            sha256: sha256.clone(),
            path: query.path.clone(),
            offset: end,
        };
        Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&next).map_err(|_| Error::internal())?))
    } else {
        None
    };
    Ok(DiffPage {
        diff: text[offset..end].into(),
        next_cursor,
        truncated,
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expiration_retries_and_preserves_the_tree_used_for_cleanup() {
        let data = tempfile::tempdir().unwrap();
        let artifacts = Artifacts::new(data.path());
        let task = Uuid::new_v4();
        let other = Uuid::new_v4();
        let tree = "0123456789012345678901234567890123456789";
        for id in [task, other] {
            artifacts
                .save(
                    id,
                    1,
                    tree.to_owned(),
                    vec![(Comparison::Baseline, Patch::new(Vec::new(), &[]).unwrap())],
                )
                .await
                .unwrap();
        }
        let expired = artifacts.dir(task, 1);
        std::fs::remove_file(expired.join("baseline.json")).unwrap();
        for _ in 0..2 {
            artifacts.expire(task).await.unwrap();
        }
        assert!(!expired.join("baseline.patch").exists());
        assert!(!expired.join("baseline.json").exists());
        assert_eq!(artifacts.previous_tree(task, 1).await.unwrap(), tree);
        assert!(artifacts.dir(other, 1).join("baseline.patch").is_file());
    }

    #[test]
    fn cursor_does_not_cross_utf8_or_filters() {
        let mut query = PageQuery {
            task: Uuid::new_v4(),
            attempt: 1,
            comparison: Comparison::Baseline,
            path: None,
            cursor: None,
            max_bytes: 4,
        };
        let page = paginate("a日本語", &query, "digest".into()).unwrap();
        assert_eq!(page.diff, "a日");
        query.cursor = page.next_cursor;
        assert_eq!(
            paginate("a日本語", &query, "digest".into()).unwrap().diff,
            "本"
        );
        query.path = Some("file.rs".into());
        assert!(paginate("a日本語", &query, "digest".into()).is_err());
    }
}
