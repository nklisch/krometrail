//! Launch orchestration and endpoint readiness.

use super::{
    ChromeLauncher,
    discovery::discover_installations,
    display,
    process::ManagedChromeProcess,
    profile::{ProfileError, ProfileLease, ProfileLeaseKind, ProfileLockHolder},
};
use crate::LocalCdpEndpoint;
use krometrail_core::{BrowserDisplay, BrowserInstallation, LaunchBrowser};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use thiserror::Error;

#[derive(Clone, Debug)]
pub struct LauncherConfig {
    pub profile_root: PathBuf,
    pub startup_timeout: Duration,
    pub shutdown_timeout: Duration,
}

impl LauncherConfig {
    pub fn new(profile_root: impl Into<PathBuf>) -> Self {
        Self {
            profile_root: profile_root.into(),
            // Private compositor startup can delay Chromium's endpoint past
            // 15 seconds under load. Keep an explicit caller timeout authoritative.
            startup_timeout: Duration::from_secs(20),
            shutdown_timeout: Duration::from_secs(3),
        }
    }
}

impl Default for LauncherConfig {
    fn default() -> Self {
        let root = std::env::var_os("KROMETRAIL_PROFILE_ROOT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("KROMETRAIL_DATA_DIR")
                    .filter(|value| !value.is_empty())
                    .map(|path| PathBuf::from(path).join("browser-profiles"))
            })
            .or_else(|| {
                if cfg!(target_os = "macos") {
                    std::env::var_os("HOME").map(|home| {
                        PathBuf::from(home)
                            .join("Library")
                            .join("Application Support")
                            .join("krometrail")
                            .join("browser-profiles")
                    })
                } else {
                    std::env::var_os("XDG_DATA_HOME")
                        .filter(|value| !value.is_empty())
                        .map(|path| {
                            PathBuf::from(path)
                                .join("krometrail")
                                .join("browser-profiles")
                        })
                        .or_else(|| {
                            std::env::var_os("HOME").map(|home| {
                                PathBuf::from(home)
                                    .join(".local")
                                    .join("share")
                                    .join("krometrail")
                                    .join("browser-profiles")
                            })
                        })
                }
            })
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join("krometrail")
                    .join("browser-profiles")
            });
        Self::new(root)
    }
}

#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("no supported browser installation was found")]
    BrowserNotFound,
    #[error("browser executable is unavailable")]
    ExecutableUnavailable,
    #[error("browser launch failed")]
    SpawnFailed,
    #[error("NCU desktop or private Chromium launch is unavailable")]
    NcuUnavailable,
    #[error("virtual display requires Gamescope with a headless backend")]
    VirtualUnavailable,
    #[error("virtual_cpu requires Xvfb with a private X11 display")]
    XvfbUnavailable,
    #[error(
        "gamescope has no eligible Vulkan device. Use virtual_cpu or explicitly select a device with KROMETRAIL_VK_DEVICE"
    )]
    NoDevice,
    #[error("KROMETRAIL_VK_DEVICE requires a hexadecimal vendor:device pair (xxxx:xxxx)")]
    InvalidDevice,
    #[error("gamescope: {device} vkCreateDevice failed ({code}){previous}")]
    DeviceCreation {
        device: String,
        code: i32,
        previous: String,
    },
    #[error("managed profile is already in use")]
    ProfileInUse { holder: Option<ProfileLockHolder> },
    #[error("managed profile is invalid")]
    InvalidProfile,
    #[error("browser endpoint did not become ready")]
    StartupTimeout,
    #[error("browser process terminated during startup")]
    ProcessTerminated,
    #[error("browser endpoint is invalid or unavailable")]
    EndpointUnavailable,
    #[error("browser shutdown was incomplete")]
    ShutdownIncomplete,
    #[error("operation was cancelled")]
    Cancelled,
}

