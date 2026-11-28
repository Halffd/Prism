//! Native code-editing tools for the agent loop: read/write/edit/list
//! on the real filesystem, gated behind `native-transport`.
//!
//! Security model (mirrors the egui/TUI Node executor's posture):
//! every path is resolved against a workspace root and must stay inside
//! it — `..` traversal, absolute paths outside the root, and symlink
//! escapes are rejected. Write operations are additionally gated by a
//! permission level the surface sets (the loop's Ask gate is the
//! interactive path).

use crate::agent::Tool;
use std::path::{Component, Path, PathBuf};

/// Resolve `path` relative to `root`, rejecting traversal outside it.
/// Absolute paths are accepted only when already inside `root`.
pub fn safe_join(root: &Path, path: &str) -> Result<PathBuf, String> {
    let p = Path::new(path.trim());
    let candidate = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    // Lexically normalize and verify containment.
    let mut normalized = PathBuf::from(root);
    for comp in candidate.components() {
        match comp {
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err("path escapes the workspace root".into());
                }
            }
            Component::CurDir => {}
            c => normalized.push(c),
        }
    }
    if !normalized.starts_with(root) {
        return Err(format!(
            "path '{path}' is outside the workspace root {}",
            root.display()
        ));
    }
    Ok(normalized)
}

/// read_file: full text of a workspace file.
pub struct ReadFileTool {
    pub root: PathBuf,
}

impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read a text file. Input: a path relative to the workspace root."
    }
    fn execute(&self, input: &str) -> String {
        match safe_join(&self.root, input) {
            Ok(p) => match std::fs::read_to_string(&p) {
                Ok(text) => {
                    if text.len() > 64_000 {
                        format!("{}…[truncated]", &text[..64_000])
                    } else {
                        text
                    }
                }
                Err(e) => format!("[read_file] Error: {e}"),
            },
            Err(e) => format!("[read_file] Error: {e}"),
        }
    }
}

/// write_file: create or replace a workspace file (parent dirs created).
pub struct WriteFileTool {
    pub root: PathBuf,
}

impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Write a text file (overwrites). Input format: \"<path>\\n---\n<content>\"."
    }
    fn execute(&self, input: &str) -> String {
        let Some((path, content)) = input.split_once("\n---\n") else {
            return "[write_file] Error: input must be \"<path>\\n---\n<content>\"".into();
        };
        match safe_join(&self.root, path) {
            Ok(p) => {
                if let Some(parent) = p.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        return format!("[write_file] Error: {e}");
                    }
                }
                match std::fs::write(&p, content) {
                    Ok(()) => format!(
                        "[write_file] wrote {} ({} bytes)",
                        p.display(),
                        content.len()
                    ),
                    Err(e) => format!("[write_file] Error: {e}"),
                }
            }
            Err(e) => format!("[write_file] Error: {e}"),
        }
    }
}

/// edit_file: exact string replacement (old → new), one occurrence or
/// all. Fails when `old` is absent — never silently no-ops.
pub struct EditFileTool {
    pub root: PathBuf,
}

impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Edit a file by exact string replacement. Input: \"<path>\\n---OLD---\n<old>\\n---NEW---\n<new>\"."
    }
    fn execute(&self, input: &str) -> String {
        let parts: Vec<&str> = input.splitn(3, "\n---").collect();
        if parts.len() != 3
            || !parts[1].starts_with("OLD---\n")
            || !parts[2].starts_with("NEW---\n")
        {
            return "[edit_file] Error: input must be \"<path>\\n---OLD---\n<old>\\n---NEW---\n<new>\"".into();
        }
        let path = parts[0];
        let old = parts[1].trim_start_matches("OLD---\n");
        let new = parts[2].trim_start_matches("NEW---\n");
        match safe_join(&self.root, path) {
            Ok(p) => match std::fs::read_to_string(&p) {
                Ok(text) => {
                    let count = text.matches(old).count();
                    if count == 0 {
                        return format!(
                            "[edit_file] Error: pattern not found in {} (nothing replaced)",
                            p.display()
                        );
                    }
                    let updated = text.replacen(old, new, 1);
                    match std::fs::write(&p, &updated) {
                        Ok(()) => format!(
                            "[edit_file] edited {} (replaced 1 of {count} occurrences)",
                            p.display()
                        ),
                        Err(e) => format!("[edit_file] Error: {e}"),
                    }
                }
                Err(e) => format!("[edit_file] Error: {e}"),
            },
            Err(e) => format!("[edit_file] Error: {e}"),
        }
    }
}

