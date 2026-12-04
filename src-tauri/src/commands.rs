use std::sync::Mutex;

use tauri::ipc::{Channel, InvokeResponseBody};

use crate::monitors::{self, MonitorInfo};
use crate::streaming::{self, Recording, ShareConfig};

#[tauri::command]
pub fn is_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        let has_wayland = std::env::var_os("WAYLAND_DISPLAY")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let is_wayland_type = std::env::var("XDG_SESSION_TYPE")
            .map(|v| v.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false);
        has_wayland || is_wayland_type
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[tauri::command]
pub fn available_monitors() -> Result<Vec<MonitorInfo>, String> {
    monitors::list_monitors()
}

#[tauri::command]
pub fn start_share(
    config: ShareConfig,
    on_chunk: Channel<InvokeResponseBody>,
    state: tauri::State<Mutex<Option<Recording>>>,
) -> Result<(), String> {
    let rec = streaming::start_recording(config, on_chunk)?;
    let previous = state.lock().unwrap().replace(rec);
    if let Some(previous) = previous {
        previous.stop()?;
    }

    Ok(())
}

#[tauri::command]
pub fn stop_share(state: tauri::State<Mutex<Option<Recording>>>) -> Result<(), String> {
    if let Some(rec) = state.lock().unwrap().take() {
        rec.stop()?;
    };
    Ok(())
}
