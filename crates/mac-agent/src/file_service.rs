//! Mac 端文件服务：在已认证的 QUIC 连接上接受客户端打开的双向流，处理文件操作。
//!
//! 设计约束（安全边界在服务端落实，协议层只负责格式）：
//! - **列目录 / 下载**：路径解析后必须落在允许的根目录内（默认 home），拒绝符号链接逃逸。
//! - **上传**：只写入固定收件目录 `~/Downloads/wmr-incoming`，文件名经过
//!   [`fileproto::sanitize_file_name`] 清洗，杜绝路径穿越。
//! - 每条流一次操作，处理完即结束，不占用画面与输入通道。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use transport::files as fileproto;

/// 允许浏览与下载的根目录。默认 home，因为远端使用者就是本机用户。
fn allowed_root() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// 把客户端传来的路径解析为规范化的绝对路径。
///
/// 接受三种写法，结果都必须落在 home 内：
/// - `/Documents/a.pdf`：以 `/` 开头表示 home 下的位置（文件面板用）；
/// - `~/Documents/a.pdf`：显式 home；
/// - `/Users/<本机用户>/Documents/a.pdf`：Mac 的真实绝对路径，先剥掉 home 前缀。
///
/// 之后的越界检查（符号链接逃逸）在 [`real_within_home`] 里做。
fn resolve_within_home(raw: &str) -> Result<PathBuf> {
    resolve_under(&allowed_root(), raw)
}

/// 纯函数版本，便于单测指定 home。
fn resolve_under(home: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    let trimmed = trimmed.strip_prefix("~/").unwrap_or(trimmed);
    let trimmed = if trimmed == "~" { "" } else { trimmed };

    // 真实绝对路径：如果整段路径都在 home 下，就先剥掉 home 前缀。
    // 用 strip_prefix 按路径分量比较，不依赖 is_absolute（Windows 上以 / 开头的路径不算绝对）。
    let relative = match Path::new(trimmed).strip_prefix(home) {
        Ok(rest) => rest.to_string_lossy().into_owned(),
        Err(_) => trimmed.trim_start_matches('/').to_owned(),
    };

    let mut combined = home.to_path_buf();
    if relative.is_empty() {
        return Ok(combined);
    }
    for segment in relative.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            anyhow::bail!("不允许使用 ..");
        }
        combined.push(segment);
    }
    Ok(combined)
}

/// 进一步拒绝穿过符号链接逃出 home 的路径。
async fn real_within_home(path: &Path) -> Result<PathBuf> {
    let real = tokio::fs::canonicalize(path)
        .await
        .with_context(|| format!("路径不存在或不可访问：{}", path.display()))?;
    let home = tokio::fs::canonicalize(allowed_root())
        .await
        .context("home 目录无法解析")?;
    if !(real == home || real.starts_with(&home)) {
        anyhow::bail!("路径越界：{}", path.display());
    }
    Ok(real)
}

/// 文件服务主循环：接受双向流并逐条处理。
pub async fn run(connection: quinn::Connection, inbox: PathBuf) {
    loop {
        let (mut send, mut recv) = match connection.accept_bi().await {
            Ok(pair) => pair,
            Err(_) => return, // 连接已关闭，正常退出
        };
        let inbox = inbox.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_stream(&mut send, &mut recv, &inbox).await {
                eprintln!("[files] 操作失败：{error:#}");
                // 尽力把错误告知客户端；流可能已被写坏，忽略结果
                let _ = send
                    .write_all(&fileproto::encode_err(&format!("{error:#}")))
                    .await;
            }
            let _ = send.finish();
        });
    }
}

/// 处理一条双向流上的完整文件操作。
async fn handle_stream(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    inbox: &Path,
) -> Result<()> {
    // 请求头不会超过 MAX_NAME + 16 字节，一次读完
    let mut head = vec![0u8; fileproto::MAX_NAME + 16];
    let mut filled = 0usize;
    // 读到能识别操作码 + 后续长度前缀为止；最简做法：先把头部尽量读满
    loop {
        let Some(n) = recv
            .read(&mut head[filled..])
            .await
            .context("读文件请求头失败")?
        else {
            break;
        };
        filled += n;
        // 上传时头后面紧跟数据，最多再读一次就停（避免把数据读进头缓冲）
        if filled >= head.len() {
            break;
        }
        // 尝试判断请求是否已完整：list/download 请求就是 op+str；upload 还需要 8 字节
        if request_complete(&head[..filled]) {
            break;
        }
    }
    let head = &head[..filled];
    if head.is_empty() {
        anyhow::bail!("空请求");
    }
    match head[0] {
        fileproto::OP_LIST => {
            let mut cursor = 1usize;
            let path = fileproto::get_str(head, &mut cursor)?;
            list_dir(send, &path).await
        }
        fileproto::OP_DOWNLOAD => {
            let mut cursor = 1usize;
            let path = fileproto::get_str(head, &mut cursor)?;
            download(send, recv, &path).await
        }
        fileproto::OP_DOWNLOAD_RESUME => {
            let mut cursor = 1usize;
            let path = fileproto::get_str(head, &mut cursor)?;
            let offset = fileproto::get_u64(head, &mut cursor)?;
            download_from(send, &path, offset).await
        }
        fileproto::OP_UPLOAD => {
            let mut cursor = 1usize;
            let name = fileproto::get_str(head, &mut cursor)?;
            let size = fileproto::get_u64(head, &mut cursor)?;
            let leftover = &head[cursor.min(head.len())..];
            upload(recv, inbox, &name, size, leftover).await?;
            send.write_all(&fileproto::encode_ok())
                .await
                .context("写上传确认失败")
        }
        other => anyhow::bail!("未知操作码 {other}"),
    }
}

