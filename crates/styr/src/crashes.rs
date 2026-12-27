//! `styr crashes`: the app's crash cards on this Mac, and what the install
//! scripts tell them (each build's symbols, installs and the watchdog's rollbacks).

use anyhow::Result;
use std::path::PathBuf;
use styrd::daemon::crashes;

#[derive(clap::Subcommand)]
pub enum CrashesCmd {
    /// Keep an installed build's symbols for its crash cards: a build products
    /// folder, an .app or a .dSYM (the last 10 builds are kept).
    KeepSymbols {
        /// The build's commit.
        commit: String,
        /// Build products folder, .app or .dSYM.
        path: PathBuf,
    },
    /// Note that a build was installed on the phone.
    Installed { commit: String },
    /// Note that the watchdog took a build off the phone again.
    RolledBack {
        commit: String,
        /// The build put back.
        #[arg(long)]
        to: Option<String>,
    },
}

pub fn run(action: Option<CrashesCmd>) -> Result<()> {
    let data = styr_core::paths::Paths::resolve().data_dir;
    match action {
        None => {
            let mac = crashes::mac_reports_dir(&data);
            let cards = crashes::cards(&data, mac.as_deref());
            if cards.is_empty() {
                println!("No crashes of the app in the last 30 days.");
            }
            for card in cards {
                println!(
                    "{} app crashed · {} · build {} · {}×  [{}]",
                    card.app,
                    card.place,
                    card.build.as_deref().unwrap_or("unknown"),
                    card.count,
                    card.key
                );
                println!("  {}", card.reason);
                if let Some(r) = &card.rolled_back {
                    println!("  {r}");
                }
                for f in card.frames.iter().take(6) {
                    let at = f.location.as_deref().map(|l| format!(" ({l})")).unwrap_or_default();
                    println!("    {} {}{at}", f.address, f.symbol.as_deref().unwrap_or(""));
                }
                if let Some(why) = &card.unsymbolicated {
                    println!("  {why}");
                }
            }
        }
        Some(CrashesCmd::KeepSymbols { commit, path }) => {
            let uuids = crashes::keep_symbols(&data, &commit, &path)?;
            println!("Kept the symbols of {commit} ({}).", uuids.join(", "));
        }
        Some(CrashesCmd::Installed { commit }) => {
            crashes::note_install(&data, "installed", &commit, None)?;
        }
        Some(CrashesCmd::RolledBack { commit, to }) => {
            crashes::note_install(&data, "rolled_back", &commit, to.as_deref())?;
        }
    }
    Ok(())
}
