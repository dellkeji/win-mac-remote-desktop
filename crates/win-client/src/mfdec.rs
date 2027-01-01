//! Windows 硬件解码：Media Foundation H.264 解码器 MFT + DXVA（D3D11）。
//!
//! 只在 `cfg(windows)` 下编译。失败分两类：
//! - 初始化失败（没有可用显卡 / 驱动、MFT 不支持 D3D11、协商不出 NV12）→ 返回 Err，由上层回退 OpenH264；
//! - 解码中出错（坏帧、设备丢失等）→ 也返回 Err，上层记录一次并永久回退 OpenH264，再请求关键帧恢复。
//!
//! 输出是 GPU 纹理里的 NV12；拷到 staging 纹理读回 CPU（1280×768 实测约 1.3 ms），
//! 由上层再按现有 BT.709 限幅转换转成 `Color32`，保证与软解颜色逐像素一致。

use anyhow::{anyhow, bail, Context, Result};
use std::sync::OnceLock;
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

/// 微软自带 H.264 解码器 MFT（支持 D3D11/DXVA）。
const CLSID_MSH264_DECODER: GUID = GUID::from_u128(0x62CE7E72_4C71_4D20_B15D_452831A87D9D);

/// MF 全局初始化一次；进程退出时不做 MFShutdown（多个客户端/线程可能还在用）。
fn mf_startup() {
    static START: OnceLock<()> = OnceLock::new();
    START.get_or_init(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    });
}

/// 解码出的一帧 NV12（紧凑存储：先 width*height 的 Y，再交错 UV 平面 width/2 × height/2）。
pub struct Nv12Frame {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

struct Session {
    width: usize,
    height: usize,
    transform: IMFTransform,
    /// 保留 D3D11 设备引用：设备释放后纹理和读回都不能用。
    _device: ID3D11Device,
    provides_samples: bool,
    output_size: u32,
    pts: i64,
    /// 读回的 staging 纹理：每帧重建很贵（CreateTexture2D + 释放），按纹理描述缓存复用。
    staging: Option<(StagingKey, ID3D11Texture2D)>,
}

#[derive(PartialEq, Eq)]
struct StagingKey {
    width: u32,
    height: u32,
    format: u32,
}

unsafe fn select_output(transform: &IMFTransform) -> Result<()> {
    for index in 0..32u32 {
        let Ok(media_type) = transform.GetOutputAvailableType(0, index) else {
            break;
        };
        if media_type.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
            transform.SetOutputType(0, &media_type, 0)?;
            return Ok(());
        }
    }
    bail!("解码器没有可用的 NV12 输出类型");
}

unsafe fn make_input_sample(data: &[u8], pts_100ns: i64) -> Result<IMFSample> {
    let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
    let mut ptr = std::ptr::null_mut();
    buffer.Lock(&mut ptr, None, None)?;
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
    buffer.Unlock()?;
    buffer.SetCurrentLength(data.len() as u32)?;
    let sample = MFCreateSample()?;
    sample.AddBuffer(&buffer)?;
    sample.SetSampleTime(pts_100ns)?;
    sample.SetSampleDuration(333_333)?;
    Ok(sample)
}

/// 把 GPU 纹理里的 NV12 读回 CPU（紧凑布局）；staging 纹理按描述缓存复用。
unsafe fn read_nv12(
    sample: &IMFSample,
    width: usize,
    height: usize,
    device: &ID3D11Device,
    staging: &mut Option<(StagingKey, ID3D11Texture2D)>,
) -> Result<Vec<u8>> {
    let buffer = sample.GetBufferByIndex(0)?;
    let dxgi: IMFDXGIBuffer = buffer
        .cast()
        .context("硬解输出不是 Direct3D 资源（可能退化成了软解）")?;
    let mut raw = std::ptr::null_mut();
    dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
    let texture = ID3D11Texture2D::from_raw(raw);
    let subresource = dxgi.GetSubresourceIndex()?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    texture.GetDesc(&mut desc);
    let key = StagingKey {
        width: desc.Width,
        height: desc.Height,
        format: desc.Format.0 as u32,
    };
    if !matches!(staging, Some((cached, _)) if *cached == key) {
        let mut staging_desc = desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;
        staging_desc.ArraySize = 1;
        staging_desc.MipLevels = 1;
        let mut created: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&staging_desc, None, Some(&mut created))?;
        let created = created.ok_or_else(|| anyhow!("创建 staging 纹理失败"))?;
        *staging = Some((key, created));
    }
    let target = &staging.as_ref().expect("staging 已创建").1;
    let context = device.GetImmediateContext()?;
    context.CopySubresourceRegion(target, 0, 0, 0, 0, &texture, subresource, None);
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    context.Map(target, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
    let pitch = mapped.RowPitch as usize;
    let base = mapped.pData as *const u8;
    let texture_height = desc.Height as usize;
    let mut out = vec![0u8; width * height * 3 / 2];
    for row in 0..height {
        std::ptr::copy_nonoverlapping(
            base.add(row * pitch),
            out.as_mut_ptr().add(row * width),
            width,
        );
    }
    // UV 平面紧跟在纹理的全部 Y 行之后（行数按纹理高度，不是可见高度）。
    let uv_base = base.add(texture_height * pitch);
    for row in 0..height / 2 {
        std::ptr::copy_nonoverlapping(
            uv_base.add(row * pitch),
            out.as_mut_ptr().add(width * height + row * width),
            width,
        );
    }
    context.Unmap(target, 0);
    Ok(out)
}

