//! Exclusive ownership of Krometrail-managed profile directories.

use krometrail_core::{
    ManagedProfile, ProfileIdentity, ProfileRef, browser::ManagedProfileSummary,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use thiserror::Error;

static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

const LOCK_FILE_NAME: &str = ".krometrail.lock";
const POLICY_FILE_NAME: &str = ".krometrail-profile.json";
const MAX_LOCK_METADATA_BYTES: u64 = 512;
const MAX_HOLDER_OWNER_BYTES: usize = 48;

/// Operator-controlled security options persisted inside a reusable managed profile.
///
/// The policy is stored in the profile directory and loaded under the exclusive lease so agents
/// cannot weaken it through MCP parameters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProfilePolicy {
    /// Disables arbitrary page JavaScript evaluation (`evaluate_page` and JavaScript wait
    /// conditions) so agents using a signed-in profile cannot read cookies or storage tokens.
    #[serde(default)]
    pub protect_session: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfileLeaseKind {
    Reusable,
    Temporary,
}

/// Privacy-bounded identity of the process currently holding a managed profile lease.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProfileLockHolder {
    pub owner: String,
    pub pid: u32,
}

impl ProfileLockHolder {
    pub fn for_current_process(owner: &str) -> Self {
        Self {
            owner: sanitize_owner(owner).unwrap_or_else(|| "krometrail".to_owned()),
            pid: std::process::id(),
        }
    }

    pub fn display_label(&self) -> String {
        format!("{} (pid {})", self.owner, self.pid)
    }
}

/// Returns a closed, privacy-bounded owner label for the current MCP harness environment without
/// reading or forwarding filesystem paths or environment values.
pub fn detect_mcp_holder_owner() -> &'static str {
    if std::env::var_os("CLAUDE_PLUGIN_DATA").is_some()
        || std::env::var_os("CLAUDE_PLUGIN_ROOT").is_some()
        || std::env::var_os("CLAUDECODE").is_some()
    {
        return "claude-code";
    }
    if std::env::var_os("CODEX_HOME").is_some()
        || std::env::var_os("CODEX_SANDBOX").is_some()
        || std::env::var_os("CODEX_THREAD_ID").is_some()
    {
        return "codex";
    }
    if std::env::var_os("ANTIGRAVITY_AGENT").is_some()
        || std::env::var_os("PLUGIN_DATA")
            .and_then(|value| value.into_string().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("antigravity"))
    {
        return "antigravity";
    }
    "krometrail-mcp"
}

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("profile name is invalid")]
    InvalidName,
    #[error("profile is already in use")]
    InUse { holder: Option<ProfileLockHolder> },
    #[error("profile root could not be prepared")]
    Root,
    #[error("profile could not be prepared")]
    Prepare,
}

/// A held lock and its cleanup policy. The lock file is kept inside the profile so an existing
/// reusable profile is safe to reopen, while the temporary guard owns the complete directory.
pub struct ProfileLease {
    path: PathBuf,
    #[cfg(not(unix))]
    lock_path: PathBuf,
    lock: Option<File>,
    profile: ProfileRef,
    kind: ProfileLeaseKind,
    policy: ProfilePolicy,
    cleanup_temporary: bool,
}

impl ProfileLease {
    pub fn acquire(
        root: impl AsRef<Path>,
        requested: &ManagedProfile,
    ) -> Result<Self, ProfileError> {
        Self::acquire_with_owner(root, requested, detect_mcp_holder_owner())
    }

    pub fn acquire_with_owner(
        root: impl AsRef<Path>,
        requested: &ManagedProfile,
        owner: &str,
    ) -> Result<Self, ProfileError> {
        let root = root.as_ref();
        fs::create_dir_all(root).map_err(|_| ProfileError::Root)?;
        tighten_directory(root).map_err(|_| ProfileError::Root)?;
        let root = fs::canonicalize(root).map_err(|_| ProfileError::Root)?;
        let holder = ProfileLockHolder::for_current_process(owner);
        match requested {
            ManagedProfile::Reusable { name } => Self::acquire_reusable(&root, name, &holder),
            ManagedProfile::Temporary => Self::acquire_temporary(&root, &holder),
        }
    }

