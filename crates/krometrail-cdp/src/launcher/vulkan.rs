//! Gamescope device order and privacy-bounded startup diagnostics.
use super::LaunchError;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::watch,
};

const SETTING: &str = "KROMETRAIL_VK_DEVICE";

#[derive(Default, Clone)]
pub(super) struct Devices {
    entries: Vec<(String, String)>,
    preferred: Option<String>,
}

fn device_id(value: &str) -> Option<String> {
    let (vendor, device) = value.split_once(':')?;
    if [vendor, device]
        .iter()
        .all(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        Some(value.to_ascii_lowercase())
    } else {
        None
    }
}

impl Devices {
    pub(super) async fn discover() -> Result<Self, LaunchError> {
        let preferred = std::env::var_os(SETTING)
            .map(|v| {
                v.to_str()
                    .and_then(device_id)
                    .ok_or(LaunchError::InvalidDevice)
            })
            .transpose()?;
        let probe = Command::new("vulkaninfo")
            .arg("--summary")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output();
        let entries = match tokio::time::timeout(Duration::from_secs(3), probe).await {
            Ok(Ok(output)) if output.status.success() => {
                parse(&String::from_utf8_lossy(&output.stdout))
            }
            _ => Vec::new(),
        };
        Ok(Self { entries, preferred })
    }

    pub(super) fn first(&self) -> Option<&str> {
        self.preferred.as_deref().or_else(|| {
            self.entries
                .iter()
                .find(|e| !e.0.starts_with("10de:"))
                .map(|e| e.0.as_str())
        })
    }

    pub(super) fn alternate(&self, failed: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|e| e.0 != failed && !e.0.starts_with("10de:"))
            .map(|e| e.0.as_str())
    }

    fn report(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "virtual display preference: {}",
            self.first().unwrap_or("none (use virtual_cpu)")
        )];
        if self.entries.is_empty() {
            lines.push("Vulkan devices unavailable (check vulkaninfo --summary)".into());
        }
        for (id, name) in &self.entries {
            lines.push(format!("Vulkan device {id}: {name}"));
        }
        lines
    }
}

pub async fn virtual_display_report() -> Vec<String> {
    if !cfg!(target_os = "linux") {
        return vec![];
    }
    match Devices::discover().await {
        Ok(devices) => devices.report(),
        Err(error) => vec![error.to_string()],
    }
}

fn parse(summary: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for block in summary.split("\nGPU").skip(1) {
        let field = |key: &str| {
            block
                .lines()
                .filter_map(|l| l.split_once('='))
                .find(|(k, _)| k.trim() == key)
                .map(|(_, v)| v.trim())
        };
        // Software Vulkan implementations cannot provide gamescope's DRM device.
        if field("deviceType").is_some_and(|v| v.ends_with("_CPU")) {
            continue;
        }
        let hex = |key| u16::from_str_radix(field(key)?.strip_prefix("0x")?, 16).ok();
        if let (Some(vendor), Some(device), Some(name)) =
            (hex("vendorID"), hex("deviceID"), field("deviceName"))
            && !name.contains(char::is_control)
        {
            entries.push((format!("{vendor:04x}:{device:04x}"), name.to_owned()));
        }
    }
    entries
}

#[derive(Default, Clone)]
pub(super) struct Diagnostic {
    pub selected: Option<String>,
    pub failure: Option<i32>,
}

impl Diagnostic {
    fn observe(&mut self, line: &str, devices: &Devices) {
        if let Some((_, name)) = line.split_once("selecting physical device '")
            && let Some((name, _)) = name.split_once("':")
        {
            self.selected = devices
                .entries
                .iter()
                .find(|e| e.1 == name)
                .map(|e| e.0.clone());
        }
        if let Some((_, code)) = line.split_once("vkCreateDevice failed (")
            && let Some((code, _)) = code.split_once(')')
        {
            self.failure = code.parse().ok();
        }
    }
}