impl LaunchError {
    pub fn stable_code(&self) -> krometrail_core::ErrorCode {
        match self {
            Self::BrowserNotFound | Self::ExecutableUnavailable => {
                krometrail_core::ErrorCode::BrowserNotFound
            }
            Self::ProfileInUse { .. } => krometrail_core::ErrorCode::ProfileInUse,
            Self::InvalidProfile | Self::InvalidDevice => krometrail_core::ErrorCode::InvalidInput,
            Self::ProcessTerminated => krometrail_core::ErrorCode::BrowserProcessTerminated,
            Self::ShutdownIncomplete => krometrail_core::ErrorCode::ShutdownIncomplete,
            Self::Cancelled => krometrail_core::ErrorCode::Cancelled,
            Self::NcuUnavailable
            | Self::DeviceCreation { .. }
            | Self::NoDevice
            | Self::XvfbUnavailable
            | Self::VirtualUnavailable
            | Self::SpawnFailed
            | Self::StartupTimeout
            | Self::EndpointUnavailable => krometrail_core::ErrorCode::BrowserLaunchFailed,
        }
    }
}

/// Values transferred together into session supervision. `Drop` explicitly terminates the child
/// before dropping the profile lease; field declaration order must not be able to reverse that
/// safety rule during a future refactor.
pub struct LaunchedChrome {
    pub gamescope: Option<krometrail_core::NonEmptyText>,
    pub effective_display: BrowserDisplay,
    pub endpoint: LocalCdpEndpoint,
    pub profile: ProfileLease,
    pub process: ManagedChromeProcess,
    shutdown_timeout: Duration,
}

impl LaunchedChrome {
    /// Constructs managed launch ownership for deterministic adapter tests. The caller supplies
    /// the already validated endpoint and owned guards; production launch paths use `launch_owned`.
    #[doc(hidden)]
    pub fn from_test_parts(
        endpoint: LocalCdpEndpoint,
        profile: ProfileLease,
        process: ManagedChromeProcess,
    ) -> Self {
        Self {
            gamescope: None,
            effective_display: BrowserDisplay::default(),
            endpoint,
            profile,
            process,
            shutdown_timeout: Duration::from_secs(1),
        }
    }

    /// Transfers the three owned resources to a session supervisor without running the launch
    /// guard's emergency Drop cleanup. The caller becomes responsible for their shutdown order.
    pub fn into_parts(self) -> (LocalCdpEndpoint, ProfileLease, ManagedChromeProcess) {
        let mut this = std::mem::ManuallyDrop::new(self);
        drop(this.gamescope.take());
        // SAFETY: `this` is never dropped after the fields are moved, and each field is read once.
        unsafe {
            (
                std::ptr::read(&this.endpoint),
                std::ptr::read(&this.profile),
                std::ptr::read(&this.process),
            )
        }
    }

    pub fn profile_kind(&self) -> ProfileLeaseKind {
        self.profile.kind()
    }

    pub async fn shutdown(&mut self) -> Result<(), LaunchError> {
        let started = Instant::now();
        let result = self.process.terminate(self.shutdown_timeout).await;
        match result {
            Ok(_) => {
                tracing::info!(
                    event = "browser.shutdown.completed",
                    disposition = "managed_browser_closed",
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    forced_termination = false,
                    unfinished_task_count = 0_u64,
                );
                Ok(())
            }
            Err(_) => {
                tracing::warn!(
                    event = "browser.shutdown.incomplete",
                    disposition = "managed_browser_close_incomplete",
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    forced_termination = true,
                    unfinished_task_count = 0_u64,
                );
                Err(LaunchError::ShutdownIncomplete)
            }
        }
    }
}

impl Drop for LaunchedChrome {
    fn drop(&mut self) {
        // `force_kill_now` is cancellation-safe and does not wait. The profile remains locked until
        // this Drop returns, so another launch cannot observe a half-cleaned browser tree.
        self.process.force_kill_now();
    }
}

pub struct SystemChromeLauncher {
    config: LauncherConfig,
    display_probe: display::DisplayProbe,
}

impl SystemChromeLauncher {
    pub fn new(config: LauncherConfig) -> Self {
        Self {
            config,
            display_probe: display::DisplayProbe::default(),
        }
    }

