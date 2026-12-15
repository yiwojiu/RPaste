//! 对指定窗口做一次「注入粘贴」，然后截屏 —— 用来判断某个程序为什么不响应
//! 自动粘贴：到底是注入的按键没被接受，还是焦点 / 时序的问题。
//!
//! 用法：`paste_probe <类名子串> [v|vslow|chars] [输出.png]`
//!
//! - `v`      与生产实现一致：一次 SendInput 发完 Ctrl↓ V↓ V↑ Ctrl↑
//! - `vslow`  同一组按键分四批发，中间隔 30ms
//! - `chars`  不走 Ctrl+V，直接注入两个字符（验证「按键能不能进输入框」）

use std::mem::zeroed;
use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MapVirtualKeyW, SendInput, SetFocus, VK_A,
    VK_CONTROL, VK_DELETE, VK_MENU, VK_SHIFT, VK_V, mouse_event,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumChildWindows, EnumWindows, FindWindowW, GUITHREADINFO, GetClassNameW,
    GetForegroundWindow, GetGUIThreadInfo, GetParent, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW, SW_HIDE, SW_RESTORE,
    SW_SHOW, SetCursorPos, SetForegroundWindow, ShowWindow, WA_ACTIVE, WM_ACTIVATE, WM_KEYDOWN,
    WM_KEYUP, WM_PASTE, WM_SETFOCUS,
};

const MARK: &str = "RPTEST-1762";

struct Find {
    needle: String,
    found: HWND,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let needle = args
        .next()
        .expect("用法: paste_probe <类名子串> [v|vslow|chars] [out.png]");
    let mode = args.next().unwrap_or_else(|| "v".into());
    let out = args.next().unwrap_or_else(|| "paste_probe.png".into());

