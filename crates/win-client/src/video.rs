//! H.264 解码与 RGBA 转换。UI 只负责把转换好的图像上传成纹理。
//!
//! 流程：解码器（Windows 优先 Media Foundation/DXVA 硬解，失败回退 openH264）解出 YUV420 →
//! 拷出三个平面 → [`VideoDecoder::take_image`] 按 BT.709 限幅一遍转成 `Color32`
//! （x86_64 用 SSE2，一次处理 8 个像素；其他平台走标量参考实现）。
//! 这样省掉原先 RGB → RGBA → `Color32` 的两次整屏拷贝，并且修正了此前把限幅 YUV 当全范围
//! 解释造成的对比度压缩（白色只有 235）。

use anyhow::{Context, Result};
use eframe::egui::{Color32, ColorImage};
use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

/// AVCC（4 字节长度前缀）转 Annex-B（00 00 00 01 起始码），openH264 用后者。
fn avcc_to_annexb(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut offset = 0;
    while offset + 4 <= data.len() {
        let length =
            u32::from_be_bytes(data[offset..offset + 4].try_into().expect("4 bytes")) as usize;
        offset += 4;
        if length == 0 || length > data.len() - offset {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[offset..offset + length]);
        offset += length;
    }
    if out.is_empty() {
        return data.to_vec();
    }
    out
}

// ---- BT.709 限幅（Y 16..235，Cb/Cr 16..240）→ 全范围 RGB 的 13 位定点系数 ----
// R = 1.164383·(Y-16) + 1.792742·(Cr-128)
// G = 1.164383·(Y-16) - 0.213249·(Cb-128) - 0.533005·(Cr-128)
// B = 1.164383·(Y-16) + 2.112402·(Cb-128)
const C_Y: i32 = 9539;
const C_RV: i32 = 14686;
const C_GU: i32 = 1747;
const C_GV: i32 = 4366;
const C_BU: i32 = 17305;
const ROUND: i32 = 1 << 12;
const SHIFT: i32 = 13;

#[inline(always)]
fn clamp_u8(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

/// 一个像素的标量转换（SSE2 路径的尾部与非 x86_64 平台使用）。
#[inline(always)]
fn convert_pixel(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    let ys = i32::from(y) - 16;
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    let r = (C_Y * ys + C_RV * cr + ROUND) >> SHIFT;
    let g = (C_Y * ys - C_GU * cb - C_GV * cr + ROUND) >> SHIFT;
    let b = (C_Y * ys + C_BU * cb + ROUND) >> SHIFT;
    [clamp_u8(r), clamp_u8(g), clamp_u8(b), 255]
}

/// 标量转换一行（`width` 个像素）：非 x86_64 平台的实际路径，也是 SSE2 内核的对拍基准。
#[cfg_attr(target_arch = "x86_64", cfg(test))]
fn convert_row_scalar(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8], width: usize) {
    for x in 0..width {
        let px = convert_pixel(y[x], u[x / 2], v[x / 2]);
        out[x * 4..x * 4 + 4].copy_from_slice(&px);
    }
}

