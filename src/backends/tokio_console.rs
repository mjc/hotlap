use std::collections::BTreeMap;
use std::io::Write as _;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use console_api::instrument::instrument_client::InstrumentClient;
use console_api::instrument::{InstrumentRequest, Update};
use console_api::resources::{Resource, resource};
use console_api::tasks::{Stats as TaskStats, Task};
use console_api::{Field, Location, Metadata, field, register_metadata};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

use crate::artifacts::ArtifactLayout;
use crate::backends::async_runtime::{
    ASYNC_TASKS_SCOPE, ASYNC_TASKS_SCOPE_NOTE, AsyncEndpoint, AsyncResourceSummary,
    AsyncRuntimeKind, AsyncTaskEntry, AsyncTaskState, AsyncTaskSummary, TOKIO_CONSOLE_BIND_ENV,
    classify_tokio_failure,
};
use crate::backends::{
    BackendResult, ProfileCompletion, ProfileRequest, ProfileResult, WorkloadOutcome,
};
use crate::manifest::{BackendName, NativeMeasurement, RunManifest};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const KILL_GRACE_TIMEOUT: Duration = Duration::from_millis(150);

struct OwnedChild {
    child: tokio::process::Child,
    pgid: Option<i32>,
    leader_exited: bool,
    reaped: bool,
    exit_code: Option<i32>,
    #[cfg(unix)]
    term_signal: Option<i32>,
    #[cfg(unix)]
    terminal: Option<crate::process::TerminalForeground>,
}

impl OwnedChild {
    fn new(
        child: tokio::process::Child,
        #[cfg(unix)] terminal: Option<crate::process::TerminalForeground>,
    ) -> Self {
        #[cfg(unix)]
        let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
        #[cfg(not(unix))]
        let pgid = None;
        Self {
            child,
            pgid,
            leader_exited: false,
            reaped: false,
            exit_code: None,
            #[cfg(unix)]
            term_signal: None,
            #[cfg(unix)]
            terminal,
        }
    }

    fn pgid(&self) -> Option<i32> {
        self.pgid
    }

    fn terminal_interrupt_signal(&self) -> Option<i32> {
        #[cfg(unix)]
        if self.terminal.is_some()
            && let Some(sig) = self.term_signal
            && matches!(sig, libc::SIGINT | libc::SIGQUIT)
        {
            return Some(sig);
        }
        None
    }

    fn try_wait(&mut self) -> std::io::Result<bool> {
        if self.leader_exited {
            return Ok(false);
        }
        #[cfg(unix)]
        {
            if let Some(pid) = self.child.id() {
                let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
                loop {
                    // SAFETY: P_PID checks our unreaped child without reaping it (WNOWAIT),
                    // keeping the process group ID pinned until terminate_and_wait cleans up.
                    let rc = unsafe {
                        libc::waitid(
                            libc::P_PID,
                            pid,
                            info.as_mut_ptr(),
                            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                        )
                    };
                    if rc == 0 {
                        break;
                    }
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                // SAFETY: waitid returned 0, initializing info.
                let info = unsafe { info.assume_init() };
                // SAFETY: reading si_pid on a zeroed/populated siginfo_t is safe.
                if unsafe { info.si_pid() } == 0 {
                    return Ok(false);
                }
                self.leader_exited = true;
                // SAFETY: si_pid != 0 means waitid populated si_code and si_status.
                let status = unsafe { info.si_status() };
                if info.si_code == libc::CLD_EXITED {
                    self.exit_code = Some(status);
                } else {
                    self.exit_code = None;
                    self.term_signal = Some(status);
                }
                return Ok(true);
            }
            Ok(false)
        }
        #[cfg(not(unix))]
        {
            if let Some(status) = self.child.try_wait()? {
                self.leader_exited = true;
                self.reaped = true;
                self.exit_code = status.code();
                return Ok(true);
            }
            Ok(false)
        }
    }

    fn signal_group(&self, sig: i32) {
        #[cfg(unix)]
        if !self.reaped
            && let Some(pgid) = self.pgid
            && pgid > 0
        {
            // SAFETY: child was spawned into its own process group via process_group(0)
            // and the leader has not been reaped yet, pinning pgid.
            unsafe {
                let _ = libc::kill(-pgid, sig);
            }
        }
        #[cfg(not(unix))]
        let _ = sig;
    }

    async fn terminate_and_wait(&mut self) {
        if self.reaped {
            return;
        }
        #[cfg(unix)]
        if !self.leader_exited {
            self.signal_group(libc::SIGTERM);
            let grace_deadline = Instant::now() + KILL_GRACE_TIMEOUT;
            while !self.leader_exited && Instant::now() < grace_deadline {
                if self.try_wait().unwrap_or(false) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        // Always SIGKILL the entire group while the leader is still unreaped so
        // descendants that outlived the leader or ignored SIGTERM cannot survive.
        #[cfg(unix)]
        self.signal_group(libc::SIGKILL);
        if !self.leader_exited {
            let _ = self.child.start_kill();
        }
        if let Ok(Ok(status)) = tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, self.child.wait()).await
            && self.exit_code.is_none()
        {
            self.exit_code = status.code();
        }
        self.leader_exited = true;
        self.reaped = true;
        #[cfg(unix)]
        drop(self.terminal.take());
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !self.reaped {
            #[cfg(unix)]
            self.signal_group(libc::SIGKILL);
            let _ = self.child.start_kill();
            self.reaped = true;
        }
        #[cfg(unix)]
        drop(self.terminal.take());
    }
}

pub struct TokioConsoleBackend;

impl Default for TokioConsoleBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::backends::async_runtime::AsyncCollector for TokioConsoleBackend {
    fn backend_choice(&self) -> crate::cli::AsyncBackendChoice {
        crate::cli::AsyncBackendChoice::TokioConsole
    }

    fn runtime(&self) -> AsyncRuntimeKind {
        AsyncRuntimeKind::Tokio
    }

    fn probe(&self, request: &ProfileRequest) -> crate::backends::async_runtime::AsyncProbeResult {
        crate::backends::async_runtime::probe_tokio_console(request)
    }

    fn probe_cargo(
        &self,
        query: &crate::backends::async_runtime::CargoPrereqQuery<'_>,
    ) -> Option<crate::backends::async_runtime::AsyncCargoProbe> {
        let report =
            crate::backends::async_runtime::inspect_tokio_console_prereqs_for_query(query)?;
        Some(crate::backends::async_runtime::AsyncCargoProbe {
            ready: report.ready_for_auto(),
            detected: report.has_console_subscriber,
            remediation: report.remediation(),
        })
    }

    fn collect(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        self.profile(request)
    }

    fn collect_dual(
        &self,
        request: &ProfileRequest,
        pid_path: &std::path::Path,
        os_done: &std::sync::atomic::AtomicBool,
    ) -> BackendResult<ProfileResult> {
        let _signals = crate::process::CancellationScope::enter()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            // Recorder startup (especially System Trace) precedes the workload
            // and must not consume or extend its requested capture window.
            let mut capture = std::pin::pin!(async {
                let launch_deadline = Instant::now() + Duration::from_secs(60);
                let pid = loop {
                    if let Some(pid) = std::fs::read_to_string(pid_path)
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .filter(|pid| *pid > 0)
                    {
                        break pid;
                    }
                    if crate::process::cancellation_signal().is_some() {
                        return Err("cancelled while waiting for workload launch".into());
                    }
                    if Instant::now() >= launch_deadline {
                        return Err("timed out waiting for the OS recorder to launch the workload".into());
                    }
                    tokio::time::sleep(CONNECT_POLL_INTERVAL).await;
                };
                self.profile_async(request, Some(SocketOwner::Process(pid))).await
            });
            loop {
                if let Ok(result) = tokio::time::timeout(CANCEL_POLL_INTERVAL, &mut capture).await {
                    return result;
                }
                if os_done.load(std::sync::atomic::Ordering::Acquire) {
                    return Err("OS capture ended before Tokio Console finished; check console-subscriber and tokio_unstable".into());
                }
            }
        })
    }
}

