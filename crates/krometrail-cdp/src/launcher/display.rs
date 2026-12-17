//! Keep the display choice, GPU qualification and private desktop ownership
//! together. A failed offscreen start must never retry on the user's display.
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use krometrail_core::{BrowserDisplay, ManagedProfile};
use serde_json::Value;

use super::{LaunchError, ManagedChromeProcess, ProfileLease};

pub(super) fn command(executable: &Path, display: BrowserDisplay) -> Command {
    let mut command = if display == BrowserDisplay::Virtual {
        let mut wrapper = Command::new("gamescope");
        wrapper.args(["--backend", "headless", "-W", "1440", "-H", "900", "--"]);
        // gamescope overwrites XDG_CURRENT_DESKTOP=gamescope for its child, which makes Linux
        // Chrome fall back from the user's OS keyring (v11) to basic storage (v10) and fail to
        // decrypt cookies created in headed desktop Chrome. Restore the host desktop identifier
        // inside gamescope so signed-in reusable profiles carry over cleanly.
        if let Some(desktop) = std::env::var_os("XDG_CURRENT_DESKTOP").filter(|v| !v.is_empty()) {
            let mut assignment = std::ffi::OsString::from("XDG_CURRENT_DESKTOP=");
            assignment.push(desktop);
            wrapper.arg("env").arg(assignment);
        }
        wrapper.arg(executable).arg("--ozone-platform=x11");
        wrapper
    } else {
        Command::new(executable)
    };
    if display != BrowserDisplay::Desktop {
        command
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_SOCKET");
    }
    if matches!(
        display,
        BrowserDisplay::HeadlessGpu | BrowserDisplay::Headless
    ) {
        // Window bounds alone leave screen.width at Chrome's 800px default.
        command.args([
            "--headless=new",
            "--window-size=1440,900",
            "--screen-info={1440x900}",
        ]);
        if cfg!(target_os = "linux") && display == BrowserDisplay::HeadlessGpu {
            command.arg("--use-angle=vulkan");
        }
    }
    command
}

// On Linux, a missing Vulkan driver can leave Chrome running with no WebGL.
// Probe a disposable profile with a local document before giving the real
// browser any URL, cookies, or reusable state. Never replay an initial URL.
async fn webgl_available(executable: &Path, root: &Path) -> Option<bool> {
    let profile = ProfileLease::acquire(root, &ManagedProfile::Temporary).ok()?;
    let output = profile.path().join("probe.html");
    let mut probe = command(executable, BrowserDisplay::HeadlessGpu);
    probe.arg(format!("--user-data-dir={}", profile.path().display()))
        .args(["--no-first-run", "--no-default-browser-check", "--dump-dom",
            "data:text/html,<script>if(document.createElement('canvas').getContext('webgl2'))document.title='ready'</script>"])
        .stdin(Stdio::null()).stdout(fs::File::create(&output).ok()?).stderr(Stdio::null());
    let mut owned = ManagedChromeProcess::spawn(&mut probe).ok()?;
    let result = tokio::time::timeout(Duration::from_secs(6), owned.wait_for_termination())
        .await
        .ok()?
        .ok()?;
    Some(
        result.exit == super::SanitizedProcessExit::Code(0)
            && fs::read_to_string(output)
                .ok()?
                .contains("<title>ready</title>"),
    )
}

// Coalesce simultaneous launches and avoid a second browser on every start.
// Keep just the most recent executable, and retry after transient GPU failures.
#[derive(Default)]
pub(super) struct DisplayProbe {
    recent: tokio::sync::Mutex<Option<(PathBuf, Instant, BrowserDisplay)>>,
}

impl DisplayProbe {
    pub(super) async fn resolve(
        &self,
        display: BrowserDisplay,
        executable: &Path,
        root: &Path,
    ) -> BrowserDisplay {
        if !cfg!(target_os = "linux") || display != BrowserDisplay::HeadlessGpu {
            return display;
        }
        let mut recent = self.recent.lock().await;
        if let Some((path, checked, resolved)) = recent.as_ref()
            && path == executable
            && checked.elapsed() < Duration::from_secs(60)
        {
            return *resolved;
        }
        let resolved = if webgl_available(executable, root).await == Some(true) {
            display
        } else {
            tracing::warn!(
                event = "browser.gpu.unavailable",
                "WebGL probe failed, using standard headless Chrome"
            );
            BrowserDisplay::Headless
        };
        *recent = Some((executable.to_owned(), Instant::now(), resolved));
        resolved
    }
}

