---
name: krometrail
description: >
  Operate a local Chromium browser with Krometrail and inspect current or retained visual evidence.
  Use for browser navigation and interaction, structured page targeting, screenshots, viewport
  emulation, transient visual debugging, temporal storyboards, source frames, and browser events.
---

# Use Krometrail browser evidence

Follow the user's debugging direction. Use the MCP tool descriptions as the authority for arguments
and response schemas; a harness may prefix tool names with `krometrail`.

If tools are absent, read [setup and activation](references/setup.md). The plugin manages its exact
release binary. Do not install a separate binary merely because this skill loaded.

Modern tool discovery is paginated; legacy clients receive the complete catalogue in one response. Hosts must follow every `tools/list` `nextCursor`; discard old
pages/cursors after an MCP restart or capability change. Start/attach/status accept the same
response-detail preference. `stop_browser` and `list_managed_profiles` accept only omitted
arguments or `{}`; profile listing needs no active browser.

`resources/list` is intentionally empty: use exact URIs from tool results and resource templates.
Retained temporal evidence remains readable after browser stop in this process, subject to
retention. Range handles and retained-resource access do not survive MCP process restart.
Downloads additionally require their managed browser session to remain active. A plugin update
is not a reload of the current MCP process; verify identity in a fresh connection.

## Use the cheapest sufficient evidence

Krometrail defaults to concise, action-centric structured responses. Omit `response` for normal navigation
and interaction. The returned flat `targets` are ranked for immediate action and each contains one complete,
copyable generation-scoped reference. Explicit visual tools (`take_screenshot`, `observe_live`,
`temporal_debug_bundle`, `fetch_source_frames`, `generate_artifacts`, and `generate_region_filmstrip`) include
one bounded requested or primary image by default. Scroll, viewport changes, and page activation also include one
bounded viewport image by default because their structured projection can be stale after the action; other routine
actions remain pixel-light.

Request broader bounded semantic/page context only when concise output cannot answer the question:

```json
{"response":{"detail":"expanded"}}
```

Request the complete acquired structures only when their full rows or provenance are genuinely needed:

```json
{"response":{"detail":"full"}}
```

Pixels are independent of structured detail. Use `"inline_images":false` to suppress a visual tool's default
image, or `"inline_images":true` to request pixels from a routine operation that supports them:

```json
{"response":{"detail":"expanded","inline_images":true}}
```

Detail never changes action outcome, interaction identity, warnings, retained capture, range handles,
or canonical resource identities. Concise and expanded snapshot omission counts distinguish source
omissions from presentation omissions; neither projection pretends to be a complete snapshot tree.

1. Trust the live evidence returned by a successful state-changing operation for immediate
   confirmation. Its default concise response retains screenshot availability metadata and bounded current
   semantic outcomes without embedding image bytes. Request an inline image on the original action only when pixels are needed; do not take a
   redundant screenshot after every click, fill, key press, or navigation. Scroll and viewport-change responses already
   include one bounded viewport image by default when pixels are useful.
2. Use `observe_live` when an explicit fresh current-state observation is needed, or a narrower
   `inspect_page`, `snapshot_page`, or `take_screenshot` when only one part is needed.
3. Use `temporal_debug_bundle` or retained source evidence only for history, transient behavior,
   ambiguity, or a claim that the final state cannot establish.

These are distinct facts: post-operation evidence describes the operation's observation point;
`observe_live` describes a separately requested current point; retained source frames describe what
continuous capture stored over an interval. A successful action can still report degraded live
observation or retained-capture health. State those limits instead of treating them as action failure.

## Operate and target

### Where the browser runs

`start_browser` opens the browser off the user's screen unless asked otherwise. Choose with
`display`:

| `display` | What it is | Choose it when |
| --- | --- | --- |
| `headless_gpu` (default) | Headless Chrome requesting GPU acceleration. A failed Linux WebGL probe selects `headless`. The server reuses the last check for up to one minute. Start and status report `effective_display`. Check the page renderer when the actual GPU matters. | Almost always. |
| `headless` | Standard headless Chrome with browser-selected graphics. | Use the default graphics path without a GPU probe. |
| `ncu` | A real headed Chrome in a private native-computer-use desktop that Krometrail creates and removes. Temporary profile by default. | The task needs a real window: native dialogs, a file chooser, browser chrome, OS-level input. |
| `virtual_cpu` | Headed Chrome on private Xvfb with software rendering. | Sites that block headless Chrome. |
| `virtual` | A real headed Chrome on an invisible display (needs `gamescope`). | A headed browser without NCU. |
| `desktop` | A visible window on the user's own screen. | Only when the user asks to watch. |

```json
{"display":"ncu","initial_url":"http://127.0.0.1:8080/"}
```

With `display: "ncu"` the reply's profile identity is the id of the native-computer-use desktop
the browser runs in. Claim that desktop with your own native-computer-use connection to look at
the window or drive a native dialog. Krometrail briefly claims and releases an idle desktop
during long browser tasks, leaving native claims alone. An abandoned session can expire
after about a day without browser activity.
`stop_browser` removes the desktop.

For `virtual`, check `gamescope` in browser status for the device and any retry cause. Run
`krometrail doctor` for device IDs. Set `KROMETRAIL_VK_DEVICE` to a listed ID in the server
environment to prefer that GPU.

With a `browser_slot`, `start_browser` uses a temporary profile unless you name one.

### Shared signed-in profile (`agents`)

When a task uses a provider website that needs the user's account (for example Meshy, Tripo, or
another web-only service), reopen the shared `agents` reusable profile rather than attaching to the
user's personal browser:

```json
{"profile":{"reusable":{"name":"agents"}},"initial_url":"https://example.com"}
```

- Always pass `profile` explicitly if you also pass `browser_slot` (named slots default to a
  disposable temporary profile).
- Cookies and storage carry into `headless_gpu`, `headless`, `virtual_cpu`, `virtual`, and `desktop`. If a site
  behaves differently under `HeadlessChrome`, use `display: "virtual_cpu"` (real headed Chrome offscreen
  via Xvfb) with the named profile. Never use `display: "ncu"` with a reusable profile (NCU
  owns a disposable temporary profile).
- Protected profiles (enabled by default on `agents`) refuse `evaluate_page` and arbitrary JS wait
  conditions so no agent can read cookies or storage tokens; use `read_dom` (bounded DOM state,
  allowlisted safe attributes, and opaque image filename/UUID metadata), `snapshot_page`,
  `query_page`, `inspect_page`, `take_screenshot`, and text/semantic/element/navigation waits
  instead.
- Only one harness can hold `agents` at a time. If `start_browser` returns `profile_in_use`, check
  the holder named in the error (or `list_managed_profiles`), wait for it to finish, or report who
  holds it. Call `stop_browser` promptly when finished so other harnesses can use the profile.
- If the site redirects to sign-in or the session has expired, **do not attempt to sign in or ask
  for credentials**. Ask the user to run `krometrail profile open agents <url>` in their terminal,
  sign in, and close the Chrome window, then retry. Never read, print, or export cookies or
  credentials.

Never pick `desktop` to work around a failure of another choice. A headless page reports itself
as headless to sites, has no fine pointer or hover media, and shows no native dialogs; use `ncu`
when a page behaves differently for those reasons.

Each agent that works at the same time names its own browser with `browser_slot`, a short name
passed on every call from `start_browser` to `stop_browser`:

```json
{"browser_slot":"review-a","display":"headless_gpu"}
```

A slot has its own browser, selected page and interaction history, so one agent's `create_page`
or `stop_browser` never moves or ends another's. Calls without `browser_slot` share the default
slot. Without a slot, pass an explicit page `target` whenever another agent may be using the same
session: the selected page is shared.