impl TokioConsoleBackend {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Profiles a Tokio application via `console-subscriber`'s gRPC
    /// `InstrumentService::WatchUpdates` stream.
    ///
    /// # Errors
    ///
    /// Returns an error if the endpoint cannot be parsed, the target fails to
    /// expose `console-subscriber`, the stream fails with a protocol error, or
    /// writing artifacts fails.
    pub fn profile(&self, request: &ProfileRequest) -> BackendResult<ProfileResult> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(self.profile_async(request, None))
    }

    #[allow(clippy::too_many_lines)]
    async fn profile_async(
        &self,
        request: &ProfileRequest,
        workload_owner: Option<SocketOwner>,
    ) -> BackendResult<ProfileResult> {
        let started_at_unix_ms = unix_ms_now();
        let layout = ArtifactLayout::new(request.out_dir.clone());
        let launching = !request.command.is_empty();
        if request.duration_secs == 0 {
            return Err("--duration-secs must be positive for tokio-console profiling".into());
        }
        let (endpoint, bind_env) = resolve_endpoint(request, launching)?;
        if launching {
            ensure_tcp_endpoint_available(&endpoint)?;
        }

        layout.prepare()?;
        let command_line = if launching {
            format!(
                "{}\n",
                crate::beam::detect::safe_command_line(&request.command)
            )
        } else {
            format!("endpoint:{}\n", endpoint.uri())
        };
        std::fs::write(layout.command_txt(), command_line)?;

        let raw_path = layout.raw_profile("tokio-console.jsonl");
        let mut raw_file = std::fs::File::create(&raw_path)?;
        let mut aggregator = ConsoleAggregator::new(endpoint.uri());
        let start = Instant::now();
        let deadline = start + Duration::from_secs(u64::from(request.duration_secs));

        let (mut child, mut stdout_handle, mut stderr_handle) =
            spawn_target(request, launching, bind_env.as_deref())?;
        let client_res = wait_for_client(
            workload_owner,
            &endpoint,
            deadline,
            &layout,
            &mut child,
            &mut stdout_handle,
            &mut stderr_handle,
        )
        .await;
        let mut client = match abort_child_on_err(&mut child, client_res).await? {
            ConnectResult::Connected(client) => client,
            ConnectResult::Interrupted(sig) => {
                return finish_interrupted_startup(
                    request,
                    layout,
                    &endpoint,
                    &raw_path,
                    launching,
                    started_at_unix_ms,
                    start,
                    aggregator,
                    sig,
                    &mut child,
                    &mut stdout_handle,
                    &mut stderr_handle,
                )
                .await;
            }
        };
        let stream_res = open_update_stream(
            &mut client,
            &endpoint,
            deadline,
            &layout,
            &mut child,
            &mut stdout_handle,
            &mut stderr_handle,
        )
        .await;
        let mut stream = match abort_child_on_err(&mut child, stream_res).await? {
            StreamOpenResult::Opened(stream) => stream,
            StreamOpenResult::Interrupted(sig) => {
                return finish_interrupted_startup(
                    request,
                    layout,
                    &endpoint,
                    &raw_path,
                    launching,
                    started_at_unix_ms,
                    start,
                    aggregator,
                    sig,
                    &mut child,
                    &mut stdout_handle,
                    &mut stderr_handle,
                )
                .await;
            }
        };

        let outcome = stream_updates(
            &mut stream,
            &mut child,
            deadline,
            &mut aggregator,
            &mut raw_file,
        )
        .await;
        let mut outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                terminate_if_present(&mut child).await;
                let _ = take_output(&mut stdout_handle).await;
                let _ = take_output(&mut stderr_handle).await;
                return Err(error);
            }
        };
        if let Err(error) = raw_file.flush() {
            terminate_if_present(&mut child).await;
            return Err(error.into());
        }
        let child_exit_status = finish_child(child, deadline, &mut outcome).await?;
        let stdout = take_output(&mut stdout_handle).await;
        let stderr = take_output(&mut stderr_handle).await;

        let capture_window_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        write_capture_result(
            request,
            layout,
            &endpoint,
            &raw_path,
            launching,
            started_at_unix_ms,
            capture_window_ms,
            aggregator,
            &outcome,
            child_exit_status,
            &stdout,
            &stderr,
        )
    }
}

async fn terminate_if_present(child: &mut Option<OwnedChild>) {
    if let Some(mut c) = child.take() {
        c.terminate_and_wait().await;
    }
}

async fn abort_child_on_err<T>(
    child: &mut Option<OwnedChild>,
    result: BackendResult<T>,
) -> BackendResult<T> {
    if result.is_err() {
        terminate_if_present(child).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn finish_interrupted_startup(
    request: &ProfileRequest,
    layout: ArtifactLayout,
    endpoint: &AsyncEndpoint,
    raw_path: &std::path::Path,
    launching: bool,
    started_at_unix_ms: u128,
    start: Instant,
    aggregator: ConsoleAggregator,
    sig: i32,
    child: &mut Option<OwnedChild>,
    stdout_handle: &mut Option<tokio::task::JoinHandle<Vec<u8>>>,
    stderr_handle: &mut Option<tokio::task::JoinHandle<Vec<u8>>>,
) -> BackendResult<ProfileResult> {
    terminate_if_present(child).await;
    let stdout = take_output(stdout_handle).await;
    let stderr = take_output(stderr_handle).await;
    let outcome = StreamOutcome {
        stream_error: None,
        duration_limited: false,
        cancellation_signal: Some(sig),
        exit_status: None,
    };
    let capture_window_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    write_capture_result(
        request,
        layout,
        endpoint,
        raw_path,
        launching,
        started_at_unix_ms,
        capture_window_ms,
        aggregator,
        &outcome,
        None,
        &stdout,
        &stderr,
    )
}

struct StreamOutcome {
    stream_error: Option<String>,
    duration_limited: bool,
    cancellation_signal: Option<i32>,
    exit_status: Option<i32>,
}

type SpawnedTarget = (
    Option<OwnedChild>,
    Option<tokio::task::JoinHandle<Vec<u8>>>,
    Option<tokio::task::JoinHandle<Vec<u8>>>,
);

fn spawn_target(
    request: &ProfileRequest,
    launching: bool,
    bind_env: Option<&str>,
) -> BackendResult<SpawnedTarget> {
    if !launching {
        return Ok((None, None, None));
    }
    let mut cmd = tokio::process::Command::new(&request.command[0]);
    cmd.args(&request.command[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(bind_value) = bind_env {
        cmd.env(TOKIO_CONSOLE_BIND_ENV, bind_value);
    }
    let mut child = cmd.spawn().map_err(|error| {
        format!(
            "failed to launch workload '{}': {error}",
            request.command[0]
        )
    })?;
    #[cfg(unix)]
    let terminal = if let Some(pgid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        let term = rustix::process::Pid::from_raw(pgid).and_then(|pid| {
            crate::process::TerminalForeground::handoff(pid)
                .ok()
                .flatten()
        });
        if term.is_some() {
            // Resume the whole group in case a child or descendant hit SIGTTIN before handoff.
            // SAFETY: child has not been waited on yet, pinning pgid.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGCONT);
            }
        }
        term
    } else {
        None
    };
    let stdout_handle = child.stdout.take().map(|mut out| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut out, &mut buf).await;
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut err, &mut buf).await;
            buf
        })
    });
    Ok((
        Some(OwnedChild::new(
            child,
            #[cfg(unix)]
            terminal,
        )),
        stdout_handle,
        stderr_handle,
    ))
}

async fn run_cancellable<T>(
    deadline: Instant,
    mut future: impl std::future::Future<Output = T> + Unpin,
) -> Result<(T, Option<i32>), CancelOrTimeout> {
    loop {
        if let Some(sig) = crate::process::cancellation_signal() {
            return Err(CancelOrTimeout::Cancelled(sig));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CancelOrTimeout::TimedOut);
        }
        let step = remaining.min(CANCEL_POLL_INTERVAL);
        if let Ok(value) = tokio::time::timeout(step, &mut future).await {
            return Ok((value, crate::process::cancellation_signal()));
        }
    }
}

enum CancelOrTimeout {
    Cancelled(i32),
    TimedOut,
}

enum ConnectResult {
    Connected(InstrumentClient<Channel>),
    Interrupted(i32),
}

async fn wait_for_client(
    workload_owner: Option<SocketOwner>,
    endpoint: &AsyncEndpoint,
    deadline: Instant,
    layout: &ArtifactLayout,
    child: &mut Option<OwnedChild>,
    stdout_handle: &mut Option<tokio::task::JoinHandle<Vec<u8>>>,
    stderr_handle: &mut Option<tokio::task::JoinHandle<Vec<u8>>>,
) -> BackendResult<ConnectResult> {
    let connect_deadline = if child.is_some() {
        deadline.min(Instant::now() + CONNECT_TIMEOUT)
    } else {
        deadline
    };
    let owner = child
        .as_ref()
        .and_then(OwnedChild::pgid)
        .map(SocketOwner::Group)
        .or(workload_owner);
    loop {
        if let Some(sig) = crate::process::cancellation_signal() {
            return Ok(ConnectResult::Interrupted(sig));
        }
        let connect_err = match run_cancellable(
            connect_deadline,
            Box::pin(connect_client(endpoint, owner)),
        )
        .await
        {
            Ok((_, Some(sig))) | Err(CancelOrTimeout::Cancelled(sig)) => {
                return Ok(ConnectResult::Interrupted(sig));
            }
            Ok((Ok(client), None)) => {
                // Reject a connection if the launched child already exited (its listener
                // ownership is verified inside the connector on every connect/reconnect).
                if let Some(c) = child.as_mut()
                    && c.try_wait()?
                {
                    if let Some(sig) = c.terminal_interrupt_signal() {
                        return Ok(ConnectResult::Interrupted(sig));
                    }
                    let stdout = take_output(stdout_handle).await;
                    let stderr = take_output(stderr_handle).await;
                    let message = format!(
                        "launched workload exited before owning console-subscriber endpoint {}",
                        endpoint.uri()
                    );
                    write_failure_logs(layout, &stdout, &stderr, &message)?;
                    return Err(message.into());
                }
                return Ok(ConnectResult::Connected(client));
            }
            Ok((Err(error), None)) => error.to_string(),
            Err(CancelOrTimeout::TimedOut) => "connect timed out".to_owned(),
        };
        let exited = if let Some(c) = child.as_mut() {
            c.try_wait()?
        } else {
            false
        };
        if exited
            && let Some(sig) = child
                .as_ref()
                .and_then(OwnedChild::terminal_interrupt_signal)
        {
            return Ok(ConnectResult::Interrupted(sig));
        }
        let timed_out = Instant::now() >= connect_deadline;
        if exited || timed_out {
            if timed_out && let Some(mut c) = child.take() {
                c.terminate_and_wait().await;
            }
            let stdout = take_output(stdout_handle).await;
            let stderr = take_output(stderr_handle).await;
            let stderr_text = String::from_utf8_lossy(&stderr);
            let detail = if stderr_text.trim().is_empty() {
                connect_err.as_str()
            } else {
                stderr_text.as_ref()
            };
            let message = classify_tokio_failure(detail, &endpoint.uri(), timed_out && !exited);
            write_failure_logs(layout, &stdout, &stderr, &message)?;
            return Err(message.into());
        }
        tokio::time::sleep(CONNECT_POLL_INTERVAL).await;
    }
}

enum StreamOpenResult {
    Opened(tonic::Streaming<Update>),
    Interrupted(i32),
}

