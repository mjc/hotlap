use std::sync::Mutex;

use crate::tools::{ResolvedTool, ResolverContext, SystemToolResolver, ToolSpec, tool_spec_named};

#[cfg(unix)]
mod cancellation;
#[cfg(unix)]
mod session;
#[cfg(all(unix, feature = "tokio-console"))]
pub(crate) use cancellation::TerminalForeground;
#[cfg(unix)]
pub use cancellation::{CancellationScope, CliWriter};
#[cfg(unix)]
pub use session::CommandSession;
#[cfg(not(unix))]
pub struct CliWriter(bool);

#[cfg(not(unix))]
impl CliWriter {
    /// Creates the stdout writer.
    ///
    /// # Errors
    /// This implementation never fails.
    pub fn stdout() -> std::io::Result<Self> {
        Ok(Self(false))
    }

    /// Creates the stderr writer.
    ///
    /// # Errors
    /// This implementation never fails.
    pub fn stderr() -> std::io::Result<Self> {
        Ok(Self(true))
    }
}

#[cfg(not(unix))]
impl std::io::Write for CliWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0 {
            std::io::stderr().write(bytes)
        } else {
            std::io::stdout().write(bytes)
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.0 {
            std::io::stderr().flush()
        } else {
            std::io::stdout().flush()
        }
    }
}
#[cfg(not(unix))]
pub struct CancellationScope;

#[cfg(not(unix))]
impl CancellationScope {
    /// Starts a cancellation scope (Unix signals are unavailable here).
    ///
    /// # Errors
    /// This implementation never fails.
    pub fn enter() -> std::io::Result<Self> {
        Ok(Self)
    }

    #[must_use]
    pub fn exit_code(&self) -> Option<u8> {
        None
    }
}
#[cfg(unix)]
use signal_hook::consts::{SIGINT, SIGTERM};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CommandPurpose {
    #[default]
    Preparation,
    Recording,
    Finalization,
}

impl CommandPurpose {
    fn permits_finalization(self) -> bool {
        match self {
            Self::Recording => false,
            Self::Preparation => FINALIZING.with(|depth| depth.get() != 0),
            Self::Finalization => true,
        }
    }
}

thread_local! {
    static FINALIZING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Allows explicitly scoped artifact postprocessing and its tool probes after
/// the first cancellation. Recording commands remain forbidden in this scope.
pub struct FinalizationScope(std::marker::PhantomData<std::rc::Rc<()>>);

impl FinalizationScope {
    #[must_use]
    pub fn enter() -> Self {
        FINALIZING.with(|depth| depth.set(depth.get() + 1));
        Self(std::marker::PhantomData)
    }
}

impl Drop for FinalizationScope {
    fn drop(&mut self) {
        FINALIZING.with(|depth| depth.set(depth.get() - 1));
    }
}

#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct InheritedFile {
    name: String,
    file: std::sync::Arc<std::fs::File>,
}

#[cfg(unix)]
impl PartialEq for InheritedFile {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && std::sync::Arc::ptr_eq(&self.file, &other.file)
    }
}

#[cfg(unix)]
impl Eq for InheritedFile {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    #[cfg(unix)]
    pub inherited_files: Vec<InheritedFile>,
    pub stdin: Option<Vec<u8>>,
    pub interactive: bool,
    pub capture_output: bool,
    pub inherit_stderr: bool,
    pub purpose: CommandPurpose,
}

