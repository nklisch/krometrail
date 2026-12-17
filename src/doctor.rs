//! Discovery-only `doctor` composition.
//!
//! Doctor answers two read-only questions: can this machine supply a compatible
//! browser, and is this installation stale relative to other local Krometrail
//! installs? It invokes the existing bounded discovery authority directly
//! instead of going through the recording runtime, so no instance ownership,
//! cache reclamation or recovery, storage validation, or recording-only
//! configuration parsing ever runs for it. An unusable storage root or an
//! invalid `KROMETRAIL_DISK_BUDGET_BYTES` / `KROMETRAIL_RETENTION_MAX_AGE_SECS`
//! value therefore cannot block discovery. The only data-root side effect doctor
//! can produce is the process-wide best-effort diagnostic log owned by `main`.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use krometrail_cdp::{ChromeLauncher, LaunchError, LauncherConfig, SystemChromeLauncher};
use krometrail_core::{ErrorCode, KrometrailError, NonEmptyText, Result, RetryAdvice};

use crate::app::data_directory;

type Semver = (u64, u64, u64);

/// Read-only local version comparison derived from installed plugin stores and markers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct LocalVersionCheck {
    pub(crate) current: String,
    pub(crate) newer_local: Option<String>,
    pub(crate) older_plugin: Option<String>,
}

/// The doctor command, composed from the discovery seam alone.
pub(crate) struct Doctor {
    launcher: Arc<dyn ChromeLauncher>,
    version_check: LocalVersionCheck,
}

impl Doctor {
    /// Composes doctor with the production discovery authority. The launcher's
    /// profile configuration is inert here: doctor only ever asks for
    /// installations and never launches a browser or lists profiles.
    pub(crate) fn with_system_launcher() -> Self {
        Self::with_version_check(
            Arc::new(SystemChromeLauncher::new(LauncherConfig::default())),
            inspect_local_versions_from_env(env!("CARGO_PKG_VERSION")),
        )
    }

    #[cfg(test)]
    pub(crate) fn new(launcher: Arc<dyn ChromeLauncher>) -> Self {
        Self::with_version_check(
            launcher,
            LocalVersionCheck {
                current: env!("CARGO_PKG_VERSION").to_owned(),
                newer_local: None,
                older_plugin: None,
            },
        )
    }

    pub(crate) fn with_version_check(
        launcher: Arc<dyn ChromeLauncher>,
        version_check: LocalVersionCheck,
    ) -> Self {
        Self {
            launcher,
            version_check,
        }
    }

    /// Reports the discovered installations, or the stable `browser_not_found`
    /// error when none exist.
    pub(crate) async fn run(&self) -> Result<DoctorOutcome> {
        let installations = self
            .launcher
            .installations()
            .await
            .map_err(doctor_launcher_error)?;
        if installations.is_empty() {
            return Err(browser_not_found());
        }
        Ok(DoctorOutcome {
            installation_count: installations.len(),
            version_check: self.version_check.clone(),
        })
    }
}

/// What doctor found. The stdout contract has exactly one owner here.
#[derive(Debug)]
pub(crate) struct DoctorOutcome {
    installation_count: usize,
    version_check: LocalVersionCheck,
}

impl DoctorOutcome {
    pub(crate) fn report_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!(
                "browser available: {} installation(s)",
                self.installation_count
            ),
            format!("krometrail version: {}", self.version_check.current),
        ];
        if let Some(newer) = &self.version_check.newer_local {
            lines.push(format!(
                "warning: stale installation (this binary is {}, newer local install {} found); update this binary",
                self.version_check.current, newer
            ));
        }
        if let Some(older) = &self.version_check.older_plugin {
            lines.push(format!(
                "warning: stale plugin installation ({} found, this binary is {}); update your harness plugin",
                older, self.version_check.current
            ));
        }
        lines
    }
}

