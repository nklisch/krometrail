# Browser contexts, reusable profiles, and page assets

Use the smallest context surface that answers the task, then expand only when navigation crosses a
page, frame, or resource boundary.

- Call `list_managed_profiles` before launch when prior login or site state may matter. Results are
  reusable profile identities plus an `in_use` flag, a privacy-bounded `holder` identity when held
  (for example `claude-code (pid 12345)`), and `protected: true` when session protection disables
  `evaluate_page` and JS wait conditions (use `read_dom` for bounded safe DOM state, attributes,
  and opaque image metadata on protected profiles); they never expose profile paths or contents.
  Omitted launch profile selection keeps the ergonomic reusable `default` profile when no
  `browser_slot` is passed (named `browser_slot` calls default to `temporary` unless `profile` is
  explicitly provided). Use the shared `agents` reusable profile
  (`{"profile":{"reusable":{"name":"agents"}}}`) for provider websites that rely on the user's
  signed-in session across harnesses (or add `"display":"virtual_cpu"` if a site behaves differently
  under `HeadlessChrome`), a temporary profile for isolation, and attach only when the user
  explicitly needs an already-running debug-enabled browser. If a login has expired, ask the user to
  run `krometrail profile open agents <url>`, sign in, and close the window; never try to log in or
  read cookies or credentials.
- Use `list_page_contexts` to take a page cursor before an action that may open a popup, then call
  `wait_for_page` with that cursor. Supply the opener's Krometrail target ID when unrelated pages
  must not satisfy the wait. These tools do not activate or focus a page.
- Call `list_frames` only when the relevant content is inside an iframe. Main-document and qualified
  same-origin/same-process entries may be inspected, including a same-process `about:srcdoc` or
  `about:blank` frame that inherits an opaque origin from its opaque parent; a fresh opaque child URL
  such as `data:` is not same-origin-qualified. Cross-origin, out-of-process, stale, and indeterminate
  entries fail explicitly. Refresh the inventory after frame navigation. Never retry a
  failed frame action against main-document coordinates. Pass a qualified frame as `document` to
  `snapshot_page` for non-actionable semantic inspection, or to `query_page` when discovering an
  actionable reference.
- For an unnamed control whose visible identity comes from its row, card, or other bounded ancestor,
  use a role query with `container_text`. This is a semantic ancestor relationship, not a spatial-nearness
  heuristic; bounded generic row/card wrappers qualify while page-scale ancestors never do. Narrow
  ambiguous outcomes before acting.
- Call `list_page_assets` when resource identity, kind, timing, or browser-disclosed sizes can explain
  a layout or loading issue. Concise output gives counts by kind plus a small representative row set;
  request `expanded` for more rows or `full` for the complete acquired inventory. Acquisition is capped
  at 256 entries, reports source and presentation omissions separately, strips URL query/fragment data,
  and never contains headers, bodies, cookies, raw URLs, or local paths.

Prefer semantic queries and exact returned node references inside a supported document scope.
Frame, page, and node references are generation-scoped evidence, not durable locators.