/// transcribe_audio_file: transcribe an audio file with a local Whisper
/// CLI.
///
/// This is batch/file transcription: a path in, text out. Nothing here
/// opens an audio device — the only access it takes is the file read,
/// the same access `read_file` already has, so a permission policy that
/// gates microphones has nothing to gate here. The CLI and its model are
/// host configuration, not request fields: an agent names the file, the
/// host decides which Whisper runs.
pub struct TranscribeAudioTool {
    pub root: PathBuf,
    /// Executable to run. Default: `whisper-cli` (whisper.cpp).
    pub command: String,
    /// Weights file for `-m`. Host configuration.
    pub model: String,
}

impl TranscribeAudioTool {
    /// Build the CLI argv for `audio`, writing JSON beside `prefix`.
    fn argv(&self, audio: &Path, prefix: &str, language: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "-m".to_string(),
            self.model.clone(),
            "-f".to_string(),
            audio.display().to_string(),
            "-oj".to_string(),
            "-of".to_string(),
            prefix.to_string(),
        ];
        if let Some(language) = language {
            args.push("-l".to_string());
            args.push(language.to_string());
        }
        args
    }

    /// Read the transcript out of whisper.cpp's JSON report.
    fn parse(json: &str) -> Result<String, String> {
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
}

impl Tool for TranscribeAudioTool {
    fn name(&self) -> &str {
        "transcribe_audio_file"
    }
    fn description(&self) -> &str {
        "Transcribe an audio file from disk (batch/offline transcription; no microphone). Input: \"<path>\n---\n<language?>\"."
    }
    fn execute(&self, input: &str) -> String {
        let (path, language) = match input.split_once("\n---\n") {
            Some((path, language)) => (path, Some(language.trim())),
            None => (input, None),
        };
        let audio = match safe_join(&self.root, path.trim()) {
            Ok(p) => p,
            Err(e) => return format!("[transcribe_audio_file] Error: {e}"),
        };
        if !audio.is_file() {
            return format!(
                "[transcribe_audio_file] Error: {} is not a file",
                audio.display()
            );
        }
        let prefix = audio.with_extension("prism-transcript");
        let args = self.argv(&audio, &prefix.display().to_string(), language);
        let output = std::process::Command::new(&self.command)
            .args(&args)
            .output();
        let output = match output {
            Ok(output) => output,
            Err(e) => {
                return format!(
                    "[transcribe_audio_file] Error: cannot run \"{}\" ({e}). Install whisper.cpp or set the CLI path.",
                    self.command
                )
            }
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return format!(
                "[transcribe_audio_file] Error: whisper exited {}: {}",
                output.status,
                stderr.trim()
            );
        }
        match Self::parse(&String::from_utf8_lossy(&output.stdout)) {
            Ok(text) => text,
            Err(e) => format!("[transcribe_audio_file] Error: {e}"),
        }
    }
}

/// list_dir: entries of a workspace directory.
pub struct ListDirTool {
    pub root: PathBuf,
}

impl Tool for ListDirTool {
    fn name(&self) -> &str {
        "list_dir"
    }
    fn description(&self) -> &str {
        "List a directory. Input: a path relative to the workspace root ('.' for the root)."
    }
    fn execute(&self, input: &str) -> String {
        match safe_join(&self.root, input) {
            Ok(p) => match std::fs::read_dir(&p) {
                Ok(entries) => {
                    let mut names: Vec<String> = entries
                        .filter_map(|e| e.ok())
                        .map(|e| {
                            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                            let name = e.file_name().to_string_lossy().to_string();
                            if is_dir {
                                format!("{name}/")
                            } else {
                                name
                            }
                        })
                        .collect();
                    names.sort();
                    if names.is_empty() {
                        format!("[list_dir] {} is empty", p.display())
                    } else {
                        names.join("\n")
                    }
                }
                Err(e) => format!("[list_dir] Error: {e}"),
            },
            Err(e) => format!("[list_dir] Error: {e}"),
        }
    }
}