    let mut find = Find {
        needle,
        found: ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(cb), &mut find as *mut Find as LPARAM);
    }
    let hwnd = find.found;
    if hwnd.is_null() {
        println!("没找到类名包含「{}」的可见窗口", find.needle);
        return;
    }

    unsafe {
        let fg = GetForegroundWindow();
        let fg_thread = if fg.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, ptr::null_mut())
        };
        let my = GetCurrentThreadId();
        let attached =
            fg_thread != 0 && fg_thread != my && AttachThreadInput(my, fg_thread, 1) != 0;
        SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        if attached {
            AttachThreadInput(my, fg_thread, 0);
        }
        std::thread::sleep(std::time::Duration::from_millis(350));

        println!(
            "目标 {hwnd:?} {}，前台 {} -> {}",
            describe(hwnd),
            describe(GetForegroundWindow()),
            describe(hwnd)
        );
    }

    rpaste::win::clipboard::write_text(&format!("{MARK}-{}", mode));
    std::thread::sleep(std::time::Duration::from_millis(200));

    match mode.as_str() {
        "chars" => type_chars("AB"),
        "vslow" => paste_slow(),
        // 绕过输入队列，直接把按键消息投给窗口
        "post" => post_keys(hwnd),
        // 直接投 WM_PASTE（Qt 会在 windowEvent 里把它转成粘贴）
        "paste" => post_paste(hwnd),
        // 先把 Ctrl 按住再发完整的 Ctrl+V，排除「同批次事件被合并」
        "hold" => paste_hold(),
        // 注入 Shift+V：大写得手就是修饰键生效，小写 v 就是修饰键被无视
        "shiftv" => shift_v(),
        // 一次跑完几种注入方式，每种换一段不同的剪贴板内容：最后看输入框里
        // 出现哪一段，就知道哪种方式在这个程序里有效。
        "matrix" => matrix(hwnd),
        // 先真点一下窗口下部的输入区拿到焦点，再跑 matrix
        "clickmatrix" => {
            click_input(hwnd, 0.76);
            dump_focus("点击后", hwnd);
            matrix(hwnd);
        }
        // 只点一下输入区，把焦点交出去，别的都不做
        "click" => {
            click_input(hwnd, 0.76);
            dump_focus("点击后", hwnd);
        }
        // `click:0.72` —— 按窗口高度的比例点。各程序输入框的高度位置不一样，
        // Electron 应用底部还有「附件 / 模型 / 发送」那一行，76% 常常落在按钮上，
        // 正文区要往上一点。
        m if m.starts_with("click:") => {
            let frac = m[6..].parse::<f64>().unwrap_or(0.76);
            click_input(hwnd, frac);
            dump_focus("点击后", hwnd);
        }
        // 完整复现 R-Paste 的粘贴顺序：自己的窗口先占前台 → 让位给目标 →
        // 隐藏自己 → 等到前台确实回到目标 → 发键。用来验证「是不是这一步
        // 让目标程序丢了焦点」。
        "flow" => flow(hwnd),
        // 复现真实流程，但先记录控件级焦点，事后尝试把它恢复回去
        "flow2" => flow_restore(hwnd),
        // 打印目标的子窗口树。Electron / Chromium 把渲染面放在子窗口里，
        // 有没有可 SetFocus 的节点，直接决定能不能照抄钉钉那套。
        "tree" => tree(hwnd),
        // 直接在独立进程里试 AttachThreadInput，看这个环境下到底能不能附加。
        // 产品进程里 attach 一直返回 ACCESS_DENIED，需要分清是环境限制
        // 还是产品自身状态导致的。
        "attachtest" => attach_test(hwnd),
        // 复现真实链路，让位后等 `flowx:<ms>` 毫秒再发键。用来判定「是不是
        // Chromium 的页面焦点恢复得比 80ms 慢」。
        // 可选 `@<frac>` 指定点击输入区的高度比例（Electron 各程序差异很大，
        // 点偏了实验前提就不成立：页面焦点压根没进输入框）。
        m if m.starts_with("flowx:") => {
            let (ms, frac) = parse_flowx(&m[6..]);
            flow_with_wait(hwnd, std::time::Duration::from_millis(ms), frac);
        }
        // 让位后不靠等待，而是给目标补一次 WM_ACTIVATE + WM_SETFOCUS，
        // 看 Blink 会不会因此把页面焦点还回来。
        "refocus" => flow_refocus(hwnd),
        // 纯键盘：不碰鼠标，用「用户此刻的真实焦点」走一遍唤出 + 粘贴。
        // 用来区分「双击」和「当前焦点状态」哪个才是失败的原因。
        "kbd" => {
            println!("用当前焦点直接唤出（不点击）");
            dump_focus("唤出前", hwnd);
            hotkey(&[VK_CONTROL], 0xC0);
            std::thread::sleep(std::time::Duration::from_millis(1200));
            hotkey(&[VK_MENU], b'1' as u16);
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        // 让位后把焦点塞到 Chromium 的**渲染子窗口**（Chrome_RenderWidgetHostHWND），
        // 而不是顶层窗口。Blink 的焦点恢复挂在这个子窗口的 WM_SETFOCUS 上。
        "rwfocus" => flow_rw_focus(hwnd),
        // 复刻产品链路，但塞完焦点后不改键、只每 4ms 采样 `hwndFocus`，
        // 看目标程序多久把它改回去。用来判断"塞了却粘不上"是不是被覆盖。
        "focuswatch" => flow_focus_watch(hwnd),
        // 不调 SetFocus，直接向渲染子窗口 PostMessage(WM_SETFOCUS)。
        // 用来判定「SetFocus 跨线程失效时」还有没有第二条路可走。
        "postfocus" => flow_post_focus(hwnd, true),
        // 对照：完全同样的时序，但不投递任何焦点消息。
        "noopfocus" => flow_post_focus(hwnd, false),
        // 真实双击：点输入框 → 热键唤出 → 用鼠标双击面板里的列表条目。
        // 参数是相对面板窗口的比例 `dbclick:<xf>,<yf>`，默认 0.5,0.2。
        m if m.starts_with("dbclick") => {
            let (xf, yf) = m
                .split_once(':')
                .and_then(|(_, v)| {
                    let (a, b) = v.split_once(',')?;
                    Some((a.parse::<f64>().ok()?, b.parse::<f64>().ok()?))
                })
                .unwrap_or((0.5, 0.2));
            flow_dblclick(hwnd, xf, yf);
        }
        // 让位后强制目标线程走一次「失焦 → 获焦」：`SetFocus(NULL)` 会产生
        // WM_KILLFOCUS，再 `SetFocus(target)` 产生 WM_SETFOCUS。Chromium 正是
        // 靠这两条消息恢复页面焦点，比干等更可靠，也不依赖任何类名。
        "refocus2" => flow_killfocus(hwnd),
        // 走真实入口：写一条带唯一标记的剪贴板内容 → 点进输入框 → 清空 →
        // 全局热键唤出 → Alt+1 粘贴第一条。整条链路不掺任何探针补发，
        // 输入框里出现哪个标记就代表哪一次真的粘上了。
        "e2e" => {
            let mark = unique_mark();
            rpaste::win::clipboard::write_text(&mark);
            println!("本次标记 {mark}");
            std::thread::sleep(std::time::Duration::from_millis(400));
            click_input(hwnd, 0.88);
            hotkey(&[VK_CONTROL], 0xC0);
            std::thread::sleep(std::time::Duration::from_millis(1200));
            hotkey(&[VK_MENU], b'1' as u16);
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        // 二分：先让 R-Paste 走一遍真实粘贴，再由探针自己发一次同样的键。
        // 前者不生效、后者生效 → 问题在「谁发的键」，不在焦点和时序。
        // `e2e2` 等价 `split:0`；`split:<ms>` 控制探针在 R-Paste 之后多等多久。
        "e2e2" => e2e_split(hwnd, std::time::Duration::from_millis(900)),
        m if m.starts_with("split:") => {
            let ms = m[6..].parse::<u64>().unwrap_or(0);
            e2e_split(hwnd, std::time::Duration::from_millis(ms));
        }
        _ => paste_burst(),
    }

    std::thread::sleep(std::time::Duration::from_millis(450));
    shoot(hwnd, &out);
    println!("已保存 {out}");
}

unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> i32 {
    let find = unsafe { &mut *(lp as *mut Find) };
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return 1;
    }
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return 1;
    }
    let class = String::from_utf16_lossy(&buf[..n as usize]);
    // `类名|标题子串` 形式：Electron 程序（WorkBuddy、VS Code、Chrome）全是
    // `Chrome_WidgetWin_1`，只按类名找会命中别的窗口，必须再按标题收窄。
    let (class_needle, title_needle) = match find.needle.split_once('|') {
        Some((c, t)) => (c, Some(t)),
        None => (find.needle.as_str(), None),
    };
    if !class.contains(class_needle) {
        return 1;
    }
    if let Some(t) = title_needle {
        let mut tb = [0u16; 512];
        let m = unsafe { GetWindowTextW(hwnd, tb.as_mut_ptr(), tb.len() as i32) };
        let title = String::from_utf16_lossy(&tb[..m.max(0) as usize]);
        if !title.contains(t) {
            return 1;
        }
    }
    find.found = hwnd;
    0 // 找到就停
}

