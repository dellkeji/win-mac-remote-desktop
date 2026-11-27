//! Mac 端远程代理。
//!
//! 全部实现都在 `#[cfg(target_os = "macos")]` 下，因此在 Windows 上编译成空程序，
//! 不影响 workspace 的构建与测试。
//!
//! 后续模块划分（见设计文档第 10 节）：
//! - capture：ScreenCaptureKit 采集，输出 IOSurface
//! - codec：VideoToolbox HEVC（实时模式、无 B 帧、4:4:4 可选）
//! - display：虚拟显示器（CGVirtualDisplay）与分辨率协商
//! - input：CGEventPost 注入、光标形状
//! - clipboard：NSPasteboard 轮询

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("remote-agent 只能在 macOS 上运行");
    std::process::exit(1);
}