To keep a visible managed Chrome window (`display: "desktop"`) available for the user to watch
without Krometrail switching foreground tabs, start it with:

```json
{"display":"desktop","focus":"preserve"}
```

The initial OS process launch may still surface Chrome. After launch, stay on one Chrome-visible tab
when possible: visible-page interactions do not activate the browser, while pointer work on a hidden
tab fails as `target_hidden` without stealing focus. `create_page` creates a background tab. Both it
and `select_page` change Krometrail's logical selection without switching Chrome's visible tab in
preserve mode. Use `activate_page {}` for a deliberate one-shot foreground of the logical selection,
or pass its optional `target` to foreground one named page. It waits for visible state and returns
live evidence, but does not change either the selected page or the immutable focus policy. Omit `focus`
or use `{"focus":"foreground"}` when the user wants automatic tab switching.

- Lifecycle/pages: `list_managed_profiles`, `start_browser`, `attach_browser`, `browser_status`,
  `stop_browser`, `list_pages`, `list_page_contexts`, `wait_for_page`, `create_page`, `select_page`,
  `activate_page`, `close_page`
- Current state: `inspect_page`, `query_page`, `snapshot_page`, `read_dom`, `take_screenshot`, `observe_live`, `evaluate_page`
- Context detail: `list_frames`, `list_page_assets`
- Navigation tools include `navigate_page`, `reload_page`, `go_back` and `go_forward`. On `navigate_page`, `timeout_ms` sets the server response deadline from 1 to 60000 ms. The default is 12000 ms. Try 30000 for a server that compiles on first load.
- Interaction: `click`, `fill`, `press_keys`, `select_option`, `hover`, `drag`, `scroll`,
  `upload_files`, `handle_dialog`, `wait`, `batch`
- Responsive state: `set_viewport` applies ergonomic presets or custom target-scoped metrics, or restores browser defaults
- Explicit local I/O: `read_clipboard`, `write_clipboard`, `list_downloads`, `wait_for_download`, `save_download`, `cancel_download`

In read-only `evaluate_page` expressions, prefer `querySelector`/`querySelectorAll` for DOM reads:
some DOM getters such as `document.getElementById` sit outside V8's side-effect-free allowlist, so
an expression containing them is refused as side-effecting even when it only reads.

After scrolling, `snapshot_page {"anchor":"viewport"}` ranks the targets currently on screen first;
the default `document` anchor keeps the whole-document ranking. On very large documents the
viewport-geometry pass may report an explicit geometry omission and fall back to document ranking.

Clipboard calls are explicit, managed-session only, bounded text operations. Krometrail preserves
focus and Chrome permission policy: it does not activate a page or grant clipboard permission. If a
call reports focus, secure-context, API, or permission failure, correct that browser state instead of
trying to bypass it. Clipboard content belongs only in the explicit request/result; do not copy it
into issue reports or diagnostics.

For a download-triggering action, call `list_downloads {}` first and keep its `cursor`, then trigger
the action and call `wait_for_download` with `after` set to that cursor (`terminal: true`, `timeout` up to
900000 ms). This avoids racing a fast download. Expand to `list_downloads` again when reconciling timeout or
cancellation. For small files (up to 64 MiB), you can read a completed download through its returned
`krometrail://local/...` resource URI while the managed browser session is active. For durable files or large
downloads (hundreds of MB, up to 4 GiB), call `save_download` with `download_id` and an absolute `output_path`
(optional `overwrite: true`): Krometrail streams the file to disk in constant memory, returns `size_bytes` and
`sha256`, and the saved file survives `stop_browser` and MCP exit. Attached browser sessions do not expose
clipboard or download authority.

`click` never retries itself and always reports `result.dispatched` (`"yes"`, `"no"`, or `"unknown"`), even on
failure. For irreversible or paid actions, pass a unique `"guard_key"` string: Krometrail records it durably on
disk before dispatching `mousePressed` and refuses any reuse (`click_guard_reused`, `dispatched: "no"`) across
replays, crashes, and restarts.

