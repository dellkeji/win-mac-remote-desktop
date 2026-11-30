//! 调试用：把 Annex-B 文件喂给 openh264，尝试几种喂法，看哪种能解出画面。

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            starts.push(index);
            index += 3;
        } else if index + 4 < data.len()
            && data[index] == 0
            && data[index + 1] == 0
            && data[index + 2] == 0
            && data[index + 3] == 1
        {
            starts.push(index);
            index += 4;
        } else {
            index += 1;
        }
    }
    let mut nals = Vec::new();
    for (position, start) in starts.iter().enumerate() {
        let end = starts.get(position + 1).copied().unwrap_or(data.len());
        nals.push(&data[*start..end]);
    }
    nals
}

fn nal_type(nal: &[u8]) -> u8 {
    nal.iter().find(|b| **b != 0).copied().unwrap_or(0) & 0x1F
}

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("用法：decode_file <annexb 文件>");
    let data = std::fs::read(&path).expect("读文件失败");
    let nals = split_nals(&data);
    println!("文件 {} 字节，{} 个 NAL", data.len(), nals.len());
    for nal in &nals {
        println!("  NAL 类型 {} 长度 {}", nal_type(nal), nal.len());
    }

    // 方式一：整段一次喂
    let mut decoder = Decoder::new().expect("创建解码器失败");
    match decoder.decode(&data) {
        Ok(Some(yuv)) => println!("整段解码成功：{:?}", yuv.dimensions()),
        Ok(None) => println!("整段解码：无输出"),
        Err(error) => println!("整段解码失败：{error}"),
    }

    // 方式二：逐个 NAL 分别喂
    let mut decoder = Decoder::new().expect("创建解码器失败");
    for (index, nal) in nals.iter().enumerate() {
        match decoder.decode(nal) {
            Ok(Some(yuv)) => println!("第 {index} 个 NAL 解出画面：{:?}", yuv.dimensions()),
            Ok(None) => println!("第 {index} 个 NAL 无输出"),
            Err(error) => println!("第 {index} 个 NAL 失败：{error}"),
        }
    }
}
