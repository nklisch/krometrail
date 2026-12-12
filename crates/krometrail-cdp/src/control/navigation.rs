use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use krometrail_core::{
    BrowserOperationContext, BrowserOperationKind, BrowserOperationResult, CancellationSignal,
    ErrorCode, ErrorContext, GoBackRequest, GoForwardRequest, InteractionAnchor, InteractionTiming,
    KrometrailError, NavigatePageRequest, NonEmptyText, ObservationPart, PageChange,
    PageOperationOutcome, PageOperationResult, PageSelection, ReloadPageRequest, Result,
    RetryAdvice, SessionTime, TargetId,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{PageControl, bind_target, operation_error, transport_error};
use crate::{
    SupervisorState,
    transport::{CdpTransport, CommandScope},
};

#[derive(Clone, Debug)]
pub(crate) struct NavigationConfig {
    pub(crate) commit_timeout: Duration,
    pub(crate) poll_interval: Duration,
}

impl Default for NavigationConfig {
    fn default() -> Self {
        Self {
            commit_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(25),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct OperationCancellation {
    stopped: Arc<AtomicBool>,
    disconnected_generation: Arc<AtomicU64>,
    notify: Arc<Notify>,
    request: Option<Arc<dyn CancellationSignal>>,
}

impl OperationCancellation {
    pub(crate) fn for_request(&self, context: &BrowserOperationContext) -> Self {
        Self {
            stopped: Arc::clone(&self.stopped),
            disconnected_generation: Arc::clone(&self.disconnected_generation),
            notify: Arc::clone(&self.notify),
            request: context.cancellation().cloned(),
        }
    }

    pub(crate) fn request_is_cancelled(&self) -> bool {
        self.request
            .as_ref()
            .is_some_and(|signal| signal.is_cancelled())
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub(crate) fn disconnect(&self, generation: u64) {
        self.disconnected_generation
            .fetch_max(generation.saturating_add(1), Ordering::AcqRel);
        self.notify.notify_waiters();
    }

    fn verdict(&self, generation: u64, target_id: TargetId) -> Option<KrometrailError> {
        if self.request_is_cancelled() {
            return Some(operation_error(
                ErrorCode::Cancelled,
                target_id,
                "browser operation was cancelled by its caller",
            ));
        }
        if self.stopped.load(Ordering::Acquire) {
            return Some(operation_error(
                ErrorCode::Cancelled,
                target_id,
                "browser operation was cancelled by session shutdown",
            ));
        }
        if self.disconnected_generation.load(Ordering::Acquire) >= generation.saturating_add(1) {
            return Some(operation_error(
                ErrorCode::BrowserDisconnected,
                target_id,
                "browser disconnected during a page operation",
            ));
        }
        None
    }

    pub(crate) fn check(&self, generation: u64, target_id: TargetId) -> Result<()> {
        self.verdict(generation, target_id).map_or(Ok(()), Err)
    }

    pub(crate) async fn wait(&self, generation: u64, target_id: TargetId) -> KrometrailError {
        loop {
            if let Some(error) = self.verdict(generation, target_id) {
                return error;
            }
            let notified = self.notify.notified();
            if let Some(error) = self.verdict(generation, target_id) {
                return error;
            }
            match &self.request {
                Some(request) => {
                    tokio::select! {
                        biased;
                        () = request.cancelled() => {},
                        () = notified => {},
                    }
                }
                None => notified.await,
            }
        }
    }

    pub(crate) async fn race<F, T>(
        &self,
        generation: u64,
        target_id: TargetId,
        future: F,
    ) -> std::result::Result<T, KrometrailError>
    where
        F: Future<Output = T>,
    {
        tokio::select! {
            biased;
            error = self.wait(generation, target_id) => Err(error),
            value = future => Ok(value),
        }
    }
}

impl CancellationSignal for OperationCancellation {
    fn is_cancelled(&self) -> bool {
        self.request_is_cancelled() || self.stopped.load(Ordering::Acquire)
    }

    fn cancelled(&self) -> krometrail_core::PortFuture<'_, ()> {
        Box::pin(async move {
            loop {
                if self.is_cancelled() {
                    return;
                }
                let notified = self.notify.notified();
                if self.is_cancelled() {
                    return;
                }
                match &self.request {
                    Some(request) => tokio::select! {
                        () = request.cancelled() => {},
                        () = notified => {},
                    },
                    None => notified.await,
                }
            }
        })
    }
}

#[derive(Clone, Debug)]
struct DocumentState {
    frame_id: Option<String>,
    loader_id: String,
    url: String,
    history_index: u32,
    history_entries: Vec<(i64, String)>,
}

#[derive(Clone, Copy)]
enum Direction {
    Back,
    Forward,
}

impl PageControl {
    pub(crate) async fn navigate(
        &mut self,
        transport: &dyn CdpTransport,
        state: &SupervisorState,
        request: NavigatePageRequest,
        cancel: &OperationCancellation,
    ) -> Result<BrowserOperationResult> {
        let bound = bind_target(state, request.target)?;
        let before = read_document(transport, &bound.transport_session, bound.target_id).await?;
        let started = self.session_time()?;
        let interaction_id = self.next_interaction_id();
        let dispatched = self.session_time()?;
        let response = match cancel
            .race(
                state.connection_generation,
                bound.target_id,
                transport.send_navigation(
                    &CommandScope::Session(bound.transport_session.clone()),
                    json!({"url": request.url.as_str()}),
                    request.timeout_ms,
                ),
            )
            .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                return self
                    .navigation_failure(
                        transport,
                        state,
                        request.target,
                        bound.target_id,
                        BrowserOperationKind::NavigatePage,
                        interaction_id,
                        started,
                        dispatched,
                        navigation_command_error(error, bound.target_id),
                        false,
                        cancel,
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .navigation_failure(
                        transport,
                        state,
                        request.target,
                        bound.target_id,
                        BrowserOperationKind::NavigatePage,
                        interaction_id,
                        started,
                        dispatched,
                        error,
                        false,
                        cancel,
                    )
                    .await;
            }
        };
        if let Some(error_text) = response
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            let became_download = response
                .get("isDownload")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return self
                .navigation_failure(
                    transport,
                    state,
                    request.target,
                    bound.target_id,
                    BrowserOperationKind::NavigatePage,
                    interaction_id,
                    started,
                    dispatched,
                    navigation_load_error(bound.target_id, error_text, became_download),
                    false,
                    cancel,
                )
                .await;
        }
        self.invalidate_target_snapshot(bound.target_id);
        let expected_loader = response
            .get("loaderId")
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let committed = self
            .await_commit(
                transport,
                &bound.transport_session,
                bound.target_id,
                state.connection_generation,
                cancel,
                |current| {
                    expected_loader.as_ref().map_or_else(
                        || {
                            current.loader_id != before.loader_id
                                || current.url != before.url
                                || current.history_index != before.history_index
                        },
                        |loader| &current.loader_id == loader,
                    )
                },
            )
            .await;
        match committed {
            Ok(document) => {
                self.navigation_success(
                    transport,
                    &document,
                    state,
                    cancel,
                    request.target,
                    bound.target_id,
                    BrowserOperationKind::NavigatePage,
                    interaction_id,
                    started,
                    dispatched,
                    PageChange::Navigated,
                )
                .await
            }
            Err(error) => {
                self.navigation_failure(
                    transport,
                    state,
                    request.target,
                    bound.target_id,
                    BrowserOperationKind::NavigatePage,
                    interaction_id,
                    started,
                    dispatched,
                    error,
                    true,
                    cancel,
                )
                .await
            }
        }
    }

    pub(crate) async fn reload(
        &mut self,
        transport: &dyn CdpTransport,
        state: &SupervisorState,
        request: ReloadPageRequest,
        cancel: &OperationCancellation,
    ) -> Result<BrowserOperationResult> {
        let bound = bind_target(state, request.target)?;
        let before = read_document(transport, &bound.transport_session, bound.target_id).await?;
        let started = self.session_time()?;
        let interaction_id = self.next_interaction_id();
        let reload_marker = format!("__krometrail_reload_{}", interaction_id.as_uuid().simple());
        let dispatched = self.session_time()?;
        let marker = cancel
            .race(
                state.connection_generation,
                bound.target_id,
                install_reload_marker(
                    transport,
                    &bound.transport_session,
                    bound.target_id,
                    &reload_marker,
                ),
            )
            .await;
        match marker {
            Ok(Ok(())) => {}
            Ok(Err(error)) | Err(error) => {
                return self
                    .navigation_failure(
                        transport,
                        state,
                        request.target,
                        bound.target_id,
                        BrowserOperationKind::ReloadPage,
                        interaction_id,
                        started,
                        dispatched,
                        error,
                        false,
                        cancel,
                    )
                    .await;
            }
        }
        let command = cancel
            .race(
                state.connection_generation,
                bound.target_id,
                transport.send_raw(
                    &CommandScope::Session(bound.transport_session.clone()),
                    "Page.reload",
                    json!({"ignoreCache": request.bypass_cache}),
                ),
            )
            .await;
        match command {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return self
                    .navigation_failure(
                        transport,
                        state,
                        request.target,
                        bound.target_id,
                        BrowserOperationKind::ReloadPage,
                        interaction_id,
                        started,
                        dispatched,
                        transport_error(error, ErrorCode::NavigationFailed, bound.target_id),
                        false,
                        cancel,
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .navigation_failure(
                        transport,
                        state,
                        request.target,
                        bound.target_id,
                        BrowserOperationKind::ReloadPage,
                        interaction_id,
                        started,
                        dispatched,
                        error,
                        false,
                        cancel,
                    )
                    .await;
            }
        }
        self.invalidate_target_snapshot(bound.target_id);
        match self
            .await_reload_commit(
                transport,
                &bound.transport_session,
                bound.target_id,
                state.connection_generation,
                cancel,
                &before.loader_id,
                &reload_marker,
            )
            .await
        {
            Ok(document) => {
                self.navigation_success(
                    transport,
                    &document,
                    state,
                    cancel,
                    request.target,
                    bound.target_id,
                    BrowserOperationKind::ReloadPage,
                    interaction_id,
                    started,
                    dispatched,
                    PageChange::Reloaded,
                )
                .await
            }
            Err(error) => {
                self.navigation_failure(
                    transport,
                    state,
                    request.target,
                    bound.target_id,
                    BrowserOperationKind::ReloadPage,
                    interaction_id,
                    started,
                    dispatched,
                    error,
                    true,
                    cancel,
                )
                .await
            }
        }
    }

    pub(crate) async fn go_back(
        &mut self,
        transport: &dyn CdpTransport,
        state: &SupervisorState,
        request: GoBackRequest,
        cancel: &OperationCancellation,
    ) -> Result<BrowserOperationResult> {
        self.history(transport, state, request.target, Direction::Back, cancel)
            .await
    }

    pub(crate) async fn go_forward(
        &mut self,
        transport: &dyn CdpTransport,
        state: &SupervisorState,
        request: GoForwardRequest,
        cancel: &OperationCancellation,
    ) -> Result<BrowserOperationResult> {
        self.history(transport, state, request.target, Direction::Forward, cancel)
            .await
    }

    async fn history(
        &mut self,
        transport: &dyn CdpTransport,
        state: &SupervisorState,
        selection: PageSelection,
        direction: Direction,
        cancel: &OperationCancellation,
    ) -> Result<BrowserOperationResult> {
        let bound = bind_target(state, selection)?;
        let before = read_document(transport, &bound.transport_session, bound.target_id).await?;
        let expected_index = match direction {
            Direction::Back => before.history_index.checked_sub(1),
            Direction::Forward => before.history_index.checked_add(1).filter(|index| {
                usize::try_from(*index)
                    .ok()
                    .is_some_and(|index| index < before.history_entries.len())
            }),
        }
        .ok_or_else(|| {
            operation_error(
                ErrorCode::InvalidInput,
                bound.target_id,
                "page history has no entry in the requested direction",
            )
        })?;
        let entry_id = before
            .history_entries
            .get(usize::try_from(expected_index).map_err(|_| {
                operation_error(
                    ErrorCode::InvalidInput,
                    bound.target_id,
                    "page history index is invalid",
                )
            })?)
            .map(|entry| entry.0)
            .ok_or_else(|| {
                operation_error(
                    ErrorCode::InvalidInput,
                    bound.target_id,
                    "page history entry is unavailable",
                )
            })?;
        let (kind, change) = match direction {
            Direction::Back => (BrowserOperationKind::GoBack, PageChange::WentBack),
            Direction::Forward => (BrowserOperationKind::GoForward, PageChange::WentForward),
        };
        let started = self.session_time()?;
        let interaction_id = self.next_interaction_id();
        let dispatched = self.session_time()?;
        let command = cancel
            .race(
                state.connection_generation,
                bound.target_id,
                transport.send_raw(
                    &CommandScope::Session(bound.transport_session.clone()),
                    "Page.navigateToHistoryEntry",
                    json!({"entryId": entry_id}),
                ),
            )
            .await;
        match command {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return self
                    .navigation_failure(
                        transport,
                        state,
                        selection,
                        bound.target_id,
                        kind,
                        interaction_id,
                        started,
                        dispatched,
                        transport_error(error, ErrorCode::NavigationFailed, bound.target_id),
                        false,
                        cancel,
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .navigation_failure(
                        transport,
                        state,
                        selection,
                        bound.target_id,
                        kind,
                        interaction_id,
                        started,
                        dispatched,
                        error,
                        false,
                        cancel,
                    )
                    .await;
            }
        }
        self.invalidate_target_snapshot(bound.target_id);
        match self
            .await_commit(
                transport,
                &bound.transport_session,
                bound.target_id,
                state.connection_generation,
                cancel,
                |current| current.history_index == expected_index,
            )
            .await
        {
            Ok(document) => {
                self.navigation_success(
                    transport,
                    &document,
                    state,
                    cancel,
                    selection,
                    bound.target_id,
                    kind,
                    interaction_id,
                    started,
                    dispatched,
                    change,
                )
                .await
            }
            Err(error) => {
                self.navigation_failure(
                    transport,
                    state,
                    selection,
                    bound.target_id,
                    kind,
                    interaction_id,
                    started,
                    dispatched,
                    error,
                    true,
                    cancel,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn await_reload_commit(
        &self,
        transport: &dyn CdpTransport,
        session: &crate::transport::TransportSessionId,
        target_id: TargetId,
        connection_generation: u64,
        cancel: &OperationCancellation,
        previous_loader: &str,
        marker: &str,
    ) -> Result<DocumentState> {
        let deadline = tokio::time::Instant::now() + self.navigation.commit_timeout;
        loop {
            let current = self
                .observe_before_deadline(
                    connection_generation,
                    target_id,
                    deadline,
                    cancel,
                    read_document(transport, session, target_id),
                )
                .await?;
            if current.loader_id != previous_loader {
                return Ok(current);
            }
            let readiness = self
                .observe_before_deadline(
                    connection_generation,
                    target_id,
                    deadline,
                    cancel,
                    read_reload_readiness(transport, session, target_id, marker),
                )
                .await?;
            if !readiness.marker_present && readiness.ready {
                return Ok(current);
            }
            let wake = tokio::time::sleep_until(
                (tokio::time::Instant::now() + self.navigation.poll_interval).min(deadline),
            );
            self.observe_before_deadline(
                connection_generation,
                target_id,
                deadline,
                cancel,
                async {
                    wake.await;
                    Ok(())
                },
            )
            .await?;
        }
    }

    async fn observe_before_deadline<F, T>(
        &self,
        connection_generation: u64,
        target_id: TargetId,
        deadline: tokio::time::Instant,
        cancel: &OperationCancellation,
        future: F,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        tokio::select! {
            biased;
            error = cancel.wait(connection_generation, target_id) => Err(error),
            _ = tokio::time::sleep_until(deadline) => Err(navigation_error(
                target_id,
                "page navigation did not commit before its deadline",
            )),
            result = future => result,
        }
    }

    async fn await_commit(
        &self,
        transport: &dyn CdpTransport,
        session: &crate::transport::TransportSessionId,
        target_id: TargetId,
        connection_generation: u64,
        cancel: &OperationCancellation,
        committed: impl Fn(&DocumentState) -> bool,
    ) -> Result<DocumentState> {
        let deadline = tokio::time::Instant::now() + self.navigation.commit_timeout;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(navigation_error(
                    target_id,
                    "page navigation did not commit before its deadline",
                ));
            }
            let current = self
                .observe_before_deadline(
                    connection_generation,
                    target_id,
                    deadline,
                    cancel,
                    read_document(transport, session, target_id),
                )
                .await;
            match current {
                Ok(current) if committed(&current) => return Ok(current),
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.code,
                        ErrorCode::BrowserDisconnected
                            | ErrorCode::Cancelled
                            | ErrorCode::NavigationFailed
                    ) =>
                {
                    return Err(error);
                }
                Err(_) => {
                    return Err(navigation_error(
                        target_id,
                        "page navigation state could not be observed",
                    ));
                }
            }
            let wake = tokio::time::sleep_until(
                (tokio::time::Instant::now() + self.navigation.poll_interval).min(deadline),
            );
            cancel.race(connection_generation, target_id, wake).await?;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn navigation_success(
        &mut self,
        transport: &dyn CdpTransport,
        committed: &DocumentState,
        state: &SupervisorState,
        cancel: &OperationCancellation,
        selection: PageSelection,
        target_id: TargetId,
        kind: BrowserOperationKind,
        interaction_id: krometrail_core::InteractionId,
        started: SessionTime,
        dispatched: SessionTime,
        change: PageChange,
    ) -> Result<BrowserOperationResult> {
        let observation = match self
            .restore_viewport_before_navigation_observation(
                transport, state, selection, target_id, cancel,
            )
            .await
        {
            Ok(()) => {
                self.observe_after_operation(transport, state, selection, cancel)
                    .await?
                    .observation
            }
            Err(error) => ObservationPart::Unavailable(error),
        };
        let document_http_status = match bind_target(state, selection) {
            Ok(bound) => {
                read_document_http_status(transport, &bound.transport_session, committed).await
            }
            Err(_) => None,
        };
        let result = self
            .navigation_result(
                target_id,
                kind,
                interaction_id,
                started,
                dispatched,
                PageOperationOutcome::Succeeded(change),
                observation,
            )?
            .with_document_http_status(document_http_status);
        Ok(wrap_result(kind, result))
    }

    async fn restore_viewport_before_navigation_observation(
        &self,
        transport: &dyn CdpTransport,
        state: &SupervisorState,
        selection: PageSelection,
        target_id: TargetId,
        cancel: &OperationCancellation,
    ) -> Result<()> {
        let target = state.resolve_selection(selection)?;
        let Some(viewport) = target.viewport_override else {
            return Ok(());
        };
        let bound = bind_target(state, selection)?;
        cancel
            .race(
                state.connection_generation,
                target_id,
                restore_viewport_for_observation(transport, &bound, viewport),
            )
            .await?
    }

    #[allow(clippy::too_many_arguments)]
    async fn navigation_failure(
        &mut self,
        transport: &dyn CdpTransport,
        state: &SupervisorState,
        selection: PageSelection,
        target_id: TargetId,
        kind: BrowserOperationKind,
        interaction_id: krometrail_core::InteractionId,
        started: SessionTime,
        dispatched: SessionTime,
        error: KrometrailError,
        mutation_accepted: bool,
        cancel: &OperationCancellation,
    ) -> Result<BrowserOperationResult> {
        let observation = if mutation_accepted
            && !matches!(
                error.code,
                ErrorCode::Cancelled | ErrorCode::BrowserDisconnected
            ) {
            self.observe_after_operation(transport, state, selection, cancel)
                .await?
                .observation
        } else {
            ObservationPart::Unavailable(error.clone())
        };
        let result = self.navigation_result(
            target_id,
            kind,
            interaction_id,
            started,
            dispatched,
            PageOperationOutcome::Failed(error),
            observation,
        )?;
        Ok(wrap_result(kind, result))
    }

    #[allow(clippy::too_many_arguments)]
    fn navigation_result(
        &self,
        target_id: TargetId,
        kind: BrowserOperationKind,
        interaction_id: krometrail_core::InteractionId,
        started: SessionTime,
        dispatched: SessionTime,
        outcome: PageOperationOutcome,
        observation: ObservationPart<krometrail_core::LiveObservation>,
    ) -> Result<PageOperationResult> {
        let (completed, observed) = match &observation {
            ObservationPart::Available(observation) => (
                observation.context.started_at,
                Some(observation.context.completed_at),
            ),
            ObservationPart::Unavailable(_) => (self.session_time()?, None),
        };
        let timing = InteractionTiming::new(started, dispatched, completed, observed)?;
        let anchor =
            InteractionAnchor::new(interaction_id, self.session_id, target_id, kind, timing)?;
        let outcome = match outcome {
            PageOperationOutcome::Failed(mut error) => {
                error.context = ErrorContext {
                    session_id: Some(self.session_id),
                    target_id: Some(target_id),
                    interaction_id: Some(interaction_id),
                    range: error.context.range,
                };
                PageOperationOutcome::Failed(error)
            }
            outcome => outcome,
        };
        PageOperationResult::new(anchor, outcome, observation)
    }
}

struct ReloadReadiness {
    marker_present: bool,
    ready: bool,
}

async fn install_reload_marker(
    transport: &dyn CdpTransport,
    session: &crate::transport::TransportSessionId,
    target_id: TargetId,
    marker: &str,
) -> Result<()> {
    let expression = format!(
        "Object.defineProperty(globalThis, {marker:?}, {{value:true, configurable:true}}); true"
    );
    let response = transport
        .send_raw(
            &CommandScope::Session(session.clone()),
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "silent": true,
            }),
        )
        .await
        .map_err(|error| transport_error(error, ErrorCode::NavigationFailed, target_id))?;
    if response
        .pointer("/result/value")
        .or_else(|| response.pointer("/result/result/value"))
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err(navigation_error(
            target_id,
            "reload freshness marker could not be installed",
        ));
    }
    Ok(())
}

async fn read_reload_readiness(
    transport: &dyn CdpTransport,
    session: &crate::transport::TransportSessionId,
    target_id: TargetId,
    marker: &str,
) -> Result<ReloadReadiness> {
    let expression = format!(
        "({{markerPresent:Object.prototype.hasOwnProperty.call(globalThis, {marker:?}), readiness:document.readyState}})"
    );
    let response = transport
        .send_raw(
            &CommandScope::Session(session.clone()),
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "throwOnSideEffect": true,
                "silent": true,
            }),
        )
        .await
        .map_err(|error| transport_error(error, ErrorCode::NavigationFailed, target_id))?;
    let value = response
        .pointer("/result/value")
        .or_else(|| response.pointer("/result/result/value"))
        .ok_or_else(|| navigation_error(target_id, "reload readiness response is malformed"))?;
    let marker_present = value
        .get("markerPresent")
        .and_then(Value::as_bool)
        .ok_or_else(|| navigation_error(target_id, "reload freshness evidence is malformed"))?;
    let ready = matches!(
        value.get("readiness").and_then(Value::as_str),
        Some("interactive" | "complete")
    );
    Ok(ReloadReadiness {
        marker_present,
        ready,
    })
}

