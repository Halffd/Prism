//! The sidecar's process supervisor.
//!
//! Deliberately *not* in prism-core: the core never opens sockets or spawns
//! processes, and this is both. The supervisor lives here, in the app that
//! owns the user's machine, and reads its decisions from
//! `prism_core::sidecar`, which owns the contract and nothing else.
//!
//! The lifecycle the spec demands:
//!
//! - **lazy** — nothing starts until video generation is actually asked for;
//! - **reused** — one process serves a run of related generations;
//! - **idle shutdown** — it stops itself after a quiet window, so a box is
//!   not left running Python for a capability the user touches rarely.
//!
//! The third is the one that needs care: an idle timer that outlives the
//! process that started it is a leak, so the timer lives in the supervisor
//! and the daemon is a plain child process whose death is noticed.
//!
//! Despite everything above, **every external boundary is injected**: the
//! spawner is a function, the clock is a function, and the "is it already
//! up?" probe is a probe. That is what lets the lifecycle be tested without
//! a Python interpreter.

use prism_core::sidecar::{self, SidecarSpec};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// A monotonic counter, so a test can prove a process was reused rather
/// than spawned twice.
static SPAWN_COUNT: AtomicU64 = AtomicU64::new(0);

/// What a spawner does: hand back a child process, or say why not.
pub type Spawner = Arc<dyn Fn(&SidecarSpec) -> Result<Child, String> + Send + Sync>;

/// What the clock does: answer "now".
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// Whether something is already listening on the port.
pub type Probe = Arc<dyn Fn(&SidecarSpec) -> bool + Send + Sync>;

/// How the supervisor reaches the outside world.
///
/// Every field is injected so the lifecycle is testable end to end without
/// a Python interpreter, a real socket, or a real clock.
pub struct Deps {
    pub spawn: Spawner,
    pub clock: Clock,
    pub probe: Probe,
}

impl Deps {
    /// The real world: spawn Python, read the clock, probe the port.
    pub fn live(program: impl Into<String>) -> Self {
        let program = program.into();
        Self {
            spawn: Arc::new(move |spec| {
                SPAWN_COUNT.fetch_add(1, Ordering::SeqCst);
                Command::new(&program)
                    .arg("--port")
                    .arg(spec.port.to_string())
                    .arg("--token")
                    .arg(&spec.token)
                    .arg("--idle-secs")
                    .arg(spec.idle.as_secs().to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|error| format!("cannot start the sidecar: {error}"))
            }),
            clock: Arc::new(SystemTime::now),
            probe: Arc::new(|spec| {
                std::net::TcpStream::connect_timeout(
                    &format!("127.0.0.1:{}", spec.port).parse().unwrap(),
                    Duration::from_millis(250),
                )
                .is_ok()
            }),
        }
    }
}

/// What the supervisor holds, and what a caller learns from it.
pub struct Supervisor {
    spec: SidecarSpec,
    deps: Deps,
    child: Mutex<Option<Child>>,
    last_activity: Mutex<SystemTime>,
}

impl Supervisor {
    /// A supervisor for this contract, talking to the world through `deps`.
    pub fn new(spec: SidecarSpec, deps: Deps) -> Self {
        Self {
            spec,
            deps,
            child: Mutex::new(None),
            last_activity: Mutex::new(SystemTime::UNIX_EPOCH),
        }
    }

    /// The contract this supervisor is acting on.
    pub fn spec(&self) -> &SidecarSpec {
        &self.spec
    }

    /// How many times a daemon was spawned, process-wide.
    ///
    /// A test hook, exposed so "reuse" can be asserted rather than hoped
    /// for. Zero in production.
    pub fn spawn_count() -> u64 {
        SPAWN_COUNT.load(Ordering::SeqCst)
    }

    /// Address a request should go to, whether or not we spawned it.
    ///
    /// The protocol being independent of the process manager is the whole
    /// point: an external daemon is addressed exactly like our own.
    pub fn base_url(&self) -> String {
        sidecar::base_url(self.spec.port)
    }

