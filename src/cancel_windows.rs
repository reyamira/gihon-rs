//! Cancellation of running producers on Windows. Each producer runs in its own
//! job object, so that cancellation reaches its descendants, and leads its own
//! console process group: CTRL_BREAK first, then termination of the job for
//! whatever outlives the grace period.

use std::collections::BTreeMap;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use std::{ptr, thread};

use anyhow::{Context, Result, anyhow, ensure};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_FILES, FALSE, HANDLE, INVALID_HANDLE_VALUE, TRUE,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    GenerateConsoleCtrlEvent, SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED, GetProcessIdOfThread, OpenThread, ResumeThread,
    THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
};
use windows_sys::core::BOOL;

/// How long cancelled producers may take to exit after CTRL_BREAK.
const GRACE: Duration = Duration::from_secs(15);
/// Gives a Gihon that a producer runs a shorter grace, so that it terminates its
/// own jobs before the outer Gihon terminates it.
const GRACE_ENV: &str = "GIHON_GRACE_MS";
const NESTED_MARGIN: Duration = Duration::from_secs(1);
/// How often a draining job is counted again.
const RECHECK: Duration = Duration::from_millis(50);
/// How long terminated processes may take to disappear.
const TERMINATION: Duration = Duration::from_secs(5);

/// Cancels the producers of the builds it is passed to. Cancellation is permanent.
///
/// Running producers receive CTRL_BREAK, and their job is terminated if it
/// outlives a grace period of 15 seconds, or at once if this process has no
/// console to send the event through. Nothing a producer starts outlives it:
/// whatever still runs when it finishes is terminated, as are running producers
/// if this process dies.
#[derive(Debug, Default)]
pub struct Cancellation {
    shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    /// Notified whenever a job is released.
    released: Condvar,
    /// Set only in a nested Gihon.
    grace: Option<Duration>,
}

#[derive(Debug, Default)]
struct State {
    cancelled: Option<Instant>,
    /// Whether a console event has arrived, after `for_signals`.
    signalled: bool,
    /// Jobs of running producers by process group ID. The `Child` that `status`
    /// holds keeps its ID from being reused while anyone may signal the group.
    jobs: BTreeMap<u32, Arc<Job>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn grace(&self) -> Duration {
        self.grace.unwrap_or(GRACE)
    }

    fn cancel(self: &Arc<Self>) {
        let grace = self.grace();
        let mut state = self.lock();
        if state.cancelled.is_some() {
            return;
        }
        for (&group, job) in &state.jobs {
            job.interrupt(group);
        }
        // Taken after signalling, so that no job gets less than the grace.
        state.cancelled = Some(Instant::now());
        if state.jobs.is_empty() {
            return;
        }
        // Terminate what is left after the grace, including leaders that ignore
        // CTRL_BREAK. The thread ends early once every job is released.
        let shared = Arc::clone(self);
        let escalation = thread::Builder::new().spawn(move || {
            let (state, _) = shared
                .released
                .wait_timeout_while(shared.lock(), grace, |state| !state.jobs.is_empty())
                .unwrap();
            state.terminate();
        });
        if escalation.is_err() {
            state.terminate();
        }
    }
}

impl State {
    fn terminate(&self) {
        for job in self.jobs.values() {
            job.terminate();
        }
    }
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    /// For command line programs: cancel on Ctrl+C or Ctrl+Break, and when the
    /// console closes or the system logs off or shuts down.
    ///
    /// Further events are ignored while producers shut down. Once none is left,
    /// the next event has its default action. Windows ends this process a few
    /// seconds after a close, logoff or shutdown, and its producers with it.
    ///
    /// Console handlers belong to the whole process, so this succeeds only once.
    /// Libraries should use [`Cancellation::new`].
    pub fn for_signals() -> Result<Self> {
        let grace = std::env::var(GRACE_ENV)
            .ok()
            .and_then(|millis| millis.parse().ok())
            .map(|millis| Duration::from_millis(millis).min(GRACE));
        let shared = Arc::new(Shared {
            grace,
            ..Default::default()
        });
        SIGNALLED
            .set(Arc::clone(&shared))
            .map_err(|_| anyhow!("signal handlers are already installed"))?;
        // SAFETY: the handler is a static function that may run on any thread.
        check(unsafe { SetConsoleCtrlHandler(Some(on_console_event), TRUE) })
            .context("installing the console handler")?;
        Ok(Self { shared })
    }