/// 判断已读入的请求头是否完整（操作码 + 字符串 [+ u64]）。
fn request_complete(head: &[u8]) -> bool {
    if head.len() < 5 {
        return false;
    }
    let str_len = u32::from_be_bytes(head[1..5].try_into().expect("已确认 4 字节")) as usize;
    match head[0] {
        fileproto::OP_LIST | fileproto::OP_DOWNLOAD => head.len() >= 5 + str_len,
        fileproto::OP_UPLOAD | fileproto::OP_DOWNLOAD_RESUME => head.len() >= 5 + str_len + 8,
        _ => true, // 未知操作码，直接交给 handler 报错
    }
}

/// 列出目录内容，目录在前、名称排序。
async fn list_dir(send: &mut quinn::SendStream, raw: &str) -> Result<()> {
    let target = resolve_within_home(raw)?;
    let real = real_within_home(&target).await?;
    let mut entries = Vec::new();
    let mut reader = match tokio::fs::read_dir(&real).await {
        Ok(reader) => reader,
        Err(error) => {
            let _ = send
                .write_all(&fileproto::encode_err(&format!("无法读取目录：{error}")))
                .await;
            return Ok(());
        }
    };
    while let Some(entry) = reader.next_entry().await.context("读目录项失败")? {
        let name = entry.file_name().to_string_lossy().to_string();
        let metadata = entry.metadata().await.context("读元数据失败")?;
        entries.push(fileproto::Entry {
            name,
            is_dir: metadata.is_dir(),
            size: if metadata.is_dir() { 0 } else { metadata.len() },
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let body = fileproto::encode_entries(&entries);
    send.write_all(&body).await.context("写目录列表失败")?;
    Ok(())
}

/// 下载：流式读取并发送，不整体载入内存。
async fn download(
    send: &mut quinn::SendStream,
    _recv: &mut quinn::RecvStream,
    raw: &str,
) -> Result<()> {
    download_from(send, raw, 0).await
}

/// 从 `offset` 开始发送文件；响应头与完整下载一致（状态 + 文件总大小）。
async fn download_from(send: &mut quinn::SendStream, raw: &str, offset: u64) -> Result<()> {
    let target = resolve_within_home(raw)?;
    let real = real_within_home(&target).await?;
    let metadata = tokio::fs::metadata(&real)
        .await
        .with_context(|| format!("读文件元数据失败：{}", real.display()))?;
    if metadata.is_dir() {
        let _ = send
            .write_all(&fileproto::encode_err("这是一个目录，不能下载"))
            .await;
        return Ok(());
    }
    let mut file = match tokio::fs::File::open(&real).await {
        Ok(file) => file,
        Err(error) => {
            let _ = send
                .write_all(&fileproto::encode_err(&format!("打开文件失败：{error}")))
                .await;
            return Ok(());
        }
    };

    let total = metadata.len();
    if offset > total {
        let _ = send
            .write_all(&fileproto::encode_err("续传偏移超出文件大小"))
            .await;
        return Ok(());
    }

    // 响应头：状态 + 大小（始终是文件总大小，客户端据此判断是否还要收）
    let mut head = fileproto::encode_ok();
    head.extend_from_slice(&total.to_be_bytes());
    send.write_all(&head).await.context("写下载头失败")?;

    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .context("定位文件失败")?;
    }

    let mut buffer = vec![0u8; fileproto::CHUNK];
    loop {
        let n = file.read(&mut buffer).await.context("读文件内容失败")?;
        if n == 0 {
            break;
        }
        send.write_all(&buffer[..n])
            .await
            .context("发文件数据失败")?;
    }
    Ok(())
}

/// 上传：把数据流写进收件目录，清洗文件名。
async fn upload(
    recv: &mut quinn::RecvStream,
    inbox: &Path,
    raw_name: &str,
    size: u64,
    leftover: &[u8],
) -> Result<()> {
    // 上传文件夹时会带子目录：逐段清洗后仍落在收件目录内。
    let name = fileproto::sanitize_relative_path(raw_name)
        .ok_or_else(|| anyhow::anyhow!("文件名不合法，已拒绝"))?;
    if size > 8 * 1024 * 1024 * 1024 {
        anyhow::bail!("文件超过 8 GiB，拒绝接收");
    }
    let dest = inbox.join(&name);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .context("创建收件目录失败")?;
    }
    // 同名文件不覆盖：追加序号。用 Path 拆 stem / ext，避免手工字符串操作的边界问题。
    let mut final_path = dest.clone();
    let mut serial = 1u32;
    while tokio::fs::try_exists(&final_path).await.unwrap_or(false) {
        let p = std::path::Path::new(&name);
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(&name);
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{s}"))
            .unwrap_or_default();
        // 序号加在末段文件名上，目录结构保持不变。
        let renamed = match p.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent
                .join(format!("{stem}-{serial}{ext}"))
                .to_string_lossy()
                .into_owned(),
            _ => format!("{stem}-{serial}{ext}"),
        };
        final_path = inbox.join(renamed);
        serial += 1;
    }
    let mut file = tokio::fs::File::create(&final_path)
        .await
        .with_context(|| format!("创建文件失败：{}", final_path.display()))?;

    let mut received = 0u64;
    if !leftover.is_empty() {
        file.write_all(leftover).await.context("写首批数据失败")?;
        received += leftover.len() as u64;
    }
    let mut buffer = vec![0u8; fileproto::CHUNK];
    while received < size {
        let want = buffer.len().min((size - received) as usize);
        let Some(n) = recv.read(&mut buffer[..want]).await.context("读上传数据")? else {
            anyhow::bail!("上传中断：只收到 {received}/{size} 字节");
        };
        file.write_all(&buffer[..n]).await.context("写上传数据")?;
        received += n as u64;
    }
    eprintln!(
        "[files] 收到上传 {}（{} 字节）",
        final_path.display(),
        received
    );
    Ok(())
}

