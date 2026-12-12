---
id: tool-catalogue-size
kind: story
stage: done
tags: [agent-ux]
parent: null
depends_on: []
release_binding: 1.8.0
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# The tool catalogue costs a fifth of what it did

Measured in the agent stress pass on 1.7.1, over the wire with the legacy single-response listing: 52 tools,
868,204 bytes.

| Part | 1.7.1 | Now |
| --- | ---: | ---: |
| Whole catalogue | 868,204 B | 160,454 B |
| Reply (output) schemas, all tools | 723,295 B | 53,223 B |
| One reply schema | 13,909 B | 1,023 B |
| Argument (input) schemas, all tools | 197,572 B | 106,449 B |
| `pin_resolved_range` arguments | 10,551 B | 856 B |
| `list_source_frames` arguments | 11,670 B | 1,975 B |

(The "now" column was measured before `browser_slot` was added to every tool, which adds about 170 bytes a tool.)

## What changed

- **A list is a valid result.** The envelope allows `result` to be an object or an array: `list_pages` and
  `list_managed_profiles` return an array, and an object again when they fail.
- **One compact reply envelope.** Every tool advertised the full derived schema of the reply type: each error code,
  image kind and resource field, repeated 52 times, for a value a caller reads and never writes. Tools now advertise
  an envelope that names each field and its type. `schema::tool_response_schema_tests` keeps it aligned with the
  type: the field names and required list must equal the derived schema's.
- **The resolved range by reference.** Seven follow-up tools spelled out the complete resolved range beside
  `range_handle`, about ten kilobytes each. They now name `range` without its structure and direct a caller to
  `range_handle`, and to resolving again when a handle has expired, because no reply returns a complete range.
  The value is still accepted and strictly validated.
- **Text arguments say what to supply.** The description of every text argument was the internal comment of the
  validated-string type ("…prevents an error boundary from emitting an empty explanation…"), 300 times in the
  catalogue. It is now "Text that must not be empty or only whitespace."

## Tests

- `schema::tool_response_schema_tests::the_reply_envelope_names_exactly_the_fields_of_the_reply_type`
- `schema::tool_response_schema_tests::the_reply_envelope_stays_small_and_keeps_the_video_roles_apart`
- `schema::tool_response_schema_tests::a_range_handle_tool_advertises_the_full_range_by_reference`
- The registry sweep's plausibility floor for advertised enum cases moved from 400 to 300, because the resolved
  range's enums left the advertised schemas.
- `tests/support/mcp_process.rs` shrinks the paused-output pipe to its minimum, so the transport tests that need a
  response too large to write no longer depend on the catalogue being large.

## Left

Arguments that have one sensible value and are still required (`take_screenshot` `target` and `format`, `wait`
`timeout` and `poll_interval`, the bundle's `retention`, `capture_gaps`, `caller_markers` and `orientation`, the
`limits` object of the source-frame tools). `generate_artifacts` is still 19 KB of arguments.
