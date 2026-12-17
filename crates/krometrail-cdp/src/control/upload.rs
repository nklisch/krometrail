use std::{path::PathBuf, time::Duration};

use krometrail_core::{
    ClickRequest, DEFAULT_FILE_CHOOSER_TIMEOUT_MILLIS, ErrorCode, FileChooserMode, Modifiers,
    MouseButton, NonEmptyText, Result, RetryAdvice, UploadFilesRequest,
};
use serde_json::{Value, json};

use super::{
    BoundTarget,
    interaction::{ResolvedTarget, send_cdp, send_cdp_unmapped},
    navigation::OperationCancellation,
    operation_error, transport_error,
};
use crate::transport::{CdpTransport, CommandScope, NamedEvent};

pub(super) async fn upload_files(
    transport: &dyn CdpTransport,
    bound: &BoundTarget,
    request: &UploadFilesRequest,
    target: &ResolvedTarget,
    cancel: &OperationCancellation,
    generation: u64,
) -> Result<Option<FileChooserMode>> {
    // Always canonicalize and verify every local file BEFORE touching the page or clicking a
    // button, so missing or unreadable local paths fail cleanly without side effects.
    let canonical = canonicalize_upload_files(bound.target_id, request).await?;

    if !request.via_chooser {
        let node = target.node(bound.target_id)?;
        send_cdp(
            transport,
            bound,
            "DOM.setFileInputFiles",
            json!({"files": canonical, "backendNodeId": node.backend_node_id}),
            cancel,
            generation,
        )
        .await?;
        return Ok(None);
    }

    upload_via_file_chooser(
        transport, bound, request, target, canonical, cancel, generation,
    )
    .await
    .map(Some)
}

async fn upload_via_file_chooser(
    transport: &dyn CdpTransport,
    bound: &BoundTarget,
    request: &UploadFilesRequest,
    target: &ResolvedTarget,
    canonical: Vec<String>,
    cancel: &OperationCancellation,
    generation: u64,
) -> Result<FileChooserMode> {
    let scope = CommandScope::Session(bound.transport_session.clone());
    // Subscribe before enabling interception and before clicking so a fast chooser event cannot
    // race the listener.
    let mut chooser_events = cancel
        .race(
            generation,
            bound.target_id,
            transport.subscribe_named(&scope, "Page.fileChooserOpened"),
        )
        .await?
        .map_err(|error| {
            transport_error(
                error,
                ErrorCode::BrowserCompatibilityFailed,
                bound.target_id,
            )
        })?;

    send_cdp_unmapped(
        transport,
        bound,
        "Page.setInterceptFileChooserDialog",
        json!({"enabled": true}),
        cancel,
        generation,
    )
    .await?
    .map_err(|error| {
        transport_error(
            error,
            ErrorCode::BrowserCompatibilityFailed,
            bound.target_id,
        )
    })?;

    let outcome = async {
        let click_request = ClickRequest::new(
            request.target,
            request.locator.clone(),
            MouseButton::Left,
            Modifiers::default(),
            1,
            false,
        )?;
        let _ = super::pointer::click(
            transport,
            bound,
            &click_request,
            target,
            None,
            cancel,
            generation,
        )
        .await?;

        let timeout = Duration::from_millis(
            request
                .chooser_timeout_ms
                .unwrap_or(DEFAULT_FILE_CHOOSER_TIMEOUT_MILLIS),
        );
        let event = match tokio::time::timeout(
            timeout,
            cancel.race(generation, bound.target_id, chooser_events.next()),
        )
        .await
        {
            Ok(Ok(Ok(Some(NamedEvent { params, .. })))) => params,
            Ok(Ok(Ok(None))) => {
                return Err(operation_error(
                    ErrorCode::BrowserDisconnected,
                    bound.target_id,
                    "file chooser event stream ended before a chooser opened",
                ));
            }
            Ok(Ok(Err(error))) => {
                return Err(transport_error(
                    error,
                    ErrorCode::InteractionFailed,
                    bound.target_id,
                ));
            }
            Ok(Err(cancel_error)) => return Err(cancel_error),
            Err(_) => {
                return Err(operation_error(
                    ErrorCode::WaitTimedOut,
                    bound.target_id,
                    "clicking the target did not open a file chooser before the timeout",
                )
                .with_recovery(
                    NonEmptyText::new(
                        "verify the locator clicks the upload button or increase chooser_timeout_ms",
                    )
                    .expect("static chooser timeout recovery is non-empty"),
                ));
            }
        };

        let (mode, backend_node_id) = parse_file_chooser_opened(&event, bound.target_id)?;
        if mode == FileChooserMode::SelectSingle && canonical.len() > 1 {
            return Err(operation_error(
                ErrorCode::InvalidInput,
                bound.target_id,
                format!(
                    "file chooser only accepts a single file, but {} files were supplied",
                    canonical.len()
                ),
            )
            .with_retry(RetryAdvice::Never)
            .with_recovery(
                NonEmptyText::new("retry with exactly one file in files")
                    .expect("static single-file recovery is non-empty"),
            ));
        }

        send_cdp(
            transport,
            bound,
            "DOM.setFileInputFiles",
            json!({"files": canonical, "backendNodeId": backend_node_id}),
            cancel,
            generation,
        )
        .await?;
        Ok(mode)
    }
    .await;

    // Best-effort restore so file chooser interception never stays stuck on after success,
    // timeout, or error.
    let _ = transport
        .send_raw(
            &scope,
            "Page.setInterceptFileChooserDialog",
            json!({"enabled": false}),
        )
        .await;

    outcome
}

