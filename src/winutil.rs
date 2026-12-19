//! Windows-specific helpers: windows/monitors, launching games, focus and icon extraction.

use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use windows::core::{Owned, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DeleteDC, DeleteObject, DIB_RGB_COLORS,
    GetDIBits, GetMonitorInfoW, GetObjectW, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Shell::{
    ShellExecuteW, SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, DestroyIcon, GetForegroundWindow, GetIconInfo, GetSystemMetrics, GetWindowRect,
    GetWindowThreadProcessId, ICONINFO, IsIconic, IsWindow, SetForegroundWindow, ShowWindow,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE, SW_SHOWNORMAL,
};
use windows_capture::monitor::Monitor;
use windows_capture::window::Window;

use crate::models::{CaptureTarget, MonitorInfo, WindowInfo};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RectPhys {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetGeometry {
    pub rect: RectPhys,
    pub hwnd: Option<isize>,
    pub monitor: Option<String>,
    pub label: String,
}

pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pcwstr(buf: &[u16]) -> PCWSTR {
    PCWSTR(buf.as_ptr())
}

fn is_cloaked(raw: isize) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd(raw),
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
        )
    }
    .is_ok();
    ok && cloaked != 0
}

/// Visible, top-level, non-cloaked windows that are reasonable capture candidates.
pub fn list_windows() -> Vec<WindowInfo> {
    let own_pid = std::process::id();
    let mut out = Vec::new();
    let Ok(windows) = Window::enumerate() else {
        return out;
    };
    for w in windows {
        let raw = w.as_raw_hwnd() as isize;
        if raw == 0 || is_cloaked(raw) {
            continue;
        }
        let Ok(title) = w.title() else { continue };
        let title = title.trim().to_string();
        if title.is_empty() || title == "Program Manager" || title == "Windows Input Experience" {
            continue;
        }
        let Ok(pid) = w.process_id() else { continue };
        if pid == own_pid {
            continue;
        }
        let Some(rect) = window_geometry(raw) else {
            continue;
        };
        if rect.width < 160 || rect.height < 120 {
            continue;
        }
        let process_name = w.process_name().unwrap_or_default();
        out.push(WindowInfo {
            hwnd: raw as i64,
            title,
            pid,
            process_name,
            width: rect.width,
            height: rect.height,
        });
    }
    // Bigger windows first; stable order helps the dropdown stay still between refreshes.
    out.sort_by(|a, b| {
        (b.width.saturating_mul(b.height))
            .cmp(&(a.width.saturating_mul(a.height)))
            .then_with(|| a.title.cmp(&b.title))
    });
    out
}

pub fn window_geometry(raw: isize) -> Option<RectPhys> {
    let h = hwnd(raw);
    if !unsafe { IsWindow(Some(h)) }.as_bool() {
        return None;
    }
    let mut rect = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if !dwm_ok || rect.right <= rect.left || rect.bottom <= rect.top {
        if unsafe { GetWindowRect(h, &mut rect) }.is_err() {
            return None;
        }
    }
    let width = (rect.right - rect.left).max(0) as u32;
    let height = (rect.bottom - rect.top).max(0) as u32;
    if width == 0 || height == 0 || rect.left <= -30000 || rect.top <= -30000 {
        return None;
    }
    Some(RectPhys {
        left: rect.left,
        top: rect.top,
        width,
        height,
    })
}

fn monitor_rect(monitor: &Monitor) -> Option<RectPhys> {
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let ok = unsafe {
        GetMonitorInfoW(
            windows::Win32::Graphics::Gdi::HMONITOR(monitor.as_raw_hmonitor()),
            (&raw mut info).cast::<MONITORINFO>(),
        )
    }
    .as_bool();
    if !ok {
        return None;
    }
    let r = info.monitorInfo.rcMonitor;
    let width = (r.right - r.left).max(0) as u32;
    let height = (r.bottom - r.top).max(0) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    Some(RectPhys {
        left: r.left,
        top: r.top,
        width,
        height,
    })
}

