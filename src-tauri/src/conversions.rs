use std::time::{Duration, Instant};

use fast_image_resize::{
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use yuv::{
    YuvBiPlanarImageMut, YuvChromaSubsampling, YuvConversionMode, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix, bgra_to_yuv_nv12, bgra_to_yuv420, rgba_to_yuv_nv12, rgba_to_yuv420,
};

use crate::{
    capture::{CapturedFrame, PixelFormat},
    encoder::{PixelLayout, YuvFrame},
};

/// Calcula o tamanho de encode preservando a proporção dentro do limite
/// `(max_w, max_h)`, sem fazer upscale e garantindo dimensões pares (requisito
/// de YUV 4:2:0 / NV12 / H.264).
///
/// Exemplos para alvo 1080p (`1920x1080`):
/// - `1920x1080` -> `1920x1080` (pula resize!)
/// - `2560x1440` -> `1920x1080`
/// - `3840x2160` -> `1920x1080`
/// - `3440x1440` -> `1920x804` (mantém orçamento de pixels <= 1080p!)
/// - `1920x1200` -> `1728x1080`
pub fn encode_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (16, 16);
    }

    let (tw, th) = if w <= max_w && h <= max_h {
        (w, h)
    } else {
        let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64);
        let scaled_w = (w as f64 * scale).round() as u32;
        let scaled_h = (h as f64 * scale).round() as u32;
        (scaled_w, scaled_h)
    };

    // H.264 4:2:0 exige largura e altura pares (>= 16).
    let even_w = (tw & !1).max(16);
    let even_h = (th & !1).max(16);
    (even_w, even_h)
}

pub struct Timings {
    pub resize: Duration,
    pub yuv: Duration,
}

enum YuvBuffers {
    Nv12(YuvBiPlanarImageMut<'static, u8>),
    I420(YuvPlanarImageMut<'static, u8>),
}

pub struct Converter {
    resizer: Resizer,
    opts: ResizeOptions,
    scaled: Image<'static>,
    buffers: YuvBuffers,
    size: (u32, u32),
    matrix: YuvStandardMatrix,
}

impl Converter {
    pub fn new(target: (u32, u32), layout: PixelLayout) -> Self {
        let (tw, th) = target;
        let buffers = match layout {
            PixelLayout::Nv12 => YuvBuffers::Nv12(YuvBiPlanarImageMut::alloc(
                tw,
                th,
                YuvChromaSubsampling::Yuv420,
            )),
            PixelLayout::I420 => YuvBuffers::I420(YuvPlanarImageMut::alloc(
                tw,
                th,
                YuvChromaSubsampling::Yuv420,
            )),
        };
        let matrix = if th >= 720 {
            YuvStandardMatrix::Bt709
        } else {
            YuvStandardMatrix::Bt601
        };

        Self {
            resizer: Resizer::new(),
            opts: ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::Bilinear))
                .use_alpha(false),
            scaled: Image::new(tw, th, PixelType::U8x4),
            buffers,
            size: target,
            matrix,
        }
    }

