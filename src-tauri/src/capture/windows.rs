//! Captura nativa no Windows via DXGI Desktop Duplication (`IDXGIOutputDuplication`),
//! projetada para 1080p60fps em GPUs AMD, NVIDIA e notebooks híbridos (iGPU + dGPU):
//!
//! - Percorre **todos** os adaptadores DXGI (`IDXGIFactory1::EnumAdapters1`) e cria o
//!   `ID3D11Device` diretamente no adaptador que controla o monitor selecionado.
//! - Reutiliza **uma única** staging texture `D3D11_USAGE_STAGING` (recriada apenas se
//!   a resolução mudar), eliminando alocações de GPU por frame.
//! - Entrega `PixelFormat::Bgra` nativo direto no [`FramePool`], sem byte-swap escalar
//!   nem chamadas de registro (`RegGetValueW`) por frame.
//! - Recupera automaticamente de `DXGI_ERROR_ACCESS_LOST` (UAC, Alt-Tab em tela cheia,
//!   troca de resolução, bloqueio de tela).
//! - Encerra a thread e libera `IDXGIOutputDuplication` de forma limpa no `stop()`.

use std::{
    ffi::c_void,
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HMODULE, LPARAM, RECT, TRUE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
                D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11Resource, ID3D11Texture2D,
            },
            Dxgi::{
                CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
                DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter, IDXGIFactory1, IDXGIOutput1,
                IDXGIOutputDuplication, IDXGIResource,
            },
            Gdi::{EnumDisplayMonitors, HDC, HMONITOR},
        },
    },
    core::{BOOL, Interface},
};

use super::{CaptureSession, CapturedFrame, FramePool, PixelFormat};

extern "system" fn enum_monitors_proc(
    h_monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    state: LPARAM,
) -> BOOL {
    unsafe {
        let list = &mut *(state.0 as *mut Vec<HMONITOR>);
        list.push(h_monitor);
        TRUE
    }
}

fn find_hmonitor(monitor_id: u32) -> Result<HMONITOR, String> {
    let mut monitors: Vec<HMONITOR> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_proc),
            LPARAM((&mut monitors as *mut Vec<HMONITOR>) as isize),
        )
        .ok()
        .map_err(|e| format!("EnumDisplayMonitors falhou: {e}"))?;
    }

    if let Some(&h) = monitors
        .iter()
        .find(|h| (h.0 as usize as u32) == monitor_id)
    {
        return Ok(h);
    }

    monitors
        .into_iter()
        .next()
        .ok_or_else(|| format!("Monitor com id {monitor_id} não encontrado"))
}

struct DuplicationState {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
}

impl DuplicationState {
    fn open(target_monitor: HMONITOR) -> Result<(Self, String), String> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 falhou: {e}"))?;

            let mut adapter_idx = 0u32;
            while let Ok(adapter1) = factory.EnumAdapters1(adapter_idx) {
                adapter_idx += 1;

                let mut output_idx = 0u32;
                while let Ok(output) = adapter1.EnumOutputs(output_idx) {
                    output_idx += 1;

                    let desc = match output.GetDesc() {
                        Ok(d) => d,
                        Err(_) => continue,
                    };
                    if desc.Monitor != target_monitor {
                        continue;
                    }

                    let adapter_desc = adapter1.GetDesc1().ok();
                    let adapter_name = adapter_desc
                        .map(|d| {
                            let end = d
                                .Description
                                .iter()
                                .position(|&c| c == 0)
                                .unwrap_or(d.Description.len());
                            String::from_utf16_lossy(&d.Description[..end])
                        })
                        .unwrap_or_else(|| "DXGI Adapter".to_string());

                    let base_adapter: IDXGIAdapter = adapter1
                        .cast()
                        .map_err(|e| format!("cast IDXGIAdapter falhou: {e}"))?;

                    let mut device: Option<ID3D11Device> = None;
                    let mut context: Option<ID3D11DeviceContext> = None;
                    D3D11CreateDevice(
                        &base_adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                    .map_err(|e| format!("D3D11CreateDevice ({adapter_name}) falhou: {e}"))?;

                    let device = device
                        .ok_or_else(|| "D3D11CreateDevice retornou device nulo".to_string())?;
                    let context = context
                        .ok_or_else(|| "D3D11CreateDevice retornou context nulo".to_string())?;

                    let output1: IDXGIOutput1 = output
                        .cast()
                        .map_err(|e| format!("cast IDXGIOutput1 falhou: {e}"))?;
                    let duplication = output1
                        .DuplicateOutput(&device)
                        .map_err(|e| format!("DuplicateOutput ({adapter_name}) falhou: {e}"))?;

                    return Ok((
                        Self {
                            device,
                            context,
                            duplication,
                            staging: None,
                        },
                        adapter_name,
                    ));
                }
            }

            Err("Monitor selecionado não encontrado em nenhum adaptador DXGI".to_string())
        }
    }

    fn ensure_staging(
        &mut self,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<&ID3D11Texture2D, String> {
        let need_new = match &self.staging {
            Some((w, h, _)) => *w != src_desc.Width || *h != src_desc.Height,
            None => true,
        };

        if need_new {
            let mut staging_desc = *src_desc;
            staging_desc.MipLevels = 1;
            staging_desc.ArraySize = 1;
            staging_desc.SampleDesc.Count = 1;
            staging_desc.SampleDesc.Quality = 0;
            staging_desc.BindFlags = 0;
            staging_desc.MiscFlags = 0;
            staging_desc.Usage = D3D11_USAGE_STAGING;
            staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;

            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D staging falhou: {e}"))?;
            }
            let tex = tex.ok_or_else(|| "CreateTexture2D retornou textura nula".to_string())?;
            self.staging = Some((src_desc.Width, src_desc.Height, tex));
        }

        Ok(&self.staging.as_ref().unwrap().2)
    }

    fn read_texture(
        &mut self,
        source_texture: &ID3D11Texture2D,
        pool: &FramePool,
    ) -> Result<CapturedFrame, String> {
        unsafe {
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            source_texture.GetDesc(&mut src_desc);

            let width = src_desc.Width;
            let height = src_desc.Height;
            let row_bytes = width as usize * 4;
            let total_bytes = row_bytes * height as usize;

            let staging_tex = self.ensure_staging(&src_desc)?.clone();
            let staging_res: ID3D11Resource = staging_tex
                .cast()
                .map_err(|e| format!("cast staging ID3D11Resource falhou: {e}"))?;
            let source_res: ID3D11Resource = source_texture
                .cast()
                .map_err(|e| format!("cast source ID3D11Resource falhou: {e}"))?;

            self.context.CopyResource(&staging_res, &source_res);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("D3D11 Map staging falhou: {e}"))?;

            let mut data = pool.checkout(total_bytes);
            let src_ptr = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;

            if pitch == row_bytes {
                let src_slice = slice::from_raw_parts(src_ptr, total_bytes);
                data.copy_from_slice(src_slice);
            } else {
                for row in 0..height as usize {
                    let src_row = slice::from_raw_parts(src_ptr.add(row * pitch), row_bytes);
                    let dst_off = row * row_bytes;
                    data[dst_off..dst_off + row_bytes].copy_from_slice(src_row);
                }
            }

            self.context.Unmap(&staging_res, 0);

            Ok(CapturedFrame {
                width,
                height,
                format: PixelFormat::Bgra,
                data,
                captured_at: Instant::now(),
            })
        }
    }
}

