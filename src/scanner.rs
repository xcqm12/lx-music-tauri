//! 本地音乐文件扫描器（递归目录，按扩展名过滤 Symphonia 可解码格式）

use std::path::{Path, PathBuf};

pub const AUDIO_EXTS: [&str; 8] = ["mp3", "flac", "ogg", "oga", "opus", "wav", "m4a", "aac"];
const MAX_DEPTH: usize = 4;

#[derive(Debug, Clone)]
pub struct TrackMeta {
    pub path: String,
    pub title: String,
    pub artist: String,
}

/// 递归扫描目录（限深 4 层），按文件名排序
pub fn scan_dir(root: &Path) -> Vec<TrackMeta> {
    let mut out = Vec::new();
    walk(root, 0, &mut out);
    out.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    out
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<TrackMeta>) {
    if depth > MAX_DEPTH || out.len() > 5000 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        // 跳过隐藏目录/系统目录
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name == "Android" {
            continue;
        }
        if file_type.is_dir() {
            walk(&path, depth + 1, out);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if AUDIO_EXTS.contains(&ext.to_lowercase().as_str()) {
                let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or(name);
                // 歌手取父目录名（车机常见 组织目录/歌手/歌曲 结构），根目录歌曲则留空
                let artist = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                out.push(TrackMeta { path: path.to_string_lossy().to_string(), title: stem, artist });
            }
        }
    }
}

/// 各平台默认扫描目录候选（第一个存在的）
pub fn default_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "android")]
    {
        for p in ["/storage/emulated/0/Music", "/sdcard/Music", "/storage/emulated/0/Download"] {
            dirs.push(PathBuf::from(p));
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        if let Some(home) = std::env::var_os("USERPROFILE") {
            dirs.push(PathBuf::from(home).join("Music"));
        }
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Music"));
        }
    }
    dirs.into_iter().filter(|p| p.is_dir()).collect()
}
