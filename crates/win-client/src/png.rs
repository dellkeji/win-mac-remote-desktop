//! 极简 PNG 编解码：只服务剪贴板图片（8 位 RGB/RGBA、非隔行、filter 0..4）。
//!
//! 不引第三方 PNG 库：编码固定输出 RGBA（filter 0），解码支持 macOS 剪贴板常见的
//! RGB/RGBA 与全部 5 种行过滤（NSBitmapImageRep 会用 Sub/Up/Paeth 等）。

use anyhow::{bail, Context, Result};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use std::io::{Read, Write};

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// RGBA（每像素 4 字节、行优先）编码成 PNG。
pub fn encode_rgba(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        bail!("图片尺寸非法：{width}x{height}");
    }
    let expected = width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .context("图片尺寸溢出")?;
    if rgba.len() != expected {
        bail!("RGBA 数据长度不符：{} 字节，应为 {expected}", rgba.len());
    }
    let mut out = Vec::with_capacity(rgba.len() / 2 + 128);
    out.extend_from_slice(&SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(height as u32).to_be_bytes());
    // 位深 8、颜色类型 6(RGBA)、压缩 0、过滤 0、非隔行
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);

    let stride = width * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height);
    for row in rgba.chunks_exact(stride) {
        raw.push(0); // filter: None
        raw.extend_from_slice(row);
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&raw)?;
    let idat = encoder.finish()?;
    push_chunk(&mut out, b"IDAT", &idat);
    push_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i32::from(a) + i32::from(b) - i32::from(c);
    let pa = (p - i32::from(a)).abs();
    let pb = (p - i32::from(b)).abs();
    let pc = (p - i32::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// 解 PNG，返回（宽，高，RGBA）。
pub fn decode(data: &[u8]) -> Result<(usize, usize, Vec<u8>)> {
    if data.len() < 8 || data[..8] != SIGNATURE {
        bail!("不是 PNG 文件");
    }
    let mut offset = 8;
    let mut width = 0usize;
    let mut height = 0usize;
    let mut color_type = 0u8;
    let mut idat = Vec::new();
    while offset + 8 <= data.len() {
        let len = u32::from_be_bytes(data[offset..offset + 4].try_into().expect("4 字节")) as usize;
        let kind = &data[offset + 4..offset + 8];
        let start = offset + 8;
        let end = start.checked_add(len).context("PNG 块长度溢出")?;
        if end + 4 > data.len() {
            bail!("PNG 块不完整");
        }
        let body = &data[start..end];
        match kind {
            b"IHDR" => {
                if len != 13 {
                    bail!("IHDR 长度异常");
                }
                width = u32::from_be_bytes(body[0..4].try_into().expect("4 字节")) as usize;
                height = u32::from_be_bytes(body[4..8].try_into().expect("4 字节")) as usize;
                let bit_depth = body[8];
                color_type = body[9];
                if bit_depth != 8 {
                    bail!("只支持 8 位 PNG，收到 {bit_depth}");
                }
                if color_type != 6 && color_type != 2 {
                    bail!("只支持 RGB/RGBA PNG，color_type={color_type}");
                }
                if body[10] != 0 || body[11] != 0 || body[12] != 0 {
                    bail!("PNG 压缩/过滤/隔行方式不支持");
                }
            }
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        offset = end + 4;
    }
    if width == 0 || height == 0 {
        bail!("PNG 缺少 IHDR");
    }
    if width > 16384 || height > 16384 {
        bail!("图片过大：{width}x{height}");
    }
    let channels = if color_type == 6 { 4 } else { 3 };
    let stride = width * channels;
    let expected = (stride + 1) * height;
    let mut raw = Vec::with_capacity(expected);
    ZlibDecoder::new(&idat[..])
        .read_to_end(&mut raw)
        .context("PNG 解压失败")?;
    if raw.len() < expected {
        bail!("PNG 解压后数据不足：{} < {expected}", raw.len());
    }
    let mut rgba = vec![0u8; width * height * 4];
    let mut prev = vec![0u8; stride];
    let mut cur = vec![0u8; stride];
    for y in 0..height {
        let row = &raw[y * (stride + 1)..];
        let filter = row[0];
        let src = &row[1..1 + stride];
        for x in 0..stride {
            let left = if x >= channels { cur[x - channels] } else { 0 };
            let up = prev[x];
            let up_left = if x >= channels { prev[x - channels] } else { 0 };
            cur[x] = match filter {
                0 => src[x],
                1 => src[x].wrapping_add(left),
                2 => src[x].wrapping_add(up),
                3 => src[x].wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                4 => src[x].wrapping_add(paeth(left, up, up_left)),
                other => bail!("未知 PNG 行过滤类型 {other}"),
            };
        }
        for x in 0..width {
            let dst = (y * width + x) * 4;
            if channels == 4 {
                rgba[dst..dst + 4].copy_from_slice(&cur[x * 4..x * 4 + 4]);
            } else {
                rgba[dst] = cur[x * 3];
                rgba[dst + 1] = cur[x * 3 + 1];
                rgba[dst + 2] = cur[x * 3 + 2];
                rgba[dst + 3] = 255;
            }
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    Ok((width, height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(width: usize, height: usize) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 37 % 256) as u8,
                    (y * 53 % 256) as u8,
                    ((x + y) * 11 % 256) as u8,
                    if (x + y) % 3 == 0 { 128 } else { 255 },
                ]);
            }
        }
        rgba
    }

    #[test]
    fn rgba_roundtrip() {
        for (w, h) in [(1usize, 1usize), (5, 3), (64, 32)] {
            let rgba = sample(w, h);
            let png = encode_rgba(w, h, &rgba).expect("编码");
            assert_eq!(&png[..8], &SIGNATURE);
            let (dw, dh, decoded) = decode(&png).expect("解码");
            assert_eq!((dw, dh), (w, h));
            assert_eq!(decoded, rgba);
        }
    }

    #[test]
    fn rejects_bad_input() {
        assert!(encode_rgba(0, 4, &[]).is_err());
        assert!(encode_rgba(2, 2, &[0u8; 3]).is_err());
        assert!(decode(b"not a png").is_err());
        // 截断的 PNG 头
        let png = encode_rgba(4, 4, &sample(4, 4)).expect("编码");
        assert!(decode(&png[..20]).is_err());
    }

    #[test]
    fn decodes_rgb_and_filtered_rows() {
        // 手工做一张 2x2 RGB（color_type=2），第一行 Sub、第二行 Up
        let width = 2usize;
        let height = 2usize;
        let row0 = [10u8, 20, 30, 15, 25, 35]; // 原始像素
        let row1 = [40u8, 50, 60, 45, 55, 65];
        let sub = |row: &[u8]| -> Vec<u8> {
            let mut out = vec![0u8; row.len()];
            for i in 0..row.len() {
                out[i] = row[i].wrapping_sub(if i >= 3 { row[i - 3] } else { 0 });
            }
            out
        };
        let up = |row: &[u8], prev: &[u8]| -> Vec<u8> {
            row.iter()
                .zip(prev)
                .map(|(a, b)| a.wrapping_sub(*b))
                .collect()
        };
        let mut raw = Vec::new();
        raw.push(1);
        raw.extend_from_slice(&sub(&row0));
        raw.push(2);
        raw.extend_from_slice(&up(&row1, &row0));
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).unwrap();
        let idat = encoder.finish().unwrap();

        let mut png = Vec::new();
        png.extend_from_slice(&SIGNATURE);
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&(width as u32).to_be_bytes());
        ihdr.extend_from_slice(&(height as u32).to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        push_chunk(&mut png, b"IHDR", &ihdr);
        push_chunk(&mut png, b"IDAT", &idat);
        push_chunk(&mut png, b"IEND", &[]);

        let (w, h, rgba) = decode(&png).expect("解码 RGB");
        assert_eq!((w, h), (width, height));
        assert_eq!(
            rgba,
            vec![10, 20, 30, 255, 15, 25, 35, 255, 40, 50, 60, 255, 45, 55, 65, 255]
        );
    }
}
