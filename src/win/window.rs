//! 主窗口的显示 / 隐藏 / 定位，以及「粘贴到上一个窗口」。
//!
//! 为什么不用 `egui::ViewportCommand::Visible`：
//! 窗口一旦被隐藏，winit 就不再派发重绘事件，`App::update` 根本不会被调用，
//! 于是写在 `update` 里的「响应热键」逻辑全部失效——按 Alt+V 也没有任何反应。
//! `ctx.request_repaint()` 同样救不回来，隐藏窗口不产生 `WM_PAINT`。
//!
//! 所以显隐、定位、按键注入全部由 Win32 直接控制。

use std::mem::zeroed;
use std::ptr;
use std::sync::atomic::{AtomicI64, AtomicPtr, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MapVirtualKeyW, SendInput, SetFocus, VK_CONTROL, VK_V, mouse_event,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumChildWindows, FindWindowW, GUITHREADINFO, GWL_EXSTYLE, GetClassNameW,
    GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetParent, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, HWND_TOP, IsChild, IsIconic,
    IsWindowVisible, PostMessageW, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetCursorPos, SetForegroundWindow, SetWindowPos, ShowWindow, WM_PAINT, WM_SETFOCUS,
    WS_EX_LAYERED,
};

/// eframe 主窗口的标题，`main.rs` 里 `with_title` 设的就是它。
/// listener 用的隐藏窗口标题是 `RPasteClipboardListener`，不会撞。
const MAIN_TITLE: &str = "R-Paste";

/// 等目标线程交出输入焦点的上限（只在拿不到「原来那个控件」时用）。
const FOCUS_TIMEOUT: Duration = Duration::from_millis(1200);

/// 焦点出现后再等一小会儿：它先落到顶层窗口，再交给输入框子窗口。
const FOCUS_SETTLE: Duration = Duration::from_millis(80);

/// 目标窗口**自己**就是按键接收者时，额外的落定时间。
///
/// 这类程序（Chromium / Electron：Chrome、VS Code、飞书、WorkBuddy…）的
/// 输入框不是原生子窗口，页面焦点要靠渲染子窗口收到 `WM_SETFOCUS` 才恢复，
/// 比原生控件慢半拍。主动塞过焦点之后仍留一点余量给渲染器。
const FOCUS_SETTLE_SELF: Duration = Duration::from_millis(120);

/// 给了「原来那个控件」时，先等它自己回来这么久；等不到就自己塞回去。
///
/// 正常程序 10~20ms 就把焦点还回原控件，60ms 已经给了三次轮询余量；再长就是
/// 白等——实测钉钉根本不会还（等 1.5s 也不还），多等只会让双击显得更钝。
const FOCUS_SELF_RETURN: Duration = Duration::from_millis(60);

/// 唤出前的前台窗口。双击粘贴时要还给它。
static PREV_FOREGROUND: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(ptr::null_mut());

/// 唤出前的光标位置，打包成 `(x << 32) | y`，0 表示没记到。
///
/// 面板就出现在光标处，所以这个坐标同时是「用户最后一次点的地方」——绝大多数
/// 情况下就是他要粘贴进去的那个输入框。跨线程设焦点做不到时（`AttachThreadInput`
/// 失败），点一下这里是最可靠的让目标程序自己恢复插入符的办法。
static PREV_CURSOR: AtomicI64 = AtomicI64::new(0);

fn pack_point(p: POINT) -> i64 {
    ((p.x as u32 as i64) << 32) | (p.y as u32 as i64)
}

fn unpack_point(v: i64) -> POINT {
    POINT {
        x: (v >> 32) as u32 as i32,
        y: (v as u32) as i32,
    }
}

/// 唤出前那个窗口里的**控件级**焦点（输入框那一类的子窗口）。
///
/// 只记顶层窗口不够。Qt 程序（钉钉）从失活恢复时只把焦点还给顶层窗口，
/// 输入框子窗口的焦点不会自动回来——而 `GetGUIThreadInfo` 的 `hwndFocus`
/// 从此就停在顶层窗口上，看着「有焦点」。此时注入的 Ctrl+V 落在没有输入
/// 控件的窗口上被直接丢弃，表现就是「手动按能粘、自动粘贴一点反应都没有」。
///
/// 实测：不等它自己回来（1.5s 也不回来），必须主动 `SetFocus` 到记下的
/// 那个子窗口，粘上才成立。
static PREV_FOCUS: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(ptr::null_mut());

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 找主窗口。每次现查而不是缓存句柄——窗口重建后句柄会变。
pub fn main_window() -> Option<HWND> {
    let title = wide(MAIN_TITLE);
    let hwnd = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if hwnd.is_null() { None } else { Some(hwnd) }
}

