---
id: recover-stalled-navigation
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

# Keep the tab usable after a slow response or navigation timeout

Navigation receives a separate response deadline of at least 12 seconds.
Ordinary commands retain their shorter deadline. On a navigation timeout,
issue Page.stopLoading on the same CDP session before returning the timeout.
Never replay the navigation. A WebSocket test withholds the response, checks
that one stop goes to the right tab and answers a subsequent frame tree read.
