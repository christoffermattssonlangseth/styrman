//! The fake daemon in chaos mode, for the app's crash rehearsal
//! (`ios/scripts/crash-rehearsal.sh`). A real styrd in its own throwaway home
//! folder; nothing of the owner's Styrman, ~/.claude or agents is touched.
//!
//!     styr-chaos-daemon --control DIR [--seed N] [--port P] [--seconds S]
//!
//! Prints `CHAOS seed=N port=P` first. `touch DIR/pair-iphone` and
//! `DIR/link-iphone` appears with a `styrman://pair` link for the app's
//! `STYR_AUTOPAIR`. Runs for `--seconds` (default 600) or until `DIR/stop`
//! exists, then prints what it did.

use std::path::PathBuf;
use std::time::{Duration, Instant};
use styr_testkit::TestDaemon;
use styr_testkit::chaos::{Chaos, ChaosConfig};

fn main() -> anyhow::Result<()> {
    let mut seed: Option<u64> = None;
    let mut port: u16 = 47219;
    let mut seconds: u64 = 600;
    let mut control: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || args.next().ok_or_else(|| anyhow::anyhow!("{a} needs a value"));
        match a.as_str() {
            "--seed" => seed = Some(value()?.parse()?),
            "--port" => port = value()?.parse()?,
            "--seconds" => seconds = value()?.parse()?,
            "--control" => control = Some(PathBuf::from(value()?)),
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let control = control.ok_or_else(|| anyhow::anyhow!("--control DIR is needed"))?;
    std::fs::create_dir_all(&control)?;
    let seed = seed.unwrap_or_else(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64 % 1_000_000_000)
            .unwrap_or(1)
    });
    println!("CHAOS seed={seed} port={port}");

    let mut daemon = TestDaemon::start_as_owner_on_port(port);
    let mut chaos = Chaos::new(ChaosConfig::new(seed), Some(control.clone()));
    chaos.begin(&daemon);
    std::fs::write(control.join("ready"), seed.to_string())?;

    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end && !control.join("stop").exists() {
        chaos.run_until(&mut daemon, (Instant::now() + Duration::from_secs(2)).min(end));
    }
    let r = &chaos.report;
    println!(
        "CHAOS done seed={seed}: {} turns, {} hooks, {} drops, {} deleted, {} ended",
        r.turns, r.hooks, r.drops, r.deleted, r.ended
    );
    Ok(())
}
