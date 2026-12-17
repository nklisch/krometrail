//! Owned child/process-group lifecycle.

use std::{
    io,
    process::{Child, Command},
    time::Duration,
};
use thiserror::Error;

/// Reported by a child that observed its launcher die inside the fork/exec window. It never
/// reaches an agent: the launcher that would have read it is already gone.
#[cfg(target_os = "linux")]
const EXIT_ORPHANED_BEFORE_EXEC: libc::c_int = 127;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SanitizedProcessExit {
    Code(i32),
    Signaled,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessTermination {
    pub exit: SanitizedProcessExit,
}

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("process spawn failed")]
    SpawnFailed,
    #[error("process termination failed")]
    TerminationFailed,
    #[error("process termination timed out")]
    Timeout,
}

/// The sole authority for terminating a managed browser tree.
pub struct ManagedChromeProcess {
    child: Option<Child>,
    display: Option<Box<Self>>,
    authority: Option<tempfile::NamedTempFile>,
    desktop: Option<super::display::NcuDesktop>,
    pid: u32,
    /// The PGID captured after spawning an isolated child. `None` means the child was supplied
    /// externally (or process-group setup was unavailable), so only its direct `Child` may be
    /// signaled.
    process_group: Option<u32>,
}

impl ManagedChromeProcess {
    pub fn spawn(command: &mut Command) -> Result<Self, ProcessError> {
        Self::configure_process_group(command);
        let child = command.spawn().map_err(|_| ProcessError::SpawnFailed)?;
        let pid = child.id();
        let process_group = owned_process_group(pid);
        Ok(Self {
            child: Some(child),
            display: None,
            authority: None,
            desktop: None,
            pid,
            process_group,
        })
    }

    #[cfg(test)]
    pub(crate) fn from_child(child: Child) -> Self {
        let pid = child.id();
        Self {
            child: Some(child),
            display: None,
            authority: None,
            desktop: None,
            pid,
            process_group: None,
        }
    }

    pub(super) fn ncu(desktop: super::display::NcuDesktop, pid: u32) -> Self {
        Self {
            child: None,
            display: None,
            authority: None,
            desktop: Some(desktop),
            pid,
            process_group: None,
        }
    }

    #[cfg(feature = "cdpkit-transport")]
    pub(crate) fn desktop_activity(
        &self,
    ) -> Option<tokio::sync::watch::Sender<tokio::time::Instant>> {
        self.desktop.as_ref().map(|d| d.activity.clone())
    }

    pub(super) fn own_display(
        &mut self,
        display: Self,
        authority: Option<tempfile::NamedTempFile>,
    ) {
        self.display = Some(Box::new(display));
        self.authority = authority;
    }

