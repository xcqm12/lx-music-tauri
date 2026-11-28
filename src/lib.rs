//! LX Slint 实验壳 —— lib 入口（cdylib 供 Android APK，rlib 供桌面 example）
//!
//! 桌面：`cargo run --example desktop`
//! Android：`cargo apk2 build --target ... --release`（见 README）

mod app_state;
mod scanner;
mod ui_native {
    slint::include_modules!();
}

use slint::ComponentHandle;

fn init_logger() {
    #[cfg(target_os = "android")]
    {
        use android_logger::Config;
        android_logger::init_once(
            Config::default().with_max_level(log::LevelFilter::Info).with_tag("lxslab"),
        );
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).try_init();
    }
}

pub fn run() {
    init_logger();
    log::info!("lx-slint-lab starting");

    // 实验开关：--features force-software 强制软件渲染（老 GPU 兜底验证）
    #[cfg(feature = "force-software")]
    std::env::set_var("SLINT_BACKEND", "winit-software");

    let ui = ui_native::MainWindow::new().expect("UI build");
    let renderer_label = if cfg!(feature = "force-software") {
        "renderer: software (forced)".to_string()
    } else {
        match std::env::var("SLINT_BACKEND") {
            Ok(backend) => format!("renderer: {backend}"),
            Err(_) => "renderer: default (femtovg/GL)".to_string(),
        }
    };
    ui.set_renderer_text(renderer_label.into());
    ui.set_status_text("就绪。点「扫描」扫默认音乐目录，或在输入框填路径。".into());

    let state = app_state::AppState::new(ui.as_weak());

    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_scan(move || {
            if let Some(ui) = weak.upgrade() {
                let path = ui.get_scan_path().to_string();
                state.scan(path);
            }
        });
    }
    {
        let state = state.clone();
        ui.on_play_index(move |index| state.play_index(index as usize));
    }
    {
        let state = state.clone();
        let weak_search = ui.as_weak();
        ui.on_search_online(move |keyword| {
            state.search_online(keyword.to_string());
            if let Some(ui) = weak_search.upgrade() {
                ui.set_page("search".into());
            }
        });
    }
    {
        let state = state.clone();
        ui.on_play_search_index(move |index| state.play_search_index(index as usize));
    }
    {
        let state = state.clone();
        ui.on_open_songlist(move |index| state.open_songlist(index as usize));
    }
    {
        let weak = ui.as_weak();
        ui.on_open_player(move |_index| {
            if let Some(ui) = weak.upgrade() {
                ui.set_page("player".into());
            }
        });
    }
    {
        let state = state.clone();
        ui.on_filter_changed(move |text| state.apply_filter(text.to_string()));
    }
    {
        let state = state.clone();
        ui.on_toggle_play(move || state.toggle_play());
    }
    {
        let state = state.clone();
        ui.on_next_track(move || state.next_track());
    }
    {
        let state = state.clone();
        ui.on_prev_track(move || state.prev_track());
    }
    {
        let state = state.clone();
        ui.on_seek(move |position| state.seek(position));
    }
    {
        let state = state.clone();
        ui.on_volume_changed(move |volume| state.set_volume(volume));
    }

    app_state::initial_scan(&state);

    ui.run().expect("event loop");
}

// ===== Android 入口（Slint AndroidPlatform：android-activity native-activity）=====
#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: slint::android::AndroidApp) {
    slint::android::init(app).expect("init android platform");
    run();
}
