use krometrail_core::{
    CssSize, DeviceScaleFactor, EffectiveViewport, ErrorCode, PixelDimensions, Result,
    ViewportMetrics,
};
use serde_json::{Value, json};

use super::{BoundTarget, operation_error, transport_error};
use crate::capture::CaptureGeometry;
use crate::transport::{CdpTransport, CommandScope};

pub(crate) async fn apply_viewport(
    transport: &dyn CdpTransport,
    bound: &BoundTarget,
    viewport: Option<ViewportMetrics>,
) -> Result<()> {
    let scope = CommandScope::Session(bound.transport_session.clone());
    match viewport {
        Some(metrics) => {
            transport
                .send_raw(
                    &scope,
                    "Emulation.setDeviceMetricsOverride",
                    json!({
                        "width": metrics.width(),
                        "height": metrics.height(),
                        "deviceScaleFactor": metrics.device_scale_factor().get(),
                        "mobile": metrics.mobile(),
                        "screenWidth": metrics.width(),
                        "screenHeight": metrics.height(),
                    }),
                )
                .await
                .map_err(|error| {
                    transport_error(error, ErrorCode::TargetFailed, bound.target_id)
                })?;
            transport
                .send_raw(
                    &scope,
                    "Emulation.setTouchEmulationEnabled",
                    touch_emulation_params(metrics.touch()),
                )
                .await
                .map_err(|error| {
                    transport_error(error, ErrorCode::TargetFailed, bound.target_id)
                })?;
            if metrics.mobile() {
                transport
                    .send_raw(
                        &scope,
                        "Emulation.setPageScaleFactor",
                        json!({"pageScaleFactor": 1}),
                    )
                    .await
                    .map_err(|error| {
                        transport_error(error, ErrorCode::TargetFailed, bound.target_id)
                    })?;
            }
        }
        None => {
            transport
                .send_raw(
                    &scope,
                    "Emulation.setTouchEmulationEnabled",
                    touch_emulation_params(false),
                )
                .await
                .map_err(|error| {
                    transport_error(error, ErrorCode::TargetFailed, bound.target_id)
                })?;
            transport
                .send_raw(&scope, "Emulation.clearDeviceMetricsOverride", json!({}))
                .await
                .map_err(|error| {
                    transport_error(error, ErrorCode::TargetFailed, bound.target_id)
                })?;
            transport
                .send_raw(&scope, "Emulation.resetPageScaleFactor", json!({}))
                .await
                .map_err(|error| {
                    transport_error(error, ErrorCode::TargetFailed, bound.target_id)
                })?;
        }
    }
    Ok(())
}

pub(crate) fn touch_emulation_params(enabled: bool) -> Value {
    if enabled {
        json!({"enabled": true, "maxTouchPoints": 1})
    } else {
        // CDP validates maxTouchPoints as 1..=16 even when emulation is disabled.
        json!({"enabled": false})
    }
}

// A disabled emulation restores the device. Sample it before enabling
// touch, never infer it from an already-emulated viewport.
pub(crate) async fn read_native_touch_points(
    transport: &dyn CdpTransport,
    bound: &BoundTarget,
) -> Option<u64> {
    let result = transport.send_raw(
        &CommandScope::Session(bound.transport_session.clone()),
        "Runtime.evaluate",
        json!({"expression":"navigator.maxTouchPoints", "returnByValue":true, "throwOnSideEffect":true, "silent":true}),
    ).await.ok()?;
    result
        .pointer("/result/value")
        .or_else(|| result.pointer("/result/result/value"))
        .and_then(Value::as_u64)
}

pub(crate) async fn observe_effective_viewport(
    transport: &dyn CdpTransport,
    bound: &BoundTarget,
    declared: Option<ViewportMetrics>,
) -> Result<EffectiveViewport> {
    observe_viewport_after_override(transport, bound, declared, None).await
}

