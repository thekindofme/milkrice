//! Child processes that run in their own process group (`Command::process_group(0)`), so one
//! `killpg` also takes the children and grandchildren they started. Used for plugins and for the
//! AI CLIs.
use std::io;
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

/// Signal a whole process group. A group that no longer exists is not an error.
pub(crate) fn killpg(pgid: i32, sig: libc::c_int) -> io::Result<()> {
    // 0 and 1 would mean our own group and init's.
    if pgid <= 1 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // SAFETY: plain syscall with integer arguments.
    if unsafe { libc::killpg(pgid, sig) } < 0 {
        let e = io::Error::last_os_error();
        // Darwin answers EPERM, not ESRCH, when every member left is a zombie. The pgid is one
        // our unreaped child leads, so it can't belong to anyone else.
        let gone = e.raw_os_error() == Some(libc::ESRCH) || (cfg!(target_os = "macos") && e.raw_os_error() == Some(libc::EPERM));
        if !gone {
            return Err(e);
        }
    }
    Ok(())
}

/// Whether the child has exited, without reaping it: the group is killed before the leader is
/// reaped, so its pgid can't be reused by an unrelated process in between.
pub(crate) fn exited(pid: i32) -> io::Result<bool> {
    // SAFETY: an all-zero siginfo_t is valid, and waitid only writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let id = libc::id_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `info` is a valid, writable siginfo_t.
    let r = unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    if r < 0 {
        let e = io::Error::last_os_error();
        // Already reaped, so certainly gone.
        return if e.raw_os_error() == Some(libc::ECHILD) { Ok(true) } else { Err(e) };
    }
    // With WNOHANG and no exited child, waitid leaves `info` as it was: zeroed.
    Ok(info.si_signo == libc::SIGCHLD)
}

/// The group a `process_group(0)` child leads.
pub(crate) fn pgid(child: &Child) -> io::Result<i32> {
    i32::try_from(child.id()).map_err(|_| io::Error::other("pid out of range"))
}

/// SIGKILL the child's whole group, then reap the child, giving up after `reap`.
pub(crate) fn kill(child: &mut Child, reap: Duration) -> io::Result<ExitStatus> {
    killpg(pgid(child)?, libc::SIGKILL)?;
    let until = Instant::now() + reap;
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok(s);
        }
        if Instant::now() >= until {
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("process {} not reaped after SIGKILL", child.id())));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    pub(crate) fn group_alive(pgid: i32) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::killpg(pgid, 0) == 0 }
    }

    /// Waits up to 5 s for the group to empty: a killed member is reaped by whoever adopted it.
    pub(crate) fn assert_group_gone(pgid: i32) {
        let until = Instant::now() + Duration::from_secs(5);
        while group_alive(pgid) {
            assert!(Instant::now() < until, "process group {pgid} still has members");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn sh(script: &str) -> Child {
        Command::new("/bin/sh").args(["-c", script]).process_group(0).stdin(Stdio::null()).spawn().unwrap()
    }

    #[test]
    fn exit_is_seen_without_reaping_so_the_group_can_still_be_killed() {
        let mut child = sh("sleep 30 & exit 3");
        let pgid = child.id() as i32;
        let until = Instant::now() + Duration::from_secs(5);
        while !exited(pgid).unwrap() {
            assert!(Instant::now() < until, "exit not seen");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(exited(pgid).unwrap(), "still waitable: not reaped");
        assert!(group_alive(pgid), "the background sleep keeps the group");
        assert_eq!(kill(&mut child, Duration::from_secs(1)).unwrap().code(), Some(3));
        assert_group_gone(pgid);
    }

    #[test]
    fn kill_takes_a_running_leader_and_its_children() {
        let mut child = sh("sleep 30 & sleep 30");
        let pgid = child.id() as i32;
        assert!(!kill(&mut child, Duration::from_secs(1)).unwrap().success());
        assert_group_gone(pgid);
    }

    #[test]
    fn killpg_refuses_our_own_group_and_init() {
        assert!(killpg(0, 0).is_err());
        assert!(killpg(1, 0).is_err());
    }
}
