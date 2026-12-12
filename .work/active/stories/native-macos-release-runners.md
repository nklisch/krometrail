---
id: native-macos-release-runners
kind: story
stage: done
tags: [release, testing]
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# Build and qualify on supported native macOS runners

GitHub declined the Apple Silicon job before checkout because its runner
image was unavailable. Without that binary the release cannot publish the
complete asset set. Use the hosted macOS 15 Apple Silicon image for the
release and both browser qualification workflows. Keep the Intel asset
on the Intel image so each staged executable can run its smoke test.

The distribution test parses the matrices and checks both native target
mappings and the two qualification jobs. It failed against the rejected
configuration. Dispatch the release workflow with the original tag to
retain the same source identity through build, checksums and publication.
