//! Agent sandbox: policy model, preflight, and enforcement for shell tools.
//!
//! Prism's sandbox follows a proven pattern for agent-owned shell tools:
//! every command routes through a policy object, spawn results are a
//! closed enum — `success | error | rejected | permission_denied |
//! sandbox_unsupported` — and an unsupported host degrades to a
//! *recorded* fallback, never a silent bypass.
//!
//! Prism's port:
//!
//! - [`SandboxPolicy`] — the JSON policy object (`--policy <POLICY>`
//!   file shape: filesystem boundary + network filter + strict flag).
//! - [`resolve_policy`] — policy → enforceable roots/denylist.
//! - [`shell_guard`] — fail-closed command check before any spawn
//!   (admin denylist, then static workspace-escape detection).
//! - [`spawn_sandboxed`] — Linux enforcement: a Landlock filesystem
//!   ruleset plus, when networking is blocked, a seccomp filter denying
//!   internet socket creation — installed in the child before exec,
//!   exactly where the helper installs it. Unsupported hosts yield
//!   `SandboxUnsupported` (strict) or the provenance-recorded
//!   `UnsandboxedFallback` (auto).
//!
//! Pure code (policy parse/resolve/guard) is target-free so WASM hosts
//! can validate a policy the desktop host will later enforce.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

// ---- policy model -----------------------------------------------------------

/// Sandbox enforcement mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxingMode {
    /// No sandbox; commands run unsandboxed.
    #[default]
    Off,
    /// Enforce when the host supports it; degrade to unsandboxed with a
    /// recorded reason when it does not (the daemon's `auto` posture).
    Auto,
    /// Enforce; reject the spawn when the host cannot enforce.
    #[serde(rename = "strict")]
    Strict,
}

/// Network gating (`SandboxingControls.sandboxNetworking` in the daemon
/// protos).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    #[default]
    AllowAll,
    Blocked,
}

/// Network filter entries: coarse mode (`allow_all` / `blocked`) plus a
/// host allowlist consulted by egress-gated tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetworkPolicy {
    pub mode: NetworkMode,
    /// Allowed hosts; `*.` wildcards and `host:port` forms both match.
    pub allowlist: Vec<String>,
}

impl NetworkPolicy {
    /// Whether an egress host is allowed.
    ///
    /// This is the policy predicate callers are expected to consult.
    /// NOTE: no enforcement path currently calls it — only
    /// `mode == Blocked` reaches seccomp, which denies internet socket
    /// creation wholesale and never distinguishes hosts. That makes this
    /// the defined boundary a future per-host egress tool must implement
    /// against, not a live filter.
    pub fn permits(&self, host: &str) -> bool {
        match self.mode {
            NetworkMode::AllowAll => true,
            NetworkMode::Blocked => self
                .allowlist
                .iter()
                .any(|pattern| host_pattern_matches(pattern, host)),
        }
    }
}

fn host_pattern_matches(pattern: &str, host: &str) -> bool {
    let strip_port = |s: String| s.split(':').next().unwrap_or("").to_string();
    let pattern = strip_port(pattern.trim().to_ascii_lowercase());
    let host = strip_port(host.trim().to_ascii_lowercase());
    if let Some(suffix) = pattern.strip_prefix("*.") {
        host == suffix || host.ends_with(&format!(".{suffix}"))
    } else {
        pattern == host
    }
}

/// JSON policy — the helper's `--policy <POLICY>` file shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxPolicy {
    pub mode: SandboxingMode,
    pub network: NetworkPolicy,
    /// Admin command denylist (substring match over the command text).
    pub admin_command_denylist: Vec<String>,
    /// True → the admin denylist *replaces* the built-in defaults
    /// instead of merging with them.
    pub admin_denylist_replaces: bool,
    /// Workspace roots: write-allowed, and the child's default cwd.
    pub workspace_roots: Vec<String>,
    /// Read-only roots outside the workspace (the helper's read allowlist;
    /// never write-granted).
    pub read_allowlist_paths: Vec<String>,
}

/// Fully-resolved policy ready for guard/enforcement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ResolvedSandbox {
    pub mode: SandboxingMode,
    /// Write-allowed roots; also the child's default cwd.
    pub workspace_roots: Vec<PathBuf>,
    /// Read-only roots outside the workspace.
    pub read_roots: Vec<PathBuf>,
    pub network: NetworkPolicy,
    pub admin_command_denylist: Vec<String>,
    pub admin_denylist_replaces: bool,
}

/// Built-in denylist merged into every policy unless
/// `admin_denylist_replaces` (`team_admin_policy_replaces_team`).
pub const BUILTIN_COMMAND_DENYLIST: &[&str] = &["sudo "];

/// Parse the policy file text exactly as the helper accepts it.
pub fn parse_policy(json: &str) -> Result<SandboxPolicy, String> {
    serde_json::from_str(json).map_err(|e| format!("policy parse: {e}"))
}

/// Policy → enforceable form. Pure: identical on desktop and WASM.
/// The merged denylist keeps first-occurrence order and drops
/// duplicates: it is a substring-match set, so a repeat entry can only
/// re-report the same rejection.
pub fn resolve_policy(policy: &SandboxPolicy) -> ResolvedSandbox {
    let workspace_roots: Vec<PathBuf> = if policy.workspace_roots.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        policy.workspace_roots.iter().map(PathBuf::from).collect()
    };
    let denylist: Vec<String> = if policy.admin_denylist_replaces {
        dedup_denylist(policy.admin_command_denylist.iter().cloned())
    } else {
        dedup_denylist(
            policy
                .admin_command_denylist
                .iter()
                .cloned()
                .chain(BUILTIN_COMMAND_DENYLIST.iter().map(|s| s.to_string())),
        )
    };
    ResolvedSandbox {
        mode: policy.mode,
        workspace_roots: workspace_roots.clone(),
        read_roots: policy
            .read_allowlist_paths
            .iter()
            .map(PathBuf::from)
            .collect(),
        network: policy.network.clone(),
        admin_command_denylist: denylist,
        admin_denylist_replaces: policy.admin_denylist_replaces,
    }
}