fn describe(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return "(空)".into();
    }
    unsafe {
        let mut buf = [0u16; 256];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        let mut tb = [0u16; 512];
        let m = GetWindowTextW(hwnd, tb.as_mut_ptr(), tb.len() as i32);
        let title = String::from_utf16_lossy(&tb[..m.max(0) as usize]);
        format!("[{class}] {title}")
    }
}

/// 与生产实现完全一致：一次性投递四个事件。
fn paste_burst() {
    let inputs = [
        key(VK_CONTROL, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_CONTROL, true),
    ];
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    println!("burst 投递 {n}/4");
}

/// 分四批，中间留 30ms —— 排除「同一时间戳的事件被对方合并或丢弃」。
fn paste_slow() {
    for (vk, up) in [
        (VK_CONTROL, false),
        (VK_V, false),
        (VK_V, true),
        (VK_CONTROL, true),
    ] {
        let one = [key(vk, up)];
        unsafe {
            SendInput(1, one.as_ptr(), std::mem::size_of::<INPUT>() as i32);
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    println!("slow 投递完成");
}

/// 先把 Ctrl 单独按住，停一会儿，再发完整的 Ctrl+V。
fn paste_hold() {
    let downs = [key(VK_CONTROL, false)];
    unsafe {
        SendInput(1, downs.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
    std::thread::sleep(std::time::Duration::from_millis(120));
    paste_burst();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let up = [key(VK_CONTROL, true)];
    unsafe {
        SendInput(1, up.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
    println!("hold 投递完成");
}

/// 直接 PostMessage 按键消息，完全不经过系统输入队列 / 低级钩子。
fn post_keys(hwnd: HWND) {
    let scan = |vk: u16| unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as i64;
    let down = |vk: u16| (1i64 | (scan(vk) << 16)) as isize;
    let up = |vk: u16| (1i64 | (scan(vk) << 16) | (1i64 << 30) | (1i64 << 31)) as isize;
    unsafe {
        PostMessageW(hwnd, WM_KEYDOWN, VK_CONTROL as usize, down(VK_CONTROL));
        PostMessageW(hwnd, WM_KEYDOWN, VK_V as usize, down(VK_V));
        PostMessageW(hwnd, WM_KEYUP, VK_V as usize, up(VK_V));
        PostMessageW(hwnd, WM_KEYUP, VK_CONTROL as usize, up(VK_CONTROL));
    }
    println!("post 投递完成");
}

/// 真点一下窗口下部（输入区所在位置），把键盘焦点交给对方的输入框。
/// 用相对坐标：输入框占窗口底部一大片，点 50% / 76% 处基本不会误碰到发送钮。
fn click_input(hwnd: HWND, frac: f64) {
    let mut rect: RECT = unsafe { zeroed() };
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return;
    }
    let w = (rect.right - rect.left) as f64;
    let h = (rect.bottom - rect.top) as f64;
    let x = rect.left + (w * 0.50) as i32;
    let y = rect.top + (h * frac) as i32;
    println!(
        "窗口 rect=({},{} {}x{})",
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top
    );
    unsafe {
        SetCursorPos(x, y);
        std::thread::sleep(std::time::Duration::from_millis(80));
        mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
        mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
    }
    println!("已点击 ({x},{y})");
    std::thread::sleep(std::time::Duration::from_millis(250));
}

/// 一次跑完几种注入方式：每种先换剪贴板内容，发完等一下，最后再注字符确认
fn matrix(hwnd: HWND) {
    let cases: [(&str, fn(HWND)); 4] = [
        ("M1burst", |_| paste_burst()),
        ("M2slow", |_| paste_slow()),
        ("M3hold", |_| paste_hold()),
        ("M4post", post_keys),
    ];
    for (tag, f) in cases {
        rpaste::win::clipboard::write_text(tag);
        std::thread::sleep(std::time::Duration::from_millis(250));
        f(hwnd);
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    // 收尾：确认按键通道还通着（这一步一定会留下 ZZ）
    type_chars("ZZ");
}

/// 直接投 WM_PASTE。
fn post_paste(hwnd: HWND) {
    unsafe {
        PostMessageW(hwnd, WM_PASTE, 0, 0);
    }
    println!("WM_PASTE 投递完成");
}

/// 注入 Shift+V，看修饰键有没有被对方认到。
fn shift_v() {
    let inputs = [
        key(VK_SHIFT, false),
        key(VK_V, false),
        key(VK_V, true),
        key(VK_SHIFT, true),
    ];
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    println!("shiftv 投递 {n}/4");
}

/// 发一个组合键（修饰键按顺序按下，最后按主键，再全部弹起）。
fn hotkey(mods: &[u16], vk: u16) {
    let mut inputs = Vec::with_capacity(mods.len() * 2 + 2);
    for m in mods {
        inputs.push(key(*m, false));
    }
    inputs.push(key(vk, false));
    inputs.push(key(vk, true));
    for m in mods.iter().rev() {
        inputs.push(key(*m, true));
    }
    let n = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    println!("hotkey 投递 {n}/{}", inputs.len());
}

fn type_chars(text: &str) {
    for unit in text.encode_utf16() {
        let pair = [unicode(unit, false), unicode(unit, true)];
        unsafe {
            SendInput(2, pair.as_ptr(), std::mem::size_of::<INPUT>() as i32);
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    println!("已注入字符 {text:?}");
}

/// 把前台切给 `hwnd`。本进程不是前台时 `SetForegroundWindow` 会被系统拒绝，
/// 需要先挂到当前前台线程的输入队列上。
fn focus_to(hwnd: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        let fg_thread = if fg.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, ptr::null_mut())
        };
        let my = GetCurrentThreadId();
        let attached =
            fg_thread != 0 && fg_thread != my && AttachThreadInput(my, fg_thread, 1) != 0;
        SetForegroundWindow(hwnd);
        BringWindowToTop(hwnd);
        if attached {
            AttachThreadInput(my, fg_thread, 0);
        }
    }
}

/// 打印目标窗口线程的焦点状态。`hwndFocus` 为空说明按键会落到无人接收的地方。
fn dump_focus(tag: &str, hwnd: HWND) {
    unsafe {
        let tid = GetWindowThreadProcessId(hwnd, ptr::null_mut());
        let mut info: GUITHREADINFO = zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(tid, &mut info) == 0 {
            println!("{tag} GetGUIThreadInfo 失败");
            return;
        }
        println!(
            "{tag} hwndFocus={:?} hwndActive={:?} hwndCaret={:?} caret=({},{}) flags=0x{:x}",
            info.hwndFocus,
            info.hwndActive,
            info.hwndCaret,
            info.rcCaret.left,
            info.rcCaret.top,
            info.flags
        );
    }
}

/// 复现 R-Paste 的粘贴流程，用来判断「自己抢过前台」是不是丢焦点的原因。
fn flow(target: HWND) {
    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口（标题应含 R-Paste）");
        return;
    }

    // 1. 模拟热键唤出：窗口可见并占住前台
    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(400));
    dump_focus("唤出后", target);

    // 2. 让位给目标，再隐藏自己 —— R-Paste 的真实顺序
    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };

    // 3. 等前台真的回到目标
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    dump_focus("让位后", target);

    // 4a. 先观察：不主动干预，看焦点会不会自己回来、要多久
    let t0 = std::time::Instant::now();
    loop {
        if !focus_hwnd(target).is_null() {
            break;
        }
        if t0.elapsed() > std::time::Duration::from_millis(2000) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    println!("焦点自行恢复耗时 {:?}（0 表示一直没回来）", t0.elapsed());
    dump_focus("等待后", target);

    // 4b. 焦点为空就主动按进去，再等缓冲，然后发键
    unsafe {
        let tid = GetWindowThreadProcessId(target, ptr::null_mut());
        let mut info: GUITHREADINFO = zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(tid, &mut info) != 0 && info.hwndFocus.is_null() {
            let my = GetCurrentThreadId();
            let att = AttachThreadInput(my, tid, 1) != 0;
            SetFocus(target);
            if att {
                AttachThreadInput(my, tid, 0);
            }
            println!("焦点为空，已 SetFocus");
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(180));
    dump_focus("发键前", target);
    paste_burst();
}

/// 复现真实流程，但先记录控件级焦点（输入框那个子窗口），事后再尝试恢复。
/// 用来回答：面板让位之后，对方还认不认「原来那个控件」。
fn flow_restore(target: HWND) {
    click_input(target, 0.76);
    let orig = focus_hwnd(target);
    dump_focus("唤出前", target);
    println!("唤出前控件焦点 {orig:?}");

    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }

    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(400));
    dump_focus("唤出后", target);

    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };
    std::thread::sleep(std::time::Duration::from_millis(120));
    dump_focus("让位后", target);

    // 1) 找对方线程要回来
    let t0 = std::time::Instant::now();
    loop {
        if focus_hwnd(target) == orig {
            break;
        }
        if t0.elapsed() > std::time::Duration::from_millis(1500) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    println!("等原控件焦点回来：{:?}", t0.elapsed());
    dump_focus("等待后", target);

    // 2) 等不到就自己塞：挂到对方输入队列后 SetFocus 那个子窗口
    if focus_hwnd(target) != orig && !orig.is_null() {
        unsafe {
            let tid = GetWindowThreadProcessId(target, ptr::null_mut());
            let my = GetCurrentThreadId();
            let att = AttachThreadInput(my, tid, 1) != 0;
            let prev = SetFocus(orig);
            if att {
                AttachThreadInput(my, tid, 0);
            }
            println!("SetFocus({orig:?}) 返回前一个焦点 {prev:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
        dump_focus("SetFocus 后", target);
    }

    paste_burst();
}

/// 打印目标窗口的全部后代窗口。
///
/// Chromium / Electron 的输入控件不在原生窗口树里，但渲染面
/// （`Chrome_RenderWidgetHostHWND`、`Intermediate D3D Window` 之类）在。
/// 有没有一个能 `SetFocus` 的节点，决定钉钉那套做法能不能搬过来。
fn tree(hwnd: HWND) {
    unsafe {
        println!("顶层 {:?} {}", hwnd, describe(hwnd));
        let mut all: Vec<HWND> = Vec::new();
        EnumChildWindows(hwnd, Some(collect_cb), &mut all as *mut Vec<HWND> as LPARAM);
        println!("后代 {} 个", all.len());
        for c in all {
            let mut rect: RECT = zeroed();
            GetWindowRect(c, &mut rect);
            println!(
                "  {:?} parent={:?} vis={} rect=({},{} {}x{}) {}",
                c,
                GetParent(c),
                IsWindowVisible(c),
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                describe(c)
            );
        }
    }
}

unsafe extern "system" fn collect_cb(hwnd: HWND, lp: LPARAM) -> i32 {
    let v = unsafe { &mut *(lp as *mut Vec<HWND>) };
    v.push(hwnd);
    1
}

/// 解析 `800@0.88` 形式的参数：等待毫秒 + 可选点击高度比例。
fn parse_flowx(s: &str) -> (u64, f64) {
    match s.split_once('@') {
        Some((ms, frac)) => (ms.parse().unwrap_or(80), frac.parse().unwrap_or(0.88)),
        None => (s.parse().unwrap_or(80), 0.88),
    }
}

/// 完整复现生产链路，但「让位」后的等待时长可控。
///
/// 开始前先真点一下输入区，制造「用户本来就在这个输入框里打字」的前提——
/// 这是唯一能保证 Chromium 有页面级 caret 的办法。
fn flow_with_wait(target: HWND, wait: std::time::Duration, frac: f64) {
    click_input(target, frac);
    dump_focus("唤出前", target);

    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }

    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(400));
    dump_focus("唤出后", target);

    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    std::thread::sleep(wait);
    println!("让位后等 {}ms", wait.as_millis());
    dump_focus("发键前", target);
    paste_burst();
}

/// 让位后主动补一次激活消息，看 Blink 认不认。
fn flow_refocus(target: HWND) {
    click_input(target, 0.72);
    dump_focus("唤出前", target);

    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }

    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(400));
    dump_focus("唤出后", target);

    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    unsafe {
        PostMessageW(target, WM_ACTIVATE, WA_ACTIVE as usize, 0);
        PostMessageW(target, WM_SETFOCUS, 0, 0);
    }
    std::thread::sleep(std::time::Duration::from_millis(150));
    dump_focus("补激活后", target);
    paste_burst();
}

