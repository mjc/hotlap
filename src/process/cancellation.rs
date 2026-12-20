use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::marker::PhantomData;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

#[derive(Default)]
struct Counters {
    first: AtomicI32,
    signals: AtomicUsize,
}

struct State {
    counters: Arc<Counters>,
    handlers: Vec<signal_hook::SigId>,
}

impl Drop for State {
    fn drop(&mut self) {
        for handler in self.handlers.drain(..) {
            signal_hook::low_level::unregister(handler);
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Weak<State>> = const { RefCell::new(Weak::new()) };
}

/// Keeps cancellation handlers installed through preflight and final output.
/// Nested scopes on the calling thread share the first cancellation cause.
pub struct CancellationScope {
    state: Arc<State>,
    thread: PhantomData<Rc<()>>,
}

impl CancellationScope {
    /// Installs signal handlers before any owned process can be started.
    ///
    /// # Errors
    /// Returns an error if signal handler installation fails.
    pub fn enter() -> io::Result<Self> {
        if let Some(state) = CURRENT.with(|current| current.borrow().upgrade()) {
            return Ok(Self {
                state,
                thread: PhantomData,
            });
        }
        let mut state = State {
            counters: Arc::new(Counters::default()),
            handlers: Vec::new(),
        };
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let counters = Arc::clone(&state.counters);
            // SAFETY: Only lock-free atomic operations run in the handler.
            // `State::drop` unregisters installed handlers on partial failure
            // and when the last `CancellationScope` sharing `state` drops.
            let handler = unsafe {
                signal_hook::low_level::register(signal, move || {
                    let _ = counters.first.compare_exchange(
                        0,
                        signal,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    );
                    counters.signals.fetch_add(1, Ordering::SeqCst);
                })
            }?;
            state.handlers.push(handler);
        }
        let state = Arc::new(state);
        CURRENT.with(|current| *current.borrow_mut() = Arc::downgrade(&state));
        Ok(Self {
            state,
            thread: PhantomData,
        })
    }

    #[must_use]
    pub fn signal(&self) -> Option<i32> {
        match self.state.counters.first.load(Ordering::SeqCst) {
            0 => None,
            signal => Some(signal),
        }
    }

    #[must_use]
    pub fn exit_code(&self) -> Option<u8> {
        self.signal()
            .and_then(|signal| u8::try_from(128 + signal).ok())
    }

    pub(super) fn repeated(&self) -> bool {
        self.state.counters.signals.load(Ordering::SeqCst) > 1
    }
}

pub(super) fn signal() -> Option<i32> {
    CURRENT.with(|current| {
        current.borrow().upgrade().and_then(|state| {
            let signal = state.counters.first.load(Ordering::SeqCst);
            (signal != 0).then_some(signal)
        })
    })
}

pub(super) fn repeated() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .upgrade()
            .is_some_and(|state| state.counters.signals.load(Ordering::SeqCst) > 1)
    })
}

struct SignalMask(libc::sigset_t);

impl SignalMask {
    fn block_ttou() -> io::Result<Self> {
        let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        let mut previous = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: `mask` is valid writable storage for `sigemptyset` to initialize.
        if unsafe { libc::sigemptyset(mask.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mask` was initialized by `sigemptyset` and `SIGTTOU` is a valid signal.
        if unsafe { libc::sigaddset(mask.as_mut_ptr(), libc::SIGTTOU) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mask` is initialized and `previous` is valid writable storage.
        let result =
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, mask.as_ptr(), previous.as_mut_ptr()) };
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        // SAFETY: Successful `pthread_sigmask` initialized `previous`.
        Ok(Self(unsafe { previous.assume_init() }))
    }
}

impl Drop for SignalMask {
    fn drop(&mut self) {
        // SAFETY: Restore this thread's valid saved mask, not a global handler.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const self.0, std::ptr::null_mut())
        };
    }
}

pub(crate) struct TerminalForeground {
    terminal: OwnedFd,
    original: rustix::process::Pid,
    child: rustix::process::Pid,
    modes: rustix::termios::Termios,
    active: bool,
}

