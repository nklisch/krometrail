//! Durable on-disk single-use key store for guarded clicks.
//!
//! Each caller-supplied `guard_key` maps via SHA-256 to one JSON record file under
//! `<data_dir>/click-guards/<sha256>.json`. A key is claimed atomically (`create_new(true)`,
//! flushed, and directory-synced) immediately before `Input.dispatchMouseEvent(mousePressed)` is
//! handed to Chrome. Any later attempt carrying the same key — in the same session, another
//! session, a concurrent process, or after a crash and restart — fails immediately before touching
//! the browser with `ErrorCode::ClickGuardReused` and `DispatchStatus::No`.
//!
//! This store intentionally lives outside the disposable per-instance recording cache so crash
//! recovery and cache eviction never forget claimed keys.

use std::{
    fs::{File, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use krometrail_core::{
    ClickGuardKey, DispatchStatus, ErrorCode, ErrorContext, InteractionId, KrometrailError,
    NonEmptyText, Result, RetryAdvice, SessionId, TargetId,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

#[derive(Clone, Debug)]
pub(crate) struct ClickGuardStore {
    root: PathBuf,
}

#[derive(Clone, Debug)]
pub(crate) struct ClickGuardClaim {
    path: PathBuf,
    key_sha256: String,
    session_id: SessionId,
    interaction_id: InteractionId,
    recorded_at_unix_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GuardRecordState {
    Claimed,
    DispatchedYes,
    DispatchedUnknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct GuardRecord {
    version: u8,
    key_sha256: String,
    state: GuardRecordState,
    session_id: SessionId,
    interaction_id: InteractionId,
    recorded_at_unix_ms: u64,
}

impl ClickGuardStore {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub(crate) fn key_sha256(key: &ClickGuardKey) -> String {
        let digest = Sha256::digest(key.as_str().as_bytes());
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    fn key_path(&self, key_sha256: &str) -> PathBuf {
        self.root.join(format!("{key_sha256}.json"))
    }

    /// Fast pre-flight check run before resolving the target or moving the mouse.
    /// Rejects an already-claimed key without touching the page.
    pub(crate) async fn check_available(
        &self,
        key: &ClickGuardKey,
        session_id: SessionId,
        target_id: Option<TargetId>,
    ) -> Result<()> {
        let path = self.key_path(&Self::key_sha256(key));
        let exists = tokio::task::spawn_blocking(move || path.try_exists())
            .await
            .map_err(|_| {
                guard_persistence_error(session_id, target_id, "guarded click store check failed")
            })?
            .map_err(|_| {
                guard_persistence_error(
                    session_id,
                    target_id,
                    "guarded click store could not be inspected",
                )
            })?;
        if exists {
            return Err(guard_reused_error(session_id, target_id));
        }
        Ok(())
    }

    /// Atomically and durably claims `key` on disk before mouse-press dispatch.
    ///
    /// Uses `create_new(true)` (`O_CREAT | O_EXCL`) so concurrent sessions or processes racing on
    /// the same key serialize in the OS filesystem and at most one caller can ever claim it.
    pub(crate) async fn claim(
        &self,
        key: &ClickGuardKey,
        session_id: SessionId,
        target_id: TargetId,
        interaction_id: InteractionId,
    ) -> Result<ClickGuardClaim> {
        let root = self.root.clone();
        let key_sha256 = Self::key_sha256(key);
        let path = self.key_path(&key_sha256);
        let recorded_at_unix_ms = current_unix_ms();
        let record = GuardRecord {
            version: 1,
            key_sha256: key_sha256.clone(),
            state: GuardRecordState::Claimed,
            session_id,
            interaction_id,
            recorded_at_unix_ms,
        };
        let payload = serde_json::to_vec(&record).map_err(|_| {
            guard_persistence_error(
                session_id,
                Some(target_id),
                "guarded click record could not be serialized",
            )
        })?;
        let claim_path = path.clone();
        tokio::task::spawn_blocking(move || -> std::result::Result<(), ClaimIoError> {
            ensure_private_dir(&root).map_err(ClaimIoError::Io)?;
            let mut file = open_new_guard_file(&claim_path)?;
            if let Err(error) = file.write_all(&payload).and_then(|()| file.sync_all()) {
                // Nothing was dispatched yet; best-effort cleanup of an incomplete record.
                drop(file);
                let _ = std::fs::remove_file(&claim_path);
                return Err(ClaimIoError::Io(error));
            }
            drop(file);
            sync_dir(&root).map_err(ClaimIoError::Io)?;
            Ok(())
        })
        .await
        .map_err(|_| {
            guard_persistence_error(
                session_id,
                Some(target_id),
                "guarded click durability task failed",
            )
        })?
        .map_err(|error| match error {
            ClaimIoError::AlreadyExists => guard_reused_error(session_id, Some(target_id)),
            ClaimIoError::Io(_) => guard_persistence_error(
                session_id,
                Some(target_id),
                "guarded click key could not be durably recorded before dispatch",
            ),
        })?;

        Ok(ClickGuardClaim {
            path,
            key_sha256,
            session_id,
            interaction_id,
            recorded_at_unix_ms,
        })
    }

    /// Best-effort post-dispatch record refinement. Failure here never weakens the durable claim
    /// already written by [`Self::claim`] and never fails a click that was already handed to Chrome.
    pub(crate) async fn record_outcome(&self, claim: &ClickGuardClaim, dispatched: DispatchStatus) {
        let state = match dispatched {
            DispatchStatus::Yes => GuardRecordState::DispatchedYes,
            DispatchStatus::Unknown | DispatchStatus::No => GuardRecordState::DispatchedUnknown,
        };
        let record = GuardRecord {
            version: 1,
            key_sha256: claim.key_sha256.clone(),
            state,
            session_id: claim.session_id,
            interaction_id: claim.interaction_id,
            recorded_at_unix_ms: claim.recorded_at_unix_ms,
        };
        let Ok(payload) = serde_json::to_vec(&record) else {
            return;
        };
        let root = self.root.clone();
        let target_path = claim.path.clone();
        let tmp_path = root.join(format!(
            ".{}.{}.tmp",
            claim.key_sha256,
            uuid::Uuid::new_v4()
        ));
        let outcome = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut file = open_new_guard_file(&tmp_path).map_err(|err| match err {
                ClaimIoError::AlreadyExists => {
                    std::io::Error::from(std::io::ErrorKind::AlreadyExists)
                }
                ClaimIoError::Io(io) => io,
            })?;
            if let Err(error) = file.write_all(&payload).and_then(|()| file.sync_all()) {
                drop(file);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(error);
            }
            drop(file);
            if let Err(error) = std::fs::rename(&tmp_path, &target_path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(error);
            }
            sync_dir(&root)?;
            Ok(())
        })
        .await;
        if !matches!(outcome, Ok(Ok(()))) {
            tracing::warn!(
                event = "click_guard.outcome_update_failed",
                "could not refine durable click guard outcome; initial claim remains enforced"
            );
        }
    }
}

enum ClaimIoError {
    AlreadyExists,
    Io(std::io::Error),
}

fn ensure_private_dir(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn open_new_guard_file(path: &Path) -> std::result::Result<File, ClaimIoError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            ClaimIoError::AlreadyExists
        } else {
            ClaimIoError::Io(error)
        }
    })
}

fn sync_dir(root: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        File::open(root)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = root;
    }
    Ok(())
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn guard_reused_error(session_id: SessionId, target_id: Option<TargetId>) -> KrometrailError {
    KrometrailError::from_browser_failure(
        ErrorCode::ClickGuardReused,
        NonEmptyText::new("guarded click refused because this guard_key was already used")
            .expect("static guard reused message is non-empty"),
    )
    .with_context(ErrorContext {
        session_id: Some(session_id),
        target_id,
        ..ErrorContext::default()
    })
    .with_retry(RetryAdvice::Never)
    .with_dispatched(DispatchStatus::No)
}

fn guard_persistence_error(
    session_id: SessionId,
    target_id: Option<TargetId>,
    message: &'static str,
) -> KrometrailError {
    KrometrailError::new(
        ErrorCode::PersistenceFailed,
        NonEmptyText::new(message).expect("static guard persistence message is non-empty"),
    )
    .with_context(ErrorContext {
        session_id: Some(session_id),
        target_id,
        ..ErrorContext::default()
    })
    .with_retry(RetryAdvice::Never)
    .with_recovery(
        NonEmptyText::new(
            "check permissions and free space in the Krometrail data directory before retrying",
        )
        .expect("static guard persistence recovery is non-empty"),
    )
    .with_dispatched(DispatchStatus::No)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn claim_persists_across_store_instances_and_refuses_second_use() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("click-guards");
        let store1 = ClickGuardStore::new(root.clone());
        let key = ClickGuardKey::new("meshy-task-001").unwrap();
        let session_id = SessionId::from_uuid(uuid::Uuid::from_u128(1));
        let target_id = TargetId::from_uuid(uuid::Uuid::from_u128(2));
        let interaction_id = InteractionId::from_uuid(uuid::Uuid::from_u128(3));

        store1
            .check_available(&key, session_id, Some(target_id))
            .await
            .unwrap();
        let claim = store1
            .claim(&key, session_id, target_id, interaction_id)
            .await
            .unwrap();

        // A second store pointed at the same directory (simulating process restart) refuses reuse.
        let store2 = ClickGuardStore::new(root);
        let preflight = store2
            .check_available(&key, session_id, Some(target_id))
            .await
            .unwrap_err();
        assert_eq!(preflight.code, ErrorCode::ClickGuardReused);
        assert_eq!(preflight.dispatched, Some(DispatchStatus::No));
        assert_eq!(preflight.retry, RetryAdvice::Never);

        let second_claim = store2
            .claim(&key, session_id, target_id, interaction_id)
            .await
            .unwrap_err();
        assert_eq!(second_claim.code, ErrorCode::ClickGuardReused);
        assert_eq!(second_claim.dispatched, Some(DispatchStatus::No));

        // Recording the outcome updates the on-disk JSON without weakening refusal or storing raw key.
        store1.record_outcome(&claim, DispatchStatus::Yes).await;
        let saved = std::fs::read_to_string(&claim.path).unwrap();
        assert!(saved.contains("dispatched_yes"));
        assert!(!saved.contains("meshy-task-001"));
        assert!(
            store2
                .claim(&key, session_id, target_id, interaction_id)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn concurrent_claims_on_same_key_allow_exactly_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(ClickGuardStore::new(temp.path().join("click-guards")));
        let key = ClickGuardKey::new("concurrent-paid-submit").unwrap();
        let session_id = SessionId::from_uuid(uuid::Uuid::from_u128(10));
        let target_id = TargetId::from_uuid(uuid::Uuid::from_u128(11));

        let mut handles = Vec::new();
        for n in 0..8_u128 {
            let store = std::sync::Arc::clone(&store);
            let key = key.clone();
            handles.push(tokio::spawn(async move {
                store
                    .claim(
                        &key,
                        session_id,
                        target_id,
                        InteractionId::from_uuid(uuid::Uuid::from_u128(100 + n)),
                    )
                    .await
            }));
        }
        let mut successes = 0;
        let mut reused = 0;
        for handle in handles {
            match handle.await.unwrap() {
                Ok(_) => successes += 1,
                Err(error) => {
                    assert_eq!(error.code, ErrorCode::ClickGuardReused);
                    assert_eq!(error.dispatched, Some(DispatchStatus::No));
                    reused += 1;
                }
            }
        }
        assert_eq!(successes, 1);
        assert_eq!(reused, 7);
    }
}
