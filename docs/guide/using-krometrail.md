---
title: Use Krometrail with your agent
description: Ask a coding agent to reproduce, inspect, and verify transient browser behavior with Krometrail.
---

# Use Krometrail with your agent

Krometrail is most useful when the final screenshot is not enough.

Your agent can operate the browser normally and inspect the current page. Meanwhile, Krometrail records the controlled renderer. If the page flickers, shifts, reverses, or briefly shows the wrong state, you can ask the agent to look back at the interaction instead of trying to catch the moment manually.

## Start with the symptom

Describe what you saw in ordinary language. You do not need to name a Krometrail tool or know which artifact will help.

> Open `http://localhost:3000/settings` with Krometrail and reproduce the panel animation. The panel sometimes appears to move backward before it settles. Inspect what happened around the interaction and tell me which visible states appeared, in order.

Your agent may ask for permission before it launches or controls a browser. Krometrail intentionally follows your agent harness and operator approval policy.

## Useful requests

### A short-lived flash

> Use Krometrail to submit the form. The success state briefly flashes the wrong color. Inspect the temporal evidence around the submission, then show me the source frame where the wrong color appears.

### A layout jump

> Record the page while it loads. Check whether the main content shifts after the initial render, identify the affected region, and correlate it with any navigation or browser errors.

### Motion in one small area

> Reproduce the cart animation and inspect only the cart region as a filmstrip. I want to see whether the badge overshoots or reverses before reaching its final position.

### A canvas or game surface

> Use Krometrail while triggering the player movement. Inspect the visual timeline for a teleport or incorrect intermediate frame. Do not rely on DOM state—the problem is inside the canvas.

### Verify a fix

> Repeat the same interaction after my patch. Compare the visible sequence with the original symptom and verify that the transition is fixed, not just the final screenshot.

## What your agent does

A typical investigation is short:

1. **Work normally.** The agent starts a controlled browser, navigates, clicks, types, or scrolls. Recording begins with the browser session.
2. **Reproduce the symptom.** Tell the agent what looked wrong, especially when the final state appears correct.
3. **Inspect the interval.** The agent asks for evidence around the interaction or a selected time range.
4. **Zoom in when needed.** It requests a focused region or exact source frames rather than loading the entire recording.
5. **Fix and repeat.** The agent changes the application and verifies the same transition again.

These are choices, not mandatory stages. A current screenshot may be enough for a current-state question. Temporal evidence earns its keep when sequence and timing matter.

## Where the browser opens

By default the controlled browser opens no window on your screen. It runs headless with WebGL on your GPU, and falls back to software rendering when the GPU will not start. Nothing pops up while you work.

Ask for something else when the task needs it:

> Use a real browser window in a private desktop for this: I need the native file chooser to work.

> Show me the browser on my screen while you reproduce it.

The first runs a headed Chrome inside a private native-computer-use desktop (`display: "ncu"`), or on an invisible display (`display: "virtual"`). The second (`display: "desktop"`) is the only choice that opens a window on your own screen, and nothing falls back to it.

When several agents work at once, each names its own browser with `browser_slot`, so one agent's tabs and its stop never touch another's.

## Signed-in provider websites (shared agent profile)

When a provider website requires your account (for example Meshy, Tripo, or another web-only studio tool), use the shared `agents` reusable profile instead of attaching to your everyday Chrome. Every Krometrail harness on the machine (Claude Code, Codex, Antigravity) resolves named profiles to the same managed profile directory, so signing in once makes those sessions available to agents in every harness.

### Sign in once

Open the `agents` profile in a visible Chrome window from your terminal:

```bash
krometrail profile open agents
# or open directly to a provider URL:
krometrail profile open agents https://www.meshy.ai
```

Sign in to the sites you want agents to use, then close the browser window. The command holds the profile's exclusive lease while the window is open, launches Chrome without a remote-debugging port, and releases the profile cleanly when Chrome closes. When creating `agents`, session protection is enabled by default so `evaluate_page` and arbitrary JavaScript wait conditions cannot read cookies or storage tokens from the signed-in profile; toggle it anytime with `krometrail profile protect agents [--off]`. Krometrail never reads, prints, or exports cookies or credentials.

