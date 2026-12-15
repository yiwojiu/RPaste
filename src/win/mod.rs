pub mod appinfo;
pub mod autostart;
pub mod clipboard;
/// Win+V 接管（低级键盘钩子）——暂时搁置，代码保留。见模块文档。
pub mod hook;
pub mod hotkey;
pub mod listener;
pub mod settings;
pub mod shell;
pub mod single;
pub mod tray;
pub mod window;

pub use window::{
    apply_backdrop, hide_main_window, is_main_window_visible, paste_to_previous, poke_repaint,
    show_at_cursor, show_at_cursor_keep_target, show_main_window, toggle_main_window,
};

/// 弹一个模态错误框。
///
/// 这个 exe 是 GUI 子系统，双击启动时没有控制台，stderr 写出去也没人看得到；
/// 启动阶段一出错用户就只看到「双击没反应」。所以失败路径必须有个可见出口。
pub fn fatal_box(msg: &str) {
    use std::ptr;

    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

    let text: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "R-Paste\0".encode_utf16().collect();
    unsafe {
        MessageBoxW(
            ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_ICONERROR | MB_OK,
        );
    }
}
