//! Persistent library & settings storage. Everything lives inside the data directory
//! (portable: `<project>/data` in development, `<exe>/data` for release builds).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use image::imageops::FilterType;
use serde_json::Value;
use uuid::Uuid;

use crate::models::{GameEntry, GameProfile, Settings};
use crate::winutil;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn resolve_data_dir(cli: Option<PathBuf>) -> PathBuf {
    if let Some(p) = cli {
        return p;
    }
    if let Ok(p) = std::env::var("LUMAPLAY_DATA_DIR") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    #[cfg(debug_assertions)]
    {
        if let Ok(cwd) = std::env::current_dir() {
            return cwd.join("data");
        }
    }
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    exe.parent().unwrap_or(Path::new(".")).join("data")
}

pub fn ensure_dirs(data_dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(data_dir.join("covers"))
}

fn write_json<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    let data = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &data).map_err(|e| format!("写入 {} 失败：{}", tmp.display(), e))?;
    fs::rename(&tmp, path).map_err(|e| format!("保存 {} 失败：{}", path.display(), e))?;
    Ok(())
}

pub fn load_settings(data_dir: &Path) -> Settings {
    let path = data_dir.join("settings.json");
    match fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Settings>(&b).ok()) {
        Some(mut s) => {
            s.sanitize();
            s
        }
        None => Settings::default(),
    }
}

pub fn save_settings(data_dir: &Path, settings: &Settings) -> Result<(), String> {
    write_json(&data_dir.join("settings.json"), settings)
}

pub fn load_games(data_dir: &Path) -> Vec<GameEntry> {
    let path = data_dir.join("games.json");
    fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<GameEntry>>(&b).ok())
        .unwrap_or_default()
}

pub fn save_games(data_dir: &Path, games: &[GameEntry]) -> Result<(), String> {
    write_json(&data_dir.join("games.json"), games)
}

pub fn covers_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("covers")
}

pub fn cover_path(data_dir: &Path, filename: &str) -> PathBuf {
    covers_dir(data_dir).join(filename)
}

/// Loads a stored cover as RGBA for egui textures.
pub fn load_cover_rgba(data_dir: &Path, filename: &str) -> Option<(u32, u32, Vec<u8>)> {
    let path = cover_path(data_dir, filename);
    let img = image::open(path).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some((w, h, img.into_raw()))
}

fn unique_id() -> String {
    Uuid::new_v4().simple().to_string()[..12].to_string()
}

fn clean_name(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名游戏".to_string())
}

/// Windows canonicalization yields extended-length paths (`\\?\C:\...`), which look
/// ugly in the UI and are rejected by parts of the shell (e.g. `.lnk`/`.url` launch).
/// Convert them back to ordinary drive / UNC paths for storage and display.
fn normalize_display_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Adds a game to the library. Returns `(entry, newly_added)`. Duplicate paths return the existing entry.
pub fn add_game(
    data_dir: &Path,
    games: &mut Vec<GameEntry>,
    path: &str,
    name: Option<&str>,
) -> Result<(GameEntry, bool), String> {
    let p = Path::new(path);
    if !p.is_file() {
        return Err(format!("不是有效的文件：{}", path));
    }
    let canonical = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let normalized = normalize_display_path(&canonical);
    let normalized_str = normalized.to_string_lossy().to_string();
    if let Some(existing) = games
        .iter()
        .find(|g| fs::canonicalize(&g.path).map(|c| c == canonical).unwrap_or(false) || g.path.eq_ignore_ascii_case(&normalized_str))
    {
        return Ok((existing.clone(), false));
    }

    let id = unique_id();
    let mut entry = GameEntry {
        id: id.clone(),
        name: name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| clean_name(p)),
        path: normalized_str,
        args: String::new(),
        working_dir: String::new(),
        cover: None,
        created_at: now_ms(),
        last_played: None,
        play_count: 0,
        auto_capture: true,
        run_as_admin: false,
        profile: None,
    };

    // Try to use the executable's own icon as cover; fall back to a generated gradient card.
    if let Some(icon) = winutil::extract_icon_rgba(&entry.path) {
        let filename = format!("icon_{}.png", id);
        let target = covers_dir(data_dir).join(&filename);
        if image::save_buffer(&target, &icon.2, icon.0, icon.1, image::ExtendedColorType::Rgba8).is_ok() {
            entry.cover = Some(filename);
        }
    }

    games.insert(0, entry.clone());
    save_games(data_dir, games)?;
    Ok((entry, true))
}

