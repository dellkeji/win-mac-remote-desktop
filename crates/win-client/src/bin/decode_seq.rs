//! 调试用：按顺序解码一组 Annex-B 帧，打印每帧的解码状态。

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

fn main() {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "frames".to_owned());
    let mut decoder = Decoder::new().expect("创建解码器失败");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("读目录失败")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().map(|ext| ext == "h264").unwrap_or(false))
        .collect();
    files.sort();

    let mut ok = 0;
    let mut err = 0;
    for path in &files {
        let data = std::fs::read(path).expect("读帧失败");
        match decoder.decode(&data) {
            Ok(Some(yuv)) => {
                ok += 1;
                println!("{} 解码成功 {:?}", path.display(), yuv.dimensions());
            }
            Ok(None) => println!("{} 无输出", path.display()),
            Err(error) => {
                err += 1;
                println!("{} 失败：{error}", path.display());
            }
        }
    }
    println!("合计成功 {ok}，失败 {err}");
}
