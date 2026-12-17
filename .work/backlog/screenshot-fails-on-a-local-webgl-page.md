---
id: screenshot-fails-on-a-local-webgl-page
kind: story
stage: backlog
tags: [browser, screenshots]
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-11-12
updated: 2026-11-12
---

# take_screenshot fails on a local WebGL page

Reported from a Voxlar session (2026-11-12). Confirmed defect from the caller's side; cause not established.

**Operation.** Krometrail 1.6.3 with Chrome 151.0.7922.137. The agent opened a local self-contained page
(`file://`) that draws a three.js 0.180.0 WebGL scene with orbit controls and a sidebar of layer checkboxes. The page
loaded, and its layer controls answered queries.

**Expected:** `take_screenshot` returns an image of the page.

**Observed:**
- `take_screenshot` returned `screenshot_failed` twice (correlations `dafebbe6-269d-46e1-873b-1c620e9ac9ed` and
  `a3ef49aa-94b2-4a97-b046-3011bc373339`, both `failure_stage: operation`).
- `observe_live` returned no inline frame.
- A later `wait` returned `stale_reference` (`8fffc8d4-aabc-444a-bfca-dfc79f42c3c5`).

**Context.** Earlier the same day, the same page builder's output was screenshotted successfully in headless Chrome by
another job, so the failure may be intermittent or depend on the session's GPU or compositor state.

**Evidence.** Diagnostics log: `/storage/scratch/voxlar/gen-epic/scene-view/fix-krometrail/diagnostics/krometrail.log`.
The page itself is at `/storage/scratch/voxlar/gen-epic/scene-view/fix-scene.html`.

**Workaround used:** a native-computer-use owned desktop with software-rendered Chrome. Some of its intermediate frames
were black.
