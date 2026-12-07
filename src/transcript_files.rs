//! Agent transcript path and session-id conventions shared by the optional
//! metrics scraper and the always-available transcript archiver.
//!
//! This module deliberately lives outside `metrics`: hibernating token
//! accounting must not disable archival, and the two callers must still use
//! one definition of each agent's on-disk layout.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::Result;
use crate::git_checkout::{binding_error, can_share_worktree_memory};

pub(crate) fn detect_codex_sessions_dir() -> Option<PathBuf> {
    let home = crate::db::home_dir().ok()?;
    let candidate = home.join(".codex/sessions");
    candidate.is_dir().then_some(candidate)
}

/// Compute the conventional folder only for the selected store or a registered peer.
pub(crate) fn default_claude_transcripts_dir(start: &Path, memory_root: &Path) -> Result<PathBuf> {
    let start = start.canonicalize()?;
    let memory_root = memory_root.canonicalize()?;
    // A nearer Git boundary can belong to a different project even without .memhub.
    let root = start
        .ancestors()
        .find(|dir| {
            *dir == memory_root
                || !fs::symlink_metadata(dir.join(".git"))
                    .is_err_and(|err| err.kind() == ErrorKind::NotFound)
        })
        .filter(|root| *root == memory_root || can_share_worktree_memory(&start, root, &memory_root))
        .ok_or_else(|| {
            binding_error(format!(
                "cannot use automatic Claude transcript discovery from '{}' with the memory store at '{}'; +                 run from its checkout or initialize this checkout separately",
                start.display(),
                memory_root.display(),
            ))
        })?;
    Ok(crate::db::home_dir()?
        .join(".claude/projects")
        .join(encode_claude_project_dir(root)))
}

pub(crate) fn resolve_claude_transcripts_dir(
    configured: &str,
    start: &Path,
    memory_root: &Path,
) -> Result<PathBuf> {
    if configured.is_empty() {
        default_claude_transcripts_dir(start, memory_root)
    } else {
        Ok(PathBuf::from(configured))
    }
}

/// Legacy inferred paths have an encoded absolute checkout name under .claude/projects.
pub(crate) fn is_conventional_claude_dir(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let encoded_absolute = name.starts_with('-')
        || name.starts_with("UNC-")
        || (name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && name.get(1..3) == Some("--"));
    encoded_absolute
        && path
            .parent()
            .is_some_and(|parent| parent.ends_with(".claude/projects"))
}

pub(crate) fn encode_claude_project_dir(abs: &Path) -> String {
    const LIMIT: usize = 200;
    let path_str = abs.to_string_lossy();
    // Rust canonicalization adds a Windows verbatim prefix; Claude uses native DOS/UNC spelling.
    let unc;
    let path = if let Some(share) = path_str.strip_prefix(r"\\?\UNC\") {
        unc = format!(r"\\{share}");
        unc.as_str()
    } else {
        path_str.strip_prefix(r"\\?\").unwrap_or(&path_str)
    };
    #[cfg(target_os = "macos")]
    use unicode_normalization::UnicodeNormalization;
    #[cfg(target_os = "macos")]
    let normalized: String = path.nfc().collect();
    #[cfg(target_os = "macos")]
    let path = normalized.as_str();

    // The vendor regex replaces one UTF-16 code unit at a time, even for supplementary characters.
    let mut units = path.encode_utf16();
    let mut encoded: String = units
        .by_ref()
        .take(LIMIT)
        .map(|unit| {
            char::from_u32(u32::from(unit))
                .filter(char::is_ascii_alphanumeric)
                .unwrap_or('-')
        })
        .collect();
    if units.next().is_some() {
        encoded.push('-');
        encoded.extend(claude_path_hash(path));
    }
    encoded
}

// Matches the transcript project key in Claude Code 2.1.332 and Agent SDK 0.3.332.
fn claude_path_hash(path: &str) -> impl Iterator<Item = char> {
    let mut hash = path
        .encode_utf16()
        .fold(0_i32, |h, unit| {
            h.wrapping_mul(31).wrapping_add(i32::from(unit))
        })
        .unsigned_abs();
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit(hash % 36, 36).unwrap());
        hash /= 36;
        if hash == 0 {
            return digits.into_iter().rev();
        }
    }
}