fn parse_file_chooser_opened(
    params: &Value,
    target_id: krometrail_core::TargetId,
) -> Result<(FileChooserMode, i64)> {
    let mode = match params.get("mode").and_then(Value::as_str) {
        Some("selectSingle") => FileChooserMode::SelectSingle,
        Some("selectMultiple") => FileChooserMode::SelectMultiple,
        _ => {
            return Err(operation_error(
                ErrorCode::BrowserCompatibilityFailed,
                target_id,
                "browser file chooser event carried an unsupported mode",
            ));
        }
    };
    let backend_node_id = params
        .get("backendNodeId")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            operation_error(
                ErrorCode::BrowserCompatibilityFailed,
                target_id,
                "browser file chooser event omitted backendNodeId",
            )
        })?;
    Ok((mode, backend_node_id))
}

async fn canonicalize_upload_files(
    target_id: krometrail_core::TargetId,
    request: &UploadFilesRequest,
) -> Result<Vec<String>> {
    let requested = request
        .files
        .iter()
        .map(|path| (PathBuf::from(path.as_str()), path.basename().to_owned()))
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        requested
            .into_iter()
            .map(|(path, basename)| {
                let canonical = std::fs::canonicalize(&path)
                    .map_err(|error| (error.kind(), basename.clone()))?;
                let metadata = std::fs::metadata(&canonical)
                    .map_err(|error| (error.kind(), basename.clone()))?;
                if !metadata.is_file() {
                    return Err((std::io::ErrorKind::InvalidInput, basename));
                }
                std::fs::File::open(&canonical).map_err(|error| (error.kind(), basename))?;
                canonical
                    .into_os_string()
                    .into_string()
                    .map_err(|_| (std::io::ErrorKind::InvalidData, "file".to_owned()))
            })
            .collect::<std::result::Result<Vec<_>, _>>()
    })
    .await
    .map_err(|_| upload_error(target_id, ErrorCode::InteractionFailed, "file", false))?
    .map_err(|(kind, basename)| {
        upload_error(
            target_id,
            if kind == std::io::ErrorKind::NotFound {
                ErrorCode::NotFound
            } else {
                ErrorCode::InteractionFailed
            },
            &basename,
            kind == std::io::ErrorKind::NotFound,
        )
    })
}

