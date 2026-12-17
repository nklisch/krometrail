use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{
    ErrorContext, EveryNthFrame, InteractionId, KrometrailError, NonEmptyText, Result,
    RetentionStatus, RetryAdvice, SessionId, SessionTime, TargetCaptureStatus, TargetId,
    error::invalid, validation::deserialize_validated,
};

use super::{
    BROWSER_OPERATION_REGISTRY, BrowserCompatibility, BrowserOperationKind, BrowserOwnership,
    BrowserSessionState, LiveObservation, ObservationPart, OperationMutability, ProfileRef,
    SupervisedTarget,
};

pub const DEFAULT_MANAGED_PROFILE_NAME: &str = "default";
pub const SHARED_AGENT_PROFILE_NAME: &str = "agents";

impl KrometrailError {
    /// What a caller is told when a failure is reported for an action that may have reached the
    /// page. The action is not repeated on advice: its effect is looked at first.
    pub const ACTION_SENT_RECOVERY: &'static str = "the action may already have reached the page: observe the current state (observe_live or inspect_page) before deciding whether to act again";

    /// Make retry advice honest for a state-changing action.
    ///
    /// `retry: safe` promises that repeating the same call cannot do harm. That holds for a
    /// read, and never for a click, a key press, a navigation or a new tab that may already have
    /// happened: the repeat acts on whatever the first attempt left behind. Advice that already
    /// names a recovery step, or already says never, is kept.
    #[must_use]
    pub fn for_sent_action(mut self) -> Self {
        if self.retry == RetryAdvice::Safe {
            self.retry = RetryAdvice::Never;
            self.recovery = Some(
                NonEmptyText::new(Self::ACTION_SENT_RECOVERY)
                    .expect("static recovery text is non-empty"),
            );
        }
        self
    }
}

#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "selection", content = "target_id", rename_all = "snake_case")]
pub enum PageSelection {
    #[default]
    Selected,
    Target(TargetId),
}

/// The one piece of reported modal-dialog state. A JavaScript dialog blocks every renderer
/// observation on its page, so the same value drives the blocked-observation error code, the
/// `handle_dialog` no-dialog boundary, and page status.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenDialogState {
    /// The page has no open JavaScript dialog.
    #[default]
    None,
    /// A JavaScript dialog of this type is open and blocking renderer observation.
    Open(super::BrowserDialogType),
    /// Dialog observation is not installed for this page, so openness is not known.
    Unknown,
}