/// 在光标位置弹出窗口。
///
/// 定位策略：默认出现在光标**右下方**（不遮挡用户正在看的内容），
/// 贴边时翻到左侧或上方，最后统一夹到当前显示器的工作区里
/// （`rcWork` 已经排除了任务栏）。
pub fn show_at_cursor() {
    show_at_cursor_inner(true);
}

/// 从托盘「设置」唤出：位置同样跟光标，但**不改粘贴目标**。
///
/// 从托盘唤出时前台窗口是任务栏/通知区，把它记成「粘贴目标」的话，
/// 之后双击任何一条历史都会试图往任务栏里 `Ctrl+V`。
pub fn show_at_cursor_keep_target() {
    show_at_cursor_inner(false);
}

fn show_at_cursor_inner(remember_target: bool) {
    let Some(hwnd) = main_window() else { return };

    // 每一次唤出都是一次新的意愿：上一次翻到第几页、搜了什么，不带过来。
    // 放在这里而不是 UI 的焦点回调里，是因为粘贴那条路径下窗口是 worker 直接
    // `SW_HIDE` 的，UI 压根看不到「失焦」那一帧。
    crate::ui::request_reset();

    unsafe {
        // 记住现在谁在前台，粘贴时用得上。必须在抢焦点之前取。
        let prev = GetForegroundWindow();
        if remember_target && !prev.is_null() && prev != hwnd {
            PREV_FOREGROUND.store(prev, Ordering::Relaxed);
            // 连控件级焦点一起记下来：面板一露头，对方的控件焦点就被清掉了，
            // 而且不会自己回来。
            let focus = focused_window(prev);
            crate::log_info!(
                "唤出前焦点 {} · 控件 {}",
                describe(prev),
                if focus.is_null() {
                    "(无)".to_owned()
                } else {
                    describe(focus)
                }
            );
            PREV_FOCUS.store(focus, Ordering::Relaxed);
        }

        let mut pt = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut pt) == 0 {
            // 拿不到光标就退回原来的行为，至少能显示出来
            ShowWindow(hwnd, SW_SHOW);
            take_foreground(hwnd);
            return;
        }
        // 记下来：跨线程设焦点失败时，要靠点这里把插入符找回来。
        PREV_CURSOR.store(pack_point(pt), Ordering::Relaxed);

        let mut rect: RECT = zeroed();
        GetWindowRect(hwnd, &mut rect);
        let win_w = rect.right - rect.left;
        let win_h = rect.bottom - rect.top;

        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let work = if GetMonitorInfoW(mon, &mut mi) != 0 {
            mi.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        };

        const GAP: i32 = 14;
        let mut x = pt.x + GAP;
        let mut y = pt.y + GAP;

        // 尺寸记忆会让窗口比眼前这块屏幕还大（换过显示器、拔了外接屏都常见），
        // 那种窗口一旦弹出来，右边和下边就永远在人手够不到的地方——还因为
        // 记着尺寸，下次打开照旧。所以在工作区放不下时先收缩，再定位。
        //
        // 收缩只改长边：等比缩放会把用户特意调成的窄高形状压扁。
        let max_w = (work.right - work.left).max(320);
        let max_h = (work.bottom - work.top).max(320);
        let mut new_w = win_w;
        let mut new_h = win_h;
        if new_w > max_w {
            new_w = max_w;
        }
        if new_h > max_h {
            new_h = max_h;
        }
        let resized = new_w != win_w || new_h != win_h;
        let (win_w, win_h) = (new_w, new_h);

        // 右边放不下就翻到光标左侧
        if x + win_w > work.right {
            x = pt.x - win_w - GAP;
        }
        // 下边放不下就翻到光标上方
        if y + win_h > work.bottom {
            y = pt.y - win_h - GAP;
        }

        // 兜底夹到工作区内，避免负坐标或完全出屏
        x = x.clamp(work.left, (work.right - win_w).max(work.left));
        y = y.clamp(work.top, (work.bottom - win_h).max(work.top));

        let flags = if resized {
            SWP_SHOWWINDOW
        } else {
            SWP_NOSIZE | SWP_SHOWWINDOW
        };
        SetWindowPos(hwnd, HWND_TOP, x, y, win_w, win_h, flags);
        take_foreground(hwnd);
    }
}