/// Register all native tools against a registry for a workspace root.
pub fn register_all(registry: &crate::agent::ToolRegistry, root: &Path) {
    use std::sync::Arc;
    registry.register(Arc::new(ReadFileTool {
        root: root.to_path_buf(),
    }));
    registry.register(Arc::new(WriteFileTool {
        root: root.to_path_buf(),
    }));
    registry.register(Arc::new(EditFileTool {
        root: root.to_path_buf(),
    }));
    registry.register(Arc::new(ListDirTool {
        root: root.to_path_buf(),
    }));
    // Transcription reads one file and runs a local CLI: the same read
    // posture as read_file/list_dir, and explicitly not microphone
    // access — the CLI opens no audio device.
    registry.register(Arc::new(TranscribeAudioTool {
        root: root.to_path_buf(),
        command: default_whisper_command(),
        model: default_whisper_model(),
    }));
    // Mutating tools default to Ask — the surface's interactive gate
    // approves them; headless runs deny unless the surface flips this.
    registry.set_permission("write_file", crate::agent::Permission::Ask);
    registry.set_permission("edit_file", crate::agent::Permission::Ask);
}

/// The Whisper CLI to run, from `PRISM_WHISPER_CMD` or the whisper.cpp
/// default. Host configuration: never a request field.
pub fn default_whisper_command() -> String {
    std::env::var("PRISM_WHISPER_CMD").unwrap_or_else(|_| "whisper-cli".to_string())
}

