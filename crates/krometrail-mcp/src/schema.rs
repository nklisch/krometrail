use std::{collections::BTreeSet, sync::Arc};

use krometrail_core::{
    BROWSER_OPERATION_REGISTRY, BrowserOperationKind, ErrorCode, KrometrailError, NonEmptyText,
    ResolvedRangeHandleId, Result,
};
use rmcp::model::JsonObject;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::{
    config::McpConfig,
    response::{ResourceRole, ResponseRequest, ToolResponseStatus},
};

pub(crate) fn projected_input_schema(base: Arc<JsonObject>) -> Result<Arc<JsonObject>> {
    let mut root = (*base).clone();
    if root.get("type") != Some(&Value::String("object".into())) {
        return Err(schema_error("projected MCP tool schema must be an object"));
    }
    let response = type_input_schema::<ResponseRequest>()?;
    if !root.contains_key("properties")
        && let Some(branches) = root.get_mut("oneOf").and_then(Value::as_array_mut)
    {
        for branch in branches {
            add_response_property(
                branch
                    .as_object_mut()
                    .ok_or_else(|| schema_error("projected MCP schema branch must be an object"))?,
                response.as_ref(),
            )?;
        }
    } else {
        add_response_property(&mut root, response.as_ref())?;
    }
    Ok(Arc::new(root))
}

fn add_response_property(root: &mut JsonObject, response: &JsonObject) -> Result<()> {
    let properties = root
        .entry("properties")
        .or_insert_with(|| Value::Object(JsonObject::new()))
        .as_object_mut()
        .ok_or_else(|| schema_error("projected MCP tool schema properties must be an object"))?;
    if properties.contains_key("response") {
        return Err(schema_error(
            "projected MCP tool schema already declares response",
        ));
    }
    properties.insert("response".into(), Value::Object(response.clone()));
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResolvedRangeHandleArgument {
    pub range_handle: ResolvedRangeHandleId,
}

pub(crate) fn range_handle_input_schema(base: Arc<JsonObject>) -> Result<Arc<JsonObject>> {
    if base.get("type") != Some(&Value::String("object".into())) {
        return Err(schema_error(
            "range-handle MCP tool schema must be an object",
        ));
    }
    let properties = base
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| schema_error("range-handle MCP tool schema properties must be an object"))?;
    if !properties.contains_key("range") || properties.contains_key("range_handle") {
        return Err(schema_error(
            "range-handle MCP tool schema must declare exactly one range property",
        ));
    }
    let required = base
        .get("required")
        .and_then(Value::as_array)
        .ok_or_else(|| schema_error("range-handle MCP tool schema must require range"))?;
    if required
        .iter()
        .filter(|value| value.as_str() == Some("range"))
        .count()
        != 1
    {
        return Err(schema_error(
            "range-handle MCP tool schema must require range exactly once",
        ));
    }
    if base.contains_key("oneOf") {
        return Err(schema_error(
            "range-handle MCP tool schema already declares a root oneOf",
        ));
    }

    let handle_schema = type_input_schema::<ResolvedRangeHandleArgument>()?;
    let handle_property = handle_schema
        .get("properties")
        .and_then(Value::as_object)
        .and_then(|properties| properties.get("range_handle"))
        .cloned()
        .ok_or_else(|| schema_error("generated range-handle schema is missing its property"))?;
    let mut root = (*base).clone();
    let properties = root.get_mut("properties").unwrap().as_object_mut().unwrap();
    properties.insert("range_handle".into(), handle_property);
    // Every follow-up tool takes the handle a previous reply returned. The complete resolved
    // range stays accepted and strictly validated, but spelling its structure out here cost
    // about ten kilobytes in each of seven tools for a value no reply returns whole.
    properties.insert("range".into(), resolved_range_reference_schema());
    root.get_mut("required")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .retain(|v| v != "range");
    root.insert(
        "oneOf".into(),
        serde_json::json!([
            {"required": ["range"]}, {"required": ["range_handle"]}
        ]),
    );
    Ok(Arc::new(root))
}

pub(crate) fn operation_input_schema(
    kind: BrowserOperationKind,
    config: &McpConfig,
) -> Result<Arc<JsonObject>> {
    let mut value = serde_json::to_value(kind.input_schema())
        .map_err(|_| schema_error("generated browser operation schema could not be serialized"))?;
    if kind == BrowserOperationKind::Batch {
        filter_batch_operations(&mut value, config)?;
    }
    object_schema(value)
}

pub(crate) fn type_input_schema<T: schemars::JsonSchema>() -> Result<Arc<JsonObject>> {
    object_schema(
        serde_json::to_value(schemars::schema_for!(T))
            .map_err(|_| schema_error("generated lifecycle schema could not be serialized"))?,
    )
}

