mod config;

pub use config::{MaestroSystemConfig, SystemCustomSettings};

mod error;
pub use error::DaemonError;

pub mod engine;
pub mod gate;
pub mod logging;
pub mod platform;
#[cfg(any(windows, all(test, target_os = "linux")))]
pub mod ring;
pub mod service;
pub mod watcher;

#[cfg(windows)]
mod shm;
#[cfg(windows)]
pub mod supervisor;
#[cfg(windows)]
pub mod windows_driver;