async fn read_document(
    transport: &dyn CdpTransport,
    session: &crate::transport::TransportSessionId,
    target_id: TargetId,
) -> Result<DocumentState> {
    let scope = CommandScope::Session(session.clone());
    let frame = transport
        .send_raw(&scope, "Page.getFrameTree", json!({}))
        .await
        .map_err(|error| transport_error(error, ErrorCode::NavigationFailed, target_id))?;
    let frame = frame
        .pointer("/frameTree/frame")
        .or_else(|| frame.pointer("/result/frameTree/frame"))
        .ok_or_else(|| navigation_error(target_id, "main frame response is malformed"))?;
    let loader_id = frame
        .get("loaderId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let url = frame
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let history = transport
        .send_raw(&scope, "Page.getNavigationHistory", json!({}))
        .await
        .map_err(|error| transport_error(error, ErrorCode::NavigationFailed, target_id))?;
    let history = history
        .get("result")
        .filter(|value| value.get("entries").is_some())
        .unwrap_or(&history);
    let history_index = history
        .get("currentIndex")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| navigation_error(target_id, "navigation history index is malformed"))?;
    let history_entries = history
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| navigation_error(target_id, "navigation history entries are malformed"))?
        .iter()
        .map(|entry| {
            let id = entry.get("id").and_then(Value::as_i64).ok_or_else(|| {
                navigation_error(target_id, "navigation history entry id is malformed")
            })?;
            let url = entry
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok((id, url))
        })
        .collect::<Result<Vec<_>>>()?;
    if usize::try_from(history_index)
        .ok()
        .is_none_or(|index| index >= history_entries.len())
    {
        return Err(navigation_error(
            target_id,
            "navigation history index is out of range",
        ));
    }
    Ok(DocumentState {
        frame_id: frame.get("id").and_then(Value::as_str).map(str::to_owned),
        loader_id,
        url,
        history_index,
        history_entries,
    })
}

