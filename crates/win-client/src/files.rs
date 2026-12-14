//! 客户端文件传输：每次操作独占一条 QUIC 双向流，流式读写，不整体载入内存。
//!
//! 结果与进度通过 `NetEvent` 回报给界面；失败统一变成 `FileError`。

use crate::net::{FileOp, NetEvent};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use transport::files as fileproto;

/// 进度事件的最小间隔，避免大文件把界面事件队列刷满。
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// 目录列表与上传确认的响应上限。
const MAX_REPLY: usize = 16 * 1024 * 1024;
/// 建流、发请求、读响应头的上限：对端没有文件服务时会一直等，必须超时报错。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// 传输中单次读写的最长等待，用于发现停滞（网络断开、对端不读流）。
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

fn timeout_error(what: &str, duration: Duration) -> anyhow::Error {
    anyhow::anyhow!("{what}超时（{} 秒无响应）", duration.as_secs())
}

/// 任务结束（成功、失败或 panic）时通知网络循环释放一个并发名额。
struct DoneGuard(tokio::sync::mpsc::UnboundedSender<()>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// 在当前连接上异步执行一次文件操作。
pub fn spawn(
    conn: quinn::Connection,
    events: mpsc::Sender<NetEvent>,
    op: FileOp,
    done: tokio::sync::mpsc::UnboundedSender<()>,
) {
    tokio::spawn(async move {
        let _guard = DoneGuard(done);
        let id = op.id();
        if let Err(error) = run(&conn, &events, op).await {
            let _ = events.send(NetEvent::FileError {
                id,
                reason: format!("{error:#}"),
            });
        }
    });
}

async fn run(conn: &quinn::Connection, events: &mpsc::Sender<NetEvent>, op: FileOp) -> Result<()> {
    match op {
        FileOp::List { id, path } => {
            let entries = list(conn, &path).await?;
            let _ = events.send(NetEvent::FileListing { id, path, entries });
        }
        FileOp::Download { id, path, dest } => {
            download(conn, &path, &dest, &mut throttled(id, events)).await?;
            let _ = events.send(NetEvent::FileDownloaded { id, dest });
        }
        FileOp::DownloadTree { id, path, dest } => {
            download_tree(conn, &path, &dest, &mut throttled(id, events)).await?;
            let _ = events.send(NetEvent::FileDownloaded { id, dest });
        }
        FileOp::Upload { id, local, remote } => {
            upload(conn, &local, remote.as_deref(), &mut throttled(id, events)).await?;
            let _ = events.send(NetEvent::FileUploaded { id });
        }
        FileOp::UploadTree { id, dir } => {
            upload_tree(conn, &dir, &mut throttled(id, events)).await?;
            let _ = events.send(NetEvent::FileUploaded { id });
        }
    }
    Ok(())
}

/// 带节流的进度回调；最后一块（done == total）一定会发出。
fn throttled(id: u64, events: &mpsc::Sender<NetEvent>) -> impl FnMut(u64, u64) + '_ {
    let mut last: Option<Instant> = None;
    move |done, total| {
        let due = last.is_none_or(|at| at.elapsed() >= PROGRESS_INTERVAL);
        if due || done == total {
            last = Some(Instant::now());
            let _ = events.send(NetEvent::FileProgress { id, done, total });
        }
    }
}

async fn list(conn: &quinn::Connection, path: &str) -> Result<Vec<transport::Entry>> {
    let body = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let (mut send, mut recv) = conn.open_bi().await.context("打开文件流失败")?;
        send.write_all(&fileproto::encode_list(path))
            .await
            .context("发送列目录请求失败")?;
        send.finish().context("结束请求失败")?;
        recv.read_to_end(MAX_REPLY).await.context("读目录响应失败")
    })
    .await
    .map_err(|_| timeout_error("列目录", REQUEST_TIMEOUT))??;
    fileproto::parse_entries(&body)
}