    /// Refuse new producers and terminate running ones, without waiting for them.
    pub fn cancel(&self) {
        self.shared.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.lock().cancelled.is_some()
    }

    /// [`Command::status`] for a producer, in its own job and process group.
    ///
    /// A producer that is refused, or still running when cancellation arrives, is
    /// an error whatever its exit status.
    pub(crate) fn status(&self, command: &mut Command) -> Result<ExitStatus> {
        let grace = self.shared.grace();
        let nested = grace.saturating_sub(NESTED_MARGIN).as_millis();
        // Suspended until it is in its job, so that no descendant can escape it.
        command
            .env(GRACE_ENV, nested.to_string())
            .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
        let job = Arc::new(Job::new().context("creating the producer's job")?);

        // Spawned under the lock: `cancel` either prevents this job or signals it.
        let mut state = self.shared.lock();
        ensure!(state.cancelled.is_none(), "cancelled");
        let mut child = command.spawn().context("starting producer")?;
        if let Err(error) = job.adopt(&child) {
            // Never run a producer outside its job.
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("containing producer");
        }
        let group = child.id();
        state.jobs.insert(group, Arc::clone(&job));
        drop(state);

        let exited = child.wait();
        let cancelled = self.shared.lock().cancelled;
        if let Some(since) = cancelled {
            // The leader may be gone while its descendants still shut down.
            job.wait_empty(since + grace);
        }
        let finished = job.finish();
        let cancelled = {
            let mut state = self.shared.lock();
            state.jobs.remove(&group);
            state.cancelled
        };
        self.shared.released.notify_all();

        let status = exited?;
        ensure!(cancelled.is_none(), "cancelled");
        finished.context("waiting for producer descendants")?;
        Ok(status)
    }
}

/// The job object of one producer. Dropping it terminates what runs in it.
#[derive(Debug)]
struct Job(OwnedHandle);

impl Job {
    /// Closing the job, also when this process dies, terminates its processes,
    /// and none of them can break away.
    fn new() -> io::Result<Self> {
        // SAFETY: null means default security attributes and no name. The
        // function returns a new handle or null.
        let job = Self(unsafe { owned(CreateJobObjectW(ptr::null(), ptr::null())) }?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the pointer and length describe `limits`.
        check(unsafe {
            SetInformationJobObject(
                job.handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                size_of_val(&limits) as u32,
            )
        })?;
        Ok(job)
    }

    fn handle(&self) -> HANDLE {
        self.0.as_raw_handle()
    }

    /// Take in the suspended `child`, then let it run.
    fn adopt(&self, child: &Child) -> io::Result<()> {
        // SAFETY: both handles are open.
        check(unsafe { AssignProcessToJobObject(self.handle(), child.as_raw_handle()) })?;
        resume(child.id())
    }

    /// The number of processes that still run.
    fn active(&self) -> io::Result<u32> {
        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the pointer and length describe `accounting`, and the returned
        // length is not requested.
        check(unsafe {
            QueryInformationJobObject(
                self.handle(),
                JobObjectBasicAccountingInformation,
                ptr::from_mut(&mut accounting).cast(),
                size_of_val(&accounting) as u32,
                ptr::null_mut(),
            )
        })?;
        Ok(accounting.ActiveProcesses)
    }

    /// Ask the console process group `group` to stop. Without a console to ask
    /// through, terminate the job at once.
    fn interrupt(&self, group: u32) {
        // An event for a group without members can reach every process on the
        // console (microsoft/terminal#335).
        if matches!(self.active(), Ok(0)) {
            return;
        }
        // SAFETY: the function takes two integers.
        if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, group) } == FALSE {
            self.terminate();
        }
    }

    /// A failure means that nothing is left to terminate.
    fn terminate(&self) {
        // SAFETY: the handle is open.
        unsafe { TerminateJobObject(self.handle(), 1) };
    }

    /// Terminate what a producer whose leader has exited left running.
    fn finish(&self) -> io::Result<()> {
        self.terminate();
        // Termination completes asynchronously. Wait, so that no leftover can
        // still write outputs or hold files of the scratch directory open.
        self.wait_empty(Instant::now() + TERMINATION);
        if self.active()? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "producer job still has active processes",
            ));
        }
        Ok(())
    }

    /// Job notifications are not guaranteed to arrive, so the processes are
    /// counted repeatedly, only until the job is empty and never past `deadline`.
    fn wait_empty(&self, deadline: Instant) {
        // An unknown count waits out the deadline rather than ending early.
        while Instant::now() < deadline && !matches!(self.active(), Ok(0)) {
            thread::sleep(RECHECK);
        }
    }
}