async fn open_update_stream(
    client: &mut InstrumentClient<Channel>,
    endpoint: &AsyncEndpoint,
    deadline: Instant,
    layout: &ArtifactLayout,
    child: &mut Option<OwnedChild>,
    stdout_handle: &mut Option<tokio::task::JoinHandle<Vec<u8>>>,
    stderr_handle: &mut Option<tokio::task::JoinHandle<Vec<u8>>>,
) -> BackendResult<StreamOpenResult> {
    let call = Box::pin(client.watch_updates(InstrumentRequest {}));
    match run_cancellable(deadline, call).await {
        Ok((_, Some(sig))) | Err(CancelOrTimeout::Cancelled(sig)) => {
            Ok(StreamOpenResult::Interrupted(sig))
        }
        Ok((Ok(response), None)) => Ok(StreamOpenResult::Opened(response.into_inner())),
        Ok((Err(status), None)) => {
            if let Some(mut c) = child.take() {
                c.terminate_and_wait().await;
            }
            let stdout = take_output(stdout_handle).await;
            let stderr = take_output(stderr_handle).await;
            let message = classify_tokio_failure(&status.to_string(), &endpoint.uri(), false);
            write_failure_logs(layout, &stdout, &stderr, &message)?;
            Err(message.into())
        }
        Err(CancelOrTimeout::TimedOut) => {
            if let Some(mut c) = child.take() {
                c.terminate_and_wait().await;
            }
            let stdout = take_output(stdout_handle).await;
            let stderr = take_output(stderr_handle).await;
            let message = classify_tokio_failure("", &endpoint.uri(), true);
            write_failure_logs(layout, &stdout, &stderr, &message)?;
            Err(message.into())
        }
    }
}

async fn stream_updates(
    stream: &mut tonic::Streaming<Update>,
    child: &mut Option<OwnedChild>,
    deadline: Instant,
    aggregator: &mut ConsoleAggregator,
    raw_file: &mut std::fs::File,
) -> BackendResult<StreamOutcome> {
    let mut stream_error = None;
    let mut duration_limited = false;
    let mut cancellation_signal = None;
    let mut exit_status = None;
    loop {
        if let Some(sig) = crate::process::cancellation_signal() {
            cancellation_signal = Some(sig);
            break;
        }
        if let Some(c) = child.as_mut()
            && c.try_wait()?
        {
            exit_status = c.exit_code;
            if let Some(sig) = c.terminal_interrupt_signal() {
                cancellation_signal = Some(sig);
            } else {
                let drain_deadline = Instant::now() + OUTPUT_DRAIN_TIMEOUT;
                loop {
                    let wait = drain_deadline.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(wait, stream.message()).await {
                        Ok(Ok(Some(update))) => record_update(aggregator, raw_file, &update)?,
                        Ok(Err(status)) => {
                            let status_text = status.to_string();
                            let lowered = status_text.to_ascii_lowercase();
                            if !is_clean_stream_disconnect(
                                aggregator.updates_received,
                                status.code(),
                                &lowered,
                                true,
                                false,
                            ) {
                                stream_error = Some(status_text);
                            }
                            break;
                        }
                        Ok(Ok(None)) | Err(_) => break,
                    }
                }
            }
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            duration_limited = true;
            break;
        }
        let poll_window = remaining.min(CANCEL_POLL_INTERVAL);
        match tokio::time::timeout(poll_window, stream.message()).await {
            Ok(Ok(Some(update))) => record_update(aggregator, raw_file, &update)?,
            Ok(Ok(None)) => break,
            Ok(Err(status)) => {
                let child_exited = if let Some(c) = child.as_mut()
                    && c.try_wait()?
                {
                    exit_status = c.exit_code;
                    true
                } else {
                    false
                };
                let status_text = status.to_string();
                let lowered = status_text.to_ascii_lowercase();
                let clean_disconnect = is_clean_stream_disconnect(
                    aggregator.updates_received,
                    status.code(),
                    &lowered,
                    child_exited,
                    child.is_none(),
                );
                if !clean_disconnect {
                    stream_error = Some(status_text);
                }
                break;
            }
            Err(_) => {}
        }
    }
    Ok(StreamOutcome {
        stream_error,
        duration_limited,
        cancellation_signal,
        exit_status,
    })
}

fn is_clean_stream_disconnect(
    updates_received: u64,
    code: tonic::Code,
    lowered_status: &str,
    child_exited: bool,
    attaching: bool,
) -> bool {
    if updates_received == 0 {
        return false;
    }
    if !matches!(
        code,
        tonic::Code::Unavailable | tonic::Code::Cancelled | tonic::Code::Unknown
    ) {
        return false;
    }
    let transport_disconnect = lowered_status.contains("broken pipe")
        || lowered_status.contains("connection reset")
        || lowered_status.contains("unexpected eof");
    (child_exited || attaching) && transport_disconnect
}