/// Monitors ordered with the primary display first.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let primary_id = Monitor::primary().ok().and_then(|m| m.device_name().ok());
    let mut out = Vec::new();
    let Ok(monitors) = Monitor::enumerate() else {
        return out;
    };
    for m in monitors {
        let Ok(device) = m.device_name() else { continue };
        let name = m.name().unwrap_or_default();
        let width = m.width().unwrap_or(0);
        let height = m.height().unwrap_or(0);
        let primary = primary_id.as_deref() == Some(device.as_str());
        out.push(MonitorInfo {
            id: device,
            name,
            width,
            height,
            primary,
        });
    }
    out.sort_by(|a, b| b.primary.cmp(&a.primary).then_with(|| a.id.cmp(&b.id)));
    out
}

pub fn primary_monitor_info() -> Option<MonitorInfo> {
    let monitors = list_monitors();
    monitors
        .iter()
        .find(|m| m.primary)
        .cloned()
        .or_else(|| monitors.into_iter().next())
}

pub fn geometry_for_target(target: &CaptureTarget) -> Option<TargetGeometry> {
    match target {
        CaptureTarget::Monitor { device } => {
            let monitors = Monitor::enumerate().ok()?;
            for m in monitors {
                if m.device_name().ok().as_deref() == Some(device.as_str()) {
                    let rect = monitor_rect(&m)?;
                    let friendly = m.name().unwrap_or_default();
                    let label = if friendly.trim().is_empty() {
                        format!("显示器 {}×{}", rect.width, rect.height)
                    } else {
                        format!("{} · {}×{}", friendly.trim(), rect.width, rect.height)
                    };
                    return Some(TargetGeometry {
                        rect,
                        hwnd: None,
                        monitor: Some(device.clone()),
                        label,
                    });
                }
            }
            None
        }
        CaptureTarget::Window { hwnd: raw, title, .. } => {
            let rect = window_geometry(*raw as isize)?;
            Some(TargetGeometry {
                rect,
                hwnd: Some(*raw as isize),
                monitor: None,
                label: title.clone(),
            })
        }
    }
}

pub fn virtual_screen() -> RectPhys {
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
        RectPhys {
            left,
            top,
            width,
            height,
        }
    }
}

/// Bring a window to foreground. Returns true when it is now the foreground window.
pub fn ensure_foreground(raw: isize) -> bool {
    let h = hwnd(raw);
    unsafe {
        if !IsWindow(Some(h)).as_bool() {
            return false;
        }
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        if GetForegroundWindow() == h {
            return true;
        }

        let cur_tid = GetCurrentThreadId();
        let fg = GetForegroundWindow();
        let fg_tid = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let target_tid = GetWindowThreadProcessId(h, None);

        let mut attached_fg = false;
        let mut attached_target = false;
        if fg_tid != 0 && fg_tid != cur_tid {
            attached_fg = AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        }
        if target_tid != 0 && target_tid != cur_tid && target_tid != fg_tid {
            attached_target = AttachThreadInput(cur_tid, target_tid, true).as_bool();
        }

        let _ = BringWindowToTop(h);
        let ok = SetForegroundWindow(h).as_bool();

        if attached_target {
            let _ = AttachThreadInput(cur_tid, target_tid, false);
        }
        if attached_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
        ok || GetForegroundWindow() == h
    }
}

pub fn is_foreground(raw: isize) -> bool {
    unsafe { GetForegroundWindow() == hwnd(raw) }
}

pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let owned = Owned::new(handle);
                let _ = &owned;
                true
            }
            Err(_) => false,
        }
    }
}

pub fn terminate_process(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let mut cmd = Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW);
    match cmd.output() {
        Ok(out) => out.status.success(),
        Err(_) => false,
    }
}

#[derive(Clone, Debug)]
pub struct LaunchedProcess {
    pub pid: Option<u32>,
    pub exe_name: String,
}

