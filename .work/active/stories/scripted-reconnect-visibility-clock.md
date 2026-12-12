---
id: scripted-reconnect-visibility-clock
kind: story
stage: done
tags: [browser, testing]
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# Make the visibility timeout test independent of machine load

In a parallel workspace run, the scripted viewport restoration could exhaust
the short attempt before the optional visibility read even ran. The test now
uses Tokio's paused clock for its simulated delays. The 20 ms attempt budget,
target identity, visibility and capture assertions all stay in place.