fn upload_error(
    target_id: krometrail_core::TargetId,
    code: ErrorCode,
    basename: &str,
    missing: bool,
) -> krometrail_core::KrometrailError {
    let label = if missing {
        "upload_path_missing"
    } else {
        "upload_path_unreadable"
    };
    let message = format!("{label}: local file {basename:?} is not available for upload");
    operation_error(code, target_id, message)
        .with_retry(RetryAdvice::Safe)
        .with_recovery(
            NonEmptyText::new("provide an existing readable local file and retry").unwrap(),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use krometrail_core::{
        CssPoint, ElementLocator, InteractionLocator, NonEmptyText, PageSelection, TargetId,
        TargetVisibility, ValidatedFilePath,
    };
    use tokio::sync::mpsc;

    use super::*;
    use crate::control::snapshot::ResolvedNode;
    use crate::transport::{TransportClose, TransportError, TransportEvents, TransportSessionId};

    struct ChannelEvents(mpsc::UnboundedReceiver<NamedEvent>);

    impl TransportEvents for ChannelEvents {
        fn next(
            &mut self,
        ) -> crate::transport::TransportFuture<
            '_,
            std::result::Result<Option<NamedEvent>, TransportError>,
        > {
            Box::pin(async move { Ok(self.0.recv().await) })
        }
    }

    struct ChooserTransport {
        calls: Mutex<Vec<(String, Value)>>,
        event_tx: Mutex<Option<mpsc::UnboundedSender<NamedEvent>>>,
        event_on_release: Option<Value>,
    }

    impl ChooserTransport {
        fn new(event_on_release: Option<Value>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                event_tx: Mutex::new(None),
                event_on_release,
            }
        }
    }

    impl CdpTransport for ChooserTransport {
        fn send_raw(
            &self,
            _scope: &CommandScope,
            method: &str,
            params: Value,
        ) -> crate::transport::TransportFuture<'_, std::result::Result<Value, TransportError>>
        {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            if method == "Input.dispatchMouseEvent"
                && params.get("type").and_then(Value::as_str) == Some("mouseReleased")
                && let Some(event_params) = self.event_on_release.clone()
                && let Some(tx) = self.event_tx.lock().unwrap().as_ref()
            {
                let _ = tx.send(NamedEvent {
                    method: "Page.fileChooserOpened".into(),
                    params: event_params,
                    received_at: Some(std::time::Instant::now()),
                });
            }
            Box::pin(std::future::ready(Ok(json!({}))))
        }

        fn subscribe_named(
            &self,
            _scope: &CommandScope,
            method: &str,
        ) -> crate::transport::TransportFuture<
            '_,
            std::result::Result<Box<dyn TransportEvents>, TransportError>,
        > {
            assert_eq!(method, "Page.fileChooserOpened");
            let (tx, rx) = mpsc::unbounded_channel();
            *self.event_tx.lock().unwrap() = Some(tx);
            Box::pin(std::future::ready(Ok(
                Box::new(ChannelEvents(rx)) as Box<dyn TransportEvents>
            )))
        }

        fn close_reason(&self) -> Option<TransportClose> {
            None
        }

        fn is_closed(&self) -> bool {
            false
        }
    }

    fn bound() -> BoundTarget {
        BoundTarget {
            target_id: TargetId::from_uuid(uuid::Uuid::from_u128(9)),
            browser_target_key: "target-1".into(),
            attachment_generation: 1,
            transport_session: TransportSessionId::new("session-1").unwrap(),
            visibility: TargetVisibility::Visible,
        }
    }

    fn button_target() -> ResolvedTarget {
        ResolvedTarget::Element {
            node: ResolvedNode {
                backend_node_id: 101,
                document_quad: Some([0.0, 0.0, 20.0, 0.0, 20.0, 20.0, 0.0, 20.0]),
                facts: krometrail_core::NodeStateFacts::default(),
                expectation_role: None,
                temporal_input: None,
            },
            viewport_point: Some(CssPoint::new(10.0, 10.0).unwrap()),
        }
    }

    #[tokio::test]
    async fn via_chooser_intercepts_clicks_attaches_by_backend_node_id_and_restores_interception() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("concept.png");
        std::fs::write(&file, b"png-bytes").unwrap();
        let canonical = std::fs::canonicalize(&file).unwrap();

        let transport = Arc::new(ChooserTransport::new(Some(json!({
            "frameId": "frame-1",
            "mode": "selectSingle",
            "backendNodeId": 777
        }))));
        let request = UploadFilesRequest::new(
            PageSelection::Selected,
            InteractionLocator::Element(ElementLocator::CssSelector(
                NonEmptyText::new("#upload-btn").unwrap(),
            )),
            vec![ValidatedFilePath::new(file.to_str().unwrap()).unwrap()],
        )
        .unwrap()
        .with_via_chooser(Some(2_000))
        .unwrap();

        let mode = upload_files(
            transport.as_ref(),
            &bound(),
            &request,
            &button_target(),
            &OperationCancellation::default(),
            0,
        )
        .await
        .unwrap();
        assert_eq!(mode, Some(FileChooserMode::SelectSingle));

        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls[0].0, "Page.setInterceptFileChooserDialog");
        assert_eq!(calls[0].1, json!({"enabled": true}));
        assert!(calls.iter().any(|(m, p)| m == "DOM.setFileInputFiles"
            && p == &json!({"files": [canonical.to_str().unwrap()], "backendNodeId": 777})));
        let last = calls.last().unwrap();
        assert_eq!(last.0, "Page.setInterceptFileChooserDialog");
        assert_eq!(last.1, json!({"enabled": false}));
    }

    #[tokio::test]
    async fn via_chooser_rejects_multiple_files_for_select_single_and_disables_interception() {
        let temp = tempfile::tempdir().unwrap();
        let f1 = temp.path().join("a.png");
        let f2 = temp.path().join("b.png");
        std::fs::write(&f1, b"a").unwrap();
        std::fs::write(&f2, b"b").unwrap();

        let transport = ChooserTransport::new(Some(json!({
            "frameId": "frame-1",
            "mode": "selectSingle",
            "backendNodeId": 778
        })));
        let request = UploadFilesRequest::new(
            PageSelection::Selected,
            InteractionLocator::Element(ElementLocator::CssSelector(
                NonEmptyText::new("#upload-btn").unwrap(),
            )),
            vec![
                ValidatedFilePath::new(f1.to_str().unwrap()).unwrap(),
                ValidatedFilePath::new(f2.to_str().unwrap()).unwrap(),
            ],
        )
        .unwrap()
        .with_via_chooser(Some(2_000))
        .unwrap();

        let err = upload_files(
            &transport,
            &bound(),
            &request,
            &button_target(),
            &OperationCancellation::default(),
            0,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput);
        let calls = transport.calls.lock().unwrap();
        assert!(!calls.iter().any(|(m, _)| m == "DOM.setFileInputFiles"));
        assert_eq!(
            calls.last().unwrap(),
            &(
                "Page.setInterceptFileChooserDialog".to_owned(),
                json!({"enabled": false})
            )
        );
    }

    #[tokio::test]
    async fn via_chooser_times_out_cleanly_and_disables_interception() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a.png");
        std::fs::write(&file, b"a").unwrap();

        let transport = ChooserTransport::new(None);
        let request = UploadFilesRequest::new(
            PageSelection::Selected,
            InteractionLocator::Element(ElementLocator::CssSelector(
                NonEmptyText::new("#noop-btn").unwrap(),
            )),
            vec![ValidatedFilePath::new(file.to_str().unwrap()).unwrap()],
        )
        .unwrap()
        .with_via_chooser(Some(50))
        .unwrap();

        let err = upload_files(
            &transport,
            &bound(),
            &request,
            &button_target(),
            &OperationCancellation::default(),
            0,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::WaitTimedOut);
        assert_eq!(
            transport.calls.lock().unwrap().last().unwrap(),
            &(
                "Page.setInterceptFileChooserDialog".to_owned(),
                json!({"enabled": false})
            )
        );
    }
}