/// The complete resolved range, named without spelling out its structure.
///
/// No reply returns a complete resolved range: every detail level bounds or omits its frame
/// identities, so a range copied out of a reply is refused. The description therefore sends a
/// caller to the handle, and to resolving again once the handle is gone. The complete value
/// stays accepted from a caller that holds one from the domain itself.
fn resolved_range_reference_schema() -> Value {
    serde_json::json!({
        "type": "object",
        "description": "A complete resolved range value the caller already holds. A range shown in a reply is bounded and is not complete, so pass `range_handle` instead; when a handle has expired, call resolve_temporal_range again and use the new handle.",
    })
}

/// The reply every tool gives, as a compact envelope.
///
/// Every tool advertises this schema, so its size is paid once per tool. The derived schema of
/// [`crate::response::ToolResponse`] spells out each error code, image kind and resource field: about fourteen
/// kilobytes, repeated for every tool, to describe a value a caller reads and never writes. The
/// envelope names each field and its type and stops there. `result` is an object from most
/// tools and an array from a tool that lists (pages, managed profiles), and an object again when
/// that tool fails, so every envelope allows both. `tool_response_schema_tests` keeps it aligned
/// with the type: the field names must match the derived schema, and real replies, a list tool's
/// empty list among them, must validate against it.
pub(crate) fn tool_response_schema(include_video_roles: bool) -> Result<Arc<JsonObject>> {
    let variants = |schema: schemars::Schema| -> Result<Value> {
        serde_json::to_value(schema)
            .ok()
            .and_then(|value| value.get("enum").cloned())
            .filter(Value::is_array)
            .ok_or_else(|| schema_error("generated response enum schema has no variants"))
    };
    let statuses = variants(schemars::schema_for!(ToolResponseStatus))?;
    let mut value = serde_json::json!({
        "type": "object",
        "description": "Every Krometrail tool replies with this envelope. `status` is the outcome, `result` holds the tool's own data (an array from a tool that lists), and `error` and each warning are objects with `code`, `message`, `retry` and `recovery`.",
        "properties": {
            "tool": {"type": "string"},
            "status": {"type": "string", "enum": statuses},
            "result": {"type": ["object", "array"]},
            "range_handle": {"type": ["string", "null"]},
            "interaction": {"type": ["object", "null"]},
            "warnings": {"type": "array", "items": {"type": "object", "required": ["code", "message"]}},
            "images": {"type": "array", "items": {"type": "object", "required": ["role", "metadata"]}},
            "resources": {
                "type": "array",
                "items": {
                    "type": "object",
                    "required": ["role", "uri", "name"],
                    "properties": {"role": {"type": "string", "enum": variants(schemars::schema_for!(ResourceRole))?}},
                },
            },
            "error": {"type": ["object", "null"]},
            "diagnostics": {"type": ["object", "null"]},
        },
        "required": ["tool", "status", "result", "warnings", "images", "resources"],
    });
    if !include_video_roles {
        filter_video_resource_roles(&mut value)?;
    }
    object_schema(value)
}

/// The derived schema of the reply type, kept for the alignment test.
#[cfg(test)]
fn derived_tool_response_schema() -> Value {
    serde_json::to_value(schemars::schema_for!(crate::response::ToolResponse)).unwrap()
}

pub(crate) fn generated_input_schema(schema: schemars::Schema) -> Result<Arc<JsonObject>> {
    object_schema(
        serde_json::to_value(schema)
            .map_err(|_| schema_error("generated operation schema could not be serialized"))?,
    )
}

pub(crate) fn object_schema(value: Value) -> Result<Arc<JsonObject>> {
    match dereference_local_schema(value)? {
        Value::Object(object) if object.get("type") == Some(&Value::String("object".into())) => {
            Ok(Arc::new(object))
        }
        _ => Err(schema_error("MCP tool schema root must be an object")),
    }
}

fn dereference_local_schema(root: Value) -> Result<Value> {
    let mut stack = Vec::new();
    let mut resolved = resolve_value(&root, &root, &mut stack)?;
    if let Value::Object(object) = &mut resolved {
        object.remove("$defs");
        object.remove("definitions");
    }
    Ok(resolved)
}

fn resolve_value(root: &Value, value: &Value, stack: &mut Vec<String>) -> Result<Value> {
    match value {
        Value::Array(values) => values
            .iter()
            .map(|value| resolve_value(root, value, stack))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                let resolved = resolve_ref(root, reference, stack)?;
                return merge_reference_site(root, resolved, object, stack);
            }
            let mut resolved = JsonObject::new();
            for (key, value) in object {
                if key != "$defs" && key != "definitions" {
                    resolved.insert(key.clone(), resolve_value(root, value, stack)?);
                }
            }
            Ok(Value::Object(resolved))
        }
        _ => Ok(value.clone()),
    }
}

fn resolve_ref(root: &Value, reference: &str, stack: &mut Vec<String>) -> Result<Value> {
    let pointer = reference
        .strip_prefix('#')
        .ok_or_else(|| schema_error("generated schema contains a non-local reference"))?;
    if !pointer.starts_with("/$defs/") && !pointer.starts_with("/definitions/") {
        return Err(schema_error(
            "generated schema contains an unsupported local reference",
        ));
    }
    if stack.iter().any(|entry| entry == reference) {
        return Err(schema_error("generated schema contains a reference cycle"));
    }
    let target = root
        .pointer(pointer)
        .ok_or_else(|| schema_error("generated schema contains an unresolved reference"))?;
    stack.push(reference.to_owned());
    let resolved = resolve_value(root, target, stack);
    stack.pop();
    resolved
}

