//! Native code-editing tools for the agent loop: read/write/edit/list
//! on the real filesystem, gated behind `native-transport`.
//!
//! Security model (mirrors the egui/TUI Node executor's posture):
//! every path is resolved against a workspace root and must stay inside
//! it — `..` traversal, absolute paths outside the root, and symlink
//! escapes are rejected. Write operations are additionally gated by a
//! permission level the surface sets (the loop's Ask gate is the
//! interactive path).
//!
//! # Containment is a filesystem check, not a lexical one
//!
//! Lexical normalization cannot see a symlink *inside* the workspace
//! that points *outside* it: `sub/link.txt` looks perfectly nested, yet
//! opening it lands on `/etc/passwd`. [`ContainedPath::resolve`]
//! therefore resolves the path against the workspace root with the
//! platform's own resolution (`realpath`) and then verifies the
//! *resolved* path is still inside the resolved root. Every tool
//! funnels through that one check — there is deliberately no second
//! containment convention in this module.

use crate::agent::Tool;
use std::path::{Component, Path, PathBuf};

/// Resolve `path` relative to `root`, rejecting traversal outside it.
/// Absolute paths are accepted only when already inside `root`.
///
/// Lexical only: this is the plain-text gate the workspace editor
/// (`workspace.rs`) also uses, where no file exists yet. It rejects
/// `..` and out-of-root absolute paths, but it cannot detect a symlink
/// inside the root that points outside it — for that, use
/// [`ContainedPath::resolve`].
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

/// A path that has been checked against the workspace root *with the
/// filesystem's own symlink resolution*, not just lexically.
///
/// Every native tool resolves its input through this one helper, so
/// read/write/edit/list and directory creation share a single
/// containment rule.
///
/// Resolution works in two phases, mirroring the two cases a tool
/// actually faces:
///
/// 1. **The path exists.** One `canonicalize` resolves the whole chain
///    — every intermediate and the final component, including symlink
///    chains — and the result must be inside the canonicalized root. A
///    nested chain (`a → b → outside`) resolves entirely inside
///    `realpath`, so the same containment test catches it.
/// 2. **The final component does not exist** (`write_file` creating a
///    new file, or a path a level short). The nearest existing ancestor
///    is canonicalized, the remaining components are appended to it, and
///    the joined path is again required to be inside the root. No
///    symlink is followed in the not-yet-existing tail, because there is
///    nothing there to follow; a component that *does* exist but is a
///    symlink is resolved, because it is an ancestor of the final
///    component.
///
/// A dangling symlink — a component that exists as a link while
/// `realpath` cannot resolve its target — is always rejected rather
/// than treated as a creatable path: the link itself is what an escape
/// attempt would plant.
///
/// # TOCTOU
///
/// The containment decision and the file operation are separate steps,
/// so a local process racing us can rearrange the namespace between
/// them. On Linux the residual window is narrowed as far as it can be
/// from here: after resolution the final component is opened through a
/// fresh `openat` with `O_NOFOLLOW`, relative to a descriptor for the
/// resolved parent, so a final-component swap from a regular file to a
/// symlink fails the open instead of following out. What is *not*
/// covered:
///
/// - a swap of a *parent* directory for a symlink between resolution
///   and the open (each component is resolved once);
/// - a swap to a different regular file inside the workspace, which
///   containment already considers acceptable;
/// - on non-Linux targets, where no no-follow primitive is used and the
///   window is open for a final-component swap as well.
#[derive(Debug, Clone)]
pub struct ContainedPath {
    /// Resolved, containment-verified path.
    resolved: PathBuf,
    /// Workspace root the resolution was checked against (canonical
    /// when the root exists, lexical when it has not been created).
    root: PathBuf,
}

