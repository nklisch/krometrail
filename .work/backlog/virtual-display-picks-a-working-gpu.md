---
id: virtual-display-picks-a-working-gpu
kind: feature
stage: backlog
tags: [browser, display, linux, reliability]
parent: null
depends_on: []
release_binding: null
research_refs: []
research_origin: null
created: 2026-12-17
updated: 2026-12-17
---

# The virtual display starts on a GPU that works

`display: "virtual"` (gamescope) failed before Chrome started on a workstation with an NVIDIA card and an integrated
AMD GPU: gamescope reported `vkCreateDevice failed (-3)` on the default NVIDIA device, and krometrail answered
`browser_process_terminated`. Three reruns passed when gamescope was told to prefer the integrated AMD device
(`gamescope --prefer-vk-device 1002:164e`). Reported from Idea Printer's Meshy lane on krometrail 1.9.0, where the virtual
display is the default because the site's bot check blocks headless.

## What becomes true

- When gamescope fails to create its Vulkan device, krometrail retries once on the next Vulkan device the machine
  lists, says which device it used, and reports the first failure's cause. No preference is hard-coded.
- An explicit setting picks the device for a machine whose default is known to fail; `krometrail doctor` names the
  devices it found and which one the virtual display would use.
- A failure on every device is reported as gamescope's own error, not `browser_process_terminated`.