    pub fn config(&self) -> &LauncherConfig {
        &self.config
    }

    pub async fn launch_owned(
        &self,
        request: &LaunchBrowser,
    ) -> Result<LaunchedChrome, LaunchError> {
        let started = Instant::now();
        let installations = discover_installations(request.executable.as_deref());
        let executable = if let Some(requested) = request.executable.as_deref() {
            match installations
                .iter()
                .find(|installation| {
                    installation.executable
                        == requested
                            .canonicalize()
                            .unwrap_or_else(|_| requested.to_owned())
                })
                .map(|installation| installation.executable.clone())
            {
                Some(executable) => executable,
                None => {
                    emit_launch_failed("requested_executable_unavailable");
                    return Err(LaunchError::ExecutableUnavailable);
                }
            }
        } else {
            match installations
                .first()
                .map(|installation| installation.executable.clone())
            {
                Some(executable) => executable,
                None => {
                    emit_launch_failed("browser_not_found");
                    return Err(LaunchError::BrowserNotFound);
                }
            }
        };
        request
            .validate()
            .map_err(|_| LaunchError::InvalidProfile)?;
        let mut gamescope = None;
        let (profile, mut process, effective_display) = if request.display == BrowserDisplay::Ncu {
            let url = initial_browser_url(request).to_owned();
            let (profile, process) =
                tokio::task::spawn_blocking(move || display::NcuDesktop::launch(&executable, &url))
                    .await
                    .map_err(|_| LaunchError::NcuUnavailable)??;
            (profile, process, BrowserDisplay::Ncu)
        } else {
            let profile = match ProfileLease::acquire(&self.config.profile_root, &request.profile) {
                Ok(profile) => profile,
                Err(error) => {
                    emit_launch_failed("profile_unavailable");
                    return Err(profile_error(error));
                }
            };
            // Chrome owns allocation of the debugging port. The profile-scoped active-port file is
            // the child-published handoff, so there is no free-port bind/drop window for another
            // local process to claim.
            remove_devtools_active_port(profile.path());
            let mode = self
                .display_probe
                .resolve(request.display, &executable, &self.config.profile_root)
                .await;
            let mut command = display::command(&executable, mode);
            let server = if matches!(mode, BrowserDisplay::Virtual | BrowserDisplay::VirtualCpu) {
                let server =
                    super::x11::start(&mut command, mode, self.config.startup_timeout).await?;
                Some(server)
            } else {
                None
            };
            command
                .arg("--remote-debugging-address=127.0.0.1")
                .arg("--remote-debugging-port=0")
                .arg("--no-first-run")
                .arg("--no-default-browser-check")
                .arg(format!("--user-data-dir={}", profile.path().display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            command.arg(initial_browser_url(request));
            // The process guard and profile lease both exist before the first await below.
            let mut process = match ManagedChromeProcess::spawn(&mut command) {
                Ok(process) => process,
                Err(_) => {
                    emit_launch_failed("process_spawn_failed");
                    return Err(LaunchError::SpawnFailed);
                }
            };
            if let Some(server) = server {
                gamescope = server.gamescope;
                process.own_display(server.process, server.authority);
            }
            (profile, process, mode)
        };
        tracing::info!(
            event = "browser.launch.started",
            executable_kind = installations
                .first()
                .map(|i| i.product.as_str())
                .unwrap_or("unknown"),
            ownership = "managed",
            profile_kind = profile.kind_string(),
            child_id = process.child_id(),
            elapsed_ms = started.elapsed().as_millis() as u64,
        );
        let endpoint = match tokio::time::timeout(
            self.config.startup_timeout,
            wait_for_endpoint(profile.path(), &mut process),
        )
        .await
        {
            Ok(Ok(endpoint)) => endpoint,
            Ok(Err(error)) => {
                process.force_kill_now();
                remove_devtools_active_port(profile.path());
                emit_launch_failed(match &error {
                    LaunchError::ProcessTerminated => "process_terminated",
                    _ => "endpoint_unavailable",
                });
                return Err(error);
            }
            Err(_) => {
                process.force_kill_now();
                remove_devtools_active_port(profile.path());
                emit_launch_failed("startup_timeout");
                return Err(LaunchError::StartupTimeout);
            }
        };
        tracing::info!(
            event = "browser.launch.ready",
            ownership = "managed",
            profile_kind = profile.kind_string(),
            child_id = process.child_id(),
            elapsed_ms = started.elapsed().as_millis() as u64,
        );
        Ok(LaunchedChrome {
            gamescope,
            effective_display,
            endpoint,
            profile,
            process,
            shutdown_timeout: self.config.shutdown_timeout,
        })
    }
}

impl ChromeLauncher for SystemChromeLauncher {
    fn installations(
        &self,
    ) -> super::LauncherFuture<'_, Result<Vec<BrowserInstallation>, LaunchError>> {
        Box::pin(async { Ok(discover_installations(None)) })
    }

    fn managed_profiles(
        &self,
    ) -> super::LauncherFuture<'_, Result<Vec<krometrail_core::ManagedProfileSummary>, LaunchError>>
    {
        Box::pin(async move {
            super::profile::list_reusable_profiles(&self.config.profile_root)
                .map_err(|_| LaunchError::InvalidProfile)
        })
    }

    fn launch(
        &self,
        request: &LaunchBrowser,
    ) -> super::LauncherFuture<'_, Result<LaunchedChrome, LaunchError>> {
        let request = request.clone();
        Box::pin(async move { self.launch_owned(&request).await })
    }
}

