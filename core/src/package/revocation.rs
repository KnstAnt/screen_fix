//! Accepted-event evidence and final temporal decisions for ordinary media.
pub(crate) mod timeline;
pub(crate) mod journal;
pub(crate) mod index;
mod reconcile;
#[cfg(all(test, target_os = "windows"))]
pub(crate) use reconcile::{Observation, ObservationKind};
pub(crate) mod raw;

pub(crate) mod domains;
pub(crate) mod history;
pub(crate) mod mapping;
pub(crate) mod rows;

#[cfg(test)]
mod repair_tests;
