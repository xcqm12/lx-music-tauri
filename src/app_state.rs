//! Slint UI ↔ rust-core Player 桥接
//!
//! 架构：专用线程跑 tokio Runtime，内含 Player（复用 lx-music-rust rust-core）；
//! UI 回调从 Slint 事件循环投递到 runtime；播放器状态经 500ms 轮询回推 UI。
//! 这就是“最小播放闭环”的全部胶水。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use common::{MusicInfo, MusicQuality, MusicSource};
use player::Player;
use slint::{ModelRc, VecModel, Weak};
use tokio::sync::RwLock;

use crate::scanner::{self, TrackMeta};
use crate::ui_native::MainWindow;

fn fmt_time(s: f64) -> String {
    if s <= 0.0 {
        return "0:00".into();
    }
    format!("{}:{:02}", (s / 60.0) as u32, (s % 60.0) as u32)
}

pub struct AppState {
    runtime: tokio::runtime::Runtime,
    player: Arc<Player>,
    all_tracks: Mutex<Vec<TrackMeta>>,
    ui: Weak<MainWindow>,
}

/// /proc/self/status VmRSS → MB（Android/Linux 有效；Windows 返回 None）
pub fn rss_mb() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: f64 = rest.trim().trim_end_matches("kB").trim().parse().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}

impl AppState {
    /// 建 runtime + Player + 轮询任务；返回共享句柄
    pub fn new(ui: Weak<MainWindow>) -> Arc<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let player = runtime
            .block_on(async { Player::new(Default::default()).await.expect("player init") })
            .0;
        let player = Arc::new(player);
        let state = Arc::new(Self { runtime, player, all_tracks: Mutex::new(Vec::new()), ui: ui.clone() });