    pub(super) fn ncu(path: PathBuf, desktop: &str) -> Result<Self, ProfileError> {
        // NCU owns both the lock and cleanup. Expose its desktop id as the
        // temporary profile name so native input can target the same window.
        Ok(Self {
            path,
            #[cfg(not(unix))]
            lock_path: PathBuf::new(),
            lock: None,
            profile: ProfileRef::temporary(
                ProfileIdentity::new(desktop).map_err(|_| ProfileError::InvalidName)?,
            ),
            kind: ProfileLeaseKind::Temporary,
            policy: ProfilePolicy::default(),
            cleanup_temporary: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn profile_ref(&self) -> &ProfileRef {
        &self.profile
    }

    pub fn kind(&self) -> ProfileLeaseKind {
        self.kind
    }

    pub fn policy(&self) -> ProfilePolicy {
        self.policy
    }

    pub fn protect_session(&self) -> bool {
        self.policy.protect_session
    }

    /// Returns whether this profile already has a persisted policy file on disk.
    pub fn has_persisted_policy(&self) -> bool {
        self.path.join(POLICY_FILE_NAME).is_file()
    }

    /// Updates the persisted policy for this reusable profile while holding its exclusive lease.
    pub fn set_policy(&mut self, policy: ProfilePolicy) -> Result<(), ProfileError> {
        if self.kind != ProfileLeaseKind::Reusable {
            return Err(ProfileError::Prepare);
        }
        write_profile_policy(&self.path, policy).map_err(|_| ProfileError::Prepare)?;
        self.policy = policy;
        Ok(())
    }

    /// Release a lease without deleting reusable data. Temporary cleanup remains idempotent.
    pub fn release(mut self) {
        self.cleanup();
    }

    fn acquire_reusable(
        root: &Path,
        name: &ProfileIdentity,
        holder: &ProfileLockHolder,
    ) -> Result<Self, ProfileError> {
        validate_name(name.as_str())?;
        let profiles_root = root.join("profiles");
        fs::create_dir_all(&profiles_root).map_err(|_| ProfileError::Prepare)?;
        tighten_directory(&profiles_root).map_err(|_| ProfileError::Prepare)?;
        let profiles_root = fs::canonicalize(&profiles_root).map_err(|_| ProfileError::Prepare)?;
        if !profiles_root.starts_with(root) {
            return Err(ProfileError::InvalidName);
        }
        let path = profiles_root.join(name.as_str());
        fs::create_dir_all(&path).map_err(|_| ProfileError::Prepare)?;
        let path = fs::canonicalize(&path).map_err(|_| ProfileError::Prepare)?;
        if !path.starts_with(&profiles_root) || path != profiles_root.join(name.as_str()) {
            return Err(ProfileError::InvalidName);
        }
        tighten_directory(&path).map_err(|_| ProfileError::Prepare)?;
        let lock_path = path.join(LOCK_FILE_NAME);
        // Acquire the exclusive lease before touching profile contents so a contending caller
        // fails fast with holder details without chmodding or mutating a live browser's directory.
        let lock = exclusive_lock(&lock_path, holder)?;
        tighten_tree(&path).map_err(|_| ProfileError::Prepare)?;
        let _ = fs::remove_file(path.join("DevToolsActivePort"));
        let policy = read_profile_policy(&path).unwrap_or_default();
        Ok(Self {
            path,
            #[cfg(not(unix))]
            lock_path,
            lock: Some(lock),
            profile: ProfileRef::managed(name.clone()),
            kind: ProfileLeaseKind::Reusable,
            policy,
            cleanup_temporary: false,
        })
    }

    fn acquire_temporary(root: &Path, holder: &ProfileLockHolder) -> Result<Self, ProfileError> {
        let directory = root.join("tmp");
        fs::create_dir_all(&directory).map_err(|_| ProfileError::Root)?;
        tighten_directory(&directory).map_err(|_| ProfileError::Root)?;
        let directory = fs::canonicalize(&directory).map_err(|_| ProfileError::Root)?;
        if !directory.starts_with(root) {
            return Err(ProfileError::Root);
        }
        let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!("profile-{}-{sequence}", std::process::id()));
        fs::create_dir(&path).map_err(|_| ProfileError::Prepare)?;
        tighten_directory(&path).map_err(|_| ProfileError::Prepare)?;
        let lock_path = path.join(LOCK_FILE_NAME);
        let lock = exclusive_lock(&lock_path, holder)?;
        Ok(Self {
            path,
            #[cfg(not(unix))]
            lock_path,
            lock: Some(lock),
            profile: ProfileRef::temporary(
                ProfileIdentity::new(format!("temporary-{sequence}"))
                    .expect("generated profile identity"),
            ),
            kind: ProfileLeaseKind::Temporary,
            policy: ProfilePolicy::default(),
            cleanup_temporary: true,
        })
    }

    fn cleanup(&mut self) {
        // Reusable profile data is intentionally retained even if lock cleanup itself fails.
        // Removing the active-port handoff avoids a stale endpoint being mistaken for a future
        // launch.
        let Some(lock) = self.lock.take() else {
            return;
        };
        let _ = fs::remove_file(self.path.join("DevToolsActivePort"));
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;

            // Keep the lock inode in place for reusable profiles so concurrent callers never race
            // across unlink/recreate of a flock-guarded file. Explicitly unlock with LOCK_UN
            // before dropping the descriptor so a concurrent child process between fork and exec
            // cannot keep the shared open-file-description lock alive after release.
            let _ = lock.set_len(0);
            unsafe {
                libc::flock(lock.as_raw_fd(), libc::LOCK_UN);
            }
            drop(lock);
            if self.cleanup_temporary {
                let _ = fs::remove_dir_all(&self.path);
                self.cleanup_temporary = false;
            }
        }
        #[cfg(not(unix))]
        {
            // Dropping the file before deleting is required on Windows.
            drop(lock);
            let _ = fs::remove_file(&self.lock_path);
            if self.cleanup_temporary {
                let _ = fs::remove_dir_all(&self.path);
                self.cleanup_temporary = false;
            }
        }
    }
}

impl Drop for ProfileLease {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// List reusable managed profiles without exposing their filesystem locations or contents.
pub fn list_reusable_profiles(root: &Path) -> Result<Vec<ManagedProfileSummary>, ProfileError> {
    let profiles_root = root.join("profiles");
    let entries = match fs::read_dir(&profiles_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(ProfileError::Root),
    };
    let mut profiles = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| ProfileError::Root)?;
        let metadata = entry.file_type().map_err(|_| ProfileError::Root)?;
        if !metadata.is_dir() || metadata.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_name(&name).is_err() {
            continue;
        }
        let Ok(identity) = ProfileIdentity::new(name) else {
            continue;
        };
        let (in_use, holder) = probe_lock(&entry.path().join(LOCK_FILE_NAME));
        let protected =
            read_profile_policy(&entry.path()).is_some_and(|policy| policy.protect_session);
        profiles.push(ManagedProfileSummary {
            identity,
            in_use,
            holder,
            protected,
        });
    }
    profiles.sort_by(|left, right| left.identity.as_str().cmp(right.identity.as_str()));
    Ok(profiles)
}

