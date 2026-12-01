//! 音频播放：网络线程把 s16le PCM 写进共享缓冲，设备回调从缓冲取数据。
//!
//! 延迟控制：缓冲超过上限时丢弃最旧数据；缓冲不足时先静音，攒够再开播，避免爆音。

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// 缓冲上限（毫秒）。超出就丢旧数据，保证声音不会越拖越晚。
const MAX_BUFFER_MS: usize = 250;
/// 开播前至少攒多少毫秒，抵消网络抖动。
const PRIME_MS: usize = 60;

struct Shared {
    /// 已转成设备采样率与声道数的交错 f32。
    samples: VecDeque<f32>,
    primed: bool,
}

/// 可以交给网络线程的写入端。
#[derive(Clone)]
pub struct AudioSink {
    shared: Arc<Mutex<Shared>>,
    device_rate: u32,
    device_channels: usize,
    /// 线性重采样的相位（以输入采样为单位）和上一个输入采样，跨块保持连续。
    resample: Arc<Mutex<ResampleState>>,
    stats: Arc<Stats>,
}

#[derive(Default)]
struct Stats {
    chunks: AtomicU64,
    peak: AtomicU32,
}

#[derive(Default)]
struct ResampleState {
    position: f64,
    last: Vec<f32>,
}

/// 持有设备流。cpal 的流在部分平台上不是 Send，所以它留在创建它的线程里。
pub struct AudioPlayer {
    _stream: cpal::Stream,
}

impl AudioPlayer {
    pub fn start() -> Option<(AudioPlayer, AudioSink)> {
        let host = cpal::default_host();
        let device = host.default_output_device()?;
        let supported = device.default_output_config().ok()?;
        let device_rate = supported.sample_rate().0;
        let device_channels = supported.channels() as usize;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();

        let shared = Arc::new(Mutex::new(Shared {
            samples: VecDeque::new(),
            primed: false,
        }));

        let stream = match format {
            SampleFormat::F32 => {
                build::<f32>(&device, &config, &shared, device_rate, device_channels)
            }
            SampleFormat::I16 => {
                build::<i16>(&device, &config, &shared, device_rate, device_channels)
            }
            SampleFormat::U16 => {
                build::<u16>(&device, &config, &shared, device_rate, device_channels)
            }
            other => {
                eprintln!("[audio] 不支持的设备采样格式：{other:?}");
                return None;
            }
        }?;
        stream.play().ok()?;
        eprintln!("[audio] 输出设备 {device_rate} Hz，{device_channels} 声道，{format:?}");

        let sink = AudioSink {
            shared,
            device_rate,
            device_channels,
            resample: Arc::new(Mutex::new(ResampleState::default())),
            stats: Arc::new(Stats::default()),
        };
        Some((AudioPlayer { _stream: stream }, sink))
    }
}

fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    shared: &Arc<Mutex<Shared>>,
    device_rate: u32,
    device_channels: usize,
) -> Option<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let shared = Arc::clone(shared);
    let prime_samples = device_rate as usize * device_channels * PRIME_MS / 1000;
    device
        .build_output_stream(
            config,
            move |output: &mut [T], _| {
                let mut guard = match shared.lock() {
                    Ok(guard) => guard,
                    Err(_) => {
                        output.fill(T::from_sample(0.0));
                        return;
                    }
                };
                if !guard.primed {
                    if guard.samples.len() >= prime_samples {
                        guard.primed = true;
                    } else {
                        output.fill(T::from_sample(0.0));
                        return;
                    }
                }
                for slot in output.iter_mut() {
                    match guard.samples.pop_front() {
                        Some(value) => *slot = T::from_sample(value),
                        None => {
                            // 数据不够：补静音，并回到"重新攒缓冲"的状态
                            *slot = T::from_sample(0.0);
                            guard.primed = false;
                        }
                    }
                }
            },
            |error| eprintln!("[audio] 设备错误：{error}"),
            None,
        )
        .map_err(|error| eprintln!("[audio] 打开输出设备失败：{error}"))
        .ok()
}

impl AudioSink {
    /// 会话结束时清除旧音频、预热状态、重采样相位与统计。
    /// 与 push 同由网络线程调用；设备回调只访问 shared，不会跨会话播放旧数据。
    pub fn reset(&self) {
        if let Ok(mut state) = self.resample.lock() {
            *state = ResampleState::default();
        }
        if let Ok(mut shared) = self.shared.lock() {
            shared.samples.clear();
            shared.primed = false;
        }
        self.stats.chunks.store(0, Ordering::Relaxed);
        self.stats.peak.store(0, Ordering::Relaxed);
    }

    /// 取出并清零统计：(收到的块数, 峰值幅度 0..32768)。
    pub fn take_stats(&self) -> (u64, u32) {
        (
            self.stats.chunks.swap(0, Ordering::Relaxed),
            self.stats.peak.swap(0, Ordering::Relaxed),
        )
    }