        // 轮询任务：状态/进度/当前曲目 → UI（500ms，实验够用）
        let poll_state = Arc::downgrade(&state);
        state.runtime.spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let Some(poll_state) = poll_state.upgrade() else { break };
                let player = poll_state.player.clone();
                let ui = poll_state.ui.clone();
                let playing = player.get_state().await;
                let progress = player.get_progress().await;
                let current = player.get_current_track().await;
                let playing_flag = matches!(playing, common::PlayState::Playing);
                let pos = progress.position as f32;
                let dur = progress.duration as f32;
                let progress_pos = progress.position;
                let progress_dur = progress.duration;
                let title = current.as_ref().map(|t| t.name.clone()).unwrap_or_default();
                let artist = current.as_ref().map(|t| t.singer.join("/")).unwrap_or_default();
                let path = current.as_ref().map(|t| t.id.clone()).unwrap_or_default();
                let volume = player.get_volume().await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui.upgrade() {
                        ui.set_playing(playing_flag);
                        ui.set_position(pos);
                        ui.set_duration(dur);
                        ui.set_pos_text(fmt_time(progress_pos).into());
                        ui.set_dur_text(fmt_time(progress_dur).into());
                        ui.set_now_title(title.into());
                        ui.set_now_artist(artist.into());
                        ui.set_now_path(path.into());
                        ui.set_volume(volume as f32);
                    }
                });
            }
        });

        // 诊断条任务：RSS 每 2s 回推
        let mem_state = Arc::downgrade(&state);
        state.runtime.spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let Some(mem_state) = mem_state.upgrade() else { break };
                let ui = mem_state.ui.clone();
                let rss = rss_mb();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui.upgrade() {
                        match rss {
                            Some(mb) => ui.set_rss_text(format!("RSS {mb:.0} MB").into()),
                            None => ui.set_rss_text("RSS n/a（桌面看任务管理器）".into()),
                        }
                    }
                });
            }
        });

        state
    }

    /// 设置（过滤后的）列表模型到 UI。
    /// ⚠️ 本函数运行在 tokio 工作线程：Slint 属性赋值必须在 UI 线程执行
    /// （此前直接 set_tracks 被事件循环丢弃，列表空白），一律走 invoke_from_event_loop。
    fn push_tracks(&self, filter: &str) {
        let (items, status) = {
            let all = self.all_tracks.lock().unwrap();
            let filter_l = filter.to_lowercase();
            let filtered: Vec<&TrackMeta> = all
                .iter()
                .filter(|t| {
                    filter_l.is_empty()
                        || t.title.to_lowercase().contains(&filter_l)
                        || t.artist.to_lowercase().contains(&filter_l)
                })
                .collect();
            let items: Vec<crate::ui_native::TrackItem> = filtered
                .iter()
                .map(|t| crate::ui_native::TrackItem {
                    title: t.title.clone().into(),
                    artist: t.artist.clone().into(),
                    path: t.path.clone().into(),
                })
                .collect();
            let status = format!("共 {} 首，当前显示 {} 首", all.len(), items.len());
            (items, status)
        };
        let ui = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                ui.set_tracks(ModelRc::from(std::rc::Rc::new(VecModel::from(items))));
                ui.set_status_text(status.into());
            }
        });
    }

    /// 扫描目录（空路径 = 默认目录）；运行在 runtime 的阻塞线程池
    pub fn scan(self: &Arc<Self>, path: String) {
        let state = Arc::clone(self);
        self.runtime.spawn(async move {
            let dir: PathBuf = if path.trim().is_empty() {
                match scanner::default_dirs().into_iter().next() {
                    Some(dir) => dir,
                    None => {
                        state.set_status("未找到默认音乐目录，请手动输入路径".into());
                        return;
                    }
                }
            } else {
                PathBuf::from(path.trim())
            };
            if !dir.is_dir() {
                state.set_status(format!("路径不存在或不可读（Android 需授予存储权限）：{}", dir.display()));
                return;
            }
            let root = dir.clone();
            let found = tokio::task::spawn_blocking(move || scanner::scan_dir(&root)).await;
            match found {
                Ok(tracks) if tracks.is_empty() => {
                    state.set_status(format!("{} 下未找到音频文件（mp3/flac/ogg/wav/m4a…）", dir.display()));
                }
                Ok(tracks) => {
                    let n = tracks.len();
                    *state.all_tracks.lock().unwrap() = tracks;
                    state.push_tracks("");
                    state.set_status(format!("扫描完成：{n} 首 @ {}", dir.display()));
                }
                Err(_) => state.set_status("扫描失败".into()),
            }
        });
    }

    pub fn apply_filter(self: &Arc<Self>, filter: String) {
        self.push_tracks(&filter);
    }

    pub fn play_index(self: &Arc<Self>, index: usize) {
        let track = {
            let all = self.all_tracks.lock().unwrap();
            all.get(index).cloned()
        };
        let Some(track) = track else { return };
        let player = self.player.clone();
        let state = Arc::clone(self);
        self.runtime.spawn(async move {
            let info = track_to_music_info(&track);
            player.clear_playlist().await;
            player.add_to_playlist(info.clone());
            match player.play_track(info).await {
                Ok(()) => state.set_status(format!("正在播放：{}", track.title)),
                Err(e) => state.set_status(format!("播放失败：{e}（路径/格式/权限？）")),
            }
        });
    }

    pub fn toggle_play(self: &Arc<Self>) {
        let player = self.player.clone();
        self.runtime.spawn(async move {
            let result = match player.get_state().await {
                common::PlayState::Playing => player.pause().await,
                common::PlayState::Paused => player.play().await,
                _ => Ok(()),
            };
            if let Err(e) = result {
                log::warn!("toggle play: {e}");
            }
        });
    }

    pub fn next_track(self: &Arc<Self>) {
        let player = self.player.clone();
        self.runtime.spawn(async move { let _ = player.next().await; });
    }

    pub fn prev_track(self: &Arc<Self>) {
        let player = self.player.clone();
        self.runtime.spawn(async move { let _ = player.previous().await; });
    }

    pub fn seek(self: &Arc<Self>, position: f32) {
        let player = self.player.clone();
        self.runtime.spawn(async move { let _ = player.seek(position as f64).await; });
    }

    pub fn set_volume(self: &Arc<Self>, volume: f32) {
        let player = self.player.clone();
        self.runtime.spawn(async move { let _ = player.set_volume(volume).await; });
    }

    fn set_status(&self, text: String) {
        let ui = self.ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                ui.set_status_text(text.into());
            }
        });
    }
}

fn track_to_music_info(track: &TrackMeta) -> MusicInfo {
    let mut quality = std::collections::BTreeMap::new();
    quality.insert(MusicQuality::Lq, track.path.clone());
    MusicInfo {
        id: track.path.clone(),
        name: track.title.clone(),
        singer: vec![track.artist.clone()],
        album_name: String::new(),
        interval: 0,
        source: MusicSource::Local,
        quality,
        pic_url: None,
    }
}

/// 供 main.rs 用的便捷初始化：填入默认路径并扫描
pub fn initial_scan(state: &Arc<AppState>) {
    let default = scanner::default_dirs()
        .into_iter()
        .next()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    if let Some(ui) = state.ui.upgrade() {
        ui.set_scan_path(default.clone().into());
    }
    state.scan(default);
}