// NCU owns the compositor, process tree and private profile. Its desktop id
// is the sole cleanup handle. Never signal a PID returned by another process.
pub(super) struct NcuDesktop {
    id: String,
    owned: bool,
    pub(super) activity: tokio::sync::watch::Sender<tokio::time::Instant>,
    renewal: Option<tokio::task::JoinHandle<()>>,
}

// Unclaimed NCU desktops expire in one hour. A permanent exclusive claim
// would prevent native input by the agent's own NCU connection. Briefly
// claim and release instead, without ever displacing a native owner. Respect
// NCU's 24-hour idle lifetime even if an abandoned server keeps running.
async fn renew_while_active<F: std::future::Future<Output = ()> + Send>(
    activity: tokio::sync::watch::Receiver<tokio::time::Instant>,
    mut renew: impl FnMut() -> F,
) {
    const INTERVAL: Duration = Duration::from_secs(25 * 60);
    const IDLE: Duration = Duration::from_secs(24 * 60 * 60);
    loop {
        tokio::time::sleep(INTERVAL).await;
        let idle = activity.borrow().elapsed();
        if activity.has_changed().is_err() || idle >= IDLE {
            break;
        }
        if idle < IDLE - Duration::from_secs(3600) {
            renew().await;
        }
    }
}

fn renew_desktop(id: &str) -> Result<(), LaunchError> {
    // EOF on stdin releases the temporary claim after the receipt.
    let receipt = ncu(Command::new("ncu").args(["session", "--desktop", id, "--claim"]))?;
    if receipt["desktop_id"] != id {
        return Err(LaunchError::NcuUnavailable);
    }
    Ok(())
}

