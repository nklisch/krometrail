//! Stable, source-safe failures shared by domain contracts and infrastructure ports.
//!
//! Adapters map their private error chains into this vocabulary at the boundary. The
//! public value deliberately carries no source error, debug representation, path, or
//! credential-bearing detail.

use std::fmt;

use serde::{Deserialize, Serialize, de::Error as _};

use crate::{
    ids::{InteractionId, SessionId, TargetId},
    time::SessionRange,
};

define_stable_enum! {
    /// The stable categories exposed at the core boundary.
    pub enum ErrorCode {
        InvalidInput => "invalid_input",
        InvalidLifecycleTransition => "invalid_lifecycle_transition",
        InvalidTime => "invalid_time",
        NotFound => "not_found",
        Unsupported => "unsupported",
        BrowserDisconnected => "browser_disconnected",
        BrowserNotFound => "browser_not_found",
        BrowserLaunchFailed => "browser_launch_failed",
        BrowserProcessTerminated => "browser_process_terminated",
        BrowserCompatibilityFailed => "browser_compatibility_failed",
        ProfileInUse => "profile_in_use",
        TargetFailed => "target_failed",
        TargetHidden => "target_hidden",
        StaleReference => "stale_reference",
        ReferenceNotActionable => "reference_not_actionable",
        PageObservationFailed => "page_observation_failed",
        DialogOpen => "dialog_open",
        ScreenshotFailed => "screenshot_failed",
        CompositorRendezvousUnobserved => "compositor_rendezvous_unobserved",
        EvaluationFailed => "evaluation_failed",
        NavigationFailed => "navigation_failed",
        InteractionFailed => "interaction_failed",
        ClickGuardReused => "click_guard_reused",
        WaitTimedOut => "wait_timed_out",
        ReconnectExhausted => "reconnect_exhausted",
        Cancelled => "cancelled",
        ShutdownIncomplete => "shutdown_incomplete",
        CaptureFailed => "capture_failed",
        CaptureRejected => "capture_rejected",
        PersistenceFailed => "persistence_failed",
        BudgetExhausted => "budget_exhausted",
        ArtifactGenerationFailed => "artifact_generation_failed",
        VideoEncoderUnavailable => "video_encoder_unavailable",
        VideoEncodingFailed => "video_encoding_failed",
        EvidenceInvalidated => "evidence_invalidated",
        ResourceLimitExceeded => "resource_limit_exceeded",
        Internal => "internal",
    }
}

define_stable_enum! {
    pub enum PersistenceOperation {
        SegmentDirectoryPreparation => "segment_directory_preparation",
        OpenSegmentCreation => "open_segment_creation",
        OpenSegmentPublicationSync => "open_segment_publication_sync",
        FrameRecordAppend => "frame_record_append",
        FrameRecordFlush => "frame_record_flush",
        SealedSegmentFooterWrite => "sealed_segment_footer_write",
        SealedSegmentFileSync => "sealed_segment_file_sync",
        SealedSegmentPublication => "sealed_segment_publication",
        SealedSegmentPublicationSync => "sealed_segment_publication_sync",
        SegmentWriterWorker => "segment_writer_worker",
        FrameIndex => "frame_index",
        GapIndex => "gap_index",
        SessionFlush => "session_flush",
    }
}

define_stable_enum! {
    pub enum PersistenceFailureCategory {
        NotFound => "not_found",
        PermissionDenied => "permission_denied",
        AlreadyExists => "already_exists",
        Interrupted => "interrupted",
        ResourceBusy => "resource_busy",
        StorageFull => "storage_full",
        ReadOnlyFilesystem => "read_only_filesystem",
        InvalidData => "invalid_data",
        Unavailable => "unavailable",
        Other => "other",
    }
}