/// 让 R-Paste 走一遍真实粘贴，紧接着探针自己再发一次同样的键。
///
/// 两段内容不同：输入框里出现哪个，就知道是哪一方发的键生效了。
fn e2e_split(target: HWND, extra: std::time::Duration) {
    click_input(target, 0.88);
    clear_input();
    dump_focus("唤出前", target);

    hotkey(&[VK_CONTROL], 0xC0);
    std::thread::sleep(std::time::Duration::from_millis(1200));
    hotkey(&[VK_MENU], b'1' as u16);
    std::thread::sleep(extra);
    dump_focus(&format!("R-Paste 发完+{}ms", extra.as_millis()), target);

    let mark = format!("PROBE-{}", extra.as_millis());
    rpaste::win::clipboard::write_text(&mark);
    std::thread::sleep(std::time::Duration::from_millis(30));
    paste_burst();
    println!("探针已发键 {mark}（目标窗口 {:?}）", unsafe {
        GetForegroundWindow()
    });
}

/// 清空目标窗口的输入框：Ctrl+A 全选、Delete 删除。
///
/// 每次实验都从空输入框开始，否则分不清「这次粘上了」和「上次的残留」。
fn clear_input() {
    let all = [
        key(VK_CONTROL, false),
        key(VK_A, false),
        key(VK_A, true),
        key(VK_CONTROL, true),
    ];
    unsafe {
        SendInput(4, all.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
    std::thread::sleep(std::time::Duration::from_millis(80));
    let del = [key(VK_DELETE, false), key(VK_DELETE, true)];
    unsafe {
        SendInput(2, del.as_ptr(), std::mem::size_of::<INPUT>() as i32);
    }
    std::thread::sleep(std::time::Duration::from_millis(150));
    println!("已清空输入框");
}

/// 每次实验用的唯一标记，避免和输入框里的残留混在一起。
fn unique_mark() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() % 1000000)
        .unwrap_or(0);
    format!("RPMARK{ms}")
}

