//! A worker's process group: signalling it and finding out when it is empty.
//!
//! The worker's `sh -c` leads the group (`process_group(0)`), so `pgid` is that
//! shell's pid. The number stays taken while any member exists, zombies
//! included, even after the shell itself is reaped. Once the group is empty the
//! kernel may hand it to an unrelated process, so the first sign of an empty
//! group is remembered and nothing is signalled after it.

use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Debug)]
pub(crate) struct ProcessGroup {
    pub(crate) pgid: i32,
    gone: AtomicBool,
}

impl ProcessGroup {
    pub(crate) fn new(pgid: i32) -> Self {
        Self {
            pgid,
            gone: AtomicBool::new(false),
        }
    }

    /// Sends `signal` to every member (0 only checks that there is one).
    /// Returns `false` once nothing is left to signal.
    // qual:allow(complexity, unsafe) reason: "std has no way to signal a process group"
    pub(crate) fn signal(&self, signal: i32) -> bool {
        if self.gone.load(Ordering::SeqCst) {
            return false;
        }
        // SAFETY: `kill` takes plain integers and touches no memory. A group
        // that still has members keeps its pgid, so this reaches only the
        // worker and its descendants.
        let sent = unsafe { libc::kill(-self.pgid, signal) } == 0;
        if !sent && is_group_gone(&io::Error::last_os_error(), cfg!(target_vendor = "apple")) {
            self.forget();
        }
        !self.gone.load(Ordering::SeqCst)
    }

    /// Whether a member is still running. A zombie isn't: it only waits for its
    /// parent, which may be an init that never reaps. Changes nothing about the
    /// processes.
    pub(crate) fn has_live_member(&self) -> bool {
        // Twice, because a member that forks and exits during the first look
        // can hide its child from it.
        self.signal(0) && !(only_zombies_left(self.pgid) && only_zombies_left(self.pgid))
    }

    /// Never signal this group again.
    pub(crate) fn forget(&self) {
        self.gone.store(true, Ordering::SeqCst);
    }
}

/// Whether a failed `kill(-pgid, ...)` means the group has no live members.
/// Darwin answers EPERM instead of ESRCH while only zombies are left. Elsewhere
/// EPERM means a live member we may not signal.
fn is_group_gone(error: &io::Error, apple: bool) -> bool {
    match error.raw_os_error() {
        Some(libc::ESRCH) => true,
        Some(libc::EPERM) => apple,
        _ => false,
    }
}

/// Whether `/proc` shows members of the group and all of them are zombies.
/// `false` if it shows none: `/proc` may hide other users' processes. Reads no
/// further than the first live member.
#[cfg(target_os = "linux")]
fn only_zombies_left(pgid: i32) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    let mut members = processes
        .flatten()
        .filter(|entry| entry.file_name().as_encoded_bytes()[0].is_ascii_digit())
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("stat")).ok())
        .filter_map(|stat| zombie_in_group(&stat, pgid));
    members.next() == Some(true) && members.all(|zombie| zombie)
}

/// Elsewhere there is no cheap way to tell zombies apart. An init that never
/// reaps is a container problem, and Darwin already reports it as EPERM.
#[cfg(not(target_os = "linux"))]
fn only_zombies_left(_pgid: i32) -> bool {
    false
}

/// Where `num_threads` is in `/proc/<pid>/stat`, counted from the state field
/// that follows the command name.
#[cfg(target_os = "linux")]
const STAT_THREADS: usize = 17;

/// For a `/proc/<pid>/stat` line: `None` if the process isn't in the group,
/// otherwise whether it is a zombie. A process whose main thread exited while
/// other threads run also shows state `Z`, but counts more than one thread.
#[cfg(target_os = "linux")]
fn zombie_in_group(stat: &str, pgid: i32) -> Option<bool> {
    // The command name may contain spaces and parentheses.
    let (_, fields) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = fields.split_whitespace().collect();
    let (state, group) = (fields.first()?, fields.get(2)?);
    let threads = fields.get(STAT_THREADS)?;
    let in_group = group.parse() == Ok(pgid);
    in_group.then_some(matches!(*state, "Z" | "X") && matches!(*threads, "0" | "1"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;

    use super::*;

    #[test]
    fn only_darwin_reads_eperm_as_an_empty_group() {
        let gone = |errno, apple| is_group_gone(&io::Error::from_raw_os_error(errno), apple);
        assert!(gone(libc::ESRCH, false));
        assert!(gone(libc::ESRCH, true));
        assert!(gone(libc::EPERM, true));
        assert!(!gone(libc::EPERM, false));
        assert!(!gone(libc::EINVAL, true));
    }

    /// Not reaping the child keeps its zombie, and so the group, around.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_group_of_zombies_has_no_live_member() {
        let mut child = spawn_group("exit 0");
        let group = ProcessGroup::new(child.id() as i32);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while group.has_live_member() {
            assert!(
                std::time::Instant::now() < deadline,
                "zombie counts as live"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.wait().expect("reap");
    }

    /// Stands in for pgid reuse: the number is valid again, but not ours.
    #[test]
    fn a_group_that_was_empty_once_is_never_signalled_again() {
        let mut child = spawn_group("exec sleep 1000");
        let group = ProcessGroup::new(child.id() as i32);
        assert!(group.has_live_member());
        group.forget();
        assert!(!group.signal(libc::SIGKILL));
        assert!(!group.has_live_member());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(child.try_wait().expect("wait").is_none(), "was signalled");
        child.kill().expect("kill");
        child.wait().expect("reap");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_state_and_group_past_an_awkward_command_name() {
        let stat = |state: &str, threads: u32| {
            format!("7 (a) b (c) {state} 1 42 42 0 -1 4 0 0 0 0 0 0 0 0 20 0 {threads} 0 9 0 0")
        };
        assert_eq!(zombie_in_group(&stat("Z", 1), 42), Some(true));
        assert_eq!(zombie_in_group(&stat("Z", 3), 42), Some(false));
        assert_eq!(zombie_in_group(&stat("S", 1), 42), Some(false));
        assert_eq!(zombie_in_group(&stat("Z", 1), 43), None);
    }

    fn spawn_group(script: &str) -> std::process::Child {
        std::process::Command::new("sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .expect("spawn sh")
    }
}