/// 读下载响应头：成功返回文件大小，失败把服务端的原因作为错误。
async fn read_download_head(recv: &mut quinn::RecvStream) -> Result<u64> {
    let mut status = [0u8; 1];
    recv.read_exact(&mut status)
        .await
        .context("读下载响应失败")?;
    if status[0] != 0 {
        let mut len = [0u8; 4];
        recv.read_exact(&mut len).await.context("读错误信息失败")?;
        let len = u32::from_be_bytes(len) as usize;
        if len > fileproto::MAX_NAME {
            bail!("服务端返回了无法识别的错误");
        }
        let mut message = vec![0u8; len];
        recv.read_exact(&mut message)
            .await
            .context("读错误信息失败")?;
        bail!("{}", String::from_utf8_lossy(&message));
    }
    let mut size = [0u8; 8];
    recv.read_exact(&mut size).await.context("读文件大小失败")?;
    Ok(u64::from_be_bytes(size))
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// 下载到临时 `.part` 文件，完整收完才改名；中途失败会删掉残留。
async fn download(
    conn: &quinn::Connection,
    path: &str,
    dest: &Path,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let part = part_path(dest);
    let meta = meta_path(dest);
    // 上次中断留下的 .part 可以续传；服务端不认识续传操作码时自动回退成完整下载。
    let existing = tokio::fs::metadata(&part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if existing > 0 {
        match resume_download(conn, path, &part, &meta, existing, progress).await? {
            Resume::Done => return finish_download(dest, &part, &meta).await,
            Resume::Restart => {}
        }
    }

    let (mut recv, total) = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let (mut send, mut recv) = conn.open_bi().await.context("打开文件流失败")?;
        send.write_all(&fileproto::encode_download(path))
            .await
            .context("发送下载请求失败")?;
        send.finish().context("结束请求失败")?;
        let total = read_download_head(&mut recv).await?;
        Ok::<_, anyhow::Error>((recv, total))
    })
    .await
    .map_err(|_| timeout_error("等待下载响应", REQUEST_TIMEOUT))??;

    write_meta(&meta, total).await;
    // 失败时保留 .part 与 .size，下次可以接着收。
    receive_body(&mut recv, &part, 0, total, progress).await?;
    finish_download(dest, &part, &meta).await
}

enum Resume {
    /// 续传完成（或本来就已收齐）。
    Done,
    /// 残留不可用，需要完整重下。
    Restart,
}

/// 记录远端文件的总大小：续传前用来确认残留确实是同一个文件。
fn meta_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".part.size");
    PathBuf::from(name)
}

async fn write_meta(meta: &Path, total: u64) {
    let _ = tokio::fs::write(meta, total.to_string()).await;
}

async fn read_meta(meta: &Path) -> Option<u64> {
    tokio::fs::read_to_string(meta)
        .await
        .ok()?
        .trim()
        .parse()
        .ok()
}

async fn finish_download(dest: &Path, part: &Path, meta: &Path) -> Result<()> {
    tokio::fs::rename(part, dest)
        .await
        .with_context(|| format!("保存到 {} 失败", dest.display()))?;
    let _ = tokio::fs::remove_file(meta).await;
    Ok(())
}