async fn finish_child(
    child: Option<OwnedChild>,
    deadline: Instant,
    outcome: &mut StreamOutcome,
) -> BackendResult<Option<i32>> {
    let Some(mut c) = child else {
        return Ok(outcome.exit_status);
    };
    let should_stop = outcome.duration_limited
        || outcome.cancellation_signal.is_some()
        || outcome.stream_error.is_some();
    if should_stop || c.leader_exited {
        if outcome.cancellation_signal.is_none() {
            outcome.cancellation_signal = c.terminal_interrupt_signal();
        }
        c.terminate_and_wait().await;
        return Ok(c.exit_code);
    }
    loop {
        if c.try_wait()? {
            if outcome.cancellation_signal.is_none() {
                outcome.cancellation_signal = c.terminal_interrupt_signal();
            }
            c.terminate_and_wait().await;
            return Ok(c.exit_code);
        }
        if let Some(sig) = crate::process::cancellation_signal() {
            outcome.cancellation_signal = Some(sig);
            c.terminate_and_wait().await;
            return Ok(c.exit_code);
        }
        if Instant::now() >= deadline {
            outcome.duration_limited = true;
            c.terminate_and_wait().await;
            return Ok(c.exit_code);
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(CANCEL_POLL_INTERVAL)
            .min(Duration::from_millis(20));
        tokio::time::sleep(step).await;
    }
}

#[allow(clippy::too_many_arguments)]
fn write_capture_result(
    request: &ProfileRequest,
    layout: ArtifactLayout,
    endpoint: &AsyncEndpoint,
    raw_path: &std::path::Path,
    launching: bool,
    started_at_unix_ms: u128,
    capture_window_ms: u64,
    aggregator: ConsoleAggregator,
    outcome: &StreamOutcome,
    child_exit_status: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
) -> BackendResult<ProfileResult> {
    let mut summary = aggregator.finish(capture_window_ms);
    let zero_updates = summary.updates_received == 0;
    let tool_error = record_outcome_diagnostics(&mut summary, outcome, zero_updates);
    crate::beam::detect::write_log(layout.stdout_log(), stdout)?;
    crate::beam::detect::write_log(layout.stderr_log(), stderr)?;
    std::fs::write(layout.summary_txt(), summary.text())?;
    std::fs::write(
        layout.summary_json(),
        format!("{}\n", serde_json::to_string_pretty(&summary)?),
    )?;
    crate::beam::detect::write_log(layout.tool_errors_log(), tool_error.unwrap_or_default())?;

    let (completion, manifest_exit_status) =
        build_capture_completion(launching, outcome, zero_updates, child_exit_status);
    let mut artifacts = layout.standard_manifest_artifacts();
    artifacts.push(raw_path.to_path_buf());
    write_task_flamegraph_artifacts(request, &layout, &summary, &mut artifacts)?;
    let mut diagnostics = vec![
        format!("tokio-console endpoint: {}", endpoint.uri()),
        format!("scope: {ASYNC_TASKS_SCOPE} ({ASYNC_TASKS_SCOPE_NOTE})"),
        format!(
            "observed {} tasks across {} updates (dropped events: {})",
            summary.total_tasks_observed, summary.updates_received, summary.dropped_events
        ),
    ];
    diagnostics.extend(summary.diagnostics.clone());
    let mut manifest = RunManifest {
        name: request.name.clone(),
        command: request.command.clone(),
        cwd: std::env::current_dir()?,
        profile_kind: request.kind,
        requested_backend: BackendName::TokioConsole,
        actual_backend: BackendName::TokioConsole,
        fallback_reason: None,
        platform: std::env::consts::OS.to_owned(),
        started_at_unix_ms,
        ended_at_unix_ms: Some(unix_ms_now()),
        exit_status: manifest_exit_status,
        requested_controls: request.requested_controls(),
        measurement: Some(NativeMeasurement::AsyncRuntime {
            runtime: AsyncRuntimeKind::Tokio.as_str().to_owned(),
            collector: "console_subscriber".to_owned(),
            scope: ASYNC_TASKS_SCOPE.to_owned(),
            unit: "nanoseconds".to_owned(),
            method: "grpc_watch_updates".to_owned(),
            dual_completion: None,
        }),
        record_target: if launching { "command" } else { "endpoint" }.to_owned(),
        duration_secs: Some(request.duration_secs),
        tool_versions: Vec::new(),
        artifacts,
        diagnostics,
    };
    crate::capture::CaptureRecord::from_tokio_console(&manifest, &summary, completion)
        .publish_manifest_and_capture(&layout, &mut manifest)?;
    Ok(ProfileResult {
        layout,
        manifest,
        completion,
    })
}

fn write_task_flamegraph_artifacts(
    request: &ProfileRequest,
    layout: &ArtifactLayout,
    summary: &AsyncTaskSummary,
    artifacts: &mut Vec<std::path::PathBuf>,
) -> BackendResult<()> {
    let mut lanes = Vec::new();
    let busy_folded = summary.folded_busy_stacks();
    if !busy_folded.is_empty() {
        let path = layout.stacks_tasks_busy_folded();
        std::fs::write(&path, &busy_folded)?;
        artifacts.push(path);
        lanes.push(crate::flamegraph::render::FlamegraphLane {
            id: "tasks_busy".to_owned(),
            title: "Tokio Tasks (Busy poll time)".to_owned(),
            scope: "tasks_busy".to_owned(),
            unit: "nanoseconds".to_owned(),
            count_name: "ns".to_owned(),
            folded_stacks: busy_folded,
        });
    }
    let sched_folded = summary.folded_scheduled_stacks();
    if !sched_folded.is_empty() {
        let path = layout.stacks_tasks_scheduled_folded();
        std::fs::write(&path, &sched_folded)?;
        artifacts.push(path);
        lanes.push(crate::flamegraph::render::FlamegraphLane {
            id: "tasks_scheduled".to_owned(),
            title: "Tokio Tasks (Scheduled queue wait)".to_owned(),
            scope: "tasks_scheduled".to_owned(),
            unit: "nanoseconds".to_owned(),
            count_name: "ns".to_owned(),
            folded_stacks: sched_folded,
        });
    }
    if !lanes.is_empty() {
        let flamegraph_path = layout.flamegraph_svg();
        let req = crate::flamegraph::MultiLaneFlamegraphRequest {
            title: request
                .name
                .clone()
                .unwrap_or_else(|| "Hot Lap Async (Tokio tasks)".to_owned()),
            subtitle: Some(
                "Each lane uses its own independent scale; do not sum across lanes.".to_owned(),
            ),
            lanes,
            output: flamegraph_path.clone(),
        };
        crate::flamegraph::BuiltinFlamegraphRenderer.render_lanes(&req)?;
        artifacts.push(flamegraph_path);
    }
    Ok(())
}

fn record_outcome_diagnostics(
    summary: &mut AsyncTaskSummary,
    outcome: &StreamOutcome,
    zero_updates: bool,
) -> Option<String> {
    let mut tool_error = outcome.stream_error.clone();
    if let Some(err) = &outcome.stream_error {
        summary
            .diagnostics
            .push(format!("gRPC stream ended with status: {err}"));
    }
    if zero_updates && outcome.cancellation_signal.is_none() {
        let msg = "console-subscriber stream closed before emitting any updates".to_owned();
        summary.diagnostics.push(msg.clone());
        if tool_error.is_none() {
            tool_error = Some(msg);
        }
    }
    if outcome.duration_limited {
        summary
            .diagnostics
            .push("capture reached --duration-secs limit".to_owned());
    }
    if let Some(sig) = outcome.cancellation_signal {
        summary
            .diagnostics
            .push(format!("capture interrupted by signal {sig}"));
    }
    tool_error
}

fn build_capture_completion(
    launching: bool,
    outcome: &StreamOutcome,
    zero_updates: bool,
    child_exit_status: Option<i32>,
) -> (ProfileCompletion, Option<i32>) {
    let recorder_failed = outcome.stream_error.is_some() || zero_updates;
    let workload = if outcome.cancellation_signal.is_some() {
        WorkloadOutcome::Interrupted
    } else if recorder_failed {
        WorkloadOutcome::Incomplete
    } else if !launching {
        if outcome.duration_limited {
            WorkloadOutcome::DurationLimited
        } else {
            WorkloadOutcome::Unobserved
        }
    } else if outcome.duration_limited {
        WorkloadOutcome::DurationLimited
    } else if let Some(code) = child_exit_status {
        WorkloadOutcome::Completed(code)
    } else {
        WorkloadOutcome::Incomplete
    };
    let completion = ProfileCompletion {
        recorder_status: Some(i32::from(recorder_failed)),
        workload,
        cancellation_signal: outcome.cancellation_signal,
    };
    let manifest_exit_status = if launching {
        child_exit_status.or_else(|| workload.exit_status())
    } else {
        None
    };
    (completion, manifest_exit_status)
}

fn resolve_endpoint(
    request: &ProfileRequest,
    launching: bool,
) -> BackendResult<(AsyncEndpoint, Option<String>)> {
    if let Some(raw) = request.tokio_console_addr.as_deref() {
        let endpoint = AsyncEndpoint::parse(raw)?;
        if launching && matches!(endpoint, AsyncEndpoint::UnixSocket(_)) {
            return Err(
                "Unix socket endpoints are supported for attach mode only; stock console-subscriber parses TOKIO_CONSOLE_BIND as HOST:PORT"
                    .into(),
            );
        }
        let bind_env = if launching {
            Some(bind_env_value(&endpoint))
        } else {
            None
        };
        return Ok((endpoint, bind_env));
    }
    if let Ok(bind) = std::env::var(TOKIO_CONSOLE_BIND_ENV)
        && !bind.trim().is_empty()
    {
        let endpoint = AsyncEndpoint::parse(&bind)?;
        if launching && matches!(endpoint, AsyncEndpoint::UnixSocket(_)) {
            return Err(
                "Unix socket endpoints are supported for attach mode only; stock console-subscriber parses TOKIO_CONSOLE_BIND as HOST:PORT"
                    .into(),
            );
        }
        return Ok((endpoint, None));
    }
    if launching {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        drop(listener);
        let bind = addr.to_string();
        return Ok((AsyncEndpoint::Tcp(format!("http://{bind}")), Some(bind)));
    }
    Ok((
        AsyncEndpoint::Tcp(crate::backends::async_runtime::TOKIO_CONSOLE_DEFAULT_ADDR.to_owned()),
        None,
    ))
}

fn endpoint_port_and_addrs(endpoint: &AsyncEndpoint) -> Option<(u16, Vec<std::net::SocketAddr>)> {
    let AsyncEndpoint::Tcp(url) = endpoint else {
        return None;
    };
    let uri = url.parse::<Uri>().ok()?;
    let authority = uri.authority()?;
    let host_port = authority.as_str();
    let addrs: Vec<std::net::SocketAddr> = std::net::ToSocketAddrs::to_socket_addrs(host_port)
        .ok()?
        .collect();
    let port = uri
        .port_u16()
        .or_else(|| addrs.first().map(std::net::SocketAddr::port))?;
    Some((port, addrs))
}

fn ensure_tcp_endpoint_available(endpoint: &AsyncEndpoint) -> BackendResult<()> {
    let AsyncEndpoint::Tcp(url) = endpoint else {
        return Ok(());
    };
    let Some((_, addrs)) = endpoint_port_and_addrs(endpoint) else {
        return Ok(());
    };
    for addr in addrs {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            return Err(format!(
                "endpoint {url} is already accepting connections; refusing to launch a command against an endpoint owned by another process (use attach mode without `-- <command>` or choose a free address)"
            )
            .into());
        }
        if let Err(err) = std::net::TcpListener::bind(addr)
            && err.kind() == std::io::ErrorKind::AddrInUse
        {
            return Err(format!(
                "endpoint {url} ({addr}) is already in use; refusing to launch a command against an endpoint owned by another process (use attach mode without `-- <command>` or choose a free address)"
            )
            .into());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        std::net::IpAddr::V4(v4) => std::net::IpAddr::V4(v4),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn socket_addr_eq(a: std::net::SocketAddr, b: std::net::SocketAddr) -> bool {
    a.port() == b.port() && canonical_ip(a.ip()) == canonical_ip(b.ip())
}

#[cfg(target_os = "linux")]
fn parse_proc_net_ip_port(field: &str) -> Option<(std::net::IpAddr, u16)> {
    let (ip_hex, port_hex) = field.rsplit_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    let ip = match ip_hex.len() {
        8 => {
            let word = u32::from_str_radix(ip_hex, 16).ok()?;
            std::net::IpAddr::V4(std::net::Ipv4Addr::from(word.to_le_bytes()))
        }
        32 => {
            let mut bytes = [0u8; 16];
            for (chunk_idx, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let start = chunk_idx * 8;
                let word = u32::from_str_radix(&ip_hex[start..start + 8], 16).ok()?;
                *chunk = word.to_le_bytes();
            }
            std::net::IpAddr::V6(std::net::Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some((ip, port))
}

#[derive(Clone, Copy)]
enum SocketOwner {
    Group(i32),
    Process(i32),
}

#[cfg(target_os = "linux")]
fn verify_socket_owner(
    endpoint: &AsyncEndpoint,
    tuple: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
    owner: SocketOwner,
    _deadline: Instant,
) -> Result<(), String> {
    let AsyncEndpoint::Tcp(url) = endpoint else {
        return Ok(());
    };
    let Some((client_local, server_peer)) = tuple else {
        return Err(format!(
            "could not determine TCP 4-tuple for endpoint {url}; refusing to attribute its tasks"
        ));
    };
    // Match the exact server-side ESTABLISHED (01) socket whose local==server_peer
    // and remote==client_local. This eliminates wildcard, IPv6-vs-IPv4, and SO_REUSEPORT ambiguity.
    let mut inodes = std::collections::BTreeSet::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(contents) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in contents.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 || cols[3] != "01" || cols[9] == "0" {
                continue;
            }
            let (Some((local_ip, local_port)), Some((rem_ip, rem_port))) = (
                parse_proc_net_ip_port(cols[1]),
                parse_proc_net_ip_port(cols[2]),
            ) else {
                continue;
            };
            let local = std::net::SocketAddr::new(local_ip, local_port);
            let remote = std::net::SocketAddr::new(rem_ip, rem_port);
            if socket_addr_eq(local, server_peer) && socket_addr_eq(remote, client_local) {
                inodes.insert(format!("socket:[{}]", cols[9]));
            }
        }
    }
    if inodes.is_empty() {
        return Err(format!(
            "could not verify ownership of TCP connection {client_local}->{server_peer} for endpoint {url}"
        ));
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Err(format!(
            "could not inspect /proc to verify ownership of endpoint {url}"
        ));
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid_str) = file_name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, after_comm)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = after_comm.split_whitespace();
        let _state = fields.next();
        let _ppid = fields.next();
        let matches = match owner {
            SocketOwner::Group(group) => {
                fields.next().and_then(|s| s.parse::<i32>().ok()) == Some(group)
            }
            SocketOwner::Process(pid) => pid_str.parse::<i32>() == Ok(pid),
        };
        if !matches {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = std::fs::read_link(fd.path())
                && target.to_str().is_some_and(|s| inodes.contains(s))
            {
                return Ok(());
            }
        }
    }
    Err(format!(
        "endpoint {url} ({client_local}->{server_peer}) is owned by another process outside the launched workload; refusing to attribute its tasks"
    ))
}

#[cfg(target_os = "macos")]
fn bounded_output(
    command: &mut std::process::Command,
    deadline: Instant,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek};
    // A pipe can fill before try_wait sees the exit. Spool to an unnamed file.
    let mut file = tempfile::tempfile()?;
    let mut child = command
        .stdout(file.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => {
                return Err(std::io::Error::other(format!("lsof exited with {status}")));
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(2)),
                );
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(result
                    .err()
                    .unwrap_or_else(|| std::io::ErrorKind::TimedOut.into()));
            }
        }
    }
    file.rewind()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(target_os = "macos")]