`take_screenshot` accepts optional `output_path` (absolute path, parent directory must exist) and `overwrite`
(default `false`) to write a JPEG or PNG atomically to disk and return `result.saved_file` (`output_path`,
`size_bytes`, `sha256`). Pass `response: {"inline_images": false}` when only the file on disk is needed.

`upload_files` accepts `"via_chooser": true` (with optional `"chooser_timeout_ms"`, 1..=30000, default 5000)
when a button opens a native file chooser and dynamically creates or removes its `<input type="file">`. It
intercepts the chooser via CDP, works in headless Chrome, attaches the validated local files, and reports
`chooser_mode` and `attached_file_count`.

`wait` supports condition waits (`element`, `text`, `semantic`, `navigation`, `page`, `network_quiet`) up to
15 minutes (`timeout` up to `900000` ms) with an optional `poll_interval` (default `500` ms), returning on the
match instead of requiring caller-side polling.

`browser_status {}` returns capture health, loss, retention pressure, cadence, selection, and page count.
Use `{"response":{"detail":"expanded"}}` to add page entries or `full` only for the complete acquired status.

Page-scoped requests default to the selected page unless their schema requires an explicit target.
Prefer `query_page` for routine targeting by accessible role/name, label text, rendered text, or
`data-testid`. The ergonomic default is exact, case-insensitive normalized text with at most 20
matches; request `contains`, case sensitivity, or a larger bounded limit only when needed. Branch on
the explicit `outcome`: proceed only with `unique`, narrow `ambiguous` or `truncated` queries, and
revise `no_match` queries. A descendant `scope` must be an exact current reference and excludes the
scope node itself. The default document is the current main document. When `list_frames` reports a
qualified same-origin/same-process frame, including a same-process `about:srcdoc` or `about:blank`
frame with an opaque origin inherited from its parent, pass its complete frame reference as the
`document` scope. Use `snapshot_page` with `response.detail: expanded` or `full` to inspect non-actionable content inside that frame; `query_page` returns only actionable references. Fresh opaque child URLs such as `data:` are not qualified, even under an opaque root.
Refresh after frame navigation. Cross-origin, out-of-process, stale, or indeterminate frame scope
fails explicitly; never retry it against main-document coordinates.

For an unnamed control whose visible identity is text in its surrounding row or card, add
`container_text` to a role query. The nearest semantic container (such as a list item, row, cell, group,
article, region, or label) decides the match when present. Without one, a bounded generic ancestor such
as a styled row or card `div` qualifies while its collapsed rendered text stays small; page-level wrappers
never qualify. Krometrail does not use geometric proximity. For example:

```json
{"query":{"kind":"role","role":"checkbox","container_text":{"value":"Buy milk","mode":"exact","case_sensitive":false}}}
```

On `no_match`, an `uncontained_match_candidates` count means the controls exist but none sits in a
qualifying container; narrow with `scope` or revise the container text.

On `no_match`, a `non_actionable_match_count` means the query text or name exists only on
non-actionable nodes in the acquired tree. Use `snapshot_page` to inspect that content; the count
does not provide an interaction reference.

Read [browser contexts and assets](references/browser-contexts.md) before work that reuses a named
profile, opens popups, enters frames, or diagnoses resource loading.

`query_page` returns exact generation-scoped references rather than persistent locators. Copy the
unique reference into an existing mutation tool; the action does not reevaluate the semantic query.
Prefer an actionable reference returned by the default concise `snapshot_page` response when examining
page structure or when semantic matching is insufficient. Request expanded context when surrounding
semantics matter, or full only for the complete acquired snapshot. Same-document snapshots preserve stable
node identities when possible; navigation, document replacement, target reattachment, or node removal
can make a reference stale. On `stale_reference`, request a fresh snapshot and retry once.

Valid locator shapes include:

```json
{"locator":{"kind":"element","value":{"kind":"css_selector","value":"button[data-testid='save']"}}}
```

