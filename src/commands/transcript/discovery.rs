//! Confirmed, config-only return from a legacy Claude folder to automatic lookup.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::ProjectConfig;
use crate::transcript_files::{default_claude_transcripts_dir, is_conventional_claude_dir};
use crate::{MemhubError, Result, db};

#[derive(Debug, Serialize)]
pub struct DiscoveryReport {
    pub configured_dir: Option<PathBuf>,
    pub automatic_dir: PathBuf,
    pub can_use_automatic: bool,
    pub switched: bool,
    #[serde(skip)]
    config_path: PathBuf,
}

/// Preview without an approved selection, or revalidate that selection before editing.
pub(crate) fn run(start: &Path, approved: Option<&DiscoveryReport>) -> Result<DiscoveryReport> {
    // Do not open the DB: even previewing must not scrape or prune historical sessions.
    let paths = db::discover_project_paths(start)?;
    let mut raw = std::fs::read_to_string(&paths.config_path)?;
    let config: ProjectConfig = toml::from_str(&raw)?;
    let automatic_dir = default_claude_transcripts_dir(start).ok_or_else(|| {
        MemhubError::InvalidInput(
            "cannot derive the Claude transcript folder from the current checkout and home directory"
                .to_string(),
        )
    })?;
    let configured_dir = (!config.metrics.claude_transcripts_dir.is_empty())
        .then(|| PathBuf::from(&config.metrics.claude_transcripts_dir));
    let can_use_automatic = configured_dir
        .as_ref()
        .is_some_and(|dir| is_conventional_claude_dir(dir) && dir != &automatic_dir);
    if let Some(displayed) = approved {
        if !can_use_automatic
            || paths.config_path != displayed.config_path
            || configured_dir.as_deref().map(Path::as_os_str)
                != displayed.configured_dir.as_deref().map(Path::as_os_str)
            || automatic_dir != displayed.automatic_dir
        {
            return Err(MemhubError::InvalidInput(
                "Claude transcript discovery selection changed; rerun `memhub transcript discover` to review the current paths"
                    .to_string(),
            ));
        }
        clear_override(&mut raw)?;
        super::super::hook::write_atomic(&paths.config_path, raw.as_bytes())?;
    }
    Ok(DiscoveryReport {
        configured_dir,
        automatic_dir,
        can_use_automatic,
        switched: approved.is_some(),
        config_path: paths.config_path,
    })
}

fn clear_override(raw: &mut String) -> Result<()> {
    #[derive(Deserialize)]
    struct Config {
        metrics: Metrics,
    }
    #[derive(Deserialize)]
    struct Metrics {
        claude_transcripts_dir: toml::Spanned<String>,
    }
    // The TOML parser locates the value even for dotted keys and multiline strings.
    // Leave every unrelated byte (including comments and unknown keys) untouched.
    let config: Config = toml::from_str(raw)?;
    raw.replace_range(config.metrics.claude_transcripts_dir.span(), "\"\"");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_reset_only_edits_the_parsed_override_value() {
        for (prefix, value, suffix) in [
            (
                "# handwritten\r\n[metrics]\r\nclaude_transcripts_dir  = ",
                "'old'",
                " # keep\r\nunknown = 12\r\n",
            ),
            (
                "metrics.'claude_transcripts_dir' = ",
                "\"old\\\\folder\"",
                "\n[future]\nname = 'old'\n",
            ),
            (
                "metrics = { claude_transcripts_dir = ",
                "'''\nold\nfolder'''",
                ", unknown = 'keep' }\n",
            ),
            (
                "[metrics]\nclaude_transcripts_dir = ",
                "\"\"\"\nold\\\n    folder\"\"\"",
                " # keep\n",
            ),
        ] {
            let mut raw = format!("{prefix}{value}{suffix}");
            clear_override(&mut raw).unwrap();
            assert_eq!(raw, format!("{prefix}\"\"{suffix}"));
        }
    }

    #[test]
    fn transcript_reset_parse_errors_leave_input_untouched() {
        for input in [
            "[metrics]\nclaude_transcripts_dir = 12\n",
            "[metrics]\nclaude_transcripts_dir = 'unterminated",
        ] {
            let mut raw = input.to_string();
            assert!(clear_override(&mut raw).is_err());
            assert_eq!(raw, input);
        }
    }
}