impl CommandSpec {
    #[must_use]
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            #[cfg(unix)]
            inherited_files: Vec::new(),
            stdin: None,
            interactive: false,
            capture_output: false,
            inherit_stderr: false,
            purpose: CommandPurpose::Preparation,
        }
    }

    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    #[must_use]
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Passes an owned file to the child; the named environment variable holds
    /// its descriptor. Parent descriptors retain their close-on-exec flags.
    #[cfg(unix)]
    #[must_use]
    pub fn inherit_file(
        mut self,
        name: impl Into<String>,
        file: std::sync::Arc<std::fs::File>,
    ) -> Self {
        self.inherited_files.push(InheritedFile {
            name: name.into(),
            file,
        });
        self
    }

    #[must_use]
    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(bytes.into());
        self
    }

    #[must_use]
    pub fn interactive(mut self) -> Self {
        self.interactive = true;
        self
    }

    /// Captures stdout and stderr while retaining interactive stdin and signals.
    #[must_use]
    pub fn capture_output(mut self) -> Self {
        self.capture_output = true;
        self
    }

    #[must_use]
    pub fn inherit_stderr(mut self) -> Self {
        self.inherit_stderr = true;
        self
    }

    #[must_use]
    pub fn recording(mut self) -> Self {
        self.purpose = CommandPurpose::Recording;
        self
    }

    #[must_use]
    pub fn finalization(mut self) -> Self {
        self.purpose = CommandPurpose::Finalization;
        self
    }

    fn permits_finalization(&self) -> bool {
        self.purpose.permits_finalization()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandOutput {
    pub status_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    #[must_use]
    pub fn succeeded_or_interrupted(&self) -> bool {
        self.status_code == Some(0) || status_is_interrupt(self.status_code)
    }
}

pub trait CommandRunner {
    /// Runs a command and captures its exit status and output.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the command cannot be spawned or waited on.
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput>;

    /// Runs a command and invokes `on_stop` whenever the child stops on
    /// `SIGSTOP`, resuming it with `SIGCONT` afterwards so it exits with its
    /// own status.
    ///
    /// Default implementations run the command without stop notifications.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the command cannot be spawned, waited on, or
    /// when `on_stop` fails.
    fn run_with_stop_hook(
        &self,
        command: &CommandSpec,
        on_stop: &mut dyn FnMut(u32) -> std::io::Result<()>,
    ) -> std::io::Result<CommandOutput> {
        let _ = on_stop;
        self.run(command)
    }

    /// Starts an owned request/response child when supported by the runner.
    /// The command must not supply initial stdin or interactive terminal I/O.
    /// Custom runners can return `None` to retain whole-command execution.
    ///
    /// # Errors
    /// Returns an error if the child cannot be prepared or started.
    #[cfg(unix)]
    fn start_session(&self, _command: &CommandSpec) -> std::io::Result<Option<CommandSession>> {
        Ok(None)
    }

    /// First parent cancellation cause, independent of child exit status.
    fn cancellation_signal(&self) -> Option<i32> {
        cancellation_signal()
    }

    /// Resolves a known external tool to a concrete executable path.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when environment probing fails or the tool cannot
    /// be resolved.
    fn resolve_tool(&self, tool: &ToolSpec) -> std::io::Result<ResolvedTool> {
        Ok(ResolvedTool::bare(tool))
    }

    /// Reports whether [`Self::resolve_tool`] already probes the resolved binary.
    fn probes_on_resolve(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct RawProcessRunner;

impl CommandRunner for RawProcessRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        run_process(command)
    }
}

pub struct RealCommandRunner {
    resolver: Mutex<SystemToolResolver<RawProcessRunner>>,
}

impl Default for RealCommandRunner {
    fn default() -> Self {
        Self {
            resolver: Mutex::new(SystemToolResolver::new(
                RawProcessRunner,
                ResolverContext::from_env(std::env::consts::OS),
            )),
        }
    }
}

impl RealCommandRunner {
    fn resolved_command(&self, command: &CommandSpec) -> std::io::Result<CommandSpec> {
        let Some(tool) = tool_spec_named(&command.program) else {
            return Ok(command.clone());
        };
        let resolved = self.resolve_tool(&tool)?;
        let mut command = command.clone();
        let existing_args = std::mem::take(&mut command.args);
        command.program = resolved.launch_program;
        command.args = resolved.launch_args;
        command.args.extend(existing_args);
        Ok(command)
    }
}

impl CommandRunner for RealCommandRunner {
    fn run(&self, command: &CommandSpec) -> std::io::Result<CommandOutput> {
        #[cfg(unix)]
        let _scope = CancellationScope::enter()?;
        let _finalization =
            (command.purpose == CommandPurpose::Finalization).then(FinalizationScope::enter);
        check_cancellation(command)?;
        run_process(&self.resolved_command(command)?)
    }

    fn run_with_stop_hook(
        &self,
        command: &CommandSpec,
        on_stop: &mut dyn FnMut(u32) -> std::io::Result<()>,
    ) -> std::io::Result<CommandOutput> {
        #[cfg(unix)]
        {
            let _scope = CancellationScope::enter()?;
            let _finalization =
                (command.purpose == CommandPurpose::Finalization).then(FinalizationScope::enter);
            check_cancellation(command)?;
            run_process_with_stop(&self.resolved_command(command)?, Some(on_stop))
        }
        #[cfg(not(unix))]
        {
            let _ = on_stop;
            self.run(command)
        }
    }

    #[cfg(unix)]
    fn start_session(&self, command: &CommandSpec) -> std::io::Result<Option<CommandSession>> {
        let _scope = CancellationScope::enter()?;
        let _finalization =
            (command.purpose == CommandPurpose::Finalization).then(FinalizationScope::enter);
        check_cancellation(command)?;
        CommandSession::start(&self.resolved_command(command)?).map(Some)
    }

    fn resolve_tool(&self, tool: &ToolSpec) -> std::io::Result<ResolvedTool> {
        self.resolver
            .lock()
            .map_err(|_| std::io::Error::other("tool resolver lock poisoned"))?
            .resolve(tool)
    }

    fn probes_on_resolve(&self) -> bool {
        true
    }
}

#[must_use]
pub fn cancellation_signal() -> Option<i32> {
    #[cfg(unix)]
    return cancellation::signal();
    #[cfg(not(unix))]
    None
}

/// Reports whether more than one cancellation signal has been observed in the
/// active [`CancellationScope`].
#[cfg(unix)]
#[must_use]
pub fn cancellation_repeated() -> bool {
    cancellation::repeated()
}

thread_local! {
    static PEER_FAILURE: std::cell::RefCell<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// Bound child processes to a concurrent recorder without synthesizing a user signal.
pub(crate) fn with_peer_failure<T>(
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            PEER_FAILURE.set(self.0.take());
        }
    }
    let _reset = Reset(PEER_FAILURE.replace(Some(flag)));
    run()
}

fn check_peer_failure() -> std::io::Result<()> {
    if PEER_FAILURE.with_borrow(|flag| {
        flag.as_ref()
            .is_some_and(|x| x.load(std::sync::atomic::Ordering::Acquire))
    }) {
        return Err(std::io::Error::other(
            "task capture failed; cancelling OS recorder",
        ));
    }
    Ok(())
}

fn check_cancellation(command: &CommandSpec) -> std::io::Result<()> {
    check_peer_failure()?;
    #[cfg(unix)]
    let repeated = cancellation::repeated();
    #[cfg(not(unix))]
    let repeated = false;
    if cancellation_signal().is_some() && (!command.permits_finalization() || repeated) {
        Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "command cancelled before launch",
        ))
    } else {
        Ok(())
    }
}

fn spawn_process(command: &CommandSpec) -> std::io::Result<std::process::Child> {
    check_cancellation(command)?;
    if command.interactive && command.stdin.is_some() {
        return Err(std::io::Error::other(
            "interactive commands cannot also supply piped stdin",
        ));
    }
    let mut std_command = std::process::Command::new(&command.program);
    std_command.args(&command.args);
    // Nix shells often set DEVELOPER_DIR to an SDK-only store path. That
    // overrides the usable Xcode selected by xcode-select and makes Apple's
    // xctrace fail even though the host has Xcode installed.
    if std::path::Path::new(&command.program)
        .file_name()
        .is_some_and(|name| name == "xctrace")
    {
        std_command.env_remove("DEVELOPER_DIR");
    }
    if command.interactive {
        std_command.stdin(std::process::Stdio::inherit());
    }
    if command.interactive && !command.capture_output {
        std_command.stdout(std::process::Stdio::inherit());
        std_command.stderr(std::process::Stdio::inherit());
    } else {
        std_command.stdout(std::process::Stdio::piped());
        if command.inherit_stderr {
            std_command.stderr(std::process::Stdio::inherit());
        } else {
            std_command.stderr(std::process::Stdio::piped());
        }
    }
    for (key, value) in &command.env {
        std_command.env(key, value);
    }
    if !command.interactive && command.stdin.is_some() {
        std_command.stdin(std::process::Stdio::piped());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        std_command.process_group(0);
        let inherited_files = configure_inherited_files(&mut std_command, command)?;
        check_cancellation(command)?;
        let child = std_command.spawn()?;
        drop(inherited_files);
        Ok(child)
    }
    #[cfg(not(unix))]
    std_command.spawn()
}