    pub(super) fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.as_mut()?.stderr.take()
    }

    pub fn child_id(&self) -> u32 {
        self.pid
    }

    pub fn is_alive(&mut self) -> bool {
        if self.desktop.is_some() {
            return true;
        }
        self.child
            .as_mut()
            .is_some_and(|child| child.try_wait().ok().flatten().is_none())
    }

    /// Takes an already-observed child exit without awaiting or exposing the platform status.
    #[cfg(feature = "cdpkit-transport")]
    pub(crate) fn termination_if_exited(&mut self) -> Option<ProcessTermination> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                // A browser can leave helpers behind even on natural exit. Reuse the same
                // ownership-checked force path before removing the process guard from supervision.
                let cleanup_complete = self.force_kill_now();
                if !cleanup_complete {
                    tracing::error!(
                        event = "browser.process.group_cleanup_incomplete",
                        failure_stage = "natural_exit_cleanup",
                        error_code = krometrail_core::ErrorCode::ShutdownIncomplete.as_str(),
                        "managed browser helpers remain after leader exit"
                    );
                }
                Some(ProcessTermination {
                    exit: sanitize_exit(status),
                })
            }
            _ => None,
        }
    }

    /// Waits for the managed child without exposing raw ExitStatus or source details.
    pub async fn wait_for_termination(&mut self) -> Result<ProcessTermination, ProcessError> {
        loop {
            let Some(child) = self.child.as_mut() else {
                return Err(ProcessError::TerminationFailed);
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !self.force_kill_now() {
                        return Err(ProcessError::TerminationFailed);
                    }
                    return Ok(ProcessTermination {
                        exit: sanitize_exit(status),
                    });
                }
                Ok(None) => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(_) => return Err(ProcessError::TerminationFailed),
            }
        }
    }

    /// Gracefully asks the browser leader to exit so Chromium can flush cookies, storage, and
    /// profile state through its NetworkService helper before helper processes exit. Escalates to
    /// the isolated process group only after the leader exits (to reap straggler helpers) or if
    /// the grace period expires.
    pub async fn terminate(&mut self, grace: Duration) -> Result<ProcessTermination, ProcessError> {
        self.terminate_with_close_pending(grace, false).await
    }

    /// Like [`Self::terminate`], optionally giving an already-dispatched CDP `Browser.close`
    /// command a chance to exit the browser leader cleanly before signaling it.
    pub async fn terminate_with_close_pending(
        &mut self,
        grace: Duration,
        close_already_requested: bool,
    ) -> Result<ProcessTermination, ProcessError> {
        // Chrome and its helpers must release X11 before the compositor exits.
        if self.display.is_some() {
            let deadline = tokio::time::Instant::now() + grace;
            let browser = self
                .terminate_one(grace * 2 / 3, close_already_requested)
                .await?;
            if let Some(mut display) = self.display.take() {
                display
                    .terminate_one(
                        deadline.saturating_duration_since(tokio::time::Instant::now()),
                        false,
                    )
                    .await?;
            }
            return Ok(browser);
        }
        self.terminate_one(grace, close_already_requested).await
    }

    async fn terminate_one(
        &mut self,
        grace: Duration,
        close_already_requested: bool,
    ) -> Result<ProcessTermination, ProcessError> {
        if let Some(mut desktop) = self.desktop.take() {
            let destroyed = tokio::task::spawn_blocking(move || desktop.destroy())
                .await
                .unwrap_or(false);
            return destroyed
                .then_some(ProcessTermination {
                    exit: SanitizedProcessExit::Unknown,
                })
                .ok_or(ProcessError::TerminationFailed);
        }
        let deadline = tokio::time::Instant::now() + grace;
        if self.child.is_none() {
            self.finish_group_termination(deadline, grace).await?;
            return Ok(ProcessTermination {
                exit: SanitizedProcessExit::Unknown,
            });
        }

        let mut leader_signaled = false;
        let term_at = if close_already_requested {
            tokio::time::Instant::now() + (grace / 2).min(Duration::from_millis(1500))
        } else {
            tokio::time::Instant::now()
        };

        let status = loop {
            let result = self
                .child
                .as_mut()
                .ok_or(ProcessError::TerminationFailed)?
                .try_wait();
            match result {
                Ok(Some(status)) => break status,
                Ok(None) if tokio::time::Instant::now() < deadline => {
                    if !leader_signaled && tokio::time::Instant::now() >= term_at {
                        leader_signaled = true;
                        // Signal only the direct browser leader (not `-pgid`) so Chromium's
                        // NetworkService stays alive long enough to flush cookies and profile
                        // databases to disk before shutting down.
                        if !self.signal_leader(false) {
                            self.kill_direct_if_alive();
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(None) => {
                    // The direct child ignored graceful shutdown past the grace window. Force
                    // the entire owned process group before waiting, then reap the direct child.
                    if !self.signal_group(true, true) {
                        self.kill_direct_if_alive();
                    }
                    break self
                        .child
                        .as_mut()
                        .ok_or(ProcessError::TerminationFailed)?
                        .wait()
                        .map_err(|_| ProcessError::TerminationFailed)?;
                }
                Err(_) => return Err(ProcessError::TerminationFailed),
            }
        };
        self.child.take();

        self.finish_group_termination(deadline, grace).await?;
        Ok(ProcessTermination {
            exit: sanitize_exit(status),
        })
    }

    /// Cancellation/drop cannot await, but it must still reap the direct child. The group is
    /// force-killed only while the captured PGID is demonstrably ours; after the leader exits,
    /// `/proc` membership prevents a recycled PID/PGID from becoming an unrelated signal target.
    pub(crate) fn force_kill_now(&mut self) -> bool {
        let browser = self.force_one();
        let display = self.display.as_mut().is_none_or(|d| d.force_one());
        browser && display
    }

    fn force_one(&mut self) -> bool {
        if let Some(mut desktop) = self.desktop.take() {
            return desktop.destroy();
        }
        let Some(mut child) = self.child.take() else {
            return !self.group_has_members();
        };
        let direct_alive = matches!(child.try_wait(), Ok(None));
        let group_signaled = self.signal_group(true, direct_alive);
        if !group_signaled && direct_alive && matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();

        // Drop has no async budget, but do not release a profile while a known group member is
        // still live. SIGKILL is reliable for ordinary userspace processes; the bound prevents
        // cancellation cleanup from hanging forever on an uninterruptible kernel task.
        if group_signaled {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while self.group_has_members() && std::time::Instant::now() < deadline {
                let _ = self.signal_group(true, false);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let complete = !self.group_has_members();
        if complete {
            self.process_group = None;
        }
        complete
    }

    async fn finish_group_termination(
        &mut self,
        deadline: tokio::time::Instant,
        grace: Duration,
    ) -> Result<(), ProcessError> {
        while self.group_has_members() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if self.group_has_members() {
            if !self.signal_group(true, false) {
                return Err(ProcessError::TerminationFailed);
            }
            let force_deadline = tokio::time::Instant::now()
                + grace
                    .max(Duration::from_millis(100))
                    .min(Duration::from_secs(1));
            while self.group_has_members() && tokio::time::Instant::now() < force_deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if self.group_has_members() {
                return Err(ProcessError::Timeout);
            }
        }
        self.process_group = None;
        Ok(())
    }

    fn group_has_members(&self) -> bool {
        self.process_group.is_some_and(process_group_has_members)
    }

    fn signal_leader(&self, force: bool) -> bool {
        signal_pid(self.pid, force)
    }

    fn signal_group(&self, force: bool, direct_child_alive: bool) -> bool {
        let Some(pgid) = self.process_group else {
            return false;
        };
        if !process_group_is_owned(self.pid, pgid, direct_child_alive) {
            return false;
        }
        signal_process_group(pgid, force)
    }

    fn kill_direct_if_alive(&mut self) {
        if let Some(child) = self.child.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = child.kill();
        }
    }

    pub(crate) fn configure_process_group(command: &mut Command) {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // The standard API performs setpgid in the child before exec, avoiding a parent-side
            // race where a fast browser could exit before its group was isolated. The private
            // umask is inherited by Chrome helpers so profile files created after launch remain
            // owner-only rather than depending on the caller's umask.
            command.process_group(0);
            // Captured in the parent so the child can detect a parent that died inside the
            // fork/exec window, where no death signal would ever be delivered.
            #[cfg(target_os = "linux")]
            let launcher_pid = std::process::id();
            unsafe {
                command.pre_exec(move || {
                    // SAFETY: every call below is async-signal-safe and the callback runs between
                    // fork and exec, where no Rust allocation or locking is performed.
                    libc::umask(0o077);
                    #[cfg(target_os = "linux")]
                    {
                        // Every other teardown path — `terminate`, `force_kill_now`, and `Drop` —
                        // requires this process to still be running its own code. A SIGKILLed or
                        // crashed launcher runs none of them, and the browser is then reparented
                        // to init and survives indefinitely holding its profile directory. The
                        // kernel-owned parent-death signal is the only mechanism that does not
                        // depend on the launcher's cooperation, so it backstops the process-group
                        // kill rather than replacing it.
                        //
                        // PDEATHSIG is scoped to the *thread* that forked. The product forks from
                        // the main thread's current-thread Tokio runtime, so the parent thread and
                        // the process share a lifetime and the signal fires exactly when the
                        // launcher dies.
                        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                            return Err(io::Error::last_os_error());
                        }
                        // Close the window where the launcher exited after fork but before the
                        // prctl above: the death signal for that exit is already gone, so the
                        // reparented child must terminate itself instead of leaking.
                        if libc::getppid() != launcher_pid as libc::pid_t {
                            libc::_exit(EXIT_ORPHANED_BEFORE_EXEC);
                        }
                    }
                    Ok(())
                });
            }
        }
    }
}

impl Drop for ManagedChromeProcess {
    fn drop(&mut self) {
        self.force_kill_now();
    }
}

fn sanitize_exit(status: std::process::ExitStatus) -> SanitizedProcessExit {
    if let Some(code) = status.code() {
        SanitizedProcessExit::Code(code)
    } else if status.success() {
        SanitizedProcessExit::Code(0)
    } else {
        SanitizedProcessExit::Signaled
    }
}

#[cfg(unix)]
fn owned_process_group(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok()?;
    let pgid = unsafe { libc::getpgid(pid) };
    if pgid > 0 && pgid == pid {
        return Some(pgid as u32);
    }
    // A very short-lived leader may exit between spawn and this validation while its helper is
    // still alive. The expected PGID is safe to retain only when a member currently proves that
    // the isolated group still exists; an empty/recycled PID is never adopted as ownership.
    process_group_has_members(pid as u32).then_some(pid as u32)
}

#[cfg(not(unix))]
fn owned_process_group(_pid: u32) -> Option<u32> {
    None
}

#[cfg(unix)]
fn process_group_is_owned(child_pid: u32, pgid: u32, direct_child_alive: bool) -> bool {
    let Ok(child_pid) = libc::pid_t::try_from(child_pid) else {
        return false;
    };
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return false;
    };
    if pgid <= 0 {
        return false;
    }
    // While the leader exists, getpgid proves that the PID still names our child and that it
    // remains in the PGID captured at spawn. Once it exits, the leader PID may be reused, so only
    // a currently populated captured group can be signaled. An empty group is never signaled.
    if direct_child_alive {
        (unsafe { libc::getpgid(child_pid) == pgid }) && process_group_has_members(pgid as u32)
    } else {
        process_group_has_members(pgid as u32)
    }
}

