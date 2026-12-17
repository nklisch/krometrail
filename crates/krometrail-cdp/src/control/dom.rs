use std::collections::BTreeMap;

use krometrail_core::{
    BrowserOperationResult, ErrorCode, MAX_READ_DOM_ATTR_BYTES, MAX_READ_DOM_FILENAME_BYTES,
    MAX_READ_DOM_POSITIONAL_SELECTOR_BYTES, MAX_READ_DOM_TEXT_BYTES, MAX_READ_DOM_TOTAL_NODES,
    ObservationContext, READ_DOM_SAFE_ATTRIBUTES, ReadDomElement, ReadDomRequest, ReadDomResult,
    Result, SessionTime, TargetId,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{BoundTarget, PageControl, operation_error, transport_error};
use crate::transport::{CdpTransport, CommandScope};

impl PageControl {
    pub(super) async fn read_dom(
        &self,
        transport: &dyn CdpTransport,
        bound: &BoundTarget,
        request: ReadDomRequest,
        started_at: SessionTime,
    ) -> Result<BrowserOperationResult> {
        // Fixed Krometrail-owned probe: executes no caller JS and never accesses cookies,
        // localStorage, sessionStorage, input values, or signed URL query strings. Safe to run on
        // both protected and unprotected profiles.
        let expression = build_read_dom_expression(&request);
        let response = transport
            .send_raw(
                &CommandScope::Session(bound.transport_session.clone()),
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": false,
                    "silent": true,
                    "timeout": u64::try_from(self.config.evaluation_timeout.as_millis()).unwrap_or(u64::MAX),
                }),
            )
            .await
            .map_err(|error| {
                transport_error(error, ErrorCode::PageObservationFailed, bound.target_id)
            })?;
        let completed_at = self.session_time()?;
        let context = ObservationContext::new(
            self.session_id,
            bound.target_id,
            bound.attachment_generation,
            started_at,
            completed_at,
        )?;
        let result = decode_read_dom(&response, bound.target_id, context, request.limit)?;
        Ok(BrowserOperationResult::ReadDom(Box::new(result)))
    }
}

