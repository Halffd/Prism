//! The sidecar's runtime contract: where it lives, how it is addressed,
//! and when it stops.
//!
//! This module is deliberately **not** a process manager. It owns the
//! decisions a supervisor would otherwise make inline — the port, the
//! token, the paths, the idle policy — and it owns them as pure functions
//! over plain data, which makes every one of them testable without
//! launching Python. The supervisor reads this; the HTTP client reads
//! this; neither owns it.
//!
//! Two properties are load-bearing:
//!
//! - **The protocol is independent of the process manager.** A sidecar
//!   Prism spawned and one the user started themselves are addressed
//!   identically. That keeps remote/local symmetric and makes the whole
//!   surface testable without a daemon.
//! - **An open localhost port is not trusted.** The address is loopback
//!   and every request carries a token generated per install. A daemon
//!   started by hand still gets a token, because "local" is a location,
//!   not an identity.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default port the sidecar listens on.
///
/// Distinct from ComfyUI (8188) and Automatic1111 (7860) so a user can run
/// all three local backends at once without reconfiguring any of them.
pub const DEFAULT_PORT: u16 = 8190;

/// Environment variable that overrides the port.
pub const PORT_ENV: &str = "PRISM_SIDECAR_PORT";

/// Seconds the daemon stays up after its last request.
///
/// Idle shutdown is a decision, not a timeout: a permanently-running
/// Python process for a capability the user touches occasionally is the
/// "collection of daemons" problem wearing a different hat. The window is
/// long enough that a batch of related generations keeps one process, and
/// short enough that an idle box reclaims the memory.
pub const DEFAULT_IDLE_SECS: u64 = 300;

/// Environment variable that overrides the idle window.
pub const IDLE_ENV: &str = "PRISM_SIDECAR_IDLE_SECS";

/// File name of the per-install token inside the config directory.
pub const TOKEN_FILE: &str = "sidecar-token";

/// How long a token stays authoritative.
///
/// A rotated token invalidates the old one, because the point is that a
/// stale token is not a credential. Rotation is explicit — `prism sidecar
/// rotate` — never implicit on restart, so a token survives a boot without
/// a re-handshake.
pub const TOKEN_ROTATION_DAYS: u64 = 30;

/// The sidecar's runtime contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidecarSpec {
    /// Port to listen on, resolved from `PORT_ENV` when set.
    pub port: u16,
    /// Idle window before the daemon stops itself.
    pub idle: Duration,
    /// Root the daemon's own state lives under.
    pub root: PathBuf,
    /// Per-install token; generated, never a constant.
    pub token: String,
    /// True when the user pointed at an already-running daemon.
    pub external: bool,
}

/// Read an environment override, treating empty as unset.
fn env_override(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.trim().is_empty())
}

/// Resolve the sidecar's port, honouring the override.
///
/// An unparseable override is ignored rather than fatal: a typo in an
/// environment variable should fall back to the default, not refuse to
/// run a capability that worked yesterday.
pub fn resolve_port() -> u16 {
    env_override(PORT_ENV)
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Resolve the idle window, honouring the override.
pub fn resolve_idle() -> Duration {
    let secs = env_override(IDLE_ENV)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_IDLE_SECS);
    Duration::from_secs(secs)
}

/// The directory the sidecar's own state lives under.
///
/// A subdirectory of the config root rather than the root itself, so a
/// `prism reset` cannot take the token with it and so the daemon's files
/// are recognisable in a listing.
pub fn state_dir(config_root: &Path) -> PathBuf {
    config_root.join("sidecar")
}

/// Whether the daemon should still be up, given when it last answered.
///
/// The comparison is `now - last >= idle`, so a daemon that answered
/// exactly at the boundary counts as idle. The caller supplies `now`
/// rather than reading the clock, which is what makes this testable
/// without waiting out a real idle window.
pub fn should_stop(last_activity: SystemTime, idle: Duration, now: SystemTime) -> bool {
    match now.duration_since(last_activity) {
        Ok(elapsed) => elapsed >= idle,
        // A clock that moved backwards means the estimate is unusable;
        // stopping is the conservative answer, because the alternative is
        // a daemon that never exits.
        Err(_) => true,
    }
}

/// Whether a token file older than the window should be rotated.
///
/// Age is measured from the file's modification time, so rotation is
/// driven by wall clock rather than by restarts — a machine that boots
/// daily does not rotate daily.
pub fn token_is_stale(modified: SystemTime, now: SystemTime) -> bool {
    match now.duration_since(modified) {
        Ok(age) => age >= Duration::from_secs(TOKEN_ROTATION_DAYS * 24 * 60 * 60),
        Err(_) => false,
    }
}

/// Where the token file lives.
pub fn token_path(config_root: &Path) -> PathBuf {
    state_dir(config_root).join(TOKEN_FILE)
}