pub async fn attach_endpoint(input: impl AsRef<str>) -> Result<LocalCdpEndpoint, LaunchError> {
    LocalCdpEndpoint::resolve(input.as_ref())
        .await
        .map_err(|_| LaunchError::EndpointUnavailable)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DevToolsActivePort {
    port: u16,
    browser_path: String,
}

fn parse_devtools_active_port(contents: &str) -> Result<DevToolsActivePort, &'static str> {
    let mut lines = contents.lines();
    let port = lines
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .and_then(|line| line.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .ok_or("active port is not a non-zero TCP port")?;
    let browser_path = lines
        .next()
        .map(str::trim)
        .filter(|line| {
            line.strip_prefix("/devtools/browser/").is_some_and(|id| {
                !id.is_empty()
                    && id.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                    })
            })
        })
        .ok_or("active port browser path is invalid")?;
    if lines.next().is_some() {
        return Err("active port file has unexpected extra lines");
    }
    Ok(DevToolsActivePort {
        port,
        browser_path: browser_path.to_owned(),
    })
}

fn read_devtools_active_port(profile: &Path) -> Result<DevToolsActivePort, &'static str> {
    let path = profile.join("DevToolsActivePort");
    let contents = fs::read_to_string(path).map_err(|_| "active port file is not readable")?;
    parse_devtools_active_port(&contents)
}

