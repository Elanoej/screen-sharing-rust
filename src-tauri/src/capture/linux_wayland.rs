//! Captura nativa no Linux Wayland usando `xdg-desktop-portal` (`ashpd`) +
//! PipeWire (`pipewire`), otimizada para 1080p60fps em GPUs AMD e NVIDIA:
//!
//! - Negocia framerate alvo (ex.: 60/1 em vez do 24/1 fixo do `xcap`).
//! - Aceita `BGRx`, `BGRA`, `RGBx`, `RGBA` e `RGB` sem fazer byte-swap escalar
//!   de 8,3 MB no callback do PipeWire (o conversor YUV consome BGRA/RGBA direto).
//! - Respeita `chunk.offset()` e `chunk.stride()` (essencial em alinhamentos de
//!   256 bytes de GPUs AMD).
//! - Encerra o `MainLoop` do PipeWire e fecha a sessão do portal ao parar,
//!   evitando vazamento de threads e sessões.

use std::{
    io::Cursor,
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TrySendError, sync_channel},
    },
    thread,
    time::Instant,
};

use ashpd::desktop::{
    Session,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use pipewire::{
    channel as pw_channel,
    context::ContextRc,
    keys::{MEDIA_CATEGORY, MEDIA_ROLE, MEDIA_TYPE},
    main_loop::MainLoopRc,
    properties,
    spa::{
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{self, Pod, serialize::PodSerializer},
        utils::{Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{StreamFlags, StreamRc},
};

use super::{CaptureSession, CapturedFrame, FramePool, PixelFormat};

struct ListenerState {
    format: VideoInfoRaw,
}

fn open_portal_stream() -> Result<(Session<Screencast>, u32, OwnedFd), String> {
    pollster::block_on(async {
        let proxy = Screencast::new()
            .await
            .map_err(|e| format!("Portal Screencast indisponível: {e}"))?;

        let session = proxy
            .create_session(Default::default())
            .await
            .map_err(|e| format!("Falha ao criar sessão de screencast: {e}"))?;

        let mut opts =
            SelectSourcesOptions::default().set_sources(SourceType::MONITOR | SourceType::WINDOW);

        if let Ok(modes) = proxy.available_cursor_modes().await {
            if modes.contains(CursorMode::EMBEDDED) {
                opts = opts.set_cursor_mode(CursorMode::EMBEDDED);
            }
        }

        proxy
            .select_sources(&session, opts)
            .await
            .map_err(|e| format!("Falha ao selecionar fontes no portal: {e}"))?;

        let response = proxy
            .start(&session, None, Default::default())
            .await
            .map_err(|e| format!("Falha ao iniciar portal de screencast: {e}"))?
            .response()
            .map_err(|e| format!("Seleção de tela cancelada ou negada: {e}"))?;

        let stream = response
            .streams()
            .first()
            .ok_or_else(|| "Nenhum stream retornado pelo portal Wayland".to_string())?;
        let node_id = stream.pipe_wire_node_id();

        let fd = proxy
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(|e| format!("Falha ao abrir FD PipeWire do portal: {e}"))?;

        Ok((session, node_id, fd))
    })
}

/// Copia um frame 4-bytes/pixel respeitando `offset` e `stride` para `dst` contíguo.
fn copy_strided_4bpp(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
) -> bool {
    let row_bytes = width * 4;
    if stride == row_bytes || stride == 0 {
        if src.len() < row_bytes * height {
            return false;
        }
        dst.copy_from_slice(&src[..row_bytes * height]);
        return true;
    }

    if stride < row_bytes || src.len() < stride * (height - 1) + row_bytes {
        return false;
    }

    for y in 0..height {
        let s = y * stride;
        let d = y * row_bytes;
        dst[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
    }
    true
}

pub fn start(
    target_fps: u32,
    pool: FramePool,
) -> Result<(CaptureSession, Receiver<CapturedFrame>), String> {
    let (portal_session, node_id, pw_fd) = open_portal_stream()?;

    let (tx, rx) = sync_channel::<CapturedFrame>(2);
    let (quit_tx, quit_rx) = pw_channel::channel::<()>();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let flag = stop_flag.clone();
    let fps = target_fps.max(1);

    let handle = thread::Builder::new()
        .name("capture-wayland".into())
        .spawn(move || {
            pipewire::init();

            let Ok(main_loop) = MainLoopRc::new(None) else {
                eprintln!("capture-wayland: falha ao criar PipeWire MainLoop");
                return;
            };
            let Ok(context) = ContextRc::new(&main_loop, None) else {
                eprintln!("capture-wayland: falha ao criar PipeWire Context");
                return;
            };
            let Ok(core) = context.connect_fd_rc(pw_fd, None) else {
                eprintln!("capture-wayland: falha ao conectar no PipeWire via FD do portal");
                return;
            };

            let Ok(stream) = StreamRc::new(
                core.clone(),
                "screen-sharing-rust",
                properties::properties! {
                    *MEDIA_TYPE => "Video",
                    *MEDIA_CATEGORY => "Capture",
                    *MEDIA_ROLE => "Screen",
                },
            ) else {
                eprintln!("capture-wayland: falha ao criar PipeWire Stream");
                return;
            };

            let user_data = ListenerState {
                format: Default::default(),
            };

            let _listener = match stream
                .add_local_listener_with_user_data(user_data)
                .param_changed(|_, state, id, param| {
                    let Some(param) = param else { return };
                    if id != ParamType::Format.as_raw() {
                        return;
                    }
                    let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                        return;
                    };
                    if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                        return;
                    }
                    let _ = state.format.parse(param);
                })
                .process(move |stream, state| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }

                    let datas = buffer.datas_mut();
                    if datas.is_empty() {
                        return;
                    }

                    let size = state.format.size();
                    let (w, h) = (size.width as usize, size.height as usize);
                    if w == 0 || h == 0 {
                        return;
                    }

                    let chunk = datas[0].chunk();
                    let offset = chunk.offset() as usize;
                    let chunk_size = chunk.size() as usize;
                    let stride = chunk.stride().max(0) as usize;
                    if chunk_size == 0 {
                        return;
                    }

                    let Some(raw) = datas[0].data() else {
                        return;
                    };
                    if offset + chunk_size > raw.len() {
                        return;
                    }
                    let src = &raw[offset..offset + chunk_size];

                    let mut dst = pool.checkout(w * h * 4);
                    let pixel_format = match state.format.format() {
                        VideoFormat::BGRx | VideoFormat::BGRA => {
                            if !copy_strided_4bpp(src, &mut dst, w, h, stride) {
                                pool.recycle(dst);
                                return;
                            }
                            PixelFormat::Bgra
                        }
                        VideoFormat::RGBx | VideoFormat::RGBA => {
                            if !copy_strided_4bpp(src, &mut dst, w, h, stride) {
                                pool.recycle(dst);
                                return;
                            }
                            PixelFormat::Rgba
                        }
                        VideoFormat::RGB => {
                            let src_stride = if stride >= w * 3 { stride } else { w * 3 };
                            if src.len() < src_stride * (h - 1) + w * 3 {
                                pool.recycle(dst);
                                return;
                            }
                            for y in 0..h {
                                let row = &src[y * src_stride..y * src_stride + w * 3];
                                let out = &mut dst[y * w * 4..(y + 1) * w * 4];
                                for (s, d) in row.chunks_exact(3).zip(out.chunks_exact_mut(4)) {
                                    d[0] = s[0];
                                    d[1] = s[1];
                                    d[2] = s[2];
                                    d[3] = 255;
                                }
                            }
                            PixelFormat::Rgba
                        }
                        other => {
                            eprintln!("capture-wayland: formato PipeWire não suportado: {other:?}");
                            pool.recycle(dst);
                            return;
                        }
                    };

                    let frame = CapturedFrame {
                        width: size.width,
                        height: size.height,
                        format: pixel_format,
                        data: dst,
                        captured_at: Instant::now(),
                    };

                    match tx.try_send(frame) {
                        Ok(()) => {}
                        Err(TrySendError::Full(dropped)) => pool.recycle(dropped.data),
                        Err(TrySendError::Disconnected(_)) => {}
                    }
                })
                .register()
            {
                Ok(listener) => listener,
                Err(e) => {
                    eprintln!("capture-wayland: falha ao registrar listener PipeWire: {e:?}");
                    return;
                }
            };

            let obj = pod::object!(
                SpaTypes::ObjectParamFormat,
                ParamType::EnumFormat,
                pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
                pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
                pod::property!(
                    FormatProperties::VideoFormat,
                    Choice,
                    Enum,
                    Id,
                    VideoFormat::BGRx,
                    VideoFormat::BGRA,
                    VideoFormat::RGBx,
                    VideoFormat::RGBA,
                    VideoFormat::RGB,
                ),
                pod::property!(
                    FormatProperties::VideoSize,
                    Choice,
                    Range,
                    Rectangle,
                    Rectangle {
                        width: 1920,
                        height: 1080
                    },
                    Rectangle {
                        width: 1,
                        height: 1
                    },
                    Rectangle {
                        width: 8192,
                        height: 8192
                    }
                ),
                pod::property!(
                    FormatProperties::VideoFramerate,
                    Choice,
                    Range,
                    Fraction,
                    Fraction { num: fps, denom: 1 },
                    Fraction { num: 0, denom: 1 },
                    Fraction { num: 240, denom: 1 }
                ),
            );

            let Ok((cursor, _)) =
                PodSerializer::serialize(Cursor::new(Vec::new()), &pod::Value::Object(obj))
            else {
                eprintln!("capture-wayland: falha ao serializar SPA Pod");
                return;
            };
            let values = cursor.into_inner();
            let Some(pod) = Pod::from_bytes(&values) else {
                eprintln!("capture-wayland: Pod inválido");
                return;
            };

            let mut params = [pod];
            if let Err(e) = stream.connect(
                Direction::Input,
                Some(node_id),
                StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
                &mut params,
            ) {
                eprintln!("capture-wayland: falha ao conectar stream PipeWire: {e:?}");
                return;
            }

            let loop_for_quit = main_loop.clone();
            let stream_for_quit = stream.clone();
            let _attached = quit_rx.attach(main_loop.loop_(), move |()| {
                let _ = stream_for_quit.disconnect();
                loop_for_quit.quit();
            });

            main_loop.run();
        })
        .map_err(|e| format!("Falha ao iniciar thread capture-wayland: {e}"))?;

    let session = CaptureSession::new("wayland-pw", move || {
        stop_flag.store(true, Ordering::Relaxed);
        let _ = quit_tx.send(());
        let _ = handle.join();
        let _ = pollster::block_on(portal_session.close());
        Ok(())
    });

    Ok((session, rx))
}