/// 验证路径解析逻辑（不触碰真实文件系统）。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_home() {
        assert!(resolve_within_home("/Documents").is_ok());
        assert!(resolve_within_home("/../../etc/passwd").is_err());
        assert!(resolve_within_home("").is_ok()); // 根 = home
    }

    #[test]
    fn accepts_home_relative_tilde_and_absolute() {
        let home = PathBuf::from("/Users/macuser");
        let documents = home.join("Documents");
        // 面板用的相对写法
        assert_eq!(resolve_under(&home, "/Documents").unwrap(), documents);
        // 显式 home
        assert_eq!(resolve_under(&home, "~/Documents").unwrap(), documents);
        assert_eq!(resolve_under(&home, "~").unwrap(), home);
        // Mac 真实绝对路径：剥掉 home 前缀
        assert_eq!(
            resolve_under(&home, "/Users/macuser/Documents").unwrap(),
            documents
        );
        // 不带前导斜杠
        assert_eq!(resolve_under(&home, "Documents").unwrap(), documents);
        // 根与空串
        assert_eq!(resolve_under(&home, "/").unwrap(), home);
        assert_eq!(resolve_under(&home, "").unwrap(), home);
        // home 之外的绝对路径按 home 相对处理（随后由越界检查兜底）
        assert_eq!(
            resolve_under(&home, "/etc/passwd").unwrap(),
            home.join("etc").join("passwd")
        );
    }

    #[test]
    fn rejects_parent_segments_in_all_forms() {
        let home = PathBuf::from("/Users/macuser");
        assert!(resolve_under(&home, "/../etc/passwd").is_err());
        assert!(resolve_under(&home, "~/../etc/passwd").is_err());
        assert!(resolve_under(&home, "/Users/macuser/../etc").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn empty_segments_are_ignored() {
        use std::path::Component;
        let p = resolve_within_home("/a//b/./c").unwrap();
        let segs: Vec<_> = p.components().collect();
        assert!(matches!(segs[..], [Component::RootDir, ..]));
        assert!(p.ends_with("a/b/c"));
    }

    #[test]
    #[cfg(windows)]
    fn empty_segments_are_ignored() {
        // Windows 下 Path 组件不产生 RootDir；只验证路径以 a/b/c 结尾。
        let p = resolve_within_home("/a//b/./c").unwrap();
        assert!(p.ends_with("a/b/c"));
    }

    /// 验证同名改名逻辑，纯字符串操作，不写文件系统。
    fn renamed(name: &str, serial: u32) -> String {
        let p = std::path::Path::new(name);
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{s}"))
            .unwrap_or_default();
        format!("{stem}-{serial}{ext}")
    }

    #[test]
    fn rename_keeps_extension() {
        assert_eq!(renamed("a.txt", 1), "a-1.txt");
        assert_eq!(renamed("archive.tar.gz", 2), "archive.tar-2.gz");
    }

    #[test]
    fn rename_no_extension() {
        assert_eq!(renamed("README", 1), "README-1");
    }

    #[test]
    fn rename_hidden_file() {
        // ".gitignore" → stem=".gitignore", ext="" (Path treats entire name as stem)
        assert_eq!(renamed(".gitignore", 1), ".gitignore-1");
    }
}