/// 让位后强制一次「失焦 → 获焦」，再发键。
///
/// 目的不是「等更久」，而是给目标一个明确的信号：你重新拿到了键盘。Chromium
/// 的页面插入符是在 `WM_SETFOCUS` 的处理里恢复的——而它原本一直没失去过
/// 系统级焦点（`hwndFocus` 始终是它自己），所以那次恢复从来没被触发过。
fn flow_killfocus(target: HWND) {
    click_input(target, 0.88);
    dump_focus("唤出前", target);

    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }

    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(400));
    dump_focus("唤出后", target);

    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    unsafe {
        let tid = GetWindowThreadProcessId(target, ptr::null_mut());
        let my = GetCurrentThreadId();
        let att = AttachThreadInput(my, tid, 1) != 0;
        SetFocus(ptr::null_mut());
        std::thread::sleep(std::time::Duration::from_millis(30));
        SetFocus(target);
        if att {
            AttachThreadInput(my, tid, 0);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(80));
    dump_focus("重获焦点后", target);
    paste_burst();
}

/// 让位后把焦点塞进渲染子窗口，再发键。
/// 复刻产品链路（点输入框 → 抢前台 → 让位 → 塞焦点），塞完**不**发键，
/// 只每 4ms 采样 `hwndFocus`，打印每次变化。
///
/// 要回答的问题：`SetFocus(渲染子窗口)` 之后目标程序会不会立刻把焦点改回
/// 顶层窗口？如果会，"塞完就发键"这条路本身就不成立。
/// 绕过 `SetFocus`，直接向渲染子窗口投递 `WM_SETFOCUS`（0x0007）。
///
/// `SetFocus` 跨线程要靠 `AttachThreadInput`，现场反馈这条链在某些环境里
/// 直接失效（塞三次都还在顶层窗口）。`PostMessage` 走的是消息队列，不依赖
/// 线程附加，渲染线程自己收到后会在自己的线程里 `SetFocus` 到内部控件。
fn flow_post_focus(target: HWND, send: bool) {
    click_input(target, 0.88);
    dump_focus("唤出前", target);

    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }
    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(600));
    dump_focus("面板唤出", target);

    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
    while std::time::Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let rw = child_matching(target, "Chrome_RenderWidgetHostHWND");
    println!("渲染子窗口 {rw:?}");
    if rw.is_null() {
        println!("没有渲染子窗口，放弃");
        return;
    }
    let sent = if send {
        unsafe { PostMessageW(rw, 0x0007, 0, 0) }
    } else {
        println!("对照：不投递任何焦点消息");
        0
    };
    println!("PostMessage WM_SETFOCUS 返回 {sent}");
    std::thread::sleep(std::time::Duration::from_millis(80));
    dump_focus("投递后", target);
    paste_burst();
}