#[cfg(not(unix))]
fn process_group_is_owned(_child_pid: u32, _pgid: u32, _direct_child_alive: bool) -> bool {
    false
}

#[cfg(unix)]
fn signal_pid(pid: u32, force: bool) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    pid > 0 && unsafe { libc::kill(pid, signal) == 0 }
}

#[cfg(not(unix))]
fn signal_pid(_pid: u32, _force: bool) -> bool {
    false
}

#[cfg(unix)]
fn signal_process_group(pgid: u32, force: bool) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return false;
    };
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    pgid > 0 && unsafe { libc::kill(-pgid, signal) == 0 }
}

#[cfg(not(unix))]
fn signal_process_group(_pgid: u32, _force: bool) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn process_group_has_members(pgid: u32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        if entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .is_none()
        {
            return false;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            return false;
        };
        let Some((_, fields)) = stat.rsplit_once(") ") else {
            return false;
        };
        let mut fields = fields.split_whitespace();
        let _state = fields.next();
        let _parent_pid = fields.next();
        fields
            .next()
            .and_then(|group| group.parse::<u32>().ok())
            .is_some_and(|group| group == pgid)
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_group_has_members(pgid: u32) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return false;
    };
    if pgid <= 0 {
        return false;
    }
    let result = unsafe { libc::kill(-pgid, 0) };
    result == 0
        || (result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

#[cfg(not(unix))]
fn process_group_has_members(_pgid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[tokio::test]
    async fn child_exit_is_sanitized_without_a_source_string() {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit 7"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 7"]);
            command
        };
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let child = command.spawn().unwrap();
        let mut process = ManagedChromeProcess::from_child(child);
        assert_eq!(
            process.wait_for_termination().await.unwrap().exit,
            SanitizedProcessExit::Code(7)
        );
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn chrome_exits_before_display_receives_termination() {
        let root = tempfile::tempdir().unwrap();
        let launch = |role: &str| {
            let mut command = Command::new("sh");
            command.current_dir(root.path()).args([
                "-c",
                r#"trap 'echo "$0" >> order; exit 0' TERM
                touch "$0"
                while :; do sleep 0.02; done"#,
                role,
            ]);
            ManagedChromeProcess::spawn(&mut command).unwrap()
        };
        let mut chrome = launch("browser");
        chrome.own_display(launch("display"), None);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !root.path().join("browser").exists() || !root.path().join("display").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        chrome.terminate(Duration::from_secs(3)).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("order")).unwrap(),
            "browser\ndisplay\n"
        );
    }
}