fn build_read_dom_expression(request: &ReadDomRequest) -> String {
    let selector = serde_json::to_string(request.selector.as_str())
        .expect("read_dom selector serializes to JSON string");
    let safe_attrs = serde_json::to_string(READ_DOM_SAFE_ATTRIBUTES)
        .expect("safe attribute allowlist serializes to JSON array");
    format!(
        "(() => {{\
            const selector = {selector};\
            const limit = {limit};\
            const maxDepth = {max_depth};\
            const maxNodes = {max_nodes};\
            const maxTextChars = {max_text};\
            const maxAttrChars = {max_attr};\
            const safeAttrs = {safe_attrs};\
            const uuidRe = /^[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$/i;\
            let nodes;\
            try {{\
                nodes = document.querySelectorAll(selector);\
            }} catch (_) {{\
                return {{ invalid_selector: true }};\
            }}\
            const matchedCount = nodes.length;\
            let totalNodes = 0;\
            let omittedNodes = matchedCount > limit ? matchedCount - limit : 0;\
            let truncated = omittedNodes > 0;\
            const clampText = (value, maxChars) => {{\
                const collapsed = String(value || '').replace(/\\s+/g, ' ').trim();\
                return collapsed.length > maxChars ? collapsed.slice(0, maxChars) : collapsed;\
            }};\
            const positionalSelector = (el) => {{\
                const parts = [];\
                let current = el;\
                while (current && current.nodeType === 1) {{\
                    const tag = (current.tagName || '').toLowerCase();\
                    const parent = current.parentElement;\
                    if (!parent) {{\
                        parts.push(tag);\
                        break;\
                    }}\
                    let index = 1;\
                    let sibling = current.previousElementSibling;\
                    while (sibling) {{\
                        index += 1;\
                        sibling = sibling.previousElementSibling;\
                    }}\
                    if (tag === 'body' && parent.tagName && parent.tagName.toLowerCase() === 'html') {{\
                        parts.push('body');\
                    }} else {{\
                        parts.push(`${{tag}}:nth-child(${{index}})`);\
                    }}\
                    current = parent;\
                }}\
                return parts.reverse().join(' > ');\
            }};\
            const isVisible = (el) => {{\
                const style = window.getComputedStyle(el);\
                if (!style || style.display === 'none' || style.visibility === 'hidden') return false;\
                if (parseFloat(style.opacity || '1') <= 0) return false;\
                const rect = el.getBoundingClientRect();\
                return rect.width > 0 || rect.height > 0 || el.getClientRects().length > 0;\
            }};\
            const isChecked = (el, tag) => {{\
                if (tag === 'input' && (el.type === 'checkbox' || el.type === 'radio')) {{\
                    return Boolean(el.checked);\
                }}\
                const aria = el.getAttribute('aria-checked');\
                if (aria === 'true') return true;\
                if (aria === 'false') return false;\
                return null;\
            }};\
            const isDisabled = (el) => {{\
                if (Boolean(el.disabled) || el.hasAttribute('disabled')) return true;\
                if (el.getAttribute('aria-disabled') === 'true') return true;\
                if (el.hasAttribute('data-disabled') && el.getAttribute('data-disabled') !== 'false') return true;\
                return Boolean(el.closest && el.closest('fieldset[disabled]'));\
            }};\
            const imageMeta = (el, tag) => {{\
                if (tag !== 'img') return {{ filename: null, taskId: null }};\
                const raw = el.currentSrc || el.getAttribute('src') || '';\
                if (!raw) return {{ filename: null, taskId: null }};\
                let parsed;\
                try {{\
                    parsed = new URL(raw, document.baseURI);\
                }} catch (_) {{\
                    return {{ filename: null, taskId: null }};\
                }}\
                if (parsed.protocol === 'blob:') {{\
                    let inner;\
                    try {{\
                        inner = new URL(parsed.pathname);\
                    }} catch (_) {{\
                        return {{ filename: null, taskId: null }};\
                    }}\
                    const segments = inner.pathname.split('/').filter(Boolean);\
                    const last = segments.length > 0 ? segments[segments.length - 1] : '';\
                    return {{ filename: uuidRe.test(last) ? last.toLowerCase() : null, taskId: null }};\
                }}\
                if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {{\
                    return {{ filename: null, taskId: null }};\
                }}\
                const segments = parsed.pathname.split('/').filter(Boolean);\
                const filename = segments.length > 0 ? segments[segments.length - 1] : null;\
                let taskId = null;\
                for (let i = 0; i + 1 < segments.length; i += 1) {{\
                    if (segments[i].toLowerCase() === 'tasks' && uuidRe.test(segments[i + 1])) {{\
                        taskId = segments[i + 1].toLowerCase();\
                        break;\
                    }}\
                }}\
                if (!taskId) {{\
                    const uuids = segments.filter((seg) => uuidRe.test(seg));\
                    if (uuids.length === 1) {{\
                        taskId = uuids[0].toLowerCase();\
                    }}\
                }}\
                return {{ filename, taskId }};\
            }};\
            const walk = (el, depth) => {{\
                totalNodes += 1;\
                const tag = (el.tagName || '').toLowerCase();\
                const attrs = {{}};\
                for (const name of safeAttrs) {{\
                    if (el.hasAttribute(name)) {{\
                        attrs[name] = clampText(el.getAttribute(name), maxAttrChars);\
                    }}\
                }}\
                const img = imageMeta(el, tag);\
                const children = [];\
                const rawChildren = el.children || [];\
                if (depth >= maxDepth) {{\
                    if (rawChildren.length > 0) {{\
                        omittedNodes += rawChildren.length;\
                        truncated = true;\
                    }}\
                }} else {{\
                    for (let i = 0; i < rawChildren.length; i += 1) {{\
                        if (totalNodes >= maxNodes) {{\
                            omittedNodes += rawChildren.length - i;\
                            truncated = true;\
                            break;\
                        }}\
                        children.push(walk(rawChildren[i], depth + 1));\
                    }}\
                }}\
                return {{\
                    tag,\
                    selector: positionalSelector(el),\
                    text: clampText(el.innerText || el.textContent || '', maxTextChars),\
                    visible: isVisible(el),\
                    checked: isChecked(el, tag),\
                    disabled: isDisabled(el),\
                    complete: tag === 'img' ? Boolean(el.complete) : null,\
                    natural_width: tag === 'img' ? (Number(el.naturalWidth) || 0) : null,\
                    attributes: attrs,\
                    image_filename: img.filename,\
                    image_task_id: img.taskId,\
                    children,\
                }};\
            }};\
            const elements = [];\
            const topCount = Math.min(matchedCount, limit);\
            for (let i = 0; i < topCount; i += 1) {{\
                if (totalNodes >= maxNodes) {{\
                    omittedNodes += topCount - i;\
                    truncated = true;\
                    break;\
                }}\
                elements.push(walk(nodes[i], 0));\
            }}\
            return {{\
                invalid_selector: false,\
                matched_count: matchedCount,\
                truncated,\
                omitted_nodes: omittedNodes,\
                elements,\
            }};\
        }})()",
        limit = request.limit,
        max_depth = request.max_depth,
        max_nodes = MAX_READ_DOM_TOTAL_NODES,
        max_text = MAX_READ_DOM_TEXT_BYTES,
        max_attr = MAX_READ_DOM_ATTR_BYTES,
    )
}