impl TerminalForeground {
    pub(crate) fn handoff(child: rustix::process::Pid) -> io::Result<Option<Self>> {
        use rustix::termios::{tcgetattr, tcgetpgrp, tcsetpgrp};

        let original = rustix::process::getpgrp();
        if tcgetpgrp(io::stdin()).ok() != Some(original) {
            return Ok(None);
        }
        let terminal = io::stdin().as_fd().try_clone_to_owned()?;
        let _mask = SignalMask::block_ttou()?;
        // Recheck after blocking SIGTTOU: never take another group's terminal.
        if tcgetpgrp(&terminal).ok() != Some(original) {
            return Ok(None);
        }
        let modes = tcgetattr(&terminal)?;
        if tcgetpgrp(&terminal).ok() != Some(original) {
            return Ok(None);
        }
        tcsetpgrp(&terminal, child)?;
        Ok(Some(Self {
            terminal,
            original,
            child,
            modes,
            active: true,
        }))
    }

    pub(crate) fn restore(&mut self) -> io::Result<()> {
        use rustix::termios::{OptionalActions, tcgetpgrp, tcsetattr, tcsetpgrp};

        if !self.active {
            return Ok(());
        }
        let _mask = SignalMask::block_ttou()?;
        // Restore only if nobody else acquired foreground while the child pinned its group.
        if tcgetpgrp(&self.terminal).ok() == Some(self.child) {
            // Restore saved modes while the child still owns foreground,
            // with SIGTTOU blocked. OptionalActions::Now neither waits for nor discards I/O.
            tcsetattr(&self.terminal, OptionalActions::Now, &self.modes)?;
            // Recheck foreground ownership after restoring modes so another owner
            // keeps foreground if it acquired it.
            if tcgetpgrp(&self.terminal).ok() == Some(self.child) {
                tcsetpgrp(&self.terminal, self.original)?;
            }
        }
        self.active = false;
        Ok(())
    }
}

impl Drop for TerminalForeground {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Cancellation-aware output for the executable's owned stdout/stderr fds.
/// Arbitrary user-provided `Write` implementations cannot promise this bound.
pub struct CliWriter(File);

impl CliWriter {
    #[must_use]
    pub fn new(fd: OwnedFd) -> Self {
        Self(File::from(fd))
    }

    /// Duplicates stdout without changing its file-status flags.
    ///
    /// # Errors
    /// Returns an error if the descriptor cannot be duplicated.
    pub fn stdout() -> io::Result<Self> {
        io::stdout().as_fd().try_clone_to_owned().map(Self::new)
    }

    /// Duplicates stderr without changing its file-status flags.
    ///
    /// # Errors
    /// Returns an error if the descriptor cannot be duplicated.
    pub fn stderr() -> io::Result<Self> {
        io::stderr().as_fd().try_clone_to_owned().map(Self::new)
    }
}

struct FileFlags<'a> {
    fd: BorrowedFd<'a>,
    previous: rustix::fs::OFlags,
}

impl<'a> FileFlags<'a> {
    fn nonblocking(fd: BorrowedFd<'a>) -> io::Result<Self> {
        let previous = rustix::fs::fcntl_getfl(fd)?;
        rustix::fs::fcntl_setfl(fd, previous | rustix::fs::OFlags::NONBLOCK)?;
        Ok(Self { fd, previous })
    }
}

impl Drop for FileFlags<'_> {
    fn drop(&mut self) {
        let _ = rustix::fs::fcntl_setfl(self.fd, self.previous);
    }
}

fn check_output_cancellation() -> io::Result<()> {
    if signal().is_some() {
        // Interrupted would be silently retried by Write::write_all.
        Err(io::Error::other("output cancelled"))
    } else {
        Ok(())
    }
}

impl io::Write for CliWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        check_output_cancellation()?;
        // dup shares file-status flags. Change them only during a CLI write,
        // never throughout recording when workloads may inherit stdout.
        let _flags = FileFlags::nonblocking(self.0.as_fd())?;
        let chunk = &bytes[..bytes.len().min(65536)];
        let timeout = rustix::event::Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        };
        loop {
            check_output_cancellation()?;
            match (&self.0).write(chunk) {
                Ok(count) => return Ok(count),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
            let mut descriptors = [rustix::event::PollFd::new(
                &self.0,
                rustix::event::PollFlags::OUT,
            )];
            if let Err(error) = rustix::event::poll(&mut descriptors, Some(&timeout))
                && error != rustix::io::Errno::INTR
            {
                return Err(error.into());
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        check_output_cancellation()
    }
}