fn run_process(command: &CommandSpec) -> std::io::Result<CommandOutput> {
    #[cfg(unix)]
    return run_process_with_stop(command, None);
    #[cfg(not(unix))]
    {
        let mut child = spawn_process(command)?;
        let output = if let Some(bytes) = &command.stdin {
            use std::io::Write;

            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| std::io::Error::other("failed to open child stdin"))?;
            std::thread::scope(|scope| {
                let writer = scope.spawn(move || match stdin.write_all(bytes) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                    Err(error) => Err(error),
                });
                let output = child.wait_with_output();
                writer
                    .join()
                    .map_err(|_| std::io::Error::other("child stdin writer panicked"))??;
                output
            })?
        } else if command.interactive && !command.capture_output {
            let status = child.wait()?;
            std::process::Output {
                status,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }
        } else {
            child.wait_with_output()?
        };
        Ok(CommandOutput {
            status_code: status_code(output.status),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

#[cfg(unix)]
fn run_process_with_stop(
    command: &CommandSpec,
    on_stop: Option<&mut dyn FnMut(u32) -> std::io::Result<()>>,
) -> std::io::Result<CommandOutput> {
    let scope = CancellationScope::enter()?;
    let child = spawn_process(command)?;
    run_owned_process(child, command, &scope, on_stop)
}

#[cfg(unix)]
fn configure_inherited_files(
    child: &mut std::process::Command,
    command: &CommandSpec,
) -> std::io::Result<Vec<std::os::fd::OwnedFd>> {
    use std::os::fd::{AsRawFd, BorrowedFd};
    use std::os::unix::process::CommandExt;

    let mut files = Vec::with_capacity(command.inherited_files.len());
    for inherited in &command.inherited_files {
        // Allocate before fork, above stdio and without choosing a fixed FD
        // that might collide with Rust's exec-error pipe. Parent FDs stay CLOEXEC.
        let file = rustix::io::fcntl_dupfd_cloexec(&inherited.file, 3)?;
        child.env(&inherited.name, file.as_raw_fd().to_string());
        files.push(file);
    }
    if !files.is_empty() {
        let descriptors = files.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>();
        let clear_cloexec = move || {
            for &fd in &descriptors {
                // SAFETY: `fd` is an open duplicated descriptor inherited across fork;
                // `fcntl_getfd` and `fcntl_setfd` are async-signal-safe and do not allocate.
                let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
                let flags = rustix::io::fcntl_getfd(borrowed)?;
                rustix::io::fcntl_setfd(borrowed, flags.difference(rustix::io::FdFlags::CLOEXEC))?;
            }
            Ok(())
        };
        // SAFETY: `clear_cloexec` performs no allocation or locking after fork;
        // it only iterates a pre-allocated slice and calls async-signal-safe `fcntl`.
        unsafe {
            child.pre_exec(clear_cloexec);
        }
    }
    Ok(files)
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SignalTarget {
    Group(rustix::process::Pid),
    Process(rustix::process::Pid),
}

#[cfg(unix)]
struct OwnedProcess {
    child: std::process::Child,
    group: rustix::process::Pid,
    reaped: bool,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChildState {
    Running,
    Stopped(i32),
    Exited,
}

#[cfg(unix)]
impl OwnedProcess {
    fn signal(&self, signal: rustix::process::Signal) {
        self.signal_with(signal, |target, signal| {
            let _ = match target {
                SignalTarget::Group(pgid) => rustix::process::kill_process_group(pgid, signal),
                SignalTarget::Process(pid) => rustix::process::kill_process(pid, signal),
            };
        });
    }

    fn signal_with(
        &self,
        signal: rustix::process::Signal,
        mut send: impl FnMut(SignalTarget, rustix::process::Signal),
    ) {
        // The unreaped child pins its PID and original group ID. Group delivery
        // already includes an in-group leader; a second send can run its handler
        // twice. Never signal the leader's destination group.
        send(SignalTarget::Group(self.group), signal);
        let leader_group = rustix::process::getpgid(Some(self.group)).ok();
        if leader_group != Some(self.group) || signal == rustix::process::Signal::KILL {
            // Always kill the pinned leader before waiting: it can change groups
            // between the group send and membership check. SIGKILL has no handler.
            send(SignalTarget::Process(self.group), signal);
        }
    }

    fn poll_state(&self, watch_stops: bool) -> std::io::Result<ChildState> {
        use rustix::process::{WaitId, WaitIdOptions, waitid};

        let options = if watch_stops {
            WaitIdOptions::EXITED
                | WaitIdOptions::STOPPED
                | WaitIdOptions::NOHANG
                | WaitIdOptions::NOWAIT
        } else {
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT
        };
        let status = match waitid(WaitId::Pid(self.group), options) {
            Ok(Some(status)) => status,
            Ok(None) | Err(rustix::io::Errno::INTR) => return Ok(ChildState::Running),
            Err(error) => return Err(error.into()),
        };
        if watch_stops && status.stopped() {
            // Consume only the stop notification so the same stop is not
            // delivered twice while leaving any subsequent exit unreaped.
            let Some(consumed) = rustix::io::retry_on_intr(|| {
                waitid(
                    WaitId::Pid(self.group),
                    WaitIdOptions::STOPPED | WaitIdOptions::NOHANG,
                )
            })?
            else {
                return Ok(ChildState::Running);
            };
            #[cfg(target_os = "macos")]
            let _ = wait_until_stopped_threads_settled(self.child.id());
            if let Some(signal) = consumed.stopping_signal() {
                return Ok(ChildState::Stopped(signal));
            }
            return Ok(ChildState::Running);
        }
        Ok(ChildState::Exited)
    }

    fn resume_leader(&self) {
        let _ = rustix::process::kill_process(self.group, rustix::process::Signal::CONT);
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopSettleOutcome {
    Settled,
    NotStoppedOrExited,
    TimedOut,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThreadSettlePoll {
    Settled,
    NotStoppedOrExited,
    Retry,
}

#[cfg(target_os = "macos")]
fn wait_until_stopped_threads_settled(pid: u32) -> StopSettleOutcome {
    wait_until_stopped_threads_settled_with_timeout(pid, std::time::Duration::from_millis(50))
}

#[cfg(target_os = "macos")]
fn wait_until_stopped_threads_settled_with_timeout(
    pid: u32,
    timeout: std::time::Duration,
) -> StopSettleOutcome {
    use std::time::{Duration, Instant};

    // On XNU, stop() marks p_stat = SSTOP and wakes the waiting parent before
    // task_suspend_internal() finishes suspending the child's threads. Sending
    // SIGCONT during that window transitions p_stat back to SRUN while
    // task_resume_internal() is still a no-op, leaving the task permanently
    // suspended when stop() finishes. Wait until XNU reports no runnable or
    // uninterruptible threads in the stopped child.
    let Ok(pid) = i32::try_from(pid) else {
        return StopSettleOutcome::NotStoppedOrExited;
    };
    let deadline = Instant::now() + timeout;
    let mut tids = Vec::new();
    loop {
        match poll_stopped_threads_settled(pid, &mut tids, deadline) {
            ThreadSettlePoll::Settled => return StopSettleOutcome::Settled,
            ThreadSettlePoll::NotStoppedOrExited => return StopSettleOutcome::NotStoppedOrExited,
            ThreadSettlePoll::Retry => {}
        }
        if Instant::now() >= deadline {
            return StopSettleOutcome::TimedOut;
        }
        std::thread::sleep(Duration::from_micros(100));
    }
}

#[cfg(target_os = "macos")]
fn poll_stopped_threads_settled(
    pid: i32,
    tids: &mut Vec<u64>,
    deadline: std::time::Instant,
) -> ThreadSettlePoll {
    const SSTOP: u32 = 4;

    let Ok(bsd_size) = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()) else {
        return ThreadSettlePoll::Retry;
    };
    let Ok(task_size) = i32::try_from(std::mem::size_of::<libc::proc_taskinfo>()) else {
        return ThreadSettlePoll::Retry;
    };

    let mut bsd = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // SAFETY: `bsd` is writable for `bsd_size` bytes and `pid` is an owned child.
    let bsd_bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            bsd.as_mut_ptr().cast(),
            bsd_size,
        )
    };
    if bsd_bytes <= 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            ThreadSettlePoll::NotStoppedOrExited
        } else {
            ThreadSettlePoll::Retry
        };
    }
    if bsd_bytes != bsd_size {
        return ThreadSettlePoll::Retry;
    }
    // SAFETY: `proc_pidinfo` returned `bsd_size` (exact `size_of::<libc::proc_bsdinfo>()`),
    // writing the entire struct into the zero-initialized buffer.
    let bsd = unsafe { bsd.assume_init() };
    if bsd.pbi_status != SSTOP {
        return ThreadSettlePoll::NotStoppedOrExited;
    }

    let mut task = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    // SAFETY: `task` is writable for `task_size` bytes and `pid` is an owned child.
    let task_bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            task.as_mut_ptr().cast(),
            task_size,
        )
    };
    if task_bytes <= 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            ThreadSettlePoll::NotStoppedOrExited
        } else {
            ThreadSettlePoll::Retry
        };
    }
    if task_bytes != task_size {
        return ThreadSettlePoll::Retry;
    }
    // SAFETY: `proc_pidinfo` returned `task_size` (exact `size_of::<libc::proc_taskinfo>()`),
    // writing the entire struct into the zero-initialized buffer.
    let task = unsafe { task.assume_init() };
    if task.pti_numrunning != 0 || task.pti_threadnum < 0 {
        return ThreadSettlePoll::Retry;
    }
    if task.pti_threadnum == 0 {
        return ThreadSettlePoll::Settled;
    }
    poll_thread_list_settled(pid, task.pti_threadnum, tids, deadline)
}

