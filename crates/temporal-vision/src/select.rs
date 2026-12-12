use std::cmp::Ordering;

use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    ComparisonOutcome, ErrorCode, FrameSequence, MeasurementParameters, MeasurementVector,
    NormalizedSequence, Result, Timestamp, VisionError, measure_adjacent, measure_pair,
};

const MIN_TILES: u8 = 3;
const MAX_TILES: u8 = 12;

stable_registry! {
    /// Stable descriptive reason why a source frame appears in a storyboard.
    pub enum SelectionReason {
        PreAnchor => "pre_anchor",
        PostAnchor => "post_anchor",
        FirstChange => "first_change",
        PeakBaselineChange => "peak_baseline_change",
        FinalFrame => "final_frame",
        // The frame shows something neither the first nor the last frame shows: a flash, a
        // toast, a half-rendered state.
        TransientState => "transient_state",
        // The changed area reaches furthest here, beyond where it ends: an overshoot.
        MotionExtreme => "motion_extreme",
        MarkerBoundary => "marker_boundary",
        GapBoundary => "gap_boundary",
        LocalChangePeak => "local_change_peak",
        ChangeTrend => "change_trend",
        ChangedRegionTransition => "changed_region_transition",
        InformationGain => "information_gain",
        TemporalCoverage => "temporal_coverage",
    }
}

/// Hard maximum number of storyboard source panels.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub struct StoryboardTileLimit(u8);

impl StoryboardTileLimit {
    pub const DEFAULT: Self = Self(8);

    pub fn new(value: u8) -> Result<Self> {
        if !(MIN_TILES..=MAX_TILES).contains(&value) {
            return Err(VisionError::new(
                ErrorCode::InvalidParameter,
                "storyboard tile limit must be between three and twelve",
            ));
        }
        Ok(Self(value))
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for StoryboardTileLimit {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// One selected source frame and every unique reason assigned to it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedFrame<FrameId> {
    frame_id: FrameId,
    frame_index: usize,
    timestamp: Timestamp,
    reasons: Box<[SelectionReason]>,
}

impl<F> SelectedFrame<F> {
    pub fn frame_id(&self) -> &F {
        &self.frame_id
    }

    pub const fn frame_index(&self) -> usize {
        self.frame_index
    }

    pub const fn timestamp(&self) -> Timestamp {
        self.timestamp
    }

    pub fn reasons(&self) -> &[SelectionReason] {
        &self.reasons
    }
}

/// An available required or boundary anchor displaced by the hard tile budget.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OmittedAnchor {
    frame_index: usize,
    reason: SelectionReason,
}

impl OmittedAnchor {
    pub const fn frame_index(&self) -> usize {
        self.frame_index
    }

    pub const fn reason(&self) -> SelectionReason {
        self.reason
    }
}

/// One authoritative visual-change decision retained from selector measurements.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VisualChangeMoment<FrameId> {
    frame_id: FrameId,
    frame_index: usize,
    timestamp: Timestamp,
    comparison: crate::FrameComparison,
}

impl<F> VisualChangeMoment<F> {
    pub fn frame_id(&self) -> &F {
        &self.frame_id
    }

    pub const fn frame_index(&self) -> usize {
        self.frame_index
    }

    pub const fn timestamp(&self) -> Timestamp {
        self.timestamp
    }

    pub const fn comparison(&self) -> &crate::FrameComparison {
        &self.comparison
    }

    fn validate_local(&self) -> Result<()> {
        let changed = matches!(
            self.comparison.outcome(),
            ComparisonOutcome::Measured(vector)
                if vector.changed_pixel_proportion().changed() > 0
        );
        if self.frame_index != self.comparison.later_frame_index() || !changed {
            return Err(VisionError::new(
                ErrorCode::InvalidManifest,
                "storyboard visual moments must name the changed later comparison frame",
            ));
        }
        Ok(())
    }
}

impl<'de, F: Deserialize<'de>> Deserialize<'de> for VisualChangeMoment<F> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(bound(deserialize = "F: Deserialize<'de>"), deny_unknown_fields)]
        struct Wire<F> {
            frame_id: F,
            frame_index: usize,
            timestamp: Timestamp,
            comparison: crate::FrameComparison,
        }
        let wire = Wire::deserialize(deserializer)?;
        let moment = Self {
            frame_id: wire.frame_id,
            frame_index: wire.frame_index,
            timestamp: wire.timestamp,
            comparison: wire.comparison,
        };
        moment.validate_local().map_err(serde::de::Error::custom)?;
        Ok(moment)
    }
}

/// Direct moments already measured while constructing one storyboard selection.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StoryboardVisualSummary<FrameId> {
    first_change: Option<VisualChangeMoment<FrameId>>,
    peak_baseline_change: Option<VisualChangeMoment<FrameId>>,
    peak_adjacent_changed_area: Option<VisualChangeMoment<FrameId>>,
}

impl<F> StoryboardVisualSummary<F> {
    pub const fn first_change(&self) -> Option<&VisualChangeMoment<F>> {
        self.first_change.as_ref()
    }

