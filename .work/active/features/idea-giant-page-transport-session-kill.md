---
id: idea-giant-page-transport-session-kill
kind: feature
stage: done
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-07-23
updated: 2026-12-12
tags: [cdp, bug]
---

# Keep control when a large page would overflow a full tree response

The dense table fixture worked with 16,008 elements and dropped the shared CDP
connection at 24,008. A cheap DOM counter screens small pages. For larger
renderers inspect the attached document before requesting the full accessibility
tree or layout. Above 16,384 live elements, return a bounded observation error
with alternatives. Page control, evaluation, recording and screenshots stay
available. A frame-only accessibility request can still inspect a smaller frame.

The regression checks the large page issues neither serialization request and
a later small page succeeds even with old nodes in the renderer count. The
element count is a heuristic. Very large text or changes during acquisition can
still exceed the transport limit.

An independent local Chrome 151 WebSocket read measured a single accessibility
frame of 15,646,032 bytes at 2,000 rows and 23,505,407 bytes at 3,000 rows.
The latter exceeds the transport's default 16 MiB frame limit. The layout
responses measured 1,873,821 and 2,842,807 bytes respectively. The preflight
allows 1 KiB per element. It avoids the failed connection before reconnection
is necessary and does not explain every subsequent reconnect failure.