    pub fn convert(&mut self, frame: &CapturedFrame) -> (YuvFrame<'_>, Timings) {
        let (tw, th) = self.size;
        let t = Instant::now();

        let pixels: &[u8] = if (tw, th) == (frame.width, frame.height) {
            &frame.data
        } else {
            let src = ImageRef::new(frame.width, frame.height, &frame.data, PixelType::U8x4)
                .expect("frame capturado com tamanho inconsistente");

            self.resizer
                .resize(&src, &mut self.scaled, &self.opts)
                .expect("resize falhou");
            self.scaled.buffer()
        };
        let resize = t.elapsed();

        let t = Instant::now();
        let stride = tw * 4;
        let yuv_frame = match &mut self.buffers {
            YuvBuffers::Nv12(planes) => {
                match frame.format {
                    PixelFormat::Bgra => bgra_to_yuv_nv12(
                        planes,
                        pixels,
                        stride,
                        YuvRange::Limited,
                        self.matrix,
                        YuvConversionMode::Balanced,
                    ),
                    PixelFormat::Rgba => rgba_to_yuv_nv12(
                        planes,
                        pixels,
                        stride,
                        YuvRange::Limited,
                        self.matrix,
                        YuvConversionMode::Balanced,
                    ),
                }
                .expect("conversão NV12 falhou");

                YuvFrame::Nv12 {
                    y: planes.y_plane.borrow(),
                    uv: planes.uv_plane.borrow(),
                    y_stride: planes.y_stride as usize,
                    uv_stride: planes.uv_stride as usize,
                    width: tw,
                    height: th,
                }
            }
            YuvBuffers::I420(planes) => {
                match frame.format {
                    PixelFormat::Bgra => bgra_to_yuv420(
                        planes,
                        pixels,
                        stride,
                        YuvRange::Limited,
                        self.matrix,
                        YuvConversionMode::Balanced,
                    ),
                    PixelFormat::Rgba => rgba_to_yuv420(
                        planes,
                        pixels,
                        stride,
                        YuvRange::Limited,
                        self.matrix,
                        YuvConversionMode::Balanced,
                    ),
                }
                .expect("conversão YUV420P falhou");

                YuvFrame::I420 {
                    y: planes.y_plane.borrow(),
                    u: planes.u_plane.borrow(),
                    v: planes.v_plane.borrow(),
                    y_stride: planes.y_stride as usize,
                    u_stride: planes.u_stride as usize,
                    v_stride: planes.v_stride as usize,
                    width: tw,
                    height: th,
                }
            }
        };
        let yuv = t.elapsed();

        (yuv_frame, Timings { resize, yuv })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_size_preserva_1080p_sem_resize() {
        assert_eq!(encode_size(1920, 1080, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn encode_size_reduz_4k_e_1440p_para_1080p() {
        assert_eq!(encode_size(3840, 2160, 1920, 1080), (1920, 1080));
        assert_eq!(encode_size(2560, 1440, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn encode_size_encaixa_ultrawide_no_orcamento_1080p() {
        let (w, h) = encode_size(3440, 1440, 1920, 1080);
        assert_eq!(w, 1920);
        assert_eq!(h, 804);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
    }

    #[test]
    fn encode_size_reduz_1080p_para_720p() {
        assert_eq!(encode_size(1920, 1080, 1280, 720), (1280, 720));
    }

    #[test]
    fn encode_size_nunca_faz_upscale_e_garante_paridade() {
        assert_eq!(encode_size(1366, 768, 1920, 1080), (1366, 768));
        assert_eq!(encode_size(1365, 767, 1920, 1080), (1364, 766));
    }

    #[test]
    fn converte_bgra_e_rgba_para_nv12_e_i420() {
        let (w, h) = (320u32, 180u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        // Pixel azul puro em BGRA: B=255, G=0, R=0, A=255
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 255;
            px[3] = 255;
        }
        let frame_bgra = CapturedFrame {
            width: w,
            height: h,
            format: PixelFormat::Bgra,
            data: bgra,
            captured_at: Instant::now(),
        };

        let mut rgba = vec![0u8; (w * h * 4) as usize];
        // Mesmo azul puro em RGBA: R=0, G=0, B=255, A=255
        for px in rgba.chunks_exact_mut(4) {
            px[2] = 255;
            px[3] = 255;
        }
        let frame_rgba = CapturedFrame {
            width: w,
            height: h,
            format: PixelFormat::Rgba,
            data: rgba,
            captured_at: Instant::now(),
        };

        let mut conv_nv12 = Converter::new((w, h), PixelLayout::Nv12);
        let (y_bgra, uv_bgra) = match conv_nv12.convert(&frame_bgra).0 {
            YuvFrame::Nv12 { y, uv, .. } => (y.to_vec(), uv.to_vec()),
            _ => panic!("esperava NV12"),
        };
        let (y_rgba, uv_rgba) = match conv_nv12.convert(&frame_rgba).0 {
            YuvFrame::Nv12 { y, uv, .. } => (y.to_vec(), uv.to_vec()),
            _ => panic!("esperava NV12"),
        };
        assert_eq!(y_bgra, y_rgba);
        assert_eq!(uv_bgra, uv_rgba);

        let mut conv_i420 = Converter::new((w, h), PixelLayout::I420);
        let (y1, u1, v1) = match conv_i420.convert(&frame_bgra).0 {
            YuvFrame::I420 { y, u, v, .. } => (y.to_vec(), u.to_vec(), v.to_vec()),
            _ => panic!("esperava I420"),
        };
        let (y2, u2, v2) = match conv_i420.convert(&frame_rgba).0 {
            YuvFrame::I420 { y, u, v, .. } => (y.to_vec(), u.to_vec(), v.to_vec()),
            _ => panic!("esperava I420"),
        };
        assert_eq!((y1, u1, v1), (y2, u2, v2));
    }
}