    pub const fn peak_baseline_change(&self) -> Option<&VisualChangeMoment<F>> {
        self.peak_baseline_change.as_ref()
    }

    pub const fn peak_adjacent_changed_area(&self) -> Option<&VisualChangeMoment<F>> {
        self.peak_adjacent_changed_area.as_ref()
    }

    fn validate_local(&self) -> Result<()> {
        for moment in [
            self.first_change.as_ref(),
            self.peak_baseline_change.as_ref(),
            self.peak_adjacent_changed_area.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            moment.validate_local()?;
        }
        Ok(())
    }
}

impl<'de, F: Deserialize<'de>> Deserialize<'de> for StoryboardVisualSummary<F> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(bound(deserialize = "F: Deserialize<'de>"), deny_unknown_fields)]
        struct Wire<F> {
            first_change: Option<VisualChangeMoment<F>>,
            peak_baseline_change: Option<VisualChangeMoment<F>>,
            peak_adjacent_changed_area: Option<VisualChangeMoment<F>>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let summary = Self {
            first_change: wire.first_change,
            peak_baseline_change: wire.peak_baseline_change,
            peak_adjacent_changed_area: wire.peak_adjacent_changed_area,
        };
        summary.validate_local().map_err(serde::de::Error::custom)?;
        Ok(summary)
    }
}

/// Reusable deterministic source-frame plan shared by storyboard renderers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StoryboardSelection<FrameId> {
    selected_frames: Box<[SelectedFrame<FrameId>]>,
    omitted_anchors: Box<[OmittedAnchor]>,
    before_index: usize,
    during_index: usize,
    after_index: usize,
    continuity_segment_count: usize,
    visual_summary: StoryboardVisualSummary<FrameId>,
}

impl<F> StoryboardSelection<F> {
    pub fn selected_frames(&self) -> &[SelectedFrame<F>] {
        &self.selected_frames
    }

    pub fn omitted_anchors(&self) -> &[OmittedAnchor] {
        &self.omitted_anchors
    }

    /// Source-sequence index used by the orientation composite's BEFORE panel.
    pub const fn before_index(&self) -> usize {
        self.before_index
    }

    /// Source-sequence index used by the orientation composite's DURING panel.
    pub const fn during_index(&self) -> usize {
        self.during_index
    }

    /// Source-sequence index used by the orientation composite's AFTER panel.
    pub const fn after_index(&self) -> usize {
        self.after_index
    }

    pub const fn continuity_segment_count(&self) -> usize {
        self.continuity_segment_count
    }

    pub const fn visual_summary(&self) -> &StoryboardVisualSummary<F> {
        &self.visual_summary
    }

    pub(crate) fn remap_source_indices(mut self, indices: &[usize]) -> Result<Self> {
        let remap = |index: usize| {
            indices.get(index).copied().ok_or_else(|| {
                VisionError::new(
                    ErrorCode::InvalidManifest,
                    "bounded storyboard index has no source provenance",
                )
            })
        };
        for selected in &mut self.selected_frames {
            selected.frame_index = remap(selected.frame_index)?;
        }
        for anchor in &mut self.omitted_anchors {
            anchor.frame_index = remap(anchor.frame_index)?;
        }
        self.before_index = remap(self.before_index)?;
        self.during_index = remap(self.during_index)?;
        self.after_index = remap(self.after_index)?;
        for moment in [
            self.visual_summary.first_change.as_mut(),
            self.visual_summary.peak_baseline_change.as_mut(),
            self.visual_summary.peak_adjacent_changed_area.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            moment.frame_index = remap(moment.frame_index)?;
            moment.comparison = moment.comparison.clone().remap_indices(
                remap(moment.comparison.earlier_frame_index())?,
                remap(moment.comparison.later_frame_index())?,
            );
        }
        Ok(self)
    }
}

impl<F: Eq> StoryboardSelection<F> {
    pub(crate) fn validate_local(&self) -> Result<()> {
        if self.selected_frames.is_empty()
            || self.continuity_segment_count == 0
            || self.before_index > self.during_index
            || self.during_index > self.after_index
        {
            return Err(VisionError::new(
                ErrorCode::InvalidManifest,
                "storyboard selection roles and counts are invalid",
            ));
        }
        for (position, frame) in self.selected_frames.iter().enumerate() {
            if frame.reasons.is_empty()
                || frame
                    .reasons
                    .iter()
                    .enumerate()
                    .any(|(index, reason)| frame.reasons[..index].contains(reason))
                || self.selected_frames[..position]
                    .iter()
                    .any(|prior| prior.frame_id == frame.frame_id)
                || position > 0
                    && (self.selected_frames[position - 1].frame_index >= frame.frame_index
                        || self.selected_frames[position - 1].timestamp > frame.timestamp)
            {
                return Err(VisionError::new(
                    ErrorCode::InvalidManifest,
                    "storyboard selected frames must be unique, ordered, and reasoned",
                ));
            }
        }
        self.visual_summary.validate_local()?;
        // "During" is the peak-baseline frame unless a frame that shows a state seen only in
        // between, or a furthest reach, was chosen for it instead.
        let during_is_standout = self.selected_frames.iter().any(|frame| {
            frame.frame_index == self.during_index
                && frame.reasons.iter().any(|reason| {
                    matches!(
                        reason,
                        SelectionReason::TransientState | SelectionReason::MotionExtreme
                    )
                })
        });
        if let Some(moment) = self.visual_summary.peak_baseline_change()
            && (moment.comparison().earlier_frame_index() != self.before_index
                || (moment.frame_index() != self.during_index && !during_is_standout))
        {
            return Err(VisionError::new(
                ErrorCode::InvalidManifest,
                "storyboard peak baseline moment must agree with orientation roles",
            ));
        }
        Ok(())
    }
}

