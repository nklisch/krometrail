use std::sync::Arc;

use krometrail_core::{
    CancellationSignal, CapabilityId, ErrorCode, KrometrailError, NonEmptyText, Result, RetryAdvice,
};
use rmcp::{
    ErrorData, ServerHandler,
    handler::server::tool::{ToolCallContext, ToolRouter},
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, Implementation,
        ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ProtocolVersion, ReadResourceRequestParams, ServerCapabilities, ServerInfo,
    },
    service::{QuitReason, RequestContext, RoleServer, ServerInitializeError, ServiceExt as _},
};
use tracing::Instrument as _;
use uuid::Uuid;

use crate::{
    config::{DiagnosticContext, McpConfig, McpDependencies},
    registry::{MCP_REQUEST_DEADLINE, McpCancellation, build_router},
    resources::{read_resource_with_local, resource_templates},
    session::BrowserSessionOwner,
};

#[derive(Clone)]
pub struct KrometrailMcpServer {
    sessions: Arc<BrowserSessionOwner>,
    catalogue: Arc<crate::catalogue::Catalogue>,
    requests: crate::request_lifecycle::Requests,
    router: Arc<ToolRouter<KrometrailMcpServer>>,
    dependencies: Arc<McpDependencies>,
    config: McpConfig,
    diagnostics: DiagnosticContext,
}

impl KrometrailMcpServer {
    fn new(
        sessions: Arc<BrowserSessionOwner>,
        dependencies: Arc<McpDependencies>,
        config: &McpConfig,
    ) -> Result<Self> {
        let temporal_video_enabled = config.is_enabled(CapabilityId::TemporalVideo);
        if temporal_video_enabled != dependencies.temporal_video.is_some() {
            return Err(service_error(
                "temporal video capability and service construction disagree",
            ));
        }
        let router = Arc::new(build_router(
            config,
            Arc::clone(&dependencies),
            Arc::clone(&sessions),
        )?);
        let diagnostics = dependencies.diagnostics.clone();
        let mut tools = router.list_all();
        for tool in &mut tools {
            let schema = Arc::make_mut(&mut tool.input_schema);
            let properties = schema
                .entry("properties")
                .or_insert_with(|| serde_json::json!({}));
            properties["browser_slot"] = serde_json::json!({
                "type": "string", "pattern": "^[A-Za-z0-9_-]{1,64}$"
            });
        }
        let catalogue = Arc::new(crate::catalogue::Catalogue::new(tools));
        let server = Self {
            sessions,
            catalogue,
            requests: crate::request_lifecycle::Requests::default(),
            router,
            dependencies,
            config: config.clone(),
            diagnostics,
        };
        Ok(server)
    }

    pub(crate) fn sessions(&self) -> &BrowserSessionOwner {
        &self.sessions
    }

    #[cfg(test)]
    pub(crate) fn tools(&self) -> Vec<rmcp::model::Tool> {
        self.catalogue.tools().to_vec()
    }
}

