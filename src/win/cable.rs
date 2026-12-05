#![allow(non_snake_case)]
//! VB-CABLE: download the official package from vb-audio.com and run its
//! setup, plus switching the default Windows mic. Nothing of VB-Audio is
//! shipped with Hush, the user gets it straight from the vendor.

use super::sys::{post, wide, WM_CABLE};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::Urlmon::URLDownloadToFileW;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub const PAGE: &str = "https://vb-audio.com/Cable/";

const URLS: &[&str] = &[
    "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip",
    "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack45.zip",
    "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack43.zip",
];

/// Progress codes posted with WM_CABLE.
pub const ST_DOWNLOAD: usize = 1;
pub const ST_INSTALL: usize = 2;
pub const ST_DONE: usize = 3;
pub const ST_FAILED: usize = 4;
pub const ST_CANCELLED: usize = 5;

static BUSY: AtomicBool = AtomicBool::new(false);

/// Windows likes to make a freshly installed device the default one, so the
/// user suddenly hears nothing. Remember what was default before installing
/// and put it back once the cable shows up.
static BEFORE: std::sync::Mutex<Option<(Option<String>, Option<String>, std::time::Instant)>> = std::sync::Mutex::new(None);

/// (speakers, mic) that were default before the install, for a few minutes.
pub fn defaults_before() -> Option<(Option<String>, Option<String>)> {
    let b = BEFORE.lock().unwrap();
    match &*b {
        Some((o, m, t)) if t.elapsed() < std::time::Duration::from_secs(180) => Some((o.clone(), m.clone())),
        _ => None,
    }
}

fn remember_defaults() {
    unsafe {
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return };
        let o = super::engine::default_id(&en, eRender);
        let m = super::engine::default_id(&en, eCapture);
        *BEFORE.lock().unwrap() = Some((o, m, std::time::Instant::now()));
    }
}

pub fn busy() -> bool {
    BUSY.load(Ordering::SeqCst)
}

pub fn install() {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let st = work();
        BUSY.store(false, Ordering::SeqCst);
        post(WM_CABLE, st, 0);
    });
}

fn work() -> usize {
    let dir = std::env::temp_dir().join("Hush").join("cable");
    let _ = std::fs::remove_dir_all(&dir);
    if std::fs::create_dir_all(&dir).is_err() {
        return ST_FAILED;
    }
    post(WM_CABLE, ST_DOWNLOAD, 0);
    let zip = dir.join("cable.zip");
    let got = URLS.iter().any(|u| unsafe {
        let (wu, wf) = (wide(u), wide(&zip.to_string_lossy()));
        URLDownloadToFileW(None, PCWSTR(wu.as_ptr()), PCWSTR(wf.as_ptr()), 0, None).is_ok()
            && std::fs::metadata(&zip).map(|m| m.len() > 100_000).unwrap_or(false)
    });
    if !got {
        return ST_FAILED;
    }
    if !unzip(&zip, &dir) {
        return ST_FAILED;
    }
    let Some(setup) = find(&dir, "vbcable_setup_x64.exe") else { return ST_FAILED };
    post(WM_CABLE, ST_INSTALL, 0);
    remember_defaults();
    let r = run_elevated(&setup, "-i -h");
    if r == ST_DONE {
        // restart the timer so the window covers the device showing up
        if let Some(b) = BEFORE.lock().unwrap().as_mut() {
            b.2 = std::time::Instant::now();
        }
    }
    r
}

fn hidden(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000) // CREATE_NO_WINDOW
}

fn unzip(zip: &Path, dir: &Path) -> bool {
    // tar ships with Windows 10 1803+, PowerShell covers the rest
    let ok = hidden(std::process::Command::new("tar").arg("-xf").arg(zip).arg("-C").arg(dir))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        return true;
    }
    let script = format!("Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force", zip.display(), dir.display());
    hidden(std::process::Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find(&p, name) {
                return Some(f);
            }
        } else if p.file_name().map(|f| f.to_string_lossy().to_lowercase() == name).unwrap_or(false) {
            return Some(p);
        }
    }
    None
}

fn run_elevated(exe: &Path, args: &str) -> usize {
    unsafe {
        let (we, wa, wd) = (wide(&exe.to_string_lossy()), wide(args), wide(&exe.parent().unwrap_or(exe).to_string_lossy()));
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(we.as_ptr()),
            lpParameters: PCWSTR(wa.as_ptr()),
            lpDirectory: PCWSTR(wd.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(e) = ShellExecuteExW(&mut sei) {
            return if e.code() == ERROR_CANCELLED.to_hresult() { ST_CANCELLED } else { ST_FAILED };
        }
        if !sei.hProcess.is_invalid() {
            WaitForSingleObject(sei.hProcess, 300_000);
            let _ = CloseHandle(sei.hProcess);
        }
        ST_DONE
    }
}

// ---------- default device ----------

#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn GetMixFormat(&self, id: PCWSTR, f: *mut *mut WAVEFORMATEX) -> HRESULT;
    fn GetDeviceFormat(&self, id: PCWSTR, def: i32, f: *mut *mut WAVEFORMATEX) -> HRESULT;
    fn ResetDeviceFormat(&self, id: PCWSTR) -> HRESULT;
    fn SetDeviceFormat(&self, id: PCWSTR, a: *mut WAVEFORMATEX, b: *mut WAVEFORMATEX) -> HRESULT;
    fn GetProcessingPeriod(&self, id: PCWSTR, def: i32, a: *mut i64, b: *mut i64) -> HRESULT;
    fn SetProcessingPeriod(&self, id: PCWSTR, a: *mut i64) -> HRESULT;
    fn GetShareMode(&self, id: PCWSTR, m: *mut std::ffi::c_void) -> HRESULT;
    fn SetShareMode(&self, id: PCWSTR, m: *mut std::ffi::c_void) -> HRESULT;
    fn GetPropertyValue(&self, id: PCWSTR, k: *const std::ffi::c_void, v: *mut std::ffi::c_void) -> HRESULT;
    fn SetPropertyValue(&self, id: PCWSTR, k: *const std::ffi::c_void, v: *mut std::ffi::c_void) -> HRESULT;
    fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
    fn SetEndpointVisibility(&self, id: PCWSTR, visible: i32) -> HRESULT;
}

const CLSID_POLICY: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// Makes a device the default for every role. The same thing the Sound
/// control panel does when you press "Set Default".
pub fn set_default(id: &str) -> bool {
    unsafe {
        let Ok(pc) = CoCreateInstance::<_, IPolicyConfig>(&CLSID_POLICY, None, CLSCTX_ALL) else { return false };
        let w = wide(id);
        let mut ok = true;
        for role in [eConsole, eMultimedia, eCommunications] {
            ok &= pc.SetDefaultEndpoint(PCWSTR(w.as_ptr()), role).is_ok();
        }
        ok
    }
}