async fn resume_download(
    conn: &quinn::Connection,
    path: &str,
    part: &Path,
    meta: &Path,
    offset: u64,
    progress: &mut impl FnMut(u64, u64),
) -> Result<Resume> {
    let mut recv = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let (mut send, recv) = conn.open_bi().await.context("打开文件流失败")?;
        send.write_all(&fileproto::encode_download_resume(path, offset))
            .await
            .context("发送续传请求失败")?;
        send.finish().context("结束请求失败")?;
        Ok::<_, anyhow::Error>(recv)
    })
    .await
    .map_err(|_| timeout_error("建立续传流", REQUEST_TIMEOUT))??;

    let head = tokio::time::timeout(REQUEST_TIMEOUT, read_download_head(&mut recv))
        .await
        .map_err(|_| timeout_error("等待下载响应", REQUEST_TIMEOUT))?;
    let total = match head {
        Ok(total) => total,
        // 旧版 Mac 端不认识续传操作码：丢弃残留，改为完整下载。
        Err(error) if error.to_string().contains("未知操作码") => return Ok(Resume::Restart),
        Err(error) => return Err(error),
    };

    // 残留与远端对不上（换了文件或文件被改动）：丢弃重来。
    if read_meta(meta).await != Some(total) || total < offset {
        let _ = tokio::fs::remove_file(part).await;
        let _ = tokio::fs::remove_file(meta).await;
        return Ok(Resume::Restart);
    }
    if total == offset {
        return Ok(Resume::Done);
    }
    write_meta(meta, total).await;
    receive_body(&mut recv, part, offset, total, progress).await?;
    Ok(Resume::Done)
}

async fn receive_body(
    recv: &mut quinn::RecvStream,
    part: &Path,
    start: u64,
    total: u64,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let mut file = if start > 0 {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(part)
            .await
            .with_context(|| format!("续写文件失败：{}", part.display()))?
    } else {
        tokio::fs::File::create(part)
            .await
            .with_context(|| format!("创建文件失败：{}", part.display()))?
    };
    let mut buffer = vec![0u8; fileproto::CHUNK];
    let mut done = start;
    progress(done, total);
    loop {
        let n = tokio::time::timeout(STALL_TIMEOUT, recv.read(&mut buffer))
            .await
            .map_err(|_| timeout_error("下载停滞", STALL_TIMEOUT))?
            .context("读文件数据失败")?;
        let Some(n) = n else { break };
        file.write_all(&buffer[..n])
            .await
            .context("写本地文件失败")?;
        done += n as u64;
        progress(done, total);
    }
    file.flush().await.context("刷新本地文件失败")?;
    if done != total {
        bail!("下载中断：只收到 {done}/{total} 字节");
    }
    Ok(())
}

/// 上传：边读本地文件边写流；服务端收齐后回一个状态字节。
async fn upload(
    conn: &quinn::Connection,
    local: &Path,
    remote: Option<&str>,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    // 上传目录时用远端相对路径（子目录/文件名），单文件上传则只用文件名。
    let name = match remote {
        Some(relative) => relative.to_owned(),
        None => local
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .context("本地路径没有文件名")?,
    };
    let mut file = tokio::fs::File::open(local)
        .await
        .with_context(|| format!("打开 {} 失败", local.display()))?;
    let metadata = file.metadata().await.context("读文件信息失败")?;
    if metadata.is_dir() {
        bail!("不能上传目录");
    }
    let total = metadata.len();

    let (mut send, mut recv) = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let (mut send, recv) = conn.open_bi().await.context("打开文件流失败")?;
        send.write_all(&fileproto::encode_upload_head(&name, total))
            .await
            .context("发送上传请求失败")?;
        Ok::<_, anyhow::Error>((send, recv))
    })
    .await
    .map_err(|_| timeout_error("建立上传流", REQUEST_TIMEOUT))??;
    let mut buffer = vec![0u8; fileproto::CHUNK];
    let mut done = 0u64;
    progress(0, total);
    loop {
        let n = file.read(&mut buffer).await.context("读本地文件失败")?;
        if n == 0 {
            break;
        }
        tokio::time::timeout(STALL_TIMEOUT, send.write_all(&buffer[..n]))
            .await
            .map_err(|_| timeout_error("上传停滞", STALL_TIMEOUT))?
            .context("发送文件数据失败")?;
        done += n as u64;
        progress(done, total);
    }
    if done != total {
        bail!("上传中止：文件在读取期间发生了变化（{done}/{total} 字节）");
    }
    send.finish().context("结束上传流失败")?;
    let reply = tokio::time::timeout(REQUEST_TIMEOUT, recv.read_to_end(MAX_REPLY))
        .await
        .map_err(|_| timeout_error("等待上传确认", REQUEST_TIMEOUT))?
        .context("读上传确认失败")?;
    fileproto::parse_status(&reply)?;
    Ok(())
}