// Drain even after readiness so a chatty browser cannot stall on a full pipe.
// Only known device ids and numeric VkResult values cross the task boundary.
pub(super) fn monitor(
    stderr: std::process::ChildStderr,
    devices: Devices,
) -> Result<watch::Receiver<Diagnostic>, LaunchError> {
    let stderr = tokio::process::ChildStderr::from_std(stderr)
        .map_err(|_| LaunchError::VirtualUnavailable)?;
    let (tx, rx) = watch::channel(Diagnostic::default());
    tokio::spawn(async move {
        let mut input = BufReader::new(stderr);
        let mut line = Vec::new();
        while !tx.is_closed() {
            line.clear();
            match (&mut input).take(8192).read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => tx.send_modify(|d| d.observe(&String::from_utf8_lossy(&line), &devices)),
            }
        }
        let _ = tokio::io::copy(&mut input, &mut tokio::io::sink()).await;
    });
    Ok(rx)
}

// --prefer-vk-device is a hint. Limit the Vulkan loader itself to known
// non-NVIDIA drivers so gamescope cannot silently fall back to NVIDIA.
pub(super) fn restrict_drivers(
    command: &mut std::process::Command,
    id: &str,
) -> Result<(), LaunchError> {
    if id.starts_with("10de:") {
        return Ok(());
    }
    let manifests = std::env::var_os("VK_DRIVER_FILES")
        .or_else(|| std::env::var_os("VK_ICD_FILENAMES"))
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_else(|| {
            [
                "/usr/share/vulkan/icd.d",
                "/etc/vulkan/icd.d",
                "/usr/local/share/vulkan/icd.d",
            ]
            .iter()
            .flat_map(|dir| {
                std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path())
            })
            .collect()
        });
    let allowed = manifests.into_iter().filter(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                [
                    "radeon_icd",
                    "intel_icd",
                    "intel_hasvk_icd",
                    "amd_icd",
                    "amd_pro_icd",
                    "freedreno_icd",
                    "panfrost_icd",
                    "broadcom_icd",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                    && name.ends_with(".json")
            })
    });
    let files = std::env::join_paths(allowed).map_err(|_| LaunchError::NoDevice)?;
    if files.is_empty() {
        return Err(LaunchError::NoDevice);
    }
    command
        .env("VK_DRIVER_FILES", &files)
        .env("VK_ICD_FILENAMES", &files)
        .env_remove("VK_ADD_DRIVER_FILES");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_requires_explicit_preference_even_during_retry() {
        let mut devices = Devices {
            entries: vec![
                ("10de:0001".into(), "A".into()),
                ("1111:0002".into(), "B".into()),
            ],
            preferred: None,
        };
        assert_eq!(devices.first(), Some("1111:0002"));
        assert_eq!(devices.alternate("1111:0002"), None);
        devices.preferred = device_id("10DE:0001");
        assert_eq!(devices.first(), Some("10de:0001"));
        assert_eq!(devices.alternate("10de:0001"), Some("1111:0002"));
        assert_eq!(device_id("10de:0001 --other"), None);
    }

    #[test]
    fn doctor_and_launch_share_hardware_order_and_filter_software() {
        let devices = Devices {
            entries: parse(
                "Devices:\nGPU0:\nvendorID = 0x1111\ndeviceID = 0x1\ndeviceName = Card\nGPU1:\nvendorID = 0x2222\ndeviceID = 0x2\ndeviceName = Software\ndeviceType = PHYSICAL_DEVICE_TYPE_CPU",
            ),
            preferred: None,
        };
        assert_eq!(
            devices.report(),
            [
                "virtual display preference: 1111:0001",
                "Vulkan device 1111:0001: Card"
            ]
        );
        let mut diagnostic = Diagnostic::default();
        diagnostic.observe(
            "vulkan: selecting physical device 'Card': queue family 1",
            &devices,
        );
        diagnostic.observe("vkCreateDevice failed with a high-priority queue", &devices);
        assert_eq!(diagnostic.selected.as_deref(), devices.first());
        assert_eq!(diagnostic.failure, None);
    }
}
