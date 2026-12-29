//! Stable adapter contract for larkline.
//!
//! This crate contains port traits and the DTOs exchanged across the
//! application boundary. It depends only on `larkline-kernel` and shared
//! display helpers, never on `larkline-core` application services.

pub mod model;
pub mod ports;
pub mod presentation;