impl ServerHandler for KrometrailMcpServer {
    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, ErrorData> {
        self.catalogue.page(
            request.as_ref().and_then(|r| r.cursor.as_deref()),
            crate::protocol::modern(&context),
        )
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, ErrorData> {
        // Retained evidence is dynamic and potentially large. Agents discover
        // concrete handles from tool responses and follow the strict URI back.
        crate::protocol::no_cursor(&request)?;
        let mut result = ListResourcesResult::with_all_items(Vec::new());
        (result.ttl_ms, result.cache_scope) =
            crate::protocol::cache_fields(crate::protocol::modern(&context), 0);
        Ok(result)
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, ErrorData> {
        crate::protocol::no_cursor(&request)?;
        let mut result =
            ListResourceTemplatesResult::with_all_items(resource_templates(&self.config));
        (result.ttl_ms, result.cache_scope) = crate::protocol::cache_fields(
            crate::protocol::modern(&context),
            crate::protocol::CATALOGUE_TTL_MS,
        );
        Ok(result)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::ReadResourceResponse, ErrorData> {
        let server = self.clone();
        context.ct = context.ct.child_token();
        self.requests
            .run(context.ct.clone(), async move {
                server.read_resource_owned(request, context).await
            })
            .await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let server = self.clone();
        context.ct = context.ct.child_token();
        self.requests
            .run(context.ct.clone(), async move {
                server.call_tool_owned(request, context).await
            })
            .await
    }

    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        std::borrow::Cow::Borrowed(crate::protocol::VERSIONS)
    }

    async fn on_custom_request(
        &self,
        _request: rmcp::model::CustomRequest,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::CustomResult, ErrorData> {
        let mut error = ErrorData::new(
            rmcp::model::ErrorCode::METHOD_NOT_FOUND,
            "Unknown MCP method.",
            None,
        );
        let correlation_id = Uuid::new_v4().to_string();
        attach_error_diagnostics(&mut error, &correlation_id, &self.diagnostics);
        tracing::info!(event = "mcp.request.completed", route = "unknown_method", correlation_id = %correlation_id, outcome = "failed", "mcp.request.completed");
        Err(error)
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::ListPromptsResult, ErrorData> {
        Err(ErrorData::method_not_found::<
            rmcp::model::ListPromptsRequestMethod,
        >())
    }

    async fn complete(
        &self,
        _request: rmcp::model::CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::CompleteResult, ErrorData> {
        Err(ErrorData::method_not_found::<
            rmcp::model::CompleteRequestMethod,
        >())
    }

    fn get_info(&self) -> ServerInfo {
        let capabilities = if resource_templates(&self.config).is_empty() {
            ServerCapabilities::builder().enable_tools().build()
        } else {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build()
        };
        ServerInfo::new(capabilities)
            .with_protocol_version(ProtocolVersion::V_2026_07_28)
            .with_server_info(Implementation::new("krometrail", env!("CARGO_PKG_VERSION")).with_title("Krometrail browser control"))
            .with_instructions("Start or attach before controlling a browser. Use the same browser_slot on start, actions and stop for an independent browser. Named starts default to temporary profiles. list_managed_profiles needs no browser. Temporal evidence remains readable after stop in this process, subject to retention. Range handles and retained resources do not survive process restart. Resource inventories are intentionally empty: use exact URIs from tool results and resource templates, never guess. Downloads require their managed session to remain active. Follow tools/list nextCursor until absent.")
    }
}

impl KrometrailMcpServer {
    async fn read_resource_owned(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::ReadResourceResponse, ErrorData> {
        if request.input_responses.is_some() || request.request_state.is_some() {
            return Err(ErrorData::invalid_params(
                "Resource continuations are not supported.",
                None,
            ));
        }
        let modern = crate::protocol::modern(&context);
        if resource_templates(&self.config).is_empty() {
            return Err(ErrorData::method_not_found::<
                rmcp::model::ReadResourceRequestMethod,
            >());
        }
        let deadline = std::time::Instant::now() + MCP_REQUEST_DEADLINE;
        let cancellation: Arc<dyn CancellationSignal> =
            Arc::new(McpCancellation::new(context.ct.clone()));
        let correlation_id = Uuid::new_v4().to_string();
        let span = tracing::info_span!(
            "mcp.request",
            correlation_id = %correlation_id,
            route = "resources/read"
        );
        async {
            let mut result = read_resource_with_local(
                &request.uri,
                &self.config,
                self.sessions.as_ref(),
                self.dependencies.progressive_evidence.as_ref(),
                self.dependencies.temporal_video.as_deref(),
                deadline,
                cancellation,
            )
            .await;
            if let Err(error) = &mut result {
                attach_error_diagnostics(error, &correlation_id, &self.diagnostics);
            }
            tracing::info!(
                event = "mcp.request.completed",
                outcome = if result.is_ok() {
                    "succeeded"
                } else {
                    "failed"
                },
                "mcp.request.completed"
            );
            result.map(|mut result| {
                (result.ttl_ms, result.cache_scope) = crate::protocol::cache_fields(modern, 0);
                result.into()
            })
        }
        .instrument(span)
        .await
    }
}

impl KrometrailMcpServer {
    async fn call_tool_owned(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, ErrorData> {
        let correlation_id = Uuid::new_v4().to_string();
        if request.input_responses.is_some() || request.request_state.is_some() {
            return Err(ErrorData::invalid_params(
                "Tool continuations are not supported.",
                None,
            ));
        }
        let known = self.catalogue.contains(&request.name);
        let route = if known {
            request.name.to_string()
        } else {
            "unknown_tool".into()
        };
        let span = tracing::info_span!(
            "mcp.request",
            correlation_id = %correlation_id,
            route = %route
        );
        async {
            let mut result = if known {
                let mut scoped = self.clone();
                if let Some(arguments) = request.arguments.as_mut()
                    && let Some(slot) = arguments.remove("browser_slot") {
                    let name = slot.as_str().filter(|value| {
                        (1..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    }).ok_or_else(|| ErrorData::invalid_params("browser_slot must be 1 to 64 letters, digits, underscores or hyphens.", None))?;
                    scoped.sessions = self.sessions.named(name);
                    if request.name == "start_browser" {
                        arguments.entry("profile").or_insert_with(|| serde_json::json!("temporary"));
                    }
                }
                self.router
                    .call(ToolCallContext::new(&scoped, request, context))
                    .await
            } else {
                Err(ErrorData::invalid_params(
                    "Unknown tool; use tools/list to select a registered tool.",
                    None,
                ))
            };
            let outcome = match &mut result {
                Ok(CallToolResponse::Complete(result)) => {
                    attach_diagnostics(result, &correlation_id, &self.diagnostics)
                }
                Ok(_) => "failed",
                Err(error) => {
                    attach_error_diagnostics(error, &correlation_id, &self.diagnostics);
                    "failed"
                }
            };
            tracing::info!(
                event = "mcp.request.completed",
                outcome,
                "mcp.request.completed"
            );
            result
        }
        .instrument(span)
        .await
    }
}

fn attach_error_diagnostics(
    error: &mut ErrorData,
    correlation_id: &str,
    context: &DiagnosticContext,
) {
    let diagnostics = serde_json::json!({
        "correlation_id": correlation_id,
        "log_path": context.log_path().map(|path| path.to_string_lossy()),
    });
    match error.data.take() {
        Some(serde_json::Value::Object(mut data)) => {
            data.insert("diagnostics".into(), diagnostics);
            error.data = Some(serde_json::Value::Object(data));
        }
        Some(data) => error.data = Some(data),
        None => error.data = Some(serde_json::json!({ "diagnostics": diagnostics })),
    }
}

fn attach_diagnostics(
    result: &mut CallToolResult,
    correlation_id: &str,
    context: &DiagnosticContext,
) -> &'static str {
    let Some(serde_json::Value::Object(response)) = result.structured_content.as_mut() else {
        return if result.is_error == Some(true) {
            "failed"
        } else {
            "succeeded"
        };
    };
    let outcome = match response
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(if result.is_error == Some(true) {
            "failed"
        } else {
            "succeeded"
        }) {
        "failed" => "failed",
        "degraded" => "degraded",
        _ => "succeeded",
    };
    if outcome != "succeeded" {
        response.insert(
            "diagnostics".into(),
            serde_json::json!({
                "correlation_id": correlation_id,
                "log_path": context.log_path().map(|path| path.to_string_lossy()),
            }),
        );
    }
    outcome
}

pub struct McpService {
    server: KrometrailMcpServer,
    sessions: Arc<BrowserSessionOwner>,
}

impl McpService {
    pub async fn serve_stdio(self) -> Result<()> {
        let stop = tokio_util::sync::CancellationToken::new();
        let signal_stop = stop.clone();
        // Install listeners before a cold client can see the first byte.
        // A task spawned here need not be polled before response delivery.
        let shutdown = shutdown_signal()?;
        let signal = tokio::spawn(async move {
            shutdown.await;
            signal_stop.cancel();
        });
        let io = crate::stdio::State::new(stop.clone());
        let reader = crate::stdio::Reader {
            inner: tokio::io::stdin(),
            state: io.clone(),
        };
        let writer = crate::stdio::Writer::new(tokio::io::stdout(), io.clone());
        let result = self
            .serve_transport((reader, writer), stop, std::time::Duration::from_secs(30))
            .await;
        signal.abort();
        let _ = signal.await;
        match (result, io.failure()) {
            (Err(error), Some(message)) => {
                Err(delivery_error(format!("{message}; {}", error.message)))
            }
            (Err(error), None) => Err(error),
            (Ok(()), Some(message)) => Err(delivery_error(message)),
            (Ok(()), None) => Ok(()),
        }
    }

    async fn serve_transport<T, A>(
        self,
        transport: T,
        stop: tokio_util::sync::CancellationToken,
        budget: std::time::Duration,
    ) -> Result<()>
    where
        T: rmcp::transport::IntoTransport<RoleServer, std::io::Error, A> + Send + 'static,
    {
        let requests = self.server.requests.clone();
        let watch_requests = requests.clone();
        let sessions = Arc::clone(&self.sessions);
        let watch_stop = stop.clone();
        let watcher = tokio::spawn(async move {
            watch_stop.cancelled().await;
            sessions.begin_shutdown();
            watch_requests.stop(budget);
        });
        let initialized = await_sdk_phase(
            self.server.serve_with_ct(transport, stop.clone()),
            &stop,
            &requests,
            budget,
        )
        .await;
        let result = match initialized {
            Some(Ok(running)) => {
                match await_sdk_phase(running.waiting(), &stop, &requests, budget).await {
                    Some(Ok(QuitReason::Closed | QuitReason::Cancelled)) => Ok(()),
                    Some(_) => Err(service_error("MCP stdio service ended unexpectedly")),
                    None => Err(interrupted_transport()),
                }
            }
            Some(Err(
                ServerInitializeError::ConnectionClosed(_) | ServerInitializeError::Cancelled,
            )) => Ok(()),
            Some(Err(_)) => Err(service_error("MCP stdio service could not start")),
            None => Err(interrupted_transport()),
        };
        stop.cancel();
        self.sessions.begin_shutdown();
        let deadline = requests.stop(budget);
        let cleanup = tokio::time::timeout_at(deadline, async {
            let ((), browser) = tokio::join!(requests.drained(), self.sessions.shutdown());
            browser
        })
        .await;
        watcher.abort();
        let _ = watcher.await;
        match cleanup {
            Ok(cleanup) => result.and(cleanup),
            Err(_) => {
                requests.abort_remaining();
                Err(delivery_error(
                    "MCP shutdown deadline exhausted; application cleanup is incomplete",
                ))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn server(&self) -> &KrometrailMcpServer {
        &self.server
    }
}

fn interrupted_transport() -> KrometrailError {
    delivery_error(
        "MCP response transport did not finish shutdown; unread responses were interrupted",
    )
}

async fn await_sdk_phase<T>(
    future: impl std::future::Future<Output = T>,
    stop: &tokio_util::sync::CancellationToken,
    requests: &crate::request_lifecycle::Requests,
    budget: std::time::Duration,
) -> Option<T> {
    tokio::pin!(future);
    tokio::select! {
        result = &mut future => Some(result),
        () = stop.cancelled() => {
            let deadline=requests.stop(budget);
            // The SDK's response-drain timeout does not bound transport.close().
            // Reserve time for application cleanup when a client leaves stdout blocked.
            let transport_deadline=deadline.min(deadline-budget+std::time::Duration::from_secs(3));
            tokio::time::timeout_at(transport_deadline,&mut future).await.ok()
        }
    }
}

#[cfg(unix)]
fn shutdown_signal() -> Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())
        .map_err(|_| service_error("failed to install the MCP interrupt listener"))?;
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|_| service_error("failed to install the MCP termination listener"))?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    })
}

#[cfg(not(unix))]
fn shutdown_signal() -> Result<impl std::future::Future<Output = ()>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

fn delivery_error(message: impl Into<String>) -> KrometrailError {
    KrometrailError::new(ErrorCode::Internal, NonEmptyText::new(message).unwrap())
        .with_retry(RetryAdvice::AfterRecovery)
        .with_recovery(NonEmptyText::new("inspect whether prior actions completed before repeating them; reconnect only after checking browser and cleanup state").unwrap())
}

fn service_error(message: &'static str) -> KrometrailError {
    KrometrailError::new(
        ErrorCode::Internal,
        NonEmptyText::new(message).expect("static service error is valid"),
    )
    .with_retry(RetryAdvice::AfterRecovery)
    .with_recovery(
        NonEmptyText::new(
            "inspect prior action outcomes and cleanup state before reconnecting or retrying",
        )
        .expect("static service recovery is valid"),
    )
}

pub fn build_service(dependencies: McpDependencies, config: McpConfig) -> Result<McpService> {
    let dependencies = Arc::new(dependencies);
    let sessions = Arc::new(BrowserSessionOwner::new(Arc::clone(&dependencies.browser)));
    let server = KrometrailMcpServer::new(Arc::clone(&sessions), dependencies, &config)?;
    Ok(McpService { server, sessions })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::lifecycle_tool_names;
    use krometrail_core::{
        AnalysisScale, ArtifactCacheDisposition, ArtifactEvidenceHandle, ArtifactFailurePolicy,
        ArtifactGenerationRequest, ArtifactGenerationResult, ArtifactGeneratorRequest,
        ArtifactHandle, ArtifactLabelsRequest, ArtifactOutcome, ArtifactRead,
        BROWSER_OPERATION_REGISTRY, BrowserActionRequest, BrowserCompatibility,
        BrowserConnectRequest, BrowserConnector, BrowserEventDetailRequest, BrowserEventFilter,
        BrowserInstallation, BrowserOperationContext, BrowserOperationKind,
        BrowserOperationRequest, BrowserOperationResult, BrowserOwnership, BrowserProduct,
        BrowserProductVersion, BrowserSessionEvent, BrowserSessionEvents, BrowserSessionPort,
        BrowserSessionState, BrowserStatus, BrowserStopOutcome, BrowserVersion,
        BundleArtifactEvidence, BundleContextEvidence, BundleDegradation, BundleEpochScope,
        CapabilityId, CapabilitySnapshot, CapabilitySupport, CaptureStatistics, CaptureStreamState,
        CaptureTimingSummary, ClickRequest, CoordinateSpace, CssPoint, CssRect, CssSize,
        DeviceScaleFactor, DocumentReadiness, EffectiveBundlePolicy, EncodedScreenshot,
        EveryNthFrame, EvidenceScope, FrameId, GenerateArtifactsRequest, InteractionId,
        InteractionLocator, InteractionOutcome, InteractionRecord, InteractionResult,
        LiveObservation, LocatorSummary, Modifiers, MouseButton, NavigationState, NonEmptyText,
        NormalizationRequest, ObservationContext, ObservationPart, OutputLimitsRequest,
        PageSelection, PageSnapshot, PageState, PageStatus, PixelDimensions, PortFuture,
        ProfileRef, ProgressiveEvidence, ProgressiveEvidenceContext, ProgressiveEvidenceRequest,
        ProgressiveEvidenceResult, ProgressiveRegion, RangeEvidenceAvailability,
        RangeResolutionOptions, RegionFilmstripEvidenceRequest, RendererCapability, ResolvedRange,
        ResolvedRangeEvidenceRequest, ResolvedRangeHandleId, ResolvedRangeHandles, RetentionStatus,
        ScreenshotMetadata, ScreenshotTarget, SessionId, SessionOrigin, SessionRange, SessionTime,
        Sha256Digest, SnapshotGeneration, SnapshotNode, SnapshotNodeId, SourceFrameList,
        SourceFrameSelection, SourceFramesRequest, SourceReadLimitsRequest, StoryboardRequest,
        TargetCaptureStatus, TargetId, TemporalContext, TemporalContextQuery,
        TemporalContextRequest, TemporalDebugBundle, TemporalDebugBundleContext,
        TemporalDebugBundleRequest, TemporalDebugBundles, TemporalDebugHeader,
        TemporalQueryRequest, TemporalRangeAnchor, TemporalRangeAnchorKind,
        TemporalVideoGeneration, TemporalVideoGenerationRequest, TemporalVideoGenerationResult,
        VideoArtifactRead, ViewportState, VisualEpoch,
    };
    use serde_json::{Value, json};
    use std::{
        num::NonZeroU32,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::Notify;

    struct UnusedConnector;

    struct UnusedRangeHandles;

    impl ResolvedRangeHandles for UnusedRangeHandles {
        fn register(
            &self,
            _range: ResolvedRange,
        ) -> PortFuture<'_, krometrail_core::Result<ResolvedRangeHandleId>> {
            Box::pin(std::future::ready(Ok(range_handle_id())))
        }

        fn resolve_available(
            &self,
            _handle: ResolvedRangeHandleId,
        ) -> PortFuture<'_, krometrail_core::Result<ResolvedRange>> {
            Box::pin(std::future::ready(Err(unknown_range_handle_error())))
        }
    }

    #[test]
    fn diagnostics_are_added_only_to_failed_or_degraded_tool_envelopes() {
        let context = DiagnosticContext::new(Some("/private/krometrail.log".into()));
        let error = KrometrailError::new(
            ErrorCode::InvalidInput,
            NonEmptyText::new("invalid fixture request").unwrap(),
        );
        let mut failed = crate::response::visible_error("browser_click", error);
        assert_eq!(
            attach_diagnostics(&mut failed, "correlation-1", &context),
            "failed"
        );
        let structured = failed.structured_content.unwrap();
        assert_eq!(
            structured["diagnostics"],
            serde_json::json!({
                "correlation_id": "correlation-1",
                "log_path": "/private/krometrail.log"
            })
        );

        let mapped = crate::response::map_lifecycle_result("browser_status", json!({})).unwrap();
        let mut succeeded = crate::response::into_call_tool_result(mapped, &[]).unwrap();
        assert_eq!(
            attach_diagnostics(&mut succeeded, "correlation-2", &context),
            "succeeded"
        );
        assert!(
            succeeded
                .structured_content
                .unwrap()
                .get("diagnostics")
                .is_none()
        );

        let error = KrometrailError::new(
            ErrorCode::InvalidInput,
            NonEmptyText::new("invalid fixture request").unwrap(),
        );
        let mut failed_again = crate::response::visible_error("browser_click", error);
        assert_eq!(
            attach_diagnostics(&mut failed_again, "correlation-3", &context),
            "failed"
        );
        assert_eq!(
            failed_again.structured_content.unwrap()["diagnostics"]["correlation_id"],
            "correlation-3"
        );
    }

    #[test]
    fn exhaustive_cap_refusal_keeps_plan_numbers_recovery_and_correlation() {
        let recovery = "narrow the resolved range so at most 240 frames fall inside it, or use uniform_bounded sampling which analyzes a bounded subset of any range";
        let error = KrometrailError::limit_exceeded(
            ErrorCode::ResourceLimitExceeded,
            "exhaustive analysis source plan",
            "241 frames and 3856 decoded bytes",
            "240 frames and 1610612736 decoded bytes",
            None::<String>,
        )
        .with_recovery(NonEmptyText::new(recovery).unwrap());
        let mut result = crate::response::visible_error("generate_artifacts", error);
        assert_eq!(
            attach_diagnostics(
                &mut result,
                "exhaustive-cap-correlation",
                &DiagnosticContext::default()
            ),
            "failed"
        );

        let structured = result.structured_content.unwrap();
        assert_eq!(structured["status"], "failed");
        assert_eq!(structured["error"]["code"], "resource_limit_exceeded");
        assert_eq!(
            structured["error"]["message"],
            "exhaustive analysis source plan: 241 frames and 3856 decoded bytes exceeds limit 240 frames and 1610612736 decoded bytes"
        );
        assert_eq!(structured["error"]["recovery"], recovery);
        assert_eq!(
            structured["diagnostics"]["correlation_id"],
            "exhaustive-cap-correlation"
        );
    }

    /// A dialog blocks its page's renderer, so a default (concise) status call must name it.
    /// Reporting it only where full page rows appear is how the blindness went unnoticed.
    #[test]
    fn concise_status_names_pages_holding_an_open_dialog() {
        let page = |open_dialog| krometrail_core::PageStatus {
            target: krometrail_core::SupervisedTarget {
                target: krometrail_core::PageTarget::new(
                    target_id(),
                    "target-key",
                    "https://example.test",
                    "Example",
                )
                .unwrap(),
                lifecycle: krometrail_core::TargetLifecycle::Attached,
                visibility: krometrail_core::TargetVisibility::Visible,
                attachment_generation: 1,
            },
            selected: true,
            open_dialog,
        };

        let mut status = protocol_status();
        status.pages = vec![page(krometrail_core::OpenDialogState::None)];
        let quiet = crate::response::map_browser_status(
            "browser_status",
            status.clone(),
            crate::response::ResponseRequest::default(),
        )
        .unwrap();
        assert!(quiet.response.result.get("open_dialogs").is_none());

        status.pages = vec![page(krometrail_core::OpenDialogState::Open(
            krometrail_core::BrowserDialogType::Prompt,
        ))];
        let blocked = crate::response::map_browser_status(
            "browser_status",
            status,
            crate::response::ResponseRequest::default(),
        )
        .unwrap();
        assert_eq!(
            blocked.response.result["open_dialogs"][0]["dialog_type"],
            "prompt"
        );
        assert_eq!(
            blocked.response.result["open_dialogs"][0]["target_id"],
            target_id().to_string()
        );
    }

    #[test]
    fn concise_status_retains_capture_failure_and_retention_pressure() {
        let mut status = protocol_status();
        status.capture =
            vec![
                TargetCaptureStatus::new(
                    target_id(),
                    1,
                    CaptureStreamState::Failed,
                    CaptureStatistics::default(),
                    1,
                    0,
                    None,
                    CaptureTimingSummary::empty(),
                    CaptureTimingSummary::empty(),
                    EveryNthFrame::default(),
                    Some(
                        krometrail_core::CaptureFailure::new(
                            krometrail_core::CaptureFailureStage::FramePersistence,
                            KrometrailError::new(
                                ErrorCode::PersistenceFailed,
                                NonEmptyText::new("frame persistence failed").unwrap(),
                            )
                            .with_persistence(krometrail_core::PersistenceFailure::new(
                                krometrail_core::PersistenceOperation::SealedSegmentPublicationSync,
                                krometrail_core::PersistenceFailureCategory::PermissionDenied,
                                krometrail_core::PersistenceRecoverability::WriterUsable,
                            )),
                        )
                        .unwrap(),
                    ),
                )
                .unwrap(),
            ];
        let budget = krometrail_core::DiskBudgetBytes::new(10).unwrap();
        status.retention = RetentionStatus::new(
            budget,
            budget,
            1,
            krometrail_core::StorageUsage::new(10, 0, 0, 0, 0, 0, 0).unwrap(),
            10,
            None,
            None,
            krometrail_core::RecordingBudgetState::PausedBudget,
            krometrail_core::RecordingTrimState::Steady,
            None,
            true,
            true,
            0,
            0,
            0,
        )
        .unwrap();

        let concise = crate::response::map_browser_status(
            "browser_status",
            status.clone(),
            crate::response::ResponseRequest::default(),
        )
        .unwrap();
        assert_eq!(concise.response.result["capture"][0]["state"], "failed");
        assert_eq!(
            concise.response.result["capture"][0]["failure"]["stage"],
            "frame_persistence"
        );
        assert_eq!(
            concise.response.result["capture"][0]["failure"]["cause"]["persistence"]["operation"],
            "sealed_segment_publication_sync"
        );
        assert_eq!(
            concise.response.result["retention"]["budget_state"],
            "paused_budget"
        );
        assert_eq!(
            concise.response.result["retention"]["recording_blocked"],
            true
        );
        assert_eq!(concise.response.result["retention"]["effective_bytes"], 10);
        assert_eq!(concise.response.result["retention"]["live_instances"], 1);
        assert_eq!(concise.response.result["retention"]["trim_state"], "steady");
        assert_eq!(
            concise.response.result["retention"]["grace_overridden_through"],
            Value::Null
        );
        assert_eq!(
            concise.response.result["server_version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(concise.response.result.get("compatibility").is_none());

        let full = crate::response::map_browser_status(
            "browser_status",
            status,
            crate::response::ResponseRequest {
                detail: crate::response::ResponseDetail::Full,
                inline_images: Some(false),
            },
        )
        .unwrap();
        assert!(full.response.result.get("compatibility").is_some());
        assert_eq!(
            full.response.result["server_version"],
            env!("CARGO_PKG_VERSION")
        );
    }

    impl BrowserConnector for UnusedConnector {
        fn installations(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<BrowserInstallation>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn managed_profiles(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<krometrail_core::ManagedProfileSummary>>>
        {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn connect(
            &self,
            _request: BrowserConnectRequest,
        ) -> PortFuture<'_, krometrail_core::Result<Arc<dyn BrowserSessionPort>>> {
            panic!("tool registration must not connect a browser")
        }
    }

    struct UnusedTemporal;

    impl TemporalDebugBundles for UnusedTemporal {
        fn bundle(
            &self,
            _request: TemporalDebugBundleRequest,
            _context: TemporalDebugBundleContext,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalDebugBundle>> {
            panic!("temporal bundle should not be called by a control-only test")
        }
    }

    impl ProgressiveEvidence for UnusedTemporal {
        fn execute(
            &self,
            _request: ProgressiveEvidenceRequest,
            _context: ProgressiveEvidenceContext,
        ) -> PortFuture<'_, krometrail_core::Result<ProgressiveEvidenceResult>> {
            panic!("progressive evidence should not be called by a control-only test")
        }
    }

    impl TemporalContextQuery for UnusedTemporal {
        fn context(
            &self,
            _request: TemporalContextRequest,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalContext>> {
            panic!("temporal context should not be called by a control-only test")
        }
    }

    fn dependencies(browser: Arc<dyn BrowserConnector>) -> McpDependencies {
        let temporal = Arc::new(UnusedTemporal);
        McpDependencies {
            browser,
            temporal_debug_bundles: Arc::clone(&temporal) as Arc<dyn TemporalDebugBundles>,
            progressive_evidence: Arc::clone(&temporal) as Arc<dyn ProgressiveEvidence>,
            temporal_context: temporal as Arc<dyn TemporalContextQuery>,
            range_handles: Arc::new(UnusedRangeHandles),
            temporal_video: None,
            diagnostics: DiagnosticContext::default(),
        }
    }

    struct UnusedVideo;

    impl TemporalVideoGeneration for UnusedVideo {
        fn generate_video(
            &self,
            _request: TemporalVideoGenerationRequest,
            _context: krometrail_core::ArtifactGenerationContext,
        ) -> PortFuture<'_, Result<TemporalVideoGenerationResult>> {
            panic!("unused video service must not generate")
        }

        fn read_video_artifact(
            &self,
            _request: krometrail_core::RetrieveArtifactRequest,
        ) -> PortFuture<'_, Result<VideoArtifactRead>> {
            panic!("unused video service must not read")
        }
    }

    fn qualified_video_config() -> McpConfig {
        McpConfig::from_snapshot(
            CapabilitySnapshot::resolve_defaults(&[CapabilityId::TemporalVideo]).unwrap(),
        )
    }

    struct FailingVideo {
        calls: AtomicUsize,
        context: Mutex<Option<(bool, bool)>>,
    }

    struct CleanupVideo {
        cleanup_delay: std::time::Duration,
        publication_started: Notify,
        publication_cleanup_complete: Notify,
        cleaned: AtomicBool,
    }

    impl TemporalVideoGeneration for CleanupVideo {
        fn generate_video(
            &self,
            _request: TemporalVideoGenerationRequest,
            context: krometrail_core::ArtifactGenerationContext,
        ) -> PortFuture<'_, Result<TemporalVideoGenerationResult>> {
            Box::pin(async move {
                let cancellation = context
                    .cancellation
                    .expect("MCP video request carries cancellation into publication");
                self.publication_started.notify_one();
                cancellation.cancelled().await;
                tokio::time::sleep(self.cleanup_delay).await;
                self.cleaned.store(true, Ordering::SeqCst);
                self.publication_cleanup_complete.notify_one();
                Err(KrometrailError::new(
                    ErrorCode::Cancelled,
                    NonEmptyText::new("fixture publication was cancelled and cleaned").unwrap(),
                ))
            })
        }

        fn read_video_artifact(
            &self,
            _request: krometrail_core::RetrieveArtifactRequest,
        ) -> PortFuture<'_, Result<VideoArtifactRead>> {
            panic!("cancellation cleanup test must not read retained artifacts")
        }
    }

    impl TemporalVideoGeneration for FailingVideo {
        fn generate_video(
            &self,
            _request: TemporalVideoGenerationRequest,
            context: krometrail_core::ArtifactGenerationContext,
        ) -> PortFuture<'_, Result<TemporalVideoGenerationResult>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.context.lock().unwrap() =
                Some((context.deadline.is_some(), context.cancellation.is_some()));
            Box::pin(std::future::ready(Err(KrometrailError::new(
                ErrorCode::VideoEncoderUnavailable,
                NonEmptyText::new("qualified encoder stopped after server startup").unwrap(),
            )
            .with_recovery(
                NonEmptyText::new(
                    "restore the qualified FFmpeg installation and restart the MCP server",
                )
                .unwrap(),
            ))))
        }

        fn read_video_artifact(
            &self,
            _request: krometrail_core::RetrieveArtifactRequest,
        ) -> PortFuture<'_, Result<VideoArtifactRead>> {
            panic!("encoder failure test must not read retained artifacts")
        }
    }

    struct TemporalSpy {
        bundle_calls: AtomicUsize,
        progressive_calls: AtomicUsize,
        context_calls: AtomicUsize,
        bundle_request: Mutex<Option<Value>>,
        progressive_request: Mutex<Option<Value>>,
        context_request: Mutex<Option<Value>>,
    }

    struct TestRangeHandles {
        entry: Mutex<Option<(ResolvedRangeHandleId, ResolvedRange)>>,
        resolve_calls: AtomicUsize,
    }

    impl TestRangeHandles {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entry: Mutex::new(None),
                resolve_calls: AtomicUsize::new(0),
            })
        }
    }