impl<'de, F> Deserialize<'de> for StoryboardSelection<F>
where
    F: Deserialize<'de> + Eq,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(bound(deserialize = "F: Deserialize<'de>"), deny_unknown_fields)]
        struct Wire<F> {
            selected_frames: Box<[SelectedFrame<F>]>,
            omitted_anchors: Box<[OmittedAnchor]>,
            before_index: usize,
            during_index: usize,
            after_index: usize,
            continuity_segment_count: usize,
            visual_summary: StoryboardVisualSummary<F>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let selection = Self {
            selected_frames: wire.selected_frames,
            omitted_anchors: wire.omitted_anchors,
            before_index: wire.before_index,
            during_index: wire.during_index,
            after_index: wire.after_index,
            continuity_segment_count: wire.continuity_segment_count,
            visual_summary: wire.visual_summary,
        };
        selection
            .validate_local()
            .map_err(serde::de::Error::custom)?;
        Ok(selection)
    }
}

/// Select representative source frames using the temporal-storyboard 1.1.0 rules.
pub fn select_storyboard_frames<F: Clone + Eq, M: Eq, G: Eq, P: AsRef<[u8]>>(
    source: &FrameSequence<F, M, G, P>,
    normalized: &NormalizedSequence<F>,
    anchor: Timestamp,
    tile_limit: StoryboardTileLimit,
    measurement: MeasurementParameters,
) -> Result<StoryboardSelection<F>> {
    select_storyboard_frames_with_analysis(
        source,
        normalized,
        anchor,
        tile_limit,
        measurement,
        None,
    )
}