fn decode_read_dom(
    response: &Value,
    target_id: TargetId,
    context: ObservationContext,
    limit: u16,
) -> Result<ReadDomResult> {
    let outer = response.get("result").unwrap_or(response);
    if response.get("exceptionDetails").is_some() || outer.get("exceptionDetails").is_some() {
        return Err(operation_error(
            ErrorCode::PageObservationFailed,
            target_id,
            "read_dom probe failed in the page context",
        ));
    }
    let payload = outer
        .get("result")
        .and_then(|result| result.get("value"))
        .or_else(|| outer.get("value"))
        .ok_or_else(|| {
            operation_error(
                ErrorCode::PageObservationFailed,
                target_id,
                "read_dom probe did not return a structured payload",
            )
        })?;
    if payload.get("invalid_selector").and_then(Value::as_bool) == Some(true) {
        return Err(operation_error(
            ErrorCode::InvalidInput,
            target_id,
            "read_dom selector is not a valid CSS selector",
        ));
    }

    let raw_elements = payload
        .get("elements")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            operation_error(
                ErrorCode::PageObservationFailed,
                target_id,
                "read_dom probe returned a malformed element list",
            )
        })?;

    let mut remaining_budget = MAX_READ_DOM_TOTAL_NODES;
    let mut extra_omitted = 0_u32;
    let mut elements = Vec::with_capacity(raw_elements.len().min(usize::from(limit)));
    for (index, raw) in raw_elements.iter().enumerate() {
        if index >= usize::from(limit) || remaining_budget == 0 {
            extra_omitted = extra_omitted.saturating_add(1);
            continue;
        }
        elements.push(decode_element(
            raw,
            &mut remaining_budget,
            &mut extra_omitted,
        ));
    }

    let returned_count = u32::try_from(elements.len()).unwrap_or(u32::MAX);
    let matched_count = payload
        .get("matched_count")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(returned_count)
        .max(returned_count);
    let omitted_nodes = payload
        .get("omitted_nodes")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
        .saturating_add(extra_omitted);
    let truncated = payload
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || extra_omitted > 0
        || matched_count > returned_count;

    Ok(ReadDomResult {
        context,
        matched_count,
        returned_count,
        truncated,
        omitted_nodes,
        elements,
    })
}

