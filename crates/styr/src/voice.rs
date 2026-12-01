//! `styr voice`: set up read-aloud with Kokoro on this Mac (see `styr_core::voice`).

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use styr_core::paths::Paths;
use styr_core::voice;

const MODEL: &str = "prince-canuma/Kokoro-82M";

fn uv() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("uv"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .chain([
            home.join(".local/bin/uv"),
            home.join(".cargo/bin/uv"),
            "/opt/homebrew/bin/uv".into(),
            "/usr/local/bin/uv".into(),
        ])
        .find(|p| p.is_file())
}

fn run(what: &str, cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("couldn't run {what}"))?;
    if !status.success() {
        bail!("{what} failed ({status})");
    }
    Ok(())
}

pub fn setup() -> Result<()> {
    if !(cfg!(target_os = "macos") && cfg!(target_arch = "aarch64")) {
        bail!("read-aloud with Kokoro needs a Mac with Apple Silicon (it runs on MLX)");
    }
    let Some(uv) = uv() else {
        bail!(
            "this needs uv, the Python package manager: `brew install uv`, then run `styr voice setup` again"
        );
    };
    let data = Paths::resolve().data_dir;
    let dir = voice::dir(&data);
    std::fs::create_dir_all(&dir)?;
    let venv = dir.join("venv");
    println!(
        "Read-aloud with Kokoro-82M (Apache 2.0), in {}",
        dir.display()
    );
    println!("1/3 Python {} environment", voice::PYTHON);
    run(
        "uv venv",
        Command::new(&uv)
            .args(["venv", "-q", "--allow-existing", "--python", voice::PYTHON])
            .arg(&venv),
    )?;
    let python = voice::python(&data);
    println!("2/3 packages: mlx-audio, misaki, spaCy's small English model");
    run(
        "uv pip install",
        Command::new(&uv)
            .args(["pip", "install", "-q", "--python"])
            .arg(&python)
            .args(voice::PACKAGES),
    )?;
    println!("3/3 the model (about 330 MB, once)");
    run(
        "downloading the model",
        Command::new(&python).args([
            "-c",
            &format!("from huggingface_hub import snapshot_download; snapshot_download({MODEL:?})"),
        ]),
    )?;
    check(&data)?;
    if crate::service::is_loaded() && crate::service::is_background_job() {
        // launchd throttles a Background job's children: reading would lag.
        println!("Updating the styrd service so the voice runs at full speed (styrd restarts)");
        crate::service::install_quiet()?;
    }
    println!(
        "Done. Your phone reads replies with these voices from now on (Settings › Voice); \
         if the Mac can't be reached, it uses its own."
    );
    Ok(())
}

/// Reads one sentence the way styrd will, and says how long it took.
fn check(data: &Path) -> Result<()> {
    let script = voice::write_worker(data)?;
    run(
        "the voice check",
        Command::new(voice::python(data))
            .arg(script)
            .arg("--check")
            .env("HF_HUB_OFFLINE", "1")
            .env("TOKENIZERS_PARALLELISM", "false"),
    )
}

pub fn status() -> Result<()> {
    let data = Paths::resolve().data_dir;
    if voice::installed(&data) {
        println!(
            "read-aloud: Kokoro, set up in {}",
            voice::dir(&data).display()
        );
        check(&data)
    } else {
        println!("read-aloud: not set up; the phone uses its own voices (`styr voice setup`)");
        Ok(())
    }
}

pub fn remove() -> Result<()> {
    let data = Paths::resolve().data_dir;
    let dir = voice::dir(&data);
    if !dir.exists() {
        println!("read-aloud isn't set up; nothing to remove");
        return Ok(());
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("removing {}", dir.display()))?;
    println!(
        "removed {}; the phone reads with its own voices again. The model stays in \
         ~/.cache/huggingface (delete models--prince-canuma--Kokoro-82M there to free it)",
        dir.display()
    );
    Ok(())
}
