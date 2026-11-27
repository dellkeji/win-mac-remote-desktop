//! macOS 入口。功能待 M0 技术验证在 Mac 上补齐（P1 采集编码、P3 虚拟显示器、P4 锁屏）。

pub fn run() {
    // TODO(P1): 读取 ~/.config/win-mac-remote/agent.toml（端口、allowed_clients）
    // TODO(P5): 检查录屏/辅助功能权限，缺失时在 Welcome 里上报对应状态
    // TODO(P1): SCStream → VTCompressionSession → transport::send_frame
    println!("remote-agent 尚未实现，等待 M0 在 Mac 上补齐");
}
