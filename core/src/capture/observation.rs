use crate::protocol::{
    AdmissionEpoch, DeviceId, Evidence, GeometryId, ObservationId, RecordTime, ipc::ForegroundAtReceipt,
};

/// Private input identity and receipt evidence used until classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProvisionalInputObservation {
    pub id: ObservationId,
    pub admission: AdmissionEpoch,
    pub time: RecordTime,
    pub kind: ProvisionalInputKind,
    pub geometry: Evidence<GeometryId>,
    pub device: Option<DeviceId>,
    pub foreground_at_receipt: Option<ForegroundAtReceipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProvisionalInputKind {
    PreMotion,
    PreAction,
    Next,
    Scroll { axis: super::input::WheelAxis },
}
