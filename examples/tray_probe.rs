//! 托盘图标验证工具。
//!
//! 做两件事：
//! 1. 启动指定的 rpaste.exe（子进程，不随本进程退出被回收）
//! 2. 向它的监听窗口投递 `TaskbarCreated`，验证图标会重新注册
//!
//! 资源管理器重启时系统广播的就是这条消息，所以这个投递等价于一次
//! 「资源管理器重启」，但不会真的打断桌面。
//!
//! 用法：`tray_probe <rpaste.exe 路径> [等待秒数]`

use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, RegisterWindowMessageW,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let exe = args.next().unwrap_or_else(|| {
        eprintln!("用法: tray_probe <rpaste.exe 路径> [等待秒数]");
        std::process::exit(2);
    });
    let wait: u64 = args.next().and_then(|v| v.parse().ok()).unwrap_or(6);

    println!("启动 {exe}");
    match std::process::Command::new(&exe).spawn() {
        Ok(child) => println!("已启动 PID={}", child.id()),
        Err(e) => {
            eprintln!("启动失败: {e}");
            std::process::exit(1);
        }
    }
    std::thread::sleep(std::time::Duration::from_secs(wait));

    let cls = wide("RPasteClipboardListener");
    let hwnd = unsafe { FindWindowW(cls.as_ptr(), std::ptr::null()) };
    if hwnd.is_null() {
        eprintln!("找不到监听窗口（类名 RPasteClipboardListener），程序没起来？");
        std::process::exit(1);
    }

    let name = wide("TaskbarCreated");
    let id = unsafe { RegisterWindowMessageW(name.as_ptr()) };
    println!("监听窗口 = {hwnd:?}，TaskbarCreated 消息 id = {id}");
    if id == 0 {
        eprintln!("RegisterWindowMessageW 失败");
        std::process::exit(1);
    }

    let ok = unsafe { PostMessageW(hwnd, id, 0, 0) };
    println!("投递 TaskbarCreated 结果 = {ok}（1 表示已进队列）");
    std::thread::sleep(std::time::Duration::from_millis(800));
}