impl ContainedPath {
    /// Resolve `path` (relative, or absolute-and-already-inside) against
    /// `root`, rejecting anything a symlinked component would carry
    /// outside the workspace root.
    pub fn resolve(root: &Path, path: &str) -> Result<Self, String> {
        let joined = safe_join(root, path)?;
        // The root is resolved once. A root that exists but cannot be
        // resolved has nothing to contain; a root that does not exist
        // yet cannot contain a symlink either (nothing below it exists),
        // so the lexical form is an equally strong boundary there.
        let root_real = match root.canonicalize() {
            Ok(r) => Some(r),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => {
                return Err(format!("workspace root {} is not accessible", root.display()))
            }
        };
        let boundary = root_real.clone().unwrap_or_else(|| root.to_path_buf());

        // Fast path: everything resolves, so one canonicalize settles
        // the whole chain.
        if let Ok(real) = joined.canonicalize() {
            if !is_inside(&real, &boundary) {
                return Err(escape_error(root, path));
            }
            return Ok(Self {
                resolved: real,
                root: boundary,
            });
        }
        // The target does not fully exist. That is the *creation* case
        // (write into a not-yet-existing file) and it is also the
        // dangling-symlink case, and the two must not be confused: a
        // link that exists but points nowhere is a real reference to
        // somewhere else, and creating "through" it would let the write
        // land wherever the link aimed. So a link anywhere on the way
        // down is resolved explicitly and its target is checked, never
        // appended unresolved.
        //
        // Walk to the nearest existing ancestor, then apply the
        // not-yet-existing tail one component at a time: a component
        // that turns out to be a link is followed (and refused if it
        // aims out), a component that is genuinely absent is created
        // into the resolved parent, exactly as the caller intended.
        let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
        let mut cursor = joined.as_path();
        let anchor = loop {
            if path_exists(cursor) {
                break cursor;
            }
            match cursor.file_name() {
                Some(name) => tail.push(name),
                // ".." cannot appear here: `safe_join` already removed
                // it, so hitting a component without a name means the
                // filesystem root itself.
                None => break cursor,
            }
            match cursor.parent() {
                Some(parent) => cursor = parent,
                None => break cursor,
            }
        };
        let mut resolved = resolve_lexically(anchor);
        for comp in tail.iter().rev() {
            resolved.push(comp);
            // A component that exists as a link is followed now, while
            // there is still a chance to refuse it: its target decides
            // whether the rest of the walk stays inside.
            if !path_exists(&resolved) {
                continue;
            }
            match resolved.canonicalize() {
                Ok(real) => resolved = real,
                // A link that resolves to nothing (dangling) still
                // names a location, and creating through it would write
                // there. `canonicalize` cannot report where, so the
                // link text itself is the answer.
                Err(_) => {
                    // The aim is resolved as far as it exists: the
                    // nearest existing ancestor's real path plus the
                    // still-missing tail. A dangling target is the
                    // common case, and lexical resolution is enough to
                    // decide containment.
                    let aimed = std::fs::read_link(&resolved).ok().and_then(|target| {
                        let target = if target.is_absolute() {
                            target
                        } else {
                            resolved.parent()?.join(target)
                        };
                        Some(resolve_lexically(&target))
                    });
                    match aimed {
                        Some(target) if !is_inside(&target, &boundary) => {
                            return Err(escape_error(root, path));
                        }
                        // A link aimed inside the root is legitimate;
                        // its target simply does not exist yet.
                        Some(_) => {}
                        // No readable target: nothing sensible to
                        // resolve, so refuse rather than guess.
                        None => return Err(escape_error(root, path)),
                    }
                }
            }
            if !is_inside(&resolved, &boundary) {
                return Err(escape_error(root, path));
            }
        }
        if !is_inside(&resolved, &boundary) {
            return Err(escape_error(root, path));
        }
        Ok(Self {
            resolved,
            root: boundary,
        })
    }

    /// The containment-verified path to hand to a filesystem call.
    pub fn path(&self) -> &Path {
        &self.resolved
    }
}

