---
title: Configuration reference
description: Current Krometrail data, storage, profile, and capture settings.
---

# Configuration reference

Krometrail currently has no user configuration file or browser-control command-line flags. Your agent selects browser launch or local attachment, profile, initial URL, executable, and endpoint through Krometrail's MCP browser tools.

## Environment variables

| Variable | What it changes |
| --- | --- |
| `KROMETRAIL_DATA_DIR` | Local recording, index, and managed-profile data root. |
| `KROMETRAIL_DISK_BUDGET_BYTES` | Positive global recording budget in decimal bytes. |
| `KROMETRAIL_PROFILE_ROOT` | Managed-browser profile directory. |
| `KROMETRAIL_VK_DEVICE` | First gamescope Vulkan device for `display: "virtual"`, in hexadecimal `vvvv:dddd` format. |

When these variables are absent, Krometrail uses the platform data directory and a 10 GB disk budget. An invalid disk-budget value prevents startup and reports the failing setting.

## Virtual display on Linux

For sites that require a headed browser, choose `display: "virtual_cpu"` with Xvfb installed on PATH.
It uses software rendering and skips Vulkan discovery and gamescope. It may lack hardware WebGL.

For `display: "virtual"`, NVIDIA requires an explicit device ID and is never an automatic retry.
Gamescope needs a recognized non-NVIDIA Vulkan driver manifest for automatic selection.
Run `krometrail doctor` to see the first preference and hardware devices in `vulkaninfo --summary` order.
Without that utility, gamescope requires an explicit preference and no alternate is available.
If gamescope exits with a Vulkan device creation error, Krometrail tries one distinct alternate.
Browser status includes the `gamescope` device and any first failure. If both attempts fail to create a
device, `browser_launch_failed` includes both Vulkan errors.

## Capture stride

A browser start or attach request can set `every_nth_frame` from 1 through 60. It defaults to 1.

This is a relative request to Chrome, not an exact frames-per-second setting. The value remains fixed for that browser session; start a new session to use another stride. Krometrail reports the requested stride separately from observed cadence and known capture gaps.

Higher values intentionally sample fewer frames. They do not hide queue drops, storage failures, visibility pauses, or other known losses.
