use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    NonEmptyText, ObservationContext, Result, error::invalid, validation::delegate_json_schema,
    validation::deserialize_validated,
};

use super::PageSelection;

pub const DEFAULT_READ_DOM_LIMIT: u16 = 32;
pub const MAX_READ_DOM_LIMIT: u16 = 100;
pub const DEFAULT_READ_DOM_DEPTH: u8 = 6;
pub const MAX_READ_DOM_DEPTH: u8 = 12;
pub const MAX_READ_DOM_SELECTOR_BYTES: usize = 1024;
pub const MAX_READ_DOM_TOTAL_NODES: usize = 512;
pub const MAX_READ_DOM_TEXT_BYTES: usize = 512;
pub const MAX_READ_DOM_ATTR_BYTES: usize = 256;
pub const MAX_READ_DOM_FILENAME_BYTES: usize = 128;
pub const MAX_READ_DOM_POSITIONAL_SELECTOR_BYTES: usize = 512;

/// Closed allowlist of safe element attributes returned by `read_dom`.
///
/// Attributes that can carry URLs, signed tokens, raw form values, or arbitrary page data
/// (`src`, `href`, `value`, `style`, arbitrary `data-*`) are deliberately excluded.
pub const READ_DOM_SAFE_ATTRIBUTES: &[&str] = &[
    "role",
    "aria-checked",
    "aria-disabled",
    "aria-busy",
    "aria-selected",
    "aria-pressed",
    "aria-expanded",
    "aria-label",
    "data-disabled",
    "data-state",
    "data-name",
    "data-testid",
    "data-image-upload-trigger",
    "type",
    "alt",
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReadDomRequest {
    pub target: PageSelection,
    pub selector: NonEmptyText,
    pub limit: u16,
    pub max_depth: u8,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadDomRequestWire {
    #[serde(default)]
    #[schemars(default)]
    target: PageSelection,
    /// CSS selector passed to `document.querySelectorAll`.
    selector: String,
    /// Maximum number of top-level matched elements returned in DOM order (1..=100, default 32).
    #[serde(default = "default_read_dom_limit")]
    #[schemars(default = "default_read_dom_limit", range(min = 1, max = 100))]
    limit: u16,
    /// Maximum descendant depth below each matched element (0..=12, default 6).
    #[serde(default = "default_read_dom_max_depth")]
    #[schemars(default = "default_read_dom_max_depth", range(min = 0, max = 12))]
    max_depth: u8,
}

delegate_json_schema!(ReadDomRequest => ReadDomRequestWire);

const fn default_read_dom_limit() -> u16 {
    DEFAULT_READ_DOM_LIMIT
}

const fn default_read_dom_max_depth() -> u8 {
    DEFAULT_READ_DOM_DEPTH
}

impl ReadDomRequest {
    pub fn new(
        target: PageSelection,
        selector: impl Into<String>,
        limit: u16,
        max_depth: u8,
    ) -> Result<Self> {
        let raw = selector.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_READ_DOM_SELECTOR_BYTES {
            return Err(invalid(
                "read_dom selector must be non-empty and at most 1024 bytes",
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(invalid(
                "read_dom selector must not contain control characters",
            ));
        }
        if limit == 0 || limit > MAX_READ_DOM_LIMIT {
            return Err(invalid("read_dom limit must be between 1 and 100"));
        }
        if max_depth > MAX_READ_DOM_DEPTH {
            return Err(invalid("read_dom max_depth must be between 0 and 12"));
        }
        Ok(Self {
            target,
            selector: NonEmptyText::new(trimmed.to_owned())
                .map_err(|_| invalid("read_dom selector must be non-empty"))?,
            limit,
            max_depth,
        })
    }
}

impl<'de> Deserialize<'de> for ReadDomRequest {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        deserialize_validated(deserializer, |wire: ReadDomRequestWire| {
            Self::new(wire.target, wire.selector, wire.limit, wire.max_depth)
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReadDomElement {
    pub tag: String,
    pub selector: String,
    pub text: String,
    pub visible: bool,
    pub checked: Option<bool>,
    pub disabled: bool,
    pub complete: Option<bool>,
    pub natural_width: Option<u32>,
    pub attributes: BTreeMap<String, String>,
    pub image_filename: Option<String>,
    pub image_task_id: Option<String>,
    pub children: Vec<ReadDomElement>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReadDomResult {
    pub context: ObservationContext,
    pub matched_count: u32,
    pub returned_count: u32,
    pub truncated: bool,
    pub omitted_nodes: u32,
    pub elements: Vec<ReadDomElement>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_dom_request_applies_defaults_and_rejects_out_of_bounds_inputs() {
        let req: ReadDomRequest =
            serde_json::from_value(serde_json::json!({"selector": " [data-testid='slot'] "}))
                .unwrap();
        assert_eq!(req.selector.as_str(), "[data-testid='slot']");
        assert_eq!(req.limit, DEFAULT_READ_DOM_LIMIT);
        assert_eq!(req.max_depth, DEFAULT_READ_DOM_DEPTH);
        assert_eq!(req.target, PageSelection::Selected);

        assert!(
            serde_json::from_value::<ReadDomRequest>(serde_json::json!({"selector": ""})).is_err()
        );
        assert!(
            serde_json::from_value::<ReadDomRequest>(
                serde_json::json!({"selector": "div", "limit": 0})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ReadDomRequest>(
                serde_json::json!({"selector": "div", "limit": 101})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ReadDomRequest>(
                serde_json::json!({"selector": "div", "max_depth": 13})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<ReadDomRequest>(serde_json::json!({"selector": "div\nspan"}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<ReadDomRequest>(
                serde_json::json!({"selector": "div", "extra": true})
            )
            .is_err()
        );
    }
}
