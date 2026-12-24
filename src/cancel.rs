//! Cancellation of running producers. Each producer leads its own process group,
//! so that cancellation reaches its descendants: SIGTERM first, then SIGKILL for
//! whatever outlives the grace period.

use std::collections::BTreeSet;
use std::io::{self, Read};
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use std::{mem, thread};

use anyhow::{Context, Result, ensure};
use libc::{c_int, pid_t};

/// How long cancelled producers may take to exit after SIGTERM.
const GRACE: Duration = Duration::from_secs(15);
/// Gives a Gihon that a producer runs a shorter grace, so that it kills its own
/// process groups before the outer Gihon kills it.
const GRACE_ENV: &str = "GIHON_GRACE_MS";
const NESTED_MARGIN: Duration = Duration::from_secs(1);
/// How often a draining group is listed again.
const RECHECK: Duration = Duration::from_millis(50);

/// Cancels the producers of the builds it is passed to. Cancellation is permanent.
///
/// Running producers receive SIGTERM, and SIGKILL if their process group outlives
/// a grace period of 15 seconds. Processes that leave the group, such as daemons,
/// are not terminated.
#[derive(Debug, Default)]
pub struct Cancellation {
    shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    /// Notified whenever a process group is released.
    released: Condvar,
    /// Set only in a nested Gihon.
    grace: Option<Duration>,
}

#[derive(Debug, Default)]
struct State {
    cancelled: Option<Instant>,
    /// Process groups whose leader is not yet reaped, so their IDs are still ours.
    groups: BTreeSet<pid_t>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn grace(&self) -> Duration {
        self.grace.unwrap_or(GRACE)
    }
}

impl State {
    fn signal(&self, signal: c_int) {
        for &group in &self.groups {
            signal_group(group, signal);
        }
    }
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    /// For command line programs: cancel on SIGHUP, SIGINT or SIGTERM.
    ///
    /// Further signals are ignored while producers shut down. Once none is left,
    /// the next signal has its default action.
    ///
    /// Signal handlers belong to the whole process, so this succeeds only once.
    /// Libraries should use [`Cancellation::new`].
    pub fn for_signals() -> Result<Self> {
        static INSTALLED: AtomicBool = AtomicBool::new(false);
        ensure!(
            !INSTALLED.swap(true, Ordering::AcqRel),
            "signal handlers are already installed"
        );
        let grace = std::env::var(GRACE_ENV)
            .ok()
            .and_then(|millis| millis.parse().ok())
            .map(|millis| Duration::from_millis(millis).min(GRACE));
        let shared = Arc::new(Shared {
            grace,
            ..Default::default()
        });
        let watched = Self {
            shared: Arc::clone(&shared),
        };

        let (mut woken, wake_end) = UnixStream::pair()?;
        WAKE.store(wake_end.into_raw_fd(), Ordering::Release);
        let signals = [libc::SIGHUP, libc::SIGINT, libc::SIGTERM];
        for &signal in &signals {
            set_handler(signal, wake as *const () as libc::sighandler_t)?;
        }
        thread::Builder::new()
            .name("gihon-signals".to_owned())
            .spawn(move || {
                if woken.read_exact(&mut [0]).is_err() {
                    return;
                }
                watched.cancel();
                let shared = &watched.shared;
                drop(
                    shared
                        .released
                        .wait_while(shared.lock(), |state| !state.groups.is_empty()),
                );
                for signal in signals {
                    let _ = set_handler(signal, libc::SIG_DFL);
                }
            })?;
        Ok(Self { shared })
    }