fn save_cover_image(data_dir: &Path, game_id: &str, img: image::DynamicImage) -> Result<String, String> {
    let (w, h) = (img.width(), img.height());
    if w < 16 || h < 16 {
        return Err("图片尺寸太小".to_string());
    }
    let target_ratio = 16.0 / 10.0;
    let ratio = w as f32 / h as f32;
    let cropped = if ratio > target_ratio {
        let new_w = (h as f32 * target_ratio).round() as u32;
        let x = (w - new_w) / 2;
        img.crop_imm(x, 0, new_w.max(1), h)
    } else {
        let new_h = (w as f32 / target_ratio).round() as u32;
        let y = (h - new_h) / 2;
        img.crop_imm(0, y, w, new_h.max(1))
    };
    let resized = cropped.resize_exact(960, 600, FilterType::CatmullRom).to_rgb8();

    let filename = format!("cover_{}.jpg", game_id);
    let target = covers_dir(data_dir).join(&filename);
    let tmp = covers_dir(data_dir).join(format!("cover_{}_tmp.jpg", game_id));
    image::save_buffer(&tmp, resized.as_raw(), 960, 600, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("保存封面失败：{}", e))?;
    fs::rename(&tmp, &target).map_err(|e| format!("保存封面失败：{}", e))?;
    Ok(filename)
}

/// Import an image as a 16:10 cover (center cropped, 960x600 JPEG).
pub fn import_cover(data_dir: &Path, game_id: &str, source: &Path) -> Result<String, String> {
    let img = image::open(source).map_err(|e| format!("无法读取图片：{}", e))?;
    save_cover_image(data_dir, game_id, img)
}

/// Import raw uploaded image bytes (PNG / JPEG / WebP, max 10 MB) as a 16:10 cover.
pub fn import_cover_bytes(data_dir: &Path, game_id: &str, bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("没有收到图片数据".to_string());
    }
    if bytes.len() > 10 * 1024 * 1024 {
        return Err("图片过大（上限 10 MB）".to_string());
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("无法识别图片格式：{}", e))?;
    let (w, h) = reader.into_dimensions().map_err(|e| format!("无法读取图片尺寸：{}", e))?;
    if w < 16 || h < 16 {
        return Err("图片尺寸太小（至少 16×16）".to_string());
    }
    if w as u64 * h as u64 > 80_000_000 {
        return Err("图片分辨率过大".to_string());
    }
    let img = image::load_from_memory(bytes).map_err(|e| format!("无法解码图片：{}", e))?;
    save_cover_image(data_dir, game_id, img)
}

/// Remove stored cover files for a game. Only touches files inside `<data_dir>/covers`.
pub fn remove_cover_files(data_dir: &Path, game: &GameEntry) {
    if let Some(cover) = &game.cover {
        if cover.starts_with("icon_") || cover.starts_with("cover_") {
            let _ = fs::remove_file(cover_path(data_dir, cover));
        }
    }
    let _ = fs::remove_file(covers_dir(data_dir).join(format!("icon_{}.png", game.id)));
    let _ = fs::remove_file(covers_dir(data_dir).join(format!("cover_{}.jpg", game.id)));
}