/// SSE2：一次转 8 个像素。调用方保证 `width` 是 8 的倍数、各切片长度足够。
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn convert_row_sse2(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8], width: usize) {
    use std::arch::x86_64::*;
    debug_assert!(width % 8 == 0);
    debug_assert!(y.len() >= width && u.len() >= width / 2 && v.len() >= width / 2);
    debug_assert!(out.len() >= width * 4);

    let zero = _mm_setzero_si128();
    let c16 = _mm_set1_epi16(16);
    let c128 = _mm_set1_epi16(128);
    let round = _mm_set1_epi32(ROUND);
    let alpha = _mm_set1_epi8(-1);
    // 每个 32 位通道装一对 i16 系数，配合 madd 做 (a·c0 + b·c1)。
    let pair = |low: i32, high: i32| _mm_set1_epi32(((high & 0xFFFF) << 16) | (low & 0xFFFF));
    let k_r = pair(C_Y, C_RV); // (ys, cr)
    let k_g_yb = pair(C_Y, -C_GU); // (ys, cb)
    let k_g_r = pair(-C_GV, 0); // (cr, 0)
    let k_b = pair(C_Y, C_BU); // (ys, cb)

    let mut x = 0;
    while x < width {
        let y8 = _mm_loadl_epi64(y.as_ptr().add(x) as *const __m128i);
        let ys = _mm_sub_epi16(_mm_unpacklo_epi8(y8, zero), c16);
        let u4 = _mm_cvtsi32_si128(std::ptr::read_unaligned(u.as_ptr().add(x / 2) as *const i32));
        let v4 = _mm_cvtsi32_si128(std::ptr::read_unaligned(v.as_ptr().add(x / 2) as *const i32));
        let cb4 = _mm_sub_epi16(_mm_unpacklo_epi8(u4, zero), c128);
        let cr4 = _mm_sub_epi16(_mm_unpacklo_epi8(v4, zero), c128);
        // 色度每个值覆盖两个相邻像素：c0 c0 c1 c1 c2 c2 c3 c3
        let cb = _mm_unpacklo_epi16(cb4, cb4);
        let cr = _mm_unpacklo_epi16(cr4, cr4);

        let ys_cr_lo = _mm_unpacklo_epi16(ys, cr);
        let ys_cr_hi = _mm_unpackhi_epi16(ys, cr);
        let ys_cb_lo = _mm_unpacklo_epi16(ys, cb);
        let ys_cb_hi = _mm_unpackhi_epi16(ys, cb);
        let cr_0_lo = _mm_unpacklo_epi16(cr, zero);
        let cr_0_hi = _mm_unpackhi_epi16(cr, zero);

        let r_lo = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(ys_cr_lo, k_r), round), SHIFT);
        let r_hi = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(ys_cr_hi, k_r), round), SHIFT);
        let g_lo = _mm_srai_epi32(
            _mm_add_epi32(
                _mm_add_epi32(
                    _mm_madd_epi16(ys_cb_lo, k_g_yb),
                    _mm_madd_epi16(cr_0_lo, k_g_r),
                ),
                round,
            ),
            SHIFT,
        );
        let g_hi = _mm_srai_epi32(
            _mm_add_epi32(
                _mm_add_epi32(
                    _mm_madd_epi16(ys_cb_hi, k_g_yb),
                    _mm_madd_epi16(cr_0_hi, k_g_r),
                ),
                round,
            ),
            SHIFT,
        );
        let b_lo = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(ys_cb_lo, k_b), round), SHIFT);
        let b_hi = _mm_srai_epi32(_mm_add_epi32(_mm_madd_epi16(ys_cb_hi, k_b), round), SHIFT);

        // i32 → i16（有符号饱和）→ u8（无符号饱和），负数落 0、>255 落 255。
        let r8 = _mm_packus_epi16(_mm_packs_epi32(r_lo, r_hi), zero);
        let g8 = _mm_packus_epi16(_mm_packs_epi32(g_lo, g_hi), zero);
        let b8 = _mm_packus_epi16(_mm_packs_epi32(b_lo, b_hi), zero);

        // 交错成 RGBA：r0 g0 b0 a0 r1 g1 b1 a1 ...
        let rb = _mm_unpacklo_epi8(r8, b8);
        let ga = _mm_unpacklo_epi8(g8, alpha);
        let rgba_lo = _mm_unpacklo_epi8(rb, ga);
        let rgba_hi = _mm_unpackhi_epi8(rb, ga);
        let dst = out.as_mut_ptr().add(x * 4) as *mut __m128i;
        _mm_storeu_si128(dst, rgba_lo);
        _mm_storeu_si128(dst.add(1), rgba_hi);
        x += 8;
    }
}