```json
{"locator":{"kind":"element","value":{"kind":"reference","value":{"target_id":"<returned-target-id>","generation":1,"node_id":7}}}}
```

Copy all reference fields from one returned snapshot node; never invent or mix them. Krometrail
scrolls element targets into view before pointer dispatch. If a hidden/background page cannot be
activated automatically, call `activate_page` only when foregrounding is intended, then retry with a
fresh reference if the document changed. A `target_hidden` activation failure authorizes no input;
follow its returned recovery guidance.

`fill` defaults to replace mode. Use `Meta` for Command shortcuts and `Control` for Control shortcuts;
Krometrail dispatches modifier chords without inserting their printable character. Use named keys such
as `Enter` for activation.

For text waits, omitting `locator` scopes the match to the full document-body text. `match_mode:
"exact"` compares the complete text in that scope; use a locator for exact element text or
`match_mode: "contains"` for an unscoped substring.

For a control identified by role and accessible name, use the semantic wait condition so waiting
and targeting share the same query language. It observes the full acquired accessibility tree, so
it can also wait on non-actionable content such as toasts, status regions, and alerts. It is
satisfied by any matching node for `present` or by no matching nodes for `absent`; unlike
`query_page`, which returns actionable references, it remains reference-free, so follow it with
`query_page` before acting. Semantic waits poll no more often than once per 100 milliseconds. For
example:

```json
{"condition":"semantic","value":{"query":{"kind":"role","role":"button","name":{"value":"Save","mode":"contains"}},"presence":"present"}}
```

For routine CSS breakpoint/layout testing, start with the smallest responsive preset and expand only
when the task needs a wider surface:

```json
{"viewport":{"mode":"preset","preset":"responsive_small"}}
```

The responsive presets are `responsive_small`, `responsive_tablet`, and `responsive_desktop`; they
change CSS geometry without mobile or touch emulation. Use `mobile_phone` or `mobile_tablet` only when
testing mobile-layout/touch behavior. Mobile presets do not emulate a mobile user agent or claim full
device fidelity. Use custom metrics only for bespoke geometry:

```json
{"viewport":{"mode":"override","metrics":{"width":512,"height":768,"device_scale_factor":1.0,"mobile":false,"touch":false}}}
```

The result reports the materialized metrics, responsive/mobile intent, independently observed visual
and layout geometry, and at most one guidance item. Responsive desktop presets acknowledge the declared
layout geometry; their visual content width may be smaller when Chrome reserves a scrollbar. Mobile
presets acknowledge the visual viewport because page scale and viewport metadata govern that surface.
A layout-mismatch guidance item describes page layout rather than an application failure; the specific
missing-viewport-metadata guidance suggests adding page viewport metadata or using a responsive preset
for CSS-breakpoint testing. Clear with
`{"viewport":{"mode":"clear"}}` to restore browser defaults. A geometry change creates a new visual
epoch; do not compare pixels across incompatible epochs without declared normalization.

For `batch`, each step is `{"operation":"<standalone tool name>","request":{...}}`; the request object
uses the same arguments advertised by that standalone operation. For example:

```json
{"steps":[{"operation":"fill","request":{"locator":{"kind":"element","value":{"kind":"css_selector","value":"#query"}},"value":"krometrail"}},{"operation":"press_keys","request":{"locator":{"kind":"element","value":{"kind":"css_selector","value":"#query"}},"keys":["Enter"],"wait_for_navigation":true}}],"timeout":5000}
```

The outer page target applies by default. Response detail is also outer-batch only: nested step
`request` objects cannot contain `response`. Do not nest `batch` or include browser-lifecycle operations
as steps.

## Read a failure before acting on it

Every error and warning carries `retry`:

- `safe`: repeating the same call cannot do harm. Only reads say this.
- `after_recovery`: do what `recovery` says first (a fresh snapshot, `handle_dialog`, a running
  server), then retry.