    /// 写入一块交错 s16le PCM。
    pub fn push(&self, rate: u32, channels: usize, pcm: &[u8]) {
        if channels == 0 || rate == 0 {
            return;
        }
        let frame_bytes = channels * 2;
        let frames = pcm.len() / frame_bytes;
        if frames == 0 {
            return;
        }

        self.stats.chunks.fetch_add(1, Ordering::Relaxed);
        let peak = pcm
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs() as u32)
            .max()
            .unwrap_or(0);
        self.stats.peak.fetch_max(peak, Ordering::Relaxed);

        // 先转成 f32，并映射到设备声道数
        let mut input = Vec::with_capacity(frames * self.device_channels);
        for frame in 0..frames {
            let sample = |channel: usize| -> f32 {
                let index = (frame * channels + channel) * 2;
                i16::from_le_bytes([pcm[index], pcm[index + 1]]) as f32 / 32768.0
            };
            for out_channel in 0..self.device_channels {
                let value = if self.device_channels == 1 {
                    (0..channels).map(sample).sum::<f32>() / channels as f32
                } else {
                    sample(out_channel.min(channels - 1))
                };
                input.push(value);
            }
        }

        let converted = if rate == self.device_rate {
            input
        } else {
            self.resample_linear(&input, rate)
        };

        let max_samples = self.device_rate as usize * self.device_channels * MAX_BUFFER_MS / 1000;
        if let Ok(mut guard) = self.shared.lock() {
            guard.samples.extend(converted);
            let excess = guard.samples.len().saturating_sub(max_samples);
            if excess > 0 {
                // 丢掉最旧的，按整帧丢，避免声道错位
                let drop = excess - excess % self.device_channels;
                guard.samples.drain(..drop);
            }
        }
    }

    /// 线性插值重采样。`input` 已经是设备声道数的交错数据。
    fn resample_linear(&self, input: &[f32], rate: u32) -> Vec<f32> {
        let channels = self.device_channels;
        let step = rate as f64 / self.device_rate as f64;
        let mut state = match self.resample.lock() {
            Ok(state) => state,
            Err(_) => return Vec::new(),
        };
        if state.last.len() != channels {
            state.last = vec![0.0; channels];
        }
        let frames = input.len() / channels;
        let mut output = Vec::with_capacity((frames as f64 / step) as usize * channels + channels);
        // position 以"当前块第 0 帧"为 0；负值表示还在上一块最后一帧和本块第 0 帧之间
        let mut position = state.position;
        while position < frames as f64 - 1.0 {
            let base = position.floor();
            let fraction = (position - base) as f32;
            for channel in 0..channels {
                let a = if base < 0.0 {
                    state.last[channel]
                } else {
                    input[base as usize * channels + channel]
                };
                let next = (base + 1.0) as usize;
                let b = input[next * channels + channel];
                output.push(a + (b - a) * fraction);
            }
            position += step;
        }
        // 把相位平移到下一块：本块最后一帧变成下一块的"上一帧"
        state.position = position - (frames as f64 - 1.0) - 1.0;
        for channel in 0..channels {
            state.last[channel] = input[(frames - 1) * channels + channel];
        }
        output
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink() -> AudioSink {
        AudioSink {
            shared: Arc::new(Mutex::new(Shared {
                samples: VecDeque::new(),
                primed: false,
            })),
            device_rate: 48_000,
            device_channels: 2,
            resample: Arc::new(Mutex::new(ResampleState::default())),
            stats: Arc::new(Stats::default()),
        }
    }

    #[test]
    fn reset_clears_samples_priming_resampling_and_counters() {
        let sink = sink();
        sink.push(44_100, 1, &[0xFF, 0x7F, 0, 0, 0xFF, 0x7F]);
        sink.shared.lock().unwrap().primed = true;
        assert!(!sink.shared.lock().unwrap().samples.is_empty());
        assert!(!sink.resample.lock().unwrap().last.is_empty());
        sink.reset();
        let shared = sink.shared.lock().unwrap();
        assert!(shared.samples.is_empty());
        assert!(!shared.primed);
        let state = sink.resample.lock().unwrap();
        assert_eq!(state.position, 0.0);
        assert!(state.last.is_empty());
        assert_eq!(sink.take_stats(), (0, 0));
    }

    #[test]
    fn reset_starts_new_session_like_a_fresh_sink() {
        let reused = sink();
        let fresh = sink();
        let pcm = [0, 0, 0xFF, 0x7F, 0, 0, 0xFF, 0x7F];
        reused.push(44_100, 1, &pcm);
        reused.reset();
        reused.push(44_100, 1, &pcm);
        fresh.push(44_100, 1, &pcm);
        assert_eq!(
            reused.shared.lock().unwrap().samples,
            fresh.shared.lock().unwrap().samples
        );
        assert_eq!(reused.take_stats(), fresh.take_stats());
        reused.reset();
        reused.reset();
        assert!(reused.shared.lock().unwrap().samples.is_empty());
    }
}