/// 一行转换：x86_64 上 8 的倍数部分走 SSE2，余下像素走标量。
fn convert_row(y: &[u8], u: &[u8], v: &[u8], out: &mut [u8], width: usize) {
    #[cfg(target_arch = "x86_64")]
    {
        let vector = width - width % 8;
        if vector > 0 {
            // SAFETY：x86_64 一定有 SSE2；切片长度由下面的断言/调用方保证。
            unsafe { convert_row_sse2(y, u, v, out, vector) };
        }
        for x in vector..width {
            let px = convert_pixel(y[x], u[x / 2], v[x / 2]);
            out[x * 4..x * 4 + 4].copy_from_slice(&px);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    convert_row_scalar(y, u, v, out, width);
}

/// 紧凑存储（行距 = 宽度）的 YUV420 三个平面。
#[derive(Default)]
struct Planes {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

/// YUV420 → RGBA（BT.709 限幅），`out` 长度必须是 `width * height * 4`。
fn yuv420_to_rgba(planes: &Planes, width: usize, height: usize, out: &mut [u8]) {
    let chroma_width = width.div_ceil(2);
    for row in 0..height {
        let y = &planes.y[row * width..(row + 1) * width];
        let chroma_row = row / 2;
        let u = &planes.u[chroma_row * chroma_width..(chroma_row + 1) * chroma_width];
        let v = &planes.v[chroma_row * chroma_width..(chroma_row + 1) * chroma_width];
        convert_row(
            y,
            u,
            v,
            &mut out[row * width * 4..(row + 1) * width * 4],
            width,
        );
    }
}

enum Backend {
    Soft {
        decoder: Decoder,
    },
    #[cfg(windows)]
    Hard(crate::mfdec::MfDecoder),
}

pub struct VideoDecoder {
    backend: Backend,
    /// 当前是否在用硬件解码（写进日志/统计，便于现场排查）。
    hardware: bool,
    size: (usize, usize),
    waiting_keyframe: bool,
    planes: Planes,
    /// 有一帧已解码但还没转换成图像。
    pending: bool,
}

impl VideoDecoder {
    /// 优先尝试 Windows 硬件解码（Media Foundation/DXVA），失败时由 `decode` 自动回退 OpenH264。
    /// 设置环境变量 `WMR_HW_DECODE=0` 可强制使用软解。
    pub fn new() -> Result<Self> {
        #[cfg(windows)]
        {
            let disabled = std::env::var("WMR_HW_DECODE").is_ok_and(|value| value == "0");
            if !disabled {
                return Ok(Self::with_backend(
                    Backend::Hard(crate::mfdec::MfDecoder::new()),
                    true,
                ));
            }
        }
        Ok(Self::with_backend(
            Backend::Soft {
                decoder: Decoder::new().context("创建 H.264 解码器失败")?,
            },
            false,
        ))
    }

    fn with_backend(backend: Backend, hardware: bool) -> Self {
        Self {
            backend,
            hardware,
            size: (0, 0),
            waiting_keyframe: true,
            planes: Planes::default(),
            pending: false,
        }
    }

    /// 当前是否使用硬件解码。
    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// 参考链断开后重建解码器。
    pub fn reset(&mut self) -> Result<()> {
        match &mut self.backend {
            Backend::Soft { decoder } => {
                *decoder = Decoder::new().context("重建 H.264 解码器失败")?;
            }
            #[cfg(windows)]
            Backend::Hard(decoder) => decoder.reset(),
        }
        self.size = (0, 0);
        self.waiting_keyframe = true;
        self.pending = false;
        Ok(())
    }

    fn fallback_to_soft(&mut self) -> Result<()> {
        self.backend = Backend::Soft {
            decoder: Decoder::new().context("创建回退 H.264 解码器失败")?,
        };
        self.hardware = false;
        self.size = (0, 0);
        self.waiting_keyframe = true;
        self.pending = false;
        Ok(())
    }

    pub fn size(&self) -> (usize, usize) {
        self.size
    }

    /// 解码一帧；返回 true 表示有新画面可以 [`take_image`](Self::take_image)。
    /// 只做 H.264 解码并把 YUV 平面拷出来（约 1.4 MB），颜色转换推迟到真正需要显示时再做。
    pub fn decode(
        &mut self,
        width: usize,
        height: usize,
        payload: &[u8],
        keyframe: bool,
    ) -> Result<bool> {
        if self.waiting_keyframe && !keyframe {
            return Ok(false);
        }
        let annexb = avcc_to_annexb(payload);
        match &mut self.backend {
            Backend::Soft { decoder } => match decoder.decode(&annexb) {
                Ok(Some(yuv)) => {
                    self.waiting_keyframe = false;
                    let (width, height) = yuv.dimensions();
                    self.size = (width, height);
                    let chroma_width = width.div_ceil(2);
                    let chroma_height = height.div_ceil(2);
                    let (y_stride, u_stride, v_stride) = yuv.strides();
                    copy_plane(&mut self.planes.y, yuv.y(), y_stride, width, height);
                    copy_plane(
                        &mut self.planes.u,
                        yuv.u(),
                        u_stride,
                        chroma_width,
                        chroma_height,
                    );
                    copy_plane(
                        &mut self.planes.v,
                        yuv.v(),
                        v_stride,
                        chroma_width,
                        chroma_height,
                    );
                    self.pending = true;
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(error) => {
                    // 丢帧后参考链断了，等下一个关键帧再恢复。
                    self.waiting_keyframe = true;
                    Err(anyhow::anyhow!("{error}"))
                }
            },
            #[cfg(windows)]
            Backend::Hard(decoder) => {
                if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
                    // 硬解要求偶数且非零尺寸；不满足直接回退软解。
                    crate::log_line(&format!("硬解不支持 {width}x{height}，回退 OpenH264"));
                    self.fallback_to_soft()?;
                    self.waiting_keyframe = true;
                    return Err(anyhow::anyhow!("尺寸不适合硬件解码"));
                }
                match decoder.decode(width, height, &annexb) {
                    Ok(Some(frame)) => {
                        let (y, u, v, w, h) = crate::mfdec::nv12_to_planes(&frame);
                        self.planes.y = y;
                        self.planes.u = u;
                        self.planes.v = v;
                        self.size = (w, h);
                        self.pending = true;
                        self.waiting_keyframe = false;
                        Ok(true)
                    }
                    Ok(None) => Ok(false),
                    Err(error) => {
                        // 初始化失败或解码中出错（如设备丢失）：永久回退软解，本次请求关键帧由上层处理。
                        crate::log_line(&format!("硬件解码失败，回退 OpenH264：{error:#}"));
                        self.fallback_to_soft()?;
                        Err(error)
                    }
                }
            }
        }
    }

    /// 丢弃已解码但还没转换的那一帧（后面来了更新的内容，例如无损静帧）。
    pub fn discard_pending(&mut self) {
        self.pending = false;
    }

    /// 把最近解码的那一帧转成可上传的图像；没有新帧时返回 None。
    /// 批量到达多帧时只需对最后一帧调用一次，中间帧的颜色转换全部省掉。
    pub fn take_image(&mut self) -> Option<ColorImage> {
        if !std::mem::take(&mut self.pending) {
            return None;
        }
        let (width, height) = self.size;
        if width == 0 || height == 0 {
            return None;
        }
        // 全零 = calloc 路径，不额外 memset；下面会写满每个像素。
        let mut pixels = vec![Color32::TRANSPARENT; width * height];
        yuv420_to_rgba(
            &self.planes,
            width,
            height,
            bytemuck::cast_slice_mut(&mut pixels),
        );
        Some(ColorImage {
            size: [width, height],
            pixels,
        })
    }
}

/// 把带行距的平面拷成紧凑平面。
fn copy_plane(dst: &mut Vec<u8>, src: &[u8], stride: usize, width: usize, height: usize) {
    dst.resize(width * height, 0);
    if stride == width {
        dst.copy_from_slice(&src[..width * height]);
        return;
    }
    for row in 0..height {
        dst[row * width..(row + 1) * width]
            .copy_from_slice(&src[row * stride..row * stride + width]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_conversion_handles_bad_lengths() {
        // 长度超出缓冲区时保持原样返回
        let data = vec![0, 0, 0, 9, 1, 2];
        assert_eq!(avcc_to_annexb(&data), data);
    }

    #[test]
    fn annexb_conversion_prefixes_each_nal() {
        let data = vec![0, 0, 0, 2, 0xAA, 0xBB, 0, 0, 0, 1, 0xCC];
        let out = avcc_to_annexb(&data);
        assert_eq!(out, vec![0, 0, 0, 1, 0xAA, 0xBB, 0, 0, 0, 1, 0xCC]);
    }

    #[test]
    fn limited_range_extremes_map_to_full_range() {
        // 限幅黑/白：Y=16/235，色度居中 128。
        assert_eq!(convert_pixel(16, 128, 128), [0, 0, 0, 255]);
        assert_eq!(convert_pixel(235, 128, 128), [255, 255, 255, 255]);
        // 越界值要饱和，不能回绕。
        assert_eq!(convert_pixel(0, 128, 128), [0, 0, 0, 255]);
        assert_eq!(convert_pixel(255, 128, 128), [255, 255, 255, 255]);
    }

    #[test]
    fn primaries_follow_bt709() {
        // BT.709 限幅编码的纯红/绿/蓝（Y,Cb,Cr）：
        // 红 (63, 102, 240)，绿 (173, 42, 26)，蓝 (32, 240, 118)。
        let red = convert_pixel(63, 102, 240);
        assert!(red[0] >= 250 && red[1] <= 6 && red[2] <= 6, "{red:?}");
        let green = convert_pixel(173, 42, 26);
        assert!(
            green[0] <= 6 && green[1] >= 250 && green[2] <= 6,
            "{green:?}"
        );
        let blue = convert_pixel(32, 240, 118);
        assert!(blue[0] <= 6 && blue[1] <= 6 && blue[2] >= 250, "{blue:?}");
    }

    /// 简单可复现的伪随机数（不引入 rand）。
    fn next(state: &mut u64) -> u8 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*state >> 33) as u8
    }

    #[test]
    fn simd_row_matches_scalar_reference() {
        let mut state = 12345;
        // 宽度覆盖：8 的倍数、含 1..7 个尾部像素、奇数宽度。
        for width in [8usize, 16, 64, 1280, 13, 21, 7, 1] {
            let chroma = width.div_ceil(2);
            let y: Vec<u8> = (0..width).map(|_| next(&mut state)).collect();
            let u: Vec<u8> = (0..chroma).map(|_| next(&mut state)).collect();
            let v: Vec<u8> = (0..chroma).map(|_| next(&mut state)).collect();
            let mut fast = vec![0u8; width * 4];
            let mut slow = vec![0u8; width * 4];
            convert_row(&y, &u, &v, &mut fast, width);
            convert_row_scalar(&y, &u, &v, &mut slow, width);
            assert_eq!(fast, slow, "宽度 {width} 的 SIMD 与标量结果不一致");
        }
    }

    #[test]
    fn yuv_image_conversion_uses_each_chroma_for_two_pixels() {
        // 2x2：左上/右上共用色度 (u0,v0) 的第一个值，下一行用第二行色度。
        let planes = Planes {
            y: vec![235, 235, 16, 16],
            u: vec![128],
            v: vec![128],
        };
        let mut out = vec![0u8; 2 * 2 * 4];
        yuv420_to_rgba(&planes, 2, 2, &mut out);
        assert_eq!(&out[0..4], &[255, 255, 255, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255]);
        assert_eq!(&out[8..12], &[0, 0, 0, 255]);
        assert_eq!(&out[12..16], &[0, 0, 0, 255]);
    }

    #[test]
    fn copy_plane_removes_stride_padding() {
        let src = [1, 2, 3, 0, 4, 5, 6, 0];
        let mut dst = Vec::new();
        copy_plane(&mut dst, &src, 4, 3, 2);
        assert_eq!(dst, vec![1, 2, 3, 4, 5, 6]);
    }
}
