use std::time::{Duration, Instant};

const DEFAULT_KILL_WAIT: Duration = Duration::from_millis(100);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateOutcome {
    Terminated,
    AlreadyDead,
    IdentityMismatch,
    NotGroupLeader,
}

pub fn checked_pid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 1)
}

pub fn parse_proc_stat_state_and_starttime(stat: &str) -> Option<(char, u64)> {
    let close_paren = stat.rfind(')')?;
    let after = stat.get(close_paren + 2..)?;
    let parts: Vec<&str> = after.split_whitespace().collect();
    let state = parts.first()?.chars().next()?;
    let start_ticks = parts.get(19)?.parse::<u64>().ok()?;
    Some((state, start_ticks))
}

#[cfg(target_os = "linux")]
fn read_proc_state_and_starttime(pid: u32) -> Option<(char, u64)> {
    let content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_state_and_starttime(&content)
}

#[cfg(not(target_os = "linux"))]
fn read_proc_state_and_starttime(_pid: u32) -> Option<(char, u64)> {
    None
}

pub fn process_start_ticks(pid: u32) -> Option<u64> {
    checked_pid(pid)?;
    read_proc_state_and_starttime(pid).map(|(_, ticks)| ticks)
}

pub fn is_pid_alive(pid: u32) -> bool {
    let Some(raw) = checked_pid(pid) else {
        return false;
    };
    if let Some((state, _)) = read_proc_state_and_starttime(pid)
        && state == 'Z'
    {
        return false;
    }
    (unsafe { libc::kill(raw, 0) }) == 0
}

pub fn matches_process_identity(pid: u32, expected_start_ticks: Option<u64>) -> bool {
    if !is_pid_alive(pid) {
        return false;
    }
    let Some(expected) = expected_start_ticks else {
        return true;
    };
    #[cfg(target_os = "linux")]
    {
        process_start_ticks(pid) == Some(expected)
    }
    #[cfg(not(target_os = "linux"))]
    {
        process_start_ticks(pid).is_none_or(|actual| actual == expected)
    }
}

pub fn is_process_group_leader(pid: u32) -> bool {
    let Some(raw) = checked_pid(pid) else {
        return false;
    };
    (unsafe { libc::getpgid(raw) }) == raw
}

pub fn terminate_process_group(
    pid: u32,
    expected_start_ticks: Option<u64>,
    grace: Duration,
) -> anyhow::Result<TerminateOutcome> {
    let raw = checked_pid(pid).ok_or_else(|| anyhow::anyhow!("invalid session PID: {pid}"))?;
    if !is_pid_alive(pid) {
        return Ok(TerminateOutcome::AlreadyDead);
    }
    if !matches_process_identity(pid, expected_start_ticks) {
        return Ok(TerminateOutcome::IdentityMismatch);
    }
    if !is_process_group_leader(pid) {
        return Ok(TerminateOutcome::NotGroupLeader);
    }

    if unsafe { libc::kill(-raw, libc::SIGTERM) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(TerminateOutcome::AlreadyDead);
        }
        return Err(err.into());
    }

    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if !matches_process_identity(pid, expected_start_ticks) {
            return Ok(TerminateOutcome::Terminated);
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    if matches_process_identity(pid, expected_start_ticks) && is_process_group_leader(pid) {
        if unsafe { libc::kill(-raw, libc::SIGKILL) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(err.into());
            }
        }
        let kill_deadline = Instant::now() + DEFAULT_KILL_WAIT;
        while Instant::now() < kill_deadline {
            if !matches_process_identity(pid, expected_start_ticks) {
                break;
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    Ok(TerminateOutcome::Terminated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    #[test]
    fn parse_proc_stat_handles_comm_with_spaces_and_parens() {
        let mut rest: Vec<String> = (0..25).map(|i| i.to_string()).collect();
        rest[0] = "S".to_string();
        rest[19] = "987654321".to_string();
        let line = format!("4242 (my (tricky) worker) {}", rest.join(" "));
        assert_eq!(
            parse_proc_stat_state_and_starttime(&line),
            Some(('S', 987654321))
        );
    }

    #[test]
    fn process_probe_rejects_invalid_pids() {
        assert!(!is_pid_alive(0));
        assert!(!is_pid_alive(1));
        assert!(!is_pid_alive(u32::MAX));
        assert!(is_pid_alive(std::process::id()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn current_process_has_start_ticks_and_matches_identity() {
        let pid = std::process::id();
        let ticks = process_start_ticks(pid).expect("linux /proc stat ticks");
        assert!(matches_process_identity(pid, Some(ticks)));
        assert!(!matches_process_identity(pid, Some(ticks.wrapping_add(1))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mismatched_start_ticks_never_signals_live_process_group() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let actual_ticks = process_start_ticks(pid).expect("child start ticks");

        let outcome = terminate_process_group(
            pid,
            Some(actual_ticks.wrapping_add(1)),
            Duration::from_millis(50),
        )
        .expect("terminate check");
        assert_eq!(outcome, TerminateOutcome::IdentityMismatch);
        assert!(is_pid_alive(pid), "child must not be killed on mismatch");

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn terminates_matching_process_group_leader() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let ticks = process_start_ticks(pid);

        // Spawn a background reaper thread so child transitions cleanly out of zombie state.
        let waiter = std::thread::spawn(move || child.wait());
        let outcome =
            terminate_process_group(pid, ticks, Duration::from_millis(300)).expect("terminate");
        assert_eq!(outcome, TerminateOutcome::Terminated);
        let _ = waiter.join().expect("join").expect("wait");
        assert!(!is_pid_alive(pid));
    }
}