fn merge_reference_site(
    root: &Value,
    resolved: Value,
    site: &JsonObject,
    stack: &mut Vec<String>,
) -> Result<Value> {
    let mut annotations = JsonObject::new();
    let mut constraints = JsonObject::new();
    for (key, value) in site {
        if key == "$ref" {
            continue;
        }
        let value = resolve_value(root, value, stack)?;
        if is_annotation(key) {
            annotations.insert(key.clone(), value);
        } else {
            constraints.insert(key.clone(), value);
        }
    }

    if constraints.is_empty() {
        if let Value::Object(mut target) = resolved {
            target.extend(annotations);
            return Ok(Value::Object(target));
        }
        if annotations.is_empty() {
            return Ok(resolved);
        }
    }

    let mut combined = annotations;
    let mut branches = vec![resolved];
    if !constraints.is_empty() {
        branches.push(Value::Object(constraints));
    }
    combined.insert("allOf".into(), Value::Array(branches));
    Ok(Value::Object(combined))
}

fn is_annotation(key: &str) -> bool {
    matches!(
        key,
        "title"
            | "description"
            | "$comment"
            | "default"
            | "examples"
            | "deprecated"
            | "readOnly"
            | "writeOnly"
    )
}

fn filter_batch_operations(schema: &mut Value, config: &McpConfig) -> Result<()> {
    let all: BTreeSet<_> = BROWSER_OPERATION_REGISTRY
        .iter()
        .map(|definition| definition.stable_name)
        .collect();
    let expected: BTreeSet<_> = BROWSER_OPERATION_REGISTRY
        .iter()
        .filter(|definition| definition.batchable && config.is_enabled(definition.capability))
        .map(|definition| definition.stable_name)
        .collect();

    let mut matches = 0usize;
    visit_values_mut(schema, &mut |value| {
        let Value::Object(object) = value else {
            return;
        };
        let Some(Value::Array(branches)) = object.get_mut("oneOf") else {
            return;
        };
        let names: Option<BTreeSet<&str>> = branches
            .iter()
            .map(operation_const)
            .collect::<Option<BTreeSet<_>>>();
        if names.as_ref() != Some(&all) {
            return;
        }
        matches += 1;
        branches
            .retain(|branch| operation_const(branch).is_some_and(|name| expected.contains(name)));
        let operations = branches
            .iter()
            .filter_map(operation_const)
            .map(|name| Value::String(name.to_owned()))
            .collect::<Vec<_>>();
        *object = serde_json::json!({
            "type": "object",
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": operations,
                    "description": "A batchable standalone browser operation name."
                },
                "request": {
                    "type": "object",
                    "description": "The same arguments advertised by the named standalone operation."
                }
            },
            "required": ["operation", "request"],
            "additionalProperties": false
        })
        .as_object()
        .expect("flat batch step schema is an object")
        .clone();
    });

    if matches != 1 {
        return Err(schema_error(
            "generated batch schema did not contain exactly one complete operation union",
        ));
    }
    Ok(())
}

fn filter_video_resource_roles(schema: &mut Value) -> Result<()> {
    const ALL_ROLES: [&str; 5] = [
        "artifact",
        "artifact_manifest",
        "source_frame",
        "video",
        "video_manifest",
    ];
    let mut matches = 0usize;
    visit_values_mut(schema, &mut |value| {
        let Value::Object(object) = value else {
            return;
        };
        let Some(Value::Array(variants)) = object.get_mut("enum") else {
            return;
        };
        let names = variants
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        if names != ALL_ROLES {
            return;
        }
        matches += 1;
        variants.retain(|variant| {
            variant
                .as_str()
                .is_some_and(|role| role != "video" && role != "video_manifest")
        });
    });
    if matches != 1 {
        return Err(schema_error(
            "generated tool response schema did not contain exactly one resource-role registry",
        ));
    }
    Ok(())
}

fn visit_values_mut(value: &mut Value, visitor: &mut impl FnMut(&mut Value)) {
    visitor(value);
    match value {
        Value::Array(values) => {
            for value in values {
                visit_values_mut(value, visitor);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                visit_values_mut(value, visitor);
            }
        }
        _ => {}
    }
}

fn operation_const(branch: &Value) -> Option<&str> {
    branch
        .get("properties")?
        .get("operation")?
        .get("const")?
        .as_str()
}