/// Start a game executable, script or shortcut.
pub fn launch_process(path: &str, args: &str, working_dir: &str) -> Result<LaunchedProcess, String> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("文件不存在：{}", path));
    }
    if !p.is_file() {
        return Err(format!("不是有效的文件：{}", path));
    }

    let exe_name = p
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = p
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let dir: PathBuf = if working_dir.trim().is_empty() {
        p.parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        PathBuf::from(working_dir.trim())
    };

    let direct = matches!(ext.as_str(), "exe" | "bat" | "cmd" | "com");
    if direct {
        let mut cmd = Command::new(p);
        if !working_dir.trim().is_empty() {
            cmd.current_dir(&dir);
        } else if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                cmd.current_dir(parent);
            }
        }
        let trimmed = args.trim();
        if !trimmed.is_empty() {
            // Pass the argument string through verbatim (Windows command-line rules).
            cmd.raw_arg(trimmed);
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("启动失败：{} ({})", p.display(), e))?;
        return Ok(LaunchedProcess {
            pid: Some(child.id()),
            exe_name,
        });
    }

    // Shortcuts (.lnk), URLs and documents are opened through the shell.
    let file_w = wide(path);
    let params_w = wide(args.trim());
    let dir_w = wide(dir.to_string_lossy().as_ref());
    let op_w = wide("open");
    let result = unsafe {
        ShellExecuteW(
            None,
            pcwstr(&op_w),
            pcwstr(&file_w),
            if args.trim().is_empty() { pcwstr(&params_w) } else { pcwstr(&params_w) },
            pcwstr(&dir_w),
            SW_SHOWNORMAL,
        )
    };
    if (result.0 as isize) <= 32 {
        return Err(format!("系统无法打开该文件（错误码 {}）", result.0 as isize));
    }
    Ok(LaunchedProcess { pid: None, exe_name })
}

/// Pick a freshly appeared window that most likely belongs to the game we just launched.
pub fn find_game_window(
    pid: Option<u32>,
    exe_name: &str,
    baseline: &std::collections::HashSet<i64>,
) -> Option<WindowInfo> {
    let windows = list_windows();
    if let Some(pid) = pid {
        if let Some(w) = windows.iter().find(|w| w.pid == pid) {
            return Some(w.clone());
        }
    }
    // The launcher process might have spawned a child with the same executable name.
    if let Some(w) = windows
        .iter()
        .find(|w| !baseline.contains(&w.hwnd) && w.process_name.eq_ignore_ascii_case(exe_name))
    {
        return Some(w.clone());
    }
    // Fallback for shortcuts / bootstrappers: the first sizeable new top-level window.
    let ignored = ["explorer.exe", "searchhost.exe", "applicationframehost.exe", "textinputhost.exe"];
    windows
        .into_iter()
        .find(|w| {
            !baseline.contains(&w.hwnd)
                && w.width >= 400
                && w.height >= 300
                && !ignored.iter().any(|n| w.process_name.eq_ignore_ascii_case(n))
        })
}

pub fn window_baseline() -> std::collections::HashSet<i64> {
    list_windows().into_iter().map(|w| w.hwnd).collect()
}

/// Extract the large shell icon of a file as tightly packed RGBA pixels.
///
/// The shell icon APIs require COM to be initialized on the calling thread and are not
/// reliable when invoked concurrently from arbitrary worker threads, so each call runs
/// on its own short-lived STA thread.
pub fn extract_icon_rgba(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    static ICON_EXTRACT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let path = path.to_string();
    std::thread::Builder::new()
        .name("luma-icon-extract".to_string())
        .spawn(move || {
            // The shell icon cache is not concurrency-safe across simultaneous callers.
            let _guard = ICON_EXTRACT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let hr = unsafe {
                CoInitializeEx(
                    None,
                    COINIT(COINIT_APARTMENTTHREADED.0 | COINIT_DISABLE_OLE1DDE.0),
                )
            };
            let result = extract_icon_rgba_sta(&path);
            if hr.is_ok() {
                unsafe { CoUninitialize() };
            }
            result
        })
        .ok()?
        .join()
        .ok()
        .flatten()
}