async fn restore_viewport_for_observation(
    transport: &dyn CdpTransport,
    bound: &super::BoundTarget,
    viewport: krometrail_core::ViewportMetrics,
) -> Result<()> {
    crate::control::viewport::apply_viewport(transport, bound, Some(viewport)).await?;
    crate::control::viewport::observe_effective_viewport(transport, bound, Some(viewport)).await?;
    Ok(())
}

/// Read only the committed main document. The page can replace its own
/// performance methods, so the timing API must run in an isolated world.
/// A concurrent navigation invalidates the value, even for the same URL.
async fn read_document_http_status(
    transport: &dyn CdpTransport,
    session: &crate::transport::TransportSessionId,
    committed: &DocumentState,
) -> Option<u16> {
    let frame_id = committed.frame_id.as_deref()?;
    if committed.loader_id.is_empty()
        || !committed.url.starts_with("http://") && !committed.url.starts_with("https://")
    {
        return None;
    }
    let scope = CommandScope::Session(session.clone());
    let world = transport
        .send_raw(
            &scope,
            "Page.createIsolatedWorld",
            json!({"frameId":frame_id,"worldName":"krometrail-document-status"}),
        )
        .await
        .ok()?;
    let context = world.get("result").unwrap_or(&world)["executionContextId"].as_u64()?;
    let response = transport
        .send_raw(
            &scope,
            "Runtime.evaluate",
            json!({
                "contextId": context,
                "expression":"performance.getEntriesByType('navigation')[0]?.responseStatus",
                "returnByValue": true,
                "silent": true,
            }),
        )
        .await
        .ok()?;
    let status = response
        .pointer("/result/value")
        .or_else(|| response.pointer("/result/result/value"))
        .and_then(Value::as_u64)?;
    let tree = transport
        .send_raw(&scope, "Page.getFrameTree", json!({}))
        .await
        .ok()?;
    let frame = tree
        .get("result")
        .unwrap_or(&tree)
        .pointer("/frameTree/frame")?;
    if frame["id"] != frame_id || frame["loaderId"] != committed.loader_id {
        return None;
    }
    u16::try_from(status)
        .ok()
        .filter(|status| (100..=599).contains(status))
}