fn verify_socket_owner(
    endpoint: &AsyncEndpoint,
    tuple: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
    owner: SocketOwner,
    deadline: Instant,
) -> Result<(), String> {
    let AsyncEndpoint::Tcp(url) = endpoint else {
        return Ok(());
    };
    let Some((client_local, server_peer)) = tuple else {
        return Err(format!(
            "could not determine TCP 4-tuple for endpoint {url}; refusing to attribute its tasks"
        ));
    };
    let port = server_peer.port();
    let output = bounded_output(
        std::process::Command::new("/usr/sbin/lsof").args([
            "-nP",
            &format!("-iTCP:{port}"),
            "-sTCP:ESTABLISHED",
            "-F",
            "pn",
        ]),
        deadline,
    )
    .map_err(|err| {
        format!("failed to run /usr/sbin/lsof to verify endpoint {url} ownership: {err}")
    })?;
    let parse_addr = |raw: &str| -> Option<std::net::SocketAddr> {
        let (host, port_str) = raw.rsplit_once(':')?;
        let port = port_str.parse::<u16>().ok()?;
        let ip = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .ok()?;
        Some(std::net::SocketAddr::new(ip, port))
    };
    let stdout = String::from_utf8_lossy(&output);
    let mut current_pid: Option<i32> = None;
    for line in stdout.lines() {
        if let Some(pid_str) = line.strip_prefix('p') {
            current_pid = pid_str.parse::<i32>().ok();
        } else if let Some(name) = line.strip_prefix('n')
            && let Some((local_s, rem_s)) = name.split_once("->")
            && let (Some(local), Some(remote)) = (parse_addr(local_s), parse_addr(rem_s))
            && socket_addr_eq(local, server_peer)
            && socket_addr_eq(remote, client_local)
            && let Some(pid) = current_pid
        {
            let matches = match owner {
                SocketOwner::Process(expected) => pid == expected,
                // SAFETY: getpgid is read-only and returns -1 on error.
                SocketOwner::Group(group) => unsafe { libc::getpgid(pid) == group },
            };
            if matches {
                return Ok(());
            }
        }
    }
    Err(format!(
        "endpoint {url} ({client_local}->{server_peer}) is owned by another process outside the launched workload; refusing to attribute its tasks"
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn verify_socket_owner(
    endpoint: &AsyncEndpoint,
    _tuple: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
    _owner: SocketOwner,
    _deadline: Instant,
) -> Result<(), String> {
    Err(format!(
        "cannot verify TCP endpoint {} ownership on this platform",
        endpoint.uri()
    ))
}

fn bind_env_value(endpoint: &AsyncEndpoint) -> String {
    match endpoint {
        AsyncEndpoint::Tcp(url) => url.strip_prefix("http://").unwrap_or(url).to_owned(),
        AsyncEndpoint::UnixSocket(path) => path.display().to_string(),
    }
}

async fn verify_tcp_connection_with_budget(
    endpoint: &AsyncEndpoint,
    tuple: Option<(std::net::SocketAddr, std::net::SocketAddr)>,
    owner: SocketOwner,
) -> std::io::Result<()> {
    let verify_deadline = Instant::now() + Duration::from_millis(150);
    let timeout_err = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "timed out verifying TCP ownership for endpoint {}",
                endpoint.uri()
            ),
        )
    };
    loop {
        let remaining = verify_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_err());
        }
        let ep = endpoint.clone();
        let check = tokio::task::spawn_blocking(move || {
            verify_socket_owner(&ep, tuple, owner, verify_deadline)
        });
        match tokio::time::timeout(remaining, check).await {
            Ok(Ok(Ok(()))) => {
                if Instant::now() >= verify_deadline {
                    return Err(timeout_err());
                }
                return Ok(());
            }
            Ok(Ok(Err(msg))) if Instant::now() >= verify_deadline => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    msg,
                ));
            }
            Ok(Ok(Err(_))) => {
                let step = verify_deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(15));
                if !step.is_zero() {
                    tokio::time::sleep(step).await;
                }
            }
            Ok(Err(join_err)) => {
                return Err(std::io::Error::other(format!(
                    "TCP ownership check task failed: {join_err}"
                )));
            }
            Err(_) => return Err(timeout_err()),
        }
    }
}

async fn connect_client(
    endpoint: &AsyncEndpoint,
    owner: Option<SocketOwner>,
) -> BackendResult<InstrumentClient<Channel>> {
    match endpoint {
        AsyncEndpoint::Tcp(url) => {
            let uri = url.parse::<Uri>()?;
            let host_port = uri
                .authority()
                .map(tonic::codegen::http::uri::Authority::as_str)
                .ok_or_else(|| format!("endpoint '{url}' is missing host:port"))?
                .to_owned();
            let endpoint_for_conn = endpoint.clone();
            let channel = Endpoint::from_shared(url.clone())?
                .connect_timeout(Duration::from_secs(2))
                .connect_with_connector(service_fn(move |_: Uri| {
                    let host_port = host_port.clone();
                    let endpoint_for_conn = endpoint_for_conn.clone();
                    async move {
                        let stream = tokio::net::TcpStream::connect(&host_port).await?;
                        // Verify every initial and reconnected socket inside the connector
                        // before Tonic can send WatchUpdates over it.
                        if let Some(owner) = owner {
                            let tuple = match (stream.local_addr(), stream.peer_addr()) {
                                (Ok(local), Ok(peer)) => Some((local, peer)),
                                _ => None,
                            };
                            // Right after TCP connect(), the server may not have returned from
                            // accept() yet (inode 0 on Linux or no fd in lsof on macOS). Retry
                            // briefly while staying strictly fail-closed.
                            verify_tcp_connection_with_budget(&endpoint_for_conn, tuple, owner)
                                .await?;
                        }
                        Ok::<_, std::io::Error>(TokioIo::new(stream))
                    }
                }))
                .await?;
            Ok(InstrumentClient::new(channel))
        }
        AsyncEndpoint::UnixSocket(path) => {
            let path = path.clone();
            let channel = Endpoint::try_from("http://[::]:50051")?
                .connect_with_connector(service_fn(move |_: Uri| {
                    let path = path.clone();
                    async move {
                        let stream = tokio::net::UnixStream::connect(path).await?;
                        Ok::<_, std::io::Error>(TokioIo::new(stream))
                    }
                }))
                .await?;
            Ok(InstrumentClient::new(channel))
        }
    }
}

async fn take_output(handle: &mut Option<tokio::task::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    let Some(mut h) = handle.take() else {
        return Vec::new();
    };
    if let Ok(result) = tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, &mut h).await {
        result.unwrap_or_default()
    } else {
        h.abort();
        Vec::new()
    }
}

fn write_failure_logs(
    layout: &ArtifactLayout,
    stdout: &[u8],
    stderr: &[u8],
    message: &str,
) -> BackendResult<()> {
    crate::beam::detect::write_log(layout.stdout_log(), stdout)?;
    crate::beam::detect::write_log(layout.stderr_log(), stderr)?;
    crate::beam::detect::write_log(layout.tool_errors_log(), format!("{message}\n"))?;
    Ok(())
}

#[derive(Serialize)]
struct RawUpdateRecord {
    now_ns: Option<u64>,
    new_tasks: usize,
    stats_updates: usize,
    dropped_task_events: u64,
    new_resources: usize,
    dropped_resource_events: u64,
}

fn record_update(
    aggregator: &mut ConsoleAggregator,
    raw_file: &mut std::fs::File,
    update: &Update,
) -> BackendResult<()> {
    let now_ns = update.now.as_ref().and_then(timestamp_to_ns);
    aggregator.apply(update);
    let record = RawUpdateRecord {
        now_ns,
        new_tasks: update
            .task_update
            .as_ref()
            .map_or(0, |tu| tu.new_tasks.len()),
        stats_updates: update
            .task_update
            .as_ref()
            .map_or(0, |tu| tu.stats_update.len()),
        dropped_task_events: update
            .task_update
            .as_ref()
            .map_or(0, |tu| tu.dropped_events),
        new_resources: update
            .resource_update
            .as_ref()
            .map_or(0, |ru| ru.new_resources.len()),
        dropped_resource_events: update
            .resource_update
            .as_ref()
            .map_or(0, |ru| ru.dropped_events),
    };
    serde_json::to_writer(&mut *raw_file, &record)?;
    writeln!(raw_file)?;
    Ok(())
}

#[derive(Default)]
struct TaskTimeBounds {
    completed_busy_ns: u64,
    created_at: Option<u64>,
    dropped_at: Option<u64>,
    last_poll_started: Option<u64>,
    last_poll_ended: Option<u64>,
}