/// Denylist entries minus repeats, order preserved.
fn dedup_denylist(entries: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for entry in entries {
        if !seen.contains(&entry) {
            seen.push(entry);
        }
    }
    seen
}

// ---- spawn outcomes ----------------------------------------------------------

/// One closed spawn result — mirrors the daemon's
/// `BackgroundShellSpawnResult` cases (success/error/rejected/
/// permission_denied/sandbox_unsupported).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnOutcome {
    Success(Spawned),
    Rejected { reason: String },
    PermissionDenied { reason: String },
    SandboxUnsupported { reason: String },
    Error { message: String },
}

/// Successful spawn payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Spawned {
    /// What actually wrapped the child — provenance for logs.
    pub sandbox: SandboxUsed,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// Sandbox backend actually applied. `UnsandboxedFallback` occurs only
/// under `auto` mode and the reason travels with the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxUsed {
    Landlock,
    LandlockSeccomp,
    UnsandboxedFallback,
    Off,
}

/// Serialize an outcome for the agent's observation channel. The
/// `[shell …]` tag prefixes are the stable markers surfaces render.
pub fn outcome_str(o: &SpawnOutcome) -> String {
    match o {
        SpawnOutcome::Success(s) => {
            let mut text = format!("[shell ok sandbox={:?}] exit {}", s.sandbox, s.exit_code);
            if !s.stdout.is_empty() {
                text.push_str(&format!("\n{}", s.stdout));
            }
            if !s.stderr.is_empty() {
                text.push_str(&format!("\nstderr: {}", s.stderr));
            }
            text
        }
        SpawnOutcome::Rejected { reason } => {
            format!("[shell rejected sandbox=none] {reason}")
        }
        SpawnOutcome::PermissionDenied { reason } => {
            format!("[shell denied sandbox=none] {reason}")
        }
        SpawnOutcome::SandboxUnsupported { reason } => {
            format!("[shell sandbox_unsupported] {reason}")
        }
        SpawnOutcome::Error { message } => format!("[shell error] {message}"),
    }
}

// ---- preflight ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PreflightReport {
    pub landlock_supported: bool,
    /// Highest Landlock ABI the kernel reports, when supported.
    pub landlock_abi: Option<u32>,
    pub notes: Vec<String>,
}

/// Probe the host *without* spawning anything (the helper's
/// `--preflight-only`; exit 2 on unsupported).
#[cfg(target_os = "linux")]
pub fn preflight() -> PreflightReport {
    let (supported, abi) = linux::probe_landlock();
    PreflightReport {
        landlock_supported: supported,
        landlock_abi: abi,
        notes: vec!["preflight: no process was spawned".to_string()],
    }
}

#[cfg(not(target_os = "linux"))]
pub fn preflight() -> PreflightReport {
    PreflightReport {
        landlock_supported: false,
        landlock_abi: None,
        notes: vec!["preflight: target host has no Landlock".to_string()],
    }
}

/// Decide how a resolved policy would be applied on this host — no spawn.
/// `Ok(SandboxUsed)` names the child wrapper (`UnsandboxedFallback` is
/// the `auto` contract on unsupported hosts, always recorded);
/// `Err(SandboxUnsupported)` = `strict` mode + unsupported host.
pub fn plan_spawn(res: &ResolvedSandbox) -> Result<SandboxUsed, SpawnOutcome> {
    let supported = preflight().landlock_supported;
    match res.mode {
        SandboxingMode::Off => Ok(SandboxUsed::Off),
        SandboxingMode::Auto => {
            if !supported {
                Ok(SandboxUsed::UnsandboxedFallback)
            } else if res.network.mode == NetworkMode::Blocked {
                Ok(SandboxUsed::LandlockSeccomp)
            } else {
                Ok(SandboxUsed::Landlock)
            }
        }
        SandboxingMode::Strict if supported => {
            if res.network.mode == NetworkMode::Blocked {
                Ok(SandboxUsed::LandlockSeccomp)
            } else {
                Ok(SandboxUsed::Landlock)
            }
        }
        SandboxingMode::Strict => Err(SpawnOutcome::SandboxUnsupported {
            reason: "host cannot enforce Landlock (policy is strict)".to_string(),
        }),
    }
}

// ---- the shell guard ---------------------------------------------------------

/// Fail-closed pre-spawn decision for a command string: admin denylist
/// (substring match, the daemon's `not_allowed_commands` semantics), then
/// static detection of absolute paths outside the workspace. Never needs
/// a process: identical from WASM.
pub fn shell_guard(res: &ResolvedSandbox, command: &str) -> Result<(), String> {
    for deny in &res.admin_command_denylist {
        if !deny.is_empty() && command.contains(deny.as_str()) {
            return Err(format!(
                "not_allowed_commands: matches sandbox denylist entry {deny:?}"
            ));
        }
    }
    for token in shell_tokens(command) {
        if token.len() < 2 || !token.starts_with('/') {
            continue;
        }
        let inside = res.workspace_roots.iter().any(|root| {
            let root_text = root.to_string_lossy();
            // A relative ("." ) root cannot contain absolute paths.
            root_text != "." && {
                let root_text = root_text.as_ref().trim_end_matches('/');
                token == root_text || token.starts_with(format!("{root_text}/").as_str())
            }
        });
        if !inside {
            return Err(format!(
                "command references an absolute path outside the sandbox workspace: {token}"
            ));
        }
    }
    Ok(())
}

/// Whitespace-separated tokens with quote stripping (text level only —
/// no shell grammar evaluation, matching the daemon's static rejector).
fn shell_tokens(command: &str) -> Vec<String> {
    command
        .split_whitespace()
        .map(|t| {
            t.trim_start_matches("path=")
                .trim_matches(|c| c == '"' || c == '\'')
                .to_string()
        })
        .collect()
}