pub fn select_storyboard_frames_with_analysis<F: Clone + Eq, M: Eq, G: Eq, P: AsRef<[u8]>>(
    source: &FrameSequence<F, M, G, P>,
    normalized: &NormalizedSequence<F>,
    anchor: Timestamp,
    tile_limit: StoryboardTileLimit,
    measurement: MeasurementParameters,
    shared: Option<&crate::SharedAdjacentAnalysis<F>>,
) -> Result<StoryboardSelection<F>> {
    validate_alignment(source, normalized)?;
    if !source.range().contains(anchor) {
        return Err(VisionError::new(
            ErrorCode::InvalidParameter,
            "storyboard anchor must lie inside the source frame range",
        ));
    }

    // A shared result is an optimization only. Never let a stale or differently sampled
    // analysis authorize indexes into this consumer's plan.
    let shared = shared.filter(|analysis| analysis.is_compatible_with(normalized, measurement));
    let frame_count = source.frames().len();
    let adjacent_owned;
    let adjacent = if let Some(shared) = shared {
        shared.comparisons()
    } else {
        adjacent_owned = measure_adjacent(normalized, measurement)?;
        &adjacent_owned
    };
    let analysis = SelectionAnalysis::new(adjacent, source, frame_count)?;
    let baseline = source
        .frames()
        .iter()
        .rposition(|frame| frame.timestamp() < anchor)
        .unwrap_or(0);
    let post_anchor = source
        .frames()
        .iter()
        .position(|frame| frame.timestamp() > anchor);
    let first_change_comparison = first_change_comparison(adjacent, normalized, anchor);
    let first_change = first_change_comparison.map(crate::FrameComparison::later_frame_index);
    let peak_baseline_comparison =
        peak_baseline_comparison(normalized, baseline, &analysis, measurement)?;
    let peak = peak_baseline_comparison
        .as_ref()
        .map(crate::FrameComparison::later_frame_index);
    let peak_adjacent_comparison = peak_adjacent_changed_area_comparison(adjacent);
    let visual_summary = StoryboardVisualSummary {
        first_change: first_change_comparison
            .map(|comparison| visual_moment(source, comparison.clone())),
        peak_baseline_change: peak_baseline_comparison
            .clone()
            .map(|comparison| visual_moment(source, comparison)),
        peak_adjacent_changed_area: peak_adjacent_comparison
            .map(|comparison| visual_moment(source, comparison.clone())),
    };
    let final_frame = frame_count - 1;

    let mut selected = vec![false; frame_count];
    let mut reasons = vec![Vec::<SelectionReason>::new(); frame_count];
    let mut omitted = Vec::new();
    let limit = usize::from(tile_limit.get());

    // The priority makes a three-tile request preserve the orientation spine.
    admit_anchor(
        baseline,
        SelectionReason::PreAnchor,
        limit,
        &mut selected,
        &mut reasons,
        &mut omitted,
    );
    if let Some(index) = peak {
        admit_anchor(
            index,
            SelectionReason::PeakBaselineChange,
            limit,
            &mut selected,
            &mut reasons,
            &mut omitted,
        );
    }
    admit_anchor(
        final_frame,
        SelectionReason::FinalFrame,
        limit,
        &mut selected,
        &mut reasons,
        &mut omitted,
    );
    if let Some(index) = first_change {
        admit_anchor(
            index,
            SelectionReason::FirstChange,
            limit,
            &mut selected,
            &mut reasons,
            &mut omitted,
        );
    }
    if let Some(index) = post_anchor {
        admit_anchor(
            index,
            SelectionReason::PostAnchor,
            limit,
            &mut selected,
            &mut reasons,
            &mut omitted,
        );
    }

    // Frames a uniform or change-spaced fill would step past: a state seen only in between, and
    // the furthest reach of a motion. They take tiles before the generic fill does, because a
    // storyboard that omits them shows a clean transition where there was a flash or an
    // overshoot.
    let standouts = standout_frames(normalized);
    for standout in &standouts {
        admit_anchor(
            standout.frame_index,
            match standout.kind {
                crate::states::StandoutKind::TransientState => SelectionReason::TransientState,
                crate::states::StandoutKind::MotionExtreme => SelectionReason::MotionExtreme,
            },
            limit,
            &mut selected,
            &mut reasons,
            &mut omitted,
        );
    }

    let mut boundary_roles = vec![Vec::<SelectionReason>::new(); frame_count];
    for marker in source.markers() {
        let index = source
            .frames()
            .iter()
            .position(|frame| frame.timestamp() >= marker.timestamp())
            .unwrap_or(final_frame);
        boundary_roles[index].push(SelectionReason::MarkerBoundary);
    }
    for gap in source.gaps() {
        if let Some(index) = source
            .frames()
            .iter()
            .rposition(|frame| frame.timestamp() < gap.range().start())
        {
            boundary_roles[index].push(SelectionReason::GapBoundary);
        }
        if let Some(index) = source
            .frames()
            .iter()
            .position(|frame| frame.timestamp() > gap.range().end())
        {
            boundary_roles[index].push(SelectionReason::GapBoundary);
        }
    }

    // Supplementary anchors are admitted in source declaration order. Repeated
    // boundaries on one source frame merge into one panel and one visible reason.
    for (index, boundary_reasons) in boundary_roles.iter().enumerate() {
        for reason in boundary_reasons.iter().copied() {
            admit_anchor(
                index,
                reason,
                limit,
                &mut selected,
                &mut reasons,
                &mut omitted,
            );
        }
    }

    while selected.iter().filter(|value| **value).count() < limit
        && selected.iter().any(|value| !*value)
    {
        let index = best_fill_candidate(source, &analysis, &selected, &boundary_roles)?;
        selected[index] = true;
        let candidate_reasons = fill_reasons(index, &analysis, &selected, &boundary_roles);
        for reason in candidate_reasons {
            push_unique(&mut reasons[index], reason);
        }
    }

    let selected_frames = source
        .frames()
        .iter()
        .enumerate()
        .filter(|(index, _)| selected[*index])
        .map(|(index, frame)| SelectedFrame {
            frame_id: frame.id().clone(),
            frame_index: index,
            timestamp: frame.timestamp(),
            reasons: std::mem::take(&mut reasons[index]).into_boxed_slice(),
        })
        .collect::<Vec<_>>()
        .into_boxed_slice();

    Ok(StoryboardSelection {
        selected_frames,
        omitted_anchors: omitted.into_boxed_slice(),
        before_index: baseline,
        // "During" is what happened after the action. When a frame there shows something neither
        // end shows, that frame is the answer; the frame furthest from the baseline is often just
        // the last one, and repeats "after". A standout from before the action, or from the far
        // side of a declared gap, stays a context tile: it is not what the action did.
        during_index: standouts
            .iter()
            .map(|standout| standout.frame_index)
            .find(|index| {
                selected[*index]
                    && *index > baseline
                    && *index != final_frame
                    && source.frames()[*index].timestamp() >= anchor
                    && analysis.segments[*index] == analysis.segments[baseline]
            })
            .or(peak)
            .or(post_anchor)
            .unwrap_or(baseline),
        after_index: final_frame,
        continuity_segment_count: analysis.segment_count,
        visual_summary,
    })
}