pub fn show_main_window() {
    let Some(hwnd) = main_window() else { return };
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
    }
    take_foreground(hwnd);
}

pub fn hide_main_window() {
    let Some(hwnd) = main_window() else { return };
    unsafe {
        ShowWindow(hwnd, SW_HIDE);
    }
}

/// 主窗口当前是否可见。
///
/// `SW_HIDE` 只是让窗口不显示，**winit 并不会因此停掉事件循环**：
/// 它仍会一帧帧调用 `App::update`，egui 照样重建整个历史列表，
/// 结果就是窗口藏在托盘里却把一个逻辑核跑满。`update()` 靠这个判断跳过整帧。
pub fn is_main_window_visible() -> bool {
    main_window()
        .map(|hwnd| unsafe { IsWindowVisible(hwnd) != 0 })
        .unwrap_or(false)
}

/// 给隐藏窗口手动补发一个 `WM_PAINT`。
///
/// `SW_HIDE` 之后 Windows 不再产生 `WM_PAINT`，winit 的 `Window::request_redraw()`
/// 对隐藏窗口同样无效，于是 eframe 把 `ControlFlow` 设成 `Poll` 后再也等不到
/// `RedrawRequested` 来改回 `Wait`，主线程就永久空转。补一帧让
/// `run_ui_and_paint` 正常返回 `EventResult::Wait`，循环就能重新睡下去。
pub fn poke_repaint() {
    let Some(hwnd) = main_window() else { return };
    unsafe {
        let _ = PostMessageW(hwnd, WM_PAINT, 0, 0);
    }
}

/// 给主窗口套上系统材质：Win11 的圆角 + 亚克力背景。
///
/// 为什么交给 DWM 而不是在 egui 里画：真正的毛玻璃要模糊「窗口背后的像素」，
/// 而 egui 是即时模式、没有层合成树，拿不到下层内容。系统材质由桌面窗口
/// 管理器合成，效果更准（跟随壁纸、跟随明暗主题），开销也更低。
///
/// 失败不影响功能：Win10 及更早版本不认识这些属性，调用返回错误码，
/// 窗口退回 egui 自己画的半透明底色，只是少了那层材质。
pub fn apply_backdrop(dark: bool) {
    use windows_sys::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
    use windows_sys::Win32::UI::Controls::MARGINS;

    let Some(hwnd) = main_window() else { return };

    // 直接用数值而不是 `windows_sys` 里的常量名：这两个属性是 Win11 才加的，
    // 老版本 bindings 里没有，写死数字反而不会因为依赖升级而编译失败。
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    const DWMWCP_ROUND: u32 = 2;
    /// 亚克力（`DWMSBT_TRANSIENTWINDOW`）。这里**不用** Mica：
    /// Mica 是给常驻主窗口的，采样壁纸后基本静止；剪贴板面板是随时弹出的
    /// 临时浮层，需要的是「看得出背后有东西在动」的通透感，那是亚克力的特征。
    const DWMSBT_TRANSIENTWINDOW: u32 = 3;

    unsafe {
        // 诊断：分层窗口（`WS_EX_LAYERED`）会让 DWM 拒绝合成背景材质——
        // 那种窗口的透明由应用自己负责，系统不再模糊它背后的内容。
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        crate::log_info!(
            "窗口扩展样式 {ex:#x}，LAYERED={}",
            (ex & WS_EX_LAYERED) != 0
        );

        // 窗口圆角。客户区是我们自己画的，圆角由 DWM 裁外框。
        let mut corner = DWMWCP_ROUND;
        let hr = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &mut corner as *mut u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if hr < 0 {
            crate::log_info!("圆角属性不可用（{hr:#x}），可能是 Win10");
        }

        let mut backdrop = DWMSBT_TRANSIENTWINDOW;
        let hr = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &mut backdrop as *mut u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if hr < 0 {
            crate::log_info!("系统材质不可用（{hr:#x}），退回纯色背景");
        }

        // 标题栏也归入主题：颜色和面板同色、文字用正文色。
        //
        // 不做这一步，浅色内容配白色标题栏还能看，但深色内容上面顶着一条
        // 白标题栏，整窗像被截成两半。`USE_IMMERSIVE_DARK_MODE` 管按钮/边框的
        // 明暗，`CAPTION_COLOR` / `TEXT_COLOR` 管脸面——三项都给，三者才一致。
        // COLORREF 的字节序是 0x00BBGGRR，不是 RGB。
        const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
        const DWMWA_CAPTION_COLOR: u32 = 35;
        const DWMWA_TEXT_COLOR: u32 = 36;
        let colorref =
            |r: u8, g: u8, b: u8| -> u32 { (b as u32) << 16 | (g as u32) << 8 | r as u32 };
        let mut mode: u32 = u32::from(dark);
        let mut caption = if dark {
            colorref(26, 26, 30)
        } else {
            colorref(243, 244, 247) // 与 theme::panel_fill 浅色同色
        };
        let mut caption_text = if dark {
            colorref(0xE6, 0xE8, 0xEC)
        } else {
            colorref(0x1D, 0x1F, 0x24)
        };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &mut mode as *mut u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            &mut caption as *mut u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TEXT_COLOR,
            &mut caption_text as *mut u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );

        // 关键一步：让 DWM 把整个客户区纳入「框架扩展」范围。
        //
        // 不做这一步，材质只画在系统框架那几像素上，客户区仍然归应用所有，
        // 于是透明帧缓冲直接把**后面窗口的原始像素**透上来——文字清晰、没有
        // 模糊，比不透明还难看。全 -1 是约定写法，表示扩展到整个客户区。
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let hr = DwmExtendFrameIntoClientArea(hwnd, &margins);
        if hr < 0 {
            crate::log_info!("客户区扩帧失败（{hr:#x}），材质无法铺满");
        }
    }
}

