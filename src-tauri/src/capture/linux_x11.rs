//! Captura nativa no Linux X11 usando conexão XCB persistente + MIT-SHM
//! (`XShmGetImage`), com fallback automático para `XGetImage`.
//!
//! Comparado ao `xcap` no X11 (que abre nova conexão X11 e faz swap pixel a pixel
//! a cada frame), MIT-SHM lê 1080p diretamente da memória compartilhada em ~1–2 ms
//! em BGRA nativo — pronto para conversão SIMD direta para NV12/I420.

use std::{
    ptr, slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use xcb::{
    Connection, Xid,
    randr::GetMonitors,
    shm,
    x::{Drawable, GetImage, ImageFormat, ImageOrder, Window},
};

use super::{CaptureSession, CapturedFrame, FramePool, PixelFormat};

#[derive(Debug, Clone, Copy)]
struct MonitorRect {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

/// Descobre o retângulo físico (em pixels do X11, sem divisão por DPI) do monitor.
fn resolve_monitor_rect(conn: &Connection, root: Window, monitor_id: u32) -> MonitorRect {
    let cookie = conn.send_request(&GetMonitors {
        window: root,
        get_active: true,
    });

    if let Ok(reply) = conn.wait_for_reply(cookie) {
        let mut fallback_primary: Option<MonitorRect> = None;
        let mut fallback_first: Option<MonitorRect> = None;

        for info in reply.monitors() {
            let rect = MonitorRect {
                x: info.x(),
                y: info.y(),
                width: info.width(),
                height: info.height(),
            };
            if rect.width == 0 || rect.height == 0 {
                continue;
            }
            if fallback_first.is_none() {
                fallback_first = Some(rect);
            }
            if info.primary() {
                fallback_primary = Some(rect);
            }
            if info
                .outputs()
                .iter()
                .any(|out| out.resource_id() == monitor_id)
            {
                return rect;
            }
        }

        if let Some(rect) = fallback_primary.or(fallback_first) {
            return rect;
        }
    }

    let screen = conn.get_setup().roots().next().expect("X11 sem screen");
    MonitorRect {
        x: 0,
        y: 0,
        width: screen.width_in_pixels(),
        height: screen.height_in_pixels(),
    }
}

/// Segmento SysV SHM anexado ao servidor X11, com limpeza automática no `Drop`.
struct ShmRegion<'a> {
    conn: &'a Connection,
    seg: shm::Seg,
    ptr: *mut u8,
    len: usize,
}

impl<'a> ShmRegion<'a> {
    fn attach(conn: &'a Connection, len: usize) -> Result<Self, String> {
        let ver_cookie = conn.send_request(&shm::QueryVersion {});
        conn.wait_for_reply(ver_cookie)
            .map_err(|e| format!("MIT-SHM indisponível: {e}"))?;

        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            return Err(format!(
                "shmget({len}) falhou: {}",
                std::io::Error::last_os_error()
            ));
        }

        let raw_ptr = unsafe { libc::shmat(shmid, ptr::null(), 0) };
        // Marca para remoção imediata assim que todos os processos desanexarem,
        // garantindo que não vazam segmentos SHM mesmo em caso de crash.
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
        }

        if raw_ptr == (-1isize) as *mut libc::c_void || raw_ptr.is_null() {
            return Err(format!("shmat falhou: {}", std::io::Error::last_os_error()));
        }

        let seg: shm::Seg = conn.generate_id();
        let attach_cookie = conn.send_request_checked(&shm::Attach {
            shmseg: seg,
            shmid: shmid as u32,
            read_only: false,
        });
        if let Err(e) = conn.check_request(attach_cookie) {
            unsafe {
                libc::shmdt(raw_ptr);
            }
            return Err(format!("XShmAttach falhou: {e}"));
        }

        Ok(Self {
            conn,
            seg,
            ptr: raw_ptr.cast::<u8>(),
            len,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ShmRegion<'_> {
    fn drop(&mut self) {
        let cookie = self
            .conn
            .send_request_checked(&shm::Detach { shmseg: self.seg });
        let _ = self.conn.check_request(cookie);
        unsafe {
            libc::shmdt(self.ptr.cast::<libc::c_void>());
        }
    }
}

pub fn start(
    monitor_id: u32,
    target_fps: u32,
    pool: FramePool,
) -> Result<(CaptureSession, Receiver<CapturedFrame>), String> {
    // Valida conexão X11 de forma síncrona antes de subir a thread.
    let (conn, screen_num) =
        Connection::connect(None).map_err(|e| format!("Falha ao conectar no X11: {e}"))?;
    let screen = conn
        .get_setup()
        .roots()
        .nth(screen_num as usize)
        .ok_or_else(|| "Tela X11 padrão não encontrada".to_string())?;
    let root = screen.root();
    let depth = screen.root_depth();
    let byte_order = conn.get_setup().image_byte_order();
    let bpp = conn
        .get_setup()
        .pixmap_formats()
        .iter()
        .find(|fmt| fmt.depth() == depth)
        .map(|fmt| fmt.bits_per_pixel())
        .unwrap_or(32);

    if bpp != 32 {
        return Err(format!(
            "Profundidade X11 não suportada para captura rápida: depth={depth} bpp={bpp}"
        ));
    }

    let rect = resolve_monitor_rect(&conn, root, monitor_id);
    let pixel_format = match byte_order {
        ImageOrder::LsbFirst => PixelFormat::Bgra,
        ImageOrder::MsbFirst => PixelFormat::Rgba,
    };

    // Verifica se MIT-SHM funciona para reportar o nome exato do backend.
    let frame_bytes = rect.width as usize * rect.height as usize * 4;
    let shm_available = ShmRegion::attach(&conn, frame_bytes).is_ok();
    drop(conn);

    let backend_name = if shm_available {
        "x11-shm"
    } else {
        "x11-getimage"
    };

    let (tx, rx) = sync_channel::<CapturedFrame>(2);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let flag = stop_flag.clone();
    let fps = target_fps.max(1);

    let handle = thread::Builder::new()
        .name("capture-x11".into())
        .spawn(move || {
            let Ok((conn, _)) = Connection::connect(None) else {
                eprintln!("capture-x11: falha ao abrir conexão X11 na thread");
                return;
            };

            let shm = if shm_available {
                ShmRegion::attach(&conn, frame_bytes).ok()
            } else {
                None
            };

            let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
            let mut next_tick = Instant::now();

            while !flag.load(Ordering::Relaxed) {
                let now = Instant::now();
                if now < next_tick {
                    thread::sleep(next_tick - now);
                }

                // Avança o prazo sem acumular atraso se a captura demorou mais de 1 período.
                next_tick += frame_interval;
                let after_wait = Instant::now();
                if next_tick + frame_interval < after_wait {
                    next_tick = after_wait + frame_interval;
                }

                let mut buf = pool.checkout(frame_bytes);
                let ok = if let Some(ref shm) = shm {
                    let cookie = conn.send_request(&shm::GetImage {
                        drawable: Drawable::Window(root),
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                        plane_mask: u32::MAX,
                        format: ImageFormat::ZPixmap as u8,
                        shmseg: shm.seg,
                        offset: 0,
                    });
                    match conn.wait_for_reply(cookie) {
                        Ok(_) => {
                            buf.copy_from_slice(shm.as_slice());
                            true
                        }
                        Err(e) => {
                            eprintln!("capture-x11: XShmGetImage falhou: {e}");
                            false
                        }
                    }
                } else {
                    let cookie = conn.send_request(&GetImage {
                        format: ImageFormat::ZPixmap,
                        drawable: Drawable::Window(root),
                        x: rect.x,
                        y: rect.y,
                        width: rect.width,
                        height: rect.height,
                        plane_mask: u32::MAX,
                    });
                    match conn.wait_for_reply(cookie) {
                        Ok(reply) => {
                            let data = reply.data();
                            if data.len() == frame_bytes {
                                buf.copy_from_slice(data);
                                true
                            } else {
                                false
                            }
                        }
                        Err(e) => {
                            eprintln!("capture-x11: XGetImage falhou: {e}");
                            false
                        }
                    }
                };

                if !ok {
                    pool.recycle(buf);
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }

                let frame = CapturedFrame {
                    width: rect.width as u32,
                    height: rect.height as u32,
                    format: pixel_format,
                    data: buf,
                    captured_at: Instant::now(),
                };

                match tx.try_send(frame) {
                    Ok(()) => {}
                    Err(TrySendError::Full(dropped)) => pool.recycle(dropped.data),
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
        })
        .map_err(|e| format!("Falha ao iniciar thread capture-x11: {e}"))?;

    let session = CaptureSession::new(backend_name, move || {
        stop_flag.store(true, Ordering::Relaxed);
        let _ = handle.join();
        Ok(())
    });

    Ok((session, rx))
}
