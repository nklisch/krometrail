---
id: offscreen-browser-launch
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

# Keep agent browsers off the user's display by default

The launch display is independent of tab focus. The default uses modern headless
Chrome. Linux first probes WebGL 2 with ANGLE Vulkan in an isolated temporary
profile. A failed probe selects standard headless before loading the supplied
URL. Explicit choices also include standard headless, Gamescope's virtual
display, a private NCU desktop, and the user's visible desktop. NCU owns a
temporary Chromium profile and its desktop ID is the returned profile name.

Launch tests cover display isolation, profile validation and fallback after
an unsuccessful probe. No GPU model, absolute tool path or remote endpoint
is part of the contract.

One NCU run exceeded the 15-second endpoint timeout while other jobs were
running. The default readiness budget is now 20 seconds. Custom timeouts are
unchanged. The opt-in NCU test verified the desktop's own DevToolsActivePort
and deletion of its private Chromium profile on shutdown.

Cross-review found that each launch paid for a separate Chrome probe and
that fallback was invisible. The system launcher reuses the latest result
for the same executable for one minute, including a negative result. Start
and status now report effective_display in every detail tier. An attachment
has no managed launch mode. The tests cover cache expiry, executable changes
and display ownership. Headless launches request a 1440 by 900 window and
NCU launches request maximization. The browser keeps its own user agent.

NCU expires unclaimed desktops in an hour. Long sessions now use brief
non-forcing claims every 25 minutes. A permanent exclusive claim would
block handoff to native input. The renewal task is owned by the desktop,
stops on shutdown and respects the idle lifetime even when an abandoned
server keeps running. Simulated time covers renewal past an hour and the
idle cutoff. Two real claim-and-release cycles on the private desktop left
it unclaimed after each cycle.

Chrome still announced an 800 by 600 screen after increasing the headless
window. The screen and window now both request 1440 by 900. A local page
confirmed the screen dimensions. The launch test checks both headless modes.