/// 远端路径拼接（与面板里的 join 一致：根是 `/`）。
fn join_remote(path: &str, name: &str) -> String {
    if path == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", path.trim_end_matches('/'), name)
    }
}

/// 把远端相对路径变成本机可用的路径：替换 Windows 不允许的字符。
fn safe_local_relative(relative: &str) -> PathBuf {
    relative
        .split('/')
        .map(|segment| {
            segment
                .chars()
                .map(|c| {
                    if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                        '_'
                    } else {
                        c
                    }
                })
                .collect::<String>()
        })
        .collect()
}

/// 递归列出远端目录里的文件：`(远端路径, 相对路径, 大小)`。
fn collect_remote<'a>(
    conn: &'a quinn::Connection,
    remote_dir: &'a str,
    relative: &'a str,
    out: &'a mut Vec<(String, String, u64)>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        for entry in list(conn, remote_dir).await? {
            let remote = join_remote(remote_dir, &entry.name);
            let relative_path = if relative.is_empty() {
                entry.name.clone()
            } else {
                format!("{relative}/{}", entry.name)
            };
            if entry.is_dir {
                collect_remote(conn, &remote, &relative_path, out).await?;
            } else {
                out.push((remote, relative_path, entry.size));
            }
        }
        Ok(())
    })
}

/// 递归下载整个目录；进度按所有文件的总字节聚合。
async fn download_tree(
    conn: &quinn::Connection,
    path: &str,
    dest: &Path,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let mut files = Vec::new();
    collect_remote(conn, path, "", &mut files).await?;
    if files.is_empty() {
        bail!("目录里没有文件");
    }
    let total: u64 = files.iter().map(|file| file.2).sum();
    tokio::fs::create_dir_all(dest)
        .await
        .with_context(|| format!("创建目录失败：{}", dest.display()))?;
    let mut done = 0u64;
    progress(0, total);
    for (remote, relative, size) in files {
        let local = dest.join(safe_local_relative(&relative));
        if let Some(parent) = local.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("创建目录失败：{}", parent.display()))?;
        }
        download(conn, &remote, &local, &mut |file_done, _| {
            progress(done + file_done, total)
        })
        .await?;
        done += size;
        progress(done, total);
    }
    Ok(())
}

/// 递归收集本机目录里的文件：`(本地路径, 相对路径)`；跳过符号链接，避免成环。
fn collect_local(dir: &Path, relative: &str, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("读取 {} 失败", dir.display()))?
    {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative_path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        let path = entry.path();
        if file_type.is_dir() {
            collect_local(&path, &relative_path, out)?;
        } else if file_type.is_file() {
            out.push((path, relative_path));
        }
    }
    Ok(())
}

/// 递归上传整个目录；进度按所有文件的总字节聚合。
async fn upload_tree(
    conn: &quinn::Connection,
    dir: &Path,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    if !dir.is_dir() {
        bail!("不是目录：{}", dir.display());
    }
    let mut files = Vec::new();
    collect_local(dir, "", &mut files)?;
    if files.is_empty() {
        bail!("目录里没有文件");
    }
    let mut sizes = Vec::with_capacity(files.len());
    let mut total = 0u64;
    for (path, _) in &files {
        let size = std::fs::metadata(path)
            .with_context(|| format!("读文件信息失败：{}", path.display()))?
            .len();
        sizes.push(size);
        total += size;
    }
    let mut done = 0u64;
    progress(0, total);
    for ((path, relative), size) in files.iter().zip(sizes) {
        upload(conn, path, Some(relative), &mut |file_done, _| {
            progress(done + file_done, total)
        })
        .await?;
        done += size;
        progress(done, total);
    }
    Ok(())
}