pub fn start(
    monitor_id: u32,
    target_fps: u32,
    pool: FramePool,
) -> Result<(CaptureSession, Receiver<CapturedFrame>), String> {
    let h_monitor = find_hmonitor(monitor_id)?;
    let monitor_raw = h_monitor.0 as isize;
    let min_readback_interval = Duration::from_secs_f64(0.80 / target_fps.max(1) as f64);

    let (tx, rx) = sync_channel::<CapturedFrame>(2);
    let (init_tx, init_rx) = sync_channel::<Result<String, String>>(1);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let flag = stop_flag.clone();

    let handle = thread::Builder::new()
        .name("capture-dxgi".into())
        .spawn(move || {
            let target = HMONITOR(monitor_raw as *mut c_void);
            let (mut state, adapter_name) = match DuplicationState::open(target) {
                Ok(v) => v,
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };

            println!("Captura DXGI ativa no adaptador: {adapter_name}");
            let _ = init_tx.send(Ok(adapter_name));

            let mut got_first_frame = false;
            let mut last_readback: Option<Instant> = None;

            while !flag.load(Ordering::Relaxed) {
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;

                let acquire = unsafe {
                    state
                        .duplication
                        .AcquireNextFrame(50, &mut frame_info, &mut resource)
                };

                match acquire {
                    Ok(()) => {
                        let has_desktop_update = !got_first_frame
                            || frame_info.LastPresentTime != 0
                            || frame_info.AccumulatedFrames > 0;
                        let within_budget = last_readback
                            .map(|t| t.elapsed() >= min_readback_interval)
                            .unwrap_or(true);

                        let read_result = if has_desktop_update && within_budget {
                            match resource.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                                Some(tex) => Some(state.read_texture(&tex, &pool)),
                                None => None,
                            }
                        } else {
                            None
                        };

                        // Sempre libera o frame adquirido antes de enviar ou continuar.
                        let _ = unsafe { state.duplication.ReleaseFrame() };

                        if let Some(Ok(frame)) = read_result {
                            got_first_frame = true;
                            last_readback = Some(frame.captured_at);
                            match tx.try_send(frame) {
                                Ok(()) => {}
                                Err(TrySendError::Full(dropped)) => pool.recycle(dropped.data),
                                Err(TrySendError::Disconnected(_)) => break,
                            }
                        } else if let Some(Err(e)) = read_result {
                            eprintln!("capture-dxgi: leitura de textura falhou: {e}");
                        }
                    }
                    Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        continue;
                    }
                    Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => {
                        eprintln!("capture-dxgi: DXGI_ERROR_ACCESS_LOST, recriando duplicação…");
                        got_first_frame = false;
                        // Reabre em loop até conseguir ou stop_flag ser acionado.
                        while !flag.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(50));
                            match DuplicationState::open(target) {
                                Ok((new_state, _)) => {
                                    state = new_state;
                                    break;
                                }
                                Err(e) => {
                                    eprintln!("capture-dxgi: aguardando retomada ({e})");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        eprintln!("capture-dxgi: erro em AcquireNextFrame ({err}), encerrando");
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("Falha ao iniciar thread capture-dxgi: {e}"))?;

    match init_rx.recv() {
        Ok(Ok(_adapter)) => {}
        Ok(Err(e)) => {
            let _ = handle.join();
            return Err(e);
        }
        Err(_) => {
            let _ = handle.join();
            return Err("Thread capture-dxgi encerrou antes de inicializar".to_string());
        }
    }

    let session = CaptureSession::new("windows-dxgi", move || {
        stop_flag.store(true, Ordering::Relaxed);
        let _ = handle.join();
        Ok(())
    });

    Ok((session, rx))
}
