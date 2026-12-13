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
        FileOp::Upload { id, local } => {
            upload(conn, &local, &mut throttled(id, events)).await?;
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

    let part = part_path(dest);
    match receive_body(&mut recv, &part, total, progress).await {
        Ok(()) => tokio::fs::rename(&part, dest)
            .await
            .with_context(|| format!("保存到 {} 失败", dest.display())),
        Err(error) => {
            let _ = tokio::fs::remove_file(&part).await;
            Err(error)
        }
    }
}

async fn receive_body(
    recv: &mut quinn::RecvStream,
    part: &Path,
    total: u64,
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let mut file = tokio::fs::File::create(part)
        .await
        .with_context(|| format!("创建文件失败：{}", part.display()))?;
    let mut buffer = vec![0u8; fileproto::CHUNK];
    let mut done = 0u64;
    progress(0, total);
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
    progress: &mut impl FnMut(u64, u64),
) -> Result<()> {
    let name = local
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .context("本地路径没有文件名")?;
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