/// 切换可见性，按窗口的**真实**状态判断，不依赖任何自己维护的标志位。
pub fn toggle_main_window() {
    let Some(hwnd) = main_window() else { return };
    let visible = unsafe { IsWindowVisible(hwnd) } != 0;
    if visible {
        hide_main_window();
    } else {
        show_at_cursor();
    }
}

/// 唤出前的前台窗口，就是粘贴的目标。
pub fn previous_foreground() -> Option<HWND> {
    let h = PREV_FOREGROUND.load(Ordering::Relaxed);
    if h.is_null() { None } else { Some(h) }
}

/// 把前台交给 `hwnd`，确认真的切过去了才返回 true。
///
/// 直接 `SetForegroundWindow` 在很多情况下会被系统拒绝（只有前台进程才有资格），
/// 所以这里用 `AttachThreadInput` 把自己的输入队列临时挂到当前前台线程上——
/// 挂上之后系统就认为我们是「同一个输入上下文」，切换才会被接受。
/// 用完必须解绑，否则两个线程的键盘状态会一直互相影响。
fn focus_window(hwnd: HWND) -> bool {
    unsafe {
        if GetForegroundWindow() == hwnd {
            return true;
        }

        let fg = GetForegroundWindow();
        let fg_thread = if fg.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, ptr::null_mut())
        };
        let my_thread = GetCurrentThreadId();

        let attached = fg_thread != 0
            && fg_thread != my_thread
            && AttachThreadInput(my_thread, fg_thread, 1) != 0;

        SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);

        if attached {
            AttachThreadInput(my_thread, fg_thread, 0);
        }

        for _ in 0..10 {
            if GetForegroundWindow() == hwnd {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        false
    }
}

/// 唤出窗口后把前台拿过来；拿不到只留一行日志。
///
/// **不能只调 `SetForegroundWindow`**：本进程不是前台进程时它会被静默拒绝，
/// 窗口照样弹出来，但停在**未激活**状态——一是亚克力材质走未激活配色，
/// 整窗发灰；二是第一下点击会被系统拿去激活窗口，眼前设置里的按钮点不动。
/// 用户看到的就是「怎么灰了，不让设置」。
fn take_foreground(hwnd: HWND) {
    if !focus_window(hwnd) {
        crate::log_warn!("唤出后未能取得前台焦点，窗口会以未激活样式显示（首击被吞）");
    }
}

