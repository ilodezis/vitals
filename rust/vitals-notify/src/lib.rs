//! Proactive notification layer: delivery channels, budget/quiet-hours gate,
//! deterministic message composition and the brief narrative guard.

pub mod channels;
pub mod compose;
pub mod delivery;
mod format;
pub mod narrative_guard;
