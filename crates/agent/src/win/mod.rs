//! Everything that calls Windows.

pub mod desktop;
pub mod input;
pub mod install;
pub mod screen;
pub mod service;
pub mod spawn;
pub mod ui;

/// Writes one line to the Windows event log under the source `Farsight`.
pub fn log_event(_text: &str) {
    todo!()
}
