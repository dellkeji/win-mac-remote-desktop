//! 文件传输协议：每条文件操作独占一条双向流，与画面、输入互不干扰。
//!
//! 一条流的布局：
//! ```text
//! [操作码 u8]
//!   0x01 列目录：请求 [路径]，响应 [状态]
//!   0x02 下载：  请求 [路径]，响应 [状态][大小 u64][数据…]
//!   0x03 上传：  请求 [文件名][大小 u64][数据…]，响应 [状态]
//! 状态：0x00 成功；0x01 失败，其后跟随 [消息]
//! ```
//! 字符串统一为 `[长度 u32][UTF-8]`。
//!
//! 传输层不关心路径安全：列出/下载的可访问范围、上传的落盘位置与文件名清洗，
//! 都由 Mac 端的服务端逻辑决定。

use anyhow::{bail, Context, Result};

/// 单块读写大小。64 KiB 与 QUIC 流控窗口配合良好，太大会增加内存峰值。
pub const CHUNK: usize = 64 * 1024;

/// 单条路径或文件名的上限，防止异常长度。
pub const MAX_NAME: usize = 4096;

/// 列目录：返回该目录下的条目。
pub const OP_LIST: u8 = 0x01;
/// 下载：读取一个文件的完整内容。
pub const OP_DOWNLOAD: u8 = 0x02;
/// 上传：把内容写到接收端的收件目录。
pub const OP_UPLOAD: u8 = 0x03;
/// 续传下载：从指定偏移量开始发送文件内容（响应头与下载一致）。
pub const OP_DOWNLOAD_RESUME: u8 = 0x04;

const STATUS_OK: u8 = 0x00;
const STATUS_ERR: u8 = 0x01;

/// 目录条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// 把字符串编码成 `[长度][字节]`。
pub fn put_str(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

/// 从游标位置读一个字符串，并把游标前移。
pub fn get_str(data: &[u8], cursor: &mut usize) -> Result<String> {
    if data.len() - *cursor < 4 {
        bail!("数据不完整：缺少字符串长度");
    }
    let len = u32::from_be_bytes(
        data[*cursor..*cursor + 4]
            .try_into()
            .expect("已确认 4 字节"),
    ) as usize;
    *cursor += 4;
    if len > MAX_NAME {
        bail!("字符串长度 {len} 超过上限 {MAX_NAME}");
    }
    if data.len() - *cursor < len {
        bail!("数据不完整：字符串被截断");
    }
    let text = std::str::from_utf8(&data[*cursor..*cursor + len])
        .context("字符串不是合法 UTF-8")?
        .to_owned();
    *cursor += len;
    Ok(text)
}

pub fn get_u64(data: &[u8], cursor: &mut usize) -> Result<u64> {
    if data.len() - *cursor < 8 {
        bail!("数据不完整：缺少 64 位整数");
    }
    let value = u64::from_be_bytes(
        data[*cursor..*cursor + 8]
            .try_into()
            .expect("已确认 8 字节"),
    );
    *cursor += 8;
    Ok(value)
}

/// 请求：列目录。
pub fn encode_list(path: &str) -> Vec<u8> {
    let mut out = vec![OP_LIST];
    put_str(&mut out, path);
    out
}

/// 请求：下载。
pub fn encode_download_resume(path: &str, offset: u64) -> Vec<u8> {
    let mut out = vec![OP_DOWNLOAD_RESUME];
    put_str(&mut out, path);
    out.extend_from_slice(&offset.to_be_bytes());
    out
}

pub fn encode_download(path: &str) -> Vec<u8> {
    let mut out = vec![OP_DOWNLOAD];
    put_str(&mut out, path);
    out
}

/// 请求头：上传。其后紧跟文件数据。
pub fn encode_upload_head(name: &str, size: u64) -> Vec<u8> {
    let mut out = vec![OP_UPLOAD];
    put_str(&mut out, name);
    out.extend_from_slice(&size.to_be_bytes());
    out
}

/// 响应：成功 / 失败。
pub fn encode_ok() -> Vec<u8> {
    vec![STATUS_OK]
}

pub fn encode_err(message: &str) -> Vec<u8> {
    let mut out = vec![STATUS_ERR];
    put_str(&mut out, message);
    out
}

/// 响应：目录列表。
pub fn encode_entries(entries: &[Entry]) -> Vec<u8> {
    let mut out = encode_ok();
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for entry in entries {
        put_str(&mut out, &entry.name);
        out.push(u8::from(entry.is_dir));
        out.extend_from_slice(&entry.size.to_be_bytes());
    }
    out
}

/// 解析状态字节；成功返回剩余游标，失败返回服务端消息。
pub fn parse_status(data: &[u8]) -> Result<usize> {
    match data.first() {
        None => bail!("响应为空"),
        Some(&STATUS_OK) => Ok(1),
        Some(&STATUS_ERR) => {
            let mut cursor = 1;
            let message = get_str(data, &mut cursor).unwrap_or_else(|_| "未知错误".to_owned());
            bail!("{message}")
        }
        Some(other) => bail!("无法识别的状态字节 {other}"),
    }
}

/// 解析目录列表响应。
pub fn parse_entries(data: &[u8]) -> Result<Vec<Entry>> {
    let mut cursor = parse_status(data)?;
    if data.len() - cursor < 4 {
        bail!("目录响应不完整：缺少条目数");
    }
    let count =
        u32::from_be_bytes(data[cursor..cursor + 4].try_into().expect("已确认 4 字节")) as usize;
    cursor += 4;
    let mut entries = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let name = get_str(data, &mut cursor)?;
        if data.len() - cursor < 9 {
            bail!("目录响应不完整：条目被截断");
        }
        let is_dir = data[cursor] != 0;
        cursor += 1;
        let size = get_u64(data, &mut cursor)?;
        entries.push(Entry { name, is_dir, size });
    }
    Ok(entries)
}

