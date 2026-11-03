//! Native desktop views and an explicit synthetic validation probe.

mod desktop;
mod desktop_tray;
mod forms;
mod localization;
mod model;
mod notifications;
mod probe;
mod startup;
mod tasks;
mod tray;

pub use desktop::{DesktopOptions, run_desktop};
pub use probe::run_probe;
