use std::num::NonZeroU32;

use crate::protocol::{
    AdmissionEpoch, FrameId, GeometryId, PhysicalRect, SessionTimeUs, UncertaintyUs,
};

/// The generation of a foreground approval interval. Each new interval of
/// one capture policy has a higher generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(transparent)]
pub struct ApprovalGeneration(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MonitorGeometry {
    pub id: GeometryId,
    pub bounds: PhysicalRect,
    /// Null when the monitor's DPI could not be read (VID-9).
    pub dpi_x: Option<NonZeroU32>,
    pub dpi_y: Option<NonZeroU32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureColor {
    Sdr,
    HdrToneMappedToSdr,
    #[serde(rename = "system_bgra8")]
    HdrSystemBgra8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameExtent {
    pub width: NonZeroU32,
    pub height: NonZeroU32,
}

impl FrameExtent {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        Some(Self { width: NonZeroU32::new(width)?, height: NonZeroU32::new(height)? })
    }
}

/// Metadata for one actual capture. The native image lease belongs to its platform owner.
#[derive(Debug, Clone)]
pub struct FrameMetadata {
    pub(crate) capture_source: crate::package::metadata::SelectedSourceKind,
    pub id: FrameId,
    pub geometry: MonitorGeometry,
    pub admission: AdmissionEpoch,
    pub approval_generation: Option<ApprovalGeneration>,
    pub source_t_us: SessionTimeUs,
    pub recv_t_us: SessionTimeUs,
    pub source_uncertainty_us: Option<UncertaintyUs>,
    pub color: CaptureColor,
    pub extent: FrameExtent,
}

impl FrameMetadata {
    pub(crate) fn retained_source(&self) -> (AdmissionEpoch, crate::package::revocation::timeline::Bounds) {
        let width = self.source_uncertainty_us.map_or(0, |width| width.0);
        (self.admission, crate::package::revocation::timeline::Bounds {
            earliest: SessionTimeUs(self.source_t_us.0.saturating_sub_unsigned(width)),
            latest: SessionTimeUs(self.source_t_us.0.saturating_add_unsigned(width)),
        })
    }
}