/// 把内容粘到唤出前的那个窗口。
///
/// **顺序是关键**：必须先 `SetForegroundWindow` 还焦点，再隐藏自己的窗口。
/// 反过来做的话，窗口一隐藏，我们的进程立刻失去前台权限，
/// 之后再调 `SetForegroundWindow` 会被系统直接拒绝（`GetForegroundWindow`
/// 会停在一个既不是目标也不是自己的窗口上），按键就发丢了。
///
/// 返回 false 表示焦点没抢到或按键注入失败。最常见的原因是目标窗口跑在
/// 管理员权限下，跨完整性级别的 `SendInput` 会被 UIPI 静默拦掉。
pub fn paste_to_previous() -> bool {
    let Some(target) = previous_foreground() else {
        return false;
    };
    let started = std::time::Instant::now();

    // 先把焦点还回去。此时我们的进程还握着前台权限，才切得动。
    let _ = focus_window(target);

    // 不管焦点成没成，自己的窗口都得收起来
    hide_main_window();

    // 等前台真的落回目标：hide 之后系统是把前台还给「上一个窗口」，不一定
    // 就是我们记的那个，这里以实际状态为准，不靠 sleep 猜。
    let switched = wait_foreground(target, Duration::from_millis(300));
    if !switched {
        let _ = focus_window(target);
    }

    // 拿到前台 ≠ 能接收按键。真正决定按键会不会被丢弃的是**窗口线程有没有
    // 焦点窗口**：程序失活时会把焦点清掉，重新激活后什么时候还回来、还给
    // 哪个窗口，完全由它自己决定。
    //
    // 记事本、Chrome 这类通常 10~20ms 就把焦点还给原来那个控件；Qt 程序
    // （钉钉）只还给顶层窗口，输入框的焦点再也不回来——所以唤出时记下了
    // 控件级焦点（`PREV_FOCUS`），这里等不到就自己塞回去。
    let focus_started = std::time::Instant::now();
    let want = PREV_FOCUS.load(Ordering::Relaxed);
    // 「目标窗口自己就是按键接收者」：Chromium / Electron 系。它们的输入框
    // 不在原生窗口树里，`hwndFocus` 记到的就是顶层窗口本身。这类程序既享受
    // 不到子控件那次 `SetFocus`，又恢复得比原生控件慢，得单独走一条路。
    let self_focus = want == target;
    let has_want = !want.is_null() && want != target && unsafe { IsChild(target, want) } != 0;
    // Chromium / Electron 系（Chrome、VS Code、WorkBuddy、飞书…）有独立的渲染
    // 子窗口，页面里的聚焦元素（插入符）挂在它的 `WM_SETFOCUS` 上。这类程序
    // **不能靠等**：`hwndFocus` 早早就是它自己或渲染子窗口了，可插入符还没
    // 恢复，等到了也是白等。必须主动塞一次，让它收到那条消息。
    let render = render_child(target);
    let mut clicked = false;
    let focused = if let Some(render) = render {
        if force_render_focus(target, render) {
            true
        } else {
            // 线程附加不上，SetFocus 这条路彻底不通，改用点击。
            clicked = click_previous_spot(target);
            clicked
        }
    } else if has_want {
        wait_focus_hwnd(target, want, FOCUS_SELF_RETURN) || restore_focus(target, want)
    } else if self_focus {
        wait_input_focus(target, FOCUS_SELF_RETURN) || restore_focus(target, target)
    } else {
        wait_input_focus(target, FOCUS_TIMEOUT)
    };
    let focus_ms = focus_started.elapsed().as_millis();

    // 焦点先给顶层窗口、再给输入框子窗口，多留一点让它落定。
    // 自己就是按键接收者的程序（Chromium 系）要多等：`hwndFocus` 早就回来了，
    // 但页面级插入符要等渲染器恢复，这时发键会被它当成「无焦点时的按键」丢掉。
    // 走了点击兜底时，焦点是点击刚刚建立起来的，不需要再为「渲染器恢复插入符」
    // 留窗口——多等只会给目标把它收回去的机会。
    std::thread::sleep(if clicked {
        Duration::from_millis(40)
    } else if render.is_some() || self_focus {
        FOCUS_SETTLE_SELF
    } else {
        FOCUS_SETTLE
    });

    // 这一段是给双击路径兜底的：面板在我们窗口上，双击的鼠标抬起之后面板
    // 已经消失，鼠标下面露出来的目标窗口会吃到一次点击——Chromium 收到点击
    // 会把 `hwndFocus` 挪回顶层窗口，页面里的输入框随之失焦。等 settle 结束
    // 再看一眼，被挪走就重新送一次焦点，送完立刻发键。
    if let Some(render) = render {
        if !clicked {
            let cur = focused_window(target);
            if cur != render {
                crate::log_info!(
                    "settle 期间焦点被挪到 {}，重新送往渲染子窗口",
                    describe(cur)
                );
                // 送完**不等**就发键：`WM_SETFOCUS` 和按键走同一条队列，渲染器会
                // 先处理前者；中间多留时间反而给对方把它抢回去的机会（现场就是
                // 这么丢的）。
                force_render_focus(target, render);
            }
        }
    }

    // 焦点不对就别乱发按键，否则会打到别的窗口上
    let now = unsafe { GetForegroundWindow() };
    if now != target {
        crate::log_warn!(
            "粘贴目标未能取回焦点：{}（当前前台 {}）",
            describe(target),
            describe(now)
        );
        return false;
    }
    if !focused {
        // 焦点没恢复也照发：有些程序本来就只在顶层窗口上处理按键，
        // 与其直接放弃，不如试一次，失败了用户还能手动 Ctrl+V。
        crate::log_warn!(
            "焦点未能恢复到 {}（{focus_ms}ms），仍照发按键",
            describe(target)
        );
    }

    let ok = send_ctrl_v();
    // 这条日志是排查「在某些程序里粘不上」的第一手材料：`ok=true` 说明按键
    // 确实投递出去了，那就是对方程序自己忽略了注入的按键，而不是我们没发。
    let path = if render.is_some() {
        "·渲染"
    } else if has_want {
        "·控件级"
    } else if self_focus {
        "·顶层"
    } else {
        ""
    };
    crate::log_info!(
        "粘贴 Ctrl+V → {}（{}ms，焦点 {focus_ms}ms{path}，发键时 hwndFocus={}，投递={ok}）",
        describe(target),
        started.elapsed().as_millis(),
        describe(focused_window(target))
    );
    ok
}

