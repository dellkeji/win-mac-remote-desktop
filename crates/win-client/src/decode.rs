//! 视频解码线程：H.264 解码、YUV→RGBA 颜色转换、无损静帧（PNG）解码都在这里完成，
//! 界面线程只负责取走最新图像并上传成纹理，不再被 10ms 级的解码拖住。
//!
//! 线程从网络线程拿 `ReceivedFrame`（帧流按序读取，所以这里的顺序就是发送顺序）。
//! 一次醒来会把队列里已有的帧全部处理完：H.264 帧必须逐帧解码（参考链不能断），
//! 但颜色转换只对批里最后一帧做一次，积压时不会白白转换中间帧。

use crate::net::{same_session, ConnectionState, ReceivedFrame};
use crate::png;
use crate::video::VideoDecoder;
use eframe::egui::{self, Color32, ColorImage};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// 解码线程与界面线程共享的状态。计数器由界面线程每秒 `swap(0)` 取走并换算。
#[derive(Default)]
pub struct DecodeShared {
    image: Mutex<Option<Arc<ColorImage>>>,
    /// 最近一张图像的尺寸，高 32 位为宽、低 32 位为高。
    size: AtomicU64,
    pub frames: AtomicU64,
    pub bytes: AtomicU64,
    /// H.264 解码（含拷出 YUV 平面）累计耗时，微秒。
    pub decode_us: AtomicU64,
    /// 颜色转换累计耗时与次数，微秒。
    pub convert_us: AtomicU64,
    pub converts: AtomicU64,
    /// 累计解码失败次数（不清零）。
    pub errors: AtomicU64,
    /// 解码失败后需要向 Mac 要关键帧；界面线程负责去抖并发送。
    pub keyframe_wanted: AtomicBool,
}

impl DecodeShared {
    /// 取走最新的待显示图像（没有新图时为 None）。
    pub fn take_image(&self) -> Option<Arc<ColorImage>> {
        self.image.lock().ok().and_then(|mut slot| slot.take())
    }

    /// 最近一张图像的尺寸；尚无画面为 (0, 0)。
    pub fn size(&self) -> (usize, usize) {
        let packed = self.size.load(Ordering::Acquire);
        ((packed >> 32) as usize, (packed & 0xFFFF_FFFF) as usize)
    }

    fn set_size(&self, width: usize, height: usize) {
        self.size
            .store(((width as u64) << 32) | height as u64, Ordering::Release);
    }
}

/// 启动解码线程；网络线程释放发送端（连接销毁）后线程自行退出。
pub fn spawn(
    frames: mpsc::Receiver<ReceivedFrame>,
    state: Arc<ConnectionState>,
    shared: Arc<DecodeShared>,
    ctx: egui::Context,
) {
    let spawned = std::thread::Builder::new()
        .name("video-decode".to_owned())
        .spawn(move || run(frames, &state, &shared, &ctx));
    if let Err(error) = spawned {
        crate::log_line(&format!("启动解码线程失败：{error}"));
    }
}

