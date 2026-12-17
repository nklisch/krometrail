#![cfg(feature = "cdpkit-transport")]

mod support;

use std::{fs, sync::Arc, time::Duration};

use krometrail_cdp::{
    CdpTransport, CdpTransportFactory, CommandScope, LauncherConfig, ProductionBrowserConnector,
    SystemChromeLauncher,
};
use krometrail_core::{BrowserConnectRequest, BrowserConnector, LaunchBrowser, ManagedProfile};

#[tokio::test]
async fn opt_in_managed_session_stops_without_retaining_temporary_profile() {
    if !support::chrome::real_browser_tests_enabled() {
        eprintln!("skipping real Chrome test; set KROMETRAIL_REAL_CHROME_TESTS=1");
        return;
    }
    let _browser_lock = support::chrome::real_browser_lock().await;
    let root_guard = support::chrome::temporary_profile_root("managed");
    let root = root_guard.path().to_path_buf();
    let launcher_config = LauncherConfig {
        profile_root: root.clone(),
        startup_timeout: Duration::from_secs(45),
        shutdown_timeout: Duration::from_secs(3),
    };
    let connector = ProductionBrowserConnector::new(
        Arc::new(SystemChromeLauncher::new(launcher_config)),
        Arc::new(
            krometrail_cdp::transport::CdpkitTransportFactory::new()
                .with_command_timeout(Duration::from_secs(3)),
        ),
    );
    let request = LaunchBrowser {
        executable: None,
        profile: ManagedProfile::Temporary,
        initial_url: Some(support::chrome::fixture_url()),
        every_nth_frame: krometrail_core::EveryNthFrame::default(),
        display: Default::default(),
        focus: krometrail_core::BrowserFocusPolicy::default(),
    };
    let session = connector
        .connect(BrowserConnectRequest::Launch(request))
        .await
        .expect("opt-in Chrome should launch and pass compatibility");
    assert_eq!(
        session.status().await.unwrap().ownership,
        krometrail_core::BrowserOwnership::Managed
    );
    let outcome = session.stop().await.expect("managed stop");
    assert_eq!(
        outcome.closure(),
        krometrail_core::BrowserClosure::ManagedBrowserClosed
    );
    assert_eq!(outcome.quality(), krometrail_core::ShutdownQuality::Clean);
    let references = support::chrome::process_references(&root);
    assert!(
        references.is_empty(),
        "managed Chrome still references unique profile root before cleanup: {references:?}"
    );
    assert!(!root.join("tmp").exists() || fs::read_dir(root.join("tmp")).unwrap().next().is_none());
    // Release the session before the root guard so the assertion below observes a browser that
    // has already let go of the profile. Relying on declaration order would silently invert if
    // the bindings were ever reordered.
    drop(session);
    drop(root_guard);
    assert!(
        !root.exists(),
        "unique profile root survived the test that owns it"
    );
}

#[tokio::test]
async fn opt_in_managed_launch_attach_targets_and_external_survival() {
    if !support::chrome::real_browser_tests_enabled() {
        eprintln!("skipping real Chrome test; set KROMETRAIL_REAL_CHROME_TESTS=1");
        return;
    }
    let _browser_lock = support::chrome::real_browser_lock().await;
    let root_guard = support::chrome::temporary_profile_root("targets");
    let root = root_guard.path().to_path_buf();
    let launcher = SystemChromeLauncher::new(LauncherConfig {
        profile_root: root.clone(),
        startup_timeout: Duration::from_secs(45),
        shutdown_timeout: Duration::from_secs(3),
    });
    let request = LaunchBrowser {
        executable: None,
        profile: ManagedProfile::Temporary,
        initial_url: Some(support::chrome::fixture_url()),
        every_nth_frame: krometrail_core::EveryNthFrame::default(),
        display: Default::default(),
        focus: krometrail_core::BrowserFocusPolicy::default(),
    };
    let mut launched = launcher
        .launch_owned(&request)
        .await
        .expect("Chrome should launch for target supervision");
    let factory = krometrail_cdp::transport::CdpkitTransportFactory::new()
        .with_command_timeout(Duration::from_secs(3));
    let raw = factory
        .connect(launched.endpoint.browser_websocket_url().as_str())
        .await
        .expect("raw browser connection");
    let target_keys = [
        create_target(raw.as_ref()).await,
        create_target(raw.as_ref()).await,
    ];
    wait_for_page_targets(raw.as_ref(), 3).await;
    let connector = ProductionBrowserConnector::new(Arc::new(launcher), Arc::new(factory));
    let session = connector
        .connect(BrowserConnectRequest::Attach(
            krometrail_core::AttachBrowser::new(launched.endpoint.browser_websocket_url().as_str())
                .unwrap(),
        ))
        .await
        .expect("attached supervision session");
    let pages = session.status().await.unwrap().pages;
    assert!(pages.len() >= 3, "expected initial plus two page targets");
    assert!(target_keys.iter().all(|key| {
        pages
            .iter()
            .any(|page| page.target.target.browser_target_key() == key)
    }));

    let mut events = session.subscribe().await.unwrap();
    let created_key = create_target(raw.as_ref()).await;
    let mut observed = false;
    for _ in 0..40 {
        if session
            .status()
            .await
            .unwrap()
            .pages
            .iter()
            .any(|page| page.target.target.browser_target_key() == created_key)
        {
            observed = true;
            break;
        }
        let _ = tokio::time::timeout(Duration::from_millis(25), events.next()).await;
    }
    assert!(observed, "target creation was not reconciled");
    let outcome = session.stop().await.unwrap();
    assert_eq!(outcome.closure(), krometrail_core::BrowserClosure::Detached);
    assert_eq!(outcome.quality(), krometrail_core::ShutdownQuality::Clean);
    raw.send_raw(
        &CommandScope::Browser,
        "Browser.getVersion",
        serde_json::json!({}),
    )
    .await
    .expect("attached stop must leave external browser alive");
    drop(raw);
    launched.shutdown().await.expect("owned browser shutdown");
    drop(launched);
    let references = support::chrome::process_references(&root);
    assert!(
        references.is_empty(),
        "managed Chrome still references unique profile root before cleanup: {references:?}"
    );
    assert!(!root.join("tmp").exists() || root.join("tmp").read_dir().unwrap().next().is_none());
    // `launched` is already released above; drop the guard explicitly so the root's removal is
    // asserted rather than left to end-of-scope ordering.
    drop(session);
    drop(root_guard);
    assert!(
        !root.exists(),
        "unique profile root survived the test that owns it"
    );
}