fn flow_focus_watch(target: HWND) {
    click_input(target, 0.88);
    dump_focus("唤出前", target);

    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }

    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(600));
    dump_focus("面板唤出", target);

    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(400);
    while std::time::Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let rw = child_matching(target, "Chrome_RenderWidgetHostHWND");
    println!("渲染子窗口 {rw:?}");
    unsafe {
        let tid = GetWindowThreadProcessId(target, ptr::null_mut());
        let my = GetCurrentThreadId();
        let att = AttachThreadInput(my, tid, 1) != 0;
        SetFocus(if rw.is_null() { target } else { rw });
        if att {
            AttachThreadInput(my, tid, 0);
        }
    }

    let start = std::time::Instant::now();
    let mut last: HWND = ptr::null_mut();
    while start.elapsed() < std::time::Duration::from_millis(400) {
        let cur = unsafe {
            let tid = GetWindowThreadProcessId(target, ptr::null_mut());
            let mut info: GUITHREADINFO = zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(tid, &mut info) == 0 {
                ptr::null_mut()
            } else {
                info.hwndFocus
            }
        };
        if cur != last {
            println!(
                "+{}ms hwndFocus={:?} {}",
                start.elapsed().as_millis(),
                cur,
                class_of(cur)
            );
            last = cur;
        }
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
}