/// Persists a policy on a reusable managed profile under its exclusive lease.
pub fn set_reusable_profile_policy(
    root: &Path,
    name: &ProfileIdentity,
    owner: &str,
    policy: ProfilePolicy,
) -> Result<(), ProfileError> {
    let mut lease = ProfileLease::acquire_with_owner(
        root,
        &ManagedProfile::Reusable { name: name.clone() },
        owner,
    )?;
    lease.set_policy(policy)?;
    lease.release();
    Ok(())
}

fn read_profile_policy(profile_dir: &Path) -> Option<ProfilePolicy> {
    let file = File::open(profile_dir.join(POLICY_FILE_NAME)).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_LOCK_METADATA_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_profile_policy(profile_dir: &Path, policy: ProfilePolicy) -> io::Result<()> {
    let payload = serde_json::to_vec(&policy)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "policy serialization failed"))?;
    let path = profile_dir.join(POLICY_FILE_NAME);
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    private_file_options(&mut options);
    let mut file = options.open(&path)?;
    file.write_all(&payload)?;
    file.flush()?;
    tighten_file(&path)
}

fn validate_name(name: &str) -> Result<(), ProfileError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(ProfileError::InvalidName);
    }
    Ok(())
}

fn sanitize_owner(owner: &str) -> Option<String> {
    let trimmed = owner.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_HOLDER_OWNER_BYTES {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b' '))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn write_holder(file: &mut File, holder: &ProfileLockHolder) -> io::Result<()> {
    let payload = serde_json::to_vec(holder)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "holder serialization failed"))?;
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&payload)?;
    file.flush()
}

fn read_holder(file: &File) -> Option<ProfileLockHolder> {
    let mut reader = file.try_clone().ok()?;
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut bytes = Vec::new();
    reader
        .take(MAX_LOCK_METADATA_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let parsed: ProfileLockHolder = serde_json::from_slice(&bytes).ok()?;
    let owner = sanitize_owner(&parsed.owner)?;
    (parsed.pid > 0).then_some(ProfileLockHolder {
        owner,
        pid: parsed.pid,
    })
}

#[cfg(unix)]
fn try_flock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    loop {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EWOULDBLOCK) => return Ok(false),
            _ => return Err(error),
        }
    }
}

