---
id: wait-for-active-ffmpeg-fixture
kind: story
stage: done
tags: [video, testing]
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# Wait for the active encoder before testing cancellation

Two parallel workspace test runs cancelled the process before it published
the directory whose cleanup the test verifies. The cancellation branch now
waits for the PID and working directory. The deadline branch gives the
fixture its normal startup budget against a one-minute hang. Both branches
check the original error codes and working directory cleanup. No encoder
behavior changes.