- `never`: do not repeat the call as it is.

No reply to an action that changes the page (a click, a key press, a fill, a navigation, a new
tab, a viewport change) says `safe`. The action may already have happened. Call `observe_live` or
`inspect_page`, see what it did, then decide. Never repeat a click or a `create_page` because
its reply was incomplete.

Navigation replies say what happened:

- `http_status` in the result is the server's status for the page. A status of 400 or above comes
  with a `navigation_failed` warning and a `degraded` reply: the page shown is the server's error
  page, and it is still there to inspect.
- A page that could not load names Chrome's network error, for example
  `net::ERR_NAME_NOT_RESOLVED (the host name did not resolve)` or
  `net::ERR_CONNECTION_REFUSED (nothing is listening at that address)`. Fix the address or start
  the server; repeating the call unchanged gives the same answer.
- A server that does not answer within the navigation deadline (about twelve seconds) fails the
  navigation and the load is stopped; the page keeps what it showed before. A page whose document
  arrives quickly but keeps loading returns at once: use `wait` with a `navigation` or `semantic`
  condition for content that arrives later.
- An address that starts a download reports that, and the file is in `list_downloads`.
- When one page is stuck, `create_page` gives a working tab at once.

## Inspect retained time only when needed

- Compact interval: `temporal_debug_bundle`
- Artifacts: `generate_artifacts`, `generate_region_filmstrip`
- Optional video: use `generate_temporal_video` only when it is advertised and a still artifact or
  source-frame read cannot answer the interval question economically. `real_time` preserves bounded
  relative timing; `model_optimized` may hold meaningful states and gap slates longer. Treat those
  presentation holds as declared provenance, not additional observed time. When the user requests a
  video, or video materially helps a video-capable model inspect the behavior, generate it without an
  extra confirmation step.
- Source detail: `list_source_frames`, `fetch_source_frames`
- Full reads: returned `krometrail://evidence/...` resource links. For a compact bundle artifact,
  read its `manifest_uri` when the claim needs the full ordered source IDs, parameters, gaps, or
  normalization provenance; read the adjacent artifact URI when the rendered image is needed. Video
  results return local MP4 and manifest resource links. Read the MP4 when the host supports video input;
  read the manifest when exact presentation provenance matters.
- Browser context: `query_browser_events`. Its concise response retains bounded chronological event rows,
  `next_cursor`, gaps, and availability facts; page with the cursor or reuse the bundle `range_handle` rather
  than reconstructing ordered frame identifiers.
- Retention: `pin_resolved_range`, `query_pin_state`, `unpin_resolved_range`

Use `resolve_temporal_range` to turn a natural anchor (session-time range, interaction,
navigation, marker, wall clock, or source-frame pair) into a `range_handle` plus capture-quality
facts without generating artifacts or reading events — the cheap entry point when the question is
not yet visual. `temporal_debug_bundle` also returns a handle alongside its artifact and event
context. For follow-up artifact, region, source-frame, browser-event, pin-state, and advertised
video tools, pass the handle instead of copying the full resolved range:

```json
{"range_handle":"<returned-range-handle>"}
```

Those tools require exactly one of `range_handle` or `range`; keep every other argument required by
the tool schema. Pass the handle: no reply returns a complete resolved range (every detail level
bounds or omits its frame identities), so a `range` copied out of a reply is refused. `range` is
only for a complete value held from elsewhere. A handle is an immutable process-local convenience for the exact validated range.
It survives `stop_browser` while its retained frames remain available, but it does not survive a
plugin/MCP restart or session-data deletion. When a handle has expired or is unavailable, or on
`evidence_invalidated`, run `resolve_temporal_range` (or `temporal_debug_bundle`) again and use
the new handle.