fn decode_element(
    raw: &Value,
    remaining_budget: &mut usize,
    extra_omitted: &mut u32,
) -> ReadDomElement {
    *remaining_budget = remaining_budget.saturating_sub(1);
    let tag = raw
        .get("tag")
        .and_then(Value::as_str)
        .map(|value| clamp_utf8(value.trim().to_ascii_lowercase().as_str(), 64))
        .unwrap_or_default();
    let selector = raw
        .get("selector")
        .and_then(Value::as_str)
        .and_then(sanitize_positional_selector)
        .unwrap_or_default();
    let text = raw
        .get("text")
        .and_then(Value::as_str)
        .map(|value| clamp_utf8(&collapse_whitespace(value), MAX_READ_DOM_TEXT_BYTES))
        .unwrap_or_default();
    let visible = raw.get("visible").and_then(Value::as_bool).unwrap_or(false);
    let checked = raw.get("checked").and_then(Value::as_bool);
    let disabled = raw
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let complete = raw.get("complete").and_then(Value::as_bool);
    let natural_width = raw
        .get("natural_width")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());

    let mut attributes = BTreeMap::new();
    if let Some(map) = raw.get("attributes").and_then(Value::as_object) {
        for &allowed in READ_DOM_SAFE_ATTRIBUTES {
            if let Some(value) = map.get(allowed).and_then(Value::as_str) {
                attributes.insert(
                    allowed.to_owned(),
                    clamp_utf8(&collapse_whitespace(value), MAX_READ_DOM_ATTR_BYTES),
                );
            }
        }
    }

    let image_filename = raw
        .get("image_filename")
        .and_then(Value::as_str)
        .and_then(sanitize_image_filename);
    let image_task_id = raw
        .get("image_task_id")
        .and_then(Value::as_str)
        .and_then(sanitize_task_uuid);

    let mut children = Vec::new();
    if let Some(raw_children) = raw.get("children").and_then(Value::as_array) {
        for child in raw_children {
            if *remaining_budget == 0 {
                *extra_omitted = extra_omitted.saturating_add(1);
                continue;
            }
            children.push(decode_element(child, remaining_budget, extra_omitted));
        }
    }

    ReadDomElement {
        tag,
        selector,
        text,
        visible,
        checked,
        disabled,
        complete,
        natural_width,
        attributes,
        image_filename,
        image_task_id,
        children,
    }
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clamp_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn sanitize_positional_selector(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_READ_DOM_POSITIONAL_SELECTOR_BYTES {
        return None;
    }
    if !trimmed.bytes().all(|byte| {
        byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b' ' | b'>' | b':' | b'(' | b')' | b'-' | b'_')
    }) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn sanitize_image_filename(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.len() > MAX_READ_DOM_FILENAME_BYTES
    {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn sanitize_task_uuid(value: &str) -> Option<String> {
    Uuid::parse_str(value.trim())
        .ok()
        .map(|uuid| uuid.hyphenated().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_read_dom_enforces_attribute_allowlist_positional_selector_and_image_metadata() {
        let context = ObservationContext::new(
            krometrail_core::SessionId::from_uuid(Uuid::from_u128(1)),
            TargetId::from_uuid(Uuid::from_u128(2)),
            1,
            SessionTime::from_nanos(10),
            SessionTime::from_nanos(20),
        )
        .unwrap();
        let response = json!({
            "result": {
                "result": {
                    "value": {
                        "invalid_selector": false,
                        "matched_count": 2,
                        "truncated": false,
                        "omitted_nodes": 0,
                        "elements": [
                            {
                                "tag": "DIV",
                                "selector": "html > body > div:nth-child(2)",
                                "text": "  10   credits ",
                                "visible": true,
                                "checked": null,
                                "disabled": false,
                                "complete": null,
                                "natural_width": null,
                                "attributes": {
                                    "role": "checkbox",
                                    "aria-checked": "true",
                                    "data-testid": "slot-0",
                                    "href": "https://secret.example/?token=abc",
                                    "src": "https://cdn.example/signed?Signature=leak",
                                    "value": "secret-input"
                                },
                                "image_filename": null,
                                "image_task_id": null,
                                "children": [
                                    {
                                        "tag": "img",
                                        "selector": "html > body > div:nth-child(2) > img:nth-child(1)",
                                        "text": "",
                                        "visible": true,
                                        "checked": null,
                                        "disabled": false,
                                        "complete": true,
                                        "natural_width": 512,
                                        "attributes": {
                                            "alt": "Thumb 1",
                                            "src": "https://cdn.example/signed?Signature=leak"
                                        },
                                        "image_filename": "preview.png",
                                        "image_task_id": "0194B8C2-1234-7ABC-8DEF-0123456789AB",
                                        "children": []
                                    },
                                    {
                                        "tag": "img",
                                        "selector": "div[data-secret='nope']",
                                        "text": "",
                                        "visible": true,
                                        "checked": null,
                                        "disabled": false,
                                        "complete": true,
                                        "natural_width": 64,
                                        "attributes": {},
                                        "image_filename": "bad?token=secret",
                                        "image_task_id": "not-a-uuid",
                                        "children": []
                                    }
                                ]
                            }
                        ]
                    }
                }
            }
        });

        let result = decode_read_dom(&response, context.target_id, context, 32).unwrap();
        assert_eq!(result.matched_count, 2);
        assert_eq!(result.returned_count, 1);
        assert!(result.truncated);
        let root = &result.elements[0];
        assert_eq!(root.tag, "div");
        assert_eq!(root.selector, "html > body > div:nth-child(2)");
        assert_eq!(root.text, "10 credits");
        assert_eq!(
            root.attributes.get("role").map(String::as_str),
            Some("checkbox")
        );
        assert_eq!(
            root.attributes.get("aria-checked").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            root.attributes.get("data-testid").map(String::as_str),
            Some("slot-0")
        );
        assert!(!root.attributes.contains_key("href"));
        assert!(!root.attributes.contains_key("src"));
        assert!(!root.attributes.contains_key("value"));

        let good_img = &root.children[0];
        assert_eq!(
            good_img.selector,
            "html > body > div:nth-child(2) > img:nth-child(1)"
        );
        assert_eq!(good_img.complete, Some(true));
        assert_eq!(good_img.natural_width, Some(512));
        assert_eq!(good_img.image_filename.as_deref(), Some("preview.png"));
        assert_eq!(
            good_img.image_task_id.as_deref(),
            Some("0194b8c2-1234-7abc-8def-0123456789ab")
        );
        assert!(!good_img.attributes.contains_key("src"));

        let rejected_img = &root.children[1];
        assert!(rejected_img.selector.is_empty());
        assert!(rejected_img.image_filename.is_none());
        assert!(rejected_img.image_task_id.is_none());
    }

    #[test]
    fn decode_read_dom_reports_invalid_css_selector_as_invalid_input() {
        let context = ObservationContext::new(
            krometrail_core::SessionId::from_uuid(Uuid::from_u128(1)),
            TargetId::from_uuid(Uuid::from_u128(2)),
            1,
            SessionTime::from_nanos(10),
            SessionTime::from_nanos(20),
        )
        .unwrap();
        let response = json!({
            "result": { "result": { "value": { "invalid_selector": true } } }
        });
        let err = decode_read_dom(&response, context.target_id, context, 32).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput);
    }
}
