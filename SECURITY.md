# 安全策略

## 报告安全漏洞

请**不要**开公开 Issue。使用 GitHub 的私密报告通道：

仓库页面 → **Security** → **Report a vulnerability**
（直达链接：<https://github.com/dellkeji/win-mac-remote-desktop/security/advisories/new>）

我们会在 7 天内确认收到，并在修复发布后致谢（如果你愿意署名）。

## 支持范围

只维护 `main` 分支的最新版本。

## 使用与部署时需要留意的点

- **密码存放在 Windows 凭据管理器**（服务名 `win-mac-remote` + 设备地址），
  不再写进 `hosts.json`；旧版本的明文密码会在启动时自动迁出。
  地址簿文件本身（设备地址、用户名、指纹）仍是内部信息，不要提交到仓库或发给别人。
- **认证方式**：默认使用 macOS 账户密码；多人或长期使用建议改成独立远程账号
  （`set-password.sh`）或客户端证书白名单。
- **文件访问边界**：列目录与下载限制在 Mac 的 home 内；上传只写 `~/Downloads/wmr-incoming`。
- **传输**：QUIC + TLS；首次连接记住服务器指纹（TOFU），指纹变化会拒绝连接。
- **系统授权**：录屏与辅助功能授权绑定 bundle id 与签名证书；换证书重建后需要重新授权。
- **不要用 SSH 单独运行 `remote-agent-helper`** 做输入测试：TCC 只信任由 agent 拉起的实例。
