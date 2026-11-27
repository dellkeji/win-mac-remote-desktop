//! 最小二进制读写工具：无符号 varint、zigzag 有符号整数、长度前缀的字节串。

/// 追加写入缓冲区。
#[derive(Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    pub fn put_u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    pub fn put_bool(&mut self, value: bool) {
        self.buf.push(u8::from(value));
    }

    pub fn put_varint(&mut self, mut value: u64) {
        loop {
            let byte = (value & 0x7F) as u8;
            value >>= 7;
            if value == 0 {
                self.buf.push(byte);
                break;
            }
            self.buf.push(byte | 0x80);
        }
    }

    pub fn put_u16(&mut self, value: u16) {
        self.put_varint(u64::from(value));
    }

    pub fn put_u32(&mut self, value: u32) {
        self.put_varint(u64::from(value));
    }

    pub fn put_i32(&mut self, value: i32) {
        let zigzag = (value as u32).wrapping_shl(1) ^ ((value >> 31) as u32);
        self.put_varint(u64::from(zigzag));
    }

    pub fn put_bytes(&mut self, bytes: &[u8]) {
        self.put_varint(bytes.len() as u64);
        self.buf.extend_from_slice(bytes);
    }

    pub fn put_str(&mut self, value: &str) {
        self.put_bytes(value.as_bytes());
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// 解码错误。所有"输入不合法"都用这一个类型，便于上层统一处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// 数据不够，或长度字段超出剩余字节。
    Truncated,
    /// varint 超过 10 字节。
    VarintOverflow,
    /// 未知的消息标签。
    BadTag(u8),
    /// 布尔值不是 0/1。
    BadBool(u8),
    /// 枚举值越界。
    BadEnum(&'static str, u8),
    /// 字符串不是合法 UTF-8。
    BadUtf8,
    /// 消息解析完后还有多余字节。
    TrailingBytes(usize),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => write!(f, "数据被截断"),
            Self::VarintOverflow => write!(f, "varint 过长"),
            Self::BadTag(tag) => write!(f, "未知消息标签 {tag}"),
            Self::BadBool(value) => write!(f, "非法布尔值 {value}"),
            Self::BadEnum(name, value) => write!(f, "{name} 取值越界：{value}"),
            Self::BadUtf8 => write!(f, "字符串不是合法 UTF-8"),
            Self::TrailingBytes(count) => write!(f, "消息尾部有 {count} 个多余字节"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// 只读游标。
#[derive(Debug)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// 还没读取的字节数。
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub fn get_u8(&mut self) -> Result<u8, DecodeError> {
        let byte = *self.buf.get(self.pos).ok_or(DecodeError::Truncated)?;
        self.pos += 1;
        Ok(byte)
    }

    pub fn get_bool(&mut self) -> Result<bool, DecodeError> {
        match self.get_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(DecodeError::BadBool(other)),
        }
    }

    pub fn get_varint(&mut self) -> Result<u64, DecodeError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = self.get_u8()?;
            if shift >= 64 {
                return Err(DecodeError::VarintOverflow);
            }
            value |= u64::from(byte & 0x7F) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    pub fn get_u16(&mut self) -> Result<u16, DecodeError> {
        u16::try_from(self.get_varint()?).map_err(|_| DecodeError::Truncated)
    }

    pub fn get_u32(&mut self) -> Result<u32, DecodeError> {
        u32::try_from(self.get_varint()?).map_err(|_| DecodeError::Truncated)
    }

    pub fn get_i32(&mut self) -> Result<i32, DecodeError> {
        let zigzag = self.get_varint()?;
        let low = (zigzag >> 1) as u32;
        let negative = (zigzag & 1) as u32;
        Ok((low ^ negative.wrapping_neg()) as i32)
    }

    pub fn get_bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let len = usize::try_from(self.get_varint()?).map_err(|_| DecodeError::Truncated)?;
        if len > self.remaining() {
            return Err(DecodeError::Truncated);
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.buf[start..start + len])
    }

    pub fn get_str(&mut self) -> Result<&'a str, DecodeError> {
        std::str::from_utf8(self.get_bytes()?).map_err(|_| DecodeError::BadUtf8)
    }

    /// 确认没有多余字节。
    pub fn finish(self) -> Result<(), DecodeError> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes(self.remaining()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip_across_boundaries() {
        for value in [
            0u64,
            1,
            127,
            128,
            300,
            16_383,
            16_384,
            u64::from(u32::MAX),
            u64::MAX,
        ] {
            let mut w = Writer::new();
            w.put_varint(value);
            let buf = w.into_vec();
            let mut r = Reader::new(&buf);
            assert_eq!(r.get_varint(), Ok(value));
            assert!(r.is_empty());
        }
    }

    #[test]
    fn zigzag_handles_extremes() {
        for value in [0, 1, -1, 127, -128, i32::MAX, i32::MIN] {
            let mut w = Writer::new();
            w.put_i32(value);
            let buf = w.into_vec();
            let mut r = Reader::new(&buf);
            assert_eq!(r.get_i32(), Ok(value), "值 {value}");
        }
    }

    #[test]
    fn bytes_shorter_than_length_field_is_truncated() {
        // 声称 5 字节，实际只有 2 字节
        let buf = [5u8, 0xAA, 0xBB];
        let mut r = Reader::new(&buf);
        assert_eq!(r.get_bytes(), Err(DecodeError::Truncated));
    }

    #[test]
    fn bad_bool_is_rejected() {
        let buf = [2u8];
        let mut r = Reader::new(&buf);
        assert_eq!(r.get_bool(), Err(DecodeError::BadBool(2)));
    }

    #[test]
    fn trailing_bytes_are_reported() {
        let buf = [1u8, 0, 0];
        let r = Reader::new(&buf);
        assert_eq!(r.finish(), Err(DecodeError::TrailingBytes(3)));
    }
}
