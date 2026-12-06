use std::io::{self, IsTerminal, Write};
use std::path::Path;

use crate::Result;
use crate::commands::transcript::discovery;

pub(super) fn discover(cwd: &Path, yes: bool, as_json: bool) -> Result<()> {
    let mut report = discovery::run(cwd, false)?;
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
    if report.can_use_automatic {
        let mut approved = yes;
        if !yes && !as_json && io::stdin().is_terminal() {
            print!("Return to automatic discovery for future lookups? [y/N] ");
            io::stdout().flush()?;
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            approved = matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes");
        }
        if approved {
            report = discovery::run(cwd, true)?;
        }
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
