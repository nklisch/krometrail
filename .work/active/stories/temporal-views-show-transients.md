---
id: temporal-views-show-transients
kind: story
stage: done
tags: [visual, agent-ux]
parent: null
depends_on: []
release_binding: 1.8.0
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# Default temporal views show a brief flash and an overshoot

Found in the agent stress pass on 1.7.1, on a page with known answers: a box that slides right, overshoots to 110%
and comes back; a block that shows for 100 ms; and parts that never stop moving (a WebGL canvas, a frame clock, a
spinner). Capture held both events (60 frames a second, no gaps; the flash in 2 to 7 frames). The default bundle
showed neither.

## Why

- A storyboard and a region filmstrip decoded exactly as many frames as they had tiles, evenly spaced, before any
  choice was made: 8 of about 85. Anything shorter than about 180 ms was stepped past by construction.
- The three-tile before, during and after view chose "during" as the frame furthest from the baseline. On a page
  with anything always moving that is the last frame, so "during" repeated "after".
- That three-tile view was the bundle's first image.

## Change

- **temporal-vision finds the frames a uniform sample skips** (`states.rs`). On a coarse grid of cell means it names
  a *transient state* (part of the picture differs from both the first and the last frame: a flash, a toast, a
  half-rendered layout) and a *motion extreme* (the changed area reaches further than where it ends: an overshoot).
  Cells that change in more than half of the frame-to-frame steps are always moving and take no part.
- **The storyboard** gives those frames tiles before its generic fill, with the new selection reasons
  `transient_state` and `motion_extreme`. "During" in the orientation view is such a frame when one follows the
  action in the same unbroken run of frames, and its label says so ("DURING - SEEN ONLY IN BETWEEN", "DURING -
  FURTHEST REACH"). A flash before the action, or across a declared gap, keeps its own tile and is never "during".
- **The region filmstrip** reads its region in every frame it is given and moves evenly spaced tiles onto those
  frames. With nothing standing out the choice is the even one, as before.
- **The artifact service** lets both views read up to 48 frames of the range before choosing, within the decoded
  and normalized byte limits (`tile_choice_frames`).
- **The bundle's first image is the storyboard.** A bundle whose storyboard could not be made now replies
  `degraded` with the cause; it used to reply `succeeded` and show whichever artifact was left. A secondary view
  that failed stays in the counts, as before.

Measured on that page with the new build: the default bundle's 8-tile storyboard shows the flash (reason
`transient_state`) and the overshoot (reason `motion_extreme`); an 8-tile region filmstrip of the strip shows both.
The bundle took 0.7 to 1.3 s (48 of about 84 frames analyzed).

A motion extreme is judged against where the mover came to rest: the cells it crossed that ended changed, and the
touching cells that ended changed. Each run of in-between frames is described in one walk of the grid, whatever
the number of separate patches.

## Tests

- `states::tests::a_brief_flash_is_found_among_frames_that_otherwise_only_animate`
- `states::tests::an_overshoot_is_named_as_the_frame_of_furthest_reach`
- `states::tests::an_unrelated_change_elsewhere_does_not_hide_an_overshoot`
- `states::tests::a_flash_while_something_else_changes_for_good_is_not_a_motion_extreme`
- `states::tests::a_slide_that_stops_where_it_ends_has_no_motion_extreme`
- `states::tests::always_moving_and_drifting_areas_and_lasting_changes_are_not_standouts`
- `states::tests::with_nothing_standing_out_the_even_choice_is_kept`
- `states::tests::a_slow_overshoot_whose_resting_cells_were_all_crossed_is_still_named`
- `states::tests::many_scattered_patches_are_handled_in_one_walk`
- `select::tests::a_flash_before_the_action_is_a_context_tile_and_never_the_during_tile`
- `select::tests::a_flash_across_a_declared_gap_is_not_the_during_tile`
- `filmstrip::tests::tiles_go_to_a_flash_that_evenly_spaced_tiles_step_past`

## Left

- A range longer than 48 frames is still sampled evenly before the choice (about 0.8 s at 60 frames a second read
  whole; a 1.4 s window at every second frame, which still holds a 100 ms flash).
- A frame labelled "BEFORE" can be the first frame after the input when the page was idle before it.
- A frozen main thread leaves no mark in any view.
- A small counter or clock on the page can earn a `transient_state` tile of its own: the label is true (a value
  was shown only in between) but it is rarely what the caller is looking for.