impl Session {
    fn new(width: usize, height: usize) -> Result<Self> {
        mf_startup();
        unsafe {
            // 解码线程是独立线程；重复初始化返回 RPC_E_CHANGED_MODE 无妨。
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let transform: IMFTransform =
                CoCreateInstance(&CLSID_MSH264_DECODER, None, CLSCTX_INPROC_SERVER)
                    .context("创建 H.264 解码 MFT 失败")?;
            let attrs = transform.GetAttributes().context("读取解码器属性失败")?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                bail!("解码器不支持 D3D11（无法硬件解码）");
            }
            let mut device: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .context("创建 D3D11 设备失败")?;
            let device = device.ok_or_else(|| anyhow!("D3D11 设备为空"))?;
            if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
                let _ = multithread.SetMultithreadProtected(true);
            }
            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .context("创建 DXGI 设备管理器失败")?;
            let manager = manager.ok_or_else(|| anyhow!("DXGI 设备管理器为空"))?;
            manager
                .ResetDevice(&device, token)
                .context("绑定设备失败")?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("设置 D3D 管理器失败")?;
            // 低延迟：无 B 帧的流不攒帧。
            if let Ok(attributes) = transform.GetAttributes() {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            let input: IMFMediaType = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform
                .SetInputType(0, &input, 0)
                .context("设置 H.264 输入类型失败")?;
            select_output(&transform).context("选择 NV12 输出失败")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("启动解码器失败")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("启动解码流失败")?;
            let info = transform
                .GetOutputStreamInfo(0)
                .context("读取输出流信息失败")?;
            let provides_samples =
                (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            Ok(Self {
                width,
                height,
                transform,
                _device: device,
                provides_samples,
                output_size: info.cbSize,
                pts: 0,
                staging: None,
            })
        }
    }

    fn allocate_output(&self) -> Result<IMFSample> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(self.output_size.max(1))?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            Ok(sample)
        }
    }

    /// 取出解码器里已产出的所有帧，返回最后一帧（显示只需要最新一帧）。
    fn drain(&mut self) -> Result<Option<Nv12Frame>> {
        let mut latest = None;
        loop {
            unsafe {
                let mut out = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(if self.provides_samples {
                        None
                    } else {
                        Some(self.allocate_output()?)
                    }),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                };
                let mut status = 0u32;
                let result =
                    self.transform
                        .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut out.pSample);
                let _events = std::mem::ManuallyDrop::take(&mut out.pEvents);
                match result {
                    Ok(()) => {
                        if let Some(sample) = sample {
                            let data = read_nv12(
                                &sample,
                                self.width,
                                self.height,
                                &self._device,
                                &mut self.staging,
                            )?;
                            latest = Some(Nv12Frame {
                                width: self.width,
                                height: self.height,
                                data,
                            });
                        }
                    }
                    Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        return Ok(latest)
                    }
                    Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        // 分辨率/格式变化：重新选输出类型，再继续取。
                        select_output(&self.transform)?;
                    }
                    Err(error) => return Err(anyhow!("ProcessOutput 失败：{error}")),
                }
            }
        }
    }

    fn decode(&mut self, annexb: &[u8]) -> Result<Option<Nv12Frame>> {
        unsafe {
            let sample = make_input_sample(annexb, self.pts)?;
            self.pts += 333_333;
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(error) if error.code() == MF_E_NOTACCEPTING => {
                    // 输出队列满：先取走已有帧再送输入。
                    let _ = self.drain()?;
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .context("送入视频帧失败")?;
                }
                Err(error) => return Err(anyhow!("送入视频帧失败：{error}")),
            }
        }
        self.drain()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        }
    }
}

/// Media Foundation 硬件解码器封装。
pub struct MfDecoder {
    session: Option<Session>,
}

impl MfDecoder {
    pub fn new() -> Self {
        Self { session: None }
    }

    pub fn reset(&mut self) {
        self.session = None;
    }

    /// 解一帧（Annex-B，起始码格式）。尺寸变化时自动重建会话。
    pub fn decode(
        &mut self,
        width: usize,
        height: usize,
        annexb: &[u8],
    ) -> Result<Option<Nv12Frame>> {
        if self
            .session
            .as_ref()
            .is_none_or(|s| s.width != width || s.height != height)
        {
            self.session = Some(Session::new(width, height)?);
        }
        self.session.as_mut().expect("会话已创建").decode(annexb)
    }
}

/// 把 NV12 转成三个紧凑平面（供 `video.rs` 复用现有的 BT.709 转换）。
pub fn nv12_to_planes(frame: &Nv12Frame) -> (Vec<u8>, Vec<u8>, Vec<u8>, usize, usize) {
    let (w, h) = (frame.width, frame.height);
    let y = frame.data[..w * h].to_vec();
    let (cw, ch) = (w / 2, h / 2);
    let mut u = Vec::with_capacity(cw * ch);
    let mut v = Vec::with_capacity(cw * ch);
    let uv = &frame.data[w * h..];
    for row in uv.chunks_exact(w).take(ch) {
        // 每行是 u0 v0 u1 v1 ...；逐对拆到 U/V 平面。
        for pair in row.chunks_exact(2) {
            u.push(pair[0]);
            v.push(pair[1]);
        }
    }
    (y, u, v, w, h)
}
