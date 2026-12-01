//! Read-aloud audio for the phone, made on this Mac with Kokoro (see
//! `styr_core::voice`). One worker process, started on first use and kept warm;
//! it exits by itself after a while unused and is started again when needed.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use styr_core::voice;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Loading the model (and MLX compiling its kernels) the first time.
const START_TIMEOUT: Duration = Duration::from_secs(120);
const SPEAK_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_AUDIO: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum SpeechError {
    #[error("read-aloud isn't set up on this Mac (run `styr voice setup`)")]
    NotSetUp,
    #[error("{0}")]
    Failed(String),
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

#[derive(Default)]
pub struct Speech {
    worker: tokio::sync::Mutex<Option<Worker>>,
}

#[derive(serde::Deserialize)]
struct Header {
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    bytes: usize,
    #[serde(default)]
    error: Option<String>,
}

impl Speech {
    /// Starts the worker if it isn't running, so the first reply reads without the wait.
    pub async fn warm(&self, data_dir: &Path) -> Result<(), SpeechError> {
        let mut w = self.worker.lock().await;
        Self::running(&mut w, data_dir).await.map(|_| ())
    }

    /// `text` as WAV audio.
    pub async fn say(
        &self,
        data_dir: &Path,
        text: &str,
        voice: &str,
        speed: f32,
    ) -> Result<Vec<u8>, SpeechError> {
        let line =
            serde_json::json!({"text": text, "voice": voice, "speed": speed}).to_string() + "\n";
        let mut w = self.worker.lock().await;
        // A worker that exited while idle shows up only when written to: try a fresh one once.
        for attempt in 0..2 {
            let worker = Self::running(&mut w, data_dir).await?;
            match tokio::time::timeout(SPEAK_TIMEOUT, Self::ask(worker, &line)).await {
                Ok(Ok(Ok(audio))) => return Ok(audio),
                Ok(Ok(Err(message))) => return Err(SpeechError::Failed(message)),
                Ok(Err(e)) if attempt == 0 => {
                    tracing::info!("voice worker gone ({e}); starting it again");
                    *w = None;
                }
                Ok(Err(e)) => {
                    *w = None;
                    return Err(SpeechError::Failed(format!("voice worker failed: {e}")));
                }
                Err(_) => {
                    // Mid-answer: its output can't be trusted any more.
                    *w = None;
                    return Err(SpeechError::Failed("reading took too long".into()));
                }
            }
        }
        unreachable!()
    }

    /// Outer error: the pipe broke. Inner error: the worker's own message.
    async fn ask(w: &mut Worker, line: &str) -> std::io::Result<Result<Vec<u8>, String>> {
        w.stdin.write_all(line.as_bytes()).await?;
        w.stdin.flush().await?;
        let header = read_header(&mut w.stdout).await?;
        if !header.ok {
            return Ok(Err(header
                .error
                .unwrap_or_else(|| "couldn't read it".into())));
        }
        if header.bytes > MAX_AUDIO {
            return Err(std::io::Error::other("answer too large"));
        }
        let mut audio = vec![0; header.bytes];
        w.stdout.read_exact(&mut audio).await?;
        Ok(Ok(audio))
    }

    async fn running<'a>(
        slot: &'a mut Option<Worker>,
        data_dir: &Path,
    ) -> Result<&'a mut Worker, SpeechError> {
        if let Some(w) = slot.as_mut()
            && matches!(w.child.try_wait(), Ok(Some(_)))
        {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(start(data_dir).await?);
        }
        Ok(slot.as_mut().expect("just set"))
    }
}

async fn read_header(out: &mut BufReader<ChildStdout>) -> std::io::Result<Header> {
    let mut line = String::new();
    if out.read_line(&mut line).await? == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "worker exited",
        ));
    }
    serde_json::from_str(&line).map_err(std::io::Error::other)
}

