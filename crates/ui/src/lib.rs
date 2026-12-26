//! The phone-shaped mirror window.
mod app;
mod clip;
mod crash;
mod hooks;
mod log;
mod menu;
pub mod keymap;
pub mod layout;
mod render;
pub mod scroll;
mod settings;
mod setup;
mod shell;
mod touchpad;

pub use app::{System, run};
pub use crash::{offer_crash_report, write_crash_report};
pub use log::{log_to_file, migrate_data};
pub use shell::{end_earlier_version, fatal, media_foundation, single_instance, starts_off};
