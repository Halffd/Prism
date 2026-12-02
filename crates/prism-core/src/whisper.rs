//! Local Whisper CLI plumbing, shared by every surface that transcribes
//! an audio file.
//!
//! Whisper runs as a command-line program: the host names the file and
//! the CLI writes a JSON report next to it. That is the whole contract,
//! and it belongs here rather than in each surface, so the desktop
//! composer's microphone button and the agent's
//! `transcribe_audio_file` tool build the same argv and read the same
//! report.
//!
//! Nothing in this module opens an audio device: capture is the host's
//! job (see `apps/slint`), and this module only turns a file into text.

use std::path::Path;
use std::process::Command;

/// Environment variable naming the Whisper executable.
pub const COMMAND_ENV: &str = "PRISM_WHISPER_CMD";
/// Environment variable naming the model passed to `-m`.
pub const MODEL_ENV: &str = "PRISM_WHISPER_MODEL";

/// The executable to run: the host's choice, or whisper.cpp's default.
pub fn command() -> String {
    std::env::var(COMMAND_ENV).unwrap_or_else(|_| "whisper-cli".to_string())
}

/// The model to pass to `-m`: a ggml weights file, or whatever the
/// host's build of the CLI expects.
pub fn model() -> String {
    std::env::var(MODEL_ENV).unwrap_or_else(|_| "ggml-base.bin".to_string())
}

/// The argv for transcribing `audio`, writing the JSON report beside
/// `prefix`.
///
/// The dialect is whisper.cpp's: `-m <model> -f <file> [-l <lang>] -oj
/// -of <prefix>`. A host that ships a different Whisper build (OpenAI's
/// CLI, say) passes its own argv — the parser below is the only other
/// thing it needs to reuse.
pub fn transcript_argv(
    model: &str,
    audio: &Path,
    prefix: &str,
    language: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-m".to_string(),
        model.to_string(),
        "-f".to_string(),
        audio.display().to_string(),
        // Write the JSON report, not the text file.
        "-oj".to_string(),
        "-of".to_string(),
        prefix.to_string(),
    ];
    if let Some(language) = language.map(str::trim).filter(|l| !l.is_empty()) {
        args.push("-l".to_string());
        args.push(language.to_string());
    }
    args
}

/// The transcript out of whisper.cpp's JSON report.
///
/// The report carries a `transcription` array whose rows hold a text
/// fragment and millisecond offsets; the transcript is the fragments
/// joined in order. An empty transcript is an error, so a silent file
/// never looks like a successful transcription.
pub fn parse_transcript(json: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid JSON: {e}"))?;
    let rows = value
        .get("transcription")
        .and_then(|t| t.as_array())
        .ok_or_else(|| "no transcription array in whisper output".to_string())?;
    let text = rows
        .iter()
        .filter_map(|row| row.get("text").and_then(|t| t.as_str()))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return Err("whisper produced an empty transcript".to_string());
    }
    Ok(text)
}

