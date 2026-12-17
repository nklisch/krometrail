---
id: epic-a-grade-reliability-operational-doc-accuracy
kind: feature
stage: backlog
tags: [prose, infra, agent-ux]
parent: epic-a-grade-reliability
depends_on: [epic-a-grade-reliability-minimum-rust-gate, epic-a-grade-reliability-release-version-ownership, epic-a-grade-reliability-doctor-discovery-only, epic-a-grade-reliability-agent-result-delivery, epic-a-grade-reliability-page-selection-recovery]
release_binding: null
research_refs: []
research_origin: null
created: 2026-09-05
updated: 2026-09-05
---

# Align operational documentation with verified executable behavior

## Outcome and priority

Documentation must accurately describe compiler requirements, discovery side effects, release ownership, profile/page recovery, supported integrations, and model-visible results. Duplicated agent instructions also create maintenance noise.

- **Priority:** P3 — wave 4 of [epic-a-grade-reliability](epic-a-grade-reliability.md). Priority is proposed remediation order, not a release commitment.
- **Evidence status:** Documentation drift and duplicated instructions observed; runtime claims must follow completed fixes.
- **Origin:** Personal read-only repository review at `eb5b4656`, followed by the user's request to backlog the full path to a solid A (2026-09-05). References are point-in-time; revalidate before implementation.
- **Readiness:** Backlog scope and acceptance criteria, not an approved implementation design. Scope/design before delivery; no implementation or paid qualification is authorized by capture alone.

## Evidence

- docs/guide/troubleshooting.md — doctor and recovery guidance
- docs/reference/configuration.md — actual runtime controls
- docs/RELEASING.md — version ownership
- AGENTS.md and .agents/AGENTS.md — repeated independent-release paragraph
- docs/public/llms-full.txt — generated, never hand-edited

## Acceptance criteria

- [ ] Trace revised operational claims and command examples to the current executable/schema and completed fixes; distinguish intended foundation direction from implemented capabilities.
- [ ] Keep troubleshooting usable from an agent's observed symptom, including stale profile, missing selection, and success-only result delivery; do not instruct indiscriminate data-directory deletion.
- [ ] Remove duplicated independent-release instructions in both current instruction entry points without establishing a new competing source of truth.
- [ ] Update affected plugin skills/reference pages and regenerate generated documentation through bun run docs:build, never by hand.
- [ ] Review local links/examples and publication wording; do not claim uncollected platform/model evidence or imply future capabilities already exist.

## Implementation direction and boundaries

This item is for final reconciliation, not permission to defer essential contract docs out of their owning fixes.

Preserve evidence provenance, explicit gaps and uncertainty, authority revalidation, bounded processing, and the current-contract/no-hypothetical-compatibility discipline. Run the applicable production, boundary, failure-path, and integration tests; record actual results and unresolved limitations in this item.

## Related existing work

- `idea-profile-lock-fallback-or-recovery` — related authority/context, not an implicit blocking dependency.

## Additional attach-endpoint clarity evidence (2026-09-09)

During local Orogen mockup verification, Krometrail 1.7.0's MCP `attach_browser` schema described `endpoint` only as a string for a local Chromium endpoint. Supplying the reachable local HTTP debugging origin returned `browser_launch_failed` / `browser launch failed`, with recovery to check browser installation and profile. The same browser attached successfully when given its `webSocketDebuggerUrl` from `/json/version`. Chrome was 151.0.7922.137, launched on an isolated NCU desktop; no browser content or credentials are included here.

Correlation: `01414f95-98f1-49ed-958e-40652381fddf`; bounded diagnostic records showed `mcp.response.failed`, operation failure stage, and `mcp.request.completed` with failed outcome, but no actionable endpoint-format explanation. This does not establish that HTTP origins are supported or that an attachment implementation is defective. It establishes unclear endpoint guidance and misleading launch/profile recovery for this supplied endpoint. Small improvement: name the accepted WebSocket endpoint shape in the tool contract and return an endpoint-specific explanation for unsupported shapes. Workaround was local HTTP discovery followed by the returned browser WebSocket endpoint; original verification continued.

The same attached-browser session then reported `target_failed` / `created browser target could not be attached` from `create_page` for a local mock page (correlation `d60c61bf-34b4-4ff8-aa7c-642699ee8cfb`). A subsequent `list_pages` returned an empty result even though NCU pixels showed the requested page visibly open and rendered. Bounded diagnostic records showed a page discovered near the failure and attached just afterward; this is timing evidence, not proof of a root cause. The requested browser existed and the page rendered, so launch/attachment/observation outcomes should remain distinguishable in recovery guidance. Original task continued using native desktop observation/input and local browser document inspection rather than repeatedly creating tabs. No Krometrail fix is authorized by this report.