/// 真实双击路径：点输入框 → 热键唤出面板 → 鼠标双击条目。
///
/// 这是唯一还没被自动化覆盖的入口。差别在于「双击」会让鼠标停在面板上，
/// 面板消失后鼠标下面就是目标窗口。
fn flow_dblclick(target: HWND, xf: f64, yf: f64) {
    let mark = unique_mark();
    rpaste::win::clipboard::write_text(&mark);
    println!("本次标记 {mark}");
    std::thread::sleep(std::time::Duration::from_millis(300));

    click_input(target, 0.88);

    // 先把主窗口藏起来，保证下面量到的是它自己唤出时的位置
    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }

    hotkey(&[VK_CONTROL], 0xC0);
    std::thread::sleep(std::time::Duration::from_millis(900));

    let mut r: RECT = unsafe { zeroed() };
    unsafe { GetWindowRect(main, &mut r) };
    let w = (r.right - r.left) as f64;
    let h = (r.bottom - r.top) as f64;
    let x = r.left + (w * xf) as i32;
    let y = r.top + (h * yf) as i32;
    println!(
        "面板 rect=({},{} {}x{})，双击 ({x},{y})",
        r.left, r.top, w as i32, h as i32
    );

    unsafe {
        SetCursorPos(x, y);
        std::thread::sleep(std::time::Duration::from_millis(80));
        mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
        mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
        std::thread::sleep(std::time::Duration::from_millis(40));
        mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0);
        mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0);
    }
    std::thread::sleep(std::time::Duration::from_millis(1400));
}

