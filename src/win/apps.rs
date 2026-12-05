//! Who is playing sound, who is listening to the mic, and their icons.

use super::sys::wide;
use std::collections::HashMap;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, FILE_FLAGS_AND_ATTRIBUTES};
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Debug)]
pub struct App {
    pub pid: u32,
    /// lower case file name, "chrome.exe"
    pub exe: String,
    pub path: String,
    pub name: String,
}

/// Voice chats: their output is other people talking, never send that back.
pub const VOICE_CHATS: &[&str] = &[
    "discord.exe",
    "discordcanary.exe",
    "discordptb.exe",
    "teamspeak.exe",
    "ts3client_win64.exe",
    "ts3client_win32.exe",
    "skype.exe",
    "zoom.exe",
    "telegram.exe",
    "ms-teams.exe",
    "teams.exe",
    "mumble.exe",
    "element.exe",
    "whatsapp.exe",
    "viber.exe",
    "steamwebhelper.exe",
    "steam.exe",
    "hush.exe",
];

pub fn is_voice_chat(exe: &str) -> bool {
    VOICE_CHATS.contains(&exe)
}

pub fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_lowercase()
}

/// FileDescription from the exe, falls back to the file name.
pub fn pretty_name(path: &str) -> String {
    thread_local! {
        static CACHE: std::cell::RefCell<HashMap<String, String>> = std::cell::RefCell::new(HashMap::new());
    }
    if let Some(n) = CACHE.with(|c| c.borrow().get(path).cloned()) {
        return n;
    }
    let mut name = String::new();
    unsafe {
        let w = wide(path);
        let size = GetFileVersionInfoSizeW(PCWSTR(w.as_ptr()), None);
        if size > 0 {
            let mut data = vec![0u8; size as usize];
            if GetFileVersionInfoW(PCWSTR(w.as_ptr()), None, size, data.as_mut_ptr() as _).is_ok() {
                let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
                let mut len = 0u32;
                // first translation entry, then the description in it
                if VerQueryValueW(data.as_ptr() as _, w!("\\VarFileInfo\\Translation"), &mut p, &mut len).as_bool() && len >= 4 {
                    let t = *(p as *const [u16; 2]);
                    let key = wide(&format!("\\StringFileInfo\\{:04x}{:04x}\\FileDescription", t[0], t[1]));
                    if VerQueryValueW(data.as_ptr() as _, PCWSTR(key.as_ptr()), &mut p, &mut len).as_bool() && len > 1 {
                        let s = std::slice::from_raw_parts(p as *const u16, len as usize);
                        let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                        name = String::from_utf16_lossy(&s[..end]).trim().to_string();
                    }
                }
            }
        }
    }
    if name.is_empty() || name.len() > 40 {
        let f = path.rsplit(['\\', '/']).next().unwrap_or(path);
        let f = f.strip_suffix(".exe").or_else(|| f.strip_suffix(".EXE")).unwrap_or(f);
        let mut c = f.chars();
        name = match c.next() {
            Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
            None => f.to_string(),
        };
    }
    CACHE.with(|c| c.borrow_mut().insert(path.to_string(), name.clone()));
    name
}

/// Apps with an audio session on any output device. `active_only` skips
/// sessions that exist but are silent right now.
pub fn playing(en: &windows::Win32::Media::Audio::IMMDeviceEnumerator, active_only: bool) -> Vec<App> {
    let me = std::process::id();
    let mut out: Vec<App> = Vec::new();
    unsafe {
        let Ok(coll) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..coll.GetCount().unwrap_or(0) {
            let Ok(dev) = coll.Item(i) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(list) = mgr.GetSessionEnumerator() else { continue };
            for j in 0..list.GetCount().unwrap_or(0) {
                let Ok(s) = list.GetSession(j) else { continue };
                let Ok(s2) = s.cast::<IAudioSessionControl2>() else { continue };
                if s2.IsSystemSoundsSession() == S_OK {
                    continue;
                }
                if active_only && s.GetState().map(|st| st != AudioSessionStateActive).unwrap_or(true) {
                    continue;
                }
                let Ok(pid) = s2.GetProcessId() else { continue };
                if pid == 0 || pid == me || out.iter().any(|a| a.pid == pid) {
                    continue;
                }
                let Some(path) = process_path(pid) else { continue };
                let exe = file_name(&path);
                let name = pretty_name(&path);
                out.push(App { pid, exe, path, name });
            }
        }
    }
    out
}

