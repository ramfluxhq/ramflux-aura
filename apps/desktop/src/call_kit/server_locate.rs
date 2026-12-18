//! Finding the local model server binary (`llama-server` or Tensvode `tv`), shared by the
//! application's server manager and the readiness report.

use std::path::{Path, PathBuf};

/// The directories searched before `PATH`.
pub(crate) const DEFAULT_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// Executable names searched when `llm_server.binary` is empty, in preference order.
const DEFAULT_BINARIES: [&str; 2] = ["llama-server", "tv"];

/// Which local model server implementation a binary belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerKind {
    /// `llama.cpp`'s `llama-server`.
    LlamaServer,
    /// Tensvode's `tv` CLI (`tv serve`).
    Tensvode,
}

impl ServerKind {
    /// Detect the server kind from the executable file name.
    pub(crate) fn from_binary(path: &Path) -> Self {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if matches!(name, "tv" | "tv.exe") {
            Self::Tensvode
        } else {
            Self::LlamaServer
        }
    }

    /// Human-readable binary name for readiness and diagnostic messages.
    pub(crate) const fn display_name(self) -> &'static str {
        match self {
            Self::LlamaServer => "llama-server",
            Self::Tensvode => "tv",
        }
    }
}

/// The binary: the configured path when set (and then only that), else `llama-server` or `tv` in
/// the default directories and in `PATH`.
///
/// # Errors
/// Every place that was looked at.
pub(crate) fn find_binary(
    configured: &str,
    path_var: Option<&str>,
    is_executable: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, Vec<PathBuf>> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        return if is_executable(&p) {
            Ok(p)
        } else {
            Err(vec![p])
        };
    }
    let mut dirs: Vec<PathBuf> = DEFAULT_DIRS.iter().map(PathBuf::from).collect();
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    let mut searched = Vec::with_capacity(dirs.len() * DEFAULT_BINARIES.len());
    for name in DEFAULT_BINARIES {
        for dir in &dirs {
            let candidate = dir.join(name);
            if !searched.contains(&candidate) {
                searched.push(candidate);
            }
        }
    }
    searched
        .iter()
        .find(|p| is_executable(p))
        .cloned()
        .ok_or(searched)
}

/// Whether `path` is a regular file with an execute bit.
pub(crate) fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_kind_detects_tv_and_defaults_to_llama_server() {
        assert_eq!(
            ServerKind::from_binary(Path::new("/usr/local/bin/tv")),
            ServerKind::Tensvode
        );
        assert_eq!(
            ServerKind::from_binary(Path::new("tv.exe")),
            ServerKind::Tensvode
        );
        assert_eq!(
            ServerKind::from_binary(Path::new("/opt/homebrew/bin/llama-server")),
            ServerKind::LlamaServer
        );
        assert_eq!(ServerKind::Tensvode.display_name(), "tv");
        assert_eq!(ServerKind::LlamaServer.display_name(), "llama-server");
    }

    #[test]
    fn a_configured_path_is_the_only_place_looked_at() {
        let exists = |p: &Path| p == Path::new("/opt/homebrew/bin/llama-server");
        let err = find_binary("/nope/llama-server", None, &exists).unwrap_err();
        assert_eq!(err, vec![PathBuf::from("/nope/llama-server")]);
        assert_eq!(
            find_binary("/opt/homebrew/bin/llama-server", None, &exists).unwrap(),
            PathBuf::from("/opt/homebrew/bin/llama-server")
        );
        let tv_only = |p: &Path| p == Path::new("/custom/tv");
        assert_eq!(
            find_binary("/custom/tv", None, &tv_only).unwrap(),
            PathBuf::from("/custom/tv")
        );
    }

    #[test]
    fn the_default_directories_come_before_path_and_every_place_is_reported() {
        let both = |p: &Path| p.ends_with("llama-server");
        assert_eq!(
            find_binary("", Some("/x/bin"), &both).unwrap(),
            PathBuf::from("/opt/homebrew/bin/llama-server")
        );
        let only_path = |p: &Path| p == Path::new("/x/bin/llama-server");
        assert_eq!(
            find_binary(" ", Some("/x/bin:/y/bin"), &only_path).unwrap(),
            PathBuf::from("/x/bin/llama-server")
        );
        let tv_in_path = |p: &Path| p == Path::new("/x/bin/tv");
        assert_eq!(
            find_binary("", Some("/x/bin"), &tv_in_path).unwrap(),
            PathBuf::from("/x/bin/tv")
        );
        let none = |_: &Path| false;
        let Err(searched) = find_binary("", Some("/x/bin:/opt/homebrew/bin"), &none) else {
            panic!("expected a missing binary");
        };
        assert_eq!(searched.len(), 6, "no place twice: {searched:?}");
        assert!(searched.contains(&PathBuf::from("/usr/local/bin/llama-server")));
        assert!(searched.contains(&PathBuf::from("/usr/local/bin/tv")));
    }
}
