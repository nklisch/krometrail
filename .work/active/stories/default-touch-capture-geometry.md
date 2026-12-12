---
id: default-touch-capture-geometry
kind: story
stage: done
tags: [browser, testing]
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-09-30
updated: 2026-12-12
---

# Default touch capability prevents capture geometry acquisition

During delivery of `attached-local-mock-page-not-listed`, an explicitly owned
NCU 0.4.0 desktop running Chrome 151.0.7922.137 reported default
`navigator.maxTouchPoints = 10`, without a Krometrail viewport override.
Direct CDP evaluation returned valid layout dimensions, scale, and viewport-meta
presence, with and without `throwOnSideEffect`. The `decode_effective_viewport`
branch for `declared: None` rejects any observed touch capability as “browser
did not clear touch emulation”. Capture geometry therefore fails before
screencast startup. The discovery story isolates that failure from page control;
it does not change viewport acknowledgement/clear semantics.

Disabling touch emulation leaves native touch available. Report it in the
effective viewport, and require touch capability when explicitly enabling it.
A failed rollback invalidates old references, keeps the selection and observes
actual geometry before capture resumes.

The viewport tests cover native counts zero, one and ten. Session tests exercise
recording startup, a failed apply and failed rollback, then clear on the same tab.

Cross-review identified a missed failure when a non-touch host stays in
mobile emulation. Sample the native touch count before enabling emulation,
keep it across mobile presets for that attachment and compare it on clear
or a desktop override. An unavailable baseline remains unknown. Tests
distinguish a native single point from a stuck single point on 0- and
10-point devices. The attachment change clears any old baseline.