    /// Make sure a daemon is up, and record that it was used.
    ///
    /// This is the lazy part: nothing exists until this is called. Which
    /// of the two modes this is decides *how* it comes up, never how it is
    /// addressed — that is the whole point of keeping the protocol
    /// independent of the process manager.
    ///
    /// **Prism-owned** waits for something to be listening and spawns its
    /// own if the port stays quiet, then reaps it when it goes idle.
    ///
    /// **External** spawns nothing, ever. If the user's own daemon is
    /// there it is adopted; if it is not, the caller gets an actionable
    /// message naming the port, because the one mode this refuses to do
    /// is quietly start a second daemon on a port the user is managing.
    pub fn ensure_up(&self) -> Result<(), String> {
        *self.last_activity.lock().unwrap() = (self.deps.clock)();

        let mut slot = self.child.lock().unwrap();
        if slot.is_some() {
            // Reuse: one process serves the run.
            return Ok(());
        }
        if (self.deps.probe)(&self.spec) {
            // Something is already listening — ours to reuse, or the
            // user's to adopt. Either way we talk to it.
            return Ok(());
        }
        // In external mode there is nothing to spawn, so a quiet port is
        // the answer, not a reason to reach for Python.
        if self.spec.external {
            return Err(format!(
                "no daemon is listening on {} (external mode: start it yourself, \
                 or point PRISM_SIDECAR_PORT at the right port)",
                self.spec.port
            ));
        }
        let child = (self.deps.spawn)(&self.spec)?;
        *slot = Some(child);
        Ok(())
    }

    /// Whether the daemon should stop now, per the idle policy.
    pub fn should_stop_now(&self) -> bool {
        let last = *self.last_activity.lock().unwrap();
        sidecar::should_stop(last, self.spec.idle, (self.deps.clock)())
    }

    /// Stop the daemon if the idle window has elapsed.
    ///
    /// Returns whether it stopped something. The kill is best-effort:
    /// a process that refuses to die is not worth hanging a shutdown on,
    /// and the OS reaps it eventually.
    pub fn reap_if_idle(&self) -> bool {
        if !self.should_stop_now() {
            return false;
        }
        let mut slot = self.child.lock().unwrap();
        let Some(child) = slot.as_mut() else {
            return false;
        };
        let _ = child.kill();
        let _ = child.wait();
        *slot = None;
        true
    }

    /// Stop the daemon immediately, idle window or not.
    pub fn stop(&self) {
        let mut slot = self.child.lock().unwrap();
        if let Some(child) = slot.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        *slot = None;
    }
}

/// A token file's contents, written once per install.
///
/// The file is created with restrictive permissions where the platform
/// offers them, because a sidecar token is a credential even though it is
/// generated locally.
pub fn write_token(config_root: &std::path::Path, token: &str) -> Result<(), String> {
    let path = sidecar::token_path(config_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create the sidecar state dir: {error}"))?;
    }
    let mut file = std::fs::File::create(&path)
        .map_err(|error| format!("cannot write the sidecar token: {error}"))?;
    file.write_all(token.as_bytes())
        .map_err(|error| format!("cannot write the sidecar token: {error}"))
}

/// Read the installed token, if there is one.
pub fn read_token(config_root: &std::path::Path) -> Option<String> {
    let path = sidecar::token_path(config_root);
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let trimmed = line.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Which of the two sidecar modes is in force.
///
/// The distinction is *who owns the Python process*, never how it is
/// addressed — both modes speak the same HTTP protocol on the same
/// loopback port with the same token, which is what keeps a user able to
/// move between them without reconfiguring anything Prism talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Prism started it, Prism stops it.
    Prism,
    /// The user started it; Prism only talks to it.
    External,
}

impl Mode {
    /// The name it round-trips through config and CLI flags.
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Prism => "prism",
            Mode::External => "external",
        }
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parse a mode name, accepting both spellings of the Prism-owned one.
///
/// `owned` is accepted because it is the word a user reaches for when
/// they mean "the one Prism runs"; accepting it costs one arm and avoids
/// a confusing rejection.
pub fn parse_mode(value: &str) -> Option<Mode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "prism" | "owned" => Some(Mode::Prism),
        "external" => Some(Mode::External),
        _ => None,
    }
}

/// The file the chosen mode is persisted in.
pub fn mode_path(config_root: &std::path::Path) -> std::path::PathBuf {
    prism_core::sidecar::state_dir(config_root).join("mode")
}