/// The frames that show a transient state or a motion extreme, strongest first.
fn standout_frames<F>(normalized: &NormalizedSequence<F>) -> Vec<crate::states::Standout> {
    let dimensions = normalized.dimensions();
    let grid = crate::states::Grid::for_area(dimensions.width(), dimensions.height());
    let signatures = normalized
        .frames()
        .iter()
        .map(|frame| crate::states::signature_from_linear_rgb16(frame.linear_rgb16(), dimensions))
        .collect::<Vec<_>>();
    crate::states::find_standouts(&signatures, grid)
}

fn validate_alignment<F: Eq, M: Eq, G: Eq, P: AsRef<[u8]>>(
    source: &FrameSequence<F, M, G, P>,
    normalized: &NormalizedSequence<F>,
) -> Result<()> {
    if source.frames().len() != normalized.frames().len()
        || source
            .frames()
            .iter()
            .zip(normalized.frames())
            .any(|(left, right)| {
                left.id() != right.id()
                    || left.timestamp() != right.timestamp()
                    || right.dimensions() != normalized.dimensions()
            })
    {
        return Err(VisionError::new(
            ErrorCode::InvalidParameter,
            "source and normalized sequences must have aligned frame identity, time, and geometry",
        ));
    }
    Ok(())
}

fn first_change_comparison<'a, F>(
    adjacent: &'a [crate::FrameComparison],
    normalized: &NormalizedSequence<F>,
    anchor: Timestamp,
) -> Option<&'a crate::FrameComparison> {
    let changed = |comparison: &&crate::FrameComparison| {
        matches!(
            comparison.outcome(),
            ComparisonOutcome::Measured(vector)
                if vector.changed_pixel_proportion().changed() > 0
        )
    };
    adjacent
        .iter()
        .filter(changed)
        .find(|comparison| {
            normalized.frames()[comparison.later_frame_index()].timestamp() >= anchor
        })
        .or_else(|| adjacent.iter().find(changed))
}

fn peak_baseline_comparison<F>(
    normalized: &NormalizedSequence<F>,
    baseline: usize,
    analysis: &SelectionAnalysis,
    measurement: MeasurementParameters,
) -> Result<Option<crate::FrameComparison>> {
    let segment = analysis.segments[baseline];
    let mut best = None;
    let mut best_metrics = None::<PeakMetrics>;
    for index in (baseline + 1)..normalized.frames().len() {
        if analysis.segments[index] != segment {
            break;
        }
        let comparison = measure_pair(normalized, baseline, index, measurement)?;
        let ComparisonOutcome::Measured(vector) = comparison.outcome() else {
            break;
        };
        let metrics = PeakMetrics::from_vector(vector, index);
        if metrics.distance == 0 && metrics.changed == 0 {
            continue;
        }
        if best_metrics
            .as_ref()
            .is_none_or(|current| metrics > *current)
        {
            best = Some(comparison);
            best_metrics = Some(metrics);
        }
    }
    Ok(best)
}

fn peak_adjacent_changed_area_comparison(
    adjacent: &[crate::FrameComparison],
) -> Option<&crate::FrameComparison> {
    let mut best: Option<&crate::FrameComparison> = None;
    for comparison in adjacent {
        let ComparisonOutcome::Measured(candidate) = comparison.outcome() else {
            continue;
        };
        let candidate_area = candidate.changed_pixel_proportion();
        if candidate_area.changed() == 0 {
            continue;
        }
        let replace = best.is_none_or(|current| {
            let ComparisonOutcome::Measured(current) = current.outcome() else {
                unreachable!("only measured comparisons become changed-area candidates")
            };
            let current_area = current.changed_pixel_proportion();
            u128::from(candidate_area.changed()) * u128::from(current_area.compared())
                > u128::from(current_area.changed()) * u128::from(candidate_area.compared())
        });
        // Equality deliberately keeps the earliest source comparison.
        if replace {
            best = Some(comparison);
        }
    }
    best
}

