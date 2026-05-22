//! Control logic subsystem: decide fan duty cycles from sensor readings.
//!
//! The controller is a pure function — no I/O, no global state — so it can be
//! tested exhaustively and deterministically. This module currently provides
//! the response-curve building block; the filters and the `Controller` engine
//! are added in a later milestone.

mod curve;

pub use curve::{PiecewisePoint, ResponseCurve};
