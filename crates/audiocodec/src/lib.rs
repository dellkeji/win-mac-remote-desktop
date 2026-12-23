//! 远端音频压缩：48 kHz 交错 s16le PCM ↔ Opus 包（20 ms/包，960 采样/声道）。
//!
//! 纯 Rust（opus-pure），Mac 端 agent 编码、Windows 客户端解码，不引入 C 库。
//! 立体声 96 kbps 约 0.096 Mbps，是原始 PCM（1.536 Mbps）的约 1/16。

use anyhow::{ensure, Context, Result};
use opus_pure::{Application, OpusDecoder, OpusEncoder};

pub const SAMPLE_RATE: u32 = 48_000;
/// 每包 20 ms：48 kHz 下每声道 960 采样。
pub const FRAME_SAMPLES: usize = 960;
/// 目标码率（bit/s，全声道合计）。
pub const BITRATE_BPS: i32 = 96_000;
/// 单个 Opus 包的最大字节数（给编码输出留足空间）。
const MAX_PACKET_BYTES: usize = 4000;

pub struct Encoder {
    encoder: OpusEncoder,
    channels: usize,
    pending: Vec<i16>,
    packet: Vec<u8>,
}

impl Encoder {
    pub fn new(channels: usize) -> Result<Self> {
        ensure!(
            channels == 1 || channels == 2,
            "Opus 只支持 1/2 声道，收到 {channels}"
        );
        let mut encoder = OpusEncoder::new(SAMPLE_RATE as i32, channels, Application::Audio)
            .map_err(|error| anyhow::anyhow!("创建 Opus 编码器失败：{error}"))?;
        encoder.bitrate_bps = BITRATE_BPS;
        encoder.complexity = 5;
        Ok(Self {
            encoder,
            channels,
            pending: Vec::with_capacity(FRAME_SAMPLES * channels),
            packet: vec![0u8; MAX_PACKET_BYTES],
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// 喂入交错 s16le PCM（小端），凑满 20 ms 就编码成一包追加到 `packets`。
    pub fn push_pcm(&mut self, pcm: &[u8], packets: &mut Vec<Vec<u8>>) -> Result<()> {
        let frame = FRAME_SAMPLES * self.channels;
        for bytes in pcm.chunks_exact(2) {
            self.pending.push(i16::from_le_bytes([bytes[0], bytes[1]]));
            if self.pending.len() >= frame {
                let len = self
                    .encoder
                    .encode_s16(&self.pending[..frame], FRAME_SAMPLES, &mut self.packet)
                    .map_err(|error| anyhow::anyhow!("Opus 编码失败：{error}"))?;
                packets.push(self.packet[..len].to_vec());
                self.pending.clear();
            }
        }
        Ok(())
    }
}

pub struct Decoder {
    decoder: OpusDecoder,
    channels: usize,
    samples: Vec<i16>,
    bytes: Vec<u8>,
}

impl Decoder {
    pub fn new(channels: usize) -> Result<Self> {
        ensure!(
            channels == 1 || channels == 2,
            "Opus 只支持 1/2 声道，收到 {channels}"
        );
        let decoder = OpusDecoder::new(SAMPLE_RATE as i32, channels)
            .map_err(|error| anyhow::anyhow!("创建 Opus 解码器失败：{error}"))?;
        Ok(Self {
            decoder,
            channels,
            samples: vec![0i16; FRAME_SAMPLES * channels],
            bytes: Vec::with_capacity(FRAME_SAMPLES * channels * 2),
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// 解一个 Opus 包，返回交错 s16le PCM（小端）字节。
    pub fn decode(&mut self, packet: &[u8]) -> Result<&[u8]> {
        let frames = self
            .decoder
            .decode_s16(packet, FRAME_SAMPLES, &mut self.samples)
            .with_context(|| format!("Opus 解码失败（{} 字节）", packet.len()))?;
        let total = (frames * self.channels).min(self.samples.len());
        self.bytes.clear();
        for sample in &self.samples[..total] {
            self.bytes.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(&self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 秒 440 Hz 立体声正弦波，L/R 相位略有差异。
    fn sine_second(channels: usize) -> Vec<i16> {
        let mut out = Vec::with_capacity(SAMPLE_RATE as usize * channels);
        for i in 0..SAMPLE_RATE as usize {
            let base = (i as f32 * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin();
            for channel in 0..channels {
                let phase = if channel == 0 { 0.0 } else { 0.4 };
                let value = (base + phase).sin() * 0.5;
                out.push((value * 32767.0) as i16);
            }
        }
        out
    }

    #[test]
    fn roundtrip_keeps_20ms_frames_and_energy() {
        for channels in [1usize, 2] {
            let mut encoder = Encoder::new(channels).expect("编码器");
            let input = sine_second(channels);
            let input_bytes: Vec<u8> = input.iter().flat_map(|s| s.to_le_bytes()).collect();
            let mut packets = Vec::new();
            encoder.push_pcm(&input_bytes, &mut packets).expect("编码");
            assert_eq!(packets.len(), 50, "1 秒应编成 50 个 20ms 包");
            // 压缩率：96 kbps 附近，远小于原始 PCM 的 1536 kbps（立体声）
            let total: usize = packets.iter().map(Vec::len).sum();
            assert!(
                total < input_bytes.len() / 4,
                "包总字节 {total} 应远小于 PCM"
            );

            let mut decoder = Decoder::new(channels).expect("解码器");
            let mut decoded = Vec::new();
            for packet in &packets {
                let pcm = decoder.decode(packet).expect("解码");
                decoded.extend_from_slice(pcm);
            }
            assert_eq!(decoded.len(), input_bytes.len(), "解码后的采样数应一致");
            let out: Vec<i16> = decoded
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]))
                .collect();
            // 去掉前 40ms 编码器延迟后，输出应该和输入强相关（能量同量级）
            let skip = 40 * 48 * channels;
            let mut in_energy = 0f64;
            let mut out_energy = 0f64;
            for i in skip..input.len() {
                in_energy += f64::from(input[i]) * f64::from(input[i]);
                out_energy += f64::from(out[i]) * f64::from(out[i]);
            }
            let ratio = out_energy / in_energy;
            assert!(
                (0.5..1.5).contains(&ratio),
                "声道 {channels}: 解码/原始能量比 {ratio:.3} 应在 0.5..1.5"
            );
        }
    }

    #[test]
    fn rejects_unsupported_channel_counts() {
        assert!(Encoder::new(0).is_err());
        assert!(Encoder::new(3).is_err());
        assert!(Decoder::new(0).is_err());
    }
}
