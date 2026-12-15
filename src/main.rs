//! R-Paste · Windows 剪贴板历史工具
//!
//! 线程模型（M1）：
//! - `rpaste-listener`：message-only 窗口 + `AddClipboardFormatListener`，只投递序列号
//! - `rpaste-dispatch`：把序列号转发成 worker 命令
//! - `rpaste-worker`：读剪贴板 → 哈希 → 落库，持有写连接
//! - 主线程：eframe 事件循环，持有只读连接
//!
//! 数据流向：listener →(seq)→ worker →(落库)→ 提示 → UI 重查。

// GUI 子系统：双击 exe 时 Windows 不再额外创建一个控制台窗口。
// 只作用于这个 bin target；examples/ 下的测试工具仍是普通控制台程序。
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use crossbeam_channel::{bounded, unbounded};
use eframe::egui;

use rpaste::{capture, store, ui, win};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // GUI 子系统下 stderr 是无效句柄，返回 Err 时 Rust 打的那行错误用户看不到。
    // 包一层把失败原因写进日志文件，再弹个框——双击启动失败时不能一点线索都没有。
    if let Err(e) = run() {
        rpaste::log_error!("启动失败: {e:#}");
        rpaste::win::fatal_box(&format!(
            "R-Paste 启动失败：\n\n{e:#}\n\n日志：%LOCALAPPDATA%\\RPaste\\rpaste.log"
        ));
    }
}

fn run() -> anyhow::Result<()> {
    let root = rpaste::data_dir();
    std::fs::create_dir_all(&root)?;
    rpaste::log::init(&root);
    rpaste::log_info!("===== R-Paste 启动 =====");

    // 单实例：已经有进程在跑就把它的窗口叫出来，自己退出。
    // 两个实例会各自监听剪贴板，把同一次复制记两遍。
    if !win::single::acquire() {
        rpaste::log_info!("已有实例在运行，唤出它的窗口并请求重建托盘图标");
        win::show_at_cursor();
        // 用户双击 exe 常常是因为托盘里找不到图标：资源管理器重启会清空托盘，
        // 老实例若错过了 `TaskbarCreated` 就再也不会自己补回来。顺手替它补一次。
        win::listener::notify_refresh_tray();
        return Ok(());
    }

    let mut store = store::Store::open(&root)?;

    // 上限存在注册表里，启动时套用一次：上次把上限调小之后进程就退了，
    // 那批「应该被淘汰」的条目还没删，不在这里补一刀就会一直留着。
    let limit = win::settings::max_entries();
    match store.set_max_entries(limit) {
        Ok(0) => {}
        Ok(n) => rpaste::log_info!("按保存上限 {limit} 条淘汰 {n} 条旧记录"),
        Err(e) => rpaste::log_warn!("启动时应用保存上限失败（不影响使用）: {e:#}"),
    }

    let read = store.read_only()?;

    // worker 与 UI 之间的命令 / 通知通道。
    let (cmd_tx, cmd_rx) = unbounded::<capture::Command>();
    let (notify_tx, notify_rx) = bounded::<()>(1);

    // 1. 监听线程：序列号 → worker 命令通道。
    // 热键和托盘的显隐由 listener 线程直接用 Win32 处理，不走 UI 线程——
    // 窗口隐藏时 egui 的 update 不会执行，事件递过去也没人接。
    let events = win::listener::spawn();
    let cmd_tx_listener = cmd_tx.clone();
    let notify_tx_listener = notify_tx.clone();
    std::thread::Builder::new()
        .name("rpaste-dispatch".into())
        .spawn(move || {
            for ev in events {
                if cmd_tx_listener.send(capture::Command::Seq(ev)).is_err() {
                    break;
                }
                // 提示 UI 有新内容。容量 1，UI 每帧合并消费即可。
                let _ = notify_tx_listener.try_send(());
            }
        })
        .expect("无法创建分发线程");

    // 2. worker：持有写连接，处理捕获、写回、删除、收藏。
    let notify_tx_worker = notify_tx.clone();
    let notify_tx_capture = notify_tx.clone();
    std::thread::Builder::new()
        .name("rpaste-worker".into())
        .spawn(move || {
            capture::run(cmd_rx, store, notify_tx_capture);
            let _ = notify_tx_worker.try_send(());
        })
        .expect("无法创建 worker 线程");

    // 托盘「退出」要用它通知 worker 收尾。
    win::listener::set_cmd_tx(cmd_tx.clone());

    // 3. UI：主线程。
    // 窗口图标和托盘图标同源，避免任务栏和通知区长得不一样。
    let window_icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png"))
        .map_err(|e| anyhow::anyhow!("图标解码失败: {e}"))?;

    // 窗口尺寸跟着上次关窗时的大小走；没存过就用和「恢复默认尺寸」相同的值。
    // 存的是「逻辑像素」，和 `ViewportBuilder` 的单位一致，换 DPI 也不会缩小。
    let (win_w, win_h) = win::settings::window_size()
        .map(|(w, h)| (w as f32, h as f32))
        .unwrap_or(ui::DEFAULT_WINDOW);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([win_w, win_h])
            .with_min_inner_size([320.0, 320.0])
            .with_title("R-Paste")
            // 透明帧缓冲：底下的系统材质（亚克力）要能透上来。面板自己画
            // 半透明底色，所以文字对比度仍然由我们控制，不依赖壁纸。
            .with_transparent(true)
            .with_icon(window_icon),
        ..Default::default()
    };

    // 窗口收进托盘后 eframe 的 ControlFlow 会卡在 Poll 空转，见 ui::EGUI_CTX。
    ui::spawn_repaint_guard();

    eframe::run_native(
        "R-Paste",
        options,
        Box::new(move |cc| {
            ui::App::install_cjk_font(&cc.egui_ctx);
            rpaste::theme::install(&cc.egui_ctx);
            // 窗口此刻已经建好（`CreationContext` 在窗口之后回调），套上系统材质。
            let dark = cc.egui_ctx.style().visuals.dark_mode;
            rpaste::win::apply_backdrop(dark);
            let _ = ui::EGUI_CTX.set(cc.egui_ctx.clone());
            Ok(Box::new(ui::App::new(
                &cc.egui_ctx,
                read,
                cmd_tx,
                notify_rx,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe 启动失败: {e}"))?;

    Ok(())
}