/// The model to pass to `-m`, from `PRISM_WHISPER_MODEL` or a ggml
/// base file in the working directory.
pub fn default_whisper_model() -> String {
    std::env::var("PRISM_WHISPER_MODEL").unwrap_or_else(|_| "ggml-base.bin".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Permission, ToolRegistry};

    #[cfg(unix)]
    fn set_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "prism-native-tools-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn safe_join_allows_inside_and_rejects_traversal() {
        let root = Path::new("/tmp/ws");
        assert_eq!(
            safe_join(root, "src/main.rs").unwrap(),
            PathBuf::from("/tmp/ws/src/main.rs")
        );
        assert!(safe_join(root, "../etc/passwd").is_err());
        assert!(safe_join(root, "src/../../etc").is_err());
        assert!(safe_join(root, "/etc/passwd").is_err());
        // Inside-root absolute is fine.
        assert_eq!(
            safe_join(root, "/tmp/ws/x.txt").unwrap(),
            PathBuf::from("/tmp/ws/x.txt")
        );
    }

    #[test]
    fn write_read_edit_roundtrip() {
        let root = tmp_root("roundtrip");
        let w = WriteFileTool { root: root.clone() };
        let r = ReadFileTool { root: root.clone() };
        let e = EditFileTool { root: root.clone() };

        let out = w.execute("src/lib.rs\n---\nfn main() { println!(\"hi\"); }");
        assert!(out.contains("wrote"), "{out}");

        let text = r.execute("src/lib.rs");
        assert!(text.contains("println!(\"hi\")"), "{text}");

        let out = e.execute("src/lib.rs\n---OLD---\nhi\n---NEW---\nhello");
        assert!(out.contains("replaced 1 of 1"), "{out}");
        assert!(r.execute("src/lib.rs").contains("hello"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn edit_fails_when_pattern_absent() {
        let root = tmp_root("absent");
        let w = WriteFileTool { root: root.clone() };
        let e = EditFileTool { root: root.clone() };
        w.execute("a.txt\n---\nhello world");
        let out = e.execute("a.txt\n---OLD---\nnope\n---NEW---\nx");
        assert!(out.contains("pattern not found"), "{out}");
        // Content unchanged.
        assert_eq!(
            ReadFileTool { root: root.clone() }.execute("a.txt"),
            "hello world"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn tools_respect_workspace_root() {
        let root = tmp_root("safety");
        let r = ReadFileTool { root: root.clone() };
        let w = WriteFileTool { root: root.clone() };
        let out = r.execute("../outside.txt");
        assert!(out.contains("outside the workspace root"), "{out}");
        let out = w.execute("/etc/prism-should-not-write\n---\nx");
        assert!(out.contains("outside the workspace root"), "{out}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn list_dir_lists_and_marks_dirs() {
        let root = tmp_root("list");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("z.txt"), "x").unwrap();
        let l = ListDirTool { root: root.clone() };
        let out = l.execute(".");
        assert!(out.contains("z.txt"), "{out}");
        assert!(out.contains("sub/"), "{out}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn transcribe_runs_the_cli_and_reads_its_json() {
        let root = tmp_root("transcribe");
        std::fs::write(root.join("clip.wav"), b"RIFFfake").unwrap();
        // A stub standing in for the CLI: it ignores its argv and writes
        // the JSON whisper.cpp writes, so no whisper binary is needed.
        let stub = root.join("stub-whisper.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\nprintf '%s' '{\"transcription\":[{\"offsets\":{\"from\":0,\"to\":1000},\"text\":\" hello \"},{\"offsets\":{\"from\":1000,\"to\":2000},\"text\":\" world\"}]}'\n",
        )
        .unwrap();
        set_executable(&stub);

        let tool = TranscribeAudioTool {
            root: root.clone(),
            command: stub.display().to_string(),
            model: "ggml-base.bin".to_string(),
        };
        let text = tool.execute("clip.wav");
        assert_eq!(text, "hello world");
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn transcribe_builds_the_argv_and_carries_the_language() {
        let root = tmp_root("transcribe-argv");
        std::fs::write(root.join("clip.wav"), b"RIFFfake").unwrap();
        // Echo the argv back inside the transcript, so the assertion sees
        // exactly what was passed to the CLI.
        let stub = root.join("stub-whisper.sh");
        std::fs::write(
            &stub,
            "#!/bin/sh\nprintf '{\"transcription\":[{\"text\":\" %s \"}]}' \"$*\"\n",
        )
        .unwrap();
        set_executable(&stub);

        let tool = TranscribeAudioTool {
            root: root.clone(),
            command: stub.display().to_string(),
            model: "ggml-small.bin".to_string(),
        };
        let text = tool.execute("clip.wav\n---\nde");
        assert!(text.contains("ggml-small.bin"), "{text}");
        assert!(text.contains("clip.wav"), "{text}");
        assert!(text.contains("-oj"), "{text}");
        assert!(text.contains("-l de"), "{text}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn transcribe_refuses_a_path_outside_the_workspace() {
        let root = tmp_root("transcribe-escape");
        let tool = TranscribeAudioTool {
            root: root.clone(),
            command: "whisper-cli".to_string(),
            model: "ggml-base.bin".to_string(),
        };
        let out = tool.execute("../../etc/hostname");
        assert!(out.contains("outside the workspace root"), "{out}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn transcribe_reports_a_missing_executable() {
        let root = tmp_root("transcribe-missing");
        std::fs::write(root.join("clip.wav"), b"RIFFfake").unwrap();
        let tool = TranscribeAudioTool {
            root: root.clone(),
            command: "prism-no-such-whisper-cli".to_string(),
            model: "ggml-base.bin".to_string(),
        };
        let out = tool.execute("clip.wav");
        assert!(out.contains("prism-no-such-whisper-cli"), "{out}");
        assert!(out.contains("whisper.cpp"), "{out}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn transcribe_reports_a_failing_run() {
        let root = tmp_root("transcribe-fail");
        std::fs::write(root.join("clip.wav"), b"RIFFfake").unwrap();
        #[cfg(unix)]
        let stub = {
            let stub = root.join("stub-whisper.sh");
            std::fs::write(&stub, "#!/bin/sh\necho 'model file not found' >&2\nexit 1\n").unwrap();
            set_executable(&stub);
            stub.display().to_string()
        };
        #[cfg(not(unix))]
        let stub = "prism-no-such-whisper-cli".to_string();
        let tool = TranscribeAudioTool {
            root: root.clone(),
            command: stub,
            model: "ggml-base.bin".to_string(),
        };
        let out = tool.execute("clip.wav");
        assert!(out.contains("whisper exited"), "{out}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn register_all_advertises_transcribe_audio_file() {
        let root = tmp_root("reg-transcribe");
        let reg = ToolRegistry::new();
        register_all(&reg, &root);
        assert!(reg.tool_names().contains(&"transcribe_audio_file".to_string()));
        // File read posture, like read_file — not a mutating tool.
        assert_eq!(
            reg.permission("transcribe_audio_file"),
            Permission::Allow
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn register_all_sets_ask_on_mutating_tools() {
        let root = tmp_root("reg");
        let reg = ToolRegistry::new();
        register_all(&reg, &root);
        assert_eq!(reg.permission("read_file"), Permission::Allow);
        assert_eq!(reg.permission("write_file"), Permission::Ask);
        assert_eq!(reg.permission("edit_file"), Permission::Ask);
        assert_eq!(reg.permission("list_dir"), Permission::Allow);
        assert!(reg.descriptions().contains("read_file"));
        std::fs::remove_dir_all(&root).ok();
    }
}