fn remove_devtools_active_port(profile: &Path) {
    match fs::remove_file(profile.join("DevToolsActivePort")) {
        Ok(()) => tracing::debug!("removed stale Chrome active-port file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::debug!(?error, "could not remove Chrome active-port file"),
    }
}

async fn wait_for_endpoint(
    profile: &Path,
    process: &mut ManagedChromeProcess,
) -> Result<LocalCdpEndpoint, LaunchError> {
    loop {
        if !process.is_alive() {
            return Err(LaunchError::ProcessTerminated);
        }
        match read_devtools_active_port(profile) {
            Ok(active) => {
                let input = format!("http://127.0.0.1:{}", active.port);
                match LocalCdpEndpoint::resolve(&input).await {
                    Ok(endpoint)
                        if endpoint.browser_websocket_url().path() == active.browser_path =>
                    {
                        // Check the child again after discovery so a stale profile file cannot
                        // win a termination race between the initial liveness check and HTTP
                        // readiness probing.
                        if process.is_alive() {
                            return Ok(endpoint);
                        }
                        return Err(LaunchError::ProcessTerminated);
                    }
                    Ok(endpoint) => {
                        tracing::debug!(
                            port = active.port,
                            discovered_path = endpoint.browser_websocket_url().path(),
                            active_path = active.browser_path,
                            "browser endpoint path does not match the profile active-port file"
                        );
                    }
                    Err(error) => {
                        tracing::debug!(
                            ?error,
                            port = active.port,
                            "browser endpoint probe not ready"
                        );
                    }
                }
            }
            Err(error) => tracing::debug!(?error, "browser active-port file not ready"),
        }
        // The startup deadline is the bound. Yielding avoids an arbitrary sleep and lets the
        // child process publish its file and socket without reintroducing port allocation logic.
        tokio::task::yield_now().await;
    }
}

fn emit_launch_failed(reason: &'static str) {
    tracing::warn!(event = "browser.launch.failed", reason);
}

fn initial_browser_url(request: &LaunchBrowser) -> &str {
    request.initial_url.as_deref().unwrap_or("about:blank")
}

fn profile_error(error: ProfileError) -> LaunchError {
    match error {
        ProfileError::InUse { holder } => LaunchError::ProfileInUse { holder },
        ProfileError::InvalidName => LaunchError::InvalidProfile,
        ProfileError::Root | ProfileError::Prepare => LaunchError::SpawnFailed,
    }
}

// Kept private so logging cannot accidentally expose a path-bearing representation.
trait ProfileLeaseLogging {
    fn kind_string(&self) -> &'static str;
}
impl ProfileLeaseLogging for ProfileLease {
    fn kind_string(&self) -> &'static str {
        match self.kind() {
            ProfileLeaseKind::Reusable => "reusable",
            ProfileLeaseKind::Temporary => "temporary",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use krometrail_core::ManagedProfile;
    use std::process::Command;

    #[tokio::test]
    async fn attach_validation_has_no_managed_side_effects() {
        let endpoint = attach_endpoint("ws://127.0.0.1:9222/devtools/browser/test")
            .await
            .unwrap();
        assert_eq!(endpoint.redacted_label(), "127.0.0.1:9222");
    }

    #[test]
    fn omitted_initial_url_seeds_recordable_about_blank_for_each_focus_mode() {
        for focus in [
            krometrail_core::BrowserFocusPolicy::Foreground,
            krometrail_core::BrowserFocusPolicy::Preserve,
        ] {
            let mut request = LaunchBrowser::new(ManagedProfile::Temporary);
            request.focus = focus;
            assert_eq!(initial_browser_url(&request), "about:blank");
        }
    }

    #[test]
    fn active_port_file_parser_accepts_chrome_output_and_rejects_tampering_shapes() {
        assert_eq!(
            parse_devtools_active_port("43127\n/devtools/browser/browser-id-1\n"),
            Ok(DevToolsActivePort {
                port: 43127,
                browser_path: "/devtools/browser/browser-id-1".to_owned(),
            })
        );
        for contents in [
            "0\n/devtools/browser/id\n",
            "9222\n/devtools/page/id\n",
            "9222\n/devtools/browser/id/extra\n",
            "9222\n/devtools/browser/id\nattacker\n",
            "not-a-port\n/devtools/browser/id\n",
        ] {
            assert!(
                parse_devtools_active_port(contents).is_err(),
                "{contents:?}"
            );
        }
    }

    #[tokio::test]
    async fn endpoint_wait_reports_process_exit_without_an_active_port() {
        let profile = tempfile::tempdir().unwrap();
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit 0"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "exit 0"]);
            command
        };
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let child = command.spawn().unwrap();
        let mut process = ManagedChromeProcess::from_child(child);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_endpoint(profile.path(), &mut process),
        )
        .await
        .expect("a terminated child must not wait for the startup deadline");
        assert!(matches!(result, Err(LaunchError::ProcessTerminated)));
        process.force_kill_now();
    }
}