    impl ResolvedRangeHandles for TestRangeHandles {
        fn register(
            &self,
            range: ResolvedRange,
        ) -> PortFuture<'_, krometrail_core::Result<ResolvedRangeHandleId>> {
            let result = range.validate().and_then(|()| {
                let mut entry = self.entry.lock().unwrap();
                match entry.as_ref() {
                    Some((handle, registered)) if registered == &range => Ok(*handle),
                    Some(_) => Err(KrometrailError::new(
                        ErrorCode::Internal,
                        NonEmptyText::new("test range handle collision").unwrap(),
                    )),
                    None => {
                        let handle = range_handle_id();
                        *entry = Some((handle, range));
                        Ok(handle)
                    }
                }
            });
            Box::pin(std::future::ready(result))
        }

        fn resolve_available(
            &self,
            handle: ResolvedRangeHandleId,
        ) -> PortFuture<'_, krometrail_core::Result<ResolvedRange>> {
            self.resolve_calls.fetch_add(1, Ordering::SeqCst);
            let result = self
                .entry
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(registered, _)| *registered == handle)
                .map(|(_, range)| range.clone())
                .ok_or_else(unknown_range_handle_error);
            Box::pin(std::future::ready(result))
        }
    }

    struct HandleFlowSpy {
        bundle: TemporalDebugBundle,
        progressive_requests: Mutex<Vec<Value>>,
        context_requests: Mutex<Vec<Value>>,
    }

    impl HandleFlowSpy {
        fn new(bundle: TemporalDebugBundle) -> Arc<Self> {
            Arc::new(Self {
                bundle,
                progressive_requests: Mutex::new(Vec::new()),
                context_requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl TemporalDebugBundles for HandleFlowSpy {
        fn bundle(
            &self,
            _request: TemporalDebugBundleRequest,
            _context: TemporalDebugBundleContext,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalDebugBundle>> {
            Box::pin(std::future::ready(Ok(self.bundle.clone())))
        }
    }

    impl ProgressiveEvidence for HandleFlowSpy {
        fn execute(
            &self,
            request: ProgressiveEvidenceRequest,
            _context: ProgressiveEvidenceContext,
        ) -> PortFuture<'_, krometrail_core::Result<ProgressiveEvidenceResult>> {
            self.progressive_requests
                .lock()
                .unwrap()
                .push(serde_json::to_value(&request).unwrap());
            let result = match request {
                ProgressiveEvidenceRequest::ListSourceFrames(request) => Ok(
                    ProgressiveEvidenceResult::ListSourceFrames(Box::new(SourceFrameList {
                        range: request.range,
                        omitted_frame_count: 0,
                        next_offset: None,
                        frames: Vec::new(),
                    })),
                ),
                ProgressiveEvidenceRequest::QueryPinState(request) => {
                    let state = krometrail_core::PinState::new(
                        request.pin_request().unwrap(),
                        false,
                        RangeEvidenceAvailability::Complete,
                        krometrail_core::PinProtectionScope::SourceSegmentsOnly,
                        Vec::new(),
                        Vec::new(),
                        0,
                        RetentionStatus::empty(
                            krometrail_core::DiskBudgetBytes::new(1024).unwrap(),
                        ),
                    )
                    .unwrap();
                    Ok(ProgressiveEvidenceResult::QueryPinState(Box::new(state)))
                }
                _ => Err(TemporalSpy::error()),
            };
            Box::pin(std::future::ready(result))
        }
    }

    impl TemporalContextQuery for HandleFlowSpy {
        fn context(
            &self,
            request: TemporalContextRequest,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalContext>> {
            let range = request.range().clone();
            self.context_requests
                .lock()
                .unwrap()
                .push(serde_json::to_value(&request).unwrap());
            let result = serde_json::from_value(json!({
                "range": range,
                "capture_quality": {
                    "requested_range": range.requested_range,
                    "retained_range": range.resolved_range,
                    "frame_count": 1,
                    "first_frame": {
                        "frame_id": range.frame_ids[0],
                        "capture_ordinal": 1,
                        "session_time": 0
                    },
                    "last_frame": {
                        "frame_id": range.frame_ids[0],
                        "capture_ordinal": 1,
                        "session_time": 0
                    },
                    "cadence": null,
                    "frame_warnings": [],
                    "gaps": [],
                    "gap_summary": {
                        "gap_count": 0,
                        "covered_duration_nanos": 0,
                        "known_missing_frames": 0,
                        "has_unknown_missing_estimate": false
                    },
                    "retention_warnings": [],
                    "epochs": [],
                    "capture_status": {
                        "at_range_start": null,
                        "at_range_end": null,
                        "transitions": []
                    },
                    "warnings": []
                },
                "browser_events": {
                    "effective_range": range.resolved_range,
                    "matched_count": 0,
                    "returned_count": 0,
                    "events": [],
                    "next_cursor": null,
                    "collection_gaps": [],
                    "unavailable_ranges": [],
                    "warnings": []
                }
            }));
            Box::pin(std::future::ready(result.map_err(|_| TemporalSpy::error())))
        }
    }

    impl TemporalSpy {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                bundle_calls: AtomicUsize::new(0),
                progressive_calls: AtomicUsize::new(0),
                context_calls: AtomicUsize::new(0),
                bundle_request: Mutex::new(None),
                progressive_request: Mutex::new(None),
                context_request: Mutex::new(None),
            })
        }

        fn error() -> KrometrailError {
            KrometrailError::new(
                krometrail_core::ErrorCode::Unsupported,
                krometrail_core::NonEmptyText::new("spy result").unwrap(),
            )
        }
    }

    impl TemporalDebugBundles for TemporalSpy {
        fn bundle(
            &self,
            request: TemporalDebugBundleRequest,
            _context: TemporalDebugBundleContext,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalDebugBundle>> {
            self.bundle_calls.fetch_add(1, Ordering::SeqCst);
            *self.bundle_request.lock().unwrap() = Some(serde_json::to_value(request).unwrap());
            Box::pin(std::future::ready(Err(Self::error())))
        }
    }

    impl ProgressiveEvidence for TemporalSpy {
        fn execute(
            &self,
            request: ProgressiveEvidenceRequest,
            _context: ProgressiveEvidenceContext,
        ) -> PortFuture<'_, krometrail_core::Result<ProgressiveEvidenceResult>> {
            self.progressive_calls.fetch_add(1, Ordering::SeqCst);
            *self.progressive_request.lock().unwrap() =
                Some(serde_json::to_value(request).unwrap());
            Box::pin(std::future::ready(Err(Self::error())))
        }
    }

    impl TemporalContextQuery for TemporalSpy {
        fn context(
            &self,
            request: TemporalContextRequest,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalContext>> {
            self.context_calls.fetch_add(1, Ordering::SeqCst);
            *self.context_request.lock().unwrap() = Some(serde_json::to_value(request).unwrap());
            Box::pin(std::future::ready(Err(Self::error())))
        }
    }

    struct TemporalSuccessSpy {
        bundle: TemporalDebugBundle,
        artifact_read: ArtifactRead,
        mismatched_artifact_read: ArtifactRead,
        progressive_calls: AtomicUsize,
    }

    impl TemporalDebugBundles for TemporalSuccessSpy {
        fn bundle(
            &self,
            _request: TemporalDebugBundleRequest,
            _context: TemporalDebugBundleContext,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalDebugBundle>> {
            Box::pin(std::future::ready(Ok(self.bundle.clone())))
        }
    }

    impl ProgressiveEvidence for TemporalSuccessSpy {
        fn execute(
            &self,
            request: ProgressiveEvidenceRequest,
            _context: ProgressiveEvidenceContext,
        ) -> PortFuture<'_, krometrail_core::Result<ProgressiveEvidenceResult>> {
            let call = self.progressive_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let ProgressiveEvidenceRequest::RetrieveArtifact(_) = request else {
                return Box::pin(std::future::ready(Err(KrometrailError::new(
                    krometrail_core::ErrorCode::Unsupported,
                    NonEmptyText::new("fixture only serves artifact reads").unwrap(),
                ))));
            };
            let read = if call <= 3 {
                self.artifact_read.clone()
            } else {
                self.mismatched_artifact_read.clone()
            };
            Box::pin(std::future::ready(Ok(
                ProgressiveEvidenceResult::RetrieveArtifact(Box::new(read)),
            )))
        }
    }

    impl TemporalContextQuery for TemporalSuccessSpy {
        fn context(
            &self,
            _request: TemporalContextRequest,
        ) -> PortFuture<'_, krometrail_core::Result<TemporalContext>> {
            Box::pin(std::future::ready(Err(KrometrailError::new(
                krometrail_core::ErrorCode::Unsupported,
                NonEmptyText::new("fixture does not serve context reads").unwrap(),
            ))))
        }
    }

    fn dependencies_with_spy(
        browser: Arc<dyn BrowserConnector>,
        spy: Arc<TemporalSpy>,
    ) -> McpDependencies {
        McpDependencies {
            browser,
            temporal_debug_bundles: Arc::clone(&spy) as Arc<dyn TemporalDebugBundles>,
            progressive_evidence: Arc::clone(&spy) as Arc<dyn ProgressiveEvidence>,
            temporal_context: spy as Arc<dyn TemporalContextQuery>,
            range_handles: Arc::new(UnusedRangeHandles),
            temporal_video: None,
            diagnostics: DiagnosticContext::default(),
        }
    }

    fn handle_flow_dependencies(
        spy: Arc<HandleFlowSpy>,
        range_handles: Arc<TestRangeHandles>,
    ) -> McpDependencies {
        McpDependencies {
            browser: Arc::new(UnusedConnector),
            temporal_debug_bundles: Arc::clone(&spy) as Arc<dyn TemporalDebugBundles>,
            progressive_evidence: Arc::clone(&spy) as Arc<dyn ProgressiveEvidence>,
            temporal_context: spy as Arc<dyn TemporalContextQuery>,
            range_handles,
            temporal_video: None,
            diagnostics: DiagnosticContext::default(),
        }
    }

    fn session_id() -> SessionId {
        "00000000-0000-0000-0000-000000000001".parse().unwrap()
    }

    fn target_id() -> TargetId {
        "00000000-0000-0000-0000-000000000002".parse().unwrap()
    }

    fn frame_id() -> FrameId {
        "00000000-0000-0000-0000-000000000003".parse().unwrap()
    }

    fn range_handle_id() -> ResolvedRangeHandleId {
        "00000000-0000-0000-0000-000000000005".parse().unwrap()
    }

    fn unknown_range_handle_error() -> KrometrailError {
        KrometrailError::new(
            ErrorCode::EvidenceInvalidated,
            NonEmptyText::new("resolved range handle is unavailable").unwrap(),
        )
        .with_retry(krometrail_core::RetryAdvice::AfterRecovery)
        .with_recovery(
            NonEmptyText::new("run temporal_debug_bundle again to resolve a fresh range").unwrap(),
        )
    }

    fn resolved_range() -> ResolvedRange {
        let range = SessionRange::new(SessionTime::ZERO, SessionTime::from_nanos(10)).unwrap();
        ResolvedRange::new(
            session_id(),
            target_id(),
            TemporalRangeAnchorKind::SessionTime,
            range,
            range,
            vec![frame_id()],
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            RangeResolutionOptions::DEFAULT,
        )
        .unwrap()
    }

    fn bundle_request() -> TemporalDebugBundleRequest {
        TemporalDebugBundleRequest::default_policy(
            TemporalQueryRequest::strict(TemporalRangeAnchor::SessionTime {
                scope: krometrail_core::IntervalAnchorScope::new(session_id(), target_id()),
                range: SessionRange::new(SessionTime::ZERO, SessionTime::from_nanos(10)).unwrap(),
            })
            .unwrap(),
        )
        .unwrap()
    }

    fn artifact_id() -> krometrail_core::ArtifactId {
        "00000000-0000-0000-0000-000000000004".parse().unwrap()
    }

    fn successful_bundle_fixture() -> (Arc<TemporalSuccessSpy>, String, Arc<[u8]>) {
        let range = resolved_range();
        let scope = EvidenceScope::new(session_id(), target_id()).unwrap();
        let bytes: Arc<[u8]> = Arc::from(b"\x89PNG\r\n\x1a\npayload".as_slice());
        let digest = Sha256Digest::digest(&bytes);
        let dimensions = temporal_vision::PixelDimensions::new(1, 1).unwrap();
        let sequence: temporal_vision::FrameSequence<
            FrameId,
            krometrail_core::ArtifactMarkerId,
            krometrail_core::GapId,
            Box<[u8]>,
        > = temporal_vision::FrameSequence::new(
            vec![
                temporal_vision::Frame::new(
                    frame_id(),
                    temporal_vision::Timestamp::from_nanos(0),
                    dimensions,
                    temporal_vision::PixelFormat::Rgba8SrgbStraight,
                    vec![0, 0, 0, 255].into_boxed_slice(),
                )
                .unwrap(),
            ],
            Vec::new(),
            Vec::new(),
            None,
            None,
        )
        .unwrap();
        let manifest_for = |id| {
            temporal_vision::ArtifactManifest::from_sequence(
                id,
                temporal_vision::ArtifactKind::DifferenceMap,
                temporal_vision::EvidenceClass::SourceDerived,
                temporal_vision::AlgorithmDescriptor::new("mcp-fixture", "1").unwrap(),
                &sequence,
                Vec::new(),
                Vec::new(),
                temporal_vision::Parameters::empty(),
                dimensions,
                temporal_vision::OutputHash::from_bytes(*digest.as_bytes()),
            )
            .unwrap()
        };
        let artifact_manifest = manifest_for(artifact_id());
        let core_dimensions = PixelDimensions::new(1, 1).unwrap();
        let media_type = NonEmptyText::new("image/png").unwrap();
        let artifact = ArtifactHandle {
            artifact_id: artifact_id(),
            cache: ArtifactCacheDisposition::Generated,
            media_type: media_type.clone(),
            encoded_byte_len: bytes.len() as u64,
            manifest: artifact_manifest.clone(),
        };
        let artifact_read = ArtifactRead::new(
            ArtifactEvidenceHandle::new(
                artifact_id(),
                scope,
                media_type.clone(),
                digest,
                bytes.len() as u64,
                artifact_manifest.clone(),
            )
            .unwrap(),
            Arc::clone(&bytes),
        )
        .unwrap();
        let mismatched_artifact_read = ArtifactRead::new(
            ArtifactEvidenceHandle::new(
                artifact_id(),
                EvidenceScope::new(
                    session_id(),
                    "00000000-0000-0000-0000-000000000099".parse().unwrap(),
                )
                .unwrap(),
                media_type,
                digest,
                bytes.len() as u64,
                artifact_manifest,
            )
            .unwrap(),
            Arc::clone(&bytes),
        )
        .unwrap();
        let generator = ArtifactGeneratorRequest::Storyboard(StoryboardRequest {
            anchor: SessionTime::from_nanos(5),
            tile_limit: 3,
            noise_floor: 0,
            normalization: NormalizationRequest::new(
                None,
                temporal_vision::Rgb8::new(0, 0, 0),
                AnalysisScale::Identity,
            )
            .unwrap(),
            labels: ArtifactLabelsRequest::new(
                NonEmptyText::new("fixture").unwrap(),
                NonEmptyText::new("mcp").unwrap(),
            ),
            include_orientation: false,
            output: OutputLimitsRequest::new(64, 64, 1024).unwrap(),
        });
        let (requested_query, _, _, _) = bundle_request().into_parts();
        let effective = EffectiveBundlePolicy::new(
            range.resolved_anchor.effective_time,
            BundleEpochScope::Anchor,
            vec![generator],
            ArtifactFailurePolicy::AllowPartial,
            BrowserEventFilter::default(),
            krometrail_core::BrowserEventSelection::compact_default(),
            Vec::new(),
        )
        .unwrap();
        let bundle = TemporalDebugBundle::new(
            requested_query,
            range.clone(),
            effective,
            TemporalDebugHeader::new(
                NonEmptyText::new("fixture temporal bundle").unwrap(),
                Vec::new(),
            )
            .unwrap(),
            Vec::new(),
            BundleArtifactEvidence::Available(ArtifactGenerationResult {
                range,
                epochs: vec![VisualEpoch {
                    index: 0,
                    frame_ids: vec![frame_id()],
                    image: core_dimensions,
                    viewport: core_dimensions,
                    device_scale_factor: DeviceScaleFactor::new(1.0).unwrap(),
                }],
                outcomes: vec![
                    ArtifactOutcome::Available {
                        epoch_index: 0,
                        generator_index: 0,
                        artifact: Box::new(artifact),
                    },
                    ArtifactOutcome::Unavailable {
                        epoch_index: 0,
                        generator_index: 1,
                        artifact_kind: temporal_vision::ArtifactKind::DifferenceMap,
                        error: KrometrailError::new(
                            krometrail_core::ErrorCode::ArtifactGenerationFailed,
                            NonEmptyText::new("fixture secondary artifact unavailable").unwrap(),
                        ),
                    },
                ],
                artifact_grace_overridden: false,
            }),
            BundleContextEvidence::Unavailable {
                error: KrometrailError::new(
                    krometrail_core::ErrorCode::Unsupported,
                    NonEmptyText::new("fixture context is intentionally absent").unwrap(),
                ),
            },
            Vec::new(),
            vec![BundleDegradation::ContextUnavailable],
        )
        .unwrap();
        let uri =
            crate::resources::EvidenceResourceUri::artifact(scope, artifact_id()).canonical_uri();
        (
            Arc::new(TemporalSuccessSpy {
                bundle,
                artifact_read,
                mismatched_artifact_read,
                progressive_calls: AtomicUsize::new(0),
            }),
            uri,
            bytes,
        )
    }

    #[test]
    fn control_registry_is_complete_unique_sorted_and_conservatively_annotated() {
        let service = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::new(vec![CapabilityId::Control]).unwrap(),
        )
        .unwrap();
        let tools = service.server().tools();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        let mut expected: Vec<_> = lifecycle_tool_names()
            .chain(
                BROWSER_OPERATION_REGISTRY
                    .iter()
                    .map(|definition| definition.stable_name),
            )
            .collect();
        expected.sort_unstable();
        assert_eq!(names, expected);
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(service.server().get_info().capabilities.resources.is_some());

        let output_schema = tools[0].output_schema.clone().unwrap();
        for tool in tools {
            assert_eq!(tool.output_schema.as_ref(), Some(&output_schema));
            let annotations = tool.annotations.unwrap();
            assert_eq!(
                annotations.open_world_hint,
                Some(tool.name != "list_managed_profiles")
            );
            if let Some(definition) = BROWSER_OPERATION_REGISTRY
                .iter()
                .find(|definition| definition.stable_name == tool.name)
            {
                let read_only =
                    definition.mutability == krometrail_core::OperationMutability::ReadOnly;
                assert_eq!(annotations.read_only_hint, Some(read_only));
                assert_eq!(annotations.destructive_hint, Some(!read_only));
                assert_eq!(annotations.idempotent_hint, Some(read_only));
            }
        }
    }

    #[test]
    fn temporal_video_construction_and_registry_share_the_startup_snapshot_exactly() {
        let unavailable = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::default(),
        )
        .unwrap();
        let unavailable_tools = unavailable.server().tools();
        let stable_schema = unavailable_tools
            .iter()
            .find(|tool| tool.name == "browser_status")
            .unwrap()
            .output_schema
            .clone()
            .unwrap();
        let stable_schema_json = serde_json::to_string(&stable_schema).unwrap();
        assert!(!stable_schema_json.contains("video_manifest"));
        assert!(!stable_schema_json.contains("\"video\""));

        let missing_service = match build_service(
            dependencies(Arc::new(UnusedConnector)),
            qualified_video_config(),
        ) {
            Ok(_) => panic!("qualified video capability must require its service"),
            Err(error) => error,
        };
        assert_eq!(missing_service.code, ErrorCode::Internal);
        assert_eq!(
            missing_service.message.as_str(),
            "temporal video capability and service construction disagree"
        );

        let mut unexpected = dependencies(Arc::new(UnusedConnector));
        unexpected.temporal_video = Some(Arc::new(UnusedVideo));
        let unexpected_service = match build_service(unexpected, McpConfig::default()) {
            Ok(_) => panic!("disabled video capability must reject an unexpected service"),
            Err(error) => error,
        };
        assert_eq!(unexpected_service.code, ErrorCode::Internal);

        let mut available = dependencies(Arc::new(UnusedConnector));
        available.temporal_video = Some(Arc::new(UnusedVideo));
        let service = build_service(available, qualified_video_config()).unwrap();
        let tools = service.server().tools();
        let qualified_stable_schema = tools
            .iter()
            .find(|tool| tool.name == "browser_status")
            .unwrap()
            .output_schema
            .as_ref()
            .unwrap();
        assert_eq!(qualified_stable_schema, &stable_schema);
        let video_schema = tools
            .iter()
            .find(|tool| tool.name == "generate_temporal_video")
            .unwrap()
            .output_schema
            .as_ref()
            .unwrap();
        let video_schema_json = serde_json::to_string(video_schema).unwrap();
        assert_ne!(video_schema, &stable_schema);
        assert!(video_schema_json.contains("video_manifest"));
        assert!(video_schema_json.contains("\"video\""));
        let names = tools
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        assert!(names.contains(&"generate_temporal_video".to_owned()));
        let templates = resource_templates(&service.server.config);
        assert_eq!(templates.len(), 6);
        let encoded = serde_json::to_string(&templates).unwrap();
        assert!(encoded.contains("/videos/{id}"));
        assert!(encoded.contains("/video-manifests/{id}"));
    }

    #[tokio::test]
    async fn post_start_encoder_failure_is_stable_and_does_not_poison_other_routes() {
        let video = Arc::new(FailingVideo {
            calls: AtomicUsize::new(0),
            context: Mutex::new(None),
        });
        let mut deps = dependencies(Arc::new(UnusedConnector));
        deps.temporal_video = Some(Arc::clone(&video) as Arc<dyn TemporalVideoGeneration>);
        let service = build_service(deps, qualified_video_config()).unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap();
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"video-error-test","version":"1"}
                }
            }),
        )
        .await;
        let _ = read_json(&mut read).await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        let fixture = crate::test_fixture::video_fixture();
        assert_eq!(fixture.result.clips.len(), 2);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"generate_temporal_video",
                    "arguments": serde_json::to_value(fixture.request).unwrap()
                }
            }),
        )
        .await;
        let failed = read_json(&mut read).await;
        assert_eq!(failed["result"]["isError"], true);
        assert_eq!(
            failed["result"]["structuredContent"]["error"]["code"],
            "video_encoder_unavailable"
        );
        assert!(
            failed["result"]["structuredContent"]["error"]["recovery"]
                .as_str()
                .unwrap()
                .contains("restart the MCP server")
        );
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":3,"method":"tools/list","params":{}
            }),
        )
        .await;
        let listed = read_json(&mut read).await;
        assert!(
            listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "browser_status")
        );
        assert_eq!(video.calls.load(Ordering::SeqCst), 1);
        assert_eq!(*video.context.lock().unwrap(), Some((true, true)));
        drop(write);
        drop(read);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn mcp_cancellation_does_not_drop_video_publication_cleanup() {
        let video = Arc::new(CleanupVideo {
            cleanup_delay: std::time::Duration::ZERO,
            publication_started: Notify::new(),
            publication_cleanup_complete: Notify::new(),
            cleaned: AtomicBool::new(false),
        });
        let mut deps = dependencies(Arc::new(UnusedConnector));
        deps.temporal_video = Some(Arc::clone(&video) as Arc<dyn TemporalVideoGeneration>);
        let service = build_service(deps, qualified_video_config()).unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap();
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"video-cancellation-test","version":"1"}
                }
            }),
        )
        .await;
        let _ = read_json(&mut read).await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        let fixture = crate::test_fixture::video_fixture();
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"generate_temporal_video",
                    "arguments": serde_json::to_value(fixture.request).unwrap()
                }
            }),
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            video.publication_started.notified(),
        )
        .await
        .unwrap();
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":2,"reason":"test durable publication cancellation"}
            }),
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            video.publication_cleanup_complete.notified(),
        )
        .await
        .expect("MCP cancellation must await service-owned publication cleanup");
        assert!(video.cleaned.load(Ordering::SeqCst));

        drop(write);
        drop(read);
        server_task.await.unwrap();
    }

    /// Blocks its first operation until the request's own cancellation signal fires, then reports
    /// exactly what the port observed. Later operations answer immediately so an independent
    /// request can be checked against the same session.
    struct CancellationSession {
        status: BrowserStatus,
        execute_calls: AtomicUsize,
        blocked_entered: Notify,
        first_context_cancellable: AtomicBool,
        first_observed_cancellation: AtomicBool,
        later_context_cancelled: AtomicBool,
    }

    impl BrowserSessionPort for CancellationSession {
        fn session_origin(&self) -> SessionOrigin {
            SessionOrigin::new(krometrail_core::ObservedTime::from_nanos(0))
        }

        fn status(&self) -> PortFuture<'_, krometrail_core::Result<BrowserStatus>> {
            Box::pin(std::future::ready(Ok(self.status.clone())))
        }

        fn subscribe(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Box<dyn BrowserSessionEvents>>> {
            Box::pin(std::future::ready(Ok(
                Box::new(ProtocolEvents) as Box<dyn BrowserSessionEvents>
            )))
        }

        fn read_managed_download(
            &self,
            _request: krometrail_core::ReadManagedDownloadRequest,
        ) -> PortFuture<'_, krometrail_core::Result<krometrail_core::ManagedDownloadRead>> {
            Box::pin(std::future::ready(Err(KrometrailError::new(
                ErrorCode::NotFound,
                NonEmptyText::new("cancellation fixture has no managed downloads").unwrap(),
            ))))
        }

        fn execute(
            &self,
            request: BrowserOperationRequest,
            context: BrowserOperationContext,
        ) -> PortFuture<'_, krometrail_core::Result<BrowserOperationResult>> {
            assert!(
                matches!(request, BrowserOperationRequest::ListPages(_)),
                "cancellation test dispatched an unexpected operation"
            );
            if self.execute_calls.fetch_add(1, Ordering::SeqCst) > 0 {
                // A concurrent request carries its own token; cancelling the first must not
                // reach into this one.
                self.later_context_cancelled
                    .store(context.is_cancelled(), Ordering::SeqCst);
                return Box::pin(std::future::ready(Ok(BrowserOperationResult::ListPages(
                    Box::default(),
                ))));
            }
            self.first_context_cancellable
                .store(context.cancellation().is_some(), Ordering::SeqCst);
            Box::pin(async move {
                let signal = context
                    .cancellation()
                    .cloned()
                    .expect("a browser operation must carry its request's cancellation signal");
                self.blocked_entered.notify_one();
                // Park here until the client's `notifications/cancelled` propagates all the way
                // down: rmcp request token -> McpCancellation -> BrowserOperationContext.
                signal.cancelled().await;
                self.first_observed_cancellation
                    .store(true, Ordering::SeqCst);
                Err(KrometrailError::new(
                    ErrorCode::Cancelled,
                    NonEmptyText::new("browser operation observed MCP cancellation").unwrap(),
                ))
            })
        }

        fn stop(&self) -> PortFuture<'_, krometrail_core::Result<BrowserStopOutcome>> {
            Box::pin(std::future::ready(Ok(BrowserStopOutcome::new(
                krometrail_core::BrowserClosure::Detached,
                krometrail_core::ShutdownQuality::Clean,
                None,
                None,
                None,
            )
            .unwrap())))
        }
    }

    struct CancellationConnector {
        session: Arc<CancellationSession>,
    }

    impl BrowserConnector for CancellationConnector {
        fn installations(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<BrowserInstallation>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
        fn managed_profiles(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<krometrail_core::ManagedProfileSummary>>>
        {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
        fn connect(
            &self,
            _request: BrowserConnectRequest,
        ) -> PortFuture<'_, krometrail_core::Result<Arc<dyn BrowserSessionPort>>> {
            Box::pin(std::future::ready(Ok(
                Arc::clone(&self.session) as Arc<dyn BrowserSessionPort>
            )))
        }
    }

    /// Cancellation is only useful if it survives every layer between the wire and the browser
    /// port. Unit-testing `McpCancellation` in isolation would keep passing even if the router
    /// stopped attaching the request's token, so this drives a real `notifications/cancelled`
    /// through the rmcp service while an operation is genuinely in flight.
    #[tokio::test]
    async fn client_cancellation_reaches_the_browser_port_and_spares_other_requests() {
        let session = Arc::new(CancellationSession {
            status: protocol_status(),
            execute_calls: AtomicUsize::new(0),
            blocked_entered: Notify::new(),
            first_context_cancellable: AtomicBool::new(false),
            first_observed_cancellation: AtomicBool::new(false),
            later_context_cancelled: AtomicBool::new(true),
        });
        let service = build_service(
            dependencies(Arc::new(CancellationConnector {
                session: Arc::clone(&session),
            })),
            McpConfig::new(vec![CapabilityId::Control]).unwrap(),
        )
        .unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"cancellation-protocol-test","version":"1"}
                }
            }),
        )
        .await;
        let _ = read_json(&mut read).await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                   "params":{"name":"start_browser","arguments":{}}}),
        )
        .await;
        assert_eq!(read_json(&mut read).await["result"]["isError"], false);

        // Request 3 blocks inside the port until it is cancelled.
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                   "params":{"name":"list_pages","arguments":{}}}),
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.blocked_entered.notified(),
        )
        .await
        .expect("the browser port must be entered before cancellation is sent");
        assert!(
            session.first_context_cancellable.load(Ordering::SeqCst),
            "the router must hand the browser port a cancellation-bearing context"
        );

        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                   "params":{"requestId":3,"reason":"regression: cross-layer cancellation"}}),
        )
        .await;

        // Request 4 is independent and must complete normally while request 3 is cancelled.
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call",
                   "params":{"name":"list_pages","arguments":{}}}),
        )
        .await;
        // Current rmcp suppresses the cancelled request's response, but its owned work
        // must still observe cancellation while the unrelated request completes.
        let unaffected =
            tokio::time::timeout(std::time::Duration::from_secs(5), read_json(&mut read))
                .await
                .unwrap();
        assert_eq!(unaffected["id"], 4);
        assert_eq!(unaffected["result"]["isError"], false);
        assert_eq!(
            unaffected["result"]["structuredContent"]["status"],
            "succeeded"
        );
        assert!(
            session.first_observed_cancellation.load(Ordering::SeqCst),
            "the client's cancellation must reach the in-flight browser operation"
        );
        assert!(
            !session.later_context_cancelled.load(Ordering::SeqCst),
            "cancelling one request must not cancel another request's context"
        );
        assert_eq!(session.execute_calls.load(Ordering::SeqCst), 2);

        drop(write);
        drop(read);
        let _ = server_task.await;
    }

    #[test]
    fn lifecycle_routes_publish_one_generated_stride_contract() {
        let service = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::new(vec![CapabilityId::Control]).unwrap(),
        )
        .unwrap();
        let tools = service.server().tools();
        let input_schema = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("missing lifecycle tool {name}"))
                .input_schema
                .clone()
        };
        let start = input_schema("start_browser");
        let attach = input_schema("attach_browser");
        let start_properties = start.get("properties").unwrap();
        let attach_properties = attach.get("properties").unwrap();
        let start_stride = start_properties.get("every_nth_frame").unwrap().clone();
        let attach_stride = attach_properties.get("every_nth_frame").unwrap().clone();

        assert_eq!(start_stride, attach_stride);
        assert_eq!(start_stride["type"], "integer");
        assert_eq!(start_stride["minimum"], 1);
        assert_eq!(start_stride["maximum"], 60);
        assert_eq!(start_stride["default"], 1);
        assert_eq!(
            start_properties.get("focus").unwrap()["enum"],
            json!(["foreground", "preserve"])
        );
        assert_eq!(
            start_properties.get("focus").unwrap()["default"],
            "foreground"
        );
        assert!(attach_properties.get("focus").is_none());
        for schema in [start.as_ref(), attach.as_ref()] {
            assert!(
                !schema
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(|required| {
                        required.iter().any(|field| field == "every_nth_frame")
                    })
            );
        }
    }

    #[tokio::test]
    async fn start_browser_forwards_explicit_preserve_focus_policy() {
        let connector = LifecycleConnector::new();
        let responses = invoke_control_tools(
            Arc::clone(&connector),
            vec![("start_browser", json!({"focus":"preserve"}))],
        )
        .await;
        assert_eq!(responses[0]["result"]["isError"], false);
        let requests = connector.requests();
        let [BrowserConnectRequest::Launch(request)] = requests.as_slice() else {
            panic!("start_browser did not forward a launch request")
        };
        assert_eq!(request.focus, krometrail_core::BrowserFocusPolicy::Preserve);
    }

    #[tokio::test]
    async fn browser_slot_routes_lifecycle_to_independent_temporary_profiles() {
        let connector = LifecycleConnector::new();
        let responses = invoke_control_tools(
            Arc::clone(&connector),
            vec![
                (
                    "start_browser",
                    json!({"browser_slot":"first", "every_nth_frame":2}),
                ),
                (
                    "start_browser",
                    json!({"browser_slot":"second", "every_nth_frame":7}),
                ),
                ("stop_browser", json!({"browser_slot":"second"})),
                ("browser_status", json!({"browser_slot":"first"})),
                ("browser_status", json!({})),
            ],
        )
        .await;
        for response in &responses[..4] {
            assert_eq!(response["result"]["isError"], false);
        }
        assert_eq!(
            responses[3]["result"]["structuredContent"]["result"]["every_nth_frame"],
            2
        );
        assert_eq!(responses[4]["result"]["isError"], true);
        assert_eq!(connector.requests().len(), 2);
        for request in connector.requests() {
            assert!(
                matches!(request, BrowserConnectRequest::Launch(request) if request.profile == krometrail_core::ManagedProfile::Temporary)
            );
        }
    }

    #[tokio::test]
    async fn lifecycle_routes_forward_defaults_values_and_capture_events_through_the_owner() {
        for route in ["start_browser", "attach_browser"] {
            for requested in [None, Some(1_u8), Some(7), Some(60)] {
                let connector = LifecycleConnector::new();
                let mut arguments = json!({});
                if route == "attach_browser" {
                    arguments["endpoint"] = json!("ws://127.0.0.1:9222");
                }
                if let Some(value) = requested {
                    arguments["every_nth_frame"] = json!(value);
                }
                let responses = invoke_control_tools(
                    Arc::clone(&connector),
                    vec![(route, arguments), ("browser_status", json!({}))],
                )
                .await;
                let expected = requested.unwrap_or(1);
                for response in responses {
                    assert_eq!(response["result"]["isError"], false);
                    assert_eq!(
                        response["result"]["structuredContent"]["result"]["every_nth_frame"],
                        expected
                    );
                }

                assert_eq!(connector.connect_calls.load(Ordering::SeqCst), 1);
                match (route, connector.requests().as_slice()) {
                    ("start_browser", [BrowserConnectRequest::Launch(request)]) => {
                        assert_eq!(request.every_nth_frame.get(), expected);
                    }
                    ("attach_browser", [BrowserConnectRequest::Attach(request)]) => {
                        assert_eq!(request.every_nth_frame.get(), expected);
                    }
                    _ => panic!("lifecycle route did not forward its core request"),
                }

                let mut events = connector.session().subscribe().await.unwrap();
                let event = events.next().await.unwrap().unwrap();
                assert_eq!(
                    serde_json::to_value(&event).unwrap()["status"]["every_nth_frame"],
                    expected
                );
                match event {
                    BrowserSessionEvent::CaptureStateChanged { status } => {
                        assert_eq!(status.every_nth_frame().get(), expected);
                    }
                    event => panic!("unexpected lifecycle capture event: {event:?}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn lifecycle_routes_reject_invalid_stride_before_connector_calls() {
        for invalid in [json!(0), json!(61), json!(null), json!("7"), json!(7.5)] {
            for route in ["start_browser", "attach_browser"] {
                let connector = LifecycleConnector::new();
                let mut arguments = json!({});
                if route == "attach_browser" {
                    arguments["endpoint"] = json!("ws://127.0.0.1:9222");
                }
                arguments["every_nth_frame"] = invalid.clone();
                let response =
                    invoke_control_tools(Arc::clone(&connector), vec![(route, arguments)])
                        .await
                        .pop()
                        .unwrap();
                assert_eq!(response["result"]["isError"], true);
                assert_eq!(
                    response["result"]["structuredContent"]["error"]["code"],
                    "invalid_input"
                );
                assert_eq!(connector.connect_calls.load(Ordering::SeqCst), 0);
                assert!(connector.requests().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn response_defaults_are_concise_and_diagnostics_are_always_actionable() {
        let connector = LifecycleConnector::new();
        let responses = invoke_control_tools(
            Arc::clone(&connector),
            vec![
                ("start_browser", json!({})),
                ("browser_status", json!({})),
                (
                    "navigate_page",
                    json!({"url":"", "response":{"detail":"expanded"}}),
                ),
                (
                    "navigate_page",
                    json!({"url":"", "response":{"extra":true}}),
                ),
                ("browser_status", json!({"response":{"detail":"expanded"}})),
            ],
        )
        .await;
        let status = &responses[1]["result"]["structuredContent"]["result"];
        assert_eq!(status["page_count"], 0);
        assert!(status.get("compatibility").is_none());
        assert!(
            responses[2]["result"]["structuredContent"]
                .get("diagnostics")
                .is_some()
        );
        assert!(
            responses[3]["result"]["structuredContent"]
                .get("diagnostics")
                .is_some()
        );
        assert_eq!(responses[4]["result"]["isError"], false);
        assert!(responses[4]["result"]["structuredContent"]["result"]["pages"].is_array());
    }

    #[test]
    fn capability_filters_keep_temporal_tools_when_control_is_disabled() {
        let service = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::new(vec![
                CapabilityId::TemporalVision,
                CapabilityId::BrowserEvents,
            ])
            .unwrap(),
        )
        .unwrap();
        let mut expected = vec![
            krometrail_core::TEMPORAL_DEBUG_BUNDLE_OPERATION.stable_name,
            krometrail_core::TEMPORAL_RANGE_RESOLUTION_OPERATION.stable_name,
            krometrail_core::TEMPORAL_CONTEXT_OPERATION_REGISTRY[0].stable_name,
        ];
        expected.extend(
            krometrail_core::PROGRESSIVE_EVIDENCE_REGISTRY
                .iter()
                .filter(|definition| {
                    definition.exposure == krometrail_core::OperationExposure::Tool
                })
                .map(|definition| definition.stable_name),
        );
        expected.sort_unstable();
        let tools = service.server().tools();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, expected);
        assert!(names.iter().all(|name| {
            *name != "start_browser" && *name != "list_pages" && *name != "retrieve_artifact"
        }));

        let temporal_only = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::new(vec![CapabilityId::TemporalVision]).unwrap(),
        )
        .unwrap();
        assert!(
            temporal_only
                .server()
                .tools()
                .iter()
                .all(|tool| tool.name != "query_browser_events")
        );
        let events_only = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::new(vec![CapabilityId::BrowserEvents]).unwrap(),
        )
        .unwrap();
        assert_eq!(
            events_only
                .server()
                .tools()
                .iter()
                .map(|tool| tool.name.as_ref())
                .collect::<Vec<_>>(),
            vec!["query_browser_events"]
        );
        assert!(
            events_only
                .server()
                .get_info()
                .capabilities
                .resources
                .is_none()
        );
    }

    struct ProtocolEvents;
    impl BrowserSessionEvents for ProtocolEvents {
        fn next(&mut self) -> PortFuture<'_, krometrail_core::Result<Option<BrowserSessionEvent>>> {
            Box::pin(std::future::ready(Ok(None)))
        }
    }

    struct ProtocolSession {
        status: BrowserStatus,
        execute_calls: Arc<AtomicUsize>,
        stop_calls: Arc<AtomicUsize>,
    }

    fn protocol_click_request() -> ClickRequest {
        ClickRequest::new(
            PageSelection::Selected,
            InteractionLocator::Coordinate {
                point: CssPoint::new(12.0, 18.0).unwrap(),
                space: CoordinateSpace::ViewportCss,
            },
            MouseButton::Left,
            Modifiers::default(),
            1,
            false,
        )
        .unwrap()
    }

    fn protocol_click_result(request: &ClickRequest) -> InteractionResult {
        let context = ObservationContext::new(
            session_id(),
            target_id(),
            1,
            SessionTime::from_nanos(10),
            SessionTime::from_nanos(40),
        )
        .unwrap();
        let dispatch_time = SessionTime::from_nanos(20);
        let live_observation_time = SessionTime::from_nanos(30);
        let record = InteractionRecord::new(
            "00000000-0000-0000-0000-000000000004"
                .parse::<InteractionId>()
                .unwrap(),
            context.clone(),
            dispatch_time,
            live_observation_time,
            BrowserOperationKind::Click,
            request.sanitize(),
            LocatorSummary::from_locator(request.locator()),
            None,
            InteractionOutcome::Dispatched,
            krometrail_core::InteractionPostcondition::unobserved(),
            None,
        )
        .unwrap();

        let rect = CssRect::new(
            CssPoint::new(0.0, 0.0).unwrap(),
            CssSize::new(1280.0, 720.0).unwrap(),
        )
        .unwrap();
        let viewport = ViewportState::new(
            rect,
            rect,
            CssSize::new(1280.0, 2400.0).unwrap(),
            DeviceScaleFactor::new(1.0).unwrap(),
            1.0,
        )
        .unwrap();
        let page = PageState::new(
            context.clone(),
            "https://example.test/after-click",
            "After click",
            viewport,
            NavigationState::new(0, 1, DocumentReadiness::Complete).unwrap(),
        )
        .unwrap();

        let generation = SnapshotGeneration::new(1).unwrap();
        let root_id = SnapshotNodeId::new(1).unwrap();
        let mut nodes = vec![SnapshotNode {
            id: root_id,
            parent: None,
            depth: 0,
            role: "document".into(),
            name: Some("Projection fixture".into()),
            value: None,
            description: None,
            properties: vec![],
            actionable: false,
            reference: None,
            document_rect: None,
        }];
        for value in 2..=121 {
            nodes.push(SnapshotNode {
                id: SnapshotNodeId::new(value).unwrap(),
                parent: Some(root_id),
                depth: 1,
                role: "static_text".into(),
                name: Some(format!("projection-node-{value}")),
                value: None,
                description: None,
                properties: vec![],
                actionable: false,
                reference: None,
                document_rect: None,
            });
        }
        let snapshot = PageSnapshot::new(context.clone(), generation, nodes, 0).unwrap();

        let screenshot = EncodedScreenshot::new(
            ScreenshotMetadata::new(
                context.clone(),
                ScreenshotTarget::Viewport,
                rect,
                PixelDimensions::new(1280, 720).unwrap(),
                DeviceScaleFactor::new(1.0).unwrap(),
            )
            .unwrap(),
            b"\x89PNG\r\n\x1a\nprotocol-projection".to_vec(),
        )
        .unwrap();

        InteractionResult {
            record,
            observation: LiveObservation {
                context,
                page: ObservationPart::Available(page),
                snapshot: ObservationPart::Available(snapshot),
                screenshot: ObservationPart::Available(screenshot),
            },
        }
    }

    impl BrowserSessionPort for ProtocolSession {
        fn session_origin(&self) -> SessionOrigin {
            SessionOrigin::new(krometrail_core::ObservedTime::from_nanos(0))
        }
        fn status(&self) -> PortFuture<'_, krometrail_core::Result<BrowserStatus>> {
            Box::pin(std::future::ready(Ok(self.status.clone())))
        }
        fn subscribe(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Box<dyn BrowserSessionEvents>>> {
            Box::pin(std::future::ready(Ok(
                Box::new(ProtocolEvents) as Box<dyn BrowserSessionEvents>
            )))
        }
        fn read_managed_download(
            &self,
            request: krometrail_core::ReadManagedDownloadRequest,
        ) -> PortFuture<'_, krometrail_core::Result<krometrail_core::ManagedDownloadRead>> {
            Box::pin(std::future::ready(Ok(
                krometrail_core::ManagedDownloadRead {
                    session_id: request.session_id,
                    download_id: request.download_id,
                    media_type: NonEmptyText::new("text/plain").unwrap(),
                    bytes: b"protocol download bytes".to_vec(),
                },
            )))
        }
        fn execute(
            &self,
            request: BrowserOperationRequest,
            _context: BrowserOperationContext,
        ) -> PortFuture<'_, krometrail_core::Result<BrowserOperationResult>> {
            self.execute_calls.fetch_add(1, Ordering::SeqCst);
            let result = match request {
                BrowserOperationRequest::ListPages(_) => {
                    Ok(BrowserOperationResult::ListPages(Box::default()))
                }
                BrowserOperationRequest::Click(request) => Ok(BrowserOperationResult::Click(
                    Box::new(protocol_click_result(&request)),
                )),
                _ => panic!("protocol test dispatched an unexpected operation"),
            };
            Box::pin(std::future::ready(result))
        }
        fn stop(&self) -> PortFuture<'_, krometrail_core::Result<BrowserStopOutcome>> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(BrowserStopOutcome::new(
                krometrail_core::BrowserClosure::Detached,
                krometrail_core::ShutdownQuality::Clean,
                None,
                None,
                None,
            )
            .unwrap())))
        }
    }

    struct ProtocolConnector {
        session: Arc<ProtocolSession>,
    }
    impl BrowserConnector for ProtocolConnector {
        fn installations(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<BrowserInstallation>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
        fn managed_profiles(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<krometrail_core::ManagedProfileSummary>>>
        {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
        fn connect(
            &self,
            _request: BrowserConnectRequest,
        ) -> PortFuture<'_, krometrail_core::Result<Arc<dyn BrowserSessionPort>>> {
            let session = Arc::clone(&self.session) as Arc<dyn BrowserSessionPort>;
            Box::pin(std::future::ready(Ok(session)))
        }
    }

    struct LifecycleEvents {
        next: Option<BrowserSessionEvent>,
    }

    impl BrowserSessionEvents for LifecycleEvents {
        fn next(&mut self) -> PortFuture<'_, krometrail_core::Result<Option<BrowserSessionEvent>>> {
            Box::pin(std::future::ready(Ok(self.next.take())))
        }
    }

    struct LifecycleSession {
        status: BrowserStatus,
        capture_event: BrowserSessionEvent,
    }

    impl BrowserSessionPort for LifecycleSession {
        fn session_origin(&self) -> SessionOrigin {
            SessionOrigin::new(krometrail_core::ObservedTime::from_nanos(0))
        }

        fn status(&self) -> PortFuture<'_, krometrail_core::Result<BrowserStatus>> {
            Box::pin(std::future::ready(Ok(self.status.clone())))
        }

        fn subscribe(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Box<dyn BrowserSessionEvents>>> {
            Box::pin(std::future::ready(Ok(Box::new(LifecycleEvents {
                next: Some(self.capture_event.clone()),
            })
                as Box<dyn BrowserSessionEvents>)))
        }

        fn read_managed_download(
            &self,
            _request: krometrail_core::ReadManagedDownloadRequest,
        ) -> PortFuture<'_, krometrail_core::Result<krometrail_core::ManagedDownloadRead>> {
            Box::pin(std::future::ready(Err(KrometrailError::new(
                ErrorCode::NotFound,
                NonEmptyText::new("lifecycle fixture has no managed downloads").unwrap(),
            ))))
        }

        fn execute(
            &self,
            _request: BrowserOperationRequest,
            _context: BrowserOperationContext,
        ) -> PortFuture<'_, krometrail_core::Result<BrowserOperationResult>> {
            panic!("lifecycle contract test must not execute a browser operation")
        }

        fn stop(&self) -> PortFuture<'_, krometrail_core::Result<BrowserStopOutcome>> {
            Box::pin(std::future::ready(Ok(BrowserStopOutcome::new(
                krometrail_core::BrowserClosure::Detached,
                krometrail_core::ShutdownQuality::Clean,
                None,
                None,
                None,
            )
            .unwrap())))
        }
    }

    struct LifecycleConnector {
        profile_calls: AtomicUsize,
        connect_calls: AtomicUsize,
        requests: Mutex<Vec<BrowserConnectRequest>>,
        session: Mutex<Option<Arc<LifecycleSession>>>,
    }

    impl LifecycleConnector {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                profile_calls: AtomicUsize::new(0),
                connect_calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
                session: Mutex::new(None),
            })
        }

        fn requests(&self) -> Vec<BrowserConnectRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn session(&self) -> Arc<LifecycleSession> {
            self.session
                .lock()
                .unwrap()
                .clone()
                .expect("valid lifecycle call creates a session")
        }
    }

    impl BrowserConnector for LifecycleConnector {
        fn installations(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<BrowserInstallation>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn managed_profiles(
            &self,
        ) -> PortFuture<'_, krometrail_core::Result<Vec<krometrail_core::ManagedProfileSummary>>>
        {
            self.profile_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(Vec::new())))
        }

        fn connect(
            &self,
            request: BrowserConnectRequest,
        ) -> PortFuture<'_, krometrail_core::Result<Arc<dyn BrowserSessionPort>>> {
            let stride = match &request {
                BrowserConnectRequest::Launch(request) => request.every_nth_frame,
                BrowserConnectRequest::Attach(request) => request.every_nth_frame,
            };
            self.connect_calls.fetch_add(1, Ordering::SeqCst);
            self.requests.lock().unwrap().push(request);
            let session = Arc::new(LifecycleSession {
                status: protocol_status_with_stride(stride),
                capture_event: capture_event(stride),
            });
            *self.session.lock().unwrap() = Some(Arc::clone(&session));
            Box::pin(std::future::ready(Ok(
                session as Arc<dyn BrowserSessionPort>
            )))
        }
    }

    fn capture_event(stride: EveryNthFrame) -> BrowserSessionEvent {
        BrowserSessionEvent::CaptureStateChanged {
            status: TargetCaptureStatus::new(
                target_id(),
                1,
                CaptureStreamState::Capturing,
                CaptureStatistics::default(),
                1,
                0,
                None,
                CaptureTimingSummary::empty(),
                CaptureTimingSummary::empty(),
                stride,
                None,
            )
            .unwrap(),
        }
    }

    fn protocol_status() -> BrowserStatus {
        protocol_status_with_stride(EveryNthFrame::default())
    }

    fn terminal_capture_status() -> TargetCaptureStatus {
        TargetCaptureStatus::new(
            target_id(),
            1,
            CaptureStreamState::Failed,
            CaptureStatistics::default(),
            1,
            0,
            None,
            CaptureTimingSummary::empty(),
            CaptureTimingSummary::empty(),
            EveryNthFrame::default(),
            Some(
                krometrail_core::CaptureFailure::new(
                    krometrail_core::CaptureFailureStage::FramePersistence,
                    KrometrailError::new(
                        ErrorCode::PersistenceFailed,
                        NonEmptyText::new("frame persistence failed").unwrap(),
                    )
                    .with_persistence(
                        krometrail_core::PersistenceFailure::new(
                            krometrail_core::PersistenceOperation::SealedSegmentPublicationSync,
                            krometrail_core::PersistenceFailureCategory::PermissionDenied,
                            krometrail_core::PersistenceRecoverability::WriterTerminal,
                        ),
                    ),
                )
                .unwrap(),
            ),
        )
        .unwrap()
    }

    /// The health surfaces used to be the ones that stayed quiet: `browser_status` reported
    /// `state: ready` with an empty `warnings` array while the writer was terminally dead, and
    /// `start_browser` handed back a green light on a session that was already doomed. Capture
    /// health is now applied on the shared response exit every tool passes through, so this
    /// asserts the property for the whole surface rather than for one tool at a time.
    #[test]
    fn no_tool_reports_healthy_capture_while_the_writer_is_terminal() {
        let terminal = [terminal_capture_status()];
        let status = protocol_status();

        let mut responses = Vec::new();
        for detail in [
            crate::response::ResponseDetail::Concise,
            crate::response::ResponseDetail::Expanded,
            crate::response::ResponseDetail::Full,
        ] {
            responses.push(
                crate::response::map_browser_status(
                    "browser_status",
                    status.clone(),
                    crate::response::ResponseRequest {
                        detail,
                        inline_images: Some(false),
                    },
                )
                .unwrap(),
            );
        }
        // `start_browser` and `attach_browser` both return a `BrowserStatus` through the shared
        // lifecycle mapping, which is the path that previously reported `state: capturing`.
        responses
            .push(crate::response::map_lifecycle_result("start_browser", status.clone()).unwrap());
        responses.push(crate::response::map_lifecycle_result("attach_browser", status).unwrap());

        for mapped in responses {
            let tool = mapped.response.tool.clone();
            let result = crate::response::into_call_tool_result(mapped, &terminal).unwrap();
            let structured = result.structured_content.expect("structured response");
            assert_eq!(
                structured["status"], "degraded",
                "{tool} reported healthy capture while the writer was terminal"
            );
            let warnings = structured["warnings"].as_array().expect("warnings array");
            let warning = warnings
                .iter()
                .find(|warning| warning["code"] == "capture_failed")
                .unwrap_or_else(|| panic!("{tool} omitted the capture_failed warning"));
            assert!(
                warning["recovery"]
                    .as_str()
                    .expect("terminal capture failure carries recovery guidance")
                    .contains("restart the Krometrail MCP process"),
                "{tool} lost the terminal recovery path"
            );
        }
    }

    /// Retained endpoints are session-relative, so a raw pair drawn from two different sessions
    /// let an agent read `oldest > newest`. The projection now states the scope instead.
    #[test]
    fn retained_bounds_declare_whether_their_endpoints_are_comparable() {
        let point = |session: u128, nanos: u64| krometrail_core::RetainedPoint {
            session_id: SessionId::from_uuid(uuid::Uuid::from_u128(session)),
            target_id: target_id(),
            session_time: krometrail_core::SessionTime::from_nanos(nanos),
        };
        let retention = |oldest, newest| {
            RetentionStatus::new(
                krometrail_core::DiskBudgetBytes::default(),
                krometrail_core::DiskBudgetBytes::default(),
                1,
                krometrail_core::StorageUsage::new(10, 0, 0, 0, 0, 0, 0).unwrap(),
                0,
                Some(oldest),
                Some(newest),
                krometrail_core::RecordingBudgetState::Available,
                krometrail_core::RecordingTrimState::Steady,
                None,
                false,
                false,
                0,
                0,
                0,
            )
            .unwrap()
        };

        let mut cross_session = protocol_status();
        cross_session.retention = retention(point(7, 126_065_361_437), point(8, 118_028_908_063));
        let mut same_session = protocol_status();
        same_session.retention = retention(point(7, 10), point(7, 40));

        for detail in [
            crate::response::ResponseDetail::Concise,
            crate::response::ResponseDetail::Full,
        ] {
            let request = crate::response::ResponseRequest {
                detail,
                inline_images: Some(false),
            };
            let projected = |status: BrowserStatus| {
                crate::response::map_browser_status("browser_status", status, request)
                    .unwrap()
                    .response
                    .result["retention"]
                    .clone()
            };

            let across = projected(cross_session.clone());
            assert!(across.get("oldest_retained").is_none());
            assert!(across.get("newest_retained").is_none());
            assert_eq!(across["retained_bounds"]["comparable_scope"], false);
            assert!(across["retained_bounds"].get("span_nanos").is_none());

            let within = projected(same_session.clone());
            assert_eq!(within["retained_bounds"]["comparable_scope"], true);
            assert_eq!(within["retained_bounds"]["span_nanos"], 30);
        }
    }

    fn protocol_status_with_stride(stride: EveryNthFrame) -> BrowserStatus {
        let version = BrowserVersion::new(
            BrowserProduct::Chrome,
            BrowserProductVersion::new("1").unwrap(),
            "revision",
            "1.3",
            "agent",
            "1",
        )
        .unwrap();
        let compatibility = BrowserCompatibility::new(
            version,
            RendererCapability::ALL
                .iter()
                .map(|capability| CapabilitySupport::new(*capability, true, true, None).unwrap())
                .collect(),
        )
        .unwrap();
        BrowserStatus::new(
            "00000000-0000-0000-0000-000000000001"
                .parse::<SessionId>()
                .unwrap(),
            BrowserSessionState::Ready,
            BrowserOwnership::Attached,
            ProfileRef::External,
            compatibility,
            None,
            Vec::<PageStatus>::new(),
            Vec::new(),
            RetentionStatus::empty(krometrail_core::DiskBudgetBytes::default()),
            stride,
        )
        .unwrap()
    }

    async fn send_json(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, value: Value) {
        writer
            .write_all(value.to_string().as_bytes())
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn read_json(
        reader: &mut BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    ) -> Value {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(!line.is_empty(), "server closed before a JSON-RPC response");
        serde_json::from_str(&line).unwrap()
    }

    async fn invoke_control_tools(
        connector: Arc<LifecycleConnector>,
        calls: Vec<(&'static str, Value)>,
    ) -> Vec<Value> {
        let browser: Arc<dyn BrowserConnector> = connector;
        let service = build_service(
            dependencies(browser),
            McpConfig::new(vec![CapabilityId::Control]).unwrap(),
        )
        .unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap();
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"lifecycle-route-test","version":"1"}
                }
            }),
        )
        .await;
        let initialized = read_json(&mut read).await;
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;

        let mut responses = Vec::with_capacity(calls.len());
        for (index, (name, arguments)) in calls.into_iter().enumerate() {
            send_json(
                &mut write,
                json!({
                    "jsonrpc":"2.0",
                    "id": index + 2,
                    "method":"tools/call",
                    "params":{"name":name,"arguments":arguments}
                }),
            )
            .await;
            responses.push(read_json(&mut read).await);
        }
        drop(write);
        drop(read);
        let _ = server_task.await;
        responses
    }

    async fn invoke_temporal_tool(
        dependencies: McpDependencies,
        name: &'static str,
        arguments: Value,
    ) -> Value {
        let service = build_service(
            dependencies,
            McpConfig::new(vec![
                CapabilityId::TemporalVision,
                CapabilityId::BrowserEvents,
            ])
            .unwrap(),
        )
        .unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap();
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"temporal-route-test","version":"1"}
                }
            }),
        )
        .await;
        let initialized = read_json(&mut read).await;
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":arguments}}),
        )
        .await;
        let response = read_json(&mut read).await;
        drop(write);
        drop(read);
        let _ = server_task.await;
        response
    }

    async fn invoke_bundle_and_read_resource(
        dependencies: McpDependencies,
        arguments: Value,
        artifact_uri: &str,
        manifest_uri: &str,
    ) -> (Value, Value, Value, Value) {
        let service = build_service(
            dependencies,
            McpConfig::new(vec![
                CapabilityId::TemporalVision,
                CapabilityId::BrowserEvents,
            ])
            .unwrap(),
        )
        .unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap();
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"temporal-artifact-resource-test","version":"1"}
                }
            }),
        )
        .await;
        let initialized = read_json(&mut read).await;
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"temporal_debug_bundle","arguments":arguments}}),
        )
        .await;
        let bundle = read_json(&mut read).await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":artifact_uri}}),
        )
        .await;
        let artifact_resource = read_json(&mut read).await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":manifest_uri}}),
        )
        .await;
        let manifest_resource = read_json(&mut read).await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":artifact_uri}}),
        )
        .await;
        let mismatch = read_json(&mut read).await;
        drop(write);
        drop(read);
        let _ = server_task.await;
        (bundle, artifact_resource, manifest_resource, mismatch)
    }

    #[tokio::test]
    async fn temporal_routes_dispatch_exact_domain_requests_and_reject_invalid_input_before_calls()
    {
        let spy = TemporalSpy::new();
        let bundle = bundle_request();
        let bundle_wire = serde_json::to_value(&bundle).unwrap();
        let _ = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "temporal_debug_bundle",
            bundle_wire.clone(),
        )
        .await;
        assert_eq!(spy.bundle_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            spy.bundle_request.lock().unwrap().as_ref(),
            Some(&bundle_wire)
        );

        let range = resolved_range();
        let progressive = krometrail_core::ProgressiveEvidenceRequest::QueryPinState(
            krometrail_core::ResolvedRangeEvidenceRequest::new(range.clone()).unwrap(),
        );
        let progressive_value = serde_json::to_value(&progressive).unwrap();
        let progressive_wire = progressive_value["request"].clone();
        let _ = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "query_pin_state",
            progressive_wire.clone(),
        )
        .await;
        assert_eq!(spy.progressive_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            spy.progressive_request.lock().unwrap().as_ref(),
            Some(&serde_json::to_value(&progressive).unwrap())
        );

        let source_limits = SourceReadLimitsRequest::new(1, 1024, 2048).unwrap();
        let list_request = SourceFramesRequest::new(
            range.clone(),
            SourceFrameSelection::ResolvedOrder,
            source_limits,
        )
        .unwrap();
        let list_operation = ProgressiveEvidenceRequest::ListSourceFrames(list_request);
        let list_wire = serde_json::to_value(&list_operation).unwrap();
        let _ = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "list_source_frames",
            list_wire["request"].clone(),
        )
        .await;
        assert_eq!(spy.progressive_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            spy.progressive_request.lock().unwrap().as_ref(),
            Some(&list_wire)
        );

        let fetch_request = SourceFramesRequest::new(
            range.clone(),
            SourceFrameSelection::Ids(vec![frame_id()]),
            SourceReadLimitsRequest::new(1, 1024, 1024).unwrap(),
        )
        .unwrap();
        let fetch_operation = ProgressiveEvidenceRequest::FetchSourceFrames(fetch_request);
        let fetch_wire = serde_json::to_value(&fetch_operation).unwrap();
        let _ = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "fetch_source_frames",
            fetch_wire["request"].clone(),
        )
        .await;
        assert_eq!(spy.progressive_calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            spy.progressive_request.lock().unwrap().as_ref(),
            Some(&fetch_wire)
        );

        let normalization = NormalizationRequest::new(
            None,
            temporal_vision::Rgb8::new(0, 0, 0),
            AnalysisScale::Identity,
        )
        .unwrap();
        let generator = ArtifactGeneratorRequest::Storyboard(StoryboardRequest {
            anchor: SessionTime::from_nanos(5),
            tile_limit: 3,
            noise_floor: 0,
            normalization,
            labels: ArtifactLabelsRequest::new(
                NonEmptyText::new("qualification").unwrap(),
                NonEmptyText::new("schema-v5").unwrap(),
            ),
            include_orientation: true,
            output: OutputLimitsRequest::new(64, 64, 1024).unwrap(),
        });
        let artifact_operation = ProgressiveEvidenceRequest::GenerateArtifacts(
            GenerateArtifactsRequest::new(
                ArtifactGenerationRequest::new(
                    range.clone(),
                    vec![],
                    vec![generator],
                    ArtifactFailurePolicy::AllowPartial,
                )
                .unwrap(),
            )
            .unwrap(),
        );
        let artifact_wire = serde_json::to_value(&artifact_operation).unwrap();
        let _ = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "generate_artifacts",
            artifact_wire["request"].clone(),
        )
        .await;
        assert_eq!(spy.progressive_calls.load(Ordering::SeqCst), 4);
        assert_eq!(
            spy.progressive_request.lock().unwrap().as_ref(),
            Some(&artifact_wire)
        );

        let region = ProgressiveRegion::SourcePixels {
            rect: temporal_vision::SignedPixelRect::new(
                0,
                0,
                NonZeroU32::new(1).unwrap(),
                NonZeroU32::new(1).unwrap(),
            )
            .unwrap(),
            source_frame_id: frame_id(),
        };
        let region_operation = ProgressiveEvidenceRequest::GenerateRegionFilmstrip(
            RegionFilmstripEvidenceRequest::new(
                range.clone(),
                region,
                vec![],
                SessionTime::from_nanos(5),
                3,
                temporal_vision::Rgb8::new(0, 0, 0),
                temporal_vision::Rgb8::new(255, 255, 255),
                AnalysisScale::Identity,
                ArtifactLabelsRequest::new(
                    NonEmptyText::new("qualification").unwrap(),
                    NonEmptyText::new("schema-v5").unwrap(),
                ),
                OutputLimitsRequest::new(64, 64, 1024).unwrap(),
            )
            .unwrap(),
        );
        let region_wire = serde_json::to_value(&region_operation).unwrap();
        let _ = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "generate_region_filmstrip",
            region_wire["request"].clone(),
        )
        .await;
        assert_eq!(spy.progressive_calls.load(Ordering::SeqCst), 5);
        assert_eq!(
            spy.progressive_request.lock().unwrap().as_ref(),
            Some(&region_wire)
        );

        for name in ["pin_resolved_range", "unpin_resolved_range"] {
            let pin_operation = match name {
                "pin_resolved_range" => ProgressiveEvidenceRequest::PinResolvedRange(
                    ResolvedRangeEvidenceRequest::new(range.clone()).unwrap(),
                ),
                _ => ProgressiveEvidenceRequest::UnpinResolvedRange(
                    ResolvedRangeEvidenceRequest::new(range.clone()).unwrap(),
                ),
            };
            let pin_wire = serde_json::to_value(&pin_operation).unwrap();
            let _ = invoke_temporal_tool(
                dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
                name,
                pin_wire["request"].clone(),
            )
            .await;
            assert_eq!(
                spy.progressive_request.lock().unwrap().as_ref(),
                Some(&pin_wire)
            );
        }
        assert_eq!(spy.progressive_calls.load(Ordering::SeqCst), 7);

        let detail = BrowserEventDetailRequest::new(
            range,
            None,
            BrowserEventFilter::default(),
            1,
            None,
            vec![],
        )
        .unwrap();
        let detail_wire = serde_json::to_value(&detail).unwrap();
        let _ = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "query_browser_events",
            detail_wire.clone(),
        )
        .await;
        assert_eq!(spy.context_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            spy.context_request.lock().unwrap().as_ref(),
            Some(&serde_json::to_value(detail.context_request()).unwrap())
        );

        let compact = serde_json::to_value(
            TemporalContextRequest::compact(resolved_range(), vec![]).unwrap(),
        )
        .unwrap();
        let compact_response = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "query_browser_events",
            compact,
        )
        .await;
        assert!(
            compact_response["result"]["isError"]
                .as_bool()
                .unwrap_or(false)
        );
        assert_eq!(spy.context_calls.load(Ordering::SeqCst), 1);

        let invalid = invoke_temporal_tool(
            dependencies_with_spy(Arc::new(UnusedConnector), Arc::clone(&spy)),
            "query_browser_events",
            json!({"unexpected": true}),
        )
        .await;
        assert!(invalid["result"]["isError"].as_bool().unwrap_or(false));
        assert_eq!(spy.context_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bundle_range_handle_drives_followups_and_restart_failure_stays_pre_dispatch() {
        let (fixture, _, _) = successful_bundle_fixture();
        let spy = HandleFlowSpy::new(fixture.bundle.clone());
        let handles = TestRangeHandles::new();
        let service = build_service(
            handle_flow_dependencies(Arc::clone(&spy), Arc::clone(&handles)),
            McpConfig::new(vec![
                CapabilityId::TemporalVision,
                CapabilityId::BrowserEvents,
            ])
            .unwrap(),
        )
        .unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap();
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"range-handle-flow-test","version":"1"}
                }
            }),
        )
        .await;
        assert_eq!(
            read_json(&mut read).await["result"]["protocolVersion"],
            "2025-06-18"
        );
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;

        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"temporal_debug_bundle","arguments":serde_json::to_value(bundle_request()).unwrap()}
            }),
        )
        .await;
        let bundle_response = read_json(&mut read).await;
        assert_eq!(bundle_response["result"]["isError"], false);
        let handle = bundle_response["result"]["structuredContent"]["range_handle"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(handle, range_handle_id().to_string());

        let range = resolved_range();
        let mut list_arguments =
            serde_json::to_value(ProgressiveEvidenceRequest::ListSourceFrames(
                SourceFramesRequest::new(
                    range.clone(),
                    SourceFrameSelection::ResolvedOrder,
                    SourceReadLimitsRequest::new(1, 1024, 2048).unwrap(),
                )
                .unwrap(),
            ))
            .unwrap()["request"]
                .clone();
        list_arguments.as_object_mut().unwrap().remove("range");
        list_arguments["range_handle"] = Value::String(handle.clone());
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"list_source_frames","arguments":list_arguments}
            }),
        )
        .await;
        let list_response = read_json(&mut read).await;
        assert_eq!(list_response["result"]["isError"], false);
        assert_eq!(
            list_response["result"]["structuredContent"]["range_handle"],
            handle
        );

        let mut event_arguments = serde_json::to_value(
            BrowserEventDetailRequest::new(
                range.clone(),
                None,
                BrowserEventFilter::default(),
                1,
                None,
                Vec::new(),
            )
            .unwrap(),
        )
        .unwrap();
        event_arguments.as_object_mut().unwrap().remove("range");
        event_arguments["range_handle"] = Value::String(handle.clone());
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":4,"method":"tools/call",
                "params":{"name":"query_browser_events","arguments":event_arguments}
            }),
        )
        .await;
        let event_response = read_json(&mut read).await;
        assert_eq!(event_response["result"]["isError"], false);
        assert_eq!(
            event_response["result"]["structuredContent"]["range_handle"],
            handle
        );
        assert_eq!(
            event_response["result"]["structuredContent"]["result"]["browser_events"]["events"],
            json!([])
        );

        let mut pin_arguments = serde_json::to_value(ProgressiveEvidenceRequest::QueryPinState(
            ResolvedRangeEvidenceRequest::new(range.clone()).unwrap(),
        ))
        .unwrap()["request"]
            .clone();
        pin_arguments.as_object_mut().unwrap().remove("range");
        pin_arguments["range_handle"] = Value::String(handle.clone());
        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":5,"method":"tools/call",
                "params":{"name":"query_pin_state","arguments":pin_arguments.clone()}
            }),
        )
        .await;
        let pin_response = read_json(&mut read).await;
        assert_eq!(pin_response["result"]["isError"], false);
        assert_eq!(
            pin_response["result"]["structuredContent"]["range_handle"],
            handle
        );

        drop(write);
        drop(read);
        let _ = server_task.await;
        assert_eq!(handles.resolve_calls.load(Ordering::SeqCst), 3);
        {
            let progressive_requests = spy.progressive_requests.lock().unwrap();
            let progressive = progressive_requests
                .iter()
                .filter(|request| {
                    matches!(
                        request["operation"].as_str(),
                        Some("list_source_frames" | "query_pin_state")
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(progressive.len(), 2);
            assert_eq!(
                progressive[0]["request"]["range"],
                serde_json::to_value(&range).unwrap()
            );
            assert_eq!(
                progressive[1]["request"]["range"],
                serde_json::to_value(&range).unwrap()
            );
        }
        {
            let context = spy.context_requests.lock().unwrap();
            assert_eq!(context.len(), 1);
            assert_eq!(context[0]["range"], serde_json::to_value(&range).unwrap());
        }

        let restarted_handles = TestRangeHandles::new();
        let restarted = invoke_temporal_tool(
            handle_flow_dependencies(Arc::clone(&spy), Arc::clone(&restarted_handles)),
            "query_pin_state",
            pin_arguments,
        )
        .await;
        assert_eq!(restarted["result"]["isError"], true);
        let error = &restarted["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "evidence_invalidated");
        assert!(
            error["recovery"]
                .as_str()
                .unwrap()
                .contains("temporal_debug_bundle")
        );
        assert_eq!(restarted_handles.resolve_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            spy.progressive_requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request["operation"] == "query_pin_state")
                .count(),
            1
        );

        let mut both_arguments = serde_json::to_value(ProgressiveEvidenceRequest::QueryPinState(
            ResolvedRangeEvidenceRequest::new(range).unwrap(),
        ))
        .unwrap()["request"]
            .clone();
        both_arguments["range_handle"] = Value::String(handle);
        let both_handles = TestRangeHandles::new();
        let both = invoke_temporal_tool(
            handle_flow_dependencies(Arc::clone(&spy), Arc::clone(&both_handles)),
            "query_pin_state",
            both_arguments,
        )
        .await;
        assert_eq!(both["result"]["isError"], true);
        assert_eq!(
            both["result"]["structuredContent"]["error"]["code"],
            "invalid_input"
        );
        assert_eq!(both_handles.resolve_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            spy.progressive_requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request["operation"] == "query_pin_state")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn in_memory_json_rpc_initializes_lists_calls_validates_and_closes() {
        use base64::Engine as _;
        let execute_calls = Arc::new(AtomicUsize::new(0));
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let session = Arc::new(ProtocolSession {
            status: protocol_status(),
            execute_calls: Arc::clone(&execute_calls),
            stop_calls: Arc::clone(&stop_calls),
        });
        let service = build_service(
            dependencies(Arc::new(ProtocolConnector { session })),
            McpConfig::new(vec![CapabilityId::Control]).unwrap(),
        )
        .unwrap();
        let owner = Arc::clone(&service.sessions);
        assert!(Arc::ptr_eq(&owner, &service.server.sessions));
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap()
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);

        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"krometrail-test","version":"1"}
                }
            }),
        )
        .await;
        let initialized = read_json(&mut read).await;
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;

        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"resources/templates/list","params":{}}),
        )
        .await;
        let templates = read_json(&mut read).await;
        assert_eq!(
            templates["result"]["resourceTemplates"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            templates["result"]["resourceTemplates"][0]["uriTemplate"],
            "krometrail://local/{session}/downloads/{id}"
        );
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}),
        )
        .await;
        let mut listed = read_json(&mut read).await;
        let mut tools = listed["result"]["tools"].as_array().unwrap().clone();
        while let Some(cursor) = listed["result"].get("nextCursor").cloned() {
            send_json(
                &mut write,
                json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"cursor":cursor}}),
            )
            .await;
            listed = read_json(&mut read).await;
            tools.extend(
                listed["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .cloned(),
            );
        }
        assert_eq!(
            tools.len(),
            BROWSER_OPERATION_REGISTRY.len() + lifecycle_tool_names().count()
        );
        assert!(
            tools.windows(2).all(|pair| {
                pair[0]["name"].as_str().unwrap() < pair[1]["name"].as_str().unwrap()
            })
        );

        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"start_browser","arguments":{}}}),
        )
        .await;
        assert_eq!(read_json(&mut read).await["result"]["isError"], false);
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_pages","arguments":{}}}),
        )
        .await;
        let valid = read_json(&mut read).await;
        assert_eq!(valid["result"]["isError"], false);
        assert_eq!(valid["result"]["structuredContent"]["status"], "succeeded");
        assert_eq!(execute_calls.load(Ordering::SeqCst), 1);

        let download_uri = "krometrail://local/00000000-0000-0000-0000-000000000001/downloads/00000000-0000-0000-0000-000000000002";
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":6,"method":"resources/read","params":{"uri":download_uri}}),
        )
        .await;
        let download = read_json(&mut read).await;
        assert_eq!(download["result"]["contents"][0]["mimeType"], "text/plain");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(download["result"]["contents"][0]["blob"].as_str().unwrap())
                .unwrap(),
            b"protocol download bytes"
        );

        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"navigate_page","arguments":{"url":""}}}),
        )
        .await;
        let invalid = read_json(&mut read).await;
        assert_eq!(invalid["result"]["isError"], true);
        assert_eq!(
            invalid["result"]["structuredContent"]["error"]["code"],
            "invalid_input"
        );
        assert_eq!(execute_calls.load(Ordering::SeqCst), 1);

        send_json(&mut write, json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"stop_browser","arguments":{}}})).await;
        assert_eq!(read_json(&mut read).await["result"]["isError"], false);
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":download_uri}}),
        )
        .await;
        assert!(read_json(&mut read).await["error"].is_object());

        drop(write);
        drop(read);
        assert!(matches!(server_task.await.unwrap(), QuitReason::Closed));
        owner.shutdown().await.unwrap();
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn successful_mutation_roundtrip_preserves_semantics_across_response_projections() {
        let execute_calls = Arc::new(AtomicUsize::new(0));
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let session = Arc::new(ProtocolSession {
            status: protocol_status(),
            execute_calls: Arc::clone(&execute_calls),
            stop_calls: Arc::clone(&stop_calls),
        });
        let service = build_service(
            dependencies(Arc::new(ProtocolConnector { session })),
            McpConfig::new(vec![CapabilityId::Control]).unwrap(),
        )
        .unwrap();
        let owner = Arc::clone(&service.sessions);
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap()
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);

        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"krometrail-test","version":"1"}
                }
            }),
        )
        .await;
        assert_eq!(
            read_json(&mut read).await["result"]["protocolVersion"],
            "2025-06-18"
        );
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"start_browser","arguments":{}}}),
        )
        .await;
        assert_eq!(read_json(&mut read).await["result"]["isError"], false);

        let projections = [
            None,
            Some(json!({"detail": "expanded"})),
            Some(json!({"detail": "full"})),
            Some(json!({"detail": "full", "inline_images": true})),
        ];
        let mut responses = Vec::new();
        for (index, projection) in projections.into_iter().enumerate() {
            let mut arguments = serde_json::to_value(protocol_click_request())
                .unwrap()
                .as_object()
                .unwrap()
                .clone();
            if let Some(projection) = projection {
                arguments.insert("response".into(), projection);
            }
            send_json(
                &mut write,
                json!({
                    "jsonrpc":"2.0",
                    "id": 3 + index,
                    "method":"tools/call",
                    "params":{"name":"click","arguments":arguments}
                }),
            )
            .await;
            responses.push(read_json(&mut read).await);
        }

        assert_eq!(execute_calls.load(Ordering::SeqCst), 4);
        for (index, response) in responses.iter().enumerate() {
            assert_eq!(response["result"]["isError"], false);
            assert_eq!(
                response["result"]["structuredContent"]["status"],
                "succeeded"
            );
            if index == 0 {
                assert!(
                    response["result"]["structuredContent"]["result"]
                        .get("record")
                        .is_none()
                );
            } else {
                assert_eq!(
                    response["result"]["structuredContent"]["result"]["record"]["outcome"],
                    "dispatched"
                );
            }
            assert!(response["result"]["content"].as_array().is_some());
            assert!(response["result"]["structuredContent"].is_object());
        }

        let structured = responses
            .iter()
            .map(|response| &response["result"]["structuredContent"])
            .collect::<Vec<_>>();
        for projected in structured.iter().skip(2) {
            assert_eq!(
                projected["result"]["record"],
                structured[1]["result"]["record"]
            );
        }
        for projected in structured.iter().skip(1) {
            assert_eq!(projected["interaction"], structured[0]["interaction"]);
            assert_eq!(projected["warnings"], structured[0]["warnings"]);
            assert_eq!(projected["resources"], structured[0]["resources"]);
        }

        let snapshots = structured
            .iter()
            .map(|value| &value["result"]["observation"]["snapshot"]["available"])
            .collect::<Vec<_>>();
        assert!(snapshots[0].get("targets").is_some());
        assert!(snapshots[0].get("nodes").is_none());
        assert_eq!(snapshots[1]["unchanged"], true);
        assert!(snapshots[1].get("semantic_context").is_none());
        // `full` is a bounded projection with the same omission accounting as `expanded`, only
        // with wider ceilings — it never emits the raw node array. Unlike the economical tiers it
        // always materializes: these two calls repeat an unchanged generation, and `full` must
        // still hand back the projected content rather than an `unchanged` summary.
        for snapshot in &snapshots[2..=3] {
            assert!(snapshot.get("unchanged").is_none());
            assert!(snapshot.get("nodes").is_none());
            assert!(snapshot["targets"].is_array());
            assert!(snapshot["semantic_context"].is_array());
            assert!(snapshot["omissions"].is_object());
        }
        assert_eq!(snapshots[3], snapshots[2]);
        for projected in &structured {
            assert_eq!(
                projected["result"]["observation"]["page"]["available"]["url"],
                "https://example.test/after-click"
            );
        }

        let inline_image_count = |index: usize| {
            responses[index]["result"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|content| content["type"] == "image")
                .count()
        };
        assert_eq!(inline_image_count(0), 0);
        assert_eq!(inline_image_count(1), 0);
        assert_eq!(inline_image_count(2), 0);
        assert_eq!(inline_image_count(3), 1);
        assert!(structured[0]["images"].as_array().unwrap().is_empty());
        assert!(structured[1]["images"].as_array().unwrap().is_empty());
        assert_eq!(structured[3]["images"].as_array().unwrap().len(), 1);

        drop(write);
        drop(read);
        assert!(matches!(server_task.await.unwrap(), QuitReason::Closed));
        owner.shutdown().await.unwrap();
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn successful_temporal_bundle_exposes_canonical_artifact_resource_end_to_end() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        let (spy, uri, bytes) = successful_bundle_fixture();
        let scope = EvidenceScope::new(session_id(), target_id()).unwrap();
        let manifest_uri =
            crate::resources::EvidenceResourceUri::artifact_manifest(scope, artifact_id())
                .canonical_uri();
        let expected_manifest =
            serde_json::to_string(&spy.artifact_read.handle.provenance).unwrap();
        let BundleArtifactEvidence::Available(generation) = &spy.bundle.artifacts else {
            unreachable!()
        };
        let concise = crate::response::map_temporal_bundle_result(
            "temporal_debug_bundle",
            spy.bundle.clone(),
            spy.as_ref(),
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            Arc::new(McpCancellation::new(
                tokio_util::sync::CancellationToken::new(),
            )),
            crate::response::ResponseRequest::default(),
        )
        .await
        .unwrap();
        assert_eq!(spy.progressive_calls.load(Ordering::SeqCst), 0);
        assert!(concise.response.images.is_empty());
        assert_eq!(concise.response.resources.len(), 1);
        assert_eq!(
            concise.response.result["artifact_counts"]["selected_epochs"],
            1
        );
        assert_eq!(
            concise.response.result["artifact_counts"]["available_outcomes"],
            1
        );
        assert_eq!(
            concise.response.result["artifact_counts"]["unavailable_outcomes"],
            1
        );
        assert_eq!(
            concise.response.result["artifact_counts"]["omitted_outcomes"],
            1
        );
        assert_eq!(
            concise.response.result["artifact_counts"]["published_resources"],
            1
        );
        assert_eq!(
            concise.response.result["artifact_counts"]["omitted_resources"],
            1
        );
        assert!(
            concise.response.result["artifacts"]["primary"]["artifact"]
                .get("manifest")
                .is_none()
        );
        let generic = crate::response::map_progressive_result(
            "generate_artifacts",
            ProgressiveEvidenceResult::GenerateArtifacts(Box::new(generation.clone())),
            spy.as_ref(),
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            Arc::new(McpCancellation::new(
                tokio_util::sync::CancellationToken::new(),
            )),
            crate::response::ResponseRequest {
                detail: crate::response::ResponseDetail::Full,
                inline_images: Some(false),
            },
        )
        .await
        .unwrap();
        let inline_manifest =
            &generic.response.result["outcomes"][0]["available"]["artifact"]["manifest"];
        assert_eq!(
            inline_manifest["source_frame_ids"],
            serde_json::to_value(spy.artifact_read.handle.provenance.source_frame_ids()).unwrap(),
            "full inlines the bounded manifest presentation"
        );
        assert_eq!(inline_manifest["omitted_id_counts"]["source_frame_ids"], 0);
        assert!(inline_manifest["manifest_uri"].is_string());
        assert_eq!(generic.response.resources.len(), 1);
        let generic_with_image = crate::response::map_progressive_result(
            "generate_artifacts",
            ProgressiveEvidenceResult::GenerateArtifacts(Box::new(generation.clone())),
            spy.as_ref(),
            std::time::Instant::now() + std::time::Duration::from_secs(1),
            Arc::new(McpCancellation::new(
                tokio_util::sync::CancellationToken::new(),
            )),
            crate::response::ResponseRequest::default().with_inline_default(true),
        )
        .await
        .unwrap();
        assert_eq!(generic_with_image.response.images.len(), 1);
        let generic_content =
            crate::response::into_call_tool_result(generic_with_image, &[]).unwrap();
        assert_eq!(
            generic_content
                .content
                .iter()
                .filter(|content| serde_json::to_value(content).unwrap()["type"] == "image")
                .count(),
            1
        );
        spy.progressive_calls.store(0, Ordering::SeqCst);
        let mut arguments = serde_json::to_value(bundle_request()).unwrap();
        arguments["response"] = json!({"detail":"expanded"});
        let dependencies = McpDependencies {
            browser: Arc::new(UnusedConnector),
            temporal_debug_bundles: Arc::clone(&spy) as Arc<dyn TemporalDebugBundles>,
            progressive_evidence: Arc::clone(&spy) as Arc<dyn ProgressiveEvidence>,
            temporal_context: spy as Arc<dyn TemporalContextQuery>,
            range_handles: Arc::new(UnusedRangeHandles),
            temporal_video: None,
            diagnostics: DiagnosticContext::default(),
        };
        let (bundle, resource, manifest_resource, mismatch) =
            invoke_bundle_and_read_resource(dependencies, arguments, &uri, &manifest_uri).await;

        assert_eq!(bundle["result"]["isError"], false);
        let structured = &bundle["result"]["structuredContent"];
        assert_eq!(structured["status"], "succeeded");
        assert!(
            structured["result"].get("requested_query").is_some(),
            "temporal: full retains the pre-existing bundle projection"
        );
        assert!(structured["result"]["effective"]["artifact_generators"].is_array());
        // Regression for issue #14 finding #7: the expanded bundle range is a
        // bounded presentation — exact counts, no complete frame-id array.
        assert!(structured["result"]["range"]["frame_count"].is_number());
        assert!(structured["result"]["range"].get("frame_ids").is_none());
        assert!(structured["result"]["range"]["first_frame_id"].is_string());
        assert!(
            structured["result"]["artifacts"]["range"]
                .get("frame_ids")
                .is_none()
        );
        assert_eq!(
            structured["result"]["artifacts"]["outcomes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let image_metadata = &structured["images"][0]["metadata"];
        assert_eq!(image_metadata["kind"], "artifact");
        assert_eq!(image_metadata["media_type"], "image/png");
        assert_eq!(image_metadata["encoded_byte_len"], bytes.len());
        assert_eq!(image_metadata["width"], 1);
        assert_eq!(image_metadata["height"], 1);
        let structured_resource = &structured["resources"][0];
        assert_eq!(structured_resource["uri"], uri);
        assert_eq!(structured_resource["mime_type"], "image/png");
        assert_eq!(structured_resource["encoded_byte_len"], bytes.len());
        let manifest_link = &structured["resources"][1];
        assert_eq!(manifest_link["uri"], manifest_uri);
        assert_eq!(manifest_link["mime_type"], "application/json");
        assert_eq!(manifest_link["encoded_byte_len"], expected_manifest.len());
        let compact = &structured["result"]["artifacts"]["outcomes"][0]["artifact"];
        assert!(compact.get("manifest").is_none());
        assert!(compact.get("source_frame_ids").is_none());
        assert_eq!(compact["manifest_uri"], manifest_uri);
        // Three narrowing populations, documented here because the arithmetic is not obvious:
        // the fixture's single source frame WAS analyzed, so nothing was omitted
        // (`omitted = source - analyzed = 1 - 1 = 0`). It is simply not rendered in the output,
        // which is `analyzed - selected = 1`. A projection reporting only source/selected/omitted
        // would read as "1 source, 0 selected, 0 omitted" and not reconcile.
        assert_eq!(compact["source_frame_count"], 1);
        assert_eq!(compact["analyzed_frame_count"], 1);
        assert_eq!(compact["selected_frame_count"], 0);
        assert_eq!(compact["omitted_frame_count"], 0);
        let output_hash = compact["output_hash"].as_str().unwrap();
        assert_eq!(output_hash, Sha256Digest::digest(&bytes).to_string());

        let content = bundle["result"]["content"].as_array().unwrap();
        let inline = content
            .iter()
            .find(|item| item["type"] == "image")
            .expect("successful artifact must be inline in the bundle");
        assert_eq!(inline["mimeType"], "image/png");
        assert_eq!(
            STANDARD.decode(inline["data"].as_str().unwrap()).unwrap(),
            bytes.as_ref()
        );
        let link = content
            .iter()
            .find(|item| item["type"] == "resource_link")
            .expect("bundle must publish a ResourceLink");
        assert_eq!(link["uri"], uri);
        assert_eq!(link["mimeType"], "image/png");
        assert_eq!(link["size"], bytes.len());

        assert_eq!(resource["result"]["contents"][0]["uri"], uri);
        assert_eq!(resource["result"]["contents"][0]["mimeType"], "image/png");
        assert_eq!(
            STANDARD
                .decode(resource["result"]["contents"][0]["blob"].as_str().unwrap())
                .unwrap(),
            bytes.as_ref()
        );
        assert_eq!(
            manifest_resource["result"]["contents"][0]["uri"],
            manifest_uri
        );
        assert_eq!(
            manifest_resource["result"]["contents"][0]["mimeType"],
            "application/json"
        );
        assert_eq!(
            manifest_resource["result"]["contents"][0]["text"],
            expected_manifest
        );
        assert_eq!(
            mismatch["error"]["message"],
            "resource handle identity mismatch"
        );
    }

    #[tokio::test]
    async fn temporal_resource_protocol_lists_templates_reads_strictly_and_closes_on_eof() {
        let service = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::new(vec![CapabilityId::TemporalVision]).unwrap(),
        )
        .unwrap();
        assert!(service.server().get_info().capabilities.resources.is_some());
        assert!(service.server().get_info().capabilities.tools.is_some());
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_task = tokio::spawn(async move {
            let running = service.server.serve(server_io).await.unwrap();
            running.waiting().await.unwrap()
        });
        let (read, mut write) = tokio::io::split(client_io);
        let mut read = BufReader::new(read);

        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{},
                    "clientInfo":{"name":"resource-test","version":"1"}
                }
            }),
        )
        .await;
        let initialized = read_json(&mut read).await;
        assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
        assert!(initialized["result"]["capabilities"]["tools"].is_object());
        assert!(initialized["result"]["capabilities"]["resources"].is_object());
        assert!(initialized["result"]["capabilities"]["tasks"].is_null());
        assert!(initialized["result"]["capabilities"]["resources"]["subscribe"].is_null());
        assert!(initialized["result"]["capabilities"]["resources"]["listChanged"].is_null());
        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;

        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":2,"method":"resources/list","params":{}}),
        )
        .await;
        let resources = read_json(&mut read).await;
        assert_eq!(resources["result"]["resources"], json!([]));

        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":3,"method":"resources/templates/list","params":{}}),
        )
        .await;
        let templates = read_json(&mut read).await;
        let templates = templates["result"]["resourceTemplates"].as_array().unwrap();
        assert_eq!(templates.len(), 3);
        assert_eq!(
            templates[0]["uriTemplate"],
            "krometrail://evidence/{session}/{target}/artifacts/{id}"
        );
        assert_eq!(templates[0]["mimeType"], "image/png");
        assert_eq!(
            templates[1]["uriTemplate"],
            "krometrail://evidence/{session}/{target}/artifact-manifests/{id}"
        );
        assert_eq!(templates[1]["mimeType"], "application/json");
        assert_eq!(
            templates[2]["uriTemplate"],
            "krometrail://evidence/{session}/{target}/frames/{id}"
        );
        assert!(templates[2].get("mimeType").is_none());

        send_json(
            &mut write,
            json!({
                "jsonrpc":"2.0","id":4,"method":"resources/read",
                "params":{"uri":"file:///tmp/not-an-evidence-resource"}
            }),
        )
        .await;
        let malformed = read_json(&mut read).await;
        assert_eq!(malformed["error"]["code"], -32602);

        send_json(
            &mut write,
            json!({"jsonrpc":"2.0","id":5,"method":"resources/subscribe","params":{"uri":"x"}}),
        )
        .await;
        let unsupported = read_json(&mut read).await;
        assert_eq!(unsupported["error"]["code"], -32601);

        drop(write);
        drop(read);
        assert!(matches!(server_task.await.unwrap(), QuitReason::Closed));
    }
    #[test]
    fn catalogue_schemas_compile_and_selector_contracts_match_validation() {
        let service = build_service(
            dependencies(Arc::new(UnusedConnector)),
            McpConfig::default(),
        )
        .unwrap();
        let tools = service.server.tools();
        for tool in &tools {
            let input = Value::Object((*tool.input_schema).clone());
            jsonschema::options()
                .with_draft(jsonschema::Draft::Draft202012)
                .build(&input)
                .unwrap_or_else(|e| panic!("{} input: {e}", tool.name));
            let output = Value::Object((**tool.output_schema.as_ref().unwrap()).clone());
            let validator = jsonschema::options()
                .with_draft(jsonschema::Draft::Draft202012)
                .build(&output)
                .unwrap();
            let mut error = crate::response::visible_error(
                &tool.name,
                KrometrailError::new(
                    ErrorCode::InvalidInput,
                    NonEmptyText::new("fixture invalid input").unwrap(),
                ),
            );
            attach_diagnostics(
                &mut error,
                "fixture-correlation",
                &DiagnosticContext::default(),
            );
            validator
                .validate(error.structured_content.as_ref().unwrap())
                .unwrap();
        }
        let tool = tools.iter().find(|t| t.name == "query_pin_state").unwrap();
        let schema = Value::Object((*tool.input_schema).clone());
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .unwrap();
        let range = serde_json::to_value(resolved_range()).unwrap();
        for (value, valid) in [
            (json!({"range": range}), true),
            (json!({"range_handle": range_handle_id().to_string()}), true),
            (
                json!({"range_handle": range_handle_id().to_string(), "response":{"detail":"full"}}),
                true,
            ),
            (
                json!({"range": range,"range_handle":range_handle_id().to_string()}),
                false,
            ),
            (json!({}), false),
            (json!({"range": range,"extra":1}), false),
            (json!({"range_handle":1}), false),
            (
                json!({"range_handle":range_handle_id().to_string(),"response":{"detail":"enormous"}}),
                false,
            ),
        ] {
            assert_eq!(validator.is_valid(&value), valid, "{value}");
        }
        for name in ["stop_browser", "list_managed_profiles"] {
            let tool = tools.iter().find(|t| t.name == name).unwrap();
            let validator =
                jsonschema::validator_for(&Value::Object((*tool.input_schema).clone())).unwrap();
            assert!(validator.is_valid(&json!({})));
            assert!(!validator.is_valid(&json!({"session":"wrong"})));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn service_shutdown_owns_cancelled_video_cleanup_beyond_response_waiter() {
        for (delay, budget, completes) in [(4, 8, true), (8, 4, false)] {
            let video = Arc::new(CleanupVideo {
                cleanup_delay: std::time::Duration::from_secs(delay),
                publication_started: Notify::new(),
                publication_cleanup_complete: Notify::new(),
                cleaned: AtomicBool::new(false),
            });
            let mut deps = dependencies(Arc::new(UnusedConnector));
            deps.temporal_video = Some(video.clone());
            let service = build_service(deps, qualified_video_config()).unwrap();
            let (client, server) = tokio::io::duplex(256 * 1024);
            let stop = tokio_util::sync::CancellationToken::new();
            let server_stop = stop.clone();
            let task = tokio::spawn(async move {
                service
                    .serve_transport(server, server_stop, std::time::Duration::from_secs(budget))
                    .await
            });
            let (read, mut write) = tokio::io::split(client);
            let mut read = BufReader::new(read);
            let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}});
            send_json(
                &mut write,
                json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":meta}}),
            )
            .await;
            let _ = read_json(&mut read).await;
            send_json(&mut write,json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"_meta":meta,"name":"generate_temporal_video","arguments":serde_json::to_value(crate::test_fixture::video_fixture().request).unwrap()}})).await;
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                video.publication_started.notified(),
            )
            .await
            .unwrap();
            stop.cancel();
            let began = tokio::time::Instant::now();
            let result = task.await.unwrap();
            if completes {
                assert!(result.is_ok(), "{result:?}");
                assert!(video.cleaned.load(Ordering::SeqCst));
                assert!(began.elapsed() >= std::time::Duration::from_secs(delay));
            } else {
                let error = result.unwrap_err();
                assert!(
                    error
                        .message
                        .as_str()
                        .contains("application cleanup is incomplete")
                );
                assert_eq!(error.retry, RetryAdvice::AfterRecovery);
                assert!(!video.cleaned.load(Ordering::SeqCst));
                assert!(began.elapsed() <= std::time::Duration::from_secs(budget));
            }
        }
    }
    #[tokio::test]
    async fn lifecycle_validation_precedes_dispatch_and_status_projection_is_shared() {
        let connector = LifecycleConnector::new();
        let responses = invoke_control_tools(
            connector.clone(),
            vec![
                ("start_browser", json!({"response":{"detail":"invalid"}})),
                ("list_managed_profiles", json!({"unsupported":true})),
                ("start_browser", json!({})),
                ("stop_browser", json!({"session":"wrong"})),
                ("browser_status", json!({})),
                ("browser_status", json!({"response":{"detail":"full"}})),
                ("stop_browser", json!({})),
                (
                    "attach_browser",
                    json!({"endpoint":"http://127.0.0.1:9222","response":{"detail":"full"}}),
                ),
                ("stop_browser", json!({})),
            ],
        )
        .await;
        for index in [0, 1, 3] {
            assert_eq!(
                responses[index]["result"]["structuredContent"]["error"]["code"],
                "invalid_input"
            );
        }
        assert_eq!(connector.profile_calls.load(Ordering::SeqCst), 0);
        assert_eq!(connector.connect_calls.load(Ordering::SeqCst), 2);
        for index in [2, 4, 5, 6, 7, 8] {
            assert_eq!(responses[index]["result"]["isError"], false);
        }
        assert_eq!(
            responses[2]["result"]["structuredContent"]["result"],
            responses[4]["result"]["structuredContent"]["result"]
        );
        assert!(
            responses[2]["result"]["structuredContent"]["result"]
                .get("compatibility")
                .is_none()
        );
        assert!(
            responses[5]["result"]["structuredContent"]["result"]
                .get("compatibility")
                .is_some()
        );
        assert!(
            responses[7]["result"]["structuredContent"]["result"]
                .get("compatibility")
                .is_some()
        );
    }
    #[tokio::test]
    async fn official_sdk_revalidates_successful_resource_after_backing_eviction() {
        use base64::Engine as _;
        use rmcp::{ClientLifecycleMode, ClientServiceExt as _};
        struct BackingArtifact {
            read: Mutex<Option<ArtifactRead>>,
            calls: AtomicUsize,
        }
        impl ProgressiveEvidence for BackingArtifact {
            fn execute(
                &self,
                request: ProgressiveEvidenceRequest,
                _: ProgressiveEvidenceContext,
            ) -> PortFuture<'_, Result<ProgressiveEvidenceResult>> {
                assert!(matches!(
                    request,
                    ProgressiveEvidenceRequest::RetrieveArtifact(_)
                ));
                self.calls.fetch_add(1, Ordering::SeqCst);
                let result = self
                    .read
                    .lock()
                    .unwrap()
                    .clone()
                    .map(|read| ProgressiveEvidenceResult::RetrieveArtifact(Box::new(read)))
                    .ok_or_else(|| {
                        KrometrailError::new(
                            ErrorCode::NotFound,
                            NonEmptyText::new("backing evidence was evicted").unwrap(),
                        )
                    });
                Box::pin(std::future::ready(result))
            }
        }
        let (fixture, uri, bytes) = successful_bundle_fixture();
        let backing = Arc::new(BackingArtifact {
            read: Mutex::new(Some(fixture.artifact_read.clone())),
            calls: AtomicUsize::new(0),
        });
        let mut deps = dependencies(Arc::new(UnusedConnector));
        deps.progressive_evidence = backing.clone();
        let service = build_service(deps, McpConfig::default()).unwrap();
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let task = tokio::spawn(async move {
            service
                .server
                .serve(server_io)
                .await
                .unwrap()
                .waiting()
                .await
                .unwrap()
        });
        let client = ()
            .serve_with_lifecycle(
                client_io,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
            )
            .await
            .unwrap();
        // Default SDK response cache stays enabled throughout.
        let first = client
            .read_resource(ReadResourceRequestParams::new(uri.clone()))
            .await
            .unwrap();
        assert_eq!(first.ttl_ms, Some(0));
        assert_eq!(first.cache_scope, Some(rmcp::model::CacheScope::Private));
        let serialized = serde_json::to_value(&first).unwrap();
        assert_eq!(
            serialized["contents"][0]["blob"],
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        );
        *backing.read.lock().unwrap() = None;
        assert!(
            client
                .read_resource(ReadResourceRequestParams::new(uri))
                .await
                .is_err()
        );
        assert_eq!(
            backing.calls.load(Ordering::SeqCst),
            2,
            "second read must reach current backing authority, not cached content"
        );
        client.cancel().await.unwrap();
        task.await.unwrap();
    }
}
