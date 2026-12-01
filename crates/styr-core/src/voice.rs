//! Read-aloud on this Mac: Kokoro-82M through MLX, in a Python environment of its
//! own that `styr voice setup` makes (`<data>/voice`). styrd runs the worker and the
//! phone fetches the audio over its usual connection (`POST /v1/speech`); without
//! it the phone reads with its own voices.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The worker script, written next to the environment each time it's started.
pub const WORKER: &str = include_str!("kokoro_worker.py");

/// What `styr voice setup` installs (versions checked together on Apple Silicon).
pub const PYTHON: &str = "3.12";
pub const PACKAGES: &[&str] = &[
    "mlx-audio==0.6.9",
    "misaki[en]==0.9.4",
    "soundfile==0.14.0",
    // misaki would otherwise pip-install it on first use.
    "en_core_web_sm @ https://github.com/explosion/spacy-models/releases/download/en_core_web_sm-3.8.0/en_core_web_sm-3.8.0-py3-none-any.whl",
];

/// The most text one request may carry (the phone sends a reply in chunks).
pub const MAX_TEXT: usize = 4000;

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join("voice")
}

pub fn python(data_dir: &Path) -> PathBuf {
    dir(data_dir).join("venv/bin/python")
}

pub fn worker_path(data_dir: &Path) -> PathBuf {
    dir(data_dir).join("kokoro_worker.py")
}

/// Whether `styr voice setup` has run (and its Python is still there).
pub fn installed(data_dir: &Path) -> bool {
    python(data_dir).exists()
}

/// Writes the worker script if it's missing or out of date.
pub fn write_worker(data_dir: &Path) -> std::io::Result<PathBuf> {
    let path = worker_path(data_dir);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(WORKER) {
        std::fs::create_dir_all(dir(data_dir))?;
        std::fs::write(&path, WORKER)?;
    }
    Ok(path)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VoiceInfo {
    pub id: String,
    pub name: String,
    /// "American" or "British".
    pub accent: String,
    pub female: bool,
}

/// The English voices worth offering, best first (Kokoro's own grades).
pub fn catalog() -> Vec<VoiceInfo> {
    [
        ("af_heart", "Heart"),
        ("af_bella", "Bella"),
        ("am_michael", "Michael"),
        ("am_fenrir", "Fenrir"),
        ("bf_emma", "Emma"),
        ("am_puck", "Puck"),
        ("af_nicole", "Nicole"),
        ("af_aoede", "Aoede"),
        ("af_kore", "Kore"),
        ("af_sarah", "Sarah"),
        ("bm_george", "George"),
        ("bm_fable", "Fable"),
        ("bf_isabella", "Isabella"),
        ("bm_lewis", "Lewis"),
        ("am_adam", "Adam"),
        ("am_echo", "Echo"),
    ]
    .into_iter()
    .map(|(id, name)| VoiceInfo {
        id: id.into(),
        name: name.into(),
        accent: if id.starts_with('b') {
            "British"
        } else {
            "American"
        }
        .into(),
        female: id.as_bytes()[1] == b'f',
    })
    .collect()
}

pub fn known_voice(id: &str) -> bool {
    catalog().iter().any(|v| v.id == id)
}

/// `GET /v1/speech`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeechStatus {
    /// Set up on this Mac (`styr voice setup`).
    pub ready: bool,
    pub voices: Vec<VoiceInfo>,
}

/// `POST /v1/speech`; the answer is WAV audio.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeechRequest {
    pub text: String,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub speed: Option<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ids_are_english_kokoro_voices() {
        for v in catalog() {
            assert!(v.id.starts_with('a') || v.id.starts_with('b'), "{}", v.id);
            assert!(matches!(&v.id[1..3], "f_" | "m_"), "{}", v.id);
        }
        assert!(known_voice("af_heart"));
        assert!(!known_voice("../../etc/passwd"));
    }
}