#[cfg(target_os = "macos")]
fn poll_thread_list_settled(
    pid: i32,
    thread_num: i32,
    tids: &mut Vec<u64>,
    deadline: std::time::Instant,
) -> ThreadSettlePoll {
    const PROC_PIDLISTTHREADS: libc::c_int = 6;
    const TH_STATE_RUNNING: i32 = 1;
    const TH_STATE_UNINTERRUPTIBLE: i32 = 4;

    let Ok(thread_size) = i32::try_from(std::mem::size_of::<libc::proc_threadinfo>()) else {
        return ThreadSettlePoll::Retry;
    };
    let Some(mut capacity) = usize::try_from(thread_num)
        .ok()
        .and_then(|count| count.checked_add(4))
    else {
        return ThreadSettlePoll::Retry;
    };
    let mut listed_count = None;
    while let Some(list_size) = capacity
        .checked_mul(std::mem::size_of::<u64>())
        .and_then(|bytes| i32::try_from(bytes).ok())
    {
        tids.resize(capacity, 0_u64);
        // SAFETY: `tids` is uniquely borrowed and writable for `list_size` bytes.
        let list_bytes = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDLISTTHREADS,
                0,
                tids.as_mut_ptr().cast(),
                list_size,
            )
        };
        if list_bytes <= 0 {
            return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                ThreadSettlePoll::NotStoppedOrExited
            } else {
                ThreadSettlePoll::Retry
            };
        }
        if list_bytes >= list_size {
            // Buffer filled; the returned list may be truncated. Grow and retry
            // within the overall deadline.
            if std::time::Instant::now() >= deadline {
                return ThreadSettlePoll::Retry;
            }
            let Some(next_capacity) = capacity.checked_mul(2) else {
                return ThreadSettlePoll::Retry;
            };
            capacity = next_capacity;
            continue;
        }
        if let Ok(bytes_usize) = usize::try_from(list_bytes) {
            listed_count = Some(bytes_usize / std::mem::size_of::<u64>());
        }
        break;
    }
    let Some(count) = listed_count else {
        return ThreadSettlePoll::Retry;
    };
    for &tid in &tids[..count] {
        let mut info = std::mem::MaybeUninit::<libc::proc_threadinfo>::zeroed();
        // SAFETY: `info` is writable for `thread_size` bytes and `pid` is an owned child.
        let bytes = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTHREADINFO,
                tid,
                info.as_mut_ptr().cast(),
                thread_size,
            )
        };
        if bytes != thread_size {
            // Short read, vanished thread, or transient error: recheck from top.
            return ThreadSettlePoll::Retry;
        }
        // SAFETY: `proc_pidinfo` returned `thread_size` (exact `size_of::<libc::proc_threadinfo>()`),
        // writing the entire struct into the zero-initialized buffer.
        let info = unsafe { info.assume_init() };
        if matches!(
            info.pth_run_state,
            TH_STATE_RUNNING | TH_STATE_UNINTERRUPTIBLE
        ) {
            return ThreadSettlePoll::Retry;
        }
    }
    ThreadSettlePoll::Settled
}

#[cfg(unix)]
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if !self.reaped {
            self.signal(rustix::process::Signal::KILL);
            let _ = self.child.wait();
        }
    }
}

#[cfg(unix)]
fn nonblocking(pipe: &impl std::os::fd::AsFd) -> std::io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(pipe)?;
    rustix::fs::fcntl_setfl(pipe, flags | rustix::fs::OFlags::NONBLOCK)?;
    Ok(())
}

