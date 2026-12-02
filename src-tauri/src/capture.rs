//! Captura de tela nativa de alta taxa de quadros.
//!
//! Cada plataforma usa o caminho mais rápido disponível sem cópias nem swaps
//! desnecessários (entregando BGRA ou RGBA nativo direto para o conversor YUV):
//! - Windows: DXGI Desktop Duplication (multi-adaptador AMD/NVIDIA, staging
//!   texture reutilizada, recuperação automática em `DXGI_ERROR_ACCESS_LOST`),
//!   com fallback para `xcap`.
//! - Linux Wayland: `xdg-desktop-portal` + PipeWire nativo (stride-aware,
//!   zero byte-swap no thread do PipeWire, encerramento limpo do loop/sessão).
//! - Linux X11: conexão XCB persistente + MIT-SHM (`XShmGetImage`), com fallback
//!   para `XGetImage`.

#[cfg(target_os = "linux")]
mod linux_wayland;
#[cfg(target_os = "linux")]
mod linux_x11;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(not(target_os = "linux"))]
mod xcap_fallback;

use std::{
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::Instant,
};

/// Ordem de canais de um frame capturado de 4 bytes por pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// R, G, B, A/x (ex.: `xcap` ou PipeWire RGBA/RGBx).
    Rgba,
    /// B, G, R, A/x (ex.: DXGI B8G8R8A8, X11 ZPixmap LSB, PipeWire BGRx/BGRA).
    Bgra,
}

/// Frame capturado com layout contíguo (`data.len() == width * height * 4`).
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub data: Vec<u8>,
    pub captured_at: Instant,
}

/// Pool leve de buffers de 8,3 MB (1080p) para evitar `mmap`/`munmap` e
/// page-faults a cada frame em 1080p60 (~500 MB/s sem reuso).
#[derive(Clone)]
pub struct FramePool {
    tx: SyncSender<Vec<u8>>,
    rx: Arc<Mutex<Receiver<Vec<u8>>>>,
}

impl FramePool {
    pub fn new(capacity: usize) -> Self {
        let (tx, rx) = sync_channel(capacity.max(1));
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
        }
    }

    /// Retira um buffer reutilizado (ou aloca um novo se o pool estiver vazio)
    /// já ajustado para exatamente `len` bytes.
    pub fn checkout(&self, len: usize) -> Vec<u8> {
        let mut buf = self
            .rx
            .lock()
            .ok()
            .and_then(|rx| rx.try_recv().ok())
            .unwrap_or_default();

        if buf.len() != len {
            buf.resize(len, 0);
        }
        buf
    }

    /// Devolve um buffer ao pool. Se o pool já estiver cheio, descarta sem bloquear.
    pub fn recycle(&self, buf: Vec<u8>) {
        if buf.is_empty() {
            return;
        }
        let _ = self.tx.try_send(buf);
    }
}

/// Sessão ativa de captura. Chamar [`CaptureSession::stop`] encerra threads e
/// libera recursos de sistema (DXGI duplication, PipeWire loop, SHM X11).
pub struct CaptureSession {
    backend: &'static str,
    stopper: Box<dyn FnOnce() -> Result<(), String> + Send>,
}

impl CaptureSession {
    pub(crate) fn new(
        backend: &'static str,
        stopper: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Self {
        Self {
            backend,
            stopper: Box::new(stopper),
        }
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend
    }

    pub fn stop(self) -> Result<(), String> {
        (self.stopper)()
    }
}

/// Detecta se a sessão Linux atual está rodando sob Wayland.
#[cfg(target_os = "linux")]
pub fn is_wayland_session() -> bool {
    let has_wayland_display = std::env::var_os("WAYLAND_DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let session_is_wayland = std::env::var("XDG_SESSION_TYPE")
        .map(|v| v.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false);
    has_wayland_display || session_is_wayland
}

/// Inicia a captura nativa para o monitor e taxa alvo.
pub fn start_capture(
    monitor_id: u32,
    target_fps: u32,
    pool: FramePool,
) -> Result<(CaptureSession, Receiver<CapturedFrame>), String> {
    #[cfg(target_os = "windows")]
    {
        match windows::start(monitor_id, target_fps, pool.clone()) {
            Ok(session) => return Ok(session),
            Err(e) => {
                eprintln!("DXGI Desktop Duplication indisponível ({e}); usando fallback xcap");
            }
        }
        xcap_fallback::start(monitor_id, pool)
    }

    #[cfg(target_os = "linux")]
    {
        if is_wayland_session() {
            linux_wayland::start(target_fps, pool)
        } else {
            linux_x11::start(monitor_id, target_fps, pool)
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = target_fps;
        xcap_fallback::start(monitor_id, pool)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_pool_reutiliza_buffer_sem_realocar() {
        let pool = FramePool::new(2);
        let buf = pool.checkout(1024);
        let ptr = buf.as_ptr();
        assert_eq!(buf.len(), 1024);

        pool.recycle(buf);

        let reused = pool.checkout(1024);
        assert_eq!(reused.as_ptr(), ptr);
    }

    #[test]
    fn frame_pool_ajusta_tamanho_em_mudanca_de_resolucao() {
        let pool = FramePool::new(2);
        let buf = pool.checkout(512);
        pool.recycle(buf);

        let bigger = pool.checkout(2048);
        assert_eq!(bigger.len(), 2048);
    }
}