fn inspect_local_versions_from_env(current_version: &str) -> LocalVersionCheck {
    let explicit_data_dir =
        std::env::var_os("KROMETRAIL_DATA_DIR").filter(|value| !value.is_empty());
    if let Some(data_dir) = explicit_data_dir {
        // Keep KROMETRAIL_DATA_DIR overrides hermetic so tests and isolated setups only inspect
        // that root instead of the operator's ambient home directory.
        return inspect_local_versions(
            current_version,
            &[PathBuf::from(data_dir).join("plugin")],
            None,
        );
    }

    let mut managed_roots = vec![data_directory().join("plugin")];
    for key in [
        "KROMETRAIL_MANAGED_ROOT",
        "PLUGIN_DATA",
        "CLAUDE_PLUGIN_DATA",
    ] {
        if let Some(root) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            managed_roots.push(PathBuf::from(root));
        }
    }
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    if let Some(home_dir) = &home {
        collect_claude_plugin_data_roots(home_dir, &mut managed_roots);
    }
    inspect_local_versions(current_version, &managed_roots, home.as_deref())
}

fn inspect_local_versions(
    current_version: &str,
    managed_roots: &[PathBuf],
    home: Option<&Path>,
) -> LocalVersionCheck {
    let mut check = LocalVersionCheck {
        current: current_version.to_owned(),
        newer_local: None,
        older_plugin: None,
    };
    let Some(current) = parse_semver(current_version) else {
        return check;
    };

    let mut highest_seen: Option<(Semver, String)> = None;
    let mut record_seen = |version_text: &str| {
        if let Some(parsed) = parse_semver(version_text)
            && highest_seen.as_ref().is_none_or(|(best, _)| parsed > *best)
        {
            highest_seen = Some((parsed, version_text.to_owned()));
        }
    };

    for root in managed_roots {
        for version_text in read_managed_versions_dir(&root.join("versions")) {
            record_seen(&version_text);
        }
    }

    let mut oldest_stale_plugin: Option<(Semver, String)> = None;
    if let Some(home_dir) = home {
        for active_version in read_active_plugin_versions(home_dir) {
            record_seen(&active_version);
            if let Some(parsed) = parse_semver(&active_version)
                && parsed < current
                && oldest_stale_plugin
                    .as_ref()
                    .is_none_or(|(oldest, _)| parsed < *oldest)
            {
                oldest_stale_plugin = Some((parsed, active_version));
            }
        }
    }

    if let Some((best, text)) = highest_seen
        && best > current
    {
        check.newer_local = Some(text);
    }
    if let Some((_, text)) = oldest_stale_plugin {
        check.older_plugin = Some(text);
    }
    check
}

fn collect_claude_plugin_data_roots(home: &Path, roots: &mut Vec<PathBuf>) {
    let data_dir = home.join(".claude").join("plugins").join("data");
    let Ok(entries) = fs::read_dir(data_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("krometrail") && entry.path().is_dir() {
            roots.push(entry.path());
        }
    }
}

fn read_managed_versions_dir(versions_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return Vec::new();
    };
    let mut versions = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if parse_semver(&name).is_none() {
            continue;
        }
        if path.join("krometrail").is_file() || path.join("krometrail.exe").is_file() {
            versions.push(name);
        }
    }
    versions
}