`list_source_frames` pages long ranges: keep `selection` as `{"selection":"resolved_order"}` and
pass `offset` beside it at the top level of the request (`"offset": N`), following the returned
`next_offset` until it is absent; omitted counts state exactly what a page left out. `fetch_source_frames` stays exact — select specific frame ids discovered by listing. After an MCP process
restart, resolve the range again: a handle does not carry over, and no reply holds a complete `range` to copy. The handle never replaces artifact/video
manifest provenance, ordered frame IDs, gap checks, or canonical evidence resource links.

The bundle's first image is a storyboard whose tiles are placed where the picture changed, not
evenly in time. A tile whose reasons include `transient_state` shows something neither the first
nor the last frame shows (a flash, a toast, a half-rendered layout); `motion_extreme` is the
furthest reach of something that moved and came back (an overshoot). Parts of the page that never
stop moving (a spinner, a video, a canvas) are left out of that test, so they do not hide a rare
change. `generate_region_filmstrip` places its tiles the same way inside its region, and prints
each tile's position in the full source sequence. The views read up to 48 frames of the range to
choose from; on a longer range, narrow the window around the moment or ask for a
`difference_map` with `"sampling":"exhaustive"`, which marks every place and time that changed.

The temporal bundle defaults artifact work to the visual epoch containing its effective anchor while retaining
the complete resolved range and gaps. Use `{"epochs":"all"}` only when the investigation depends on a viewport,
orientation, or device-scale transition; direct `generate_artifacts` requests remain all-epoch. The default
response is a concise resource-and-provenance index with one primary compact handle/resource, exact
epoch/outcome/resource omission counts, and one primary inline image. Inspect that returned image directly;
use `{"response":{"inline_images":false}}` when only structured/resource evidence is needed. Use `expanded`
for compact handles/resources for every generated outcome, or use `full` when the
complete acquired generator, frame, and provenance structures are genuinely needed in the tool result. Otherwise follow the
returned canonical resource links for the exact artifact needed.

Video and manifest resources stay local by default. Reading them through Krometrail or handing a
returned local resource to the active model host is normal tool use; do not upload or forward them
through a separate external workflow unless the user explicitly authorizes it. Prefer a smaller
still artifact or targeted source read when it can answer the question, but do not let that preference
block a requested or useful clip. Treat manifests as potentially sensitive evidence because they
identify source frames, timing, gaps, and browsing-session artifacts. When reporting diagnostics,
never expose frame pixels, page content, raw FFmpeg input or stderr, or local executable paths.

Before relying on history, check `browser_status` capture state or the operation's capture warning.
Capture failure means current control may still work while new retained frames are unavailable. Dark,
partial, or otherwise degraded post-operation screenshots should be retried with `observe_live` after
the reported compositor boundary; if still degraded, use the returned diagnostic correlation rather
than guessing from the image.

Read [visual evidence semantics](references/evidence.md) before making a strong claim from a derived
artifact or an interval with capture gaps.

## Collect targeted diagnostics

Failed or degraded responses always include `diagnostics.correlation_id`; `diagnostics.log_path` is present
when logging was configured.
Use that exact private path from any working directory. Search only for the correlation identifier,
with a few surrounding lines if required; never read, paste, or attach the whole log.

```bash
rg -n -C 3 --fixed-strings '<correlation-id>' '<diagnostics.log_path>'
```

Report only bounded event names, stable error codes, failure stages, route/outcome, timestamps, and
the correlation identifier. Exclude browser content, form values, screenshots, raw CDP traffic,
secrets, tokens, cookies, headers, and unredacted URLs. Use `$report-krometrail-issue` when the user
wants a GitHub report prepared.

## Interpret conservatively

- Source frames are authoritative only within reported cadence, retention, and known capture gaps.
- Derived artifacts are deterministic but lossy and do not diagnose cause.
- Difference and motion measurements describe observed pixels, not whether behavior is defective.
- Browser events correlate with visual change; they do not prove causation.
- Follow provenance to the resolved range, ordered frames, omissions, gaps, parameters, and epochs.

When Krometrail launched the browser for the task, stop it when finished unless the user wants it left
running.