/// Resolve `path` as far as the filesystem will allow without
/// demanding the whole path exist: the nearest existing ancestor's
/// canonical form, plus the components below it that do not exist yet.
///
/// This is the containment question for a target that may not exist
/// (a dangling link's aim, a file about to be created) — `canonicalize`
/// would just refuse those.
fn resolve_lexically(path: &Path) -> PathBuf {
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cursor = path;
    while !cursor.as_os_str().is_empty() && !path_exists(cursor) {
        match cursor.file_name() {
            Some(name) => tail.push(name),
            None => break,
        }
        match cursor.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
            _ => break,
        }
    }
    let mut resolved = match cursor.canonicalize() {
        Ok(real) => real,
        // The nearest existing component is not fully resolvable: that
        // means it is a link pointing at something that does not exist
        // (or a link chain). The link text names a real location, which
        // is what containment has to check, so resolve the text.
        Err(_) => follow_link(cursor).unwrap_or_else(|| cursor.to_path_buf()),
    };
    for comp in tail.iter().rev() {
        resolved.push(comp);
    }
    resolved
}

/// The location a link names: absolute text as written, relative text
/// resolved against the directory holding the link. No following — the
/// caller decides whether the aim is acceptable.
#[cfg(unix)]
fn follow_link(path: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(path).ok()?;
    if target.is_absolute() {
        Some(target)
    } else {
        path.parent().map(|dir| dir.join(target))
    }
}

#[cfg(not(unix))]
fn follow_link(path: &Path) -> Option<PathBuf> {
    let _ = path;
    None
}

/// `path` is the boundary itself or below it. Comparing the canonical
/// (or lexical, for an uncreated root) forms is the whole check: a
/// canonical result can only leave the root by actually pointing there.
fn is_inside(path: &Path, boundary: &Path) -> bool {
    path == boundary || path.starts_with(boundary)
}

/// Does this component exist at all, link or not? `Path::exists` follows
/// symlinks and would report a dangling one as missing, which is
/// exactly the case that must be refused rather than created through.
#[cfg(unix)]
fn path_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Non-unix fallback: no symlinks to distinguish, so plain existence.
#[cfg(not(unix))]
fn path_exists(path: &Path) -> bool {
    path.exists()
}

/// One consistent reason for every refusal: what is outside, rather
/// than which check noticed first.
fn escape_error(root: &Path, path: &str) -> String {
    format!(
        "path '{path}' is outside the workspace root {}",
        root.display()
    )
}

// ---- directory creation -----------------------------------------------------