fn read_active_plugin_versions(home: &Path) -> Vec<String> {
    let mut active = Vec::new();

    // Claude Code records the currently active plugin version in installed_plugins.json.
    let claude_installed = home
        .join(".claude")
        .join("plugins")
        .join("installed_plugins.json");
    if let Ok(content) = fs::read_to_string(claude_installed)
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&content)
        && let Some(plugins) = json.get("plugins").and_then(serde_json::Value::as_object)
    {
        for (key, entries) in plugins {
            if !key.starts_with("krometrail@") {
                continue;
            }
            if let Some(entries) = entries.as_array() {
                for entry in entries {
                    if let Some(version) = entry
                        .get("version")
                        .and_then(serde_json::Value::as_str)
                        .filter(|value| parse_semver(value).is_some())
                    {
                        active.push(version.to_owned());
                    }
                }
            }
        }
    }

    // Codex caches plugin versions per marketplace under ~/.codex/plugins/cache/<mp>/krometrail/<ver>/version.
    let codex_cache = home.join(".codex").join("plugins").join("cache");
    if let Ok(marketplaces) = fs::read_dir(codex_cache) {
        for marketplace in marketplaces.flatten() {
            let plugin_dir = marketplace.path().join("krometrail");
            let Ok(versions) = fs::read_dir(plugin_dir) else {
                continue;
            };
            let mut best_in_marketplace: Option<(Semver, String)> = None;
            for version_dir in versions.flatten() {
                let marker = version_dir.path().join("version");
                let Ok(raw) = fs::read_to_string(marker) else {
                    continue;
                };
                let trimmed = raw.trim();
                if let Some(parsed) = parse_semver(trimmed)
                    && best_in_marketplace
                        .as_ref()
                        .is_none_or(|(best, _)| parsed > *best)
                {
                    best_in_marketplace = Some((parsed, trimmed.to_owned()));
                }
            }
            if let Some((_, version)) = best_in_marketplace {
                active.push(version);
            }
        }
    }

    active
}