#[cfg(unix)]
fn drain_pipe<P: std::io::Read>(pipe: &mut Option<P>, bytes: &mut Vec<u8>) -> std::io::Result<()> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(());
    };
    let mut buffer = [0; 8192];
    // Limit each turn so a continuously writing child cannot starve signals
    // or the other pipe.
    for _ in 0..8 {
        match reader.read(&mut buffer) {
            Ok(0) => {
                *pipe = None;
                break;
            }
            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(unix)]
struct ChildIo {
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    stdin: Option<std::process::ChildStdin>,
    output: CommandOutput,
}

#[cfg(unix)]
impl ChildIo {
    fn from_child(child: &mut std::process::Child) -> std::io::Result<Self> {
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();
        if let Some(pipe) = &stdout {
            nonblocking(pipe)?;
        }
        if let Some(pipe) = &stderr {
            nonblocking(pipe)?;
        }
        if let Some(pipe) = &stdin {
            nonblocking(pipe)?;
        }
        Ok(Self {
            stdout,
            stderr,
            stdin,
            output: CommandOutput {
                status_code: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        })
    }

    fn drain_outputs(&mut self) -> std::io::Result<()> {
        drain_pipe(&mut self.stdout, &mut self.output.stdout)?;
        drain_pipe(&mut self.stderr, &mut self.output.stderr)?;
        Ok(())
    }

    fn outputs_closed(&self) -> bool {
        self.stdout.is_none() && self.stderr.is_none()
    }

    fn poll(&self) -> std::io::Result<()> {
        use std::os::fd::AsFd;
        poll_child_pipes([
            self.stdout.as_ref().map(AsFd::as_fd),
            self.stderr.as_ref().map(AsFd::as_fd),
            self.stdin.as_ref().map(AsFd::as_fd),
        ])
    }

    fn close_all(&mut self) {
        self.stdout = None;
        self.stderr = None;
        self.stdin = None;
    }
}

#[cfg(unix)]
fn handle_child_state(
    owned: &OwnedProcess,
    io: &mut ChildIo,
    on_stop: &mut Option<&mut dyn FnMut(u32) -> std::io::Result<()>>,
    allow_hook: bool,
    has_terminal: bool,
) -> std::io::Result<bool> {
    match owned.poll_state(on_stop.is_some())? {
        ChildState::Running => Ok(false),
        ChildState::Exited => Ok(true),
        ChildState::Stopped(signal) => {
            io.drain_outputs()?;
            if signal == libc::SIGSTOP
                && allow_hook
                && let Some(hook) = on_stop.as_deref_mut()
            {
                hook(owned.child.id())?;
                owned.resume_leader();
            } else if matches!(signal, libc::SIGTTIN | libc::SIGTTOU) && has_terminal {
                owned.resume_leader();
            }
            Ok(false)
        }
    }
}

#[cfg(unix)]
fn run_owned_process(
    child: std::process::Child,
    command: &CommandSpec,
    scope: &CancellationScope,
    mut on_stop: Option<&mut dyn FnMut(u32) -> std::io::Result<()>>,
) -> std::io::Result<CommandOutput> {
    use std::time::{Duration, Instant};

    let group = rustix::process::Pid::from_child(&child);
    let mut owned = OwnedProcess {
        child,
        group,
        reaped: false,
    };
    let mut terminal = if command.interactive {
        cancellation::TerminalForeground::handoff(group)?
    } else {
        None
    };
    if terminal.is_some() {
        // A child that read stdin before handoff may have received SIGTTIN.
        #[cfg(target_os = "macos")]
        let _ = wait_until_stopped_threads_settled(owned.child.id());
        owned.signal(rustix::process::Signal::CONT);
    }
    let mut io = ChildIo::from_child(&mut owned.child)?;
    let input = command.stdin.as_deref().unwrap_or_default();
    let mut written = 0;
    let mut stopping = None;
    let mut terminated = false;
    let mut killed = None;
    let mut forwarded = false;
    let finalizing_after_cancellation = command.permits_finalization() && scope.signal().is_some();
    let mut leader_completed = false;
    let has_terminal = terminal.is_some();
    loop {
        check_peer_failure()?;
        let now = Instant::now();
        if let Some(signal) = scope.signal()
            && !forwarded
            && (!finalizing_after_cancellation || scope.repeated())
        {
            #[cfg(target_os = "macos")]
            let _ = wait_until_stopped_threads_settled(owned.child.id());
            if let Some(signal) = rustix::process::Signal::from_named_raw(signal) {
                owned.signal(signal);
            }
            owned.signal(rustix::process::Signal::CONT);
            forwarded = true;
            // perf's tools/perf/builtin-record.c:record__finish_output can outlive this deadline.
            // A repeated stop still takes the immediate SIGKILL path below.
            if command.purpose != CommandPurpose::Recording {
                stopping = Some(now + Duration::from_millis(350));
            }
            io.stdin = None;
        }
        if !leader_completed {
            leader_completed = handle_child_state(
                &owned,
                &mut io,
                &mut on_stop,
                killed.is_none() && !scope.repeated(),
                has_terminal,
            )?;
        }
        if stopping.is_none() && leader_completed {
            stopping = Some(now + Duration::from_millis(50));
            io.stdin = None;
        }
        if killed.is_none() && scope.repeated() {
            owned.signal(rustix::process::Signal::KILL);
            killed = Some(now);
        } else if stopping.is_some_and(|deadline| now >= deadline) && killed.is_none() {
            if terminated {
                owned.signal(rustix::process::Signal::KILL);
                killed = Some(now);
            } else {
                owned.signal(rustix::process::Signal::TERM);
                terminated = true;
                stopping = Some(now + Duration::from_millis(if forwarded { 350 } else { 50 }));
            }
        }
        io.drain_outputs()?;
        write_child_stdin(&mut io.stdin, input, &mut written)?;
        if (leader_completed && io.outputs_closed())
            || killed
                .is_some_and(|at| io.outputs_closed() || at.elapsed() >= Duration::from_millis(100))
        {
            // Close even pipes held by descendants that escaped the group.
            // No blocking reader/writer threads survive this boundary.
            io.close_all();
            // Even the EOF fast path cleans the group before releasing its
            // leader identity. Do not wait for zombie-only groups to vanish.
            owned.signal(rustix::process::Signal::KILL);
            if let Some(terminal) = &mut terminal {
                terminal.restore()?;
            }
            io.output.status_code = status_code(owned.child.wait()?);
            owned.reaped = true;
            return Ok(io.output);
        }
        io.poll()?;
    }
}

#[cfg(unix)]
fn write_child_stdin(
    stdin: &mut Option<std::process::ChildStdin>,
    input: &[u8],
    written: &mut usize,
) -> std::io::Result<()> {
    use std::io::Write;

    if let Some(pipe) = stdin.as_mut() {
        let end = input.len().min(*written + 65536);
        match pipe.write(&input[*written..end]) {
            Ok(count) => *written += count,
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => *stdin = None,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
        if *written == input.len() {
            *stdin = None;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn poll_child_pipes(fds: [Option<std::os::fd::BorrowedFd<'_>>; 3]) -> std::io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut descriptors = smallvec::SmallVec::<[PollFd<'_>; 3]>::new();
    for (index, fd) in fds.into_iter().enumerate() {
        if let Some(fd) = fd {
            let events = if index == 2 {
                PollFlags::OUT
            } else {
                PollFlags::IN
            };
            descriptors.push(PollFd::from_borrowed_fd(fd, events));
        }
    }
    // The short timeout bounds response latency for atomic-only handlers.
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 20_000_000,
    };
    match poll(&mut descriptors, Some(&timeout)) {
        Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
fn status_code(status: std::process::ExitStatus) -> Option<i32> {
    status
        .code()
        .or_else(|| status.signal().map(|signal| -signal))
}

#[cfg(not(unix))]
fn status_code(status: std::process::ExitStatus) -> Option<i32> {
    status.code()
}

#[cfg(unix)]
fn status_is_interrupt(status_code: Option<i32>) -> bool {
    matches!(status_code, Some(code) if code == -SIGINT || code == -SIGTERM)
}

#[cfg(unix)]
fn drain_pipe_bounded<P: std::io::Read>(
    pipe: &mut Option<P>,
    bytes: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<bool> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(false);
    };
    let mut buffer = [0; 8192];
    // Limit each turn so a continuously writing child cannot starve the wait
    // loop or the other pipe. Excess bytes are still read and discarded so the
    // child cannot block on a full pipe buffer.
    for _ in 0..8 {
        match reader.read(&mut buffer) {
            Ok(0) => {
                *pipe = None;
                return Ok(false);
            }
            Ok(count) => {
                let remaining = max_bytes.saturating_sub(bytes.len());
                if remaining > 0 {
                    let keep = remaining.min(count);
                    bytes.extend_from_slice(&buffer[..keep]);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

/// A long-lived Unix subprocess running in its own process group with
/// nonblocking stderr (and optionally stdout) capture, explicit signal
/// targeting, and bounded shutdown without unconditional `SIGKILL` on exit.
#[cfg(unix)]
pub struct ManagedChild {
    child: std::process::Child,
    group: rustix::process::Pid,
    reaped: bool,
    exit_status: Option<i32>,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
}

#[cfg(unix)]
impl ManagedChild {
    /// Returns the OS process identifier of the child leader.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Drains available bytes from the child's nonblocking stdout and stderr
    /// pipes without growing either buffer past `max_bytes`.
    ///
    /// Excess bytes are read and discarded so the child cannot deadlock on a
    /// full pipe. Pipes are closed when EOF is observed.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if reading from either pipe fails with an error
    /// other than `WouldBlock` or `Interrupted`.
    pub fn drain_outputs(
        &mut self,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        max_bytes: usize,
    ) -> std::io::Result<()> {
        drain_pipe_bounded(&mut self.stdout, stdout, max_bytes)?;
        drain_pipe_bounded(&mut self.stderr, stderr, max_bytes)?;
        Ok(())
    }

    fn drain_remaining_outputs(
        &mut self,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        max_bytes: usize,
    ) -> std::io::Result<()> {
        // Bound the post-exit drain so an escaped descendant continuously
        // writing to an inherited pipe cannot stall return indefinitely.
        for _ in 0..16 {
            let more_stdout = drain_pipe_bounded(&mut self.stdout, stdout, max_bytes)?;
            let more_stderr = drain_pipe_bounded(&mut self.stderr, stderr, max_bytes)?;
            if !more_stdout && !more_stderr {
                break;
            }
        }
        Ok(())
    }

    /// Polls the child without blocking. Once the child exits, subsequent
    /// calls continue returning the cached exit status.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if querying the child status fails.
    pub fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        if self.reaped {
            return Ok(self.exit_status);
        }
        if let Some(status) = self.child.try_wait()? {
            self.reaped = true;
            self.exit_status = status_code(status);
            return Ok(self.exit_status);
        }
        Ok(None)
    }

    /// Sends `signal` only to the child leader PID (not its process group).
    /// No-op if the child has already been reaped.
    pub fn signal_leader(&self, signal: rustix::process::Signal) {
        if self.reaped {
            return;
        }
        let _ = rustix::process::kill_process(self.group, signal);
    }

    /// Sends `signal` to the child's process group, matching
    /// `OwnedProcess::signal` by also signaling the pinned leader PID if it
    /// left the group or if `signal` is `SIGKILL`. No-op if already reaped.
    pub fn signal_group(&self, signal: rustix::process::Signal) {
        if self.reaped {
            return;
        }
        let _ = rustix::process::kill_process_group(self.group, signal);
        let leader_group = rustix::process::getpgid(Some(self.group)).ok();
        if leader_group != Some(self.group) || signal == rustix::process::Signal::KILL {
            let _ = rustix::process::kill_process(self.group, signal);
        }
    }

    /// Waits for the child to exit while draining piped outputs within
    /// `max_bytes`, returning `Ok(None)` if `timeout` elapses or
    /// `should_abort()` returns `true`.
    ///
    /// When the child exits, remaining buffered pipe output is drained before
    /// returning `Ok(Some(code))`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if waiting, reading pipes, or polling fails.
    pub fn wait_with_timeout(
        &mut self,
        timeout: std::time::Duration,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        max_bytes: usize,
        should_abort: impl FnMut() -> bool,
    ) -> std::io::Result<Option<i32>> {
        self.wait_with_timeout_and_poll(timeout, stdout, stderr, max_bytes, should_abort, || {})
    }

    /// Variant of [`Self::wait_with_timeout`] that invokes `on_poll` on each
    /// iteration so callers can drain sibling pipes while waiting.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if waiting, reading pipes, or polling fails.
    pub fn wait_with_timeout_and_poll(
        &mut self,
        timeout: std::time::Duration,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        max_bytes: usize,
        mut should_abort: impl FnMut() -> bool,
        mut on_poll: impl FnMut(),
    ) -> std::io::Result<Option<i32>> {
        use std::os::fd::AsFd;
        use std::time::Instant;

        let deadline = Instant::now() + timeout;
        loop {
            on_poll();
            if let Some(code) = self.try_wait()? {
                self.drain_remaining_outputs(stdout, stderr, max_bytes)?;
                return Ok(Some(code));
            }
            self.drain_outputs(stdout, stderr, max_bytes)?;
            if should_abort() || Instant::now() >= deadline {
                return Ok(None);
            }
            poll_child_pipes([
                self.stdout.as_ref().map(AsFd::as_fd),
                self.stderr.as_ref().map(AsFd::as_fd),
                None,
            ])?;
        }
    }

    /// Immediately sends `SIGTERM` to the leader, waits up to `grace`, then
    /// sends `SIGKILL` to the process group and waits up to 200 ms.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if waiting, reading pipes, or polling fails.
    pub fn terminate_now(
        &mut self,
        grace: std::time::Duration,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        max_bytes: usize,
    ) -> std::io::Result<Option<i32>> {
        if self.reaped {
            return Ok(self.exit_status);
        }
        self.signal_leader(rustix::process::Signal::TERM);
        if let Some(code) = self.wait_with_timeout(grace, stdout, stderr, max_bytes, || false)? {
            return Ok(Some(code));
        }
        self.signal_group(rustix::process::Signal::KILL);
        self.wait_with_timeout(
            std::time::Duration::from_millis(200),
            stdout,
            stderr,
            max_bytes,
            || false,
        )
    }

    /// Stops the child gracefully: waits up to `grace`, then sends `SIGTERM`
    /// to the leader and waits up to `grace`, then sends `SIGKILL` to the
    /// process group and waits up to 200 ms.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if waiting, reading pipes, or polling fails.
    pub fn stop_gracefully(
        &mut self,
        grace: std::time::Duration,
        stdout: &mut Vec<u8>,
        stderr: &mut Vec<u8>,
        max_bytes: usize,
    ) -> std::io::Result<Option<i32>> {
        if self.reaped {
            return Ok(self.exit_status);
        }
        if let Some(code) = self.wait_with_timeout(grace, stdout, stderr, max_bytes, || false)? {
            return Ok(Some(code));
        }
        self.terminate_now(grace, stdout, stderr, max_bytes)
    }
}

#[cfg(unix)]
impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        self.stdout = None;
        self.stderr = None;
        self.signal_group(rustix::process::Signal::KILL);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.reaped = true;
                    self.exit_status = status_code(status);
                    return;
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
    }
}

/// Spawns `command` in its own process group as a [`ManagedChild`].
///
/// Removes each environment variable in `env_remove` before applying
/// `command.env`. When `stdin` or `stdout` is `None`, stdin defaults to
/// `/dev/null` and stdout is piped (nonblocking). Stderr is always piped
/// (nonblocking).
///
/// # Errors
///
/// Returns an I/O error if spawning the child or configuring nonblocking pipes
/// fails.
#[cfg(unix)]
pub fn spawn_managed_child(
    command: &CommandSpec,
    env_remove: &[&str],
    stdin: Option<std::os::fd::OwnedFd>,
    stdout: Option<std::os::fd::OwnedFd>,
) -> std::io::Result<ManagedChild> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let mut std_command = Command::new(&command.program);
    std_command.args(&command.args);
    for key in env_remove {
        std_command.env_remove(key);
    }
    for (key, value) in &command.env {
        std_command.env(key, value);
    }
    std_command.stdin(stdin.map_or_else(Stdio::null, Stdio::from));
    std_command.stdout(stdout.map_or_else(Stdio::piped, Stdio::from));
    std_command.stderr(Stdio::piped());
    std_command.process_group(0);

    let mut child = std_command.spawn()?;
    let group = rustix::process::Pid::from_child(&child);
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();
    let managed = ManagedChild {
        child,
        group,
        reaped: false,
        exit_status: None,
        stdout: child_stdout,
        stderr: child_stderr,
    };
    if let Some(pipe) = &managed.stdout {
        nonblocking(pipe)?;
    }
    if let Some(pipe) = &managed.stderr {
        nonblocking(pipe)?;
    }
    Ok(managed)
}

#[cfg(not(unix))]
fn status_is_interrupt(_status_code: Option<i32>) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::{OwnedProcess, SignalTarget, nonblocking, poll_child_pipes};
    use std::io::Read;
    use std::os::fd::AsFd;
    use std::os::unix::process::CommandExt;
    use std::process::{ChildStdout, Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn peer_failure_stops_an_active_recorder_without_cancelling_later_commands() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let failed = Arc::new(AtomicBool::new(false));
        let command = super::CommandSpec::new("/bin/sh")
            .args(["-c", "kill -STOP $$; exec /bin/sleep 10"])
            .recording();
        let start = Instant::now();
        let err = super::with_peer_failure(Arc::clone(&failed), || {
            super::run_process_with_stop(
                &command,
                Some(&mut |_| {
                    failed.store(true, Ordering::Release);
                    Ok(())
                }),
            )
        })
        .unwrap_err();
        assert!(err.to_string().contains("task capture failed"));
        assert!(start.elapsed() < Duration::from_secs(4));
        super::check_peer_failure().unwrap();
    }

    fn recorder_ack(stdout: &mut ChildStdout) -> u8 {
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut byte = [0];
        loop {
            match stdout.read(&mut byte) {
                Ok(1) => return byte[0],
                Ok(_) => panic!("recorder closed its acknowledgment pipe"),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => panic!("recorder acknowledgment failed: {error}"),
            }
            assert!(
                Instant::now() < deadline,
                "recorder acknowledgment timed out"
            );
            poll_child_pipes([Some(stdout.as_fd()), None, None]).unwrap();
        }
    }

    #[test]
    fn owned_group_sigint_reaches_leader_once() {
        // A shell trap can be deferred until its builtin read finishes. A
        // native async-signal-safe acknowledgment measures delivery itself.
        let root = tempfile::tempdir().unwrap();
        let recorder = root.path().join("signal-recorder");
        let output = Command::new("cc")
            .args([
                "-std=c11",
                "-D_POSIX_C_SOURCE=200809L",
                "-Wall",
                "-Wextra",
                "-Werror",
            ])
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/signal_recorder.c"
            ))
            .arg("-o")
            .arg(&recorder)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut command = Command::new(recorder);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let reset_sigint = || {
            // SAFETY: Restoring `SIG_DFL` is async-signal-safe and affects only this forked child.
            if unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) } == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
            // SAFETY: `mask` is valid writable storage for `sigemptyset`.
            if unsafe { libc::sigemptyset(mask.as_mut_ptr()) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `mask` was initialized by `sigemptyset` and `SIGINT` is a valid signal.
            if unsafe { libc::sigaddset(mask.as_mut_ptr(), libc::SIGINT) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: `mask` is initialized; `sigprocmask` is async-signal-safe in the child.
            if unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, mask.as_ptr(), std::ptr::null_mut()) }
                < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: `reset_sigint` uses only async-signal-safe operations on stack data.
        // Nextest may ignore or block SIGINT; the recorder must be able to trap it.
        unsafe {
            command.pre_exec(reset_sigint);
        }
        let child = command.spawn().unwrap();
        let group = rustix::process::Pid::from_child(&child);
        let mut owned = OwnedProcess {
            child,
            group,
            reaped: false,
        };
        let mut stdout = owned.child.stdout.take().unwrap();
        nonblocking(&stdout).unwrap();
        assert_eq!(recorder_ack(&mut stdout), b'R');
        let mut targets = Vec::new();
        owned.signal_with(rustix::process::Signal::INT, |target, signal| {
            targets.push(target);
            match target {
                SignalTarget::Group(pgid) => {
                    rustix::process::kill_process_group(pgid, signal).unwrap();
                }
                SignalTarget::Process(pid) => {
                    rustix::process::kill_process(pid, signal).unwrap();
                }
            }
            // Ack before allowing another send: pending standard signals
            // cannot coalesce and hide a duplicate production delivery.
            assert_eq!(recorder_ack(&mut stdout), b'I');
        });
        assert_eq!(
            targets,
            [SignalTarget::Group(group)],
            "one cancellation reached the leader twice"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wait_until_stopped_threads_settled_distinguishes_running_stopped_and_exited() {
        use super::{StopSettleOutcome, wait_until_stopped_threads_settled};
        use rustix::process::{Pid, Signal, WaitOptions, kill_process, waitpid};

        let mut child = Command::new("sh")
            .args(["-c", "kill -STOP $$; exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let child_pid = Pid::from_child(&child);
        let (waited, status) = waitpid(Some(child_pid), WaitOptions::UNTRACED)
            .unwrap()
            .expect("child stop status");
        assert_eq!(waited, child_pid);
        assert!(status.stopped());

        assert_eq!(
            wait_until_stopped_threads_settled(pid),
            StopSettleOutcome::Settled
        );

        kill_process(child_pid, Signal::CONT).unwrap();
        let exit = child.wait().unwrap();
        assert!(exit.success());
        assert_eq!(
            wait_until_stopped_threads_settled(pid),
            StopSettleOutcome::NotStoppedOrExited
        );
    }
}

#[cfg(all(test, unix))]
mod managed_child_tests {
    use super::{CommandSpec, spawn_managed_child};
    use std::time::{Duration, Instant};

    #[test]
    fn clean_exit_returns_zero_without_kill() {
        let command = CommandSpec::new("/bin/sh").args(["-c", "printf 'ok'; exit 0"]);
        let mut child = spawn_managed_child(&command, &[], None, None).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = child
            .wait_with_timeout(
                Duration::from_secs(2),
                &mut stdout,
                &mut stderr,
                1024,
                || false,
            )
            .unwrap();
        assert_eq!(status, Some(0));
        assert_eq!(child.try_wait().unwrap(), Some(0));
        assert_eq!(stdout, b"ok");
        assert_eq!(stderr, [] as [u8; 0]);
    }

    #[test]
    fn drain_outputs_captures_and_caps_memory_to_eof() {
        let command = CommandSpec::new("/bin/sh").args([
            "-c",
            "dd if=/dev/zero bs=1024 count=200 2>/dev/null; printf 'stderr-data' >&2",
        ]);
        let mut child = spawn_managed_child(&command, &[], None, None).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let status = child
            .wait_with_timeout(
                Duration::from_secs(5),
                &mut stdout,
                &mut stderr,
                128,
                || false,
            )
            .unwrap();
        assert_eq!(status, Some(0));
        assert_eq!(stdout.len(), 128);
        assert_eq!(stderr, b"stderr-data");
        assert!(child.stdout.is_none());
        assert!(child.stderr.is_none());
    }

    #[test]
    fn wait_with_timeout_handles_timeout_and_abort() {
        let command = CommandSpec::new("/bin/sh").args(["-c", "exec sleep 30"]);
        let mut child = spawn_managed_child(&command, &[], None, None).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let timed_out = child
            .wait_with_timeout(
                Duration::from_millis(60),
                &mut stdout,
                &mut stderr,
                1024,
                || false,
            )
            .unwrap();
        assert_eq!(timed_out, None);
        assert_eq!(child.try_wait().unwrap(), None);

        let started = Instant::now();
        let aborted = child
            .wait_with_timeout(
                Duration::from_secs(5),
                &mut stdout,
                &mut stderr,
                1024,
                || true,
            )
            .unwrap();
        assert_eq!(aborted, None);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(child.try_wait().unwrap(), None);
    }

    #[test]
    fn stop_gracefully_terminates_with_sigterm() {
        let command = CommandSpec::new("/bin/sh").args(["-c", "exec sleep 30"]);
        let mut child = spawn_managed_child(&command, &[], None, None).unwrap();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let status = child
            .stop_gracefully(Duration::from_millis(80), &mut stdout, &mut stderr, 1024)
            .unwrap();
        assert_eq!(status, Some(-signal_hook::consts::SIGTERM));
        assert_eq!(
            child
                .stop_gracefully(Duration::from_millis(80), &mut stdout, &mut stderr, 1024)
                .unwrap(),
            Some(-signal_hook::consts::SIGTERM)
        );
    }

    #[test]
    fn pipe_wiring_passes_bytes_between_managed_children() {
        let (read_fd, write_fd) =
            rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let writer_cmd = CommandSpec::new("/bin/sh").args(["-c", "printf 'hello pipe'"]);
        let reader_cmd = CommandSpec::new("/bin/sh").args(["-c", "exec cat"]);

        let mut writer = spawn_managed_child(&writer_cmd, &[], None, Some(write_fd)).unwrap();
        let mut reader = spawn_managed_child(&reader_cmd, &[], Some(read_fd), None).unwrap();

        let mut writer_out = Vec::new();
        let mut writer_err = Vec::new();
        let writer_status = writer
            .wait_with_timeout(
                Duration::from_secs(2),
                &mut writer_out,
                &mut writer_err,
                1024,
                || false,
            )
            .unwrap();
        assert_eq!(writer_status, Some(0));

        let mut reader_out = Vec::new();
        let mut reader_err = Vec::new();
        let reader_status = reader
            .wait_with_timeout(
                Duration::from_secs(2),
                &mut reader_out,
                &mut reader_err,
                1024,
                || false,
            )
            .unwrap();
        assert_eq!(reader_status, Some(0));
        assert_eq!(reader_out, b"hello pipe");
        assert_eq!(reader_err, [] as [u8; 0]);
    }
}