impl OpenDialogState {
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Open(_))
    }

    /// True only when the page is known to have no open dialog. `Unknown` is not a denial.
    pub const fn is_known_absent(self) -> bool {
        matches!(self, Self::None)
    }

    pub const fn dialog_type(self) -> Option<super::BrowserDialogType> {
        match self {
            Self::Open(dialog_type) => Some(dialog_type),
            Self::None | Self::Unknown => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PageStatus {
    pub target: SupervisedTarget,
    pub selected: bool,
    /// Reported open-dialog state for this page. A page whose dialog observation is not
    /// installed reports `unknown` rather than implying that no dialog is open.
    pub open_dialog: OpenDialogState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct BrowserStatus {
    pub session_id: SessionId,
    pub state: BrowserSessionState,
    pub ownership: BrowserOwnership,
    pub profile: ProfileRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gamescope: Option<NonEmptyText>,
    pub effective_display: Option<crate::BrowserDisplay>,
    pub compatibility: BrowserCompatibility,
    pub selected_target_id: Option<TargetId>,
    pub pages: Vec<PageStatus>,
    pub capture: Vec<TargetCaptureStatus>,
    pub retention: RetentionStatus,
    pub every_nth_frame: EveryNthFrame,
}

#[derive(Deserialize)]
struct BrowserStatusWire {
    session_id: SessionId,
    state: BrowserSessionState,
    ownership: BrowserOwnership,
    profile: ProfileRef,
    gamescope: Option<NonEmptyText>,
    effective_display: Option<crate::BrowserDisplay>,
    compatibility: BrowserCompatibility,
    selected_target_id: Option<TargetId>,
    pages: Vec<PageStatus>,
    capture: Vec<TargetCaptureStatus>,
    retention: RetentionStatus,
    every_nth_frame: EveryNthFrame,
}

impl BrowserStatus {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: SessionId,
        state: BrowserSessionState,
        ownership: BrowserOwnership,
        profile: ProfileRef,
        compatibility: BrowserCompatibility,
        selected_target_id: Option<TargetId>,
        pages: Vec<PageStatus>,
        capture: Vec<TargetCaptureStatus>,
        retention: RetentionStatus,
        every_nth_frame: EveryNthFrame,
    ) -> Result<Self> {
        let mut ids = HashSet::new();
        let selected = pages
            .iter()
            .filter(|page| page.selected)
            .collect::<Vec<_>>();
        if pages
            .iter()
            .any(|page| !ids.insert(page.target.target.id()))
        {
            return Err(invalid("browser status pages must have unique target ids"));
        }
        match (selected_target_id, selected.as_slice()) {
            (None, []) => {}
            (Some(id), [page]) if page.target.target.id() == id => {}
            _ => return Err(invalid("browser status selection does not match its pages")),
        }
        if state == BrowserSessionState::Ended && selected_target_id.is_some() {
            return Err(invalid("ended browser status cannot select an active page"));
        }
        Ok(Self {
            session_id,
            state,
            ownership,
            profile,
            gamescope: None,
            effective_display: None,
            compatibility,
            selected_target_id,
            pages,
            capture,
            retention,
            every_nth_frame,
        })
    }

    pub const fn every_nth_frame(&self) -> EveryNthFrame {
        self.every_nth_frame
    }
}

impl<'de> Deserialize<'de> for BrowserStatus {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        deserialize_validated(d, |w: BrowserStatusWire| {
            let mut status = Self::new(
                w.session_id,
                w.state,
                w.ownership,
                w.profile,
                w.compatibility,
                w.selected_target_id,
                w.pages,
                w.capture,
                w.retention,
                w.every_nth_frame,
            )?;
            if status.ownership == BrowserOwnership::Attached && w.effective_display.is_some() {
                return Err(invalid("attached browsers have no managed display"));
            }
            if w.gamescope.is_some() && w.effective_display != Some(crate::BrowserDisplay::Virtual)
            {
                return Err(invalid("gamescope requires virtual display"));
            }
            status.gamescope = w.gamescope;
            status.effective_display = w.effective_display;
            Ok(status)
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct ListPagesRequest {}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatePageRequest {
    pub initial_url: Option<NonEmptyText>,
}

impl CreatePageRequest {
    pub fn new(initial_url: Option<impl Into<String>>) -> Result<Self> {
        Ok(Self {
            initial_url: initial_url
                .map(|url| NonEmptyText::new(url.into()))
                .transpose()
                .map_err(|_| invalid("initial page URL must not be empty"))?,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SelectPageRequest {
    pub target_id: TargetId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Default, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivatePageRequest {
    pub target: Option<TargetId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClosePageRequest {
    #[serde(default)]
    pub target: PageSelection,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NavigatePageRequest {
    #[serde(default)]
    pub target: PageSelection,
    pub url: NonEmptyText,
    /// Time in milliseconds to wait for the server's response, default 12000.
    #[serde(
        default,
        deserialize_with = "navigation_timeout_ms",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Option<u64>", range(min = 1_u64, max = 60_000_u64))]
    pub timeout_ms: Option<u64>,
}

fn navigation_timeout_ms<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<u64>, D::Error> {
    match Option::<u64>::deserialize(d)? {
        value @ (Some(1..=60_000) | None) => Ok(value),
        _ => Err(serde::de::Error::custom(
            "timeout_ms must be 1 through 60000",
        )),
    }
}

impl NavigatePageRequest {
    pub fn new(target: PageSelection, url: impl Into<String>) -> Result<Self> {
        Ok(Self {
            target,
            timeout_ms: None,
            url: NonEmptyText::new(url.into())
                .map_err(|_| invalid("navigation URL must not be empty"))?,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReloadPageRequest {
    #[serde(default)]
    pub target: PageSelection,
    #[serde(default)]
    pub bypass_cache: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GoBackRequest {
    #[serde(default)]
    pub target: PageSelection,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GoForwardRequest {
    #[serde(default)]
    pub target: PageSelection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, schemars::JsonSchema)]
pub struct InteractionTiming {
    pub started_at: SessionTime,
    pub dispatched_at: SessionTime,
    pub completed_at: SessionTime,
    pub observed_at: Option<SessionTime>,
}

#[derive(Deserialize)]
struct InteractionTimingWire {
    started_at: SessionTime,
    dispatched_at: SessionTime,
    completed_at: SessionTime,
    observed_at: Option<SessionTime>,
}

impl InteractionTiming {
    pub fn new(
        started_at: SessionTime,
        dispatched_at: SessionTime,
        completed_at: SessionTime,
        observed_at: Option<SessionTime>,
    ) -> Result<Self> {
        if started_at > dispatched_at
            || dispatched_at > completed_at
            || observed_at.is_some_and(|observed| observed < completed_at)
        {
            return Err(invalid("interaction times must be monotonically ordered"));
        }
        Ok(Self {
            started_at,
            dispatched_at,
            completed_at,
            observed_at,
        })
    }
}

impl<'de> Deserialize<'de> for InteractionTiming {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        deserialize_validated(d, |w: InteractionTimingWire| {
            Self::new(w.started_at, w.dispatched_at, w.completed_at, w.observed_at)
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, schemars::JsonSchema)]
pub struct InteractionAnchor {
    pub interaction_id: InteractionId,
    pub session_id: SessionId,
    pub target_id: TargetId,
    pub operation: BrowserOperationKind,
    pub timing: InteractionTiming,
}

#[derive(Deserialize)]
struct InteractionAnchorWire {
    interaction_id: InteractionId,
    session_id: SessionId,
    target_id: TargetId,
    operation: BrowserOperationKind,
    timing: InteractionTiming,
}

impl InteractionAnchor {
    pub fn new(
        interaction_id: InteractionId,
        session_id: SessionId,
        target_id: TargetId,
        operation: BrowserOperationKind,
        timing: InteractionTiming,
    ) -> Result<Self> {
        let definition = BROWSER_OPERATION_REGISTRY
            .iter()
            .find(|definition| definition.kind == operation)
            .ok_or_else(|| invalid("interaction operation is not registered"))?;
        if definition.mutability != OperationMutability::StateChanging {
            return Err(invalid("interaction operation must be state-changing"));
        }
        Ok(Self {
            interaction_id,
            session_id,
            target_id,
            operation,
            timing,
        })
    }
}

impl<'de> Deserialize<'de> for InteractionAnchor {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        deserialize_validated(d, |w: InteractionAnchorWire| {
            Self::new(
                w.interaction_id,
                w.session_id,
                w.target_id,
                w.operation,
                w.timing,
            )
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum PageChange {
    Created {
        target_id: TargetId,
    },
    Selected {
        previous: Option<TargetId>,
        selected: TargetId,
    },
    Activated {
        target_id: TargetId,
    },
    Closed {
        closed: TargetId,
        selected: Option<TargetId>,
    },
    Navigated,
    Reloaded,
    WentBack,
    WentForward,
    ViewportConfigured {
        override_active: bool,
    },
    ClipboardWritten,
}

impl PageChange {
    fn mutated_target(&self, anchor: TargetId) -> TargetId {
        match *self {
            Self::Created { target_id } => target_id,
            Self::Selected { selected, .. } => selected,
            Self::Activated { target_id } => target_id,
            Self::Closed { closed, .. } => closed,
            Self::Navigated
            | Self::Reloaded
            | Self::WentBack
            | Self::WentForward
            | Self::ViewportConfigured { .. }
            | Self::ClipboardWritten => anchor,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum PageOperationOutcome {
    Succeeded(PageChange),
    Failed(KrometrailError),
}

impl PageOperationOutcome {
    pub fn failed(mut error: KrometrailError, interaction: &InteractionAnchor) -> Self {
        error.context = ErrorContext {
            session_id: Some(interaction.session_id),
            target_id: Some(interaction.target_id),
            interaction_id: Some(interaction.interaction_id),
            range: error.context.range,
        };
        Self::Failed(error)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageOperationResult {
    pub interaction: InteractionAnchor,
    pub outcome: PageOperationOutcome,
    pub observation: ObservationPart<LiveObservation>,
    /// The HTTP status the server gave for the main document of a navigation, when the browser
    /// reported one. A committed navigation to an error page still succeeds as a navigation, so
    /// the status is the only sign that the page shown is the server's refusal.
    pub document_http_status: Option<u16>,
}

impl PageOperationResult {
    pub fn new(
        interaction: InteractionAnchor,
        outcome: PageOperationOutcome,
        observation: ObservationPart<LiveObservation>,
    ) -> Result<Self> {
        if let PageOperationOutcome::Succeeded(change) = &outcome
            && change.mutated_target(interaction.target_id) != interaction.target_id
        {
            return Err(invalid(
                "page change target does not match interaction target",
            ));
        }
        Ok(Self {
            interaction,
            outcome,
            observation,
            document_http_status: None,
        })
    }

    #[must_use]
    pub fn with_document_http_status(mut self, status: Option<u16>) -> Self {
        self.document_http_status = status;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BrowserProduct, BrowserProductVersion, BrowserVersion, CapabilitySupport,
        RendererCapability,
    };
    use uuid::Uuid;

    fn id(n: u128) -> TargetId {
        TargetId::from_uuid(Uuid::from_u128(n))
    }
    fn session() -> SessionId {
        SessionId::from_uuid(Uuid::from_u128(10))
    }
    fn interaction() -> InteractionId {
        InteractionId::from_uuid(Uuid::from_u128(11))
    }
    fn compatibility() -> BrowserCompatibility {
        BrowserCompatibility::new(
            BrowserVersion::new(
                BrowserProduct::Chrome,
                BrowserProductVersion::new("1").unwrap(),
                "r",
                "1.3",
                "ua",
                "js",
            )
            .unwrap(),
            RendererCapability::ALL
                .iter()
                .map(|capability| CapabilitySupport::new(*capability, true, true, None).unwrap())
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn profile_and_page_inputs_reject_malformed_wire_values() {
        assert!(CreatePageRequest::new(Some(" ")).is_err());
        assert!(NavigatePageRequest::new(PageSelection::Selected, "").is_err());
        assert!(
            serde_json::from_str::<NavigatePageRequest>(
                r#"{"target":{"selection":"selected"},"url":" "}"#
            )
            .is_err()
        );
    }

    #[test]
    fn interaction_contract_rejects_read_only_and_unordered_values() {
        assert!(
            InteractionTiming::new(
                SessionTime::from_nanos(2),
                SessionTime::from_nanos(1),
                SessionTime::from_nanos(3),
                None
            )
            .is_err()
        );
        let timing = InteractionTiming::new(
            SessionTime::ZERO,
            SessionTime::from_nanos(1),
            SessionTime::from_nanos(2),
            None,
        )
        .unwrap();
        assert!(
            InteractionAnchor::new(
                interaction(),
                session(),
                id(1),
                BrowserOperationKind::InspectPage,
                timing
            )
            .is_err()
        );
        let anchor = InteractionAnchor::new(
            interaction(),
            session(),
            id(1),
            BrowserOperationKind::NavigatePage,
            timing,
        )
        .unwrap();
        assert!(
            PageOperationResult::new(
                anchor,
                PageOperationOutcome::Succeeded(PageChange::Created { target_id: id(2) }),
                ObservationPart::Unavailable(invalid("none"))
            )
            .is_err()
        );
    }

    #[test]
    fn status_selection_is_coherent_at_constructor_and_wire_boundary() {
        let status = BrowserStatus::new(
            session(),
            BrowserSessionState::Ready,
            BrowserOwnership::Attached,
            ProfileRef::External,
            compatibility(),
            None,
            vec![],
            vec![],
            RetentionStatus::empty(crate::DiskBudgetBytes::default()),
            EveryNthFrame::new(17).unwrap(),
        )
        .unwrap();
        assert_eq!(status.every_nth_frame().get(), 17);
        assert_eq!(
            serde_json::from_str::<BrowserStatus>(&serde_json::to_string(&status).unwrap())
                .unwrap(),
            status
        );
        let mut value = serde_json::to_value(status).unwrap();
        value["effective_display"] = serde_json::json!("headless");
        assert!(serde_json::from_value::<BrowserStatus>(value.clone()).is_err());
        value["effective_display"] = serde_json::Value::Null;
        value["selected_target_id"] = serde_json::json!(id(1));
        assert!(serde_json::from_value::<BrowserStatus>(value).is_err());
    }

    #[test]
    fn navigation_timeout_is_bounded_at_the_wire() {
        let parse = |timeout| {
            serde_json::from_value::<NavigatePageRequest>(
                serde_json::json!({"url":"https://fixture.invalid", "timeout_ms":timeout}),
            )
        };
        assert_eq!(parse(25_000).unwrap().timeout_ms, Some(25_000));
        assert!(parse(0).is_err());
        assert!(parse(60_001).is_err());
    }

    #[test]
    fn a_sent_action_is_never_advertised_as_safe_to_repeat() {
        let text = |value: &str| NonEmptyText::new(value).unwrap();
        let safe = KrometrailError::from_browser_failure(
            crate::ErrorCode::PageObservationFailed,
            text("interaction was dispatched but completion evidence is unavailable"),
        );
        assert_eq!(safe.retry, RetryAdvice::Safe);
        let honest = safe.for_sent_action();
        assert_eq!(honest.retry, RetryAdvice::Never);
        assert_eq!(
            honest.recovery.unwrap().as_str(),
            KrometrailError::ACTION_SENT_RECOVERY
        );

        // Advice that already names a recovery step is the better advice and is kept.
        let stale = KrometrailError::from_browser_failure(
            crate::ErrorCode::StaleReference,
            text("reference is stale"),
        );
        let kept = stale.clone().for_sent_action();
        assert_eq!(kept, stale);
        assert_eq!(kept.retry, RetryAdvice::AfterRecovery);
    }
}
