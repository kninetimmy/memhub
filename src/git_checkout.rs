//! Git checkout identity and registration checks shared by project discovery and MCP binding.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{MemhubError, Result};

/// Allow a cache-only metadata directory to defer to memory in a registered peer checkout.
/// Missing or unverifiable Git identity leaves the local discovery result in place.
pub(crate) fn can_share_worktree_memory(
    start: &Path,
    local_root: &Path,
    memory_root: &Path,
) -> bool {
    let (Ok(Some(code)), Ok(Some(memory)), Ok(local_root), Ok(memory_root)) = (
        GitCheckout::inspect(start),
        GitCheckout::inspect(memory_root),
        fs::canonicalize(local_root),
        fs::canonicalize(memory_root),
    ) else {
        return false;
    };
    code.root == local_root
        && memory.root == memory_root
        && code.root != memory.root
        && code.git_dir != memory.git_dir
        && memory.verify_shared_repository(&code).is_ok()
}

#[derive(Debug, Clone)]
pub(crate) struct GitCheckout {
    pub(crate) root: PathBuf,
    pub(crate) git_dir: PathBuf,
    pub(crate) common_dir: PathBuf,
}

impl GitCheckout {
    pub(crate) fn inspect(path: &Path) -> Result<Option<Self>> {
        let top = git(path, &["rev-parse", "--show-toplevel"])?;
        if !top.status.success() {
            let detail = String::from_utf8_lossy(&top.stderr);
            if detail.contains("not a git repository") {
                return Ok(None);
            }
            return Err(git_failure(path, "rev-parse --show-toplevel", &top.stderr));
        }
        let root = canonical_git_path("Git checkout root", &top.stdout)?;
        let dirs = git(
            path,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
            ],
        )?;
        if !dirs.status.success() {
            return Err(git_failure(path, "rev-parse Git directories", &dirs.stderr));
        }
        let mut lines = dirs.stdout.split(|byte| *byte == b'\n');
        let git_dir = canonical_git_path(
            "Git directory",
            lines
                .next()
                .ok_or_else(|| binding_error("Git did not report its directory"))?,
        )?;
        let common_dir = canonical_git_path(
            "Git common directory",
            lines
                .next()
                .ok_or_else(|| binding_error("Git did not report its common directory"))?,
        )?;
        Ok(Some(Self {
            root,
            git_dir,
            common_dir,
        }))
    }

    pub(crate) fn require(label: &str, path: &Path) -> Result<Self> {
        Self::inspect(path)?.ok_or_else(|| {
            binding_error(format!(
                "{label} '{}' is not a verifiable Git checkout",
                path.display()
            ))
        })
    }

    pub(crate) fn verify_shared_repository(&self, code: &Self) -> Result<()> {
        if self.common_dir != code.common_dir {
            return Err(binding_error(format!(
                "memory root '{}' and code root '{}' are unrelated Git repositories",
                self.root.display(),
                code.root.display()
            )));
        }
        require_registered_worktrees(&self.root, &self.root, &code.root)
    }
}

pub(crate) fn require_checkout_root(
    label: &str,
    supplied: &Path,
    checkout: &GitCheckout,
) -> Result<()> {
    if checkout.root != supplied {
        return Err(binding_error(format!(
            "{label} '{}' is not the checkout root Git reports ('{}')",
            supplied.display(),
            checkout.root.display()
        )));
    }
    Ok(())
}

pub(crate) fn require_registered_worktrees(
    repo: &Path,
    memory_root: &Path,
    code_root: &Path,
) -> Result<()> {
    let output = git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    if !output.status.success() {
        return Err(git_failure(
            repo,
            "worktree list --porcelain -z",
            &output.stderr,
        ));
    }
    let mut roots = Vec::new();
    for field in output.stdout.split(|byte| *byte == 0) {
        let Some(raw) = field.strip_prefix(b"worktree ") else {
            continue;
        };
        let text = std::str::from_utf8(raw).map_err(|_| {
            binding_error("Git reported a non-UTF-8 worktree path; binding is unverifiable")
        })?;
        if let Ok(root) = fs::canonicalize(text) {
            roots.push(root);
        }
    }
    for (label, expected) in [("memory root", memory_root), ("code root", code_root)] {
        if !roots.iter().any(|root| root == expected) {
            return Err(binding_error(format!(
                "{label} '{}' is not a currently registered Git worktree",
                expected.display()
            )));
        }
    }
    Ok(())
}

fn git(path: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .map_err(|error| {
            binding_error(format!(
                "could not verify Git binding at '{}': {error}",
                path.display()
            ))
        })
}

fn git_failure(path: &Path, operation: &str, stderr: &[u8]) -> MemhubError {
    let detail = String::from_utf8_lossy(stderr).trim().to_string();
    binding_error(format!(
        "Git {operation} failed at '{}': {}",
        path.display(),
        if detail.is_empty() {
            "no error detail"
        } else {
            &detail
        }
    ))
}

fn canonical_git_path(label: &str, raw: &[u8]) -> Result<PathBuf> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| binding_error(format!("{label} is not valid UTF-8")))?
        .trim_end_matches(['\r', '\n']);
    canonical_directory(label, Path::new(text))
}

pub(crate) fn canonical_directory(label: &str, path: &Path) -> Result<PathBuf> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        binding_error(format!(
            "{label} '{}' cannot be resolved: {error}",
            path.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(binding_error(format!(
            "{label} '{}' is not a directory",
            path.display()
        )));
    }
    Ok(canonical)
}

pub(crate) fn binding_error(message: impl Into<String>) -> MemhubError {
    MemhubError::Binding(message.into())
}