pub(crate) async fn observe_viewport_after_override(
    transport: &dyn CdpTransport,
    bound: &BoundTarget,
    declared: Option<ViewportMetrics>,
    native_touch_points: Option<u64>,
) -> Result<EffectiveViewport> {
    let scope = CommandScope::Session(bound.transport_session.clone());
    let layout = transport
        .send_raw(&scope, "Page.getLayoutMetrics", json!({}))
        .await
        .map_err(|error| {
            transport_error(error, ErrorCode::PageObservationFailed, bound.target_id)
        })?;
    let runtime = transport
        .send_raw(
            &scope,
            "Runtime.evaluate",
            json!({
                "expression": "({layoutWidth:window.innerWidth,layoutHeight:window.innerHeight,scale:devicePixelRatio,touchPoints:navigator.maxTouchPoints,viewportMetaPresent:document.querySelector('meta[name=\"viewport\"]')!==null})",
                "returnByValue": true,
                "throwOnSideEffect": true,
                "silent": true,
            }),
        )
        .await
        .map_err(|error| {
            transport_error(error, ErrorCode::PageObservationFailed, bound.target_id)
        })?;
    let effective = decode_effective_viewport(&layout, &runtime, declared, bound.target_id)?;
    if !declared.is_some_and(ViewportMetrics::touch)
        && let Some(expected) = native_touch_points
    {
        let observed = runtime
            .pointer("/result/value/touchPoints")
            .or_else(|| runtime.pointer("/result/result/value/touchPoints"))
            .and_then(Value::as_u64)
            .ok_or_else(|| malformed(bound.target_id))?;
        validate_touch_restored(expected, observed, bound.target_id)?;
    }
    Ok(effective)
}

fn validate_touch_restored(
    expected: u64,
    observed: u64,
    target_id: krometrail_core::TargetId,
) -> Result<()> {
    if observed != expected {
        return Err(operation_error(
            ErrorCode::TargetFailed,
            target_id,
            "browser did not restore the native touch capability after emulation",
        ));
    }
    Ok(())
}

pub(crate) fn capture_geometry(effective: EffectiveViewport) -> Result<CaptureGeometry> {
    let css_size = if effective.override_active && !effective.mobile {
        // Desktop emulation controls the layout viewport. The visual viewport can be narrower
        // when Chrome reserves scrollbar space, so preserving it here would make the recorded
        // geometry contradict the acknowledged override.
        effective.layout_css_size
    } else {
        effective.css_size
    };
    Ok(CaptureGeometry {
        viewport: PixelDimensions::new(
            integral_css_dimension(css_size.width)?,
            integral_css_dimension(css_size.height)?,
        )?,
        device_scale_factor: effective.device_scale_factor,
    })
}

fn integral_css_dimension(value: f64) -> Result<u32> {
    let rounded = value.round();
    if !rounded.is_finite()
        || rounded < 1.0
        || rounded > f64::from(u32::MAX)
        || (value - rounded).abs() > 0.5
    {
        return Err(krometrail_core::KrometrailError::new(
            ErrorCode::PageObservationFailed,
            krometrail_core::NonEmptyText::new(
                "browser returned unusable effective viewport geometry",
            )
            .expect("static viewport error is non-empty"),
        ));
    }
    Ok(rounded as u32)
}