impl NcuDesktop {
    pub(super) fn launch(
        executable: &Path,
        initial_url: &str,
    ) -> Result<(ProfileLease, ManagedChromeProcess), LaunchError> {
        let result =
            ncu(Command::new("ncu")
                .args(["desktop", "create", "--width", "1440", "--height", "900"]))?;
        let id = result["id"]
            .as_str()
            .filter(|id| id.starts_with("desktop-") && result["owned"] == true)
            .ok_or(LaunchError::NcuUnavailable)?;
        let (activity, last_active) = tokio::sync::watch::channel(tokio::time::Instant::now());
        let mut desktop = Self {
            id: id.to_owned(),
            owned: true,
            activity,
            renewal: None,
        };
        let state = result["state"]
            .as_str()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or(LaunchError::NcuUnavailable)?;
        let profile = ProfileLease::ncu(state.join("chromium"), id)
            .map_err(|_| LaunchError::InvalidProfile)?;
        let launched = ncu(Command::new("ncu")
            .args(["desktop", "launch", id, "--automation", "--cwd", "/", "--"])
            .arg(executable)
            .args([
                "--start-maximized",
                "--remote-debugging-address=127.0.0.1",
                "--remote-debugging-port=0",
                initial_url,
            ]))?;
        if launched["routing"] != "chromium_private_profile+automation"
            || launched["running"] != true
        {
            return Err(LaunchError::NcuUnavailable);
        }
        let pid = launched["pid"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(LaunchError::NcuUnavailable)?;
        let desktop_id = desktop.id.clone();
        desktop.renewal = Some(tokio::spawn(async move {
            renew_while_active(last_active, || {
                let id = desktop_id.clone();
                async move {
                    if !matches!(
                        tokio::task::spawn_blocking(move || renew_desktop(&id)).await,
                        Ok(Ok(()))
                    ) {
                        tracing::debug!("NCU desktop already claimed or unavailable for renewal");
                    }
                }
            })
            .await;
        }));
        Ok((profile, ManagedChromeProcess::ncu(desktop, pid)))
    }

    pub(super) fn destroy(&mut self) -> bool {
        if let Some(task) = self.renewal.take() {
            task.abort();
        }
        if self.owned {
            self.owned = ncu(Command::new("ncu").args(["desktop", "destroy", &self.id])).is_err();
        }
        !self.owned
    }
}

impl Drop for NcuDesktop {
    fn drop(&mut self) {
        if !self.destroy() {
            tracing::warn!(desktop = %self.id, "NCU desktop cleanup incomplete");
        }
    }
}

// Run on a blocking worker. The CLI prints a single small JSON receipt. Bound
// its lifetime as well as the independent Chrome endpoint readiness wait.
fn ncu(command: &mut Command) -> Result<Value, LaunchError> {
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| LaunchError::NcuUnavailable)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(LaunchError::NcuUnavailable);
            }
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|_| LaunchError::NcuUnavailable)?;
    let receipt: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| LaunchError::NcuUnavailable)?;
    Ok(receipt["result"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn desktop_renewal_spans_long_browser_work_but_stops_after_inactivity() {
        let (activity, last_active) = tokio::sync::watch::channel(tokio::time::Instant::now());
        let mut renewals = 0;
        let started = tokio::time::Instant::now();
        renew_while_active(last_active, || {
            renewals += 1;
            if renewals == 4 {
                activity.send_replace(tokio::time::Instant::now());
            }
            std::future::ready(())
        })
        .await;
        assert!(renewals > 4);
        let last_use = *activity.borrow();
        assert!(last_use.duration_since(started) > Duration::from_secs(3600));
        assert!(last_use.elapsed() >= Duration::from_secs(24 * 3600));
        assert!(last_use.elapsed() < Duration::from_secs(25 * 3600));
    }

    #[test]
    fn only_explicit_desktop_inherits_a_display() {
        for mode in [
            BrowserDisplay::HeadlessGpu,
            BrowserDisplay::Headless,
            BrowserDisplay::Virtual,
            BrowserDisplay::Desktop,
        ] {
            let launch = command(Path::new("chrome"), mode);
            let args = launch.get_args().collect::<Vec<_>>();
            assert_eq!(
                launch
                    .get_envs()
                    .any(|(key, value)| key == "DISPLAY" && value.is_none()),
                mode != BrowserDisplay::Desktop
            );
            assert_eq!(
                args.iter().any(|arg| *arg == "--headless=new"),
                matches!(mode, BrowserDisplay::HeadlessGpu | BrowserDisplay::Headless)
            );
            assert_eq!(
                launch.get_program() == "gamescope",
                mode == BrowserDisplay::Virtual
            );
            assert!(!args.iter().any(|arg| *arg == "--disable-gpu"));
            assert_eq!(
                args.iter().any(|arg| *arg == "--screen-info={1440x900}"),
                matches!(mode, BrowserDisplay::HeadlessGpu | BrowserDisplay::Headless)
            );
            assert_eq!(
                args.iter().any(|arg| *arg == "--window-size=1440,900"),
                matches!(mode, BrowserDisplay::HeadlessGpu | BrowserDisplay::Headless)
            );
            if mode == BrowserDisplay::Virtual
                && let Some(desktop) =
                    std::env::var_os("XDG_CURRENT_DESKTOP").filter(|v| !v.is_empty())
            {
                let mut expected = std::ffi::OsString::from("XDG_CURRENT_DESKTOP=");
                expected.push(desktop);
                assert!(args.iter().any(|arg| *arg == "env"));
                assert!(args.contains(&expected.as_os_str()));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_gpu_probe_stays_headless_and_releases_temporary_state() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            DisplayProbe::default()
                .resolve(
                    BrowserDisplay::HeadlessGpu,
                    Path::new("/bin/false"),
                    root.path()
                )
                .await,
            BrowserDisplay::Headless
        );
        assert_eq!(fs::read_dir(root.path().join("tmp")).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn gpu_probe_reuses_only_a_fresh_answer_for_the_same_executable() {
        let root = tempfile::tempdir().unwrap();
        let executable = Path::new("/bin/false");
        let probe = DisplayProbe::default();
        let good = BrowserDisplay::HeadlessGpu;
        *probe.recent.lock().await = Some((executable.to_owned(), Instant::now(), good));
        assert_eq!(probe.resolve(good, executable, root.path()).await, good);
        assert_eq!(
            probe
                .resolve(good, Path::new("/bin/true"), root.path())
                .await,
            BrowserDisplay::Headless
        );
        *probe.recent.lock().await = Some((
            executable.to_owned(),
            Instant::now() - Duration::from_secs(61),
            good,
        ));
        assert_eq!(
            probe.resolve(good, executable, root.path()).await,
            BrowserDisplay::Headless
        );
    }
}
