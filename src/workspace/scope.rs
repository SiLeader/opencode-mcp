use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::error::{Error, Result};

pub fn validate_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.len() > 4096
        || path.chars().any(char::is_control)
        || path.contains(['\\', ':'])
        || path.split('/').any(|part| {
            part.is_empty() || matches!(part, "." | "..") || part.eq_ignore_ascii_case(".git")
        })
    {
        return Err(Error::invalid("Invalid repository-relative path"));
    }
    Ok(())
}

pub struct Scope(GlobSet);

impl Scope {
    pub fn new(paths: &[String]) -> Result<Self> {
        if paths.len() > 100 {
            return Err(Error::invalid("Too many allowed files"));
        }
        let mut set = GlobSetBuilder::new();
        for path in paths {
            validate_path(path)?;
            let glob = GlobBuilder::new(path)
                .literal_separator(true)
                .backslash_escape(false)
                .build()
                .map_err(|_| Error::invalid("Invalid allowed-file pattern"))?;
            set.add(glob);
        }
        Ok(Self(set.build().map_err(|_| {
            Error::invalid("Invalid allowed-file patterns")
        })?))
    }

    pub fn check(&self, path: &str) -> Result<()> {
        if validate_path(path).is_err() || !self.0.is_match(path) {
            return Err(Error::new(
                "SCOPE_VIOLATION",
                "Worktree contains changes outside the allowed scope",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_respects_segments_and_paths_reject_escapes() {
        let scope = Scope::new(&["src/*.rs".into(), "Cargo.toml".into()]).unwrap();
        assert!(scope.check("src/lib.rs").is_ok());
        assert!(scope.check("src/other/lib.rs").is_err());
        for forbidden in [
            "../src/lib.rs",
            "/Cargo.toml",
            ".Git/config",
            "src//lib.rs",
            "src\\lib.rs",
        ] {
            assert!(validate_path(forbidden).is_err());
        }
    }
}
