// 系统托盘：左键点击显示看板；菜单 = 显示看板 / 兜底模型开关 / 退出
use crate::llm;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager,
};

pub fn create(app: &AppHandle) -> tauri::Result<()> {
    let data_dir = app.path().app_data_dir()?;
    let fallback_label = if llm::is_enabled(&data_dir) {
        "兜底模型：开（点击关闭）"
    } else {
        "兜底模型：关（点击开启）"
    };
    let show = MenuItem::with_id(app, "show", "显示看板", true, None::<&str>)?;
    let fallback = MenuItem::with_id(app, "fallback", fallback_label, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &fallback, &quit])?;

    let fallback_item = fallback.clone();
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("StellateMind")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "show" => show_main(app),
            "fallback" => toggle_fallback(app, &fallback_item),
            // 退出前先发使用统计 exit 上报（后台线程发送，至多等 2.5 秒，不拖住退出）
            "quit" => {
                // __MEASURE__ crate::stats::exit_report();
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

fn toggle_fallback(app: &AppHandle, item: &MenuItem<tauri::Wry>) {
    let Ok(data_dir) = app.path().app_data_dir() else { return };
    let now_on = llm::set_enabled(&data_dir, !llm::is_enabled(&data_dir));
    let _ = item.set_text(if now_on {
        "兜底模型：开（点击关闭）"
    } else {
        "兜底模型：关（点击开启）"
    });
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}
