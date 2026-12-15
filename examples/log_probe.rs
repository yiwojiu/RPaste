//! 日志链路探针：定位「主程序一行日志都不写」的原因。
//!
//! 依次验证三件事，任何一步失败都会在 stderr 与 `%TEMP%\log_probe.txt` 留痕。

use std::io::Write;
use std::path::PathBuf;

fn note(msg: &str) {
    println!("{msg}");
    let p = std::env::temp_dir().join("log_probe.txt");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&p)
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// 用和 log.rs 完全一样的打开方式试一条路径。
fn try_open(label: &str, path: &PathBuf) {
    let mut res = format!("{label:<28} {}", path.display());
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        Ok(mut f) => match f.write_all(b"probe line\n") {
            Ok(()) => res.push_str("  -> 打开+写入 OK"),
            Err(e) => res.push_str(&format!("  -> 打开OK但写失败: {e}")),
        },
        Err(e) => res.push_str(&format!("  -> 打开失败: {e}")),
    }
    note(&res);
}

/// 换一种打开方式（只 write，不 append）对比。
fn try_open_write(label: &str, path: &PathBuf) {
    let mut res = format!("{label:<28} {}", path.display());
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
    {
        Ok(mut f) => match f.write_all(b"probe line\n") {
            Ok(()) => res.push_str("  -> 打开+写入 OK"),
            Err(e) => res.push_str(&format!("  -> 打开OK但写失败: {e}")),
        },
        Err(e) => res.push_str(&format!("  -> 打开失败: {e}")),
    }
    note(&res);
}

fn main() {
    let dir = rpaste::data_dir();
    note(&format!("data_dir = {}", dir.display()));
    match std::fs::create_dir_all(&dir) {
        Ok(()) => note("create_dir_all ok"),
        Err(e) => note(&format!("create_dir_all 失败: {e}")),
    }

    try_open("现有日志(append)", &dir.join("rpaste.log"));
    try_open("现有日志(write)", &dir.join("rpaste.log"));
    try_open("同目录新文件", &dir.join("probe-new.log"));
    try_open("TEMP 下", &std::env::temp_dir().join("probe-temp.log"));
    try_open(
        "E 盘项目下",
        &PathBuf::from("E:\\code\\RPaste\\probe-e.log"),
    );

    // 元数据：文件系统是否把它当成"只读"
    if let Ok(md) = std::fs::metadata(dir.join("rpaste.log")) {
        note(&format!(
            "rpaste.log 只读={} 大小={}",
            md.permissions().readonly(),
            md.len()
        ));
    }
}