fn check(result: BOOL) -> io::Result<()> {
    if result == FALSE {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// # Safety
///
/// `handle` is a failure value, or a new handle that nothing else owns.
unsafe fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller transfers ownership.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// Resume the suspended `process`. std keeps no handle to its only thread, so it
/// is looked up among the threads of the system. The caller holds the process
/// open, so no other process can have its ID. Anything unexpected is an error.
fn resume(process: u32) -> io::Result<()> {
    // SAFETY: the function takes two integers and returns a new handle.
    let snapshot = unsafe { owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)) }?;
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut found = None;
    // SAFETY: the snapshot is open, and `entry` states its size.
    let mut listed = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while listed != FALSE {
        if entry.th32OwnerProcessID == process && found.replace(entry.th32ThreadID).is_some() {
            return Err(io::Error::other(
                "the suspended producer has several threads",
            ));
        }
        // SAFETY: as for `Thread32First`.
        listed = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    // Any other failure may have hidden a thread.
    let end = io::Error::last_os_error();
    if end.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(end);
    }
    let id = found.ok_or_else(|| io::Error::other("the suspended producer has no thread"))?;
    let access = THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION;
    // SAFETY: the function takes integers and returns a new handle.
    let thread = unsafe { owned(OpenThread(access, FALSE, id)) }?;
    // The ID may have passed to another thread since the snapshot.
    // SAFETY: the handle is open.
    if unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } != process {
        return Err(io::Error::other("the producer's thread is gone"));
    }
    // SAFETY: the handle is open. The result is the previous suspend count.
    match unsafe { ResumeThread(thread.as_raw_handle()) } {
        1 => Ok(()),
        u32::MAX => Err(io::Error::last_os_error()),
        count => Err(io::Error::other(format!(
            "the producer's thread had suspend count {count}"
        ))),
    }
}

/// The state of the owner made by `for_signals`.
static SIGNALLED: OnceLock<Arc<Shared>> = OnceLock::new();

/// Windows runs this on a new thread for each event, so it may lock and block.
unsafe extern "system" fn on_console_event(event: u32) -> BOOL {
    let Some(shared) = SIGNALLED.get() else {
        return FALSE;
    };
    {
        let mut state = shared.lock();
        if state.signalled && state.jobs.is_empty() {
            return FALSE;
        }
        state.signalled = true;
    }
    shared.cancel();
    if matches!(
        event,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        // Returning would end the process at once. Stay while the build winds
        // down: Windows ends the process after a few seconds regardless, and the
        // jobs then end every producer.
        loop {
            thread::park();
        }
    }
    TRUE
}