fn parse_semver(value: &str) -> Option<Semver> {
    let mut parts = value.trim().split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Maps launcher failures onto the stable error surface without leaking
/// executable or profile paths, matching the connector's error discipline.
fn doctor_launcher_error(error: LaunchError) -> KrometrailError {
    let code = error.stable_code();
    let message = match code {
        ErrorCode::BrowserNotFound => "no supported browser installation was found",
        _ => "browser discovery failed",
    };
    KrometrailError::new(
        code,
        NonEmptyText::new(message).expect("static doctor error message is non-empty"),
    )
    .with_retry(RetryAdvice::AfterRecovery)
    .with_recovery(
        NonEmptyText::new("install Chrome or Chromium, then run doctor again")
            .expect("static doctor recovery message is non-empty"),
    )
}

fn browser_not_found() -> KrometrailError {
    KrometrailError::new(
        ErrorCode::BrowserNotFound,
        NonEmptyText::new("no supported browser installation was found")
            .expect("static browser error message is non-empty"),
    )
    .with_retry(RetryAdvice::AfterRecovery)
    .with_recovery(
        NonEmptyText::new("install Chrome or Chromium, then run doctor again")
            .expect("static browser recovery message is non-empty"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use krometrail_cdp::launcher::LauncherFuture;
    use krometrail_core::{
        BrowserInstallation, BrowserInstallationSource, BrowserProduct, BrowserProductVersion,
        LaunchBrowser, ManagedProfileSummary,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeLauncher {
        installations: Vec<BrowserInstallation>,
        // `LaunchError` is not `Clone`, and the trait hands the fake only
        // `&self`, so the fake stores a constructor and builds it per call.
        error: Option<fn() -> LaunchError>,
        installation_calls: AtomicUsize,
    }

    impl FakeLauncher {
        fn finding(installations: Vec<BrowserInstallation>) -> Self {
            Self {
                installations,
                error: None,
                installation_calls: AtomicUsize::new(0),
            }
        }

        fn failing(error: fn() -> LaunchError) -> Self {
            Self {
                installations: Vec::new(),
                error: Some(error),
                installation_calls: AtomicUsize::new(0),
            }
        }
    }

    impl ChromeLauncher for FakeLauncher {
        fn installations(
            &self,
        ) -> LauncherFuture<'_, Result<Vec<BrowserInstallation>, LaunchError>> {
            self.installation_calls.fetch_add(1, Ordering::SeqCst);
            let error = self.error;
            let installations = self.installations.clone();
            Box::pin(async move {
                if let Some(make_error) = error {
                    return Err(make_error());
                }
                Ok(installations)
            })
        }

        fn managed_profiles(
            &self,
        ) -> LauncherFuture<'_, Result<Vec<ManagedProfileSummary>, LaunchError>> {
            panic!("doctor must not enumerate managed profiles");
        }

        fn launch(
            &self,
            _request: &LaunchBrowser,
        ) -> LauncherFuture<'_, Result<krometrail_cdp::LaunchedChrome, LaunchError>> {
            panic!("doctor must never launch a browser");
        }
    }

    fn installation(executable: &str) -> BrowserInstallation {
        BrowserInstallation::new(
            executable,
            BrowserInstallationSource::PathLookup,
            BrowserProduct::Chrome,
            BrowserProductVersion::new("123.4.5.6").unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn doctor_reports_discovered_installations_without_touching_the_browser() {
        let launcher = Arc::new(FakeLauncher::finding(vec![
            installation("/usr/bin/fixture-chrome"),
            installation("/usr/bin/fixture-chromium"),
        ]));
        let doctor = Doctor::new(Arc::clone(&launcher) as Arc<dyn ChromeLauncher>);

        let outcome = doctor.run().await.unwrap();

        assert_eq!(
            outcome.report_lines(),
            vec![
                "browser available: 2 installation(s)".to_owned(),
                format!("krometrail version: {}", env!("CARGO_PKG_VERSION")),
            ]
        );
        assert_eq!(launcher.installation_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn doctor_flags_stale_binary_and_stale_plugin_versions_without_paths() {
        let scratch = tempfile::tempdir().unwrap();
        let managed_root = scratch.path().join("plugin");
        let newer_dir = managed_root.join("versions").join("2.0.0");
        fs::create_dir_all(&newer_dir).unwrap();
        fs::write(newer_dir.join("krometrail"), b"stub").unwrap();

        let stale_binary =
            inspect_local_versions("1.8.0", std::slice::from_ref(&managed_root), None);
        assert_eq!(stale_binary.newer_local.as_deref(), Some("2.0.0"));
        assert!(stale_binary.older_plugin.is_none());

        let home = scratch.path().join("home");
        let claude_plugins = home.join(".claude").join("plugins");
        fs::create_dir_all(&claude_plugins).unwrap();
        fs::write(
            claude_plugins.join("installed_plugins.json"),
            r#"{"plugins":{"krometrail@nklisch-skills":[{"version":"1.7.1"}]}}"#,
        )
        .unwrap();

        let stale_plugin = inspect_local_versions("1.9.0", &[], Some(&home));
        assert!(stale_plugin.newer_local.is_none());
        assert_eq!(stale_plugin.older_plugin.as_deref(), Some("1.7.1"));

        let launcher = Arc::new(FakeLauncher::finding(vec![installation(
            "/usr/bin/fixture-chrome",
        )]));
        let doctor = Doctor::with_version_check(launcher, stale_binary);
        let lines = doctor.run().await.unwrap().report_lines();
        assert!(lines.iter().any(|line| line.contains("stale installation")));
        assert!(
            !lines
                .iter()
                .any(|line| line.contains(&scratch.path().display().to_string()))
        );
    }

    #[tokio::test]
    async fn doctor_reports_the_explicit_browser_not_found_error_without_a_browser() {
        let launcher = Arc::new(FakeLauncher::finding(Vec::new()));
        let doctor = Doctor::new(Arc::clone(&launcher) as Arc<dyn ChromeLauncher>);

        let error = doctor.run().await.unwrap_err();

        assert_eq!(error.code, ErrorCode::BrowserNotFound);
        assert_eq!(
            error.message.as_str(),
            "no supported browser installation was found"
        );
        assert_eq!(error.retry, RetryAdvice::AfterRecovery);
        assert_eq!(
            error.recovery.as_ref().map(|recovery| recovery.as_str()),
            Some("install Chrome or Chromium, then run doctor again")
        );
        assert_eq!(launcher.installation_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn doctor_maps_launcher_failures_onto_stable_errors() {
        let launcher = Arc::new(FakeLauncher::failing(|| LaunchError::ExecutableUnavailable));
        let doctor = Doctor::new(launcher);

        let error = doctor.run().await.unwrap_err();

        assert_eq!(error.code, ErrorCode::BrowserNotFound);
        assert_eq!(
            error.message.as_str(),
            "no supported browser installation was found"
        );
    }
}