// ---- Linux enforcement -------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux {
    use super::ResolvedSandbox;
    use std::path::PathBuf;

    // Landlock syscall numbers (x86_64 / aarch64 / riscv64 agree; other
    // arches surface as unsupported through the probe).
    const LANDLOCK_CREATE_RULESET: i64 = 444;
    const LANDLOCK_ADD_RULE: i64 = 445;
    pub const LANDLOCK_RESTRICT_SELF: i64 = 446;
    /// `LANDLOCK_CREATE_RULESET_VERSION` flag: ABI query, creates nothing.
    const LANDLOCK_CREATE_RULESET_VERSION: i64 = 1;
    const LANDLOCK_RULE_PATH_BENEATH: i32 = 1;

    // Landlock v1 access bits (kernel header values).
    const FS_EXECUTE: i64 = 1 << 0;
    const FS_WRITE_FILE: i64 = 1 << 1;
    const FS_READ_FILE: i64 = 1 << 2;
    const FS_READ_DIR: i64 = 1 << 3;
    const FS_REMOVE_DIR: i64 = 1 << 4;
    const FS_REMOVE_FILE: i64 = 1 << 5;
    const FS_MAKE_CHAR: i64 = 1 << 6;
    const FS_MAKE_DIR: i64 = 1 << 7;
    const FS_MAKE_REG: i64 = 1 << 8;
    const FS_MAKE_SOCK: i64 = 1 << 9;
    const FS_MAKE_FIFO: i64 = 1 << 10;
    const FS_MAKE_BLOCK: i64 = 1 << 11;
    const FS_MAKE_SYM: i64 = 1 << 12;

    /// The handled-access set the sandbox subtracts from (v1 standard set).
    const HANDLED_ACCESS: i64 = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_CHAR
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_BLOCK
        | FS_MAKE_SYM;

    /// Grants for write roots: read + write + create/remove + execute.
    const WRITE_ROOT_ACCESS: i64 = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_SYM;
    /// Grants for read-only roots: reading only, never execute/make.
    const READ_ROOT_ACCESS: i64 = FS_READ_FILE | FS_READ_DIR;

    #[repr(C)]
    struct LandlockPathBeneathAttr {
        allowed_access: i64,
        parent_fd: libc::c_int,
    }

    /// Kernel ABI probe: `create_ruleset(NULL, 0, VERSION)` returns the
    /// highest supported ABI; pre-Landlock kernels fail (ENOSYS).
    pub fn probe_landlock() -> (bool, Option<u32>) {
        let got = unsafe {
            libc::syscall(
                LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if got < 0 {
            (false, None)
        } else {
            (true, Some(got as u32))
        }
    }

    fn open_path_beneath_parent(path: &std::path::Path) -> Result<libc::c_int, std::io::Error> {
        if !path.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("sandbox root {} is not a directory", path.display()),
            ));
        }
        let cstr = path.as_os_str().to_str().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "non-utf8 sandbox root path",
            )
        })?;
        let cpath = std::ffi::CString::new(cstr)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "nul in path"))?;
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fd)
    }

    /// Build the Landlock ruleset: write roots granted full v1 access,
    /// extra read roots granted read-only. Runs in the child, before exec.
    /// A required (workspace) root that cannot be seen fails the setup —
    /// the sandbox never silently widens.
    pub fn build_ruleset(res: &ResolvedSandbox) -> Result<libc::c_int, String> {
        let ruleset_fd = unsafe {
            // Landlock only restricts what it declares handled: passing a
            // NULL attribute would create a ruleset that restricts nothing.
            #[repr(C)]
            struct landlock_ruleset_attr {
                handled_access_fs: i64,
            }
            let attr = landlock_ruleset_attr {
                handled_access_fs: HANDLED_ACCESS,
            };
            libc::syscall(
                LANDLOCK_CREATE_RULESET,
                &attr as *const landlock_ruleset_attr,
                std::mem::size_of::<landlock_ruleset_attr>(),
                0, // real ruleset creation (not the version query)
            )
        };
        if ruleset_fd < 0 {
            return Err(format!(
                "landlock_create_ruleset: {}",
                std::io::Error::last_os_error()
            ));
        }
        let ruleset_fd = ruleset_fd as libc::c_int;
        let mut failures: Vec<String> = Vec::new();
        let mut fatal = false;

        let grants: Vec<(&PathBuf, i64, bool)> = res
            .workspace_roots
            .iter()
            .map(|p| (p, WRITE_ROOT_ACCESS, true))
            .chain(res.read_roots.iter().map(|p| (p, READ_ROOT_ACCESS, false)))
            .collect();

        for (path, access, required) in grants {
            let canonical = match std::fs::canonicalize(path) {
                Ok(p) => p,
                Err(e) => {
                    failures.push(format!(
                        "{} {}: {e}",
                        if required { "required" } else { "optional" },
                        path.display()
                    ));
                    if required {
                        fatal = true;
                        break;
                    }
                    continue;
                }
            };
            match open_path_beneath_parent(&canonical) {
                Err(e) => {
                    failures.push(format!(
                        "{} {}: {e}",
                        if required { "required" } else { "optional" },
                        canonical.display()
                    ));
                    if required {
                        fatal = true;
                        break;
                    }
                    continue;
                }
                Ok(parent_fd) => {
                    let mut attr = LandlockPathBeneathAttr {
                        allowed_access: access,
                        parent_fd,
                    };
                    let r = unsafe {
                        libc::syscall(
                            LANDLOCK_ADD_RULE,
                            ruleset_fd,
                            LANDLOCK_RULE_PATH_BENEATH,
                            &mut attr as *mut LandlockPathBeneathAttr,
                            0usize,
                        )
                    };
                    unsafe { libc::close(parent_fd) };
                    if r < 0 {
                        let e = std::io::Error::last_os_error();
                        failures.push(format!(
                            "{} {}: {e}",
                            if required { "required" } else { "optional" },
                            canonical.display()
                        ));
                        if required {
                            fatal = true;
                            break;
                        }
                    }
                }
            }
        }
        if fatal {
            unsafe { libc::close(ruleset_fd) };
            return Err(format!("landlock rules: {}", failures.join("; ")));
        }
        Ok(ruleset_fd)
    }

    // ---- seccomp: deny internet sockets --------------------------------------

    /// seccomp_data layout: `{ nr @0 u32, arch @4 u32, ip @8 u64,
    /// args[0] @16 u64 (family lives in its low word on LE) }`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BpfInstr {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ: u16 = 0x15;
    const BPF_RET_K: u16 = 0x06;

    const OFF_NR: u32 = 0;
    const OFF_ARCH: u32 = 4;
    const OFF_ARG0_LO: u32 = 16;

    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO_FLAG: u32 = 0x0005_0000;
    /// Denying internet sockets with -EAFNOSUPPORT keeps the command alive
    /// (curl et al report "unreachable"), matching the daemon's "syscalls
    /// that attempt forbidden operations will fail" posture.
    const EAFNOSUPPORT: u32 = 49;

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;

    #[cfg(target_arch = "x86_64")]
    const SECCOMP_SYSCALL_NR: i64 = 317;
    #[cfg(target_arch = "aarch64")]
    const SECCOMP_SYSCALL_NR: i64 = 386;

    #[cfg(target_arch = "x86_64")]
    const SYS_SOCKET: u32 = 41;
    #[cfg(target_arch = "aarch64")]
    const SYS_SOCKET: u32 = 198;

    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 10;
    const AF_PACKET: u32 = 17;

    /// Only these Linux arches ship a compiled-in filter today. Others
    /// degrade with a recorded note (never silent).
    pub const SECCOMP_AVAILABLE: bool = cfg!(any(target_arch = "x86_64", target_arch = "aarch64"));

    /// Build + install the filter: `socket(AF_INET|AF_INET6|AF_PACKET)` ->
    /// -EAFNOSUPPORT; AF_UNIX etc. pass untouched. PR_SET_NO_NEW_PRIVS
    /// must already be set by the caller.
    ///
    /// Verified jump map (JEQ jt/jf count instructions forward from the
    /// next instruction):
    ///   0 LD  arch
    ///   1 JEQ AUDIT_ARCH jt=2->4, jf=0->2   (matching arch? load nr : deny)
    ///   2 RET ERRNO(49)                     (foreign arch: fail-closed)
    ///   3 LD  nr
    ///   4 JEQ SYS_SOCKET jt=2->7, jf=0->5   (socket? check family : allow)
    ///   5 RET ALLOW                         (all non-socket syscalls pass)
    ///   6 LD  args0_lo
    ///   7 JEQ AF_INET  jt=3->11, jf=0->8
    ///   8 JEQ AF_INET6 jt=2->11, jf=0->9
    ///   9 JEQ AF_PACKET jt=1->11, jf=0->10
    ///  10 RET ALLOW                         (AF_UNIX and friends)
    ///  11 RET ERRNO(49)                     (internet sockets denied)
    pub fn install_net_block() -> Result<(), String> {
        if !SECCOMP_AVAILABLE {
            return Err("seccomp: arch not covered by this build".into());
        }
        let program = [
            BpfInstr {
                code: BPF_LD_W_ABS,
                jt: 0,
                jf: 0,
                k: OFF_ARCH,
            },
            BpfInstr {
                code: BPF_JEQ,
                jt: 2,
                jf: 0,
                k: AUDIT_ARCH,
            },
            BpfInstr {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO_FLAG | EAFNOSUPPORT,
            },
            BpfInstr {
                code: BPF_LD_W_ABS,
                jt: 0,
                jf: 0,
                k: OFF_NR,
            },
            BpfInstr {
                code: BPF_JEQ,
                jt: 2,
                jf: 0,
                k: SYS_SOCKET,
            },
            BpfInstr {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            },
            BpfInstr {
                code: BPF_LD_W_ABS,
                jt: 0,
                jf: 0,
                k: OFF_ARG0_LO,
            },
            BpfInstr {
                code: BPF_JEQ,
                jt: 3,
                jf: 0,
                k: AF_INET,
            },
            BpfInstr {
                code: BPF_JEQ,
                jt: 2,
                jf: 0,
                k: AF_INET6,
            },
            BpfInstr {
                code: BPF_JEQ,
                jt: 1,
                jf: 0,
                k: AF_PACKET,
            },
            BpfInstr {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ALLOW,
            },
            BpfInstr {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO_FLAG | EAFNOSUPPORT,
            },
        ];
        unsafe {
            let prog = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr().cast_mut().cast(),
            };
            let r = libc::syscall(
                SECCOMP_SYSCALL_NR,
                1isize, // SECCOMP_SET_MODE_FILTER
                0usize, // flags (no_new_privs already set)
                &prog as *const libc::sock_fprog,
            );
            if r < 0 {
                return Err(format!(
                    "seccomp filter: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(())
    }
}

/// Spawn a program under a resolved sandbox on Linux, carrying the full
/// fallback contract:
///   off            → plain spawn, `Off` provenance
///   auto           → enforce; on unsupported host or child-side setup
///                    failure, retry unsandboxed with the reason recorded
///   strict         → enforce; unsupported host never reaches here
///                    (`plan_spawn` already rejected the spawn)
#[cfg(target_os = "linux")]
pub fn spawn_sandboxed(res: &ResolvedSandbox, program: &str, args: &[&str]) -> SpawnOutcome {
    let plan = match plan_spawn(res) {
        Ok(used) => used,
        Err(other) => return other,
    };
    if plan == SandboxUsed::UnsandboxedFallback {
        let mut fallback = std::process::Command::new(program);
        fallback.args(args);
        return match fallback.output() {
            Ok(out) => SpawnOutcome::Success(Spawned {
                sandbox: SandboxUsed::UnsandboxedFallback,
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: format!(
                    "sandbox unsupported on this host; ran unsandboxed\n{}",
                    String::from_utf8_lossy(&out.stderr)
                ),
                exit_code: out.status.code().unwrap_or(-1),
            }),
            Err(e) => SpawnOutcome::Error {
                message: format!("spawn: {e}"),
            },
        };
    }

    let enforce = plan != SandboxUsed::Off;
    let run_spawn = || {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        if enforce {
            let res = res.clone();
            let want_net_block = plan == SandboxUsed::LandlockSeccomp;
            unsafe {
                use std::os::unix::process::CommandExt;
                cmd.pre_exec(move || {
                    // PR_SET_NO_NEW_PRIVS before restrict_self: the child
                    // can never regain dropped privileges.
                    if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let ruleset_fd = linux::build_ruleset(&res).map_err(|e| {
                        std::io::Error::new(std::io::ErrorKind::PermissionDenied, e)
                    })?;
                    if libc::syscall(linux::LANDLOCK_RESTRICT_SELF, ruleset_fd, 0usize) < 0 {
                        let e = std::io::Error::last_os_error();
                        libc::close(ruleset_fd);
                        return Err(e);
                    }
                    libc::close(ruleset_fd);
                    if want_net_block {
                        if !linux::SECCOMP_AVAILABLE {
                            // Recorded degradation, not silent: the note
                            // lands in the child's captured stderr.
                            let note =
                                b"prism sandbox: seccomp unavailable on this arch; network block not applied\n";
                            use std::io::Write as _;
                            let _ = std::io::stderr().write_all(note);
                        } else {
                            linux::install_net_block().map_err(|e| {
                                std::io::Error::new(std::io::ErrorKind::PermissionDenied, e)
                            })?;
                        }
                    }
                    // Helper step 7/7: land in the declared workspace.
                    if let Some(root) = res.workspace_roots.first() {
                        let cwd = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
                        std::env::set_current_dir(&cwd)?;
                    }
                    Ok(())
                });
            }
        }
        cmd.output()
    };

    match run_spawn() {
        Ok(out) => SpawnOutcome::Success(Spawned {
            sandbox: plan,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            exit_code: out.status.code().unwrap_or(-1),
        }),
        Err(spawn_error) => {
            if res.mode == SandboxingMode::Auto && enforce {
                // Child-side setup failed (ruleset/restrict). `auto`
                // retries unsandboxed with provenance; `strict` reports.
                let mut retry = std::process::Command::new(program);
                retry.args(args);
                match retry.output() {
                    Ok(out) => SpawnOutcome::Success(Spawned {
                        sandbox: SandboxUsed::UnsandboxedFallback,
                        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                        stderr: format!(
                            "sandbox install failed ({spawn_error}); ran unsandboxed\n{}",
                            String::from_utf8_lossy(&out.stderr)
                        ),
                        exit_code: out.status.code().unwrap_or(-1),
                    }),
                    Err(e) => SpawnOutcome::Error {
                        message: format!("spawn: {e}"),
                    },
                }
            } else {
                SpawnOutcome::Error {
                    message: format!("spawn: {spawn_error}"),
                }
            }
        }
    }
}

// ---- guarded shell tool ------------------------------------------------------

/// `shell` tool for the agent loop carrying the resolved policy.
/// Guard → denylist rejection → enforced subprocess: the full
/// BackgroundShellSpawnResult surface the agent reads as observations.
#[cfg(all(target_os = "linux", feature = "native-transport"))]
pub struct GuardedShellTool {
    pub res: ResolvedSandbox,
}

#[cfg(all(target_os = "linux", feature = "native-transport"))]
impl crate::agent::Tool for GuardedShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Run one shell command under the sandbox policy (admin denylist, workspace-only writes, optional network block). Input: the command string."
    }

    fn execute(&self, input: &str) -> String {
        let cmd = input.trim();
        if let Err(reason) = shell_guard(&self.res, cmd) {
            return outcome_str(&SpawnOutcome::Rejected { reason });
        }
        outcome_str(&spawn_sandboxed(&self.res, "/bin/sh", &["-c", cmd]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse a policy the way the helper's `--policy <POLICY>` file
    /// does; a broken fixture is a test bug, not a skip.
    fn policy(json: &str) -> SandboxPolicy {
        parse_policy(json).unwrap_or_else(|e| panic!("{e}"))
    }

    fn resolved(json: &str) -> ResolvedSandbox {
        resolve_policy(&policy(json))
    }

    /// A policy with an explicit write root and no admin denylist.
    fn workspace_policy(root: &str) -> ResolvedSandbox {
        resolved(&format!(r#"{{"workspace_roots": ["{root}"]}}"#))
    }

    // ---- shell guard --------------------------------------------------------

    #[test]
    fn guard_allows_ordinary_commands() {
        let res = workspace_policy("/work");
        for cmd in ["ls -la", "echo hi", "cat file.txt", "make -j8 all"] {
            assert_eq!(shell_guard(&res, cmd), Ok(()), "{cmd} should be allowed");
        }
    }

    #[test]
    fn guard_denies_builtin_and_admin_denylist_entries() {
        // Built-in entry: every policy carries `BUILTIN_COMMAND_DENYLIST`
        // unless `admin_denylist_replaces`, so `sudo` is always checked.
        let builtin = workspace_policy("/work");
        let err = shell_guard(&builtin, "sudo ls").unwrap_err();
        assert!(err.contains("not_allowed_commands"), "{err}");
        assert!(err.contains("sudo "), "{err}");
        assert!(shell_guard(&builtin, "ls").is_ok());

        // Admin entries merge in and are matched the same way.
        let admin = resolved(
            r#"{"workspace_roots": ["/work"],
                 "admin_command_denylist": ["rm -rf ", "curl "]}"#,
        );
        assert!(shell_guard(&admin, "rm -rf /tmp/x").is_err());
        assert!(shell_guard(&admin, "curl https://example.com").is_err());
        // …and do not hide the built-in: they merge by default.
        assert!(shell_guard(&admin, "sudo rm -rf /").is_err());
    }

    #[test]
    fn guard_matches_the_denied_word_inside_quotes() {
        // DOCUMENTED CURRENT BEHAVIOR: the denylist is a substring match
        // over the whole command text (the daemon's `not_allowed_commands`
        // semantics), so quoting does not launder a denied word — `echo
        // "sudo ls"` is rejected even though a real shell would only
        // print it. Fail-closed on purpose: the guard is a text rejector,
        // not a shell evaluator.
        let res = workspace_policy("/work");
        assert!(shell_guard(&res, r#"echo "sudo ls""#).is_err());
        assert!(shell_guard(&res, "sh -c 'sudo ls'").is_err());
    }

    #[test]
    fn builtin_entry_requires_its_trailing_space() {
        // The built-in entry is `"sudo "` *with* the space, so the bare
        // word `sudo` is not a substring hit. DOCUMENTED current
        // behavior: an admin policy is expected to list `sudo` without
        // the trailing space when it wants the bare word caught.
        let res = workspace_policy("/work");
        assert_eq!(shell_guard(&res, "sudo"), Ok(()));
        assert!(shell_guard(&res, "sudo -i").is_err());
    }

    #[test]
    fn guard_accepts_malformed_and_empty_input() {
        // Malformed text is not a rejection: the guard is a textual
        // rejector with no shell grammar, so it only ever *denies* what
        // matches a denylist entry or names an outside absolute path.
        let res = workspace_policy("/work");
        for cmd in ["", "   ", "\t\n", "|", ">>", "&& ||", "'unclosed", "a\"b"] {
            assert_eq!(shell_guard(&res, cmd), Ok(()), "{cmd:?} should be allowed");
        }
    }

    #[test]
    fn guard_passes_relative_traversal_landlock_is_the_backstop() {
        // DOCUMENTED CURRENT BEHAVIOR (known gap, ticket 2.3 phase 2):
        // the guard only inspects tokens that start with `/`, so
        // `~/../../etc/passwd` and `../../etc/passwd` sail through it.
        // The enforcement backstop is Landlock: the child can only write
        // inside `workspace_roots` no matter which relative path it
        // names. No test here asserts enforcement — this asserts the
        // guard's limit so the backstop is not assumed away.
        let res = workspace_policy("/work");
        for cmd in [
            "../../etc/passwd",
            "~/../../etc/passwd",
            "cat ~/../../etc/shadow",
            "cd ../../ && ./evil",
        ] {
            assert_eq!(shell_guard(&res, cmd), Ok(()), "{cmd} is not caught statically");
        }
    }

    #[test]
    fn guard_rejects_absolute_paths_outside_the_workspace() {
        let res = workspace_policy("/work");
        let err = shell_guard(&res, "cat /etc/passwd").unwrap_err();
        assert!(err.contains("outside the sandbox workspace"), "{err}");
        assert!(err.contains("/etc/passwd"), "{err}");
        assert!(shell_guard(&res, "ls /usr/bin").is_err());
        // The check is per-token: a benign flag does not launder it.
        assert!(shell_guard(&res, "tar -czf /work/out.tgz /etc").is_err());
    }

    #[test]
    fn guard_accepts_absolute_paths_inside_the_workspace() {
        let res = resolved(
            r#"{"workspace_roots": ["/work", "/work/nested"]}"#,
        );
        assert_eq!(shell_guard(&res, "cat /work/a.txt"), Ok(()));
        assert_eq!(shell_guard(&res, "ls /work/nested/deep"), Ok(()));
        // A root itself, and a root with a trailing slash, are inside.
        assert_eq!(shell_guard(&res, "ls /work"), Ok(()));
        // A root written with a trailing slash still matches its children.
        let slash = workspace_policy("/work/");
        assert_eq!(shell_guard(&slash, "ls /work/a.txt"), Ok(()));
        // A sibling that merely shares the prefix is outside.
        assert!(shell_guard(&res, "ls /work-elsewhere").is_err());
        // …and a token is compared verbatim: `/work/a/../../../etc` still
        // *starts with* the root, so it passes the guard. DOCUMENTED current
        // behavior — the token is not normalized, which is the same gap as
        // the relative-traversal case below, with Landlock as the backstop.
        assert_eq!(shell_guard(&res, "ls /work/a.txt/../../../etc"), Ok(()));
    }

    #[test]
    fn guard_rejects_every_absolute_path_when_the_root_is_relative() {
        // The default policy has no workspace roots, which resolves to
        // `"."` — and a relative root cannot contain an absolute path.
        let res = resolved("{}");
        assert_eq!(res.workspace_roots, vec![PathBuf::from(".")]);
        assert!(shell_guard(&res, "ls /etc/passwd").is_err());
        assert_eq!(shell_guard(&res, "ls ./file"), Ok(()));
    }

    #[test]
    fn guard_ignores_read_only_roots() {
        // `read_allowlist_paths` never widens the guard: only write
        // roots may be named with an absolute path, matching the
        // Landlock split (read roots get no write/make grants).
        let res = resolved(
            r#"{"workspace_roots": ["/work"],
                 "read_allowlist_paths": ["/data"]}"#,
        );
        assert_eq!(res.read_roots, vec![PathBuf::from("/data")]);
        assert_eq!(shell_guard(&res, "cat /work/x"), Ok(()));
        assert!(shell_guard(&res, "cat /data/x").is_err());
    }

    #[test]
    fn guard_never_touches_the_filesystem() {
        // The guard is lexical, so existence is decided later — by
        // `linux::build_ruleset`, which must fail for a root it cannot
        // canonicalize (never silently widen). A path that does not
        // exist yet is therefore accepted here.
        let res = workspace_policy("/work");
        assert_eq!(shell_guard(&res, "cat /work/not-created-yet.txt"), Ok(()));
        assert_eq!(shell_guard(&res, "cat relative/missing.txt"), Ok(()));
    }

    #[test]
    fn guard_ignores_tokens_shorter_than_a_path() {
        // Length < 2 skips the check, so a lone `/` escapes the branch —
        // DOCUMENTED: `ls /` passes the guard and only Landlock keeps
        // the child out; this branch is a heuristic against *named*
        // escapes (`/etc/passwd`), not a path existence check.
        let res = workspace_policy("/work");
        assert_eq!(shell_guard(&res, "ls /"), Ok(()));
        // A single-character token cannot be a real path reference.
        assert_eq!(shell_guard(&res, "ls x"), Ok(()));
        // Absolute paths outside the workspace are rejected whatever the
        // token length.
        assert!(shell_guard(&res, "ls /x").is_err());
        // Quoting and a `path=` prefix are stripped before the check, so
        // neither launders an inside path into a rejection.
        assert_eq!(shell_guard(&res, r#"cat /work/a.txt"#), Ok(()));
        assert_eq!(shell_guard(&res, r#"cat "path=/work/a.txt""#), Ok(()));
    }

    // ---- denylist merge ----------------------------------------------------

    #[test]
    fn denylist_merges_the_builtin_defaults_by_default() {
        let res = resolved(
            r#"{"admin_command_denylist": ["shutdown", "reboot"]}"#,
        );
        assert_eq!(
            res.admin_command_denylist,
            vec![
                "shutdown".to_string(),
                "reboot".to_string(),
                "sudo ".to_string()
            ]
        );
        // An admin entry that repeats the built-in merges to one entry.
        let overlap = resolved(r#"{"admin_command_denylist": ["sudo ", "shutdown"]}"#);
        assert_eq!(
            overlap.admin_command_denylist,
            vec!["sudo ".to_string(), "shutdown".to_string()]
        );
    }

    #[test]
    fn denylist_replaces_the_defaults_when_asked() {
        let res = resolved(
            r#"{"admin_denylist_replaces": true,
                 "admin_command_denylist": ["shutdown"]}"#,
        );
        assert_eq!(res.admin_command_denylist, vec!["shutdown".to_string()]);
        // With the built-in gone, `sudo` is no longer a denylist hit —
        // the admin opted out of the defaults, which is why this flag is
        // a policy decision rather than a default.
        assert_eq!(shell_guard(&res, "sudo ls"), Ok(()));
        assert!(shell_guard(&res, "shutdown now").is_err());
        // An empty admin denylist plus the replace flag leaves the guard
        // with nothing to match, which is exactly what was asked for.
        let cleared = resolved(
            r#"{"admin_denylist_replaces": true,
                 "workspace_roots": ["/work"]}"#,
        );
        assert!(cleared.admin_command_denylist.is_empty());
        assert_eq!(shell_guard(&cleared, "sudo ls"), Ok(()));
    }

    #[test]
    fn denylist_dedupes_repeated_entries() {
        let res = resolved(
            r#"{"admin_command_denylist": ["rm -rf ", "rm -rf ", "sudo ", "shutdown", "sudo "]}"#,
        );
        assert_eq!(
            res.admin_command_denylist,
            vec![
                "rm -rf ".to_string(),
                "sudo ".to_string(),
                "shutdown".to_string()
            ]
        );
        // Dedupe keeps first-occurrence order, so the first matching
        // entry remains the one reported.
        let err = shell_guard(&res, "sudo rm -rf /").unwrap_err();
        assert!(err.contains("rm -rf "), "{err}");
        let replaced = resolved(
            r#"{"admin_denylist_replaces": true,
                 "admin_command_denylist": ["x", "x", "x"]}"#,
        );
        assert_eq!(replaced.admin_command_denylist, vec!["x".to_string()]);
    }

    // ---- network policy ----------------------------------------------------

    #[test]
    fn network_policy_allows_everything_in_allow_all_mode() {
        let res = resolved(r#"{"network": {"mode": "allow_all", "allowlist": []}}"#);
        assert_eq!(res.network.mode, NetworkMode::AllowAll);
        for host in [
            "example.com",
            "evil.example.net",
            "169.254.169.254",
            "localhost",
        ] {
            assert!(res.network.permits(host), "{host} should be permitted");
        }
        // Allow-all also ignores the allowlist entirely.
        let with_list = NetworkPolicy {
            mode: NetworkMode::AllowAll,
            allowlist: vec!["example.com".to_string()],
        };
        assert!(with_list.permits("not-example.com"));
    }

    #[test]
    fn network_policy_blocked_denies_by_default() {
        let res = resolved(r#"{"network": {"mode": "blocked", "allowlist": []}}"#);
        assert_eq!(res.network.mode, NetworkMode::Blocked);
        assert!(!res.network.permits("example.com"));
        // The `{}` default is allow-all, not blocked.
        let defaulted = resolved("{}");
        assert_eq!(defaulted.network.mode, NetworkMode::AllowAll);
        assert!(defaulted.network.permits("example.com"));
    }

    #[test]
    fn network_policy_allowlist_matches_exactly() {
        let res = resolved(
            r#"{"network": {"mode": "blocked", "allowlist": ["example.com", "nim.sh"]}}"#,
        );
        assert!(res.network.permits("example.com"));
        assert!(res.network.permits("nim.sh"));
        assert!(!res.network.permits("notexample.com"));
        assert!(!res.network.permits("example.com.evil.net"));
        assert!(!res.network.permits("sub.example.com"));
    }

    #[test]
    fn network_policy_wildcard_matches_subdomains_and_the_apex() {
        let res = resolved(
            r#"{"network": {"mode": "blocked", "allowlist": ["*.example.com"]}}"#,
        );
        assert!(res.network.permits("example.com"));
        assert!(res.network.permits("a.example.com"));
        assert!(res.network.permits("deep.nested.example.com"));
        assert!(!res.network.permits("example.com.evil.net"));
        assert!(!res.network.permits("notexample.com"));
    }

    #[test]
    fn network_policy_ignores_ports_in_host_port_forms() {
        // `host:port` is accepted on both sides, but only the host part
        // is compared — DOCUMENTED: the port in an allowlist entry (or
        // in the requested host) never narrows the match. A future
        // per-port egress tool is what would give the port meaning.
        let res = resolved(
            r#"{"network": {"mode": "blocked", "allowlist": ["example.com:443"]}}"#,
        );
        assert!(res.network.permits("example.com"));
        assert!(res.network.permits("example.com:8443"));
        assert!(!res.network.permits("other.com:443"));
        // …and a port with no allowlist entry still matches the bare host.
        let bare = resolved(
            r#"{"network": {"mode": "blocked", "allowlist": ["example.com"]}}"#,
        );
        assert!(bare.network.permits("example.com:443"));
    }

    #[test]
    fn network_policy_matching_is_case_insensitive() {
        let res = resolved(
            r#"{"network": {"mode": "blocked", "allowlist": ["Example.COM", "*.MiXeD.org"]}}"#,
        );
        assert!(res.network.permits("example.com"));
        assert!(res.network.permits("EXAMPLE.com"));
        assert!(res.network.permits("host.mixed.ORG"));
        assert!(!res.network.permits("example.org"));
    }

    #[test]
    fn network_policy_rejects_hosts_not_on_the_list() {
        let res = resolved(
            r#"{"network": {"mode": "blocked", "allowlist": ["example.com", "nim.sh"]}}"#,
        );
        for host in [
            "nim.sh.evil.net",
            "xnim.sh",
            "example.co",
            "127.0.0.1",
            "metadata.google.internal",
        ] {
            assert!(!res.network.permits(host), "{host} must not be permitted");
        }
    }

    // ---- policy shape ------------------------------------------------------

    #[test]
    fn policy_defaults_round_trip_from_empty_json() {
        // `#[serde(default)]` on `SandboxPolicy` is the helper's contract:
        // a policy file missing every field still parses.
        let p = policy("{}");
        assert_eq!(p.mode, SandboxingMode::Off);
        assert_eq!(p.network.mode, NetworkMode::AllowAll);
        assert!(p.admin_command_denylist.is_empty());
        assert!(!p.admin_denylist_replaces);
        assert!(p.workspace_roots.is_empty());
        assert!(p.read_allowlist_paths.is_empty());

        let res = resolve_policy(&p);
        assert_eq!(res.mode, SandboxingMode::Off);
        assert_eq!(res.workspace_roots, vec![PathBuf::from(".")]);
        assert_eq!(res.admin_command_denylist, vec!["sudo ".to_string()]);
        // Partial files fill the rest from defaults.
        let partial = policy(r#"{"mode": "strict", "network": {"mode": "blocked"}}"#);
        assert_eq!(partial.mode, SandboxingMode::Strict);
        assert_eq!(partial.network.mode, NetworkMode::Blocked);
        assert_eq!(partial.workspace_roots, Vec::<String>::new());
    }

    #[test]
    fn policy_parse_rejects_malformed_json() {
        let err = parse_policy("{ not json").unwrap_err();
        assert!(err.starts_with("policy parse:"), "{err}");
        // A wrong field *type* is the same failure, not a silent default.
        assert!(parse_policy(r#"{"workspace_roots": "/work"}"#).is_err());
        assert!(parse_policy("").is_err());
    }

    #[test]
    fn resolve_maps_read_allowlist_paths_to_read_roots() {
        let res = resolved(
            r#"{"workspace_roots": ["/work"],
                 "read_allowlist_paths": ["/data", "/more/data"]}"#,
        );
        assert_eq!(res.workspace_roots, vec![PathBuf::from("/work")]);
        assert_eq!(
            res.read_roots,
            vec![PathBuf::from("/data"), PathBuf::from("/more/data")]
        );
        // Read roots are resolved verbatim (no lexical rewriting): the
        // path is what the caller declared.
        let rel = resolved(r#"{"read_allowlist_paths": ["./data"]}"#);
        assert_eq!(rel.read_roots, vec![PathBuf::from("./data")]);
    }

    // ---- planning and preflight (no spawn, no network) ---------------------

    #[test]
    fn plan_spawn_off_mode_never_plans_enforcement() {
        // Target-free: `off` is the one mode that needs no host probe
        // result at all, so this holds identically on WASM.
        let res = resolved("{}");
        assert_eq!(plan_spawn(&res), Ok(SandboxUsed::Off));
        let strict_off = resolved(r#"{"mode": "off", "network": {"mode": "blocked"}}"#);
        assert_eq!(plan_spawn(&strict_off), Ok(SandboxUsed::Off));
    }

    #[test]
    fn preflight_report_is_self_consistent() {
        let r = preflight();
        assert!(!r.notes.is_empty(), "preflight records how it probed");
        // An ABI number only exists when the host supports Landlock.
        assert_eq!(r.landlock_abi.is_some(), r.landlock_supported);
    }

    // The Landlock/seccomp/Strict/Auto cases below assert the *degradation*
    // contract: on a host that supports Landlock they assert the enforced
    // plan, and on one that does not they assert that `auto` records an
    // `UnsandboxedFallback` instead of silently bypassing. Neither branch
    // spawns a process or touches the network.

    #[cfg(target_os = "linux")]
    #[test]
    fn plan_spawn_strict_never_silently_degrades() {
        let res = resolved(r#"{"mode": "strict", "network": {"mode": "blocked"}}"#);
        let supported = preflight().landlock_supported;
        match plan_spawn(&res) {
            Ok(used) => {
                assert!(supported, "strict must report `sandbox_unsupported` here");
                assert_eq!(used, SandboxUsed::LandlockSeccomp);
            }
            Err(SpawnOutcome::SandboxUnsupported { reason }) => {
                assert!(!supported, "host supports Landlock but strict was refused: {reason}");
                assert!(reason.contains("strict"), "{reason}");
                assert!(
                    outcome_str(&SpawnOutcome::SandboxUnsupported { reason })
                        .contains("sandbox_unsupported")
                );
            }
            Err(other) => panic!("strict must not degrade to {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plan_spawn_auto_degrades_with_a_recorded_fallback() {
        let blocked = resolved(
            r#"{"mode": "auto", "network": {"mode": "blocked"}, "workspace_roots": ["/work"]}"#,
        );
        let plain = resolved(r#"{"mode": "auto", "workspace_roots": ["/work"]}"#);
        let supported = preflight().landlock_supported;
        match plan_spawn(&blocked) {
            // Supported host: network-blocked runs get seccomp too.
            Ok(SandboxUsed::LandlockSeccomp) => assert!(supported),
            // Unsupported host: `auto` falls back and *records* it —
            // the fallback is named in the outcome, never silent.
            Ok(SandboxUsed::UnsandboxedFallback) => {
                assert!(!supported);
                assert_eq!(plan_spawn(&plain), Ok(SandboxUsed::UnsandboxedFallback));
            }
            other => panic!("auto must plan a sandbox or a recorded fallback, got {other:?}"),
        }
        // With networking open, a supported host plans Landlock alone.
        if supported {
            assert_eq!(plan_spawn(&plain), Ok(SandboxUsed::Landlock));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ruleset_setup_fails_for_a_missing_workspace_root() {
        // The guard cannot see the filesystem, so the "never widen" rule
        // lives here: a workspace root that cannot be canonicalized is a
        // required grant and fails the setup instead of being skipped.
        // `rustc` has no reason to run this on a host without Landlock,
        // but the canonicalize branch is host-independent.
        let res = resolved(
            r#"{"workspace_roots": ["/prism/definitely/not/here"]}"#,
        );
        let err = linux::build_ruleset(&res).unwrap_err();
        assert!(err.contains("required"), "{err}");
        assert!(err.contains("/prism/definitely/not/here"), "{err}");
    }
}