/// Transcribe one audio file with the given CLI and model.
///
/// The report lands at `<stem>.json` beside the file, which the CLI
/// writes itself; this reads it back. A missing executable, a failing
/// run and a missing report each carry their own reason.
pub fn transcribe_with(
    command: &str,
    model: &str,
    audio: &Path,
    language: Option<&str>,
) -> Result<String, String> {
    let prefix = audio.with_extension("prism-transcript");
    let json_path = format!("{}.json", prefix.display());
    let argv = transcript_argv(model, audio, &prefix.display().to_string(), language);
    let output = Command::new(command).args(&argv).output().map_err(|e| {
        format!("cannot run \"{command}\" ({e}). Install whisper.cpp or set {COMMAND_ENV}.")
    })?;
    if !output.status.success() {
        return Err(format!(
            "whisper exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let json = std::fs::read_to_string(&json_path).map_err(|e| {
        format!("no transcript at {json_path} ({e}); check the model file and the audio format")
    })?;
    parse_transcript(&json)
}

/// Transcribe one audio file with the CLI and model the environment
/// names — what a host that configures Whisper through env vars wants.
pub fn transcribe_file(audio: &Path, language: Option<&str>) -> Result<String, String> {
    transcribe_with(&command(), &model(), audio, language)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory for the CLI stub tests.
    ///
    /// The crate's `target/` comes first: it is gitignored and writable
    /// even where the system temp dir is a full tmpfs, which otherwise
    /// fails these tests with a confusing "no space left on device".
    fn scratch_base() -> std::path::PathBuf {
        let target = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        if std::fs::create_dir_all(&target).is_ok() {
            let probe = target.join(".probe");
            if std::fs::write(&probe, b"ok").is_ok() {
                let _ = std::fs::remove_file(&probe);
                return target;
            }
        }
        std::env::temp_dir()
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let dir = scratch_base().join(format!(
            "prism-whisper-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn argv_carries_the_model_the_file_and_the_language() {
        let audio = Path::new("/srv/clip.wav");
        let argv = transcript_argv(
            "ggml-small.bin",
            audio,
            "/srv/clip.prism-transcript",
            Some("de"),
        );
        assert_eq!(
            argv,
            vec![
                "-m",
                "ggml-small.bin",
                "-f",
                "/srv/clip.wav",
                "-oj",
                "-of",
                "/srv/clip.prism-transcript",
                "-l",
                "de",
            ]
        );
    }

    #[test]
    fn argv_omits_an_empty_language() {
        let argv = transcript_argv("m", Path::new("/a.wav"), "/a.prism-transcript", Some("  "));
        assert!(!argv.contains(&"-l".to_string()));
    }

    #[test]
    fn the_transcript_is_the_fragments_joined() {
        let json = r#"{"transcription":[
            {"offsets":{"from":0,"to":1000},"text":" hello "},
            {"offsets":{"from":1000,"to":2000},"text":" world"}
        ]}"#;
        assert_eq!(parse_transcript(json).unwrap(), "hello world");
    }

    #[test]
    fn a_report_without_transcriptions_is_an_error() {
        assert!(parse_transcript(r#"{"systeminfo":{}}"#).is_err());
        assert!(parse_transcript("not json").is_err());
    }

    #[test]
    fn an_empty_transcript_is_an_error() {
        let err = parse_transcript(r#"{"transcription":[{"text":"   "}]}"#).unwrap_err();
        assert!(err.contains("empty"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn transcribe_file_runs_the_cli_and_reads_its_report() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("roundtrip");
        let audio = dir.join("clip.wav");
        std::fs::write(&audio, b"RIFFfake").unwrap();
        // A stub standing in for the CLI: ignores its argv and writes the
        // report whisper.cpp writes.
        let stub = dir.join("stub-whisper.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\nprintf '%s' '{\"transcription\":[{\"offsets\":{\"from\":0,\"to\":1000},\"text\":\" hallo \"},{\"offsets\":{\"from\":1000,\"to\":2000},\"text\":\" welt\"}]}' > \"$7\".json\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let text = transcribe_with(&stub.display().to_string(), "ggml-base.bin", &audio, Some("de"));

        assert_eq!(text.unwrap(), "hallo welt");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn env_named_overrides_win_over_the_defaults() {
        std::env::set_var(COMMAND_ENV, "my-whisper");
        std::env::set_var(MODEL_ENV, "ggml-tiny.bin");
        assert_eq!(command(), "my-whisper");
        assert_eq!(model(), "ggml-tiny.bin");
        std::env::remove_var(COMMAND_ENV);
        std::env::remove_var(MODEL_ENV);
    }

    #[test]
    fn transcribe_file_reports_a_missing_executable() {
        let dir = tmp("missing");
        let audio = dir.join("clip.wav");
        std::fs::write(&audio, b"RIFFfake").unwrap();
        let err = transcribe_with("prism-no-such-whisper-cli", "ggml-base.bin", &audio, None).unwrap_err();
        assert!(err.contains("prism-no-such-whisper-cli"), "{err}");
        assert!(err.contains(COMMAND_ENV), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn transcribe_file_reports_a_failing_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("failing");
        let audio = dir.join("clip.wav");
        std::fs::write(&audio, b"RIFFfake").unwrap();
        let stub = dir.join("stub-whisper.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\necho 'model file not found' >&2\nexit 1\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let err = transcribe_with(&stub.display().to_string(), "ggml-base.bin", &audio, None).unwrap_err();
        assert!(err.contains("whisper exited"), "{err}");
        assert!(err.contains("model file not found"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn transcribe_file_reports_a_missing_report() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("no-report");
        let audio = dir.join("clip.wav");
        std::fs::write(&audio, b"RIFFfake").unwrap();
        // Exits cleanly but writes nothing.
        let stub = dir.join("stub-whisper.sh");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();

        let err = transcribe_with(&stub.display().to_string(), "ggml-base.bin", &audio, None).unwrap_err();
        assert!(err.contains("no transcript"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