/// 找目标窗口的**渲染子窗口**（Chromium / Electron 系）。
///
/// 这类程序的输入控件不在原生窗口树里，整页内容画在一个子窗口上，
/// 类名固定是 `Chrome_RenderWidgetHostHWND`（Chromium 自己命名的，Electron
/// 应用如 VS Code、飞书、WorkBuddy 全都一样）。把焦点交给它，Blink 才会走
/// 一次 `SetFocused(true)`，恢复页面里的聚焦元素。
///
/// **只认直接子窗口**。Word、钉钉这类程序自己也内嵌了 WebView2（类名同样是
/// `Chrome_RenderWidgetHostHWND`，窗口标题 `Chrome Legacy Window`），但它埋在
/// 更深的层级里，真正接收文字的是原生编辑区（Word 是 `_WwG`）。早期版本递归
/// 找第一个命中就返回，结果在 Word 里把焦点塞进了网页组件——现场日志：
/// 唤出时记下的是 `[_WwG] Microsoft Word 文档`，发键时 `hwndFocus` 却成了
/// `[Chrome_RenderWidgetHostHWND] Chrome Legacy Window`，Ctrl+V 粘进了网页
/// 而不是文档。
///
/// 顶层窗口本身就是 Chromium 宿主（类名 `Chrome_WidgetWin_*`）时才允许往下钻：
/// 那时整棵窗口树都由它自己绘制，不存在「粘错地方」的可能，而某些 Electron
/// 版本会把渲染窗口多套一层。
fn render_child(target: HWND) -> Option<HWND> {
    if let Some(hit) = find_render_child(target, true) {
        return Some(hit);
    }
    if is_chromium_host(target) {
        return find_render_child(target, false);
    }
    None
}

/// `direct_only` 为真时只接受 `target` 的直接子窗口。
fn find_render_child(target: HWND, direct_only: bool) -> Option<HWND> {
    struct Ctx {
        target: HWND,
        direct_only: bool,
        found: Option<HWND>,
    }

    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> i32 {
        let ctx = unsafe { &mut *(lp as *mut Ctx) };
        if ctx.direct_only && unsafe { GetParent(hwnd) } != ctx.target {
            return 1;
        }
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if n > 0 && String::from_utf16_lossy(&buf[..n as usize]).contains("RenderWidgetHost") {
            ctx.found = Some(hwnd);
            return 0;
        }
        1
    }

    let mut ctx = Ctx {
        target,
        direct_only,
        found: None,
    };
    unsafe {
        EnumChildWindows(target, Some(collect), &mut ctx as *mut Ctx as LPARAM);
    }
    ctx.found
}