fn run(
    frames: mpsc::Receiver<ReceivedFrame>,
    state: &ConnectionState,
    shared: &DecodeShared,
    ctx: &egui::Context,
) {
    let mut decoder = match VideoDecoder::new() {
        Ok(decoder) => {
            static LOGGED: std::sync::Once = std::sync::Once::new();
            let kind = if decoder.is_hardware() {
                "Media Foundation 硬解"
            } else {
                "OpenH264 软解"
            };
            LOGGED.call_once(|| crate::log_line(&format!("视频解码：{kind}")));
            decoder
        }
        Err(error) => {
            crate::log_line(&format!("创建解码器失败：{error:#}"));
            return;
        }
    };
    let mut generation = 0u64;
    let mut last_still_log: Option<Instant> = None;

    while let Ok(first) = frames.recv() {
        let mut batch = vec![first];
        while let Ok(more) = frames.try_recv() {
            batch.push(more);
        }
        // 批内由静帧产生的待显示图像；后面如果又解出更新的视频帧会被取代。
        let mut still_image: Option<Arc<ColorImage>> = None;

        for frame in batch {
            if !same_session(frame.generation, state.generation.load(Ordering::Acquire)) {
                continue;
            }
            if frame.generation != generation {
                // 新连接：参考链、尺寸全部重来。
                generation = frame.generation;
                let _ = decoder.reset();
                shared.set_size(0, 0);
                still_image = None;
            }

            if frame.header.kind == proto::FrameKind::Still {
                match png::decode(&frame.payload) {
                    Ok((width, height, rgba)) => {
                        let mut pixels = vec![Color32::TRANSPARENT; width * height];
                        bytemuck::cast_slice_mut::<Color32, u8>(&mut pixels).copy_from_slice(&rgba);
                        decoder.discard_pending();
                        still_image = Some(Arc::new(ColorImage {
                            size: [width, height],
                            pixels,
                        }));
                        if last_still_log.is_none_or(|at| at.elapsed() >= Duration::from_secs(5)) {
                            last_still_log = Some(Instant::now());
                            crate::log_line(&format!(
                                "无损静帧：{width}x{height}（{} KB）",
                                frame.payload.len() / 1024
                            ));
                        }
                    }
                    Err(error) => {
                        crate::log_line(&format!("无损静帧解码失败：{error:#}"));
                    }
                }
                continue;
            }

            let size = (frame.header.width as usize, frame.header.height as usize);
            if size.0 == 0 || size.1 == 0 {
                continue;
            }
            if decoder.size() != (0, 0) && decoder.size() != size {
                let _ = decoder.reset();
            }
            shared.frames.fetch_add(1, Ordering::Relaxed);
            shared
                .bytes
                .fetch_add(frame.payload.len() as u64, Ordering::Relaxed);
            let start = Instant::now();
            match decoder.decode(size.0, size.1, &frame.payload, frame.header.keyframe) {
                Ok(true) => {
                    shared
                        .decode_us
                        .fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
                    // 比批里之前的静帧更新：静帧不再显示。
                    still_image = None;
                }
                Ok(false) => {}
                Err(error) => {
                    let count = shared.errors.fetch_add(1, Ordering::Relaxed) + 1;
                    shared.keyframe_wanted.store(true, Ordering::Release);
                    // 前几次与之后每 50 次记一条，既能定位根因又不刷屏。
                    if count <= 5 || count % 50 == 0 {
                        crate::log_line(&format!(
                            "解码失败 #{count}：{error:#}（关键帧={}，{} 字节）",
                            frame.header.keyframe,
                            frame.payload.len()
                        ));
                    }
                }
            }
        }

        // 批末：转换最新解出的视频帧；没有的话发布批内的静帧。
        let start = Instant::now();
        let image = match decoder.take_image() {
            Some(image) => {
                shared
                    .convert_us
                    .fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
                shared.converts.fetch_add(1, Ordering::Relaxed);
                Some(Arc::new(image))
            }
            None => still_image,
        };
        if let Some(image) = image {
            shared.set_size(image.size[0], image.size[1]);
            if let Ok(mut slot) = shared.image.lock() {
                *slot = Some(image);
            }
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_is_packed_and_unpacked() {
        let shared = DecodeShared::default();
        assert_eq!(shared.size(), (0, 0));
        shared.set_size(1920, 1080);
        assert_eq!(shared.size(), (1920, 1080));
        shared.set_size(0, 0);
        assert_eq!(shared.size(), (0, 0));
    }

    #[test]
    fn take_image_empties_the_slot() {
        let shared = DecodeShared::default();
        assert!(shared.take_image().is_none());
        *shared.image.lock().unwrap() = Some(Arc::new(ColorImage {
            size: [1, 1],
            pixels: vec![Color32::WHITE],
        }));
        assert!(shared.take_image().is_some());
        assert!(shared.take_image().is_none());
    }
}
