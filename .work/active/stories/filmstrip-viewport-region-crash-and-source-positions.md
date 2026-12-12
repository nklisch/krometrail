---
id: filmstrip-viewport-region-crash-and-source-positions
kind: story
stage: done
tags: [visual, testing]
parent: null
depends_on: []
release_binding: 1.8.0
research_refs: []
research_origin: null
created: 2026-12-12
updated: 2026-12-12
---

# Region filmstrip crashes on a viewport region and mislabels its tiles

Found in the agent stress pass on 1.7.1 (two independent sessions).

## Crash

`generate_region_filmstrip` with a `viewport_css` region (or a current-reference region) failed with
`artifact_generation_failed: artifact blocking worker stopped`. The server's error output showed a panic in
`crates/temporal-vision/src/filmstrip.rs`: `range end index 266775 out of range for slice of length 266772`.

Cause: the tiles read the plan's mapped source rectangle, but the frames were normalized to a crop taken from the
declared viewport rectangle. The two are the same rectangle only when the recorded image and the CSS viewport have
the same size. A page with a scrollbar (viewport 1425 wide, image 1440 wide) or a high-density display (image twice
the viewport) makes the mapped rectangle larger than the crop, and the pixel lookup runs off the end.

Change: the crop is the plan's resolved source region, and the pixel lookup returns an error instead of indexing past
the crop.

## Labels

Each tile printed `SOURCE INDEX` as its position among the retained tiles (0 to 7) where the manifest's source
positions were 0, 9, 17, 26 and so on, so a label pointed at the wrong source frame. Tiles and the locator now print
the position in the complete source sequence, from the sequence's own source provenance.

## Tests

- `filmstrip::tests::viewport_region_on_a_larger_source_image_renders_its_mapped_crop` (panicked before the change).
- `filmstrip::tests::tile_labels_name_positions_in_the_complete_source_sequence`.

temporal-vision moves to 0.3.0 together with the change-driven views (`temporal-views-show-transients`).