/// The command that starts a navigation answers only when the server does. When the server has
/// not answered by the navigation deadline, the transport stops the load so the page stays
/// usable. That is "the server did not answer", and saying the browser rejected the command
/// sends the caller looking for a fault that is not there.
fn navigation_command_error(
    error: crate::transport::TransportError,
    target_id: TargetId,
) -> KrometrailError {
    if matches!(error, crate::transport::TransportError::Timeout) {
        return operation_error(
            ErrorCode::NavigationFailed,
            target_id,
            "the server did not answer before the navigation deadline, so the load was stopped; the page still shows what it had",
        )
        .with_retry(RetryAdvice::AfterRecovery)
        .with_recovery(
            NonEmptyText::new(
                "check that the server is running and reachable, then navigate again; inspect_page shows where the page is now",
            )
            .unwrap(),
        );
    }
    transport_error(error, ErrorCode::NavigationFailed, target_id)
}

/// Chrome's own network error for a navigation it could not load, such as
/// `net::ERR_NAME_NOT_RESOLVED`, with a plain reading of it. Only Chrome's error name is passed
/// on; it never carries the address.
fn navigation_load_error(
    target_id: TargetId,
    error_text: &str,
    became_download: bool,
) -> KrometrailError {
    if became_download {
        return operation_error(
            ErrorCode::NavigationFailed,
            target_id,
            "the address started a download instead of loading a page",
        )
        .with_retry(RetryAdvice::Never)
        .with_recovery(
            NonEmptyText::new("call list_downloads to find the file; the page itself is unchanged")
                .unwrap(),
        );
    }
    let Some(name) = chrome_net_error_name(error_text) else {
        return navigation_error(target_id, "browser rejected page navigation");
    };
    let message = match net_error_meaning(name) {
        Some(meaning) => format!("browser could not load the page: {name} ({meaning})"),
        None => format!("browser could not load the page: {name}"),
    };
    operation_error(ErrorCode::NavigationFailed, target_id, message)
        .with_retry(RetryAdvice::AfterRecovery)
        .with_recovery(
            NonEmptyText::new(
                "check the address and that the server is running, then navigate again; the tab now shows the browser's error page",
            )
            .unwrap(),
        )
}