fn extract_icon_rgba_sta(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    let path_w = wide(path);
    let mut shfi: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        SHGetFileInfoW(
            pcwstr(&path_w),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut shfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || shfi.hIcon.is_invalid() {
        return None;
    }
    let hicon = shfi.hIcon;

    let result = (|| -> Option<(u32, u32, Vec<u8>)> {
        let mut info = ICONINFO::default();
        if unsafe { GetIconInfo(hicon, &mut info) }.is_err() {
            return None;
        }
        let cleanup_iconinfo = || {
            unsafe {
                if !info.hbmColor.is_invalid() {
                    let _ = DeleteObject(info.hbmColor.into());
                }
                if !info.hbmMask.is_invalid() {
                    let _ = DeleteObject(info.hbmMask.into());
                }
            }
        };
        if info.hbmColor.is_invalid() {
            cleanup_iconinfo();
            return None;
        }
        let mut bmp = BITMAP::default();
        let got = unsafe {
            GetObjectW(
                info.hbmColor.into(),
                size_of::<BITMAP>() as i32,
                Some(&mut bmp as *mut BITMAP as *mut c_void),
            )
        };
        if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 || bmp.bmWidth > 512 || bmp.bmHeight > 512 {
            cleanup_iconinfo();
            return None;
        }
        let (w, h) = (bmp.bmWidth as u32, bmp.bmHeight as u32);
        let hdc = unsafe { CreateCompatibleDC(None) };
        if hdc.is_invalid() {
            cleanup_iconinfo();
            return None;
        }
        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: bmp.bmWidth,
            biHeight: -bmp.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let lines = unsafe {
            GetDIBits(
                hdc,
                info.hbmColor,
                0,
                h,
                Some(buf.as_mut_ptr() as *mut c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if lines == 0 {
            unsafe {
                let _ = DeleteDC(hdc);
            }
            cleanup_iconinfo();
            return None;
        }

        // Some legacy icons carry no alpha channel: derive it from the AND mask.
        let has_alpha = buf.chunks_exact(4).any(|px| px[3] != 0);
        if !has_alpha && !info.hbmMask.is_invalid() {
            let mut mbmi: BITMAPINFO = unsafe { std::mem::zeroed() };
            mbmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bmp.bmWidth,
                biHeight: -bmp.bmHeight,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            };
            let mut mask = vec![0u8; (w * h * 4) as usize];
            let mlines = unsafe {
                GetDIBits(
                    hdc,
                    info.hbmMask,
                    0,
                    h,
                    Some(mask.as_mut_ptr() as *mut c_void),
                    &mut mbmi,
                    DIB_RGB_COLORS,
                )
            };
            if mlines > 0 {
                for (px, m) in buf.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                    px[3] = if m[0] == 0 && m[1] == 0 && m[2] == 0 { 255 } else { 0 };
                }
            } else {
                for px in buf.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        } else if !has_alpha {
            for px in buf.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }

        // BGRA -> RGBA
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
        }

        unsafe {
            let _ = DeleteDC(hdc);
        }
        cleanup_iconinfo();
        Some((w, h, buf))
    })();

    unsafe {
        let _ = DestroyIcon(hicon);
    }
    result
}

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows-PC".to_string())
}

/// LAN IPv4 candidates, primary route address first.
pub fn lan_ips() -> Vec<String> {
    let mut ips: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if !ips.iter().any(|x| x == &s) {
            ips.push(s);
        }
    };
    if let Ok(ip) = local_ip_address::local_ip() {
        if let std::net::IpAddr::V4(v4) = ip {
            if !v4.is_loopback() && !v4.is_link_local() {
                push(v4.to_string());
            }
        }
    }
    if let Ok(list) = local_ip_address::list_afinet_netifas() {
        let mut extra = Vec::new();
        for (name, ip) in list {
            if let std::net::IpAddr::V4(v4) = ip {
                if v4.is_loopback() || v4.is_link_local() {
                    continue;
                }
                let s = v4.to_string();
                // Prefer private ranges.
                let private = v4.is_private();
                if private {
                    extra.push(s);
                } else {
                    let _ = name;
                }
            }
        }
        extra.sort();
        for s in extra {
            push(s);
        }
    }
    if ips.is_empty() {
        ips.push("127.0.0.1".to_string());
    }
    ips
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_extract_returns_rgba_for_notepad() {
        let path = r"C:\Windows\System32\notepad.exe";
        if !Path::new(path).is_file() {
            return;
        }
        match extract_icon_rgba(path) {
            Some((w, h, rgba)) => {
                eprintln!("icon extracted: {w}x{h}, {} bytes", rgba.len());
                assert!(w > 0 && h > 0);
                assert_eq!(rgba.len(), (w * h * 4) as usize);
                assert!(rgba.chunks_exact(4).any(|px| px[3] > 0), "icon is fully transparent");
            }
            None => panic!("extract_icon_rgba returned None for {path}"),
        }
    }

    #[test]
    fn icon_extract_fixture_exe() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("e2e-fixtures")
            .join("LumaPlayTestGame.exe");
        if !path.is_file() {
            return;
        }
        let p = path.to_string_lossy().to_string();
        match extract_icon_rgba(&p) {
            Some((w, h, rgba)) => eprintln!("fixture icon: {w}x{h}, {} bytes", rgba.len()),
            None => panic!("extract_icon_rgba returned None for fixture exe"),
        }
    }
}