/// Programs Windows says are using the mic right now (the same list the
/// taskbar mic indicator uses).
pub fn mic_users() -> Vec<App> {
    let me = std::env::current_exe().ok().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut out: Vec<App> = Vec::new();
    let base = "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\microphone";
    let in_use = |k: HKEY| -> bool {
        let read = |name: PCWSTR| -> u64 {
            let mut v = 0u64;
            let mut n = 8u32;
            let ok = unsafe { RegQueryValueExW(k, name, None, None, Some(&mut v as *mut u64 as *mut u8), Some(&mut n)) };
            if ok.is_ok() {
                v
            } else {
                u64::MAX
            }
        };
        read(w!("LastUsedTimeStart")) != u64::MAX && read(w!("LastUsedTimeStop")) == 0
    };
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for sub in ["NonPackaged", ""] {
            let path = if sub.is_empty() { base.to_string() } else { format!("{base}\\{sub}") };
            for (name, key) in subkeys(root, &path) {
                if name == "NonPackaged" {
                    unsafe {
                        let _ = RegCloseKey(key);
                    }
                    continue;
                }
                let used = in_use(key);
                unsafe {
                    let _ = RegCloseKey(key);
                }
                if !used {
                    continue;
                }
                if sub == "NonPackaged" {
                    let p = name.replace('#', "\\");
                    if p.to_lowercase() == me {
                        continue;
                    }
                    let exe = file_name(&p);
                    if out.iter().any(|a| a.exe == exe) {
                        continue;
                    }
                    out.push(App { pid: 0, name: pretty_name(&p), exe, path: p });
                } else {
                    // packaged app: "Microsoft.WindowsSoundRecorder_8wekyb3d8bbwe"
                    let short = name.split('_').next().unwrap_or(&name);
                    let short = short.rsplit('.').next().unwrap_or(short).to_string();
                    if out.iter().any(|a| a.name == short) {
                        continue;
                    }
                    out.push(App { pid: 0, exe: name.to_lowercase(), path: String::new(), name: short });
                }
            }
        }
    }
    out
}

fn subkeys(root: HKEY, path: &str) -> Vec<(String, HKEY)> {
    let mut v = Vec::new();
    unsafe {
        let mut k = HKEY::default();
        let p = wide(path);
        if RegOpenKeyExW(root, PCWSTR(p.as_ptr()), None, KEY_READ, &mut k).is_err() {
            return v;
        }
        let mut i = 0;
        loop {
            let mut buf = [0u16; 512];
            let mut n = buf.len() as u32;
            if RegEnumKeyExW(k, i, Some(PWSTR(buf.as_mut_ptr())), &mut n, None, None, None, None).is_err() {
                break;
            }
            i += 1;
            let name = String::from_utf16_lossy(&buf[..n as usize]);
            let mut sk = HKEY::default();
            let sp = wide(&name);
            if RegOpenKeyExW(k, PCWSTR(sp.as_ptr()), None, KEY_READ, &mut sk).is_ok() {
                v.push((name, sk));
            }
        }
        let _ = RegCloseKey(k);
    }
    v
}

/// Shell icon of a file, as straight RGBA.
pub fn icon_rgba(path: &str, large: bool) -> Option<(u32, u32, Vec<u8>)> {
    if path.is_empty() {
        return None;
    }
    unsafe {
        let mut info = SHFILEINFOW::default();
        let w = wide(path);
        let flags = SHGFI_ICON | if large { SHGFI_LARGEICON } else { SHGFI_SMALLICON };
        let r = SHGetFileInfoW(PCWSTR(w.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(0), Some(&mut info), std::mem::size_of::<SHFILEINFOW>() as u32, flags);
        if r == 0 || info.hIcon.is_invalid() {
            return None;
        }
        let out = hicon_rgba(info.hIcon);
        let _ = DestroyIcon(info.hIcon);
        out
    }
}

unsafe fn hicon_rgba(icon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    let mut ii = ICONINFO::default();
    GetIconInfo(icon, &mut ii).ok()?;
    let mut bm = BITMAP::default();
    let src = if ii.hbmColor.is_invalid() { ii.hbmMask } else { ii.hbmColor };
    GetObjectW(src.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _));
    let (w, h) = (bm.bmWidth.max(1) as u32, bm.bmHeight.max(1) as u32);
    let dc = GetDC(None);
    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut px = vec![0u8; (w * h * 4) as usize];
    let ok = !ii.hbmColor.is_invalid() && GetDIBits(dc, ii.hbmColor, 0, h, Some(px.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS) != 0;
    if ok && !px.chunks_exact(4).any(|p| p[3] != 0) {
        // old style icon without alpha: take it from the mask
        let mut mask = vec![0u8; (w * h * 4) as usize];
        GetDIBits(dc, ii.hbmMask, 0, h, Some(mask.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS);
        for (p, m) in px.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
            p[3] = if m[0] == 0 { 255 } else { 0 };
        }
    }
    ReleaseDC(None, dc);
    let _ = DeleteObject(ii.hbmMask.into());
    if !ii.hbmColor.is_invalid() {
        let _ = DeleteObject(ii.hbmColor.into());
    }
    if !ok {
        return None;
    }
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    Some((w, h, px))
}

/// 32 bit premultiplied bitmap for a menu item.
pub fn menu_bitmap(rgba: &(u32, u32, Vec<u8>)) -> Option<HBITMAP> {
    let (w, h, px) = rgba;
    unsafe {
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: *w as i32,
                biHeight: -(*h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, px.len());
        for (d, s) in dst.chunks_exact_mut(4).zip(px.chunks_exact(4)) {
            let a = s[3] as u32;
            d[0] = (s[2] as u32 * a / 255) as u8;
            d[1] = (s[1] as u32 * a / 255) as u8;
            d[2] = (s[0] as u32 * a / 255) as u8;
            d[3] = s[3];
        }
        Some(bmp)
    }
}
