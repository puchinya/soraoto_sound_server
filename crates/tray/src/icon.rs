//! Soraoto icons for the system tray.
//!
//! - macOS: single-color silhouette (sky blue when ON, white when OFF).
//! - Windows: full-color Soraoto icon when ON, grayscale-toned icon when OFF.

use elwindui::core::graphics::{BitmapImage, IconSource, ImageSource};
use std::sync::{Arc, OnceLock};

#[cfg(target_os = "macos")]
const SORAOTO_TRAY_ON_PNG: &[u8] = include_bytes!("../assets/soraoto-tray-on.png");
#[cfg(target_os = "macos")]
const SORAOTO_TRAY_OFF_PNG: &[u8] = include_bytes!("../assets/soraoto-tray-off.png");

#[cfg(not(target_os = "macos"))]
const SORAOTO_TRAY_ON_PNG: &[u8] = include_bytes!("../assets/soraoto-icon-512.png");
#[cfg(not(target_os = "macos"))]
const SORAOTO_TRAY_OFF_PNG: &[u8] = include_bytes!("../assets/soraoto-icon-stopped-512.png");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayVisualState {
    Starting,
    RunningIdle,
    RunningConnected,
    WaitingApproval,
    Stopped,
    Error,
}

/// Returns the Soraoto tray icon for the current server state.
pub fn tray_icon(state: TrayVisualState) -> IconSource {
    static ON_BITMAP: OnceLock<BitmapImage> = OnceLock::new();
    static OFF_BITMAP: OnceLock<BitmapImage> = OnceLock::new();

    let bitmap = match state {
        TrayVisualState::Stopped | TrayVisualState::Starting => OFF_BITMAP
            .get_or_init(|| BitmapImage::from_encoded(Arc::<[u8]>::from(SORAOTO_TRAY_OFF_PNG)))
            .clone(),
        TrayVisualState::RunningIdle
        | TrayVisualState::RunningConnected
        | TrayVisualState::WaitingApproval
        | TrayVisualState::Error => ON_BITMAP
            .get_or_init(|| BitmapImage::from_encoded(Arc::<[u8]>::from(SORAOTO_TRAY_ON_PNG)))
            .clone(),
    };
    IconSource::Image(ImageSource::Raster(bitmap))
}
