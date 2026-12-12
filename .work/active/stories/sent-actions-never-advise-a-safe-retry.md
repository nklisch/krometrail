---
id: sent-actions-never-advise-a-safe-retry
kind: story
stage: done
tags: [agent-ux, browser]
parent: null
depends_on: []
release_binding: 1.8.0
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# A reply to a state-changing action never says "retry: safe"

Found in the agent stress pass on 1.7.1.

A link click that did navigate came back as "interaction was dispatched but completion evidence is unavailable…
retry once… retry: safe". A failed `create_page` said retry was safe, and each retry opened another tab. A failed
`set_viewport` said the same. `retry: safe` promises that repeating the call cannot do harm; that holds for a read
and never for an action that may already have reached the page.

## Change

One rule at the response boundary: for every tool the operation registry declares state-changing, no error, warning
or error nested in the result carries `retry: safe`. It becomes `retry: never` with the recovery "the action may
already have reached the page: observe the current state (observe_live or inspect_page) before deciding whether to
act again". Inside a batch the rule applies to each state-changing step and to the batch's own error. Advice that
already names a recovery step (`after_recovery`) is kept, and read-only tools keep `safe`.

The rule is `KrometrailError::for_sent_action`; the boundary applies it in `make_retry_advice_honest`.

## Tests

- `browser::control::tests::a_sent_action_is_never_advertised_as_safe_to_repeat`
- `response::tests::a_reply_to_a_sent_action_never_says_retry_safe`

The final observation of a batch now carries the same retry advice as the
top-level warning after input. A regression test compares a batch ending in
a click with a read-only screenshot batch.
