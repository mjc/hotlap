use std::sync::Mutex;

use crate::tools::{ResolvedTool, ResolverContext, SystemToolResolver, ToolSpec, tool_spec_named};

#[cfg(unix)]
mod cancellation;
#[cfg(unix)]
mod session;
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

fn check_cancellation(command: &CommandSpec) -> std::io::Result<()> {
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
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let mut files = Vec::with_capacity(command.inherited_files.len());
    for inherited in &command.inherited_files {
        // Allocate before fork, above stdio and without choosing a fixed FD
        // that might collide with Rust's exec-error pipe. Parent FDs stay CLOEXEC.
        // SAFETY: `inherited.file` owns a live descriptor; `F_DUPFD_CLOEXEC`
        // returns a fresh descriptor >= 3 without retaining the source fd.
        let fd = unsafe { libc::fcntl(inherited.file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `F_DUPFD_CLOEXEC` succeeded (`fd >= 0`) and returned a new,
        // unowned file descriptor.
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        child.env(&inherited.name, fd.to_string());
        files.push(file);
    }
    if !files.is_empty() {
        let descriptors = files.iter().map(AsRawFd::as_raw_fd).collect::<Vec<_>>();
        let clear_cloexec = move || {
            for &fd in &descriptors {
                // SAFETY: `fd` is an open duplicated descriptor inherited across fork.
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // SAFETY: `fd` remains open and `F_SETFD` is async-signal-safe.
                if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
                    return Err(std::io::Error::last_os_error());
                }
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
struct OwnedProcess {
    child: std::process::Child,
    group: i32,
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
    fn signal(&self, signal: i32) {
        self.signal_with(signal, |target, signal| {
            // SAFETY: signal_with selects only the pinned child/original group.
            unsafe { libc::kill(target, signal) }
        });
    }

    fn signal_with(&self, signal: i32, mut send: impl FnMut(i32, i32) -> i32) {
        // The unreaped child pins its PID and original group ID. Group delivery
        // already includes an in-group leader; a second send can run its handler
        // twice. Never signal the leader's destination group.
        send(-self.group, signal);
        // SAFETY: The child remains unreaped, so getpgid cannot inspect a reused PID.
        let leader_group = unsafe { libc::getpgid(self.group) };
        if leader_group != self.group || signal == libc::SIGKILL {
            // Always kill the pinned leader before waiting: it can change groups
            // between the group send and membership check. SIGKILL has no handler.
            send(self.group, signal);
        }
    }

    fn poll_state(&self, watch_stops: bool) -> std::io::Result<ChildState> {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        let options = if watch_stops {
            libc::WEXITED | libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT
        } else {
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT
        };
        // SAFETY: info is writable and this runner owns the unreaped child.
        let result =
            unsafe { libc::waitid(libc::P_PID, self.child.id(), info.as_mut_ptr(), options) };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                return Ok(ChildState::Running);
            }
            return Err(error);
        }
        // SAFETY: Successful waitid initialized info; si_pid is zero when
        // WNOHANG found no state change. WNOWAIT preserves leader identity.
        let info = unsafe { info.assume_init() };
        // SAFETY: `info` was initialized by `waitid` above (and zeroed beforehand).
        if unsafe { info.si_pid() } == 0 {
            return Ok(ChildState::Running);
        }
        if watch_stops && info.si_code == libc::CLD_STOPPED {
            // Consume only the stop notification so the same stop is not
            // delivered twice while leaving any subsequent exit unreaped.
            let mut stop_info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            let consumed = loop {
                // SAFETY: stop_info is writable and WSTOPPED cannot reap exits.
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        self.child.id(),
                        stop_info.as_mut_ptr(),
                        libc::WSTOPPED | libc::WNOHANG,
                    )
                };
                if rc < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                // SAFETY: Successful waitid initialized stop_info.
                break unsafe { stop_info.assume_init() };
            };
            // SAFETY: `consumed` was initialized by `waitid` above (and zeroed beforehand).
            if unsafe { consumed.si_pid() } == 0 {
                return Ok(ChildState::Running);
            }
            #[cfg(target_os = "macos")]
            let _ = wait_until_stopped_threads_settled(self.child.id());
            // SAFETY: si_pid != 0 means waitid populated si_status.
            return Ok(ChildState::Stopped(unsafe { consumed.si_status() }));
        }
        Ok(ChildState::Exited)
    }

    fn resume_leader(&self) {
        // SAFETY: The unreaped child pins its PID.
        unsafe { libc::kill(self.group, libc::SIGCONT) };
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
            self.signal(libc::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

#[cfg(unix)]
fn nonblocking(pipe: &impl std::os::fd::AsRawFd) -> std::io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: `fd` belongs to a live owned pipe; `F_GETFL` does not retain it.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` remains owned by the caller; setting `O_NONBLOCK` preserves other flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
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
        use std::os::fd::AsRawFd;
        poll_child_pipes([
            self.stdout.as_ref().map(AsRawFd::as_raw_fd),
            self.stderr.as_ref().map(AsRawFd::as_raw_fd),
            self.stdin.as_ref().map(AsRawFd::as_raw_fd),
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

    let group = i32::try_from(child.id()).map_err(std::io::Error::other)?;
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
        owned.signal(libc::SIGCONT);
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
        let now = Instant::now();
        if let Some(signal) = scope.signal()
            && !forwarded
            && (!finalizing_after_cancellation || scope.repeated())
        {
            #[cfg(target_os = "macos")]
            let _ = wait_until_stopped_threads_settled(owned.child.id());
            owned.signal(signal);
            owned.signal(libc::SIGCONT);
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
            owned.signal(libc::SIGKILL);
            killed = Some(now);
        } else if stopping.is_some_and(|deadline| now >= deadline) && killed.is_none() {
            if terminated {
                owned.signal(libc::SIGKILL);
                killed = Some(now);
            } else {
                owned.signal(libc::SIGTERM);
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
            owned.signal(libc::SIGKILL);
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
fn poll_child_pipes(fds: [Option<std::os::fd::RawFd>; 3]) -> std::io::Result<()> {
    let mut descriptors = [libc::pollfd {
        fd: -1,
        events: libc::POLLIN,
        revents: 0,
    }; 3];
    for (descriptor, fd) in descriptors.iter_mut().zip(fds) {
        descriptor.fd = fd.unwrap_or(-1);
    }
    descriptors[2].events = libc::POLLOUT;
    let count = descriptors
        .len()
        .try_into()
        .expect("three pipe descriptors fit poll's descriptor count");
    // SAFETY: poll borrows the initialized descriptors for this call only.
    // The short timeout bounds response latency for atomic-only handlers.
    let result = unsafe { libc::poll(descriptors.as_mut_ptr(), count, 20) };
    if result < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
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

#[cfg(not(unix))]
fn status_is_interrupt(_status_code: Option<i32>) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::{OwnedProcess, nonblocking, poll_child_pipes};
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::process::{ChildStdout, Command, Stdio};
    use std::time::{Duration, Instant};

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
            poll_child_pipes([Some(stdout.as_raw_fd()), None, None]).unwrap();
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
        let group = i32::try_from(child.id()).unwrap();
        let mut owned = OwnedProcess {
            child,
            group,
            reaped: false,
        };
        let mut stdout = owned.child.stdout.take().unwrap();
        nonblocking(&stdout).unwrap();
        assert_eq!(recorder_ack(&mut stdout), b'R');
        let mut targets = Vec::new();
        owned.signal_with(libc::SIGINT, |target, signal| {
            targets.push(target);
            // SAFETY: The child remains unreaped, pinning both test-owned IDs.
            let result = unsafe { libc::kill(target, signal) };
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
            // Ack before allowing another send: pending standard signals
            // cannot coalesce and hide a duplicate production delivery.
            assert_eq!(recorder_ack(&mut stdout), b'I');
            result
        });
        assert_eq!(
            targets,
            [-group],
            "one cancellation reached the leader twice"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wait_until_stopped_threads_settled_distinguishes_running_stopped_and_exited() {
        use super::{StopSettleOutcome, wait_until_stopped_threads_settled};

        let mut child = Command::new("sh")
            .args(["-c", "kill -STOP $$; exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut status = 0;
        let raw_pid = i32::try_from(pid).unwrap();
        // SAFETY: `raw_pid` is an owned child and `status` is valid writable storage.
        let waited = unsafe { libc::waitpid(raw_pid, &raw mut status, libc::WUNTRACED) };
        assert_eq!(waited, raw_pid);
        assert!(libc::WIFSTOPPED(status));

        assert_eq!(
            wait_until_stopped_threads_settled(pid),
            StopSettleOutcome::Settled
        );

        // SAFETY: `raw_pid` is still owned and unreaped.
        let cont = unsafe { libc::kill(raw_pid, libc::SIGCONT) };
        assert_eq!(cont, 0);
        let exit = child.wait().unwrap();
        assert!(exit.success());
        assert_eq!(
            wait_until_stopped_threads_settled(pid),
            StopSettleOutcome::NotStoppedOrExited
        );
    }
}