/// Accumulates streaming `console-api` `Update` deltas into a normalized `AsyncTaskSummary`.
#[derive(Default)]
pub struct ConsoleAggregator {
    endpoint: String,
    updates_received: u64,
    dropped_events: u64,
    metadata: BTreeMap<u64, Metadata>,
    tasks: BTreeMap<u64, AsyncTaskEntry>,
    task_bounds: BTreeMap<u64, TaskTimeBounds>,
    resources: BTreeMap<u64, AsyncResourceSummary>,
    latest_now_ns: Option<u64>,
}

impl ConsoleAggregator {
    #[must_use]
    pub fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            ..Self::default()
        }
    }

    pub fn apply(&mut self, update: &Update) {
        self.updates_received = self.updates_received.saturating_add(1);
        let now_ns = update.now.as_ref().and_then(timestamp_to_ns);
        if let Some(now) = now_ns {
            self.latest_now_ns = Some(self.latest_now_ns.map_or(now, |prev| prev.max(now)));
        }

        if let Some(register) = &update.new_metadata {
            for register_metadata::NewMetadata { id, metadata } in &register.metadata {
                if let (Some(id), Some(meta)) = (id.as_ref(), metadata.as_ref()) {
                    self.metadata.insert(id.id, meta.clone());
                }
            }
        }

        if let Some(task_update) = &update.task_update {
            self.dropped_events = self
                .dropped_events
                .saturating_add(task_update.dropped_events);
            for task in &task_update.new_tasks {
                self.register_task(task);
            }
            for (id, stats) in &task_update.stats_update {
                self.apply_task_stats(*id, stats, now_ns.or(self.latest_now_ns));
            }
        }

        if let Some(resource_update) = &update.resource_update {
            self.dropped_events = self
                .dropped_events
                .saturating_add(resource_update.dropped_events);
            for resource in &resource_update.new_resources {
                self.register_resource(resource);
            }
            for poll_op in &resource_update.new_poll_ops {
                if let Some(res_id) = poll_op.resource_id.as_ref()
                    && let Some(entry) = self.resources.get_mut(&res_id.id)
                {
                    entry.total_ops = entry.total_ops.saturating_add(1);
                }
            }
        }

        if let Some(async_op_update) = &update.async_op_update {
            self.dropped_events = self
                .dropped_events
                .saturating_add(async_op_update.dropped_events);
        }
    }

    fn register_task(&mut self, task: &Task) {
        let Some(id) = task.id.as_ref().map(|i| i.id) else {
            return;
        };
        let meta = task
            .metadata
            .as_ref()
            .and_then(|m| self.metadata.get(&m.id));
        let mut fields = BTreeMap::new();
        for f in &task.fields {
            if let Some((key, value)) = resolve_field(f, &self.metadata) {
                fields.insert(key, value);
            }
        }
        let name = fields
            .get("task.name")
            .or_else(|| fields.get("name"))
            .filter(|value| !value.is_empty())
            .cloned();
        let entry = self.tasks.entry(id).or_insert_with(|| AsyncTaskEntry {
            id,
            ..AsyncTaskEntry::default()
        });
        if name.is_some() {
            entry.name = name;
        }
        entry.target = meta.map(|m| m.target.clone()).filter(|t| !t.is_empty());
        entry.spawn_location = task
            .location
            .as_ref()
            .and_then(format_location)
            .or_else(|| {
                meta.and_then(|m| m.location.as_ref())
                    .and_then(format_location)
            });
        entry.fields = fields;
    }

    fn apply_task_stats(&mut self, id: u64, stats: &TaskStats, now_ns: Option<u64>) {
        let entry = self.tasks.entry(id).or_insert_with(|| AsyncTaskEntry {
            id,
            ..AsyncTaskEntry::default()
        });
        entry.wakes = stats.wakes;
        entry.self_wakes = stats.self_wakes;
        entry.scheduled_ns = stats.scheduled_time.as_ref().map_or(0, duration_to_ns);

        let created_ns = stats.created_at.as_ref().and_then(timestamp_to_ns);
        let dropped_ns = stats.dropped_at.as_ref().and_then(timestamp_to_ns);
        let last_wake_ns = stats.last_wake.as_ref().and_then(timestamp_to_ns);

        let mut last_poll_started_ns = None;
        let mut last_poll_ended_ns = None;
        let bounds = self.task_bounds.entry(id).or_default();
        if let Some(poll_stats) = &stats.poll_stats {
            entry.polls = poll_stats.polls;
            bounds.completed_busy_ns = poll_stats.busy_time.as_ref().map_or(0, duration_to_ns);
            last_poll_started_ns = poll_stats
                .last_poll_started
                .as_ref()
                .and_then(timestamp_to_ns);
            last_poll_ended_ns = poll_stats
                .last_poll_ended
                .as_ref()
                .and_then(timestamp_to_ns);
            entry.last_poll_ns = last_poll_ended_ns.or(last_poll_started_ns);
        }

        bounds.created_at = created_ns.or(bounds.created_at);
        bounds.dropped_at = dropped_ns.or(bounds.dropped_at);
        bounds.last_poll_started = last_poll_started_ns.or(bounds.last_poll_started);
        bounds.last_poll_ended = last_poll_ended_ns.or(bounds.last_poll_ended);
        recompute_task_durations(entry, bounds, dropped_ns.or(now_ns));

        entry.state = if dropped_ns.is_some() {
            AsyncTaskState::Completed
        } else if last_poll_started_ns > last_poll_ended_ns {
            AsyncTaskState::Running
        } else if last_wake_ns > last_poll_started_ns {
            AsyncTaskState::Scheduled
        } else if last_poll_ended_ns.is_some() {
            AsyncTaskState::Idle
        } else {
            AsyncTaskState::Unknown
        };
    }

    fn register_resource(&mut self, resource: &Resource) {
        let Some(id) = resource.id.as_ref().map(|i| i.id) else {
            return;
        };
        let kind = match resource.kind.as_ref().and_then(|k| k.kind.as_ref()) {
            Some(resource::kind::Kind::Known(known)) => {
                if *known == resource::kind::Known::Timer as i32 {
                    "timer".to_owned()
                } else {
                    format!("known({known})")
                }
            }
            Some(resource::kind::Kind::Other(other)) => other.clone(),
            None => "unknown".to_owned(),
        };
        let location = resource.location.as_ref().and_then(format_location);
        let concrete_type = if resource.concrete_type.is_empty() {
            None
        } else {
            Some(resource.concrete_type.clone())
        };
        self.resources
            .entry(id)
            .or_insert_with(|| AsyncResourceSummary {
                id,
                kind,
                concrete_type,
                location,
                total_ops: 0,
                busy_ns: None,
            });
    }

    #[must_use]
    pub fn finish(mut self, capture_window_ms: u64) -> AsyncTaskSummary {
        if let Some(latest_now) = self.latest_now_ns {
            for (id, entry) in &mut self.tasks {
                if let Some(bounds) = self.task_bounds.get(id) {
                    recompute_task_durations(entry, bounds, bounds.dropped_at.or(Some(latest_now)));
                }
            }
        }
        let mut summary = AsyncTaskSummary {
            runtime: AsyncRuntimeKind::Tokio,
            source: "console_subscriber".to_owned(),
            scope: ASYNC_TASKS_SCOPE.to_owned(),
            unit: "nanoseconds".to_owned(),
            scope_note: ASYNC_TASKS_SCOPE_NOTE.to_owned(),
            endpoint: Some(self.endpoint),
            capture_window_ms: Some(capture_window_ms),
            updates_received: self.updates_received,
            dropped_events: self.dropped_events,
            total_tasks_observed: 0,
            active_tasks: 0,
            completed_tasks: 0,
            tasks: self
                .tasks
                .into_values()
                .map(|mut task| {
                    if task.wakes == 0
                        && task.fields.get("kind").map(String::as_str) == Some("block_on")
                    {
                        task.unreliable_scheduled_reason = Some(
                            "Tokio block_on root task emits no tokio::task::waker events (ParkThread waker), so console-subscriber charges inter-poll idle time to scheduled_ns"
                                .to_owned(),
                        );
                    }
                    task
                })
                .collect(),
            resources: self.resources.into_values().collect(),
            warnings: Vec::new(),
            diagnostics: Vec::new(),
            extra: BTreeMap::new(),
        };
        summary.finalize();
        summary
    }
}

fn resolve_field(field: &Field, metadata: &BTreeMap<u64, Metadata>) -> Option<(String, String)> {
    let name = match field.name.as_ref()? {
        field::Name::StrName(name) => name.clone(),
        field::Name::NameIdx(idx) => {
            let meta_id = field.metadata_id.as_ref()?.id;
            let meta = metadata.get(&meta_id)?;
            let idx = usize::try_from(*idx).ok()?;
            meta.field_names.get(idx)?.clone()
        }
    };
    let value = match field.value.as_ref()? {
        field::Value::DebugVal(s) | field::Value::StrVal(s) => s.clone(),
        field::Value::U64Val(v) => v.to_string(),
        field::Value::I64Val(v) => v.to_string(),
        field::Value::BoolVal(v) => v.to_string(),
    };
    Some((name, value))
}

fn format_location(loc: &Location) -> Option<String> {
    let file = loc.file.as_deref().or(loc.module_path.as_deref())?;
    match (loc.line, loc.column) {
        (Some(line), Some(col)) => Some(format!("{file}:{line}:{col}")),
        (Some(line), None) => Some(format!("{file}:{line}")),
        _ => Some(file.to_owned()),
    }
}

fn timestamp_to_ns(ts: &prost_types_compat::Timestamp) -> Option<u64> {
    if ts.seconds < 0 || ts.nanos < 0 {
        return None;
    }
    let secs = u64::try_from(ts.seconds).ok()?;
    let nanos = u64::try_from(ts.nanos).ok()?;
    secs.checked_mul(1_000_000_000)?.checked_add(nanos)
}

