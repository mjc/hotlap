// Platform detection and platform-specific tool expectations.

use std::path::{Path, PathBuf};

pub trait ThreadLister {
    /// Returns thread IDs for a process.
    ///
    /// # Errors
    ///
    /// Returns an error when the platform cannot enumerate threads for `pid`.
    fn thread_ids(&self, pid: u32) -> std::io::Result<Vec<u32>>;
}

#[derive(Clone, Debug)]
pub struct LinuxProcfsThreadLister {
    proc_root: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct UnsupportedThreadLister;

#[cfg(target_os = "linux")]
pub type NativeThreadLister = LinuxProcfsThreadLister;

#[cfg(not(target_os = "linux"))]
pub type NativeThreadLister = UnsupportedThreadLister;

impl LinuxProcfsThreadLister {
    #[must_use]
    pub fn new(proc_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
        }
    }
}

impl Default for LinuxProcfsThreadLister {
    fn default() -> Self {
        Self::new("/proc")
    }
}

impl ThreadLister for LinuxProcfsThreadLister {
    fn thread_ids(&self, pid: u32) -> std::io::Result<Vec<u32>> {
        linux_thread_ids_from_proc(&self.proc_root, pid)
    }
}

impl ThreadLister for UnsupportedThreadLister {
    fn thread_ids(&self, pid: u32) -> std::io::Result<Vec<u32>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("thread listing is unsupported on this platform for pid {pid}"),
        ))
    }
}

/// Reads Linux thread IDs from a procfs root, usually `/proc`.
///
/// # Errors
///
/// Returns an error when the task directory cannot be read or contains no
/// numeric thread IDs.
pub fn linux_thread_ids_from_proc(proc_root: &Path, pid: u32) -> std::io::Result<Vec<u32>> {
    let task_dir = proc_root.join(pid.to_string()).join("task");
    let mut tids = std::fs::read_dir(&task_dir)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
        })
        .collect::<Vec<u32>>();
    tids.sort_unstable();
    if tids.is_empty() {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no thread ids found in {}", task_dir.display()),
        ))
    } else {
        Ok(tids)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub start_ticks: u64,
    pub uid: Option<u32>,
}

impl ProcessIdentity {
    #[must_use]
    pub fn matches_live(&self) -> bool {
        read_process_identity(self.pid).is_some_and(|live| live.start_ticks == self.start_ticks)
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_stat_start_ticks(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(") ")?.1;
    let mut fields = after_comm.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X" | "x") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_status_euid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|rest| rest.split_whitespace().nth(1))
        .and_then(|field| field.parse().ok())
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn read_process_identity(pid: u32) -> Option<ProcessIdentity> {
    if pid == 0 {
        return None;
    }
    let proc_dir = format!("/proc/{pid}");
    let stat = std::fs::read_to_string(format!("{proc_dir}/stat")).ok()?;
    let start_ticks = parse_proc_stat_start_ticks(&stat)?;
    let uid = std::fs::read_to_string(format!("{proc_dir}/status"))
        .ok()
        .and_then(|status| parse_proc_status_euid(&status))
        .or_else(|| {
            std::fs::metadata(proc_dir)
                .ok()
                .map(|metadata| std::os::unix::fs::MetadataExt::uid(&metadata))
        });
    Some(ProcessIdentity {
        pid,
        start_ticks,
        uid,
    })
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn read_process_identity(pid: u32) -> Option<ProcessIdentity> {
    let _ = pid;
    None
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn read_ptrace_scope() -> Option<u32> {
    std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn read_ptrace_scope() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_start_ticks_with_spaces_and_nested_parens() {
        let stat =
            "123 (my (weird) proc) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 999";
        assert_eq!(parse_proc_stat_start_ticks(stat), Some(424_242));

        let trailing_paren =
            "123 (my (weird) proc)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 1";
        assert_eq!(parse_proc_stat_start_ticks(trailing_paren), Some(987_654));
    }

    #[test]
    fn rejects_invalid_proc_stat() {
        assert_eq!(parse_proc_stat_start_ticks(""), None);
        assert_eq!(
            parse_proc_stat_start_ticks(
                "123 (dead) Z 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 999"
            ),
            None
        );
        assert_eq!(
            parse_proc_stat_start_ticks(
                "123 (dead) X 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 999"
            ),
            None
        );
        assert_eq!(parse_proc_stat_start_ticks("123 (unterminated S 1 2"), None);
        assert_eq!(parse_proc_stat_start_ticks("123 (proc) S 1 2 3"), None);
        let non_numeric = "123 (proc) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 nope 999";
        assert_eq!(parse_proc_stat_start_ticks(non_numeric), None);
    }

    #[test]
    fn parses_effective_uid_from_proc_status() {
        let status = "Name:\tdemo\nUid:\t1000\t1001\t1002\t1003\nGid:\t1000\t1000\t1000\t1000\n";
        assert_eq!(parse_proc_status_euid(status), Some(1001));
        assert_eq!(parse_proc_status_euid("Name:\tdemo\n"), None);
    }

    #[test]
    fn zero_pid_has_no_identity() {
        assert_eq!(read_process_identity(0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_process_identity_matches_current_process() {
        let pid = std::process::id();
        let identity = read_process_identity(pid).expect("current process identity");
        assert_eq!(identity.pid, pid);
        assert!(identity.start_ticks > 0);
        assert!(identity.uid.is_some());
        assert!(identity.matches_live());

        let mismatched = ProcessIdentity {
            start_ticks: identity.start_ticks.wrapping_add(1),
            ..identity
        };
        assert!(!mismatched.matches_live());
    }
}
