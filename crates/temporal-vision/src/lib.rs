//! Browser-agnostic temporal visual analysis contracts.
#![doc = include_str!("../README.md")]

#[macro_export]
macro_rules! stable_registry {
    (
        $(#[doc = $doc:literal])+
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($variant:ident => $wire:literal),+ $(,)?
        }
    ) => {
        $crate::stable_registry!(@define [$($doc),*] $(#[$meta])* pub enum $name {
            $($variant => $wire),+
        });
    };
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($variant:ident => $wire:literal),+ $(,)?
        }
    ) => {
        $crate::stable_registry!(@define [] $(#[$meta])* pub enum $name {
            $($variant => $wire),+
        });
    };
    (@define [$($doc:literal),*] $(#[$meta:meta])* pub enum $name:ident {
        $($variant:ident => $wire:literal),+ $(,)?
    }) => {
        $(#[doc = $doc])*
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub enum $name {
            $($variant),+
        }

        impl schemars::JsonSchema for $name {
            fn schema_name() -> schemars::_private::alloc::borrow::Cow<'static, str> {
                schemars::_private::alloc::borrow::Cow::Borrowed(stringify!($name))
            }

            fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                let mut schema = schemars::json_schema!({
                    "type": "string",
                    "enum": [$($wire),+]
                })
                ;
                let description = $crate::normalize_registry_doc(concat!($($doc, " "),*));
                if !description.is_empty() {
                    schema
                        .as_object_mut()
                        .expect("stable registry schema is an object")
                        .insert(
                            "description".into(),
                            schemars::_private::serde_json::Value::String(description),
                        );
                }
                schema
            }
        }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire),+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = <String as serde::Deserialize>::deserialize(deserializer)?;
                match value.as_str() {
                    $($wire => Ok(Self::$variant),)+
                    _ => Err(serde::de::Error::unknown_variant(
                        &value,
                        &[$($wire),+],
                    )),
                }
            }
        }
    };
}

#[doc(hidden)]
pub fn normalize_registry_doc(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

mod artifact;
mod difference_map;
mod encode;
mod error;
mod filmstrip;
mod frame;
mod geometry;
mod measure;
mod motion_history;
mod normalize;
mod parallel;
mod presentation;
mod provenance;
mod render;
mod select;
mod sequence;
mod states;

pub use artifact::{EncodedImage, GeneratedArtifact};
pub use difference_map::{
    DifferenceMapArtifact, DifferenceMapLimits, DifferenceMapParameters, FrequencyMode,
    TimePalette, render_difference_map, render_difference_map_with_analysis,
};
pub use error::{ErrorCode, Result, VisionError};
pub use filmstrip::{
    FilmstripTileLimit, FilmstripTilePlan, PaddingInsets, RationalScale, RegionCoordinateSpace,
    RegionDefinition, RegionFilmstripArtifact, RegionFilmstripLabels, RegionFilmstripParameters,
    RegionFilmstripPlan, RegionFilmstripRenderLimits, SignedPixelRect, TrackedFilmstripParameters,
    TrackedRegion, ViewportMapping, generate_region_filmstrip, generate_tracked_region_filmstrip,
    plan_region_filmstrip, select_indices,
};
pub use frame::{BorrowedFrame, Frame, OwnedFrame, PixelDimensions, PixelFormat, Timestamp};
pub use geometry::{BinaryMask, FrameRegion, PixelRect};
pub use measure::{
    ChangedPixelProportion, ComparisonOutcome, FrameComparison, MeasurementParameters,
    MeasurementVector, PairChangeMasks, SharedAdjacentAnalysis, analyze_adjacent_pairs,
    measure_adjacent, measure_pair,
};
pub use motion_history::{
    MotionDecay, MotionHistoryArtifact, MotionHistoryParameters, MotionHistoryPlan,
    build_motion_history_plan, build_motion_history_plan_with_analysis, generate_motion_history,
    generate_motion_history_with_analysis,
};
pub use normalize::{
    IntegerScale, NormalizationParameters, NormalizedFrame, NormalizedSequence, ProcessingLimits,
    Rgb8, normalize_sequence,
};
pub use presentation::{PresentationTile, PresentedStoryboard, render_storyboard_from_selection};
pub use provenance::{
    AlgorithmDescriptor, ArtifactKind, ArtifactManifest, EvidenceClass, FiniteNumber,
    GeneratorDescriptor, NormalizationKind, NormalizationStep, OutputHash, ParameterValue,
    Parameters, SequenceConsumption, generator_descriptor,
};
pub use render::{
    ArtifactLabels, RenderLimits, StoryboardArtifacts, StoryboardParameters, generate_storyboard,
    generate_storyboard_with_analysis,
};
pub use select::{
    OmittedAnchor, SelectedFrame, SelectionReason, StoryboardSelection, StoryboardTileLimit,
    StoryboardVisualSummary, VisualChangeMoment, select_storyboard_frames,
    select_storyboard_frames_with_analysis,
};
pub use sequence::{
    BorrowedFrameSequence, DeclaredGap, FrameSequence, Marker, OwnedFrameSequence,
    SourceProvenance, TimeRange,
};
