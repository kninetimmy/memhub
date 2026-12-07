use std::io::{self, IsTerminal, Write};
use std::path::Path;

use crate::Result;
use crate::commands::transcript::discovery;

pub(super) fn discover(cwd: &Path, yes: bool, as_json: bool) -> Result<()> {
    discover_with_confirmation(cwd, yes, as_json, confirm_interactively)
}

fn confirm_interactively() -> Result<bool> {
    if !io::stdin().is_terminal() {
        return Ok(false);
    }
    print!("Return to automatic discovery for future lookups? [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn discover_with_confirmation(
    cwd: &Path,
    yes: bool,
    as_json: bool,
    confirm: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    let mut report = discovery::run(cwd, None)?;
    if !as_json {
        println!(
            "Configured Claude folder: {}",
            report
                .configured_dir
                .as_deref()
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "(automatic)".to_string())
        );
        println!(
            "Current checkout default: {}{}",
            report.automatic_dir.display(),
            if report.automatic_dir.is_dir() {
                ""
            } else {
                " (not created yet)"
            }
        );
    }
    if report.can_use_automatic && (yes || (!as_json && confirm()?)) {
        report = discovery::run(cwd, Some(&report))?;
    }
    if as_json {
        println!("{}", serde_json::json!({ "transcript_discovery": report }));
    } else if report.switched {
        println!(
            "Automatic discovery enabled for future lookups. Historical sessions and archives are unchanged."
        );
    } else if report.can_use_automatic {
        println!(
            "Setting unchanged. Run `memhub transcript discover --yes` to confirm automatic discovery. No sessions will be moved or imported."
        );
    } else if report.configured_dir.is_some() {
        println!("Configured folder preserved; no different conventional folder to reset.");
    } else {
        println!("Automatic discovery is already in use.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const CONFIG_PREFIX: &str =
        "project_name = 'fixture'\nlog_level = 'off'\n[metrics]\nclaude_transcripts_dir = ";
    const OLD_OVERRIDE: &str = "'/fixture/.claude/projects/-old'";

    #[test]
    fn transcript_confirmation_refuses_a_replaced_override() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join(".memhub");
        fs::create_dir(&metadata).unwrap();
        let config = metadata.join("config.toml");
        let replacement = format!("{CONFIG_PREFIX}'/fixture/.claude/projects/-new'\n# added\n");
        fs::write(&config, format!("{CONFIG_PREFIX}{OLD_OVERRIDE}\n")).unwrap();
        let result = discover_with_confirmation(temp.path(), false, false, || {
            fs::write(&config, &replacement)?;
            Ok(true)
        });
        assert_eq!(fs::read_to_string(&config).unwrap(), replacement);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("discovery selection changed")
        );
    }

    #[test]
    fn transcript_confirmation_preserves_unrelated_edits() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join(".memhub");
        fs::create_dir(&metadata).unwrap();
        let config = metadata.join("config.toml");
        let unrelated = "\n# edited while the prompt was open\n[future]\nlabel = 1\n";
        fs::write(&config, format!("{CONFIG_PREFIX}{OLD_OVERRIDE}\n")).unwrap();
        discover_with_confirmation(temp.path(), false, false, || {
            fs::write(&config, format!("{CONFIG_PREFIX}{OLD_OVERRIDE}{unrelated}"))?;
            Ok(true)
        })
        .unwrap();
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            format!("{CONFIG_PREFIX}\"\"{unrelated}")
        );
    }
}