define_stable_enum! {
    pub enum PersistenceRecoverability {
        WriterUsable => "writer_usable",
        WriterTerminal => "writer_terminal",
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PersistenceFailure {
    operation: PersistenceOperation,
    category: PersistenceFailureCategory,
    recoverability: PersistenceRecoverability,
}

impl PersistenceFailure {
    pub const fn new(
        operation: PersistenceOperation,
        category: PersistenceFailureCategory,
        recoverability: PersistenceRecoverability,
    ) -> Self {
        Self {
            operation,
            category,
            recoverability,
        }
    }

    pub const fn operation(&self) -> PersistenceOperation {
        self.operation
    }

    pub const fn category(&self) -> PersistenceFailureCategory {
        self.category
    }

    pub const fn recoverability(&self) -> PersistenceRecoverability {
        self.recoverability
    }
}

#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RetryAdvice {
    #[default]
    Never,
    Safe,
    AfterRecovery,
}

/// Whether an action's browser input was honestly confirmed dispatched.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchStatus {
    /// Browser acknowledged dispatching the complete input gesture.
    Yes,
    /// Failure or refusal occurred before the input gesture was handed to the browser.
    No,
    /// Input was handed to the browser transport but confirmation was lost, timed out, or interrupted.
    Unknown,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ErrorContext {
    pub session_id: Option<SessionId>,
    pub target_id: Option<TargetId>,
    pub interaction_id: Option<InteractionId>,
    pub range: Option<SessionRange>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("text must not be empty or whitespace-only")]
pub struct EmptyTextError;

/// Text that must not be empty or only whitespace.
// This doc comment is the description every tool schema shows for a text argument, so it says
// what a caller must supply. The type exists so an error boundary can never emit an empty
// explanation or recovery action, while keeping the exact serde shape of a string.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct NonEmptyText(Box<str>);

impl NonEmptyText {
    pub fn new(value: impl Into<String>) -> std::result::Result<Self, EmptyTextError> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(EmptyTextError);
        }
        Ok(Self(value.into_boxed_str()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for NonEmptyText {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(|_| D::Error::custom("text must not be empty or whitespace-only"))
    }
}

impl fmt::Display for NonEmptyText {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A stable, serializable boundary failure.
///
/// `KrometrailError` intentionally has no source-error field. Infrastructure
/// adapters can retain their private cause in local logs, but cannot accidentally
/// serialize arbitrary implementation details to callers.
#[derive(
    Clone, Debug, Eq, PartialEq, thiserror::Error, Serialize, Deserialize, schemars::JsonSchema,
)]
#[error("{code}: {message}")]
pub struct KrometrailError {
    pub code: ErrorCode,
    pub message: NonEmptyText,
    #[serde(default)]
    pub context: ErrorContext,
    #[serde(default)]
    pub retry: RetryAdvice,
    #[serde(default)]
    pub recovery: Option<NonEmptyText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence: Option<PersistenceFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched: Option<DispatchStatus>,
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl ErrorCode {
    pub const BROWSER_SESSION_CODES: &'static [Self] = &[
        Self::BrowserNotFound,
        Self::BrowserLaunchFailed,
        Self::BrowserProcessTerminated,
        Self::BrowserCompatibilityFailed,
        Self::ProfileInUse,
        Self::TargetFailed,
        Self::ReconnectExhausted,
        Self::Cancelled,
        Self::ShutdownIncomplete,
    ];

    pub const fn is_browser_session_failure(self) -> bool {
        matches!(
            self,
            Self::BrowserNotFound
                | Self::BrowserLaunchFailed
                | Self::BrowserProcessTerminated
                | Self::BrowserCompatibilityFailed
                | Self::ProfileInUse
                | Self::TargetFailed
                | Self::ReconnectExhausted
                | Self::Cancelled
                | Self::ShutdownIncomplete
        )
    }

    pub const fn default_retry(self) -> RetryAdvice {
        match self {
            Self::BrowserNotFound
            | Self::BrowserLaunchFailed
            | Self::BrowserCompatibilityFailed
            | Self::ProfileInUse
            | Self::ReconnectExhausted => RetryAdvice::AfterRecovery,
            Self::TargetFailed
            | Self::PageObservationFailed
            | Self::ScreenshotFailed
            | Self::NavigationFailed
            | Self::InteractionFailed
            | Self::WaitTimedOut
            | Self::CompositorRendezvousUnobserved => RetryAdvice::Safe,
            Self::VideoEncodingFailed => RetryAdvice::Safe,
            Self::TargetHidden
            | Self::StaleReference
            | Self::ReferenceNotActionable
            | Self::DialogOpen
            | Self::BudgetExhausted => RetryAdvice::AfterRecovery,
            Self::VideoEncoderUnavailable => RetryAdvice::AfterRecovery,
            Self::CaptureFailed => RetryAdvice::AfterRecovery,
            _ => RetryAdvice::Never,
        }
    }

    pub const fn default_recovery(self) -> Option<&'static str> {
        match self {
            Self::BrowserNotFound => Some(
                "set an explicit executable or KROMETRAIL_CHROME_PATH, or install Chrome/Chromium in a platform-default or PATH location; inspect correlated discovery diagnostics, then retry",
            ),
            Self::BrowserLaunchFailed => {
                Some("check the browser installation and profile, then retry")
            }
            Self::BrowserProcessTerminated => Some("start a new browser session"),
            Self::BrowserCompatibilityFailed => Some("use a compatible Chrome renderer and retry"),
            Self::ProfileInUse => Some("close the other session using this profile, then retry"),
            Self::TargetFailed => Some("refresh the target or choose another page"),
            Self::TargetHidden => {
                Some("select or foreground the page, then retry the pointer operation")
            }
            Self::StaleReference => {
                Some("request a fresh snapshot and retry once with the new reference")
            }
            Self::ReferenceNotActionable => Some("refresh the snapshot or choose another target"),
            Self::PageObservationFailed => {
                Some("retry once; if it fails again, inspect browser compatibility and status")
            }
            Self::DialogOpen => Some(
                "call handle_dialog to accept or dismiss the open JavaScript dialog, then retry; retrying before that never succeeds",
            ),
            Self::ScreenshotFailed => {
                Some("retry once; if it fails again, inspect browser compatibility and status")
            }
            Self::CompositorRendezvousUnobserved => Some(
                "treat the immediate screenshot as possibly unsettled; consult retained temporal frames for the settled state before reporting a visual defect",
            ),
            Self::EvaluationFailed => {
                Some("use a bounded side-effect-free expression returning a JSON value")
            }
            Self::NavigationFailed => {
                Some("inspect current page status before retrying navigation")
            }
            Self::InteractionFailed => {
                Some("retry against a current target, or refresh the snapshot if the page changed")
            }
            Self::ClickGuardReused => Some(
                "this guard_key was already claimed by an earlier click; inspect the page to verify whether that action succeeded and use a new guard_key only if a fresh action is genuinely required",
            ),
            Self::WaitTimedOut => {
                Some("inspect the current page state or increase the explicit wait timeout")
            }
            Self::ReconnectExhausted => Some("check the browser and start a new session"),
            Self::Cancelled => Some("start the operation again if it is still needed"),
            Self::ShutdownIncomplete => {
                Some("inspect the browser process before starting another session")
            }
            Self::CaptureFailed => Some(
                "inspect browser status and diagnostics, then start a new session before relying on temporal history",
            ),
            Self::BudgetExhausted => {
                Some("unpin or delete retained evidence, or increase the disk budget")
            }
            Self::EvidenceInvalidated => {
                Some("regenerate the artifact from its original request if sources remain")
            }
            Self::VideoEncoderUnavailable => Some(
                "restore a supported user-installed FFmpeg executable and restart the Krometrail MCP server",
            ),
            Self::VideoEncodingFailed => Some(
                "retry once; if encoding fails again, restart Krometrail to requalify the installed FFmpeg executable",
            ),
            _ => None,
        }
    }
}