/// 顶层窗口是不是 Chromium 宿主（Chrome、Electron 应用都是这个类名）。
fn is_chromium_host(target: HWND) -> bool {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(target, buf.as_mut_ptr(), buf.len() as i32) };
    n > 0 && String::from_utf16_lossy(&buf[..n as usize]).starts_with("Chrome_WidgetWin_")
}

/// 等目标窗口所在线程拿到输入焦点（`hwndFocus` 非空）。
///
/// `GetForegroundWindow` 只说「这个窗口在最前」，不说「按键会进到它」。
/// 没有焦点窗口的线程收到键盘消息会直接丢弃。
fn wait_input_focus(target: HWND, timeout: Duration) -> bool {
    wait_focus_where(target, timeout, |f| !f.is_null())
}

/// 等目标线程的焦点窗口变成 `want` 这个具体控件。
fn wait_focus_hwnd(target: HWND, want: HWND, timeout: Duration) -> bool {
    wait_focus_where(target, timeout, |f| f == want)
}

/// 轮询目标窗口所在线程的焦点窗口，`done` 判定命中即返回。
fn wait_focus_where(target: HWND, timeout: Duration, done: impl Fn(HWND) -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if done(focused_window(target)) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 读某窗口所在线程当前的焦点窗口（控件级，`hwndFocus`）。
fn focused_window(target: HWND) -> HWND {
    let tid = unsafe { GetWindowThreadProcessId(target, ptr::null_mut()) };
    if tid == 0 {
        return ptr::null_mut();
    }
    let mut info: GUITHREADINFO = unsafe { zeroed() };
    info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
    if unsafe { GetGUIThreadInfo(tid, &mut info) } == 0 {
        return ptr::null_mut();
    }
    info.hwndFocus
}

/// 主动把控件级焦点塞回 `focus`。
///
/// `SetFocus` 只对**本线程**的窗口有效，所以得先挂到对方的输入队列上；
/// 完事立刻摘掉，免得把我们两个线程的输入状态粘在一起。
///
/// 这一步是给「自己不恢复焦点」的程序兜底的：对正常程序焦点早就回来了，
/// 根本走不到这里。
/// 把焦点送进渲染子窗口。返回**线程是否真的附加上了**。
///
/// 现场日志证明这条链会整条失效：`AttachThreadInput` 直接返回失败
/// （日志里 `attach=false`），此时 `SetFocus` 必然无效——不是"塞进去又被抢走"，
/// 是从来没进去。所以这里如实返回 `false`，由调用方改走点击兜底。
fn force_render_focus(target: HWND, render: HWND) -> bool {
    let tid = unsafe { GetWindowThreadProcessId(target, ptr::null_mut()) };
    if tid == 0 {
        return false;
    }
    unsafe {
        let my = GetCurrentThreadId();
        let attached = tid != my && AttachThreadInput(my, tid, 1) != 0;
        if attached {
            SetFocus(render);
            AttachThreadInput(my, tid, 0);
            return true;
        }
        // 附加不上也补一条 WM_SETFOCUS：走消息队列不需要附加，有时候能救。
        PostMessageW(render, WM_SETFOCUS, 0, 0);
        crate::log_info!("线程附加失败（tid={tid}，错误码 {}）", GetLastError());
        false
    }
}

/// 把光标移回唤出前的位置点一下，再移回原处。
///
/// 目标程序收到真实点击会自己走完「激活 → 聚焦点击处那个元素 → 恢复插入符」，
/// 全程在它自己的线程里，不依赖任何跨线程焦点操作。`AttachThreadInput` 失败时
/// 这是唯一可靠的办法（探针实测：点进输入框后注入字符能进，说明焦点确实到手）。
fn click_previous_spot(target: HWND) -> bool {
    let packed = PREV_CURSOR.load(Ordering::Relaxed);
    if packed == 0 {
        return false;
    }
    let spot = unpack_point(packed);

    // 只在落点属于目标窗口时才点。托盘唤出时光标在任务栏上，那一击绝不能发出去
    // ——点到别的程序是小事，点到任务栏会导致一堆意外。
    let mut rect: RECT = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if unsafe { GetWindowRect(target, &mut rect) } == 0 {
        return false;
    }
    if spot.x < rect.left || spot.x >= rect.right || spot.y < rect.top || spot.y >= rect.bottom {
        crate::log_warn!(
            "唤出前的光标 ({}, {}) 不在目标窗口内，跳过点击兜底",
            spot.x,
            spot.y
        );
        return false;
    }

    let mut saved = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut saved) } == 0 {
        return false;
    }
    crate::log_info!(
        "改用点击恢复焦点：({}, {})，窗口 ({}×{})，相对 {}% × {}%",
        spot.x,
        spot.y,
        rect.right - rect.left,
        rect.bottom - rect.top,
        (spot.x - rect.left) * 100 / (rect.right - rect.left).max(1),
        (spot.y - rect.top) * 100 / (rect.bottom - rect.top).max(1)
    );
    // 刚切回前台时，目标往往还没处理完激活，这一击只会被系统用来「激活窗口」，
    // 不会送进页面——等于白点。先让激活落定再点。
    std::thread::sleep(Duration::from_millis(150));
    unsafe {
        SetCursorPos(spot.x, spot.y);
        std::thread::sleep(Duration::from_millis(20));
        mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
        mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
    }
    // 点击到插入符挂好之间要走一层进程内 IPC，留一点时间。
    std::thread::sleep(Duration::from_millis(60));
    unsafe {
        SetCursorPos(saved.x, saved.y);
    }
    true
}

