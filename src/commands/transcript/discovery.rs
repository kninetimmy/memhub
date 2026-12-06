//! Confirmed, config-only return from a legacy Claude folder to automatic lookup.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::ProjectConfig;
use crate::transcript_files::{default_claude_transcripts_dir, is_conventional_claude_dir};
use crate::{MemhubError, Result, db};

#[derive(Debug, Serialize)]
pub struct DiscoveryReport {
    pub configured_dir: Option<PathBuf>,
    pub automatic_dir: PathBuf,
    pub can_use_automatic: bool,
    pub switched: bool,
}

pub fn run(start: &Path, approved: bool) -> Result<DiscoveryReport> {
    // Do not open the DB: even previewing must not scrape or prune historical sessions.
    let paths = db::discover_paths(start)?;
    let mut config = ProjectConfig::load(&paths.config_path)?;
    let automatic_dir = default_claude_transcripts_dir(&paths.repo_root).ok_or_else(|| {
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
    let switched = approved && can_use_automatic;
    if switched {
        config.metrics.claude_transcripts_dir.clear();
        config.save(&paths.config_path)?;
    }
    Ok(DiscoveryReport {
        configured_dir,
        automatic_dir,
        can_use_automatic,
        switched,
    })
}