fn decode_effective_viewport(
    layout: &Value,
    runtime: &Value,
    declared: Option<ViewportMetrics>,
    target_id: krometrail_core::TargetId,
) -> Result<EffectiveViewport> {
    let value = runtime
        .pointer("/result/result/value")
        .or_else(|| runtime.pointer("/result/value"))
        .or_else(|| runtime.get("value"))
        .ok_or_else(|| malformed(target_id))?;
    let layout = layout.get("result").unwrap_or(layout);
    let layout_width = positive_number(value, "layoutWidth").ok_or_else(|| malformed(target_id))?;
    let layout_height =
        positive_number(value, "layoutHeight").ok_or_else(|| malformed(target_id))?;
    let visual_viewport = layout.get("cssVisualViewport");
    let width = visual_viewport.and_then(|value| positive_number(value, "clientWidth"));
    let height = visual_viewport.and_then(|value| positive_number(value, "clientHeight"));
    let metrics_fallback = width.is_none() || height.is_none();
    let scale = number(value, "scale")?;
    let touch_points = value
        .get("touchPoints")
        .and_then(Value::as_u64)
        .ok_or_else(|| malformed(target_id))?;
    let viewport_meta_present = value
        .get("viewportMetaPresent")
        .and_then(Value::as_bool)
        .ok_or_else(|| malformed(target_id))?;
    let effective = EffectiveViewport {
        css_size: CssSize::new(
            width.unwrap_or(layout_width),
            height.unwrap_or(layout_height),
        )?,
        layout_css_size: CssSize::new(layout_width, layout_height)?,
        device_scale_factor: DeviceScaleFactor::new(scale)?,
        mobile: declared.is_some_and(ViewportMetrics::mobile),
        touch: touch_points > 0,
        override_active: declared.is_some(),
        viewport_meta_present,
        metrics_fallback,
    };
    if let Some(expected) = declared {
        let mismatch = viewport_mismatch(expected, &effective);
        if mismatch.any() {
            tracing::warn!(
                event = "viewport.ack.failed",
                target_id = %target_id,
                mobile = expected.mobile(),
                expected_width = expected.width(),
                expected_height = expected.height(),
                observed_layout_width = effective.layout_css_size.width,
                observed_layout_height = effective.layout_css_size.height,
                observed_visual_width = effective.css_size.width,
                observed_visual_height = effective.css_size.height,
                expected_device_scale_factor = expected.device_scale_factor().get(),
                observed_device_scale_factor = effective.device_scale_factor.get(),
                expected_touch = expected.touch(),
                observed_touch = effective.touch,
                width_mismatch = mismatch.width,
                height_mismatch = mismatch.height,
                device_scale_factor_mismatch = mismatch.device_scale_factor,
                touch_mismatch = mismatch.touch,
                "viewport.ack.failed"
            );
            return Err(operation_error(
                ErrorCode::TargetFailed,
                target_id,
                "browser did not apply the requested viewport metrics",
            ));
        }
    }
    Ok(effective)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ViewportMismatch {
    width: bool,
    height: bool,
    device_scale_factor: bool,
    touch: bool,
}

impl ViewportMismatch {
    fn any(self) -> bool {
        self.width || self.height || self.device_scale_factor || self.touch
    }
}

fn viewport_mismatch(expected: ViewportMetrics, effective: &EffectiveViewport) -> ViewportMismatch {
    let observed = if expected.mobile() {
        effective.css_size
    } else {
        effective.layout_css_size
    };
    ViewportMismatch {
        width: (observed.width - f64::from(expected.width())).abs() > 0.5,
        height: (observed.height - f64::from(expected.height())).abs() > 0.5,
        device_scale_factor: (effective.device_scale_factor.get()
            - expected.device_scale_factor().get())
        .abs()
            > 0.01,
        // CDP disabling emulation restores the device's native input. A positive
        // maxTouchPoints is evidence of capability, not of an active override.
        touch: expected.touch() && !effective.touch,
    }
}

fn number(value: &Value, field: &str) -> Result<f64> {
    value
        .get(field)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .ok_or_else(|| {
            krometrail_core::KrometrailError::new(
                ErrorCode::PageObservationFailed,
                krometrail_core::NonEmptyText::new(
                    "browser returned malformed effective viewport metrics",
                )
                .unwrap(),
            )
        })
}

fn positive_number(value: &Value, field: &str) -> Option<f64> {
    value
        .get(field)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
}

fn malformed(target_id: krometrail_core::TargetId) -> krometrail_core::KrometrailError {
    operation_error(
        ErrorCode::PageObservationFailed,
        target_id,
        "browser returned malformed effective viewport metrics",
    )
    .with_retry(krometrail_core::RetryAdvice::AfterRecovery)
    .with_recovery(
        krometrail_core::NonEmptyText::new(
            "reload or navigate the page, then retry after the browser establishes valid layout metrics",
        )
        .unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn target() -> krometrail_core::TargetId {
        krometrail_core::TargetId::from_uuid(Uuid::from_u128(1))
    }

    #[test]
    fn effective_metrics_decode_nested_cdp_result() {
        let declared = ViewportMetrics::new(390, 844, 3.0, true, true).unwrap();
        let value = decode_effective_viewport(
            &json!({"result":{
                "cssVisualViewport":{"clientWidth":390,"clientHeight":844},
                "cssLayoutViewport":{"clientWidth":980,"clientHeight":2120}
            }}),
            &json!({"result":{"result":{"value":{"layoutWidth":980,"layoutHeight":2120,"scale":3.0,"touchPoints":1,"viewportMetaPresent":false}}}}),
            Some(declared),
            target(),
        )
        .unwrap();
        assert_eq!(value.css_size, CssSize::new(390.0, 844.0).unwrap());
        assert_eq!(value.layout_css_size, CssSize::new(980.0, 2120.0).unwrap());
        assert!(!value.viewport_meta_present);
        assert!(value.mobile && value.touch && value.override_active);
        assert!(!value.metrics_fallback);
    }

    #[test]
    fn invalid_visual_metrics_fall_back_to_observed_javascript_size() {
        let effective = decode_effective_viewport(
            &json!({"result": {
                "cssVisualViewport": {"clientWidth": 0, "clientHeight": 0},
                "cssLayoutViewport": {"clientWidth": 800, "clientHeight": 600}
            }}),
            &json!({"result":{"result":{"value":{
                "layoutWidth":800,"layoutHeight":600,"scale":1.0,
                "touchPoints":0,"viewportMetaPresent":true
            }}}}),
            None,
            target(),
        )
        .unwrap();
        assert_eq!(effective.css_size, CssSize::new(800.0, 600.0).unwrap());
        assert!(effective.metrics_fallback);
    }

    #[test]
    fn invalid_visual_and_javascript_metrics_name_navigation_recovery() {
        let error = decode_effective_viewport(
            &json!({"result": {
                "cssVisualViewport": {"clientWidth": 0, "clientHeight": 0}
            }}),
            &json!({"result":{"result":{"value":{
                "layoutWidth":0,"layoutHeight":0,"scale":1.0,
                "touchPoints":0,"viewportMetaPresent":true
            }}}}),
            None,
            target(),
        )
        .unwrap_err();
        assert_eq!(error.retry, krometrail_core::RetryAdvice::AfterRecovery);
        assert!(
            error
                .recovery
                .as_ref()
                .is_some_and(|recovery| recovery.as_str().contains("reload or navigate"))
        );
    }

    #[test]
    fn mismatched_acknowledged_metrics_fail() {
        let declared = ViewportMetrics::new(390, 844, 3.0, true, true).unwrap();
        assert!(decode_effective_viewport(
            &json!({"result":{
                "cssVisualViewport":{"clientWidth":391,"clientHeight":844},
                "cssLayoutViewport":{"clientWidth":391,"clientHeight":844}
            }}),
            &json!({"result":{"result":{"value":{"layoutWidth":391,"layoutHeight":844,"scale":3.0,"touchPoints":1,"viewportMetaPresent":true}}}}),
            Some(declared),
            target(),
        )
        .is_err());
    }

    #[test]
    fn desktop_override_accepts_scrollbar_reduced_visual_viewport_and_captures_layout() {
        let declared = ViewportMetrics::new(390, 844, 1.0, false, false).unwrap();
        let effective = decode_effective_viewport(
            &json!({"result":{
                "cssVisualViewport":{"clientWidth":384,"clientHeight":844},
                "cssLayoutViewport":{"clientWidth":384,"clientHeight":844}
            }}),
            &json!({"result":{"result":{"value":{
                "layoutWidth":390,"layoutHeight":844,"scale":1.0,
                "touchPoints":0,"viewportMetaPresent":true
            }}}}),
            Some(declared),
            target(),
        )
        .expect("desktop emulation acknowledges window layout despite CDP scrollbar reduction");

        assert_eq!(effective.css_size, CssSize::new(384.0, 844.0).unwrap());
        assert_eq!(
            effective.layout_css_size,
            CssSize::new(390.0, 844.0).unwrap()
        );
        assert_eq!(
            capture_geometry(effective).unwrap().viewport,
            PixelDimensions::new(390, 844).unwrap()
        );
    }

    #[test]
    fn desktop_override_rejects_wrong_layout_viewport_despite_scrollbar_reduction() {
        let declared = ViewportMetrics::new(390, 844, 1.0, false, false).unwrap();
        assert!(decode_effective_viewport(
            &json!({"result":{
                "cssVisualViewport":{"clientWidth":375,"clientHeight":844},
                "cssLayoutViewport":{"clientWidth":391,"clientHeight":844}
            }}),
            &json!({"result":{"result":{"value":{"layoutWidth":391,"layoutHeight":844,"scale":1.0,"touchPoints":0,"viewportMetaPresent":true}}}}),
            Some(declared),
            target(),
        )
        .is_err());
    }

    #[test]
    fn viewport_mismatch_facts_distinguish_geometry_scale_and_touch() {
        let expected = ViewportMetrics::new(390, 844, 1.0, false, true).unwrap();
        let effective = EffectiveViewport {
            css_size: CssSize::new(384.0, 843.0).unwrap(),
            layout_css_size: CssSize::new(391.0, 843.0).unwrap(),
            device_scale_factor: DeviceScaleFactor::new(2.0).unwrap(),
            mobile: false,
            touch: false,
            override_active: true,
            viewport_meta_present: true,
            metrics_fallback: false,
        };

        assert_eq!(
            viewport_mismatch(expected, &effective),
            ViewportMismatch {
                width: true,
                height: true,
                device_scale_factor: true,
                touch: true,
            }
        );
    }

    #[test]
    fn clearing_mobile_touch_requires_the_original_device_capability() {
        for native in [0, 1, 10] {
            validate_touch_restored(native, native, target()).unwrap();
        }
        for native in [0, 10] {
            assert!(validate_touch_restored(native, 1, target()).is_err());
        }
    }

    #[test]
    fn native_touch_survives_clear_and_desktop_overrides() {
        for declared in [
            None,
            Some(ViewportMetrics::new(1440, 900, 1.0, false, false).unwrap()),
        ] {
            for points in [0, 1, 10] {
                let effective = decode_effective_viewport(
                    &json!({"result":{
                        "cssVisualViewport":{"clientWidth":1440,"clientHeight":900},
                        "cssLayoutViewport":{"clientWidth":1440,"clientHeight":900}
                    }}),
                    &json!({"result":{"result":{"value":{"layoutWidth":1440,"layoutHeight":900,"scale":1.0,"touchPoints":points,"viewportMetaPresent":true}}}}),
                    declared,
                    target(),
                ).unwrap();
                assert_eq!(effective.touch, points > 0);
                assert_eq!(effective.override_active, declared.is_some());
            }
        }
    }

    #[test]
    fn capture_geometry_rounds_fractional_css_dimensions_within_half_a_pixel() {
        let geometry = capture_geometry(EffectiveViewport {
            css_size: CssSize::new(599.6, 500.4).unwrap(),
            layout_css_size: CssSize::new(599.6, 500.4).unwrap(),
            device_scale_factor: DeviceScaleFactor::new(2.0).unwrap(),
            mobile: false,
            touch: false,
            override_active: false,
            viewport_meta_present: true,
            metrics_fallback: false,
        })
        .unwrap();
        assert_eq!(geometry.viewport, PixelDimensions::new(600, 500).unwrap());
        assert_eq!(geometry.device_scale_factor.get(), 2.0);
    }
}