fn class_of(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return "-".into();
    }
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return "-".into();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn flow_rw_focus(target: HWND) {
    click_input(target, 0.88);
    dump_focus("唤出前", target);

    let title = wide("R-Paste");
    let main = unsafe { FindWindowW(ptr::null(), title.as_ptr()) };
    if main.is_null() {
        println!("找不到 R-Paste 主窗口");
        return;
    }

    unsafe { ShowWindow(main, SW_SHOW) };
    focus_to(main);
    std::thread::sleep(std::time::Duration::from_millis(400));
    dump_focus("唤出后", target);

    focus_to(target);
    unsafe { ShowWindow(main, SW_HIDE) };

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    while std::time::Instant::now() < deadline {
        if unsafe { GetForegroundWindow() } == target {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let rw = child_matching(target, "Chrome_RenderWidgetHostHWND");
    println!("渲染子窗口 {rw:?}");
    unsafe {
        let tid = GetWindowThreadProcessId(target, ptr::null_mut());
        let my = GetCurrentThreadId();
        let att = AttachThreadInput(my, tid, 1) != 0;
        SetFocus(if rw.is_null() { target } else { rw });
        if att {
            AttachThreadInput(my, tid, 0);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(80));
    dump_focus("塞焦点后", target);
    paste_burst();
}

/// 找类名包含 `needle` 的后代窗口。
/// 直接试 AttachThreadInput，把每一步的返回值与 GetLastError 都打出来。
fn attach_test(target: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        println!("前台窗口 {fg:?} ({})", class_of(fg));
        let fg_tid = GetWindowThreadProcessId(fg, ptr::null_mut());
        let t_tid = GetWindowThreadProcessId(target, ptr::null_mut());
        let my = GetCurrentThreadId();
        println!("线程：前台={fg_tid} 目标={t_tid} 本进程={my}");

        let a = AttachThreadInput(my, t_tid, 1);
        let err = GetLastError();
        println!("Attach(my, 目标线程) = {a}，LastError={err}");

        if a != 0 {
            let rw = child_matching(target, "Chrome_RenderWidgetHostHWND");
            println!("渲染子窗口 {rw:?}");
            SetFocus(if rw.is_null() { target } else { rw });
            let e2 = GetLastError();
            println!("SetFocus 后 LastError={e2}");
            dump_focus("SetFocus 后", target);
            AttachThreadInput(my, t_tid, 0);
        } else {
            // 换一种：附加到前台线程，看是不是只有目标线程拒绝
            let b = if fg_tid != 0 && fg_tid != my {
                AttachThreadInput(my, fg_tid, 1)
            } else {
                0
            };
            println!("Attach(my, 前台线程) = {b}，LastError={}", GetLastError());
            if b != 0 {
                AttachThreadInput(my, fg_tid, 0);
            }
        }
    }
}

fn child_matching(parent: HWND, needle: &str) -> HWND {
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        EnumChildWindows(
            parent,
            Some(collect_cb),
            &mut all as *mut Vec<HWND> as LPARAM,
        );
    }
    for c in all {
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(c, buf.as_mut_ptr(), buf.len() as i32) };
        if n > 0 && String::from_utf16_lossy(&buf[..n as usize]).contains(needle) {
            return c;
        }
    }
    ptr::null_mut()
}

fn focus_hwnd(hwnd: HWND) -> HWND {
    unsafe {
        let tid = GetWindowThreadProcessId(hwnd, ptr::null_mut());
        let mut info: GUITHREADINFO = zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
        if GetGUIThreadInfo(tid, &mut info) == 0 {
            return ptr::null_mut();
        }
        info.hwndFocus
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn key(vk: u16, up: bool) -> INPUT {
    let mut input: INPUT = unsafe { zeroed() };
    input.r#type = INPUT_KEYBOARD;
    input.Anonymous.ki = KEYBDINPUT {
        wVk: vk,
        wScan: unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16,
        dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
        time: 0,
        dwExtraInfo: 0,
    };
    input
}

fn unicode(unit: u16, up: bool) -> INPUT {
    let mut input: INPUT = unsafe { zeroed() };
    input.r#type = INPUT_KEYBOARD;
    input.Anonymous.ki = KEYBDINPUT {
        wVk: 0,
        wScan: unit,
        dwFlags: KEYEVENTF_UNICODE | if up { KEYEVENTF_KEYUP } else { 0 },
        time: 0,
        dwExtraInfo: 0,
    };
    input
}

fn shoot(hwnd: HWND, out: &str) {
    unsafe {
        let mut rect: RECT = zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return;
        }
        let (x, y) = (rect.left, rect.top);
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        if w <= 0 || h <= 0 {
            return;
        }

        let screen = GetDC(ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp as *mut _);
        if BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY | CAPTUREBLT) == 0 {
            println!("BitBlt 失败");
            return;
        }

        let mut bi: BITMAPINFO = zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            ..zeroed()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        if GetDIBits(
            mem,
            bmp,
            0,
            h as u32,
            buf.as_mut_ptr() as *mut _,
            &mut bi,
            DIB_RGB_COLORS,
        ) == 0
        {
            println!("GetDIBits 失败");
            return;
        }

        SelectObject(mem, old);
        DeleteObject(bmp as *mut _);
        DeleteDC(mem);
        ReleaseDC(ptr::null_mut(), screen);

        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let img = image::RgbaImage::from_raw(w as u32, h as u32, buf).expect("尺寸对不上");
        img.save(out).expect("写文件失败");
    }
}