impl KrometrailError {
    pub fn new(code: ErrorCode, message: NonEmptyText) -> Self {
        Self {
            code,
            message,
            context: ErrorContext::default(),
            retry: RetryAdvice::Never,
            recovery: None,
            persistence: None,
            dispatched: None,
        }
    }

    pub fn from_browser_failure(code: ErrorCode, message: NonEmptyText) -> Self {
        let mut error = Self::new(code, message).with_retry(code.default_retry());
        if let Some(recovery) = code.default_recovery() {
            error = error.with_recovery(safe_text(recovery));
        }
        error
    }

    /// Construct a compact, actionable error for a deterministic bounded value.
    pub fn limit_exceeded(
        code: ErrorCode,
        subject: impl Into<String>,
        actual: impl fmt::Display,
        limit: impl fmt::Display,
        suggestion: Option<impl fmt::Display>,
    ) -> Self {
        let mut message = format!("{}: {} exceeds limit {}", subject.into(), actual, limit);
        if let Some(suggestion) = suggestion {
            message.push_str(&format!(", try ≤ {suggestion}"));
        }
        Self::new(code, safe_text(message))
    }

    pub fn with_context(mut self, context: ErrorContext) -> Self {
        self.context = context;
        self
    }

    pub fn with_retry(mut self, retry: RetryAdvice) -> Self {
        self.retry = retry;
        self
    }

    pub fn with_recovery(mut self, recovery: NonEmptyText) -> Self {
        self.recovery = Some(recovery);
        self
    }

    pub fn with_persistence(mut self, failure: PersistenceFailure) -> Self {
        self.persistence = Some(failure);
        self
    }

    pub fn with_dispatched(mut self, dispatched: DispatchStatus) -> Self {
        self.dispatched = Some(dispatched);
        self
    }
}

pub type Result<T, E = KrometrailError> = std::result::Result<T, E>;

pub(crate) fn invalid(message: impl Into<String>) -> KrometrailError {
    KrometrailError::new(ErrorCode::InvalidInput, safe_text(message))
}

pub(crate) fn invalid_time(message: impl Into<String>) -> KrometrailError {
    KrometrailError::new(ErrorCode::InvalidTime, safe_text(message))
}

pub(crate) fn invalid_transition(message: impl Into<String>) -> KrometrailError {
    KrometrailError::new(ErrorCode::InvalidLifecycleTransition, safe_text(message))
}

