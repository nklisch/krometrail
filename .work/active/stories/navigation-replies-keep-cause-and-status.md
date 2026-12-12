---
id: navigation-replies-keep-cause-and-status
kind: story
stage: done
tags: [browser, agent-ux]
parent: null
depends_on: []
release_binding: 1.8.0
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# Navigation replies keep the network cause and the HTTP status

Found in the agent stress pass on 1.7.1.

## What an agent met

- Connection refused, a host name that does not resolve, an expired certificate and a redirect loop all returned
  `navigation_failed: browser rejected page navigation`. Chrome's own error was read and dropped.
- A server that took longer than the command deadline returned "browser rejected or could not complete the page
  observation command" although the page was still loading and arrived a second later.
- A navigation that became a download returned `navigation_failed` with no word about the download, which had
  completed.
- A page that answered HTTP 500, 503 or 404 returned `succeeded` with no status anywhere.

## Change

- A load failure carries Chrome's error name and a plain reading of it, for example
  `browser could not load the page: net::ERR_NAME_NOT_RESOLVED (the host name did not resolve)`. Only the exact
  `net::ERR_NAME` shape is passed on, so page-influenced text cannot reach a caller. Retry advice is
  `after_recovery`.
- A navigation that met its deadline says the server did not answer and that the load was stopped.
- A navigation that became a download says so and points at `list_downloads`.
- A committed navigation reports `http_status` in its result (read from the page's own navigation timing entry;
  absent for `file:`, `data:` and `about:` documents). A status of 400 or above adds a `navigation_failed` warning,
  so the reply is `degraded` while the rendered error page stays available.

## Tests

- `control::navigation::tests::a_load_failure_keeps_chromes_network_error_and_says_what_it_means`
- `control::navigation::tests::a_navigation_that_became_a_download_says_so_and_is_not_retried`
- `control::navigation::tests::a_navigation_that_met_its_deadline_says_the_server_did_not_answer`
- `response::tests::a_navigation_reports_the_documents_http_status`

Cross-review found that a page could replace its own performance API.
HTTP status now comes from an isolated world for the committed main frame.
The frame and loader are rechecked afterward. In the scripted test the
original document yields 403 and a replacement loader yields no status.