pub fn claude_session_id_from_path(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn codex_session_id_from_path(path: &Path) -> Option<String> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    let uuid = parts[parts.len() - 5..].join("-");
    Some(format!("codex:{uuid}"))
}

pub fn find_claude_transcript(dir: &Path, session_id: &str) -> Option<PathBuf> {
    let candidate = dir.join(format!("{session_id}.jsonl"));
    candidate.is_file().then_some(candidate)
}

pub fn find_codex_transcript(dir: &Path, session_id: &str) -> Option<PathBuf> {
    for l1 in read_subdirs(dir) {
        for l2 in read_subdirs(&l1) {
            for l3 in read_subdirs(&l2) {
                let files = match fs::read_dir(&l3) {
                    Ok(entries) => entries,
                    Err(_) => continue,
                };
                for entry in files.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                        && codex_session_id_from_path(&path).as_deref() == Some(session_id)
                    {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

fn read_subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                out.push(entry.path());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventional_transcript_folders_are_recognized_without_existing() {
        for name in ["-workspace-old", "Q--workspace-old", "UNC-server-share-old"] {
            assert!(is_conventional_claude_dir(
                &Path::new(".claude/projects").join(name)
            ));
        }
        for path in [
            ".claude/projects/custom",
            "custom/-workspace-old",
            ".claude/projects/-workspace-old/nested",
        ] {
            assert!(!is_conventional_claude_dir(Path::new(path)));
        }
    }

    #[test]
    fn claude_project_dir_encoding_matches_agent_layouts() {
        assert_eq!(
            encode_claude_project_dir(Path::new(r"\\?\C:\Users\Kninetimmy\memhub")),
            "C--Users-Kninetimmy-memhub"
        );
        assert_eq!(
            encode_claude_project_dir(Path::new("/repo/.claude/worktrees/Tópïc_😀")),
            "-repo--claude-worktrees-T-p-c---"
        );
        assert_eq!(
            encode_claude_project_dir(Path::new(
                r"\\?\UNC\server\share\.claude\worktrees\topic_fix"
            )),
            "--server-share--claude-worktrees-topic-fix"
        );
    }

    #[test]
    fn claude_project_dir_hashes_only_paths_beyond_the_200_unit_limit() {
        // Expected names from Anthropic's published Agent SDK 0.3.332 encoder.
        let unix_pad = "a".repeat(170);
        let win_pad = "a".repeat(168);
        let unix = format!("/repo/{unix_pad}/.claude/worktrees/topic");
        let win = format!(r"\\?\C:\repo\{win_pad}\.claude\worktrees\topic");
        let unix_key = format!("-repo-{unix_pad}--claude-worktrees-topic");
        let win_key = format!("C--repo-{win_pad}--claude-worktrees-topic");
        assert_eq!(unix_key.len(), 200);
        assert_eq!(win_key.len(), 200);
        assert_eq!(encode_claude_project_dir(Path::new(&unix)), unix_key);
        assert_eq!(encode_claude_project_dir(Path::new(&win)), win_key);
        for (path, expected) in [
            (format!("{unix}A"), format!("{unix_key}-l83ps1")),
            (format!("{unix}B"), format!("{unix_key}-l83ps2")),
            (format!("{unix}_😀"), format!("{unix_key}-bgy0hu")),
            (format!("{win}_A"), format!("{win_key}-dazu4u")),
        ] {
            assert_eq!(encode_claude_project_dir(Path::new(&path)), expected);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn claude_project_dir_uses_composed_macos_path_spelling() {
        assert_eq!(
            encode_claude_project_dir(Path::new("/repo/.claude/worktrees/Cafe\u{301}")),
            "-repo--claude-worktrees-Caf-"
        );
    }
}
