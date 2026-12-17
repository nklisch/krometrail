//! Own the X server independently so terminating Chrome never signals its display.
use super::{LaunchError, ManagedChromeProcess, vulkan};
use krometrail_core::NonEmptyText;
use std::{
    io::Write,
    process::{Command, Stdio},
    time::Duration,
};
use tempfile::NamedTempFile;

pub(super) struct Server {
    pub process: ManagedChromeProcess,
    pub authority: Option<NamedTempFile>,
    pub gamescope: Option<NonEmptyText>,
}

// A private MIT-MAGIC-COOKIE-1 record. FamilyWild and an empty display number
// allow Xvfb to allocate a free display atomically with -displayfd.
fn authority() -> std::io::Result<NamedTempFile> {
    let mut file = NamedTempFile::new()?;
    file.write_all(b"\xff\xff\0\0\0\0\0\x12MIT-MAGIC-COOKIE-1\0\x10")?;
    file.write_all(uuid::Uuid::new_v4().as_bytes())?;
    Ok(file)
}

pub(super) async fn start(
    chrome: &mut Command,
    mode: krometrail_core::BrowserDisplay,
    timeout: Duration,
) -> Result<Server, LaunchError> {
    if mode == krometrail_core::BrowserDisplay::VirtualCpu {
        return attempt(chrome, None, timeout).await;
    }
    let devices = vulkan::Devices::discover().await?;
    let first = devices.first().ok_or(LaunchError::NoDevice)?;
    let failure = match attempt(chrome, Some((&devices, first)), timeout).await {
        Err(error) => error,
        result => return result,
    };
    let LaunchError::DeviceCreation { ref device, .. } = failure else {
        return Err(failure);
    };
    let Some(next) = devices.alternate(device) else {
        return Err(failure);
    };
    match attempt(chrome, Some((&devices, next)), timeout).await {
        Ok(mut server) => {
            if let Some(selected) = server.gamescope.take() {
                server.gamescope = Some(
                    NonEmptyText::new(format!("{} after {failure}", selected.as_str())).unwrap(),
                );
            }
            Ok(server)
        }
        Err(LaunchError::DeviceCreation { device, code, .. }) => Err(LaunchError::DeviceCreation {
            device,
            code,
            previous: format!(" after {failure}"),
        }),
        Err(error) => Err(error),
    }
}

async fn attempt(
    chrome: &mut Command,
    device: Option<(&vulkan::Devices, &str)>,
    timeout: Duration,
) -> Result<Server, LaunchError> {
    let unavailable = || {
        if device.is_some() {
            LaunchError::VirtualUnavailable
        } else {
            LaunchError::XvfbUnavailable
        }
    };
    let ready = NamedTempFile::new().map_err(|_| unavailable())?;
    let mut authority_file = None;
    let mut server = if let Some((_, id)) = device {
        let mut command = Command::new("gamescope");
        command
            .args([
                "--backend",
                "headless",
                "-W",
                "1440",
                "-H",
                "900",
                "--prefer-vk-device",
                id,
                "--ready-fd",
            ])
            .arg(ready.path())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        vulkan::restrict_drivers(&mut command, id)?;
        command
    } else {
        let auth = authority().map_err(|_| unavailable())?;
        let mut command = Command::new("Xvfb");
        command
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "1440x900x24",
                "-nolisten",
                "tcp",
                "-extension",
                "GLX",
                "-auth",
            ])
            .arg(auth.path())
            .stdout(ready.reopen().map_err(|_| unavailable())?)
            .stderr(Stdio::null());
        chrome.env("XAUTHORITY", auth.path());
        authority_file = Some(auth);
        command
    };
    server
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null());
    let mut process = ManagedChromeProcess::spawn(&mut server).map_err(|_| unavailable())?;
    let mut monitor = if let Some((devices, _)) = device {
        Some(vulkan::monitor(
            process.take_stderr().ok_or_else(unavailable)?,
            devices.clone(),
        )?)
    } else {
        None
    };
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !process.is_alive() {
            if let (Some(rx), Some((_, preferred))) = (&mut monitor, device) {
                let _ = tokio::time::timeout(
                    Duration::from_millis(500),
                    rx.wait_for(|d| d.failure.is_some()),
                )
                .await;
                let diagnostic = rx.borrow();
                if let Some(code) = diagnostic.failure {
                    return Err(LaunchError::DeviceCreation {
                        device: diagnostic.selected.as_deref().unwrap_or(preferred).into(),
                        code,
                        previous: String::new(),
                    });
                }
            }
            return Err(unavailable());
        }
        let text = std::fs::read_to_string(ready.path()).map_err(|_| unavailable())?;
        if text.ends_with('\n') {
            let number = if device.is_some() {
                text.split_whitespace()
                    .next()
                    .and_then(|s| s.strip_prefix(':'))
                    .ok_or_else(unavailable)?
            } else {
                text.trim()
            }
            .parse::<u16>()
            .map_err(|_| unavailable())?;
            chrome.env("DISPLAY", format!(":{number}"));
            let gamescope = device.map(|(_, id)| {
                let selected = monitor.as_ref().and_then(|rx| rx.borrow().selected.clone());
                NonEmptyText::new(format!(
                    "gamescope device {}",
                    selected.as_deref().unwrap_or(id)
                ))
                .unwrap()
            });
            return Ok(Server {
                process,
                authority: authority_file,
                gamescope,
            });
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(unavailable());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
