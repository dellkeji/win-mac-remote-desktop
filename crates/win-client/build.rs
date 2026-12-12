//! 把图标写进 exe 的 PE 资源（Explorer / 任务栏显示用）。
//!
//! 不依赖注册表：直接扫描 Windows SDK 目录找 `rc.exe`，把 .rc 编译成 .res
//! 交给链接器。找不到 rc.exe 时只告警，不影响功能。

use std::path::PathBuf;
use std::process::Command;

fn find_rc() -> Option<PathBuf> {
    let mut roots = vec![
        PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"),
        PathBuf::from(r"C:\Program Files\Windows Kits\10\bin"),
    ];
    if let Some(sdk) = std::env::var_os("WindowsSdkDir") {
        roots.insert(0, PathBuf::from(sdk).join("bin"));
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(versions) = std::fs::read_dir(&root) else {
            continue;
        };
        for version in versions.flatten() {
            let candidate = version.path().join("x64").join("rc.exe");
            if candidate.is_file() {
                found.push(candidate);
            }
        }
    }
    // 目录名是 10.0.22621.0 这类版本号，按名字取最大的。
    found.sort();
    found.pop()
}

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=win-resource.rc");

    let Some(rc) = find_rc() else {
        println!("cargo:warning=找不到 rc.exe，跳过图标资源");
        return;
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("app.res");
    let status = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&out)
        .arg("win-resource.rc")
        .status();
    match status {
        Ok(status) if status.success() && out.is_file() => {
            println!("cargo:rustc-link-arg={}", out.display());
        }
        other => println!(
            "cargo:warning=图标资源编译失败：{other:?}（rc={}）",
            rc.display()
        ),
    }
}
