use anyhow::{Context, Result};
use clap::Subcommand;
use std::io::ErrorKind;
use styr_core::paths::Paths;
use styrd::daemon::slack::{CONFIG_FILE, Config};

#[derive(Subcommand)]
pub(crate) enum SlackCmd {
    /// Configure one-way Slack notifications for a channel.
    Set {
        #[arg(long)]
        token: String,
        #[arg(long)]
        channel: String,
        /// Include command titles, question text, and reply excerpts.
        #[arg(long)]
        details: bool,
        /// Include shared sessions and finished turns.
        #[arg(long)]
        finished: bool,
    },
    /// Show the channel and notification settings.
    Status,
    /// Post a test message directly to Slack.
    Test,
    /// Disable Slack notifications.
    Off,
}

pub(crate) fn run(action: SlackCmd) -> Result<()> {
    let dir = Paths::resolve().data_dir;
    match action {
        SlackCmd::Set {
            token,
            channel,
            details,
            finished,
        } => {
            Config {
                token,
                channel,
                details,
                finished,
            }
            .write(&dir)?;
            println!("Slack notifications on");
        }
        SlackCmd::Status => match Config::load(&dir)? {
            Some(config) => println!(
                "Slack channel {} (token: ********, details: {}, finished: {})",
                config.channel, config.details, config.finished
            ),
            None => println!("Slack notifications off"),
        },
        SlackCmd::Test => {
            let config = Config::load(&dir)?
                .context("Slack notifications are off. Run styr slack set first.")?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(config.test_message())?;
            println!("Slack test message sent to {}", config.channel);
        }
        SlackCmd::Off => {
            if let Err(error) = std::fs::remove_file(dir.join(CONFIG_FILE))
                && error.kind() != ErrorKind::NotFound
            {
                return Err(error).context("removing slack.json");
            }
            println!("Slack notifications off");
        }
    }
    Ok(())
}