fn duration_to_ns(dur: &prost_types_compat::Duration) -> u64 {
    if dur.seconds < 0 || dur.nanos < 0 {
        return 0;
    }
    let secs = u64::try_from(dur.seconds).unwrap_or(u64::MAX);
    let nanos = u64::try_from(dur.nanos).unwrap_or(0);
    secs.saturating_mul(1_000_000_000).saturating_add(nanos)
}

mod prost_types_compat {
    pub use prost_types::{Duration, Timestamp};
}

fn unix_ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn recompute_task_durations(
    entry: &mut AsyncTaskEntry,
    bounds: &TaskTimeBounds,
    end_ns: Option<u64>,
) {
    entry.busy_ns = bounds.completed_busy_ns;
    let (Some(created), Some(end)) = (bounds.created_at, end_ns) else {
        return;
    };
    entry.total_ns = end.saturating_sub(created);
    let active_poll_ns = match (bounds.last_poll_started, bounds.last_poll_ended) {
        (Some(started), Some(ended)) if started > ended => end.saturating_sub(started),
        (Some(started), None) => end.saturating_sub(started),
        _ => 0,
    };
    entry.busy_ns = bounds.completed_busy_ns.saturating_add(active_poll_ns);
    entry.idle_ns = entry
        .total_ns
        .saturating_sub(entry.busy_ns)
        .saturating_sub(entry.scheduled_ns);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::pin::Pin;

    use console_api::instrument::instrument_server::{Instrument, InstrumentServer};
    use console_api::instrument::{
        PauseRequest, PauseResponse, ResumeRequest, ResumeResponse, State, StateRequest,
        TaskDetailsRequest,
    };
    use console_api::resources::{PollOp, ResourceUpdate};
    use console_api::tasks::{TaskDetails, TaskUpdate};
    use console_api::{Id, MetaId, PollStats, RegisterMetadata, field};
    use tonic::transport::Server;
    use tonic::{Request, Response, Status};

    #[cfg(target_os = "macos")]
    #[test]
    fn ownership_probe_kills_a_stalled_child() {
        let start = Instant::now();
        let err = bounded_output(
            std::process::Command::new("/bin/sleep").arg("10"),
            start + Duration::from_millis(50),
        )
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn dual_socket_requires_the_workload_pid() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(addr).unwrap();
        let (_server, peer) = listener.accept().unwrap();
        let endpoint = AsyncEndpoint::Tcp(format!("http://{addr}"));
        let check = |pid| {
            verify_socket_owner(
                &endpoint,
                Some((peer, addr)),
                SocketOwner::Process(pid),
                Instant::now() + Duration::from_secs(3),
            )
        };
        check(i32::try_from(std::process::id()).unwrap()).unwrap();
        assert!(check(-1).is_err());
        drop(client);
    }

    fn ts(secs: i64, nanos: i32) -> prost_types::Timestamp {
        prost_types::Timestamp {
            seconds: secs,
            nanos,
        }
    }

    fn dur(secs: i64, nanos: i32) -> prost_types::Duration {
        prost_types::Duration {
            seconds: secs,
            nanos,
        }
    }

    fn sample_update() -> Update {
        let meta_id = MetaId { id: 1 };
        let task_id = Id { id: 7 };
        let res_id = Id { id: 9 };
        let mut stats_update = HashMap::new();
        stats_update.insert(
            7,
            TaskStats {
                created_at: Some(ts(100, 0)),
                dropped_at: None,
                wakes: 10,
                waker_clones: 2,
                waker_drops: 1,
                last_wake: Some(ts(102, 0)),
                poll_stats: Some(PollStats {
                    polls: 12,
                    first_poll: Some(ts(100, 10_000_000)),
                    last_poll_started: Some(ts(101, 500_000_000)),
                    last_poll_ended: Some(ts(101, 600_000_000)),
                    busy_time: Some(dur(0, 250_000_000)),
                }),
                self_wakes: 6,
                scheduled_time: Some(dur(0, 50_000_000)),
            },
        );
        Update {
            now: Some(ts(102, 0)),
            new_metadata: Some(RegisterMetadata {
                metadata: vec![register_metadata::NewMetadata {
                    id: Some(meta_id),
                    metadata: Some(Metadata {
                        name: "runtime.spawn".to_owned(),
                        target: "tokio::task".to_owned(),
                        module_path: "app::worker".to_owned(),
                        location: Some(Location {
                            file: Some("src/worker.rs".to_owned()),
                            module_path: Some("app::worker".to_owned()),
                            line: Some(42),
                            column: Some(5),
                        }),
                        kind: 0,
                        level: 4,
                        field_names: vec!["task.name".to_owned()],
                    }),
                }],
            }),
            task_update: Some(TaskUpdate {
                new_tasks: vec![Task {
                    id: Some(task_id),
                    metadata: Some(meta_id),
                    kind: 0,
                    fields: vec![Field {
                        name: Some(field::Name::NameIdx(0)),
                        value: Some(field::Value::StrVal("http_handler".to_owned())),
                        metadata_id: Some(meta_id),
                    }],
                    parents: Vec::new(),
                    location: None,
                }],
                stats_update,
                dropped_events: 3,
            }),
            resource_update: Some(ResourceUpdate {
                new_resources: vec![Resource {
                    id: Some(res_id),
                    metadata: Some(meta_id),
                    concrete_type: "tokio::sync::Mutex".to_owned(),
                    kind: Some(resource::Kind {
                        kind: Some(resource::kind::Kind::Other("Mutex".to_owned())),
                    }),
                    location: None,
                    parent_resource_id: None,
                    is_internal: false,
                }],
                stats_update: HashMap::new(),
                new_poll_ops: vec![PollOp {
                    metadata: Some(meta_id),
                    resource_id: Some(res_id),
                    name: "acquire".to_owned(),
                    task_id: Some(task_id),
                    async_op_id: None,
                    is_ready: true,
                }],
                dropped_events: 1,
            }),
            async_op_update: None,
        }
    }

    #[test]
    fn aggregator_decodes_metadata_tasks_stats_resources_and_warnings() {
        let mut agg = ConsoleAggregator::new("http://127.0.0.1:6669".to_owned());
        agg.apply(&sample_update());
        let summary = agg.finish(2000);

        assert_eq!(summary.updates_received, 1);
        assert_eq!(summary.dropped_events, 4);
        assert_eq!(summary.total_tasks_observed, 1);
        assert_eq!(summary.active_tasks, 1);
        assert_eq!(summary.completed_tasks, 0);

        let task = &summary.tasks[0];
        assert_eq!(task.id, 7);
        assert_eq!(task.name.as_deref(), Some("http_handler"));
        assert_eq!(task.spawn_location.as_deref(), Some("src/worker.rs:42:5"));
        assert_eq!(task.state, AsyncTaskState::Scheduled);
        assert_eq!(task.polls, 12);
        assert_eq!(task.busy_ns, 250_000_000);
        assert_eq!(task.scheduled_ns, 50_000_000);
        assert_eq!(task.total_ns, 2_000_000_000);
        assert_eq!(task.idle_ns, 1_700_000_000);
        assert_eq!(task.wakes, 10);
        assert_eq!(task.self_wakes, 6);

        assert_eq!(summary.resources.len(), 1);
        assert_eq!(summary.resources[0].kind, "Mutex");
        assert_eq!(summary.resources[0].total_ops, 1);
        assert!(summary.warnings.iter().any(|w| w.code == "self_wakes"));
    }

    #[test]
    fn unfinished_poll_counts_once_through_last_update() {
        let mut agg = ConsoleAggregator::default();
        let mut update = sample_update();
        let stats = update
            .task_update
            .as_mut()
            .unwrap()
            .stats_update
            .get_mut(&7)
            .unwrap();
        let poll = stats.poll_stats.as_mut().unwrap();
        poll.last_poll_started = Some(ts(101, 750_000_000));
        agg.apply(&update);
        agg.apply(&Update {
            now: Some(ts(103, 0)),
            ..Update::default()
        });
        let summary = agg.finish(3000);
        let task = &summary.tasks[0];
        assert_eq!(task.busy_ns, 1_500_000_000);
        assert_eq!(task.idle_ns, 1_450_000_000);
        assert_eq!(task.ranking_ns(), 1_550_000_000);
        assert!(summary.folded_busy_stacks().ends_with(" 1500000000\n"));
    }

    struct FakeInstrument(Vec<Update>);

    struct OnceVec<T>(std::vec::IntoIter<T>);

    impl<T: Unpin> tonic::codegen::tokio_stream::Stream for OnceVec<T> {
        type Item = T;
        fn poll_next(
            mut self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.0.next())
        }
    }

    #[tonic::async_trait]
    impl Instrument for FakeInstrument {
        type WatchUpdatesStream = Pin<
            Box<
                dyn tonic::codegen::tokio_stream::Stream<Item = Result<Update, Status>>
                    + Send
                    + 'static,
            >,
        >;
        type WatchTaskDetailsStream = Pin<
            Box<
                dyn tonic::codegen::tokio_stream::Stream<Item = Result<TaskDetails, Status>>
                    + Send
                    + 'static,
            >,
        >;
        type WatchStateStream = Pin<
            Box<
                dyn tonic::codegen::tokio_stream::Stream<Item = Result<State, Status>>
                    + Send
                    + 'static,
            >,
        >;

        async fn watch_updates(
            &self,
            _request: Request<InstrumentRequest>,
        ) -> Result<Response<Self::WatchUpdatesStream>, Status> {
            let items: Vec<Result<Update, Status>> = self.0.clone().into_iter().map(Ok).collect();
            Ok(Response::new(Box::pin(OnceVec(items.into_iter()))))
        }

        async fn watch_task_details(
            &self,
            _request: Request<TaskDetailsRequest>,
        ) -> Result<Response<Self::WatchTaskDetailsStream>, Status> {
            Err(Status::unimplemented("unused"))
        }

        async fn watch_state(
            &self,
            _request: Request<StateRequest>,
        ) -> Result<Response<Self::WatchStateStream>, Status> {
            Err(Status::unimplemented("unused"))
        }

        async fn pause(
            &self,
            _request: Request<PauseRequest>,
        ) -> Result<Response<PauseResponse>, Status> {
            Ok(Response::new(PauseResponse {}))
        }

        async fn resume(
            &self,
            _request: Request<ResumeRequest>,
        ) -> Result<Response<ResumeResponse>, Status> {
            Ok(Response::new(ResumeResponse {}))
        }
    }

    #[test]
    fn backend_attaches_to_grpc_endpoint_and_writes_artifacts() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();

        let server_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let tokio_listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let incoming = tonic::transport::server::TcpIncoming::from(tokio_listener);
                let service = FakeInstrument(vec![sample_update()]);
                Server::builder()
                    .add_service(InstrumentServer::new(service))
                    .serve_with_incoming_shutdown(incoming, async move {
                        while rx.try_recv().is_err() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
            });
        });

        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("tokio-run");
        let request = ProfileRequest {
            kind: crate::cli::ProfileKind::Async,
            command: Vec::new(),
            out_dir: out.clone(),
            name: Some("grpc-test".to_owned()),
            json: false,
            symbols: true,
            symbolizer: crate::symbols::SymbolizerKind::RustAddr2line,
            frequency: 997,
            event: crate::cli::PerfEvent::Default,
            call_graph: crate::cli::PerfCallGraph::Dwarf,
            pid: None,
            tids: Vec::new(),
            threads_of_pid: None,
            duration_secs: 5,
            offcpu_method: None,
            async_backend: Some(crate::cli::AsyncBackendChoice::TokioConsole),
            tokio_console_addr: Some(format!("http://{addr}")),
        };

        let result = TokioConsoleBackend::new().profile(&request).unwrap();
        let _ = tx.send(());
        server_thread.join().unwrap();

        assert_eq!(result.manifest.requested_backend, BackendName::TokioConsole);
        assert_eq!(result.manifest.actual_backend, BackendName::TokioConsole);
        assert_eq!(result.manifest.fallback_reason, None);
        assert_eq!(result.manifest.record_target, "endpoint");
        assert_eq!(result.manifest.exit_status, None);
        assert_eq!(result.completion.exit_code().unwrap(), 0);
        assert!(out.join("profile.raw.tokio-console.jsonl").is_file());

        let summary_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out.join("summary.json")).unwrap())
                .unwrap();
        assert_eq!(summary_json["runtime"], "tokio");
        assert_eq!(summary_json["scope"], "tasks");
        assert_eq!(summary_json["tasks"][0]["name"], "http_handler");
        assert_eq!(summary_json["tasks"][0]["polls"], 12);

        let summary_txt = std::fs::read_to_string(out.join("summary.txt")).unwrap();
        assert!(summary_txt.contains("http_handler"));
        assert!(summary_txt.contains("src/worker.rs:42:5"));

        let graph = result.layout.flamegraph_svg();
        std::fs::remove_file(&graph).unwrap();
        std::fs::create_dir(&graph).unwrap();
        let summary: AsyncTaskSummary = serde_json::from_value(summary_json).unwrap();
        let mut paths = Vec::new();
        assert!(
            write_task_flamegraph_artifacts(&request, &result.layout, &summary, &mut paths)
                .is_err()
        );
        assert!(result.layout.stacks_tasks_busy_folded().is_file());
        assert!(!paths.contains(&graph));
    }

    #[test]
    fn unchanged_idle_task_advances_idle_ns_and_counts_async_op_drops() {
        let mut agg = ConsoleAggregator::new("http://127.0.0.1:6669".to_owned());
        agg.apply(&sample_update());
        agg.apply(&Update {
            now: Some(ts(112, 0)),
            task_update: None,
            resource_update: None,
            async_op_update: Some(console_api::async_ops::AsyncOpUpdate {
                new_async_ops: Vec::new(),
                stats_update: HashMap::new(),
                dropped_events: 5,
            }),
            new_metadata: None,
        });
        let summary = agg.finish(10_000);
        assert_eq!(summary.dropped_events, 9);
        assert_eq!(summary.tasks[0].total_ns, 12_000_000_000);
        assert_eq!(summary.tasks[0].idle_ns, 11_700_000_000);
    }

    #[test]
    fn zero_update_attach_exits_nonzero_with_unobserved_exit_status() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();

        let server_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let tokio_listener = tokio::net::TcpListener::from_std(listener).unwrap();
                let incoming = tonic::transport::server::TcpIncoming::from(tokio_listener);
                let service = FakeInstrument(Vec::new());
                Server::builder()
                    .add_service(InstrumentServer::new(service))
                    .serve_with_incoming_shutdown(incoming, async move {
                        while rx.try_recv().is_err() {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap();
            });
        });

        let root = tempfile::tempdir().unwrap();
        let request = ProfileRequest {
            kind: crate::cli::ProfileKind::Async,
            command: Vec::new(),
            out_dir: root.path().join("empty-tokio-run"),
            name: None,
            json: false,
            symbols: true,
            symbolizer: crate::symbols::SymbolizerKind::RustAddr2line,
            frequency: 997,
            event: crate::cli::PerfEvent::Default,
            call_graph: crate::cli::PerfCallGraph::Dwarf,
            pid: None,
            tids: Vec::new(),
            threads_of_pid: None,
            duration_secs: 5,
            offcpu_method: None,
            async_backend: Some(crate::cli::AsyncBackendChoice::TokioConsole),
            tokio_console_addr: Some(format!("http://{addr}")),
        };

        let result = TokioConsoleBackend::new().profile(&request).unwrap();
        let _ = tx.send(());
        server_thread.join().unwrap();

        assert_eq!(result.manifest.exit_status, None);
        assert_eq!(result.completion.exit_code().unwrap(), 1);
        assert_ne!(
            std::fs::read_to_string(result.layout.tool_errors_log())
                .unwrap()
                .trim(),
            ""
        );
    }

    #[test]
    fn disconnect_classifier_rejects_protocol_and_internal_errors() {
        assert!(!is_clean_stream_disconnect(
            1,
            tonic::Code::Internal,
            "connection reset",
            true,
            false
        ));
        assert!(!is_clean_stream_disconnect(
            1,
            tonic::Code::Unknown,
            "h2 protocol error: error reading a body from connection",
            false,
            true
        ));
        assert!(!is_clean_stream_disconnect(
            0,
            tonic::Code::Unavailable,
            "broken pipe",
            true,
            false
        ));
        assert!(is_clean_stream_disconnect(
            2,
            tonic::Code::Unknown,
            "broken pipe",
            false,
            true
        ));
        assert!(!is_clean_stream_disconnect(
            2,
            tonic::Code::Unavailable,
            "application unavailable",
            true,
            false
        ));
        assert!(is_clean_stream_disconnect(
            2,
            tonic::Code::Unavailable,
            "connection reset",
            true,
            false
        ));
    }

    #[test]
    fn socket_addr_eq_rejects_distinct_loopback_and_accepts_ipv4_mapped() {
        let a: std::net::SocketAddr = "127.0.0.1:6669".parse().unwrap();
        let b: std::net::SocketAddr = "127.0.0.2:6669".parse().unwrap();
        let c: std::net::SocketAddr = "[::ffff:127.0.0.1]:6669".parse().unwrap();
        let d: std::net::SocketAddr = "[::]:6669".parse().unwrap();
        assert!(socket_addr_eq(a, a));
        assert!(!socket_addr_eq(a, b));
        assert!(socket_addr_eq(a, c));
        assert!(!socket_addr_eq(a, d));
    }

    #[test]
    fn duration_limited_launch_overrides_zero_exit_code() {
        let outcome = StreamOutcome {
            stream_error: None,
            duration_limited: true,
            cancellation_signal: None,
            exit_status: None,
        };
        let (completion, exit_status) = build_capture_completion(true, &outcome, false, Some(0));
        assert_eq!(completion.workload, WorkloadOutcome::DurationLimited);
        assert_eq!(exit_status, Some(0));
    }

    #[test]
    fn endpoint_check_rejects_occupied_localhost_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let endpoint = AsyncEndpoint::Tcp(format!("http://localhost:{port}"));
        let err = ensure_tcp_endpoint_available(&endpoint).expect_err("occupied port must fail");
        assert!(err.to_string().contains("already"));
        drop(listener);
    }

    #[cfg(unix)]
    #[test]
    fn owned_child_kills_descendant_after_leader_exits() {
        let root = tempfile::tempdir().unwrap();
        let pid_file = root.path().join("child.pid");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.args([
                "-c",
                "sleep 30 & echo $! > \"$1\"; exit 0",
                "sh",
                pid_file.to_str().unwrap(),
            ])
            .process_group(0)
            .kill_on_drop(true);
            let child = cmd.spawn().unwrap();
            let mut owned = OwnedChild::new(child, None);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !owned.try_wait().unwrap() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            while !pid_file.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(owned.leader_exited, "leader should have exited");
            let descendant_pid: i32 = std::fs::read_to_string(&pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            owned.terminate_and_wait().await;
            let wait_deadline = Instant::now() + Duration::from_secs(2);
            let mut alive = true;
            while Instant::now() < wait_deadline {
                // SAFETY: kill(pid, 0) checks liveness without sending a signal.
                if unsafe { libc::kill(descendant_pid, 0) } != 0 {
                    alive = false;
                    break;
                }
                #[cfg(target_os = "linux")]
                if let Ok(stat) = std::fs::read_to_string(format!("/proc/{descendant_pid}/stat"))
                    && let Some((_, after_comm)) = stat.rsplit_once(')')
                    && after_comm.split_whitespace().next() == Some("Z")
                {
                    alive = false;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(!alive, "descendant pid {descendant_pid} survived cleanup");
        });
    }
}