fn schema_error(message: &'static str) -> KrometrailError {
    KrometrailError::new(
        ErrorCode::Internal,
        NonEmptyText::new(message).expect("static schema error is valid"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use krometrail_core::{
        BrowserEventDetailRequest, CapabilityId, ProgressiveEvidenceOperationKind,
        RegionFilmstripRequest, ResolvedRange, RetrieveSourceFrameRequest, StoryboardRequest,
        TemporalDebugBundleRequest, TemporalQueryRequest, TemporalVideoGenerationRequest,
    };

    #[test]
    fn generated_temporal_request_schemas_are_object_roots() {
        assert!(type_input_schema::<BrowserEventDetailRequest>().is_ok());
        assert!(type_input_schema::<RetrieveSourceFrameRequest>().is_ok());
        let bundle = type_input_schema::<TemporalDebugBundleRequest>().unwrap();
        let bundle = serde_json::to_string(bundle.as_ref()).unwrap();
        assert!(bundle.contains("\"epochs\""));
        assert!(bundle.contains("\"anchor\""));
        assert!(bundle.contains("\"all\""));
        assert!(type_input_schema::<TemporalVideoGenerationRequest>().is_ok());
    }

    #[test]
    fn interval_anchor_schema_requires_scope_ids_only_on_strict_branches() {
        let schema = type_input_schema::<TemporalQueryRequest>().unwrap();
        let schema = Value::Object(schema.as_ref().clone());
        for anchor in ["session_time", "wall_clock"] {
            let branch = find_tagged_variant(&schema, "anchor", anchor).unwrap();
            let scope = &branch["properties"]["scope"];
            assert_eq!(
                scope["required"],
                serde_json::json!(["session_id", "target_id"])
            );
            assert_eq!(scope["properties"]["session_id"]["type"], "string");
            assert_eq!(scope["properties"]["target_id"]["type"], "string");
        }
        let interaction = find_tagged_variant(&schema, "anchor", "interaction").unwrap();
        assert!(interaction["properties"]["scope"].get("required").is_none());
    }

    #[test]
    fn operation_schemas_match_locator_domain_and_resolved_anchor_domain() {
        let config = McpConfig::new(vec![CapabilityId::Control]).unwrap();
        for kind in [
            BrowserOperationKind::Fill,
            BrowserOperationKind::SelectOption,
            BrowserOperationKind::UploadFiles,
        ] {
            let schema = operation_input_schema(kind, &config).unwrap();
            let locator = &schema["properties"]["locator"];
            assert!(
                !locator.to_string().contains("coordinate"),
                "{} must not advertise coordinate locators",
                kind.stable_name()
            );
        }
        for kind in [BrowserOperationKind::Click, BrowserOperationKind::Hover] {
            let schema = operation_input_schema(kind, &config).unwrap();
            assert!(
                schema["properties"]["locator"]
                    .to_string()
                    .contains("coordinate"),
                "{} must retain coordinate locators",
                kind.stable_name()
            );
        }

        let resolved = type_input_schema::<ResolvedRange>().unwrap();
        let resolved_anchor_kinds = resolved["properties"]["anchor_kind"]["enum"]
            .as_array()
            .unwrap();
        assert!(
            !resolved_anchor_kinds
                .iter()
                .any(|value| value.as_str() == Some("latest_interaction"))
        );
        let request = type_input_schema::<TemporalQueryRequest>().unwrap();
        assert!(
            serde_json::to_string(request.as_ref())
                .unwrap()
                .contains("latest_interaction")
        );

        let storyboard = type_input_schema::<StoryboardRequest>().unwrap();
        assert_eq!(storyboard["properties"]["tile_limit"]["minimum"], 3);
        assert_eq!(storyboard["properties"]["tile_limit"]["maximum"], 12);
        let storyboard_json = serde_json::to_string(storyboard.as_ref()).unwrap();
        assert!(storyboard_json.contains("\"minimum\":2"));
        assert!(storyboard_json.contains("\"maximum\":8"));

        let region = type_input_schema::<RegionFilmstripRequest>().unwrap();
        assert_eq!(region["properties"]["tile_limit"]["minimum"], 1);
        assert_eq!(region["properties"]["tile_limit"]["maximum"], 24);
        assert!(
            !serde_json::to_string(region.as_ref())
                .unwrap()
                .contains("fit_limits")
        );

        let progressive_region = generated_input_schema(
            ProgressiveEvidenceOperationKind::GenerateRegionFilmstrip.input_schema(),
        )
        .unwrap();
        assert!(
            !serde_json::to_string(progressive_region.as_ref())
                .unwrap()
                .contains("fit_limits")
        );
    }

    #[test]
    fn stable_registry_schema_descriptions_are_trimmed_and_omitted_when_absent() {
        let frequency =
            serde_json::to_value(schemars::schema_for!(temporal_vision::FrequencyMode)).unwrap();
        assert_eq!(
            frequency["description"],
            "Quantity encoded as brightness in the change-frequency panel."
        );

        let retention =
            serde_json::to_value(schemars::schema_for!(krometrail_core::RetentionPolicy)).unwrap();
        assert!(retention.get("description").is_none());
    }

    #[test]
    fn ergonomic_wire_defaults_are_published_in_generated_tool_schemas() {
        let handle_dialog =
            operation_input_schema(BrowserOperationKind::HandleDialog, &McpConfig::default())
                .unwrap();
        let handle_dialog = serde_json::to_string(handle_dialog.as_ref()).unwrap();
        assert!(handle_dialog.contains("prompt_text"));
        assert!(!handle_dialog.contains("\"value\""));

        for kind in [
            ProgressiveEvidenceOperationKind::ListSourceFrames,
            ProgressiveEvidenceOperationKind::FetchSourceFrames,
            ProgressiveEvidenceOperationKind::GenerateArtifacts,
            ProgressiveEvidenceOperationKind::GenerateRegionFilmstrip,
        ] {
            assert!(generated_input_schema(kind.input_schema()).is_ok());
        }
    }

    #[test]
    fn stop_and_capture_failure_schemas_are_structured_and_current() {
        let stop = serde_json::to_value(schemars::schema_for!(krometrail_core::BrowserStopOutcome))
            .unwrap();
        let encoded = serde_json::to_string(&stop).unwrap();
        assert!(encoded.contains("managed_browser_closed"));
        assert!(encoded.contains("capture_stop_drain_flush"));
        assert!(encoded.contains("sealed_segment_publication_sync"));
        assert!(encoded.contains("writer_usable"));
        assert!(!encoded.contains("managed_browser_closed_degraded"));
        assert!(!encoded.contains("failure_stage"));
    }

    #[test]
    fn projected_schema_is_additive_closed_and_does_not_change_required_fields() {
        let base =
            operation_input_schema(BrowserOperationKind::NavigatePage, &McpConfig::default())
                .unwrap();
        let required = base.get("required").cloned();
        let projected = projected_input_schema(Arc::clone(&base)).unwrap();
        assert_eq!(projected.get("required").cloned(), required);
        assert_eq!(
            projected.get("additionalProperties"),
            base.get("additionalProperties")
        );
        let response = &projected["properties"]["response"];
        assert_eq!(response["additionalProperties"], false);
        assert_eq!(response["properties"].as_object().unwrap().len(), 2);
        assert_eq!(
            response["properties"]["detail"]["enum"],
            serde_json::json!(["concise", "expanded", "full"])
        );
        assert_eq!(response["properties"]["inline_images"]["type"], "boolean");
        assert!(base["properties"].get("response").is_none());
        assert_no_references(&Value::Object(projected.as_ref().clone()));
    }

    #[test]
    fn projected_range_handle_schema_has_two_complete_discoverable_branches() {
        let schema = projected_input_schema(
            range_handle_input_schema(type_input_schema::<BrowserEventDetailRequest>().unwrap())
                .unwrap(),
        )
        .unwrap();
        let branches = schema["oneOf"].as_array().unwrap();
        assert_eq!(branches.len(), 2);
        assert_eq!(schema["additionalProperties"], false);
        let properties = schema["properties"].as_object().unwrap();
        for property in [
            "range",
            "range_handle",
            "clip",
            "filter",
            "selection",
            "focus_times",
            "response",
        ] {
            assert!(properties.contains_key(property), "missing {property}");
        }
        assert_eq!(branches[0], serde_json::json!({"required":["range"]}));
        assert_eq!(
            branches[1],
            serde_json::json!({"required":["range_handle"]})
        );
        assert_eq!(properties["range_handle"]["type"], "string");
        assert_eq!(
            properties["selection"]["oneOf"][0]["properties"]["mode"]["const"],
            "chronological"
        );
    }

    #[test]
    fn temporal_video_schema_is_closed_inlined_and_publishes_fixed_output_limits() {
        let schema = type_input_schema::<TemporalVideoGenerationRequest>().unwrap();
        let schema = Value::Object(schema.as_ref().clone());
        assert_no_references(&schema);
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            schema["properties"]["policy"]["enum"],
            serde_json::json!(["real_time", "model_optimized"])
        );
        let output = &schema["properties"]["output"];
        assert_eq!(output["additionalProperties"], false);
        assert_eq!(output["properties"]["max_width"]["minimum"], 2);
        assert_eq!(output["properties"]["max_width"]["maximum"], 1_920);
        assert_eq!(output["properties"]["max_height"]["minimum"], 2);
        assert_eq!(output["properties"]["max_height"]["maximum"], 1_080);
        assert_eq!(
            output["properties"]["max_encoded_bytes"]["maximum"],
            67_108_864_u64
        );
    }

    #[test]
    fn temporal_followup_schemas_require_exactly_one_range_or_handle() {
        let progressive_kinds = [
            ProgressiveEvidenceOperationKind::GenerateArtifacts,
            ProgressiveEvidenceOperationKind::GenerateRegionFilmstrip,
            ProgressiveEvidenceOperationKind::ListSourceFrames,
            ProgressiveEvidenceOperationKind::FetchSourceFrames,
            ProgressiveEvidenceOperationKind::PinResolvedRange,
            ProgressiveEvidenceOperationKind::QueryPinState,
            ProgressiveEvidenceOperationKind::UnpinResolvedRange,
        ];
        let mut schemas = progressive_kinds
            .into_iter()
            .map(|kind| {
                (
                    kind.as_str(),
                    range_handle_input_schema(generated_input_schema(kind.input_schema()).unwrap())
                        .unwrap(),
                )
            })
            .collect::<Vec<_>>();
        schemas.push((
            "query_browser_events",
            range_handle_input_schema(type_input_schema::<BrowserEventDetailRequest>().unwrap())
                .unwrap(),
        ));
        schemas.push((
            "generate_temporal_video",
            range_handle_input_schema(
                type_input_schema::<TemporalVideoGenerationRequest>().unwrap(),
            )
            .unwrap(),
        ));

        for (name, schema) in schemas {
            let branches = schema["oneOf"].as_array().unwrap();
            assert_eq!(branches.len(), 2, "{name}");
            assert_eq!(schema["additionalProperties"], false, "{name}");
            assert!(schema["properties"].get("range").is_some(), "{name}");
            assert_eq!(schema["properties"]["range_handle"]["type"], "string");
            assert_eq!(branches[0], serde_json::json!({"required":["range"]}));
            assert_eq!(
                branches[1],
                serde_json::json!({"required":["range_handle"]})
            );
        }
    }

    #[test]
    fn exact_resource_retrieval_schemas_do_not_gain_range_handles() {
        for kind in [
            ProgressiveEvidenceOperationKind::RetrieveArtifact,
            ProgressiveEvidenceOperationKind::RetrieveSourceFrame,
        ] {
            let schema = generated_input_schema(kind.input_schema()).unwrap();
            assert!(schema["properties"].get("range_handle").is_none());
            assert!(range_handle_input_schema(schema).is_err());
        }
    }

    #[test]
    fn response_schema_subschemas_are_object_form() {
        for include_video_roles in [false, true] {
            let schema = tool_response_schema(include_video_roles).unwrap();
            let schema = Value::Object(schema.as_ref().clone());
            assert!(
                schema["properties"]["result"].is_object(),
                "result subschema must be an object, got {}",
                schema["properties"]["result"]
            );
            assert_object_form_subschemas(&schema, "#");
        }
    }

    fn assert_object_form_subschemas(value: &Value, path: &str) {
        let Value::Object(object) = value else {
            return;
        };
        for (key, child) in object {
            let child_path = format!("{path}/{key}");
            match key.as_str() {
                "properties" | "$defs" | "definitions" => {
                    if let Value::Object(entries) = child {
                        for (name, subschema) in entries {
                            assert!(
                                subschema.is_object(),
                                "{child_path}/{name} must be an object-form schema, got {subschema}"
                            );
                            assert_object_form_subschemas(
                                subschema,
                                &format!("{child_path}/{name}"),
                            );
                        }
                    }
                }
                "oneOf" | "anyOf" | "allOf" | "prefixItems" => {
                    if let Value::Array(branches) = child {
                        for (index, subschema) in branches.iter().enumerate() {
                            assert!(
                                subschema.is_object(),
                                "{child_path}[{index}] must be an object-form schema, got {subschema}"
                            );
                            assert_object_form_subschemas(
                                subschema,
                                &format!("{child_path}[{index}]"),
                            );
                        }
                    }
                }
                "items" | "not" | "contains" | "propertyNames" => {
                    assert!(
                        child.is_object(),
                        "{child_path} must be an object-form schema, got {child}"
                    );
                    assert_object_form_subschemas(child, &child_path);
                }
                _ => assert_object_form_subschemas(child, &child_path),
            }
        }
    }

    #[test]
    fn response_schema_publishes_optional_range_handle() {
        let schema = tool_response_schema(true).unwrap();
        assert_eq!(
            schema["properties"]["range_handle"]["type"],
            serde_json::json!(["string", "null"])
        );
        assert!(
            !schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "range_handle")
        );
    }

    #[test]
    fn batch_schema_is_filtered_from_the_generated_complete_union() {
        let config = McpConfig::new(vec![CapabilityId::Control]).unwrap();
        let schema = operation_input_schema(BrowserOperationKind::Batch, &config).unwrap();
        let encoded = serde_json::to_string(schema.as_ref()).unwrap();
        for definition in BROWSER_OPERATION_REGISTRY {
            assert_eq!(
                encoded.contains(&format!("\"{}\"", definition.stable_name)),
                definition.batchable,
                "{} batch schema membership",
                definition.stable_name
            );
        }
        let steps = &schema["properties"]["steps"]["items"];
        assert_eq!(steps["type"], "object");
        assert!(steps.get("oneOf").is_none());
        assert!(steps.get("anyOf").is_none());
        assert_eq!(steps["properties"]["request"]["type"], "object");
        assert_eq!(
            steps["required"],
            serde_json::json!(["operation", "request"])
        );
        let operations = steps["properties"]["operation"]["enum"].as_array().unwrap();
        assert_eq!(
            operations.len(),
            BROWSER_OPERATION_REGISTRY
                .iter()
                .filter(|definition| definition.batchable)
                .count()
        );
    }

    #[test]
    fn published_operation_schemas_inline_all_local_references() {
        let config = McpConfig::default();
        for kind in BrowserOperationKind::ALL {
            let schema = operation_input_schema(*kind, &config).unwrap();
            assert_no_references(&Value::Object(schema.as_ref().clone()));
        }
    }

    #[test]
    fn activate_page_schema_keeps_the_target_optional() {
        let config = McpConfig::default();
        let schema = operation_input_schema(BrowserOperationKind::ActivatePage, &config).unwrap();
        let schema = Value::Object(schema.as_ref().clone());
        assert!(schema["properties"].get("target").is_some());
        assert!(
            schema["required"]
                .as_array()
                .is_none_or(|required| !required.iter().any(|field| field == "target"))
        );
    }

    #[test]
    fn published_viewport_schema_matches_runtime_bounds() {
        let config = McpConfig::default();
        let schema = operation_input_schema(BrowserOperationKind::SetViewport, &config).unwrap();
        let schema = Value::Object(schema.as_ref().clone());
        let override_variant = find_tagged_variant(&schema, "mode", "override").unwrap();
        let metrics = &override_variant["properties"]["metrics"];
        let properties = &metrics["properties"];
        for dimension in ["width", "height"] {
            assert_eq!(properties[dimension]["minimum"], 1);
            assert_eq!(properties[dimension]["maximum"], 10_000);
        }
        assert_eq!(properties["device_scale_factor"]["exclusiveMinimum"], 0.0);
        assert_eq!(properties["device_scale_factor"]["maximum"], 8.0);
        for mode in ["override", "preset", "clear"] {
            assert!(
                find_tagged_variant(&schema, "mode", mode).is_some(),
                "missing viewport mode {mode}"
            );
        }
        let preset = find_tagged_variant(&schema, "mode", "preset").unwrap();
        assert_eq!(
            preset["properties"]["preset"]["enum"],
            serde_json::json!([
                "responsive_small",
                "responsive_tablet",
                "responsive_desktop",
                "mobile_phone",
                "mobile_tablet"
            ])
        );
    }

    #[test]
    fn published_semantic_query_schema_is_bounded_and_complete() {
        let config = McpConfig::default();
        let schema = operation_input_schema(BrowserOperationKind::QueryPage, &config).unwrap();
        assert_eq!(schema["properties"]["max_matches"]["minimum"], 1);
        assert_eq!(schema["properties"]["max_matches"]["maximum"], 100);
        assert_eq!(schema["properties"]["max_matches"]["default"], 20);
        let encoded = serde_json::to_string(schema.as_ref()).unwrap();
        for value in ["role", "label", "text", "test_id", "exact", "contains"] {
            assert!(encoded.contains(&format!("\"{value}\"")), "missing {value}");
        }
        assert!(encoded.contains("scope"));
        assert!(encoded.contains("1024"));
    }

    #[test]
    fn published_snapshot_schema_accepts_qualified_document_scope() {
        let schema =
            operation_input_schema(BrowserOperationKind::SnapshotPage, &McpConfig::default())
                .unwrap();
        let document = &schema["properties"]["document"];
        let encoded = serde_json::to_string(document).unwrap();
        assert!(encoded.contains("main_document"));
        assert!(encoded.contains("frame"));
        assert!(encoded.contains("frame_key"));
        assert!(encoded.contains("attachment_generation"));
    }

    #[test]
    fn published_wait_schema_explains_unscoped_exact_text_semantics() {
        let config = McpConfig::default();
        let schema = operation_input_schema(BrowserOperationKind::Wait, &config).unwrap();
        assert_eq!(schema["properties"]["timeout"]["minimum"], 1);
        assert_eq!(schema["properties"]["timeout"]["maximum"], 120_000);
        assert_eq!(schema["properties"]["poll_interval"]["minimum"], 10);
        assert_eq!(schema["properties"]["poll_interval"]["maximum"], 5_000);
        let schema = Value::Object(schema.as_ref().clone());
        let text = find_tagged_variant(&schema, "condition", "text")
            .expect("wait schema contains the text condition");
        let fields = &text["properties"]["value"]["properties"];
        let locator = fields["locator"]["description"].as_str().unwrap();
        let match_mode = fields["match_mode"]["description"].as_str().unwrap();
        assert!(locator.contains("full document body text"));
        assert!(locator.contains("use a locator"));
        assert!(match_mode.contains("complete text in that scope"));
        assert!(match_mode.contains("contains"));
    }

    #[test]
    fn local_references_preserve_nested_constraints_and_site_annotations() {
        let schema = object_schema(serde_json::json!({
            "$defs": {
                "locator": {
                    "type": "object",
                    "required": ["reference"],
                    "properties": {"reference": {"type": "string"}}
                }
            },
            "type": "object",
            "properties": {
                "locator": {"$ref": "#/$defs/locator", "description": "target"}
            }
        }))
        .unwrap();
        let locator = &schema["properties"]["locator"];
        assert_eq!(locator["description"], "target");
        assert_eq!(locator["properties"]["reference"]["type"], "string");
        assert_eq!(locator["required"], serde_json::json!(["reference"]));
        assert_no_references(&Value::Object(schema.as_ref().clone()));
    }

    #[test]
    fn missing_and_cyclic_local_references_fail_closed() {
        assert!(
            object_schema(serde_json::json!({
                "type": "object",
                "properties": {"bad": {"$ref": "#/$defs/missing"}}
            }))
            .is_err()
        );
        assert!(
            object_schema(serde_json::json!({
                "$defs": {"cycle": {"$ref": "#/$defs/cycle"}},
                "type": "object",
                "properties": {"bad": {"$ref": "#/$defs/cycle"}}
            }))
            .is_err()
        );
    }

    fn assert_no_references(value: &Value) {
        match value {
            Value::Array(values) => values.iter().for_each(assert_no_references),
            Value::Object(object) => {
                assert!(!object.contains_key("$ref"));
                assert!(!object.contains_key("$defs"));
                assert!(!object.contains_key("definitions"));
                object.values().for_each(assert_no_references);
            }
            _ => {}
        }
    }

    fn find_tagged_variant<'a>(value: &'a Value, tag: &str, expected: &str) -> Option<&'a Value> {
        if value
            .pointer(&format!("/properties/{tag}/const"))
            .and_then(Value::as_str)
            == Some(expected)
        {
            return Some(value);
        }
        match value {
            Value::Array(values) => values
                .iter()
                .find_map(|value| find_tagged_variant(value, tag, expected)),
            Value::Object(object) => object
                .values()
                .find_map(|value| find_tagged_variant(value, tag, expected)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tool_response_schema_tests {
    use super::*;

    #[test]
    fn the_reply_envelope_names_exactly_the_fields_of_the_reply_type() {
        let compact = tool_response_schema(true).unwrap();
        let derived = derived_tool_response_schema();
        let names = |properties: &Value| {
            properties
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            names(&compact["properties"]),
            names(&derived["properties"]),
            "a field added to ToolResponse must be named in the compact envelope"
        );
        let required = |schema: &Value| {
            schema
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap().to_owned())
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            required(&compact["required"]),
            required(&derived["required"])
        );
    }

    #[test]
    fn the_reply_envelope_stays_small_and_keeps_the_video_roles_apart() {
        let stable = serde_json::to_string(&*tool_response_schema(false).unwrap()).unwrap();
        let video = serde_json::to_string(&*tool_response_schema(true).unwrap()).unwrap();
        // Paid once per tool: 52 tools at fourteen kilobytes each was most of the catalogue.
        assert!(
            stable.len() < 1_200,
            "reply envelope grew to {} bytes",
            stable.len()
        );
        assert!(!stable.contains("video"));
        assert!(video.contains("\"video\"") && video.contains("video_manifest"));
    }

    #[test]
    fn a_tool_that_lists_validates_with_an_empty_list_and_with_a_failure() {
        let schema = Value::Object((*tool_response_schema(false).unwrap()).clone());
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .unwrap();
        let reply = |mapped: crate::response::MappedResult| {
            crate::response::into_call_tool_result(mapped, &[])
                .unwrap()
                .structured_content
                .unwrap()
        };
        let profiles = reply(
            crate::response::map_lifecycle_result(
                "list_managed_profiles",
                Vec::<krometrail_core::ManagedProfileSummary>::new(),
            )
            .unwrap(),
        );
        assert_eq!(profiles["result"], serde_json::json!([]));
        let pages = reply(
            crate::response::map_operation_result(
                "list_pages",
                krometrail_core::BrowserOperationResult::ListPages(Box::default()),
            )
            .unwrap(),
        );
        assert_eq!(pages["result"], serde_json::json!([]));
        let failure = crate::response::visible_error(
            "list_managed_profiles",
            KrometrailError::new(
                ErrorCode::InvalidInput,
                NonEmptyText::new("fixture invalid input").unwrap(),
            ),
        )
        .structured_content
        .unwrap();
        assert!(failure["result"].is_object());
        for (name, value) in [
            ("an empty profile inventory", &profiles),
            ("an empty page list", &pages),
            ("a failed list", &failure),
        ] {
            if let Err(error) = validator.validate(value) {
                panic!("{name} does not validate against the advertised reply schema: {error}");
            }
        }
        // The envelope still refuses a result that is neither.
        let mut scalar = profiles.clone();
        scalar["result"] = serde_json::json!("text");
        assert!(validator.validate(&scalar).is_err());
    }

    #[test]
    fn a_range_handle_tool_advertises_the_full_range_by_reference() {
        let base = object_schema(serde_json::json!({
            "type": "object",
            "properties": {"range": {"type": "object", "properties": {"deep": {"type": "string"}}}},
            "required": ["range"],
        }))
        .unwrap();
        let schema = range_handle_input_schema(base).unwrap();
        let range = &schema["properties"]["range"];
        assert_eq!(range["type"], "object");
        assert!(range.get("properties").is_none());
        // No reply returns a complete range, so the text must send a caller to the handle and to
        // resolving again, and must never name a reply field to copy.
        let description = range["description"].as_str().unwrap();
        assert!(description.contains("pass `range_handle` instead"));
        assert!(description.contains("resolve_temporal_range again"));
        assert!(!description.contains("result.range") && !description.contains("copied"));
        assert!(schema["properties"].get("range_handle").is_some());
    }
}