    /// Refuse new producers and terminate running ones, without waiting for them.
    pub fn cancel(&self) {
        let grace = self.shared.grace();
        let mut state = self.shared.lock();
        if state.cancelled.is_some() {
            return;
        }
        state.signal(libc::SIGTERM);
        // A stopped process cannot act on SIGTERM until it continues.
        state.signal(libc::SIGCONT);
        // Taken after signalling, so that no group gets less than the grace.
        state.cancelled = Some(Instant::now());
        if state.groups.is_empty() {
            return;
        }
        // Kill what is left after the grace, including leaders that ignore
        // SIGTERM. The thread ends early once every group is released.
        let shared = Arc::clone(&self.shared);
        let escalation = thread::Builder::new().spawn(move || {
            let (state, _) = shared
                .released
                .wait_timeout_while(shared.lock(), grace, |state| !state.groups.is_empty())
                .unwrap();
            state.signal(libc::SIGKILL);
        });
        if escalation.is_err() {
            state.signal(libc::SIGKILL);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.lock().cancelled.is_some()
    }

    /// [`Command::status`] for a producer, in its own process group.
    ///
    /// A producer that is refused, or still running when cancellation arrives, is
    /// an error whatever its exit status.
    pub(crate) fn status(&self, command: &mut Command) -> Result<ExitStatus> {
        let grace = self.shared.grace();
        let nested = grace.saturating_sub(NESTED_MARGIN).as_millis();
        command.env(GRACE_ENV, nested.to_string()).process_group(0);

        // Spawned under the lock: `cancel` either prevents this group or signals it.
        let mut state = self.shared.lock();
        ensure!(state.cancelled.is_none(), "cancelled");
        let mut child = command.spawn().context("starting producer")?;
        let group = child.id() as pid_t;
        state.groups.insert(group);
        drop(state);

        // Observe the exit without reaping: an unreaped leader keeps the group ID
        // from being reused while anyone may still signal the group.
        let exited = wait_unreaped(group);
        let mut state = self.shared.lock();
        let cancelled = state.cancelled;
        if let Some(since) = cancelled {
            drop(state);
            // The leader may be gone while its descendants still shut down.
            drain(group, since + grace);
            state = self.shared.lock();
        }
        state.groups.remove(&group);
        drop(state);
        self.shared.released.notify_all();

        let status = child.wait()?;
        exited?;
        ensure!(cancelled.is_none(), "cancelled");
        Ok(status)
    }
}

/// The caller must know that the leader of `group` is not reaped. A failure means
/// that nothing is left to signal.
fn signal_group(group: pid_t, signal: c_int) {
    // SAFETY: killpg takes two integers.
    unsafe { libc::killpg(group, signal) };
}

/// Block until the child `pid` exits, leaving it to be reaped.
fn wait_unreaped(pid: pid_t) -> io::Result<()> {
    loop {
        // SAFETY: an all-zero siginfo_t is valid, and waitid only writes to it.
        let result = unsafe {
            let mut info: libc::siginfo_t = mem::zeroed();
            let options = libc::WEXITED | libc::WNOWAIT;
            libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options)
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Give a cancelled group whose leader has exited until `deadline`, then kill
/// what is left. No event reports that a group has emptied, so it is listed
/// repeatedly, only while cancelling and never past the deadline.
fn drain(group: pid_t, deadline: Instant) {
    // The second listing catches a member that forked and exited during the first.
    while Instant::now() < deadline && (is_running(group) || is_running(group)) {
        thread::sleep(RECHECK);
    }
    signal_group(group, libc::SIGKILL);
}

/// Whether a member of `group` still runs. Zombies do not count, including the
/// leader: a container without an init process may never reap orphans.
#[cfg(not(target_os = "macos"))]
fn is_running(group: pid_t) -> bool {
    // If procfs is unavailable, allow the full grace rather than killing early.
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return true;
    };
    processes.flatten().any(|process| {
        std::fs::read(process.path().join("stat")).is_ok_and(|stat| {
            // After the parenthesised command name: state, parent, group.
            let stat = String::from_utf8_lossy(&stat);
            let after_name = stat.rsplit(')').next().unwrap_or_default();
            let mut fields = after_name.split_ascii_whitespace();
            let state = fields.next();
            fields.nth(1).and_then(|field| field.parse().ok()) == Some(group)
                && !matches!(state, Some("Z" | "X"))
        })
    })
}

#[cfg(target_os = "macos")]
fn is_running(group: pid_t) -> bool {
    let mut members: [pid_t; 64] = [0; 64];
    let size = mem::size_of_val(&members) as c_int;
    // SAFETY: the kernel writes at most `size` bytes into `members`.
    let count = unsafe { libc::proc_listpgrppids(group, members.as_mut_ptr().cast(), size) };
    // Darwin lists zombies as group members. getpgid looks up live processes
    // only. Unknown or truncated membership must not shorten the grace period.
    if count < 0 || count as usize >= members.len() {
        return true;
    }
    members[..count as usize].iter().any(|&pid| {
        if pid == group {
            return false;
        }
        // SAFETY: getpgid takes a process ID and has no memory effects.
        let current = unsafe { libc::getpgid(pid) };
        current == group
            || (current == -1 && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
    })
}

/// Write end of the watcher's socket, until the first signal takes it.
static WAKE: AtomicI32 = AtomicI32::new(-1);

/// The signal handler. It only does async-signal-safe work: an atomic swap and a
/// write. The swap allows one byte into an empty socket, which can neither block
/// nor fail, so `errno` is untouched.
extern "C" fn wake(_: c_int) {
    let fd = WAKE.swap(-1, Ordering::AcqRel);
    if fd >= 0 {
        // SAFETY: the descriptor is never closed, and the buffer holds one byte.
        unsafe { libc::write(fd, [0u8].as_ptr().cast(), 1) };
    }
}

/// Set the action of `signal`, returning the previous one. Linux and macOS give
/// `signal` BSD semantics: the handler stays installed, and interrupted calls,
/// such as a wait for a store lock, resume.
fn set_handler(signal: c_int, handler: libc::sighandler_t) -> io::Result<libc::sighandler_t> {
    // SAFETY: `handler` is SIG_DFL, SIG_IGN or `wake`, which is signal safe.
    let previous = unsafe { libc::signal(signal, handler) };
    if previous == libc::SIG_ERR {
        Err(io::Error::last_os_error())
    } else {
        Ok(previous)
    }
}
