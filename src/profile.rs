//! Interactive headed profile management for signing in once and sharing across harnesses.
//!
//! `krometrail profile open` launches a visible Chrome window backed by the exact same managed
//! profile root and exclusive lease as `krometrail mcp`, without opening a remote-debugging port.
//! Krometrail never reads, prints, or exports cookies, credentials, or profile contents.

use std::{
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use krometrail_cdp::{
    ManagedChromeProcess, ProfileError, ProfileLease, ProfilePolicy, discover_installations,
    list_reusable_profiles, set_reusable_profile_policy,
};
use krometrail_core::{
    BrowserDisplay, ErrorCode, KrometrailError, LaunchBrowser, ManagedProfile, NonEmptyText,
    ProfileIdentity, Result, RetryAdvice, SHARED_AGENT_PROFILE_NAME,
};

const CLI_HOLDER_OWNER: &str = "krometrail-cli";
const GRACEFUL_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn open_profile(
    profile_root: &Path,
    name: &str,
    initial_url: Option<String>,
    protect_override: Option<bool>,
) -> Result<()> {
    let identity = ProfileIdentity::new(name)?;
    let requested = ManagedProfile::Reusable {
        name: identity.clone(),
    };
    let mut validation_request = LaunchBrowser::new(requested.clone());
    validation_request.display = BrowserDisplay::Desktop;
    validation_request.initial_url = initial_url.clone();
    validation_request.validate()?;

    let installations = discover_installations(None);
    let Some(executable) = installations
        .first()
        .map(|installation| installation.executable.clone())
    else {
        return Err(KrometrailError::new(
            ErrorCode::BrowserNotFound,
            NonEmptyText::new("no supported browser installation was found")
                .expect("static error message is non-empty"),
        )
        .with_retry(RetryAdvice::AfterRecovery)
        .with_recovery(
            NonEmptyText::new("install Chrome or Chromium, then run krometrail doctor")
                .expect("static recovery message is non-empty"),
        ));
    };

    let mut lease = ProfileLease::acquire_with_owner(profile_root, &requested, CLI_HOLDER_OWNER)
        .map_err(profile_error_to_core)?;
    let desired_protect = match protect_override {
        Some(explicit) => Some(explicit),
        None if !lease.has_persisted_policy() && identity.as_str() == SHARED_AGENT_PROFILE_NAME => {
            Some(true)
        }
        None => None,
    };
    if let Some(protect_session) = desired_protect {
        lease
            .set_policy(ProfilePolicy { protect_session })
            .map_err(profile_error_to_core)?;
    }
    let session_protected = lease.protect_session();

    let mut command = Command::new(&executable);
    command
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(format!("--user-data-dir={}", lease.path().display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(url) = initial_url.as_deref() {
        command.arg(url);
    }

    let mut process = ManagedChromeProcess::spawn(&mut command).map_err(|_| {
        KrometrailError::new(
            ErrorCode::BrowserLaunchFailed,
            NonEmptyText::new("failed to launch Chrome for manual sign-in")
                .expect("static launch error is non-empty"),
        )
    })?;

    println!(
        "Opening managed profile \"{}\" in Chrome{}. Sign in to the sites you need, then close the browser window.",
        identity.as_str(),
        if session_protected {
            " (session protection enabled: evaluate_page disabled for agents)"
        } else {
            ""
        }
    );

    let terminated = tokio::select! {
        result = process.wait_for_termination() => result.map(|_| ()),
        _ = shutdown_signal() => {
            process.terminate(GRACEFUL_CLOSE_TIMEOUT).await.map(|_| ())
        }
    };

    drop(process);
    lease.release();

    if terminated.is_err() {
        return Err(KrometrailError::new(
            ErrorCode::ShutdownIncomplete,
            NonEmptyText::new("browser shutdown was incomplete")
                .expect("static shutdown error is non-empty"),
        ));
    }

    println!(
        "Managed profile \"{}\" closed and ready for agents.",
        identity.as_str()
    );
    Ok(())
}

pub(crate) fn set_profile_protection(
    profile_root: &Path,
    name: &str,
    protect_session: bool,
) -> Result<String> {
    let identity = ProfileIdentity::new(name)?;
    set_reusable_profile_policy(
        profile_root,
        &identity,
        CLI_HOLDER_OWNER,
        ProfilePolicy { protect_session },
    )
    .map_err(profile_error_to_core)?;
    if protect_session {
        Ok(format!(
            "Session protection enabled on managed profile \"{}\" (evaluate_page disabled for agents).",
            identity.as_str()
        ))
    } else {
        Ok(format!(
            "Session protection disabled on managed profile \"{}\" (evaluate_page allowed for agents).",
            identity.as_str()
        ))
    }
}

pub(crate) fn list_profiles(profile_root: &Path) -> Result<Vec<String>> {
    let profiles = list_reusable_profiles(profile_root).map_err(profile_error_to_core)?;
    if profiles.is_empty() {
        return Ok(vec!["no managed profiles found".to_owned()]);
    }
    Ok(profiles
        .into_iter()
        .map(|profile| {
            let suffix = if profile.protected { ", protected" } else { "" };
            match (profile.in_use, profile.holder) {
                (true, Some(holder)) => {
                    format!("{} (in use by {holder}{suffix})", profile.identity.as_str())
                }
                (true, None) => format!("{} (in use{suffix})", profile.identity.as_str()),
                (false, _) => format!("{} (idle{suffix})", profile.identity.as_str()),
            }
        })
        .collect())
}

fn profile_error_to_core(error: ProfileError) -> KrometrailError {
    match error {
        ProfileError::InvalidName => KrometrailError::new(
            ErrorCode::InvalidInput,
            NonEmptyText::new("managed profile name is invalid")
                .expect("static invalid profile message is non-empty"),
        )
        .with_recovery(
            NonEmptyText::new("use ASCII letters, digits, dots, underscores, or hyphens")
                .expect("static invalid profile recovery is non-empty"),
        ),
        ProfileError::InUse {
            holder: Some(holder),
        } => {
            let label = holder.display_label();
            KrometrailError::new(
                ErrorCode::ProfileInUse,
                NonEmptyText::new(format!(
                    "managed browser profile is already in use by {label}"
                ))
                .expect("profile-in-use message is non-empty"),
            )
            .with_retry(RetryAdvice::AfterRecovery)
            .with_recovery(
                NonEmptyText::new(format!(
                    "wait for {label} to finish or close its browser session, then retry"
                ))
                .expect("profile-in-use recovery is non-empty"),
            )
        }
        ProfileError::InUse { holder: None } => KrometrailError::new(
            ErrorCode::ProfileInUse,
            NonEmptyText::new("managed browser profile is already in use")
                .expect("static profile-in-use message is non-empty"),
        )
        .with_retry(RetryAdvice::AfterRecovery)
        .with_recovery(
            NonEmptyText::new("close the other session using this profile, then retry")
                .expect("static profile-in-use recovery is non-empty"),
        ),
        ProfileError::Root | ProfileError::Prepare => KrometrailError::new(
            ErrorCode::BrowserLaunchFailed,
            NonEmptyText::new("managed profile directory could not be prepared")
                .expect("static prepare error is non-empty"),
        ),
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(sig) = term.as_mut() {
                    let _ = sig.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "krometrail-cli-profile-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn list_profiles_reports_idle_and_in_use_holder_without_paths() {
        let root = temp_root();
        assert_eq!(
            list_profiles(&root).unwrap(),
            vec!["no managed profiles found".to_owned()]
        );

        let idle_profile = ManagedProfile::Reusable {
            name: ProfileIdentity::new("agents").unwrap(),
        };
        drop(ProfileLease::acquire_with_owner(&root, &idle_profile, "krometrail-cli").unwrap());

        let active_profile = ManagedProfile::Reusable {
            name: ProfileIdentity::new("work").unwrap(),
        };
        let active = ProfileLease::acquire_with_owner(&root, &active_profile, "codex").unwrap();

        let lines = list_profiles(&root).unwrap();
        assert_eq!(
            lines,
            vec![
                "agents (idle)".to_owned(),
                format!("work (in use by codex (pid {}))", std::process::id()),
            ]
        );
        for line in &lines {
            assert!(!line.contains(&root.display().to_string()));
        }

        drop(active);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn in_use_profile_error_names_current_holder() {
        let root = temp_root();
        let profile = ManagedProfile::Reusable {
            name: ProfileIdentity::new("agents").unwrap(),
        };
        let lease = ProfileLease::acquire_with_owner(&root, &profile, "claude-code").unwrap();
        let err = ProfileLease::acquire_with_owner(&root, &profile, CLI_HOLDER_OWNER)
            .err()
            .map(profile_error_to_core)
            .expect("second acquire must fail");
        assert_eq!(err.code, ErrorCode::ProfileInUse);
        assert!(
            err.message
                .as_str()
                .contains(&format!("claude-code (pid {})", std::process::id())),
            "unexpected message: {}",
            err.message
        );
        assert!(
            err.recovery
                .as_ref()
                .is_some_and(|r| r.as_str().contains("claude-code")),
            "unexpected recovery: {:?}",
            err.recovery
        );

        drop(lease);
        let _ = std::fs::remove_dir_all(root);
    }
}
