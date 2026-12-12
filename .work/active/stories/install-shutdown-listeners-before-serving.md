---
id: install-shutdown-listeners-before-serving
kind: story
stage: done
tags: [mcp, testing]
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# Install shutdown listeners before the first MCP reply

The release test interrupted a cold tools/list response and observed an
unsuccessful exit without the interrupted-delivery diagnostic. A listener
installed from a spawned task can be scheduled after the first write.
Register both Unix signals before entering the transport. The existing
cold_opening_write_is_bounded_and_interrupted_delivery_is_not_safe_to_replay
test covers the first byte followed by EOF and by SIGTERM. Both must
report the interrupted response and direct callers to inspect the result.