fn restore_focus(target: HWND, focus: HWND) -> bool {
    let tid = unsafe { GetWindowThreadProcessId(target, ptr::null_mut()) };
    if tid == 0 {
        return false;
    }
    unsafe {
        let my = GetCurrentThreadId();
        let attached = tid != my && AttachThreadInput(my, tid, 1) != 0;
        SetFocus(focus);
        if attached {
            AttachThreadInput(my, tid, 0);
        }
    }
    // SetFocus 是同步的，但对方的消息循环可能立刻又改了焦点，所以复查一次。
    for _ in 0..3 {
        if focused_window(target) == focus {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
        unsafe {
            let my = GetCurrentThreadId();
            let attached = tid != my && AttachThreadInput(my, tid, 1) != 0;
            SetFocus(focus);
            if attached {
                AttachThreadInput(my, tid, 0);
            }
        }
    }
    focused_window(target) == focus
}

/// 轮询等待前台变成 `target`。命中返回 true，超时返回 false。
fn wait_foreground(target: HWND, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if unsafe { GetForegroundWindow() } == target {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 给日志用的窗口描述：类名 + 标题。标题可能是空的（某些自绘窗口）。
fn describe(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return "(空)".into();
    }
    unsafe {
        let mut cls = [0u16; 128];
        let n = GetClassNameW(hwnd, cls.as_mut_ptr(), cls.len() as i32);
        let class = String::from_utf16_lossy(&cls[..n.max(0) as usize]);

        let mut title = [0u16; 256];
        let m = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        let mut text = String::from_utf16_lossy(&title[..m.max(0) as usize]);
        if text.chars().count() > 40 {
            text = text.chars().take(40).collect::<String>() + "…";
        }

        if text.is_empty() {
            format!("[{class}]")
        } else {
            format!("[{class}] {text}")
        }
    }
}

fn key(vk: u16, up: bool) -> INPUT {
    let mut input: INPUT = unsafe { zeroed() };
    input.r#type = INPUT_KEYBOARD;
    input.Anonymous.ki = KEYBDINPUT {
        wVk: vk,
        // 扫描码必须填。留 0 时部分程序（winit 系、Chromium 系、以及所有按
        // 扫描码重建按键的输入法/钩子）会把这个事件当成无来源的伪按键丢掉，
        // 表现就是「粘贴到了 A 窗口生效、到 B 窗口毫无反应」。
        wScan: unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16,
        dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
        time: 0,
        dwExtraInfo: 0,
    };
    input
}

fn send_ctrl_v() -> bool {
    // 顺序很重要：Ctrl↓ → V↓ → V↑ → Ctrl↑
    let inputs = [
        key(VK_CONTROL, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_CONTROL, true),
    ];

    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    sent == inputs.len() as u32
}
