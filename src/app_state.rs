//! Slint UI ↔ rust-core Player 桥接
//!
//! 架构：专用线程跑 tokio Runtime，内含 Player（复用 lx-music-rust rust-core）；
//! UI 回调从 Slint 事件循环投递到 runtime；播放器状态经 500ms 轮询回推 UI。
//! 这就是“最小播放闭环”的全部胶水。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use common::{MusicInfo, MusicQuality, MusicSource};
use music_source::MusicSourceManager;
use player::Player;
use slint::{ModelRc, VecModel, Weak};
use tokio::sync::RwLock;

use crate::scanner::{self, TrackMeta};
use crate::ui_native::MainWindow;

/// 启动期网络分步诊断：DNS → TCP（定位模拟器/车机 reqwest 传输层失败）
pub async fn net_probe() -> String {
    let mut report = String::from("net-probe:");
    match tokio::net::lookup_host("music.163.com:443").await {
        Ok(addrs) => {
            let list: Vec<String> = addrs.take(3).map(|a| a.to_string()).collect();
            report.push_str(&format!(" dns-ok[{}]", list.join(",")));
        }
        Err(e) => {
            report.push_str(&format!(" dns-FAIL({e})"));
            return report;
        }
    }
    match tokio::time::timeout(std::time::Duration::from_secs(8), tokio::net::TcpStream::connect("music.163.com:443")).await {
        Ok(Ok(stream)) => report.push_str(&format!(" tcp-ok(local={})", stream.local_addr().map(|a| a.to_string()).unwrap_or_default())),
        Ok(Err(e)) => return format!("{report} tcp-FAIL({e})"),
        Err(_) => return format!("{report} tcp-TIMEOUT"),
    }
    report
}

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
    /// 在线搜索结果（UI 行下标 → MusicInfo）
    search_songs: Mutex<Vec<MusicInfo>>,
    /// 歌单搜索结果
    search_lists: Mutex<Vec<music_source::SonglistBrief>>,
    source: MusicSourceManager,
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
        let state = Arc::new(Self {
            runtime,
            player,
            all_tracks: Mutex::new(Vec::new()),
            search_songs: Mutex::new(Vec::new()),
            search_lists: Mutex::new(Vec::new()),
            source: MusicSourceManager::new(),
            ui: ui.clone(),
        });

        // 启动期网络诊断（结果进 logcat，排 reqwest 传输层失败）
        {
            state.runtime.spawn(async move {
                let r = net_probe().await;
                log::info!("{}", r);
            });
        }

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

    /// 在线搜索（歌曲+歌单并行）；结果回推搜索页两个模型
    pub fn search_online(self: &Arc<Self>, keyword: String) {
        if keyword.trim().is_empty() {
            self.set_status("请输入搜索词".into());
            return;
        }
        self.set_status(format!("搜索中：{keyword}…"));
        let state = Arc::clone(self);
        self.runtime.spawn(async move {
            let kw = keyword.trim().to_string();
            // 歌曲：网易（失败/空降级酷我）；歌单：网易 type=1000。错误打 log 便于车机排障
            let (songs, lists) = {
                let songs = match state.source.search(MusicSource::Wy, &kw, 1, 30).await {
                    Ok(list) if !list.is_empty() => list,
                    Err(e) => {
                        // 打完整错误源链（reqwest 顶层信息常只有 transport error）
                        let mut chain = String::new();
                        let mut src: Option<&(dyn std::error::Error + 'static)> = Some(&e);
                        while let Some(s) = src {
                            chain.push_str(&format!(" <- {s}"));
                            src = s.source();
                        }
                        log::warn!("wy search err:{chain}");
                        state.source.search(MusicSource::Kw, &kw, 1, 30).await.unwrap_or_default()
                    }
                    Ok(list) => {
                        log::info!("wy search empty, fallback kw");
                        state.source.search(MusicSource::Kw, &kw, 1, 30).await.unwrap_or_default()
                    }
                };
                let lists = match state.source.search_songlists(&kw, 1, 20).await {
                    Ok(l) => l,
                    Err(e) => {
                        log::warn!("wy songlist err: {e}");
                        Vec::new()
                    }
                };
                (songs, lists)
            };
            let n_songs = songs.len();
            let n_lists = lists.len();
            *state.search_songs.lock().unwrap() = songs;
            *state.search_lists.lock().unwrap() = lists;

            let ui = state.ui.clone();
            let song_items: Vec<crate::ui_native::SearchSongItem> = state
                .search_songs
                .lock()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, m)| crate::ui_native::SearchSongItem {
                    index: i as i32,
                    title: m.name.clone().into(),
                    artist: m.singer.join("/").into(),
                    album: m.album_name.clone().into(),
                    source: format!("{:?}", m.source).into(),
                })
                .collect();
            let list_items: Vec<crate::ui_native::SonglistItem> = state
                .search_lists
                .lock()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, b)| crate::ui_native::SonglistItem {
                    index: i as i32,
                    name: b.name.clone().into(),
                    creator: b.creator.clone().into(),
                    count: b.track_count as i32,
                })
                .collect();
            let status = format!("搜索完成：歌曲 {n_songs} 首，歌单 {n_lists} 个（网易）");
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_songs(ModelRc::from(std::rc::Rc::new(VecModel::from(song_items))));
                    ui.set_songlists(ModelRc::from(std::rc::Rc::new(VecModel::from(list_items))));
                    ui.set_status_text(status.into());
                }
            });
        });
    }

    /// 播放搜索结果中的歌曲：酷我换源取真实播放链接（网易外链已对多数曲目 404，
    /// weapi player/url 无凭证不可用——酷我免加密接口是实验壳的可用播放源，与 lx-music 换源同理）
    pub fn play_search_index(self: &Arc<Self>, index: usize) {
        let info = { self.search_songs.lock().unwrap().get(index).cloned() };
        let Some(info) = info else { return };
        let player = self.player.clone();
        let state = Arc::clone(self);
        self.runtime.spawn(async move {
            let title = info.name.clone();
            let singer = info.singer.join(" ");
            state.set_status(format!("酷我换源取链接：{title}…"));

            let kw_result = async {
                let query = if singer.trim().is_empty() { title.clone() } else { format!("{title} {singer}") };
                let list = state.source.search(MusicSource::Kw, &query, 1, 5).await?;
                let kw_info = list.into_iter().next().ok_or_else(|| {
                    common::Error::MusicSource("酷我无匹配曲目".into())
                })?;
                state.source.get_music_url(&kw_info, MusicQuality::Lq).await
            };
            // 咪咕降级：搜索同名曲目 → 咪咕播放链接（其接口反爬宽松）
            let migu_result = async {
                let list = state.source.search(MusicSource::Mg, &title, 1, 5).await?;
                let mg_info = list.into_iter().next().ok_or_else(|| {
                    common::Error::MusicSource("咪咕无匹配曲目".into())
                })?;
                state.source.get_music_url(&mg_info, MusicQuality::Lq).await
            };
            match kw_result.await.or(migu_result.await) {
                Ok(url) if !url.is_empty() => {
                    // 咪咕常返回 http 明文链接（Android 9+ 默认禁明文）：尝试升级 https 并记录
                    let upgraded = url.replacen("http://", "https://", 1);
                    log::info!("play url: {upgraded}");
                    let mut play_info = info.clone();
                    play_info.quality.clear();
                    play_info.quality.insert(MusicQuality::Lq, upgraded);
                    player.clear_playlist().await;
                    player.add_to_playlist(play_info.clone());
                    match player.play_track(play_info).await {
                        Ok(()) => state.set_status(format!("正在播放（换源）：{title}")),
                        Err(e) => state.set_status(format!("播放失败：{e}")),
                    }
                }
                Ok(_) => state.set_status(format!("「{title}」换源源返回空链接（正式版将经自定义音源脚本取链接）")),
                Err(e) => state.set_status(format!("换源失败：{e}（正式版将经自定义音源脚本取链接）")),
            }
        });
    }

    /// 打开歌单（实验占位：显示信息；歌单详情页在全量重写实现）
    pub fn open_songlist(self: &Arc<Self>, index: usize) {
        let brief = { self.search_lists.lock().unwrap().get(index).cloned() };
        if let Some(b) = brief {
            self.set_status(format!(
                "歌单「{}」（{} 首，创建者 {}）——详情/整单播放将在全量重写实现",
                b.name, b.track_count, b.creator
            ));
        }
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