/// 解析下载响应头：返回 (文件大小, 数据起始偏移)。
pub fn parse_download_head(data: &[u8]) -> Result<(u64, usize)> {
    let mut cursor = parse_status(data)?;
    let size = get_u64(data, &mut cursor)?;
    Ok((size, cursor))
}

/// 把服务端返回的上传文件名清洗成安全的单段名称。
///
/// 只取最后一段，并拒绝空名、`.`、`..`、路径分隔符与控制字符，
/// 避免对端通过文件名写到收件目录之外。
pub fn sanitize_file_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Windows 传过来的可能带反斜杠，统一按两种分隔符取末段。
    let last = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    if last.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(last.to_owned())
}

/// 清洗“相对路径”（上传文件夹时用）：逐段清洗后用 `/` 连接。
///
/// 任何一段是 `.`、`..`、空串或含控制字符都整体拒绝，避免路径穿越。
pub fn sanitize_relative_path(raw: &str) -> Option<String> {
    let mut segments = Vec::new();
    for part in raw.trim().split(['/', '\\']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part == "." || part == ".." || part.chars().any(|c| c.is_control()) {
            return None;
        }
        segments.push(part.to_owned());
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_path_keeps_structure() {
        assert_eq!(
            sanitize_relative_path("sub/dir/a.txt").as_deref(),
            Some("sub/dir/a.txt")
        );
        assert_eq!(
            sanitize_relative_path("sub\\dir\\a.txt").as_deref(),
            Some("sub/dir/a.txt")
        );
        assert_eq!(
            sanitize_relative_path("  a.txt  ").as_deref(),
            Some("a.txt")
        );
    }

    #[test]
    fn relative_path_rejects_traversal() {
        assert!(sanitize_relative_path("../a.txt").is_none());
        assert!(sanitize_relative_path("sub/../../a.txt").is_none());
        assert!(sanitize_relative_path("./").is_none());
        assert!(sanitize_relative_path("").is_none());
        assert!(sanitize_relative_path("a\u{0}b").is_none());
    }

    #[test]
    fn download_resume_request_shape() {
        let encoded = encode_download_resume("/Documents/a.bin", 4096);
        assert_eq!(encoded[0], OP_DOWNLOAD_RESUME);
        let mut cursor = 1usize;
        assert_eq!(get_str(&encoded, &mut cursor).unwrap(), "/Documents/a.bin");
        assert_eq!(get_u64(&encoded, &mut cursor).unwrap(), 4096);
    }

    #[test]
    fn list_request_round_trip() {
        let encoded = encode_list("/Users/macuser/Documents");
        assert_eq!(encoded[0], OP_LIST);
        let mut cursor = 1;
        assert_eq!(
            get_str(&encoded, &mut cursor).unwrap(),
            "/Users/macuser/Documents"
        );
        assert_eq!(cursor, encoded.len());
    }

    #[test]
    fn entries_round_trip_including_unicode() {
        let entries = vec![
            Entry {
                name: "报表 2026.xlsx".to_owned(),
                is_dir: false,
                size: 12_345,
            },
            Entry {
                name: "子目录".to_owned(),
                is_dir: true,
                size: 0,
            },
        ];
        let decoded = parse_entries(&encode_entries(&entries)).unwrap();
        assert_eq!(decoded, entries);
    }

    #[test]
    fn error_status_carries_message() {
        let error = parse_status(&encode_err("没有权限")).unwrap_err();
        assert!(error.to_string().contains("没有权限"), "{error}");
    }

    #[test]
    fn download_head_reports_size_and_offset() {
        let mut body = encode_ok();
        body.extend_from_slice(&9u64.to_be_bytes());
        body.extend_from_slice(b"payload!!");
        let (size, offset) = parse_download_head(&body).unwrap();
        assert_eq!(size, 9);
        assert_eq!(&body[offset..], b"payload!!");
    }

    #[test]
    fn upload_head_carries_name_and_size() {
        let encoded = encode_upload_head("a.txt", 42);
        assert_eq!(encoded[0], OP_UPLOAD);
        let mut cursor = 1;
        assert_eq!(get_str(&encoded, &mut cursor).unwrap(), "a.txt");
        assert_eq!(get_u64(&encoded, &mut cursor).unwrap(), 42);
    }

    #[test]
    fn truncated_input_is_rejected_not_panicking() {
        assert!(parse_entries(&[]).is_err());
        assert!(parse_entries(&[STATUS_OK]).is_err());
        assert!(parse_entries(&[STATUS_OK, 0, 0, 0, 1]).is_err());
        assert!(parse_status(&[]).is_err());
        assert!(parse_status(&[0x7F]).is_err());
        let mut cursor = 0;
        assert!(get_str(&[0, 0, 0, 10, b'x'], &mut cursor).is_err());
    }

    #[test]
    fn oversized_name_is_rejected() {
        let mut data = vec![STATUS_OK, 0, 0, 0, 1];
        data.extend_from_slice(&((MAX_NAME + 1) as u32).to_be_bytes());
        assert!(parse_entries(&data).is_err());
    }

    #[test]
    fn file_name_sanitizing_blocks_traversal() {
        assert_eq!(
            sanitize_file_name("report.pdf").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            sanitize_file_name("/tmp/evil/../../etc/passwd").as_deref(),
            Some("passwd")
        );
        assert_eq!(
            sanitize_file_name(r"C:\Windows\System32\drivers\etc\hosts").as_deref(),
            Some("hosts")
        );
        assert_eq!(
            sanitize_file_name("  报表.xlsx  ").as_deref(),
            Some("报表.xlsx")
        );
        for bad in ["", "   ", ".", "..", "/", "\\", "a\u{0}b"] {
            assert!(sanitize_file_name(bad).is_none(), "应拒绝：{bad:?}");
        }
    }
}