async fn start(data_dir: &Path) -> Result<Worker, SpeechError> {
    if !voice::installed(data_dir) {
        return Err(SpeechError::NotSetUp);
    }
    let failed =
        |what: &str, e: &dyn std::fmt::Display| SpeechError::Failed(format!("{what}: {e}"));
    let script =
        voice::write_worker(data_dir).map_err(|e| failed("writing the voice worker", &e))?;
    let log_path = voice::dir(data_dir).join("worker.log");
    let log = std::fs::File::create(&log_path).map_err(|e| failed("opening worker.log", &e))?;
    let t = std::time::Instant::now();
    let mut cmd = Command::new(voice::python(data_dir));
    cmd.arg(&script)
        .current_dir(voice::dir(data_dir))
        // The model was downloaded by `styr voice setup`; don't ask Hugging Face each start.
        .env("HF_HUB_OFFLINE", "1")
        .env("TOKENIZERS_PARALLELISM", "false")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log))
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| failed("starting the voice worker", &e))?;
    let mut w = Worker {
        stdin: child.stdin.take().expect("piped"),
        stdout: BufReader::new(child.stdout.take().expect("piped")),
        child,
    };
    match tokio::time::timeout(START_TIMEOUT, read_header(&mut w.stdout)).await {
        Ok(Ok(h)) if h.ready => {
            tracing::info!(secs = t.elapsed().as_secs_f32(), "voice worker ready");
            Ok(w)
        }
        Ok(Ok(_)) => Err(SpeechError::Failed(
            "voice worker said something unexpected".into(),
        )),
        Ok(Err(_)) => {
            let tail = std::fs::read_to_string(&log_path).unwrap_or_default();
            let last = tail
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("")
                .trim();
            tracing::warn!(log = %log_path.display(), "voice worker failed to start: {last}");
            Err(SpeechError::Failed(format!(
                "the voice worker didn't start ({last}); see {}",
                log_path.display()
            )))
        }
        Err(_) => Err(SpeechError::Failed(
            "the voice worker took too long to start".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A stand-in for the worker: the same protocol, answering `RIFF` for any text,
    /// an error for "fail", and exiting after `serve` answers.
    fn fake_worker(serve: u32) -> tempfile::TempDir {
        let data = tempfile::tempdir().unwrap();
        let python = voice::python(data.path());
        std::fs::create_dir_all(python.parent().unwrap()).unwrap();
        std::fs::write(
            &python,
            format!(
                r#"#!/bin/sh
echo '{{"ready": true}}'
n=0
while [ $n -lt {serve} ] && read -r line; do
  n=$((n+1))
  case "$line" in
    *'"text":"fail"'*) echo '{{"ok": false, "error": "no voice"}}' ;;
    *) echo '{{"ok": true, "bytes": 4}}'; printf RIFF ;;
  esac
done
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
        data
    }

    #[tokio::test]
    async fn reads_through_the_worker_and_restarts_it_once_gone() {
        let data = fake_worker(1);
        let speech = Speech::default();
        assert_eq!(
            speech
                .say(data.path(), "hi", "af_heart", 1.0)
                .await
                .unwrap(),
            b"RIFF"
        );
        // The worker exited (as it does when idle): a new one answers.
        assert_eq!(
            speech
                .say(data.path(), "again", "af_heart", 1.0)
                .await
                .unwrap(),
            b"RIFF"
        );
    }

    #[tokio::test]
    async fn the_workers_own_error_comes_back() {
        let data = fake_worker(5);
        let speech = Speech::default();
        match speech.say(data.path(), "fail", "af_heart", 1.0).await {
            Err(SpeechError::Failed(m)) => assert_eq!(m, "no voice"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            speech
                .say(data.path(), "ok", "af_heart", 1.0)
                .await
                .unwrap(),
            b"RIFF"
        );
    }

    #[tokio::test]
    async fn not_set_up_says_so() {
        let data = tempfile::tempdir().unwrap();
        assert!(matches!(
            Speech::default()
                .say(data.path(), "hi", "af_heart", 1.0)
                .await,
            Err(SpeechError::NotSetUp)
        ));
    }
}