fn visual_moment<F: Clone + Eq, M: Eq, G: Eq, P: AsRef<[u8]>>(
    source: &FrameSequence<F, M, G, P>,
    comparison: crate::FrameComparison,
) -> VisualChangeMoment<F> {
    let frame_index = comparison.later_frame_index();
    let frame = &source.frames()[frame_index];
    VisualChangeMoment {
        frame_id: frame.id().clone(),
        frame_index,
        timestamp: frame.timestamp(),
        comparison,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PeakMetrics {
    distance: u16,
    changed: u64,
    compared: u64,
    absolute: u64,
    reverse_index: usize,
}

impl PeakMetrics {
    fn from_vector(vector: &MeasurementVector, index: usize) -> Self {
        let proportion = vector.changed_pixel_proportion();
        Self {
            distance: vector.perceptual_frame_distance(),
            changed: proportion.changed(),
            compared: proportion.compared(),
            absolute: vector.absolute_pixel_difference(),
            reverse_index: usize::MAX - index,
        }
    }
}

impl Ord for PeakMetrics {
    fn cmp(&self, other: &Self) -> Ordering {
        self.distance
            .cmp(&other.distance)
            .then(self.changed.cmp(&other.changed))
            .then_with(|| {
                (u128::from(self.changed) * u128::from(other.compared))
                    .cmp(&(u128::from(other.changed) * u128::from(self.compared)))
            })
            .then(self.absolute.cmp(&other.absolute))
            .then(self.reverse_index.cmp(&other.reverse_index))
    }
}

impl PartialOrd for PeakMetrics {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn admit_anchor(
    index: usize,
    reason: SelectionReason,
    limit: usize,
    selected: &mut [bool],
    reasons: &mut [Vec<SelectionReason>],
    omitted: &mut Vec<OmittedAnchor>,
) {
    if selected[index] {
        push_unique(&mut reasons[index], reason);
    } else if selected.iter().filter(|value| **value).count() < limit {
        selected[index] = true;
        reasons[index].push(reason);
    } else {
        omitted.push(OmittedAnchor {
            frame_index: index,
            reason,
        });
    }
}

fn push_unique(reasons: &mut Vec<SelectionReason>, reason: SelectionReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

#[derive(Debug)]
struct SelectionAnalysis {
    segments: Vec<usize>,
    cumulative_change: Vec<u64>,
    incoming_change: Vec<u16>,
    local_peak: Vec<u16>,
    trend_delta: Vec<u16>,
    region_transition: Vec<bool>,
    segment_count: usize,
}

impl SelectionAnalysis {
    fn new<F: Eq, M: Eq, G: Eq, P: AsRef<[u8]>>(
        adjacent: &[crate::FrameComparison],
        _source: &FrameSequence<F, M, G, P>,
        frame_count: usize,
    ) -> Result<Self> {
        let mut segments = vec![0; frame_count];
        let mut cumulative_change = vec![0_u64; frame_count];
        let mut incoming_change = vec![0_u16; frame_count];
        let mut changed_region = vec![false; frame_count];
        let mut segment = 0_usize;
        for comparison in adjacent {
            let later = comparison.later_frame_index();
            match comparison.outcome() {
                ComparisonOutcome::GapBoundary { .. } => {
                    segment = segment.checked_add(1).ok_or_else(score_overflow)?;
                    segments[later] = segment;
                    cumulative_change[later] = 0;
                }
                ComparisonOutcome::Measured(vector) => {
                    segments[later] = segment;
                    incoming_change[later] = vector.perceptual_frame_distance();
                    changed_region[later] = vector.changed_region_bounds().is_some();
                    cumulative_change[later] = cumulative_change[later - 1]
                        .checked_add(u64::from(vector.perceptual_frame_distance()))
                        .ok_or_else(score_overflow)?;
                }
            }
        }
        let mut local_peak = vec![0; frame_count];
        let mut trend_delta = vec![0; frame_count];
        let mut region_transition = vec![false; frame_count];
        for index in 1..frame_count {
            if segments[index] != segments[index - 1] {
                continue;
            }
            let current = incoming_change[index];
            let previous = if index > 1 && segments[index - 1] == segments[index - 2] {
                incoming_change[index - 1]
            } else {
                0
            };
            let next = if index + 1 < frame_count && segments[index + 1] == segments[index] {
                incoming_change[index + 1]
            } else {
                0
            };
            if current >= previous && current > next {
                local_peak[index] = current;
            }
            trend_delta[index] = current.abs_diff(previous).max(current.abs_diff(next));
            region_transition[index] = changed_region[index] != changed_region[index - 1];
        }
        Ok(Self {
            segments,
            cumulative_change,
            incoming_change,
            local_peak,
            trend_delta,
            region_transition,
            segment_count: segment + 1,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct FillScore {
    unrepresented_segment: bool,
    supplementary_roles: usize,
    information_gain: u64,
    local_peak: u16,
    trend_delta: u16,
    region_transition: bool,
    temporal_coverage: u64,
    reverse_index: usize,
}

fn best_fill_candidate<F: Eq, M: Eq, G: Eq, P: AsRef<[u8]>>(
    source: &FrameSequence<F, M, G, P>,
    analysis: &SelectionAnalysis,
    selected: &[bool],
    boundary_roles: &[Vec<SelectionReason>],
) -> Result<usize> {
    let represented = selected
        .iter()
        .enumerate()
        .filter(|(_, value)| **value)
        .map(|(index, _)| analysis.segments[index])
        .collect::<Vec<_>>();
    (0..selected.len())
        .filter(|index| !selected[*index])
        .map(|index| {
            score_candidate(
                source,
                analysis,
                selected,
                boundary_roles,
                &represented,
                index,
            )
            .map(|score| (score, index))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .max_by_key(|(score, _)| *score)
        .map(|(_, index)| index)
        .ok_or_else(score_overflow)
}

fn score_candidate<F: Eq, M: Eq, G: Eq, P: AsRef<[u8]>>(
    source: &FrameSequence<F, M, G, P>,
    analysis: &SelectionAnalysis,
    selected: &[bool],
    boundary_roles: &[Vec<SelectionReason>],
    represented: &[usize],
    index: usize,
) -> Result<FillScore> {
    Ok(FillScore {
        unrepresented_segment: !represented.contains(&analysis.segments[index]),
        supplementary_roles: boundary_roles[index].len(),
        information_gain: nearest_selected_distance(index, selected, |left, right| {
            if analysis.segments[left] != analysis.segments[right] {
                None
            } else {
                Some(analysis.cumulative_change[left].abs_diff(analysis.cumulative_change[right]))
            }
        }),
        local_peak: analysis.local_peak[index],
        trend_delta: analysis.trend_delta[index],
        region_transition: analysis.region_transition[index],
        temporal_coverage: nearest_selected_distance(index, selected, |left, right| {
            Some(
                source.frames()[left]
                    .timestamp()
                    .as_nanos()
                    .abs_diff(source.frames()[right].timestamp().as_nanos()),
            )
        }),
        reverse_index: usize::MAX - index,
    })
}

fn nearest_selected_distance(
    index: usize,
    selected: &[bool],
    distance: impl Fn(usize, usize) -> Option<u64>,
) -> u64 {
    let predecessor = (0..index)
        .rev()
        .find(|candidate| selected[*candidate] && distance(index, *candidate).is_some());
    let successor = ((index + 1)..selected.len())
        .find(|candidate| selected[*candidate] && distance(index, *candidate).is_some());
    match (predecessor, successor) {
        (Some(left), Some(right)) => distance(index, left)
            .expect("filtered")
            .min(distance(index, right).expect("filtered")),
        (Some(left), None) => distance(index, left).expect("filtered"),
        (None, Some(right)) => distance(index, right).expect("filtered"),
        (None, None) => 0,
    }
}

fn fill_reasons(
    index: usize,
    analysis: &SelectionAnalysis,
    selected_after: &[bool],
    boundary_roles: &[Vec<SelectionReason>],
) -> Vec<SelectionReason> {
    let mut reasons = boundary_roles[index].clone();
    reasons.sort_by_key(|reason| {
        SelectionReason::ALL
            .iter()
            .position(|value| value == reason)
    });
    reasons.dedup();
    if analysis.local_peak[index] > 0 {
        reasons.push(SelectionReason::LocalChangePeak);
    }
    if analysis.trend_delta[index] > 0 {
        reasons.push(SelectionReason::ChangeTrend);
    }
    if analysis.region_transition[index] {
        reasons.push(SelectionReason::ChangedRegionTransition);
    }
    if analysis.incoming_change[index] > 0 {
        reasons.push(SelectionReason::InformationGain);
    }
    if reasons.is_empty() || selected_after.iter().filter(|value| **value).count() > 1 {
        reasons.push(SelectionReason::TemporalCoverage);
    }
    reasons
}

fn score_overflow() -> VisionError {
    VisionError::new(
        ErrorCode::ResourceLimitExceeded,
        "storyboard selection score exceeds the supported integer representation",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DeclaredGap, Frame, IntegerScale, Marker, NormalizationParameters, PixelDimensions,
        PixelFormat, ProcessingLimits, Rgb8, normalize_sequence,
    };

    #[test]
    fn presentation_refuses_empty_selection_before_loading() {
        // Public construction/deserialization already rejects this shape. Exercise
        // the presentation boundary independently with an internal invalid value.
        let selection = StoryboardSelection::<u8> {
            selected_frames: Box::new([]),
            omitted_anchors: Box::new([]),
            before_index: 0,
            during_index: 0,
            after_index: 0,
            continuity_segment_count: 0,
            visual_summary: StoryboardVisualSummary::default(),
        };
        let error = crate::render_storyboard_from_selection(&selection, 10, |_| {
            panic!("empty selection must not load frames")
        })
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::EmptySequence);
    }
    type TestSequence = FrameSequence<u8, u8, u8, Box<[u8]>>;

    fn sequence() -> (TestSequence, NormalizedSequence<u8>) {
        let dimensions = PixelDimensions::new(1, 1).unwrap();
        let frames = [0_u8, 0, 255, 64, 255, 0]
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                Frame::new(
                    index as u8,
                    Timestamp::from_nanos(index as u64),
                    dimensions,
                    PixelFormat::Rgba8SrgbStraight,
                    vec![value, value, value, 255].into_boxed_slice(),
                )
                .unwrap()
            })
            .collect();
        let source = FrameSequence::new(
            frames,
            vec![Marker::new(1, Timestamp::from_nanos(3), "action", "marker").unwrap()],
            Vec::<DeclaredGap<u8>>::new(),
            None,
            None,
        )
        .unwrap();
        let normalized = normalize_sequence(
            &source,
            NormalizationParameters::new(
                Rgb8::new(0, 0, 0),
                None,
                IntegerScale::IDENTITY,
                ProcessingLimits::default(),
            ),
        )
        .unwrap();
        (source, normalized)
    }

    #[test]
    fn limits_and_anchor_priority_are_deterministic() {
        assert_eq!(StoryboardTileLimit::default().get(), 8);
        assert!(StoryboardTileLimit::new(2).is_err());
        assert!(StoryboardTileLimit::new(13).is_err());
        let (source, normalized) = sequence();
        let selection = select_storyboard_frames(
            &source,
            &normalized,
            Timestamp::from_nanos(2),
            StoryboardTileLimit::new(3).unwrap(),
            MeasurementParameters::new(0),
        )
        .unwrap();
        assert_eq!(selection.selected_frames().len(), 3);
        assert_eq!(selection.before_index(), 1);
        assert_eq!(selection.after_index(), 5);
        assert!(!selection.omitted_anchors().is_empty());
        assert_eq!(
            serde_json::to_vec(&selection).unwrap(),
            serde_json::to_vec(&selection).unwrap()
        );
    }

    /// Frames 32x16 pixels: a left and a right grid cell, each one flat colour. Ten nanoseconds
    /// apart, so a declared gap fits between two frames.
    fn two_cell_sequence(
        cells: &[[[u8; 3]; 2]],
        gaps: Vec<DeclaredGap<u8>>,
    ) -> (TestSequence, NormalizedSequence<u8>) {
        let dimensions = PixelDimensions::new(32, 16).unwrap();
        let frames = cells
            .iter()
            .enumerate()
            .map(|(index, [left, right])| {
                let mut pixels = Vec::with_capacity(32 * 16 * 4);
                for _row in 0..16 {
                    for column in 0..32 {
                        let colour = if column < 16 { left } else { right };
                        pixels.extend_from_slice(&[colour[0], colour[1], colour[2], 255]);
                    }
                }
                Frame::new(
                    index as u8,
                    Timestamp::from_nanos(index as u64 * 10),
                    dimensions,
                    PixelFormat::Rgba8SrgbStraight,
                    pixels.into_boxed_slice(),
                )
                .unwrap()
            })
            .collect();
        let source =
            FrameSequence::new(frames, Vec::<Marker<u8>>::new(), gaps, None, None).unwrap();
        let normalized = normalize_sequence(
            &source,
            NormalizationParameters::new(
                Rgb8::new(0, 0, 0),
                None,
                IntegerScale::IDENTITY,
                ProcessingLimits::default(),
            ),
        )
        .unwrap();
        (source, normalized)
    }

    const WHITE: [u8; 3] = [255, 255, 255];
    const YELLOW: [u8; 3] = [241, 196, 15];
    const GREEN: [u8; 3] = [39, 174, 96];

    #[test]
    fn a_flash_before_the_action_is_a_context_tile_and_never_the_during_tile() {
        // A flash at frame 2, the action after frame 5, a lasting change from frame 7.
        let mut cells = vec![[WHITE, WHITE]; 10];
        cells[2][0] = YELLOW;
        for frame in cells.iter_mut().skip(7) {
            frame[1] = GREEN;
        }
        let (source, normalized) = two_cell_sequence(&cells, Vec::new());
        let selection = select_storyboard_frames(
            &source,
            &normalized,
            Timestamp::from_nanos(55),
            StoryboardTileLimit::new(8).unwrap(),
            MeasurementParameters::new(0),
        )
        .unwrap();
        assert_eq!(selection.before_index(), 5);
        assert!(
            selection.during_index() > 5,
            "during must follow the action, got frame {}",
            selection.during_index()
        );
        let flash = selection
            .selected_frames()
            .iter()
            .find(|frame| frame.frame_index() == 2)
            .expect("the earlier flash is still shown as a context tile");
        assert!(flash.reasons().contains(&SelectionReason::TransientState));
    }

    #[test]
    fn a_flash_across_a_declared_gap_is_not_the_during_tile() {
        // The action follows frame 3. Capture has a declared gap between frames 5 and 6, and a
        // flash shows at frame 7, on the far side of it.
        let mut cells = vec![[WHITE, WHITE]; 10];
        cells[7][0] = YELLOW;
        let gap = DeclaredGap::new(
            1,
            crate::TimeRange::new(Timestamp::from_nanos(52), Timestamp::from_nanos(58)).unwrap(),
            "loss",
            None,
        )
        .unwrap();
        let (source, normalized) = two_cell_sequence(&cells, vec![gap]);
        let selection = select_storyboard_frames(
            &source,
            &normalized,
            Timestamp::from_nanos(35),
            StoryboardTileLimit::new(8).unwrap(),
            MeasurementParameters::new(0),
        )
        .unwrap();
        assert_eq!(selection.before_index(), 3);
        assert_ne!(
            selection.during_index(),
            7,
            "a frame beyond a capture gap is not evidence of what the action did"
        );
        assert!(selection.during_index() <= 5);
    }

    #[test]
    fn reason_registry_has_stable_names() {
        for reason in SelectionReason::ALL {
            let json = serde_json::to_string(reason).unwrap();
            assert_eq!(
                serde_json::from_str::<SelectionReason>(&json).unwrap(),
                *reason
            );
            assert_eq!(reason.to_string(), reason.as_str());
        }
    }
}