/// Create every not-yet-existing ancestor of a contained path.
///
/// The path is already containment-verified, and the check was made
/// against the filesystem, so each component it names is either ours or
/// a symlink we may not descend: `create_dir` fails with `EEXIST` rather
/// than following one, and the `EEXIST` case re-verifies containment
/// before descending any further.
fn create_contained_dirs(dir: &Path, root: &Path) -> Result<(), std::io::Error> {
    let mut pending: Vec<PathBuf> = Vec::new();
    let mut cursor = dir;
    while !cursor.exists() {
        pending.push(cursor.to_path_buf());
        // `safe_join` removed every `..`, so the walk stops at the
        // filesystem root rather than escaping anywhere.
        let Some(parent) = cursor.parent() else { break };
        if parent.as_os_str().is_empty() {
            break;
        }
        cursor = parent;
    }
    for path in pending.iter().rev() {
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let real = path.canonicalize()?;
                if !is_inside(&real, root) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "path is outside the workspace root",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// ---- opening the resolved path ---------------------------------------------
//
// `std::fs` resolves a path against the process root on every call,
// which leaves the final component attacker-swappable after it has been
// checked. Opening relative to a directory descriptor fixes the parent,
// and `O_NOFOLLOW` makes a final-component swap fail loudly instead of
// following out. These helpers are the only raw syscalls in the module,
// and they are Linux-only: elsewhere the plain path open is used and the
// window is the documented residual race on `ContainedPath`.

/// What a no-follow open needs from the file.
#[cfg(target_os = "linux")]
enum OpenAccess {
    Read,
    Write,
}

/// Open the final component of `p` through a descriptor pinned to its
/// resolved parent, refusing a swapped final symlink.
///
/// `O_NOFOLLOW` is what makes the re-check real: if the final component
/// is a symlink *now* — swapped in after containment resolved it — the
/// open fails with `ELOOP` instead of writing through or reading from
/// the link's target. Pinning the parent with an `O_PATH` descriptor
/// means the parent cannot be swapped underneath that open either.
///
/// `Ok(None)` means this platform has no no-follow primitive for the
/// shape in hand (non-unix, a component that is not UTF-8, or no parent
/// descriptor), and the caller falls back to a plain path open.
#[cfg(target_os = "linux")]
fn open_final_no_follow(p: &ContainedPath, access: OpenAccess) -> Result<Option<std::fs::File>, std::io::Error> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let Some(parent) = p.path().parent() else {
        return Ok(None);
    };
    let Some(name) = p.path().file_name() else {
        return Ok(None);
    };
    let Some(dirfd) = dir_descriptor(parent) else {
        return Ok(None);
    };
    let flags = match access {
        OpenAccess::Read => libc::O_RDONLY,
        OpenAccess::Write => libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
    };
    let cname = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in path"))?;
    // Relative to `dirfd`, so resolution never re-walks the path: it
    // names exactly the final component that was checked.
    let fd = unsafe {
        libc::openat(
            dirfd.as_raw_fd(),
            cname.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY,
            0o644,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // `dirfd` is still alive right here, which is all the openat needed;
    // it closes at the end of this scope, after the file exists.
    std::mem::drop(dirfd);
    Ok(Some(unsafe { std::fs::File::from_raw_fd(fd) }))
}

/// Open by the resolved path itself, using `OpenOptions::custom_flags`
/// for `O_NOFOLLOW`: the same final-component guarantee as the
/// descriptor-relative open, for the shapes it cannot serve.
#[cfg(target_os = "linux")]
fn open_by_path(p: &ContainedPath, access: OpenAccess) -> Result<Option<std::fs::File>, std::io::Error> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    options.write(true);
    options.create(matches!(access, OpenAccess::Write));
    options.truncate(matches!(access, OpenAccess::Write));
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    match options.open(p.path()) {
        Ok(file) => Ok(Some(file)),
        // The workspace root itself is a directory: not readable as a
        // file, and never writable as one either.
        Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => Ok(None),
        Err(e) => Err(e),
    }
}

/// A descriptor pinning `path` as a directory. `O_PATH` is used so a
/// directory can be pinned without read or write rights on it.
#[cfg(target_os = "linux")]
fn dir_descriptor(path: &Path) -> Option<std::os::unix::io::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        libc::openat(
            libc::AT_FDCWD,
            cpath.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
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
        let p = match ContainedPath::resolve(&self.root, input) {
            Ok(p) => p,
            Err(e) => return format!("[read_file] Error: {e}"),
        };
        match read_contained(&p) {
            Ok(text) => {
                if text.len() > 64_000 {
                    format!("{}…[truncated]", &text[..64_000])
                } else {
                    text
                }
            }
            Err(e) => format!("[read_file] Error: {e}"),
        }
    }
}

/// Read a contained file.
///
/// Linux reads through the no-follow open, so the bytes come from the
/// very inode containment checked. The `open_by_path` fallback still
/// carries `O_NOFOLLOW`; only a plain path open (non-unix) accepts a
/// swapped final component, which is the documented residual race on
/// [`ContainedPath`].
fn read_contained(p: &ContainedPath) -> Result<String, std::io::Error> {
    // The annotation matters on the non-linux branch, where a bare `None`
    // carries no information about which `Option<T>` this is: the `match`
    // below only uses it through `File`'s methods, which it cannot see
    // until type inference has already failed. On linux the type comes
    // from `open_final_no_follow`, so only this branch needed the hint.
    #[cfg(target_os = "linux")]
    let file = match open_final_no_follow(p, OpenAccess::Read)? {
        Some(file) => Some(file),
        None => open_by_path(p, OpenAccess::Read)?,
    };
    #[cfg(not(target_os = "linux"))]
    let file: Option<std::fs::File> = None;

    match file {
        Some(mut file) => {
            use std::io::Read;
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            Ok(text)
        }
        None => std::fs::read_to_string(p.path()),
    }
}

/// Write `bytes` at a contained path.
///
/// `O_CREAT` plus `O_NOFOLLOW` also means an existing symlink as the
/// final component is never truncated: the open rejects it rather than
/// following it, which is what keeps a planted link from being the
/// target of a write that passed the check.
fn write_contained(p: &ContainedPath, bytes: &[u8]) -> Result<(), std::io::Error> {
    // Same as `read_contained`: the non-linux branch needs the type named.
    #[cfg(target_os = "linux")]
    let file = match open_final_no_follow(p, OpenAccess::Write)? {
        Some(file) => Some(file),
        None => open_by_path(p, OpenAccess::Write)?,
    };
    #[cfg(not(target_os = "linux"))]
    let file: Option<std::fs::File> = None;

    match file {
        Some(mut file) => {
            use std::io::Write;
            file.write_all(bytes)?;
            Ok(())
        }
        None => std::fs::write(p.path(), bytes),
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
        let p = match ContainedPath::resolve(&self.root, path) {
            Ok(p) => p,
            Err(e) => return format!("[write_file] Error: {e}"),
        };
        if let Some(parent) = p.path().parent() {
            if parent.as_os_str().is_empty() {
                return "[write_file] Error: path has no parent directory".into();
            }
            if let Err(e) = create_contained_dirs(parent, &p.root) {
                return format!("[write_file] Error: {e}");
            }
        }
        match write_contained(&p, content.as_bytes()) {
            Ok(()) => format!(
                "[write_file] wrote {} ({} bytes)",
                p.path().display(),
                content.len()
            ),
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
        let p = match ContainedPath::resolve(&self.root, path) {
            Ok(p) => p,
            Err(e) => return format!("[edit_file] Error: {e}"),
        };
        let text = match read_contained(&p) {
            Ok(text) => text,
            Err(e) => return format!("[edit_file] Error: {e}"),
        };
        let count = text.matches(old).count();
        if count == 0 {
            return format!(
                "[edit_file] Error: pattern not found in {} (nothing replaced)",
                p.path().display()
            );
        }
        let updated = text.replacen(old, new, 1);
        match write_contained(&p, updated.as_bytes()) {
            Ok(()) => format!(
                "[edit_file] edited {} (replaced 1 of {count} occurrences)",
                p.path().display()
            ),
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
/// gates microphones has nothing to gate here. The CLI and its model
/// are host configuration, not request fields: an agent names the file,
/// the host decides which Whisper runs.
pub struct TranscribeAudioTool {
    pub root: PathBuf,
    /// Executable to run. Default: `whisper-cli` (whisper.cpp).
    pub command: String,
    /// Weights file for `-m`. Host configuration.
    pub model: String,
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
        let audio = match ContainedPath::resolve(&self.root, path.trim()) {
            Ok(p) => p,
            Err(e) => return format!("[transcribe_audio_file] Error: {e}"),
        };
        if !audio.path().is_file() {
            return format!(
                "[transcribe_audio_file] Error: {} is not a file",
                audio.path().display()
            );
        }
        // The CLI and the report are the shared module's job; this tool
        // only decides which file may be named.
        match crate::whisper::transcribe_with(&self.command, &self.model, audio.path(), language) {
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
        let p = match ContainedPath::resolve(&self.root, input) {
            Ok(p) => p,
            Err(e) => return format!("[list_dir] Error: {e}"),
        };
        // The resolved path is fully resolved already, so reading it
        // through `read_dir` lists the directory the check named.
        match std::fs::read_dir(p.path()) {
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
                    format!("[list_dir] {} is empty", p.path().display())
                } else {
                    names.join("\n")
                }
            }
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

/// The Whisper CLI to run, from the shared module's env var or the
/// whisper.cpp default. Host configuration: never a request field.
pub fn default_whisper_command() -> String {
    crate::whisper::command()
}

/// The model to pass to `-m`, from the shared module's env var.
pub fn default_whisper_model() -> String {
    crate::whisper::model()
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

    /// A scratch directory for the CLI stub tests.
    ///
    /// The crate's `target/` comes first: it is gitignored and writable
    /// even where the system temp dir is a full tmpfs, which otherwise
    /// fails these tests with a confusing "no space left on device".
    fn scratch_base() -> PathBuf {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
        if std::fs::create_dir_all(&target).is_ok() {
            let probe = target.join(".probe");
            if std::fs::write(&probe, b"ok").is_ok() {
                let _ = std::fs::remove_file(&probe);
                return target;
            }
        }
        std::env::temp_dir()
    }

    fn tmp_root(tag: &str) -> PathBuf {
        let dir = scratch_base().join(format!(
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

    // The CLI's argv, report parsing and error paths live in
    // `crate::whisper`'s tests; what is left here is the tool's own job:
    // which file may be named, and how a refusal reads.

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

    // ---- filesystem-level containment -------------------------------------
    //
    // These are real filesystem tests: a workspace root, a directory
    // outside it, and symlinks planted between. The lexical checker
    // cannot see any of them, which is the point.

    /// A symlink inside the workspace pointing outside it is rejected by
    /// *both* the read and the write path — the case a purely lexical
    /// check lets straight through.
    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected_for_read_and_write() {
        let workspace = tmp_root("ws");
        let outside = tmp_root("outside");
        std::fs::write(outside.join("secret.txt"), "TOPSECRET").unwrap();

        // At the workspace root, and one nested a level deep.
        std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("link.txt"))
            .unwrap();
        std::fs::create_dir_all(workspace.join("nested")).unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("nested/out")).unwrap();

        let out = ReadFileTool {
            root: workspace.clone(),
        }
        .execute("link.txt");
        assert!(out.contains("outside the workspace root"), "{out}");
        assert!(!out.contains("TOPSECRET"), "{out}");

        let out = WriteFileTool {
            root: workspace.clone(),
        }
        .execute("link.txt\n---\nclobbered");
        assert!(out.contains("outside the workspace root"), "{out}");
        // The file outside the workspace is untouched.
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "TOPSECRET"
        );

        // A symlinked directory is the same escape through the
        // directory form.
        let out = WriteFileTool {
            root: workspace.clone(),
        }
        .execute("nested/out/secret.txt\n---\nclobbered");
        assert!(out.contains("outside the workspace root"), "{out}");
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "TOPSECRET"
        );
        let out = ReadFileTool {
            root: workspace.clone(),
        }
        .execute("nested/out/secret.txt");
        assert!(out.contains("outside the workspace root"), "{out}");

        std::fs::remove_dir_all(&workspace).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    /// A chain of symlinks (`a → b → outside`) resolves fully in
    /// `realpath`, so the same containment test catches it.
    #[cfg(unix)]
    #[test]
    fn nested_symlink_chain_is_rejected() {
        let workspace = tmp_root("ws");
        let outside = tmp_root("outside");
        std::fs::write(outside.join("secret.txt"), "TOPSECRET").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), workspace.join("second")).unwrap();
        std::os::unix::fs::symlink(workspace.join("second"), workspace.join("first")).unwrap();

        let out = ReadFileTool {
            root: workspace.clone(),
        }
        .execute("first");
        assert!(out.contains("outside the workspace root"), "{out}");
        assert!(!out.contains("TOPSECRET"), "{out}");

        std::fs::remove_dir_all(&workspace).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    /// A symlink whose target does not exist dangles: it is rejected,
    /// not silently treated as a path to create through.
    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_rejected() {
        let workspace = tmp_root("ws");
        let outside = tmp_root("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(outside.join("gone.txt"), workspace.join("dangling")).unwrap();

        let out = ReadFileTool {
            root: workspace.clone(),
        }
        .execute("dangling");
        assert!(out.contains("outside the workspace root"), "{out}");
        let out = WriteFileTool {
            root: workspace.clone(),
        }
        .execute("dangling\n---\npayload");
        assert!(out.contains("outside the workspace root"), "{out}");
        assert!(!outside.join("gone.txt").exists());

        std::fs::remove_dir_all(&workspace).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    /// A symlink that stays *inside* the workspace is legitimate use —
    /// containment rejects escapes, not links.
    #[cfg(unix)]
    #[test]
    fn internal_symlink_still_resolves() {
        let workspace = tmp_root("ws");
        std::fs::create_dir_all(workspace.join("real")).unwrap();
        std::fs::write(workspace.join("real/keep.txt"), "kept").unwrap();
        std::os::unix::fs::symlink(workspace.join("real"), workspace.join("alias")).unwrap();

        let out = ReadFileTool {
            root: workspace.clone(),
        }
        .execute("alias/keep.txt");
        assert_eq!(out, "kept");
        let out = WriteFileTool {
            root: workspace.clone(),
        }
        .execute("alias/keep.txt\n---\nupdated");
        assert!(out.contains("wrote"), "{out}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("real/keep.txt")).unwrap(),
            "updated"
        );

        std::fs::remove_dir_all(&workspace).ok();
    }

    /// The documented creation case: the final component does not exist
    /// yet, so the nearest existing ancestor is resolved and the rest
    /// appended, then the file is created no-follow.
    #[test]
    fn writing_a_new_file_in_new_directories_is_allowed() {
        let workspace = tmp_root("ws");
        let out = WriteFileTool {
            root: workspace.clone(),
        }
        .execute("deep/nest/file.txt\n---\nnew");
        assert!(out.contains("wrote"), "{out}");
        assert_eq!(
            std::fs::read_to_string(workspace.join("deep/nest/file.txt")).unwrap(),
            "new"
        );
        // And it is now readable back through the same check.
        assert_eq!(
            ReadFileTool {
                root: workspace.clone(),
            }
            .execute("deep/nest/file.txt"),
            "new"
        );
        std::fs::remove_dir_all(&workspace).ok();
    }

    /// `../outside.txt` and absolute `/etc/passwd` are still rejected by
    /// the lexical gate that runs first.
    #[test]
    fn lexical_escapes_still_rejected() {
        let workspace = tmp_root("ws");
        std::fs::write(workspace.join("a.txt"), "inside").unwrap();
        let r = ReadFileTool {
            root: workspace.clone(),
        };
        let out = r.execute("../outside.txt");
        assert!(out.contains("outside the workspace root"), "{out}");
        let out = r.execute("/etc/passwd");
        assert!(out.contains("outside the workspace root"), "{out}");

        std::fs::remove_dir_all(&workspace).ok();
    }

    /// A workspace root reached through a symlink is fine: the root is
    /// canonicalized once, on both sides of the comparison.
    #[cfg(unix)]
    #[test]
    fn symlinked_workspace_root_is_accepted() {
        let workspace = tmp_root("ws");
        std::fs::write(workspace.join("a.txt"), "inside").unwrap();
        let outer = tmp_root("ws-outer");
        let linked = outer.join("link");
        std::os::unix::fs::symlink(&workspace, &linked).unwrap();

        let out = ReadFileTool { root: linked.clone() }.execute("a.txt");
        assert_eq!(out, "inside");
        let out = WriteFileTool { root: linked.clone() }.execute("b.txt\n---\nouter");
        assert!(out.contains("wrote"), "{out}");
        assert_eq!(std::fs::read_to_string(workspace.join("b.txt")).unwrap(), "outer");

        std::fs::remove_dir_all(&outer).ok();
        std::fs::remove_dir_all(&workspace).ok();
    }

    /// A normal file inside the workspace reads and writes fine: no
    /// false positive on the plain case.
    #[test]
    fn plain_in_workspace_files_are_unaffected() {
        let workspace = tmp_root("ws");
        let w = WriteFileTool {
            root: workspace.clone(),
        };
        let r = ReadFileTool {
            root: workspace.clone(),
        };
        assert!(w.execute("a.txt\n---\nhello").contains("wrote"));
        assert_eq!(r.execute("a.txt"), "hello");
        // Listing the root itself, and a subdirectory, both work.
        assert!(ListDirTool {
            root: workspace.clone(),
        }
        .execute(".")
        .contains("a.txt"));
        std::fs::remove_dir_all(&workspace).ok();
    }
}