#[cfg(unix)]
fn exclusive_lock(path: &Path, holder: &ProfileLockHolder) -> Result<File, ProfileError> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    private_file_options(&mut options);
    let mut file = options.open(path).map_err(|_| ProfileError::Prepare)?;
    let acquired = try_flock_exclusive(&file).map_err(|_| ProfileError::Prepare)?;
    if !acquired {
        return Err(ProfileError::InUse {
            holder: read_holder(&file),
        });
    }
    write_holder(&mut file, holder).map_err(|_| ProfileError::Prepare)?;
    Ok(file)
}

#[cfg(not(unix))]
fn exclusive_lock(path: &Path, holder: &ProfileLockHolder) -> Result<File, ProfileError> {
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    private_file_options(&mut options);
    match options.open(path) {
        Ok(mut file) => {
            write_holder(&mut file, holder).map_err(|_| ProfileError::Prepare)?;
            Ok(file)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let holder = File::open(path).ok().and_then(|file| read_holder(&file));
            Err(ProfileError::InUse { holder })
        }
        Err(_) => Err(ProfileError::Prepare),
    }
}

#[cfg(unix)]
fn probe_lock(path: &Path) -> (bool, Option<String>) {
    use std::os::unix::io::AsRawFd;

    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (false, None),
        Err(_) => return (true, None),
    };
    match try_flock_exclusive(&file) {
        Ok(true) => {
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            (false, None)
        }
        Ok(false) => (
            true,
            read_holder(&file).map(|holder| holder.display_label()),
        ),
        Err(_) => (true, None),
    }
}

#[cfg(not(unix))]
fn probe_lock(path: &Path) -> (bool, Option<String>) {
    if !path.is_file() {
        return (false, None);
    }
    let holder = File::open(path)
        .ok()
        .and_then(|file| read_holder(&file))
        .map(|holder| holder.display_label());
    (true, holder)
}

#[cfg(unix)]
fn private_file_options(options: &mut OpenOptions) {
    options.mode(0o600);
}

#[cfg(not(unix))]
fn private_file_options(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn tighten_directory(path: &Path) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(path, permissions)
}

#[cfg(not(unix))]
fn tighten_directory(_path: &Path) -> io::Result<()> {
    // Windows ACLs are not representable through the standard library's mode API. Managed
    // profiles still retain exclusive Krometrail locking; platform ACL hardening is explicit
    // future infrastructure rather than a false cross-platform mode claim.
    Ok(())
}

#[cfg(unix)]
fn tighten_file(path: &Path) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(path, permissions)
}

