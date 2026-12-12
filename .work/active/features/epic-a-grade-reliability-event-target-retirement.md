---
id: epic-a-grade-reliability-event-target-retirement
kind: feature
stage: done
tags: [browser, testing]
parent: epic-a-grade-reliability
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-09-05
updated: 2026-12-12
---

# Release browser-event capacity when page targets retire

Closing a tab now retires its exact generation before awaiting the event
writer. The writer gets up to 250 ms within any shorter operation or shutdown
deadline. Aborted batches release their reserved bytes, count unconfirmed rows
as loss and surface an incomplete shutdown. Failed page attachment also requests
closure of the newly allocated browser tab and disallows automatic replay.

The event pipeline test opens and drains 64 distinct pages with one permanent
page under a two-page limit. It verifies all final events, rejection of a third
live page, stale and duplicate closes and zero reserved bytes. Existing tests
cover failed and blocked writes. The page lifecycle test verifies cleanup of
the specific unattached target and preserves the original interaction ID.