/// Accept exactly Chrome's `net::ERR_NAME` shape, so page-influenced text never reaches a caller.
fn chrome_net_error_name(error_text: &str) -> Option<&str> {
    let name = error_text.strip_prefix("net::")?;
    let well_formed = name.starts_with("ERR_")
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
    well_formed.then_some(error_text)
}

fn net_error_meaning(name: &str) -> Option<&'static str> {
    let name = name.strip_prefix("net::").unwrap_or(name);
    Some(match name {
        "ERR_NAME_NOT_RESOLVED" => "the host name did not resolve",
        "ERR_CONNECTION_REFUSED" => "nothing is listening at that address",
        "ERR_CONNECTION_TIMED_OUT" | "ERR_TIMED_OUT" => "the server did not answer in time",
        "ERR_CONNECTION_RESET" | "ERR_CONNECTION_CLOSED" | "ERR_EMPTY_RESPONSE" => {
            "the server closed the connection without a reply"
        }
        "ERR_ADDRESS_UNREACHABLE" | "ERR_NETWORK_CHANGED" | "ERR_INTERNET_DISCONNECTED" => {
            "the network could not reach that address"
        }
        "ERR_TOO_MANY_REDIRECTS" => "the server redirected in a loop",
        "ERR_ABORTED" => "the load was abandoned, often by a newer navigation",
        "ERR_FILE_NOT_FOUND" => "that file does not exist",
        "ERR_ACCESS_DENIED" => "the file or address could not be read",
        "ERR_INVALID_URL" | "ERR_UNKNOWN_URL_SCHEME" => {
            "the address is not one the browser can open"
        }
        "ERR_BLOCKED_BY_CLIENT" | "ERR_BLOCKED_BY_ADMINISTRATOR" | "ERR_BLOCKED_BY_RESPONSE" => {
            "the browser blocked the load"
        }
        "ERR_SSL_PROTOCOL_ERROR" | "ERR_SSL_VERSION_OR_CIPHER_MISMATCH" => {
            "a secure connection could not be made"
        }
        _ if name.starts_with("ERR_CERT_") => "the site's certificate was not accepted",
        _ => return None,
    })
}

