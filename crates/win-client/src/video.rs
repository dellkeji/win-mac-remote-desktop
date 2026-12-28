//! H.264 解码与 RGB 缓冲。UI 只负责把 RGB 上传成纹理。

use anyhow::{Context, Result};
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

pub struct VideoDecoder {
    decoder: Decoder,
    rgb: Vec<u8>,
    size: (usize, usize),
    waiting_keyframe: bool,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new().context("创建 H.264 解码器失败")?,
            rgb: Vec::new(),
            size: (0, 0),
            waiting_keyframe: true,
        })
    }

    /// 参考链断开后重建解码器。
    pub fn reset(&mut self) -> Result<()> {
        self.decoder = Decoder::new().context("重建 H.264 解码器失败")?;
        self.rgb.clear();
        self.size = (0, 0);
        self.waiting_keyframe = true;
        Ok(())
    }

    pub fn size(&self) -> (usize, usize) {
        self.size
    }

    pub fn rgb(&self) -> &[u8] {
        &self.rgb
    }

    /// 用一张无损 PNG 静帧（RGBA）直接覆盖当前 RGB 缓冲；不改变 H.264 参考链状态。
    /// 之后下一帧 H.264 照常覆盖回实时画面。
    pub fn set_still_rgba(&mut self, width: usize, height: usize, rgba: &[u8]) {
        if width == 0 || height == 0 || rgba.len() < width * height * 4 {
            return;
        }
        self.size = (width, height);
        self.rgb.resize(width * height * 3, 0);
        for (out, pixel) in self.rgb.chunks_exact_mut(3).zip(rgba.chunks_exact(4)) {
            out[0] = pixel[0];
            out[1] = pixel[1];
            out[2] = pixel[2];
        }
    }

    /// 解码一帧；返回 true 表示 RGB 缓冲已更新。
    pub fn decode(&mut self, payload: &[u8], keyframe: bool) -> Result<bool> {
        if self.waiting_keyframe && !keyframe {
            return Ok(false);
        }
        let annexb = avcc_to_annexb(payload);
        match self.decoder.decode(&annexb) {
            Ok(Some(yuv)) => {
                self.waiting_keyframe = false;
                let (width, height) = yuv.dimensions();
                self.size = (width, height);
                self.rgb.resize(width * height * 3, 0);
                yuv.write_rgb8(&mut self.rgb);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) => {
                // 丢帧后参考链断了，等下一个关键帧再恢复。
                self.waiting_keyframe = true;
                Err(anyhow::anyhow!("{error}"))
            }
        }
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
}