async fn wait_for_page_targets(transport: &dyn CdpTransport, minimum: usize) {
    for _ in 0..40 {
        let count = transport
            .send_raw(
                &CommandScope::Browser,
                "Target.getTargets",
                serde_json::json!({}),
            )
            .await
            .expect("target snapshot")
            .get("targetInfos")
            .and_then(serde_json::Value::as_array)
            .map(|targets| {
                targets
                    .iter()
                    .filter(|target| {
                        target.get("type").and_then(serde_json::Value::as_str) == Some("page")
                            && target
                                .get("url")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|url| !url.is_empty())
                    })
                    .count()
            })
            .unwrap_or_default();
        if count >= minimum {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("page targets did not become ready");
}

async fn create_target(transport: &dyn CdpTransport) -> String {
    transport
        .send_raw(
            &CommandScope::Browser,
            "Target.createTarget",
            serde_json::json!({"url": support::chrome::fixture_url()}),
        )
        .await
        .expect("create target")
        .get("targetId")
        .and_then(serde_json::Value::as_str)
        .expect("target id")
        .to_owned()
}

#[tokio::test]
async fn opt_in_electron_renderer_endpoint_uses_capability_probe() {
    let Some(endpoint) = std::env::var("KROMETRAIL_ELECTRON_ENDPOINT").ok() else {
        eprintln!("skipping Electron test; set KROMETRAIL_ELECTRON_ENDPOINT");
        return;
    };
    let _browser_lock = support::chrome::real_browser_lock().await;
    let connector = ProductionBrowserConnector::default();
    let session = connector
        .connect(BrowserConnectRequest::Attach(
            krometrail_core::AttachBrowser::new(endpoint).unwrap(),
        ))
        .await
        .expect("explicit Electron renderer endpoint should be compatible");
    let status = session.status().await.unwrap();
    assert_eq!(
        status.compatibility.version.product,
        krometrail_core::BrowserProduct::ElectronRenderer
    );
    assert_eq!(
        status.ownership,
        krometrail_core::BrowserOwnership::Attached
    );
    assert_eq!(status.profile, krometrail_core::ProfileRef::External);
    assert!(status.selected_target_id.is_some());
    let outcome = session.stop().await.unwrap();
    assert_eq!(outcome.closure(), krometrail_core::BrowserClosure::Detached);
    assert_eq!(outcome.quality(), krometrail_core::ShutdownQuality::Clean);
}

#[tokio::test]
async fn opt_in_attach_stop_does_not_close_external_browser() {
    let Some(endpoint) = std::env::var("KROMETRAIL_REAL_ATTACH_ENDPOINT").ok() else {
        eprintln!("skipping attach test; set KROMETRAIL_REAL_ATTACH_ENDPOINT");
        return;
    };
    let _browser_lock = support::chrome::real_browser_lock().await;
    let connector = ProductionBrowserConnector::default();
    let session = connector
        .connect(BrowserConnectRequest::Attach(
            krometrail_core::AttachBrowser::new(endpoint).unwrap(),
        ))
        .await
        .expect("explicit external endpoint should be compatible");
    let outcome = session.stop().await.unwrap();
    assert_eq!(outcome.closure(), krometrail_core::BrowserClosure::Detached);
    assert_eq!(outcome.quality(), krometrail_core::ShutdownQuality::Clean);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn opt_in_ncu_receipt_owns_a_private_profile_until_shutdown() {
    if std::env::var("KROMETRAIL_REAL_NCU_TESTS").as_deref() != Ok("1") {
        return;
    }
    let _browser_lock = support::chrome::real_browser_lock().await;
    let root = support::chrome::temporary_profile_root("ncu");
    let launcher = SystemChromeLauncher::new(LauncherConfig::new(root.path()));
    let request = LaunchBrowser {
        display: krometrail_core::BrowserDisplay::Ncu,
        ..LaunchBrowser::new(ManagedProfile::Temporary)
    };
    let mut launched = launcher.launch_owned(&request).await.unwrap();
    assert_eq!(
        launched.effective_display,
        krometrail_core::BrowserDisplay::Ncu
    );
    let profile = launched.profile.path().to_owned();
    assert!(profile.ends_with("chromium"));
    assert!(profile.join("DevToolsActivePort").is_file());
    assert_eq!(
        launched.profile_kind(),
        krometrail_cdp::launcher::ProfileLeaseKind::Temporary
    );
    launched.shutdown().await.unwrap();
    assert!(
        !profile.exists(),
        "NCU did not clean up its private Chromium profile"
    );
}

#[tokio::test]
async fn opt_in_read_dom_excludes_account_uuid_and_supports_blob_and_click() {
    if !support::chrome::real_browser_tests_enabled() {
        eprintln!("skipping real Chrome test; set KROMETRAIL_REAL_CHROME_TESTS=1");
        return;
    }
    let _browser_lock = support::chrome::real_browser_lock().await;
    let account_uuid = "aaaaaaaa-1111-4222-8333-bbbbbbbbbbbb";
    let task_uuid = "0194b8c2-1234-7abc-8def-0123456789ab";
    let other_a = "11111111-1111-4111-8111-111111111111";
    let other_b = "22222222-2222-4222-8222-222222222222";
    let sole_uuid = "33333333-3333-4333-8333-333333333333";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let html = format!(
        "<!doctype html><html><body>\
        <div class=\"card\" data-testid=\"meshy\">\
          <img alt=\"Meshy\" src=\"/{account_uuid}/tasks/{task_uuid}/output/preview.png?Signature=TOPSECRET\" />\
          <button onclick=\"this.textContent='CLICKED'\">Action</button>\
        </div>\
        <div class=\"card\" data-testid=\"multi\">\
          <img alt=\"Multi\" src=\"/{other_a}/{other_b}/thumb.png?sig=x\" />\
        </div>\
        <div class=\"card\" data-testid=\"sole\">\
          <img alt=\"Sole\" src=\"/assets/{sole_uuid}/render.png?sig=y\" />\
        </div>\
        <div class=\"card\" data-testid=\"blob-card\">\
          <img id=\"blobimg\" alt=\"Blob\" />\
        </div>\
        <script>\
          const b = new Blob([new Uint8Array([137,80,78,71])], {{type:'image/png'}});\
          document.getElementById('blobimg').src = URL.createObjectURL(b);\
        </script>\
        </body></html>"
    );
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let html = html.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                if first.contains(".png") {
                    let png: &[u8] = &[
                        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
                        0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
                        0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00,
                        0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
                        0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
                        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
                    ];
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(png).await;
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        html.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(html.as_bytes()).await;
                }
            });
        }
    });

    let root = support::chrome::temporary_profile_root("read-dom-privacy");
    let profile_name = krometrail_core::ProfileIdentity::new("agents-test").unwrap();
    krometrail_cdp::set_reusable_profile_policy(
        root.path(),
        &profile_name,
        "krometrail-cli",
        krometrail_cdp::ProfilePolicy {
            protect_session: true,
        },
    )
    .unwrap();
    struct NoopInteractionSink;
    impl krometrail_core::InteractionEvidenceSink for NoopInteractionSink {
        fn append_operation_evidence(
            &self,
            _anchor: krometrail_core::InteractionAnchor,
            _record: Option<krometrail_core::InteractionRecord>,
            _persisted_at: krometrail_core::ObservedTime,
            _navigation_id: Option<krometrail_core::NavigationId>,
        ) -> krometrail_core::PortFuture<'_, krometrail_core::Result<()>> {
            Box::pin(std::future::ready(Ok(())))
        }
    }
    let connector = ProductionBrowserConnector::new(
        Arc::new(SystemChromeLauncher::new(LauncherConfig::new(root.path()))),
        Arc::new(
            krometrail_cdp::transport::CdpkitTransportFactory::new()
                .with_command_timeout(Duration::from_secs(3)),
        ),
    )
    .with_interaction_evidence(Arc::new(NoopInteractionSink));
    let mut request = LaunchBrowser::new(ManagedProfile::Reusable { name: profile_name });
    request.initial_url = Some(format!("http://127.0.0.1:{port}/"));
    let session = connector
        .connect(BrowserConnectRequest::Launch(request))
        .await
        .expect("protected reusable profile should launch");

    let target_id = session.status().await.unwrap().pages[0].target.target.id();
    let eval_err = session
        .execute(
            krometrail_core::BrowserOperationRequest::EvaluatePage(
                krometrail_core::ReadOnlyEvaluationRequest::new(
                    target_id,
                    "document.cookie",
                    false,
                )
                .unwrap(),
            ),
            krometrail_core::BrowserOperationContext::default(),
        )
        .await
        .expect_err("protected profile must refuse evaluate_page");
    assert_eq!(eval_err.code, krometrail_core::ErrorCode::EvaluationFailed);

    let krometrail_core::BrowserOperationResult::ReadDom(result) = session
        .execute(
            krometrail_core::BrowserOperationRequest::ReadDom(
                krometrail_core::ReadDomRequest::new(
                    krometrail_core::PageSelection::Selected,
                    ".card",
                    10,
                    6,
                )
                .unwrap(),
            ),
            krometrail_core::BrowserOperationContext::default(),
        )
        .await
        .expect("read_dom must succeed on protected profile")
    else {
        panic!("expected ReadDom result");
    };

    let serialized = serde_json::to_string(&*result).unwrap();
    assert!(
        !serialized.contains(account_uuid),
        "account UUID must never appear in read_dom output: {serialized}"
    );
    assert!(!serialized.contains("TOPSECRET"));
    assert!(!serialized.contains(other_a));
    assert!(!serialized.contains(other_b));

    let meshy = result
        .elements
        .iter()
        .find(|el| el.attributes.get("data-testid").map(String::as_str) == Some("meshy"))
        .unwrap();
    let meshy_img = meshy.children.iter().find(|c| c.tag == "img").unwrap();
    assert_eq!(meshy_img.image_filename.as_deref(), Some("preview.png"));
    assert_eq!(meshy_img.image_task_id.as_deref(), Some(task_uuid));

    let multi = result
        .elements
        .iter()
        .find(|el| el.attributes.get("data-testid").map(String::as_str) == Some("multi"))
        .unwrap();
    assert_eq!(
        multi.children[0].image_filename.as_deref(),
        Some("thumb.png")
    );
    assert!(multi.children[0].image_task_id.is_none());

    let sole = result
        .elements
        .iter()
        .find(|el| el.attributes.get("data-testid").map(String::as_str) == Some("sole"))
        .unwrap();
    assert_eq!(
        sole.children[0].image_filename.as_deref(),
        Some("render.png")
    );
    assert_eq!(sole.children[0].image_task_id.as_deref(), Some(sole_uuid));

    let blob_card = result
        .elements
        .iter()
        .find(|el| el.attributes.get("data-testid").map(String::as_str) == Some("blob-card"))
        .unwrap();
    assert!(blob_card.children[0].image_task_id.is_none());
    let blob_filename = blob_card.children[0]
        .image_filename
        .as_deref()
        .expect("blob: URL should expose its opaque UUID");
    assert!(uuid::Uuid::parse_str(blob_filename).is_ok());

    let button = meshy.children.iter().find(|c| c.tag == "button").unwrap();
    let click_req: krometrail_core::ClickRequest = serde_json::from_value(serde_json::json!({
        "locator": { "kind": "element", "value": { "kind": "css_selector", "value": button.selector } }
    }))
    .unwrap();
    session
        .execute(
            krometrail_core::BrowserOperationRequest::Click(click_req),
            krometrail_core::BrowserOperationContext::default(),
        )
        .await
        .expect("clicking read_dom positional selector should succeed");

    let krometrail_core::BrowserOperationResult::ReadDom(after) = session
        .execute(
            krometrail_core::BrowserOperationRequest::ReadDom(
                krometrail_core::ReadDomRequest::new(
                    krometrail_core::PageSelection::Selected,
                    button.selector.clone(),
                    1,
                    0,
                )
                .unwrap(),
            ),
            krometrail_core::BrowserOperationContext::default(),
        )
        .await
        .unwrap()
    else {
        panic!("expected ReadDom result");
    };
    assert_eq!(after.elements[0].text, "CLICKED");

    session.stop().await.unwrap();
    server.abort();
}