To inspect existing managed profiles and see whether any harness currently holds one:

```bash
krometrail profile list
```

### How agents reuse the profile

Ask your agent to use the `agents` profile (or it will select it when working with a signed-in provider website). Under the hood, the agent calls `start_browser` with:

```json
{"profile":{"reusable":{"name":"agents"}}}
```

Important details:

- Pass `profile` explicitly whenever `browser_slot` is also used — a named `browser_slot` without an explicit `profile` defaults to a disposable temporary profile whose cookies are deleted on stop.
- Cookies and storage from `krometrail profile open` carry into `headless_gpu`, `headless`, `virtual_cpu`, `virtual`, and `desktop`. If a provider site behaves differently under `HeadlessChrome` (or requires fine pointer/hover media), use `display: "virtual_cpu"` (offscreen headed Chrome under Xvfb, preserving the host keyring desktop identity) instead of `display: "ncu"` — NCU always creates a disposable temporary profile.
- Because `agents` enables session protection by default, `evaluate_page` and JavaScript page wait conditions are refused on it so no agent can lift cookies or storage tokens; use `read_dom` (bounded DOM state, safe allowlisted attributes, and opaque image filename/UUID metadata), `snapshot_page`, `query_page`, `inspect_page`, `take_screenshot`, and text/semantic/element/navigation waits instead.
- Only one harness or window can hold `agents` at a time. If another harness or `krometrail profile open` holds it, `start_browser` fails with `profile_in_use` naming the current holder (for example `claude-code (pid 12345)`), and `list_managed_profiles` reports the same holder so the agent can wait or report who holds it. Always call `stop_browser` when finished so other harnesses can reuse the profile.

### When a login expires

If a provider site redirects to a sign-in page or reports an expired session, the agent must stop and ask you to run `krometrail profile open agents <url>`, sign in again, and close the window. Agents never attempt to sign in on your behalf or inspect cookies or credentials.

## Test responsive and high-DPI layouts

Ask the agent to use `set_viewport` when a reproduction depends on explicit CSS dimensions, device pixel ratio, mobile layout, or touch emulation. The override belongs to one browser target and survives navigation and managed reconnects. Ask it to clear the override when the test is finished; clearing restores the browser's native metrics.

Changing viewport metrics starts a new observation geometry. Snapshot references from the earlier geometry must be reacquired before pointer actions, and retained frames report the effective device scale that applied when each frame was captured. This keeps source-frame coordinates and derived visual evidence interpretable across responsive-layout transitions.

## What the evidence means

Krometrail reorganizes recorded frames into still images an agent can inspect:

- **Before / during / after** gives a quick orientation around an interaction.
- **Storyboard** shows representative frames in chronological order.
- **Difference map** shows where pixels changed and roughly when; it does not explain why.
- **Region filmstrip** keeps a small area readable across several moments.
- **Motion history** highlights repeated movement or broad oscillation without claiming direction.
- **Source frames** are the underlying visual record behind every derived artifact.
- **Browser events** add nearby console, exception, navigation, and request context.

Generated artifacts are compact, lossy views. When a detail matters, ask the agent to inspect the source frames behind it.

## Ask for careful conclusions

A useful prompt tells the agent how to handle uncertainty:

> Inspect the temporal bundle around the last interaction. Describe the observed sequence, cite the relevant source frames, and tell me whether capture gaps limit the conclusion. Do not infer a cause from a difference map alone.

Known capture gaps are shown with the evidence. A gap means unseen behavior may have occurred; it does not prove the missing interval was stable.

## When to keep evidence

Old unpinned recording segments can be evicted when the local disk budget is reached. For a longer investigation, ask your agent to pin the relevant interval and unpin it when the work is complete.

## Finish the session

When Krometrail launched the browser for the task, ask your agent to stop it when finished unless you want the controlled session left open.
