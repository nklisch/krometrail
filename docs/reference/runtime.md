---
title: Command reference
description: Commands provided by the installed Krometrail binary.
---

# Command reference

Krometrail provides five command-line entry points:

| Command | What it does |
| --- | --- |
| `krometrail --version` | Prints the installed version. |
| `krometrail --help` | Lists the available command surface. |
| `krometrail doctor` | Finds local Chrome and Chromium installations without launching a browser, reports this binary's version, and warns if a newer local install or older active plugin is detected. Returns a structured `browser_not_found` error when no browser is available. |
| `krometrail profile open [NAME] [URL]` | Opens a named reusable managed profile (default: `agents`) in a visible Chrome window without a remote-debugging port so you can sign in once and close the window cleanly. Supports `--protect-session` (default when initializing `agents`) and `--allow-evaluate`. |
| `krometrail profile protect [NAME] [--off]` | Enables or disables session protection (`evaluate_page` and JS wait refusal) on a reusable managed profile without launching Chrome. |
| `krometrail profile list` | Lists reusable managed profile names, session-protection status, and whether each is idle or held by a live process, without exposing paths or contents. |
| `krometrail mcp` | Serves Krometrail to an MCP client over standard input and output until the client disconnects or the process stops. |

## `doctor`

Use `doctor` as the terminal health check for browser discovery and installation freshness:

```bash
krometrail doctor
```

It does not launch a browser, change a profile, or start recording. Doctor never
initializes, reclaims, validates, or reads recording storage or recording
configuration: an unusable data directory or an invalid recording setting
cannot block discovery. It also prints this binary's version and performs a
read-only check against local plugin version stores so a stale standalone binary
or stale harness plugin is visible immediately. Diagnostic logging stays on and
stays best effort: discovery is appended to the data directory's diagnostics log
when that location is writable, and an unwritable location only produces a
warning on standard error.

## `profile`

Use `profile open` to sign into provider websites once in a shared reusable
managed profile:

```bash
krometrail profile open agents
krometrail profile open agents https://example.com
krometrail profile list
```

`profile open` resolves the exact same profile root as `krometrail mcp`
(`KROMETRAIL_PROFILE_ROOT`, or `<data_dir>/browser-profiles`), acquires the
profile's exclusive advisory lease, launches a visible Chrome window without a
remote-debugging port, and releases the lease after Chrome closes. While open,
any harness trying to use the same profile receives `profile_in_use` naming the
holder. Krometrail never reads, prints, or exports cookies or credentials.

## `mcp`

An MCP client starts this command for you:

```text
krometrail mcp
```

It is not an interactive terminal command. Standard output is reserved for MCP protocol messages.
Krometrail writes bounded private diagnostics under its platform data directory and returns the log
path plus a correlation identifier on failed or degraded MCP calls. Standard error is reserved for
startup failures that occur before file diagnostics are available.

The same stdio command supports MCP `2026-07-28` discovery and initialization at
`2025-11-25` or `2025-06-18`. Modern tool discovery is paginated; follow every `nextCursor`.
Legacy versions receive the complete catalogue in one response.

The MCP server gives an agent:

- managed browser launch or explicit local attachment;
- page navigation, inspection, interaction, and current screenshots;
- continuous recording during the controlled session;
- temporal bundles, storyboards, difference maps, filmstrips, motion history, and source frames;
- nearby console, exception, navigation, and request metadata;
- local retention and pinning of important intervals.

The server owns at most one active browser session. A Krometrail-managed browser closes when the session or MCP transport ends; an externally owned browser is detached rather than closed.

See [Manual MCP configuration](../guide/mcp-configuration.md) to connect a standalone binary.