/// Apply a JSON patch to a game entry. Unknown fields are ignored.
pub fn apply_game_patch(game: &mut GameEntry, patch: &Value) {
    if let Some(v) = patch.get("name").and_then(Value::as_str) {
        let name = v.trim();
        if !name.is_empty() {
            game.name = name.chars().take(80).collect();
        }
    }
    if let Some(v) = patch.get("path").and_then(Value::as_str) {
        let p = Path::new(v);
        if p.is_file() {
            let canonical = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            game.path = normalize_display_path(&canonical).to_string_lossy().to_string();
        }
    }
    if let Some(v) = patch.get("args").and_then(Value::as_str) {
        game.args = v.trim().chars().take(1024).collect();
    }
    if let Some(v) = patch.get("working_dir").and_then(Value::as_str) {
        game.working_dir = v.trim().chars().take(512).collect();
    }
    if let Some(v) = patch.get("auto_capture").and_then(Value::as_bool) {
        game.auto_capture = v;
    }
    if let Some(v) = patch.get("run_as_admin").and_then(Value::as_bool) {
        game.run_as_admin = v;
    }
    if let Some(v) = patch.get("profile") {
        if v.is_null() {
            game.profile = None;
        } else if let Some(obj) = v.as_object() {
            let mut p = game.profile.unwrap_or_default();
            for key in ["fps", "max_width", "quality"] {
                if let Some(field) = obj.get(key) {
                    if field.is_null() {
                        match key {
                            "fps" => p.fps = None,
                            "max_width" => p.max_width = None,
                            "quality" => p.quality = None,
                            _ => {}
                        }
                    } else if let Some(n) = field.as_u64() {
                        match key {
                            "fps" => p.fps = Some(n as u32),
                            "max_width" => p.max_width = Some(n as u32),
                            "quality" => p.quality = Some(n as u8),
                            _ => {}
                        }
                    }
                }
            }
            if let Some(field) = obj.get("auto_bitrate") {
                if field.is_null() {
                    p.auto_bitrate = None;
                } else if let Some(b) = field.as_bool() {
                    p.auto_bitrate = Some(b);
                }
            }
            let p = p.sanitize();
            game.profile = if p.is_empty() { None } else { Some(p) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_crop_target_sizes() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("cover-{}", Uuid::new_v4()));
        ensure_dirs(&dir).unwrap();
        let src = dir.join("src.png");
        let img = image::RgbaImage::from_pixel(400, 400, image::Rgba([120, 80, 220, 255]));
        img.save(&src).unwrap();
        let name = import_cover(&dir, "abc", &src).unwrap();
        assert_eq!(name, "cover_abc.jpg");
        let out = image::open(covers_dir(&dir).join(&name)).unwrap();
        assert_eq!((out.width(), out.height()), (960, 600));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cover_bytes_upload_crops_to_960x600() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(format!("cover-bytes-{}", Uuid::new_v4()));
        ensure_dirs(&dir).unwrap();
        let img = image::RgbImage::from_pixel(640, 640, image::Rgb([30, 120, 220]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let name = import_cover_bytes(&dir, "xyz", &png).unwrap();
        assert_eq!(name, "cover_xyz.jpg");
        let out = image::open(covers_dir(&dir).join(&name)).unwrap();
        assert_eq!((out.width(), out.height()), (960, 600));
        assert!(import_cover_bytes(&dir, "xyz", b"not an image").is_err());
        assert!(import_cover_bytes(&dir, "xyz", &[]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn game_patch_handles_profile_and_admin_flag() {
        let mut game = GameEntry {
            id: "g1".into(),
            name: "Test".into(),
            path: "C:\\test.exe".into(),
            args: String::new(),
            working_dir: String::new(),
            cover: None,
            created_at: 0,
            last_played: None,
            play_count: 0,
            auto_capture: true,
            run_as_admin: false,
            profile: None,
        };
        apply_game_patch(&mut game, &serde_json::json!({
            "run_as_admin": true,
            "profile": {"fps": 120, "max_width": 1280, "quality": 68, "auto_bitrate": false}
        }));
        assert!(game.run_as_admin);
        let p: GameProfile = game.profile.expect("profile set");
        assert_eq!(p.fps, Some(120));
        assert_eq!(p.max_width, Some(1280));
        assert_eq!(p.quality, Some(68));
        assert_eq!(p.auto_bitrate, Some(false));
        // Null clears individual profile fields while keeping the rest.
        apply_game_patch(&mut game, &serde_json::json!({"profile": {"fps": 999, "quality": null, "auto_bitrate": null}}));
        let p = game.profile.expect("profile kept");
        assert_eq!(p.fps, Some(120));
        assert_eq!(p.quality, None);
        assert_eq!(p.auto_bitrate, None);
        apply_game_patch(&mut game, &serde_json::json!({"profile": null}));
        assert!(game.profile.is_none());
    }
}