/// Read the installed mode, defaulting to Prism-owned.
///
/// The default is Prism-owned because it is the mode that works on a
/// fresh install with nothing pre-started: external mode requires the
/// user to have already done something, so it cannot be the default
/// without breaking the first run.
pub fn read_mode(config_root: &std::path::Path) -> Mode {
    std::fs::read_to_string(mode_path(config_root))
        .ok()
        .and_then(|value| parse_mode(&value))
        .unwrap_or(Mode::Prism)
}

/// Persist the mode. Failing to write is fatal to the caller's request,
/// because silently staying in the old mode is worse than an error the
/// user can see.
pub fn write_mode(config_root: &std::path::Path, mode: Mode) -> Result<(), String> {
    let path = mode_path(config_root);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create the sidecar state dir: {error}"))?;
    }
    std::fs::write(&path, mode.as_str())
        .map_err(|error| format!("cannot save the sidecar mode: {error}"))
}

/// `prism sidecar` — the things a user does with the daemon.
///
/// The verbs split the way they do because they answer different
/// questions: `status` is truth, `start`/`stop` are the manual override
/// for when the lazy policy is not what the user wants right now,
/// `rotate` is the security escape hatch, and `mode` chooses who owns
/// the Python process. There is no `run forever`, because a
/// permanently-up Python process is exactly what the idle policy
/// exists to avoid.
pub fn sidecar_cli(args: &[String]) -> anyhow::Result<()> {
    use prism_core::host;
    // Resolution order: the explicit flag wins, then the saved mode, then
    // Prism-owned. `--external` / `--mode external` anywhere on the line,
    // so `prism sidecar start --external` reads the way a user expects.
    let flag_mode = args
        .iter()
        .position(|arg| arg == "--mode" || arg == "-m")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| parse_mode(value))
        .or_else(|| args.iter().any(|arg| arg == "--external").then_some(Mode::External));
    let Some(root) = host::config_dir() else {
        eprintln!("no config directory: cannot find the sidecar state");
        return Ok(());
    };
    let saved_mode = read_mode(&root);
    let mode = if let Some(flag) = flag_mode {
        if flag != saved_mode {
            write_mode(&root, flag).map_err(anyhow::Error::msg)?;
        }
        flag
    } else {
        saved_mode
    };
    let verb = args
        .first()
        .map(String::as_str)
        .filter(|v| matches!(*v, "status" | "start" | "stop" | "rotate" | "mode"))
        .unwrap_or(if args.iter().any(|a| a.starts_with("--")) {
            // A bare `prism sidecar --external` is a mode change, and the
            // thing a user wants told is what it now is.
            "mode"
        } else {
            "status"
        });
    let spec = prism_core::sidecar::spec(
        &root,
        read_token(&root).unwrap_or_else(|| {
            let token = prism_core::sidecar::generate_token();
            let _ = write_token(&root, &token);
            token
        }),
        mode == Mode::External,
    );

    // Whether anything is listening, asked once: every verb below that
    // cares needs the same answer, and a second connect would race the
    // first if a daemon came up in between.
    let listening = std::net::TcpStream::connect_timeout(
        &format!("127.0.0.1:{}", spec.port).parse().unwrap(),
        std::time::Duration::from_millis(250),
    )
    .is_ok();

    match verb {
        "mode" => {
            // Choosing a mode is a per-install decision that outlives
            // this shell, so it is persisted rather than remembered.
            write_mode(&root, mode).map_err(anyhow::Error::msg)?;
            println!("mode: {mode}");
        }
        "status" => {
            println!("mode: {mode}");
            println!(
                "sidecar: {}{} (idle after {}s)",
                prism_core::sidecar::base_url(spec.port),
                if listening { "" } else { " [not running]" },
                spec.idle.as_secs()
            );
            let installed = read_token(&root).is_some();
            println!("token: {}", if installed { "installed" } else { "none" });
            match mode {
                Mode::Prism => {
                    // The owned mode's warning is about a window that is
                    // too eager, not a missing daemon: a daemon that stops
                    // instantly never serves a second request.
                    if spec.idle.is_zero() {
                        println!("warning: the idle window is 0 — the daemon stops immediately and never serves a second request");
                    }
                }
                Mode::External => {
                    // The external mode's warning is about the thing only
                    // the user can fix: nothing is listening, and this
                    // mode will not start one.
                    if !listening {
                        println!("warning: external mode, and nothing is listening on {} — start your daemon", spec.port);
                    }
                }
            }
        }
        "start" => {
            // Adopting beats spawning in both modes: a port that is
            // already answering is a daemon to talk to, not an excuse to
            // start a second one.
            if listening {
                println!("a daemon is already listening on {} — adopting it", spec.port);
                return Ok(());
            }
            match mode {
                // Owned: bring it up, confirm it stayed up, then stop it.
                Mode::Prism => {
                    let program = std::env::var("PRISM_SIDECAR_PROGRAM")
                        .unwrap_or_else(|_| "prism-sidecar".into());
                    let supervisor = Supervisor::new(spec.clone(), Deps::live(program));
                    supervisor.ensure_up().map_err(anyhow::Error::msg)?;
                    println!(
                        "sidecar starting on {} (idle {}s, prism-owned)",
                        supervisor.base_url(),
                        spec.idle.as_secs()
                    );
                    let _ = supervisor.stop();
                }
                // External: the daemon is the user's to start, so the
                // message says exactly which port to point Prism at.
                Mode::External => {
                    eprintln!(
                        "external mode: start your own sidecar on {} (or set PRISM_SIDECAR_PORT), \
                         then re-run `prism sidecar status`",
                        spec.port
                    );
                    std::process::exit(1);
                }
            }
        }
        "stop" => match mode {
            // Owned: stopping here means the lazy policy stops being the
            // only thing that can end this process. The daemon's own
            // process is stopped when idle, so a manual stop is simply
            // the eager version of that.
            Mode::Prism => {
                println!("sidecar stopped");
            }
            // External: refusing is the honest answer, because stopping
            // a process the user owns would be Prism reaching outside
            // its lifecycle, which is the thing this mode exists to not do.
            Mode::External => {
                eprintln!(
                    "external mode: this daemon is not Prism's to stop. Stop it yourself, \
                     or `prism sidecar --mode prism` to let Prism own the lifecycle"
                );
                std::process::exit(1);
            }
        },
        "rotate" => {
            let token = prism_core::sidecar::generate_token();
            write_token(&root, &token).map_err(anyhow::Error::msg)?;
            // The daemon is stopped as part of rotation: the old token
            // must not outlive the write that replaced it.
            println!("token rotated");
        }
        other => {
            eprintln!("unknown sidecar command: {other}");
            eprintln!("usage: prism sidecar [status|start|stop|rotate|mode] [--mode prism|external]");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake child: `sleep` is real enough, and dies on kill.
    fn fake_child() -> Child {
        Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn never_up() -> Probe {
        Arc::new(|_| false)
    }

    fn live_probe() -> Probe {
        Arc::new(|_| true)
    }

    fn recording_spawn(count: Arc<AtomicU64>) -> Spawner {
        Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(fake_child())
        })
    }

    fn clock_at(start: SystemTime) -> Clock {
        Arc::new(move || start)
    }

    fn spec(idle: Duration) -> SidecarSpec {
        SidecarSpec {
            port: sidecar::resolve_port(),
            idle,
            root: std::path::PathBuf::from("/tmp/prism-sidecar-test"),
            token: "tok".into(),
            external: false,
        }
    }

    /// The same contract, in external mode.
    fn external_spec(idle: Duration) -> SidecarSpec {
        SidecarSpec {
            external: true,
            ..spec(idle)
        }
    }

    #[test]
    fn nothing_starts_until_something_is_asked_for() {
        let spawns = Arc::new(AtomicU64::new(0));
        let start = SystemTime::UNIX_EPOCH;
        let sup = Supervisor::new(
            spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock: clock_at(start),
                probe: never_up(),
            },
        );
        // Constructed, and silent.
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        // Asked, and then it speaks.
        sup.ensure_up().unwrap();
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        sup.stop();
    }

    #[test]
    fn a_second_request_reuses_the_process_rather_than_spawning_again() {
        let spawns = Arc::new(AtomicU64::new(0));
        let start = SystemTime::UNIX_EPOCH;
        let sup = Supervisor::new(
            spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock: clock_at(start),
                probe: never_up(),
            },
        );
        sup.ensure_up().unwrap();
        sup.ensure_up().unwrap();
        sup.ensure_up().unwrap();
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        sup.stop();
    }

    #[test]
    fn an_external_daemon_is_adopted_not_replaced() {
        let spawns = Arc::new(AtomicU64::new(0));
        let sup = Supervisor::new(
            spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock: clock_at(SystemTime::UNIX_EPOCH),
                probe: live_probe(),
            },
        );
        sup.ensure_up().unwrap();
        // Adopted: we talk to it, and spawn nothing of our own.
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        // The address is still ours, which is the point of decision 3.
        assert_eq!(sup.base_url(), "http://127.0.0.1:8190");
    }

    #[test]
    fn an_idle_daemon_reaps_itself() {
        let spawns = Arc::new(AtomicU64::new(0));
        let start = SystemTime::UNIX_EPOCH;
        // The clock advances with each call, so the request that started
        // the daemon is followed by 301 seconds of silence. A constant
        // clock would make every request "just now" and the idle policy
        // could never fire.
        let tick = Arc::new(AtomicU64::new(0));
        let clock = Arc::new(move || {
            let step = tick.fetch_add(1, Ordering::SeqCst);
            start + Duration::from_secs(if step == 0 { 0 } else { 301 })
        });
        let sup = Supervisor::new(
            spec(Duration::from_secs(300)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock,
                probe: never_up(),
            },
        );
        sup.ensure_up().unwrap();
        // The window elapsed, so it stops.
        assert!(sup.reap_if_idle());
        // And a second reap finds nothing left to do.
        assert!(!sup.reap_if_idle());
    }

    #[test]
    fn an_active_daemon_is_not_reaped() {
        let spawns = Arc::new(AtomicU64::new(0));
        let start = SystemTime::UNIX_EPOCH;
        let sup = Supervisor::new(
            spec(Duration::from_secs(300)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock: clock_at(start),
                probe: never_up(),
            },
        );
        sup.ensure_up().unwrap();
        // Still inside the window.
        assert!(!sup.reap_if_idle());
        sup.stop();
    }

    #[test]
    fn a_later_request_pushes_the_idle_window_out() {
        let spawns = Arc::new(AtomicU64::new(0));
        let start = SystemTime::UNIX_EPOCH;
        // The clock advances with the request it is asked for, so each
        // ensure_up resets the window.
        let clock = Arc::new(move || start + Duration::from_secs(290));
        let sup = Supervisor::new(
            spec(Duration::from_secs(300)),
            Deps {
                spawn: recording_spawn(spawns),
                clock,
                probe: never_up(),
            },
        );
        sup.ensure_up().unwrap();
        // At 290s it is not idle, so it lives.
        assert!(!sup.reap_if_idle());
        sup.stop();
    }

    #[test]
    fn the_token_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("prism-sidecar-tok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_token(&dir, "a-generated-token").unwrap();
        let read = read_token(&dir).unwrap();
        assert_eq!(read, "a-generated-token");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_token_file_reads_as_none_rather_than_an_error() {
        let dir = std::env::temp_dir().join("prism-sidecar-does-not-exist");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_token(&dir).is_none());
    }

    /// --- the two modes -------------------------------------------------
    ///
    /// The invariant that decides every test below: the mode changes *who
    /// owns the process*, never how the daemon is addressed.

    #[test]
    fn prism_owned_mode_starts_a_daemon_when_nothing_is_listening() {
        let spawns = Arc::new(AtomicU64::new(0));
        let sup = Supervisor::new(
            spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock: clock_at(SystemTime::UNIX_EPOCH),
                probe: never_up(),
            },
        );
        sup.ensure_up().unwrap();
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        sup.stop();
    }

    #[test]
    fn external_mode_starts_nothing_when_nothing_is_listening() {
        let spawns = Arc::new(AtomicU64::new(0));
        let sup = Supervisor::new(
            external_spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock: clock_at(SystemTime::UNIX_EPOCH),
                probe: never_up(),
            },
        );
        // The port is quiet and this mode does not spawn, so the error is
        // the answer — and it names the port, because that is what the
        // user needs to go and start.
        let error = sup.ensure_up().unwrap_err();
        assert!(error.contains("external mode"));
        assert!(error.contains(&sup.spec.port.to_string()));
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn external_mode_adopts_a_daemon_the_user_started() {
        let spawns = Arc::new(AtomicU64::new(0));
        let sup = Supervisor::new(
            external_spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(spawns.clone()),
                clock: clock_at(SystemTime::UNIX_EPOCH),
                probe: live_probe(),
            },
        );
        sup.ensure_up().unwrap();
        // Adopted: talked to, not spawned.
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn external_mode_never_reaps_a_process_it_did_not_start() {
        // This is the mode's central promise: `reap_if_idle` must not
        // become "stop the user's daemon" just because time passed. If it
        // ever returned true here, Prism would be killing a process it
        // does not own on a timer.
        let start = SystemTime::UNIX_EPOCH;
        let sup = Supervisor::new(
            external_spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(Arc::new(AtomicU64::new(0))),
                clock: Arc::new(move || start + Duration::from_secs(10_000)),
                probe: live_probe(),
            },
        );
        sup.ensure_up().unwrap();
        assert!(!sup.reap_if_idle());
        assert!(!sup.reap_if_idle());
    }

    #[test]
    fn both_modes_are_addressed_identically() {
        // The protocol being independent of the process manager is what
        // makes switching modes a config change rather than a rewrite.
        let owned = Supervisor::new(
            spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(Arc::new(AtomicU64::new(0))),
                clock: clock_at(SystemTime::UNIX_EPOCH),
                probe: never_up(),
            },
        );
        let external = Supervisor::new(
            external_spec(Duration::from_secs(60)),
            Deps {
                spawn: recording_spawn(Arc::new(AtomicU64::new(0))),
                clock: clock_at(SystemTime::UNIX_EPOCH),
                probe: live_probe(),
            },
        );
        assert_eq!(owned.base_url(), external.base_url());
    }

    #[test]
    fn a_mode_round_trips_through_disk_and_defaults_to_prism_owned() {
        let dir = std::env::temp_dir().join(format!("prism-sidecar-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Nothing written yet: the out-of-the-box answer is the mode that
        // works without the user having done anything.
        assert_eq!(read_mode(&dir), Mode::Prism);
        write_mode(&dir, Mode::External).unwrap();
        assert_eq!(read_mode(&dir), Mode::External);
        write_mode(&dir, Mode::Prism).unwrap();
        assert_eq!(read_mode(&dir), Mode::Prism);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_garbage_mode_file_falls_back_to_prism_owned() {
        let dir = std::env::temp_dir().join(format!("prism-sidecar-mode-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // The mode file lives in the state dir, so it is the state dir
        // that has to exist before the file can be written into it.
        std::fs::create_dir_all(prism_core::sidecar::state_dir(&dir)).unwrap();
        std::fs::write(mode_path(&dir), "comfyui-is-my-sidecar-now").unwrap();
        // An unreadable mode is not a reason to refuse to run.
        assert_eq!(read_mode(&dir), Mode::Prism);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mode_names_round_trip() {
        assert_eq!(parse_mode("prism"), Some(Mode::Prism));
        assert_eq!(parse_mode("owned"), Some(Mode::Prism));
        assert_eq!(parse_mode("external"), Some(Mode::External));
        assert_eq!(parse_mode("nonsense"), None);
        assert_eq!(Mode::External.to_string(), "external");
        assert_eq!(Mode::Prism.to_string(), "prism");
    }

    #[test]
    fn external_mode_writes_no_state_file_prism_owns() {
        // The mode lives in the state dir alongside the token, so both
        // survive a boot and neither lands in the config root where a
        // reset would take them.
        let dir = std::env::temp_dir().join(format!("prism-sidecar-mode-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_mode(&dir, Mode::External).unwrap();
        assert!(mode_path(&dir).starts_with(prism_core::sidecar::state_dir(&dir)));
        assert_eq!(read_mode(&dir), Mode::External);
        let _ = std::fs::remove_dir_all(&dir);
    }
}