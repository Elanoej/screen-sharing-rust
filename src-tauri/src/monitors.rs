use xcap::Monitor;

#[derive(serde::Serialize)]
pub struct MonitorInfo {
    pub id: String,
    pub label: String,
}

pub fn list_monitors() -> Result<Vec<MonitorInfo>, String> {
    match Monitor::all() {
        Ok(monitors) if !monitors.is_empty() => monitors
            .into_iter()
            .map(|monitor| {
                let id = monitor.id().map_err(|e| e.to_string())?;
                let name = monitor.name().map_err(|e| e.to_string())?;
                let width = monitor.width().map_err(|e| e.to_string())?;
                let height = monitor.height().map_err(|e| e.to_string())?;
                let primary = monitor.is_primary().map_err(|e| e.to_string())?;

                Ok(MonitorInfo {
                    id: id.to_string(),
                    label: format!(
                        "{name} · {width}×{height}{}",
                        if primary { " (principal)" } else { "" }
                    ),
                })
            })
            .collect(),
        other => {
            // No Linux Wayland puro (sem XWayland), `xcap::Monitor::all()` falha
            // porque tenta abrir RandR no X11 — mas o portal xdg-desktop-portal
            // ainda permite escolher o monitor/janela normalmente.
            #[cfg(target_os = "linux")]
            if crate::capture::is_wayland_session() {
                return Ok(vec![MonitorInfo {
                    id: "0".to_string(),
                    label: "Escolher tela via portal Wayland".to_string(),
                }]);
            }

            match other {
                Ok(_) => Ok(Vec::new()),
                Err(e) => Err(e.to_string()),
            }
        }
    }
}

#[allow(dead_code)]
pub fn get_monitor_by_id(id: u32) -> Result<Monitor, String> {
    let monitors = Monitor::all().map_err(|e| e.to_string())?;
    monitors
        .into_iter()
        .find(|m| m.id().map(|mid| mid == id).unwrap_or(false))
        .ok_or_else(|| format!("Monitor com id {id} não encontrado"))
}
