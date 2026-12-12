---
id: independent-mcp-browser-slots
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

# Keep independent browser owners on one MCP server

An optional browser_slot name routes lifecycle and control calls to an
independent owner. Each has a separate lifecycle lock, browser, selected page
and snapshot memory. Named starts default to temporary profiles. Resource
requests use the actual session ID. Process shutdown closes every owner.
A slot is a routing key, not an access boundary for retained evidence.

The concurrent owner test covers independent start, duplicate rejection,
stopping one browser without disturbing the other and shutdown of all slots.
A two-browser MCP run read the other page and returned to the original one
after stopping the second browser.

The server advertises slot routing once during initialization. The MCP routing
test starts two slots with separate capture strides, stops one, reads the other
and confirms that the unnamed owner remains empty.
