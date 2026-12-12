---
id: recover-crashed-renderer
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

# Reload a crashed renderer in the original tab

A browser crash notification marks only its attached tab. Operations on that
renderer direct the caller to reload. An explicit reload skips the old document
read and marker, then checks the new renderer before clearing the failure.
The lifecycle test verifies that the first recovery command is Page.reload,
that cache bypass survives, and that selection stays on the same tab.

Chrome can also hang on a diagnostic URL without issuing the crash event.
On explicit reload, a timed-out renderer probe and a matching diagnostic
target allow a new document via about:blank and the last committed URL.
This can add history entries. Tests verify the URL sequence and that a
slow ordinary document never takes this route. Real Chrome recovered the
fixture's title on the original target after chrome://crash.
