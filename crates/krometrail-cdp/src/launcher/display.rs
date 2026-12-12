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
        wrapper
            .args(["--backend", "headless", "-W", "1440", "-H", "900", "--"])
            .arg(executable)
            .arg("--ozone-platform=x11");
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
        command.args(["--headless=new", "--window-size=1440,900"]);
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
        let desktop = Self {
            id: id.to_owned(),
            owned: true,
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
        Ok((profile, ManagedChromeProcess::ncu(desktop, pid)))
    }

    pub(super) fn destroy(&mut self) -> bool {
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
                args.iter().any(|arg| *arg == "--window-size=1440,900"),
                matches!(mode, BrowserDisplay::HeadlessGpu | BrowserDisplay::Headless)
            );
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