fn navigation_error(target_id: TargetId, message: &'static str) -> KrometrailError {
    operation_error(ErrorCode::NavigationFailed, target_id, message)
        .with_retry(RetryAdvice::Safe)
        .with_recovery(
            NonEmptyText::new("inspect current page status before deciding whether to retry")
                .unwrap(),
        )
}

fn wrap_result(kind: BrowserOperationKind, result: PageOperationResult) -> BrowserOperationResult {
    match kind {
        BrowserOperationKind::NavigatePage => {
            BrowserOperationResult::NavigatePage(Box::new(result))
        }
        BrowserOperationKind::ReloadPage => BrowserOperationResult::ReloadPage(Box::new(result)),
        BrowserOperationKind::GoBack => BrowserOperationResult::GoBack(Box::new(result)),
        BrowserOperationKind::GoForward => BrowserOperationResult::GoForward(Box::new(result)),
        _ => unreachable!("navigation result kind"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use krometrail_core::{
        IdSource, IdValue, MonotonicClock, ObservedTime, SessionId, SessionOrigin,
        TargetVisibility, ViewportMetrics,
    };
    use std::sync::Mutex;
    use uuid::Uuid;

    use crate::transport::{TransportError, TransportEvents, TransportFuture, TransportSessionId};

    struct TestClock;

    impl MonotonicClock for TestClock {
        fn now(&self) -> ObservedTime {
            ObservedTime::from_nanos(1)
        }
    }

    struct TestIds;

    impl IdSource for TestIds {
        fn next(&self) -> IdValue {
            IdValue::from_uuid(Uuid::from_u128(2))
        }
    }

    #[derive(Default)]
    struct RecordingViewport {
        calls: Mutex<Vec<String>>,
    }

    impl CdpTransport for RecordingViewport {
        fn send_raw(
            &self,
            _scope: &CommandScope,
            method: &str,
            _params: Value,
        ) -> TransportFuture<'_, std::result::Result<Value, TransportError>> {
            self.calls.lock().unwrap().push(method.to_owned());
            let value = match method {
                "Page.getLayoutMetrics" => json!({
                    "cssVisualViewport":{"clientWidth":390,"clientHeight":844},
                    "cssLayoutViewport":{"clientWidth":390,"clientHeight":844}
                }),
                "Runtime.evaluate" => json!({"result":{"value":{
                    "layoutWidth":390,"layoutHeight":844,"scale":3.0,
                    "touchPoints":1,"viewportMetaPresent":true
                }}}),
                _ => json!({}),
            };
            Box::pin(async move { Ok(value) })
        }

        fn subscribe_named(
            &self,
            _scope: &CommandScope,
            _method: &str,
        ) -> TransportFuture<'_, std::result::Result<Box<dyn TransportEvents>, TransportError>>
        {
            Box::pin(async { Err(TransportError::InvalidInput) })
        }

        fn close_reason(&self) -> Option<crate::transport::TransportClose> {
            None
        }

        fn is_closed(&self) -> bool {
            false
        }
    }

    struct StableStaleReload;

    impl CdpTransport for StableStaleReload {
        fn send_raw(
            &self,
            _scope: &CommandScope,
            method: &str,
            _params: Value,
        ) -> TransportFuture<'_, std::result::Result<Value, TransportError>> {
            let value = match method {
                "Page.getFrameTree" => {
                    json!({"frameTree":{"frame":{"id":"main","loaderId":"stable","url":"http://fixture/"}}})
                }
                "Page.getNavigationHistory" => {
                    json!({"currentIndex":0,"entries":[{"id":1,"url":"http://fixture/"}]})
                }
                "Runtime.evaluate" => json!({"result":{"type":"object","value":{
                    "markerPresent":true,"readiness":"complete"
                }}}),
                _ => Value::Object(Default::default()),
            };
            Box::pin(async move { Ok(value) })
        }

        fn subscribe_named(
            &self,
            _scope: &CommandScope,
            _method: &str,
        ) -> TransportFuture<'_, std::result::Result<Box<dyn TransportEvents>, TransportError>>
        {
            Box::pin(async { Err(TransportError::InvalidInput) })
        }

        fn close_reason(&self) -> Option<crate::transport::TransportClose> {
            None
        }

        fn is_closed(&self) -> bool {
            false
        }
    }

    #[test]
    fn a_load_failure_keeps_chromes_network_error_and_says_what_it_means() {
        let refused = navigation_load_error(target(), "net::ERR_CONNECTION_REFUSED", false);
        assert_eq!(refused.code, ErrorCode::NavigationFailed);
        assert_eq!(
            refused.message.as_str(),
            "browser could not load the page: net::ERR_CONNECTION_REFUSED (nothing is listening at that address)"
        );
        assert_eq!(refused.retry, RetryAdvice::AfterRecovery);

        let certificate = navigation_load_error(target(), "net::ERR_CERT_DATE_INVALID", false);
        assert!(
            certificate
                .message
                .as_str()
                .contains("net::ERR_CERT_DATE_INVALID")
        );
        assert!(
            certificate
                .message
                .as_str()
                .contains("certificate was not accepted")
        );

        // An error name this build has no reading for is still passed on.
        let unknown = navigation_load_error(target(), "net::ERR_SOMETHING_NEW_9", false);
        assert_eq!(
            unknown.message.as_str(),
            "browser could not load the page: net::ERR_SOMETHING_NEW_9"
        );

        // Anything that is not Chrome's error-name shape is never echoed.
        for text in [
            "net::ERR_x <script>",
            "https://example.test/secret",
            "ERR_FAILED",
            "",
        ] {
            let rejected = navigation_load_error(target(), text, false);
            assert_eq!(
                rejected.message.as_str(),
                "browser rejected page navigation"
            );
        }
    }

    #[test]
    fn a_navigation_that_became_a_download_says_so_and_is_not_retried() {
        let download = navigation_load_error(target(), "net::ERR_ABORTED", true);
        assert_eq!(
            download.message.as_str(),
            "the address started a download instead of loading a page"
        );
        assert_eq!(download.retry, RetryAdvice::Never);
        assert!(
            download
                .recovery
                .unwrap()
                .as_str()
                .contains("list_downloads")
        );
    }

    #[test]
    fn a_navigation_that_met_its_deadline_says_the_server_did_not_answer() {
        let pending = navigation_command_error(crate::transport::TransportError::Timeout, target());
        assert_eq!(pending.code, ErrorCode::NavigationFailed);
        assert!(pending.message.as_str().contains("did not answer"));
        assert!(pending.message.as_str().contains("load was stopped"));
        assert_eq!(pending.retry, RetryAdvice::AfterRecovery);
        assert!(
            pending
                .recovery
                .unwrap()
                .as_str()
                .contains("navigate again")
        );

        let rejected =
            navigation_command_error(crate::transport::TransportError::CommandFailed, target());
        assert!(rejected.message.as_str().contains("browser rejected"));
    }

    fn target() -> TargetId {
        TargetId::from_uuid(Uuid::from_u128(1))
    }

    #[tokio::test]
    async fn stop_interrupts_an_in_flight_operation_without_waiting_for_transport() {
        let cancellation = OperationCancellation::default();
        let task = {
            let cancellation = cancellation.clone();
            tokio::spawn(async move {
                cancellation
                    .race(0, target(), std::future::pending::<()>())
                    .await
            })
        };
        tokio::task::yield_now().await;
        cancellation.stop();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error.code, ErrorCode::Cancelled);
    }

    #[tokio::test]
    async fn navigation_viewport_restore_is_verified_before_live_observation() {
        let transport = RecordingViewport::default();
        let bound = super::super::BoundTarget {
            target_id: target(),
            browser_target_key: "target-a".to_owned(),
            attachment_generation: 1,
            transport_session: TransportSessionId::new("session-a").unwrap(),
            visibility: TargetVisibility::Visible,
        };
        let metrics = ViewportMetrics::new(390, 844, 3.0, true, true).unwrap();

        restore_viewport_for_observation(&transport, &bound, metrics)
            .await
            .unwrap();

        assert_eq!(
            transport.calls.lock().unwrap().as_slice(),
            [
                "Emulation.setDeviceMetricsOverride",
                "Emulation.setTouchEmulationEnabled",
                "Emulation.setPageScaleFactor",
                "Page.getLayoutMetrics",
                "Runtime.evaluate",
            ]
        );
    }

    #[tokio::test]
    async fn stable_loader_never_accepts_stale_readiness_and_is_deadline_bounded() {
        let mut control = PageControl::new(
            Arc::new(TestClock),
            Arc::new(TestIds),
            SessionId::from_uuid(Uuid::from_u128(3)),
            SessionOrigin::new(ObservedTime::from_nanos(0)),
        );
        control.navigation.commit_timeout = Duration::from_millis(10);
        control.navigation.poll_interval = Duration::from_millis(1);
        let started = tokio::time::Instant::now();
        let error = control
            .await_reload_commit(
                &StableStaleReload,
                &TransportSessionId::new("session-a").unwrap(),
                target(),
                0,
                &OperationCancellation::default(),
                "stable",
                "marker",
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::NavigationFailed);
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn disconnect_is_generation_aware() {
        let cancellation = OperationCancellation::default();
        cancellation.disconnect(0);
        assert_eq!(
            cancellation.verdict(0, target()).unwrap().code,
            ErrorCode::BrowserDisconnected
        );
        assert!(cancellation.verdict(1, target()).is_none());
    }
}