fn safe_text(message: impl Into<String>) -> NonEmptyText {
    // These helpers are only used with programmer-authored validation messages.
    // Keep the invariant centralized rather than allowing an unchecked String
    // into the public error type.
    NonEmptyText::new(message).expect("core validation errors must have a message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ids::SessionId,
        time::{SessionRange, SessionTime},
    };

    const UUID: &str = "123e4567-e89b-12d3-a456-426614174000";

    #[test]
    fn structured_errors_round_trip_without_source_details() {
        let session_id = SessionId::from_uuid(UUID.parse().unwrap());
        let range = SessionRange::new(SessionTime::ZERO, SessionTime::from_nanos(10)).unwrap();
        let error = KrometrailError::new(
            ErrorCode::PersistenceFailed,
            NonEmptyText::new("recording could not be saved").unwrap(),
        )
        .with_context(ErrorContext {
            session_id: Some(session_id),
            target_id: None,
            interaction_id: None,
            range: Some(range),
        })
        .with_retry(RetryAdvice::AfterRecovery)
        .with_recovery(NonEmptyText::new("check the recording budget and retry").unwrap());

        let json = serde_json::to_string(&error).unwrap();
        assert!(json.contains("persistence_failed"));
        assert!(!json.contains("source"));
        assert!(!json.contains("debug"));
        assert_eq!(
            serde_json::from_str::<KrometrailError>(&json).unwrap(),
            error
        );
    }

    #[test]
    fn persistence_failure_is_bounded_and_rejects_unknown_values() {
        let failure = PersistenceFailure::new(
            PersistenceOperation::SealedSegmentPublicationSync,
            PersistenceFailureCategory::PermissionDenied,
            PersistenceRecoverability::WriterUsable,
        );
        let error = KrometrailError::new(
            ErrorCode::PersistenceFailed,
            NonEmptyText::new("sealed segment publication sync failed").unwrap(),
        )
        .with_persistence(failure.clone());
        let json = serde_json::to_string(&error).unwrap();
        assert!(json.contains("sealed_segment_publication_sync"));
        assert!(json.contains("permission_denied"));
        assert!(json.contains("writer_usable"));
        assert!(!json.contains("/private/recordings"));
        assert!(!json.contains("raw operating system detail"));
        assert_eq!(
            serde_json::from_str::<KrometrailError>(&json).unwrap(),
            error
        );
        assert!(serde_json::from_str::<PersistenceFailure>(
            r#"{"operation":"old_unclassified","category":"other","recoverability":"writer_terminal"}"#,
        )
        .is_err());
        assert!(serde_json::from_str::<PersistenceFailure>(
            r#"{"operation":"frame_record_append","category":"other","recoverability":"writer_terminal","source":"secret"}"#,
        )
        .is_err());
        assert!(!format!("{failure:?}").contains("raw operating system detail"));
    }

    #[test]
    fn every_error_code_round_trips_with_its_stable_name() {
        for code in ErrorCode::ALL {
            let encoded = serde_json::to_string(code).unwrap();
            assert_eq!(encoded, format!("\"{}\"", code.as_str()));
            assert_eq!(serde_json::from_str::<ErrorCode>(&encoded).unwrap(), *code);

            let error = KrometrailError::new(*code, NonEmptyText::new("boundary failure").unwrap());
            let error_json = serde_json::to_string(&error).unwrap();
            assert!(error_json.contains(code.as_str()));
            assert_eq!(
                serde_json::from_str::<KrometrailError>(&error_json).unwrap(),
                error
            );
        }
    }

    #[test]
    fn browser_error_registry_maps_every_stable_code_with_guidance() {
        assert_eq!(ErrorCode::BROWSER_SESSION_CODES.len(), 9);
        for code in ErrorCode::BROWSER_SESSION_CODES {
            assert!(code.is_browser_session_failure());
            let error = KrometrailError::from_browser_failure(
                *code,
                NonEmptyText::new("safe adapter summary").unwrap(),
            );
            assert_eq!(error.code, *code);
            assert!(error.recovery.is_some());
            let json = serde_json::to_string(&error).unwrap();
            assert!(json.contains(code.as_str()));
            assert!(!json.contains("source"));
        }
    }

    #[test]
    fn empty_boundary_text_is_rejected() {
        assert!(NonEmptyText::new("").is_err());
        assert!(NonEmptyText::new(" \n\t ").is_err());
        assert!(NonEmptyText::new("recover").is_ok());
        assert!(serde_json::from_str::<NonEmptyText>("\"\"").is_err());
    }

    #[test]
    fn sized_limit_errors_preserve_actual_limit_and_suggestion() {
        let error = KrometrailError::limit_exceeded(
            ErrorCode::ResourceLimitExceeded,
            "source frames",
            65,
            64,
            Some(64),
        );
        assert_eq!(
            error.message.as_str(),
            "source frames: 65 exceeds limit 64, try ≤ 64"
        );
        assert_eq!(error.retry, RetryAdvice::Never);
        assert!(error.recovery.is_none());
    }
}