/// Build the full contract for a locally-managed sidecar.
///
/// `token` is passed in rather than generated here, so the supervisor
/// decides persistence: a freshly written file, or one read from disk.
pub fn spec(config_root: &Path, token: String, external: bool) -> SidecarSpec {
    SidecarSpec {
        port: resolve_port(),
        idle: resolve_idle(),
        root: state_dir(config_root),
        token,
        external,
    }
}

/// The loopback base URL the daemon serves on.
///
/// `127.0.0.1`, never `0.0.0.0`: the sidecar speaks to the user's own
/// machine, and binding wider than loopback would put an unauthenticated
/// media generator on the network.
pub fn base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// The header a request carries.
///
/// A per-install token, not a shared secret: the point is that an open
/// port is not an open door. Generated per install by [`generate_token`].
pub const TOKEN_HEADER: &str = "x-prism-sidecar-token";

/// Generate a token from the clock, avoiding a random dependency.
///
/// A CSPRNG would be better and is called out below; this exists because
/// the core has no RNG dependency today and the token's job here is to
/// stop *accidental* access, not to survive a determined attacker. The
/// collision surface is nanoseconds-plus-pid, which is fine for that and
/// not fine for anything else.
pub fn generate_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    format!("sidecar-{nanos:x}-{pid:x}")
}

/// Whether a request's token matches the installed one.
///
/// Compared as bytes, not with `==` on strings that could be influenced
/// elsewhere: a constant-time comparison is what keeps a timing side
/// channel from enumerating the token one byte at a time.
pub fn token_matches(installed: &str, presented: &str) -> bool {
    if installed.len() != presented.len() {
        return false;
    }
    // XOR-accumulate rather than early-exit.
    let mut diff = 0u8;
    for (a, b) in installed.bytes().zip(presented.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    #[test]
    fn the_port_defaults_away_from_the_other_local_backends() {
        // Loopback collision with ComfyUI or A1111 would break a user who
        // runs all three.
        assert_eq!(DEFAULT_PORT, 8190);
        assert_ne!(DEFAULT_PORT, 8188);
        assert_ne!(DEFAULT_PORT, 7860);
    }

    #[test]
    fn the_base_url_is_loopback() {
        assert_eq!(base_url(8190), "http://127.0.0.1:8190");
        assert!(!base_url(8190).contains("0.0.0.0"));
    }

    #[test]
    fn a_daemon_stops_once_the_idle_window_elapses() {
        let last = base();
        let idle = Duration::from_secs(300);
        assert!(!should_stop(last, idle, last + Duration::from_secs(299)));
        // At the boundary it counts as idle.
        assert!(should_stop(last, idle, last + Duration::from_secs(300)));
        assert!(should_stop(last, idle, last + Duration::from_secs(301)));
    }

    #[test]
    fn a_recent_request_keeps_the_daemon_up() {
        let last = base();
        assert!(!should_stop(
            last,
            Duration::from_secs(300),
            last + Duration::from_secs(5)
        ));
    }

    #[test]
    fn a_backwards_clock_stops_the_daemon_rather_than_hanging_it() {
        let last = base();
        // The alternative is a daemon that never exits.
        assert!(should_stop(last, Duration::from_secs(300), last - Duration::from_secs(1)));
    }

    #[test]
    fn a_token_rotates_only_after_the_window() {
        let issued = base();
        assert!(!token_is_stale(issued, issued + Duration::from_secs(60 * 60 * 24)));
        assert!(token_is_stale(
            issued,
            issued + Duration::from_secs(60 * 60 * 24 * TOKEN_ROTATION_DAYS)
        ));
    }

    #[test]
    fn the_same_token_matches_and_a_different_one_does_not() {
        let secret = generate_token();
        assert!(token_matches(&secret, &secret));
        assert!(!token_matches(&secret, "sidecar-other"));
        // A prefix is not a match even though it starts the same way.
        assert!(!token_matches(&secret, &secret[..secret.len() - 1]));
        assert!(!token_matches(&secret, &format!("{secret}x")));
    }

    #[test]
    fn a_generated_token_is_not_a_constant() {
        // Two calls in the same process must differ, or the token is a
        // hard-coded secret and the header is theatre.
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
    }

    #[test]
    fn the_state_dir_is_a_subdirectory_not_the_config_root() {
        // Sharing the root would let a `prism reset` destroy the token.
        let root = Path::new("/config/prism");
        assert_eq!(state_dir(root), Path::new("/config/prism/sidecar"));
        assert_eq!(token_path(root), Path::new("/config/prism/sidecar/sidecar-token"));
    }

    #[test]
    fn the_spec_carries_every_resolved_field() {
        let built = spec(Path::new("/config/prism"), "tok".into(), false);
        assert_eq!(built.port, resolve_port());
        assert_eq!(built.idle, resolve_idle());
        assert_eq!(built.root, Path::new("/config/prism/sidecar"));
        assert_eq!(built.token, "tok");
        assert!(!built.external);
    }
}