#[cfg(not(unix))]
fn tighten_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn tighten_tree(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            tighten_tree(&entry?.path())?;
        }
        tighten_directory(path)
    } else {
        tighten_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn root() -> PathBuf {
        std::env::temp_dir().join(format!(
            "krometrail-profile-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn named_profiles_are_exclusive_report_holder_and_reusable_data_survives() {
        let root = root();
        let profile = ManagedProfile::Reusable {
            name: ProfileIdentity::new("named").unwrap(),
        };
        let lease = ProfileLease::acquire_with_owner(&root, &profile, "claude-code").unwrap();
        let err = ProfileLease::acquire_with_owner(&root, &profile, "codex")
            .err()
            .expect("second acquire must fail while held");
        match err {
            ProfileError::InUse { holder } => {
                let holder = holder.expect("holder metadata should be present");
                assert_eq!(holder.owner, "claude-code");
                assert_eq!(holder.pid, std::process::id());
                assert_eq!(
                    holder.display_label(),
                    format!("claude-code (pid {})", std::process::id())
                );
            }
            other => panic!("expected InUse, got {other:?}"),
        }
        let path = lease.path().to_owned();
        drop(lease);
        assert!(path.exists());
        drop(ProfileLease::acquire_with_owner(&root, &profile, "codex").unwrap());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn stale_lock_file_from_dead_process_is_not_in_use_and_can_be_reacquired() {
        let root = root();
        let profile_dir = root.join("profiles").join("agents");
        fs::create_dir_all(&profile_dir).unwrap();
        // Simulate an unheld lock file left behind after a crash or SIGKILL.
        fs::write(
            profile_dir.join(LOCK_FILE_NAME),
            br#"{"owner":"crashed-harness","pid":999999}"#,
        )
        .unwrap();

        let profiles = list_reusable_profiles(&root).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].identity.as_str(), "agents");
        assert!(!profiles[0].in_use);
        assert!(profiles[0].holder.is_none());

        let lease = ProfileLease::acquire_with_owner(
            &root,
            &ManagedProfile::Reusable {
                name: ProfileIdentity::new("agents").unwrap(),
            },
            "antigravity",
        )
        .unwrap();
        let profiles_while_held = list_reusable_profiles(&root).unwrap();
        assert!(profiles_while_held[0].in_use);
        assert_eq!(
            profiles_while_held[0].holder.as_deref(),
            Some(format!("antigravity (pid {})", std::process::id()).as_str())
        );

        drop(lease);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn managed_profile_roots_files_and_lock_are_owner_only_and_stale_endpoint_is_removed() {
        use std::os::unix::fs::PermissionsExt;

        let root = root();
        let path = root.join("profiles").join("named");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("Preferences"), b"profile").unwrap();
        fs::write(
            path.join("DevToolsActivePort"),
            b"9222\n/devtools/browser/stale\n",
        )
        .unwrap();
        fs::set_permissions(path.join("Preferences"), fs::Permissions::from_mode(0o644)).unwrap();

        let lease = ProfileLease::acquire(
            &root,
            &ManagedProfile::Reusable {
                name: ProfileIdentity::new("named").unwrap(),
            },
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(lease.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(lease.path().join("Preferences"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(lease.path().join(LOCK_FILE_NAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!lease.path().join("DevToolsActivePort").exists());
        drop(lease);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn temporary_profiles_are_owned_by_their_guard() {
        let root = root();
        let lease = ProfileLease::acquire(&root, &ManagedProfile::Temporary).unwrap();
        let path = lease.path().to_owned();
        assert!(path.exists());
        drop(lease);
        assert!(!path.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn traversal_and_separator_names_are_rejected() {
        let root = root();
        for name in ["..", "../escape", "a/b", "a\\b"] {
            let profile = ManagedProfile::Reusable {
                name: ProfileIdentity::new(name).unwrap(),
            };
            assert!(matches!(
                ProfileLease::acquire(&root, &profile),
                Err(ProfileError::InvalidName)
            ));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn inventory_is_sorted_private_and_excludes_temporary_and_symlink_entries() {
        let root = root();
        let active = ProfileLease::acquire_with_owner(
            &root,
            &ManagedProfile::Reusable {
                name: ProfileIdentity::new("z-active").unwrap(),
            },
            "claude-code",
        )
        .unwrap();
        drop(
            ProfileLease::acquire(
                &root,
                &ManagedProfile::Reusable {
                    name: ProfileIdentity::new("a-idle").unwrap(),
                },
            )
            .unwrap(),
        );
        let temporary = ProfileLease::acquire(&root, &ManagedProfile::Temporary).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(active.path(), root.join("profiles/link")).unwrap();

        let profiles = list_reusable_profiles(&root).unwrap();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].identity.as_str(), "a-idle");
        assert!(!profiles[0].in_use);
        assert!(profiles[0].holder.is_none());
        assert_eq!(profiles[1].identity.as_str(), "z-active");
        assert!(profiles[1].in_use);
        assert_eq!(
            profiles[1].holder.as_deref(),
            Some(format!("claude-code (pid {})", std::process::id()).as_str())
        );
        assert!(
            temporary
                .path()
                .starts_with(fs::canonicalize(root.join("tmp")).unwrap())
        );

        drop(temporary);
        drop(active);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reusable_profile_policy_persists_protect_session_across_reopens() {
        let root = root();
        let name = ProfileIdentity::new("agents").unwrap();
        let profile = ManagedProfile::Reusable { name: name.clone() };

        let mut lease =
            ProfileLease::acquire_with_owner(&root, &profile, "krometrail-cli").unwrap();
        assert!(!lease.has_persisted_policy());
        assert!(!lease.protect_session());
        lease
            .set_policy(ProfilePolicy {
                protect_session: true,
            })
            .unwrap();
        assert!(lease.has_persisted_policy());
        assert!(lease.protect_session());
        drop(lease);

        let profiles = list_reusable_profiles(&root).unwrap();
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].protected);

        let reopened = ProfileLease::acquire_with_owner(&root, &profile, "claude-code").unwrap();
        assert!(reopened.protect_session());
        drop(reopened);

        set_reusable_profile_policy(
            &root,
            &name,
            "krometrail-cli",
            ProfilePolicy {
                protect_session: false,
            },
        )
        .unwrap();
        let profiles = list_reusable_profiles(&root).unwrap();
        assert!(!profiles[0].protected);

        let _ = fs::remove_dir_all(root);
    }
}
