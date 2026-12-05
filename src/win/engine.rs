//! Virtual mic: real mic -> voice changer -> + app sound -> VB-CABLE.
//! Runs on its own thread with its own COM apartment.

use super::apps;
use super::sys::{post, WM_ENGINE};
use crate::voice::{Params, Voice};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Devices::FunctionDiscovery::*;
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_BLOB;

const RATE: u32 = 48000;

/// HUSH_LOG=path writes engine notes there, for testing.
fn log(msg: &str) {
    if let Some(p) = std::env::var_os("HUSH_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{msg}");
        }
    }
}
/// 10 ms
const CHUNK: usize = 480;
/// returned by the loop when it should reopen right away
const RESTART: HRESULT = HRESULT(0x8000_000A_u32 as i32);

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub voice_on: bool,
    pub voice: Params,
    pub apps_on: bool,
    /// 0 picked apps, 1 everything except voice chats
    pub apps_mode: u8,
    pub apps: Vec<String>,
    pub apps_vol: f32,
    pub monitor: bool,
    pub muted: bool,
    /// real mic id, None picks one
    pub source: Option<String>,
}

impl Settings {
    pub fn active(&self) -> bool {
        self.voice_on || self.apps_on
    }
}

struct Shared {
    settings: Mutex<Settings>,
    version: AtomicU64,
    stop: AtomicBool,
    /// mic and app levels for the UI, 0..1000
    mic_level: AtomicU32,
    app_level: AtomicU32,
    running: AtomicBool,
}

pub struct Engine {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Engine {
    pub fn new(s: Settings) -> Self {
        Engine {
            shared: Arc::new(Shared {
                settings: Mutex::new(s),
                version: AtomicU64::new(1),
                stop: AtomicBool::new(false),
                mic_level: AtomicU32::new(0),
                app_level: AtomicU32::new(0),
                running: AtomicBool::new(false),
            }),
            thread: None,
        }
    }

    pub fn update(&mut self, s: Settings) {
        let active = s.active();
        {
            let mut cur = self.shared.settings.lock().unwrap();
            if *cur != s {
                *cur = s;
                self.shared.version.fetch_add(1, Ordering::SeqCst);
            }
        }
        if active && self.thread.is_none() {
            self.start();
        } else if !active && self.thread.is_some() {
            self.stop();
        }
    }

    /// Devices changed: rebuild streams.
    pub fn restart(&mut self) {
        if self.thread.is_some() {
            self.stop();
            self.start();
        }
    }

    pub fn running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub fn levels(&self) -> (f32, f32) {
        (
            self.shared.mic_level.load(Ordering::Relaxed) as f32 / 1000.0,
            self.shared.app_level.load(Ordering::Relaxed) as f32 / 1000.0,
        )
    }

    fn start(&mut self) {
        self.shared.stop.store(false, Ordering::SeqCst);
        let sh = self.shared.clone();
        self.thread = std::thread::Builder::new()
            .name("engine".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let _ = AvSet::enter();
                }
                while !sh.stop.load(Ordering::SeqCst) {
                    let r = run(&sh);
                    log(&format!("engine loop ended: {r:?}"));
                    sh.running.store(false, Ordering::SeqCst);
                    post(WM_ENGINE, 0, 0);
                    if r.is_ok() || sh.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if r.as_ref().err().map(|e| e.code()) == Some(RESTART) {
                        continue;
                    }
                    // device went away or is not there yet, try again soon
                    for _ in 0..20 {
                        if sh.stop.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                unsafe { CoUninitialize() };
            })
            .ok();
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.shared.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pro Audio thread priority, if available.
struct AvSet;

impl AvSet {
    unsafe fn enter() -> Option<()> {
        windows::core::link!("avrt.dll" "system" fn AvSetMmThreadCharacteristicsW(task: PCWSTR, index: *mut u32) -> HANDLE);
        let mut i = 0u32;
        let h = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut i);
        if h.is_invalid() {
            None
        } else {
            Some(())
        }
    }
}

// ---------- devices ----------

pub struct Endpoint {
    pub id: String,
    pub name: String,
}

fn ep_name(d: &IMMDevice) -> String {
    unsafe {
        let Ok(st) = d.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(v) = st.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        let inner = &v.Anonymous.Anonymous;
        if inner.vt == windows::Win32::System::Variant::VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
            inner.Anonymous.pwszVal.to_string().unwrap_or_default()
        } else {
            String::new()
        }
    }
}

fn ep_id(d: &IMMDevice) -> Option<String> {
    unsafe {
        let p = d.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

pub fn endpoints(en: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<Endpoint> {
    let mut v = Vec::new();
    unsafe {
        let Ok(c) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { return v };
        for i in 0..c.GetCount().unwrap_or(0) {
            let Ok(d) = c.Item(i) else { continue };
            if let Some(id) = ep_id(&d) {
                v.push(Endpoint { id, name: ep_name(&d) });
            }
        }
    }
    v
}

/// VB-CABLE endpoints. Older packs name them "CABLE Input/Output",
/// newer ones "Speakers/Microphone (VB-Audio Virtual Cable)".
fn is_vb_cable(name: &str) -> bool {
    let n = name.to_lowercase().replace('_', " ");
    n.contains("vb-audio virtual cable") || n.starts_with("cable input") || n.starts_with("cable output")
}

pub fn is_cable_in(name: &str) -> bool {
    is_vb_cable(name)
}

pub fn is_cable_out(name: &str) -> bool {
    is_vb_cable(name)
}

/// (cable input render id, cable output capture id)
pub fn find_cable(en: &IMMDeviceEnumerator) -> (Option<String>, Option<String>) {
    let r = endpoints(en, eRender).into_iter().find(|e| is_cable_in(&e.name)).map(|e| e.id);
    let c = endpoints(en, eCapture).into_iter().find(|e| is_cable_out(&e.name)).map(|e| e.id);
    (r, c)
}

pub fn default_id(en: &IMMDeviceEnumerator, flow: EDataFlow) -> Option<String> {
    unsafe { en.GetDefaultAudioEndpoint(flow, eConsole).ok().and_then(|d| ep_id(&d)) }
}

fn device(en: &IMMDeviceEnumerator, id: &str) -> Option<IMMDevice> {
    let w = super::sys::wide(id);
    unsafe { en.GetDevice(PCWSTR(w.as_ptr())).ok() }
}

// ---------- streams ----------

fn format(ch: u16) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // IEEE float
        nChannels: ch,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 4 * ch as u32,
        nBlockAlign: 4 * ch,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

struct Capture {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    event: HANDLE,
    ch: usize,
}

impl Capture {
    unsafe fn open(client: IAudioClient, ch: u16, loopback: bool) -> Result<Self> {
        let fmt = format(ch);
        let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &fmt, None)?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok(Capture { client, cap, event, ch: ch as usize })
    }

    /// Appends mono samples, returns false if the device is gone.
    unsafe fn read(&self, out: &mut Vec<f32>) -> bool {
        loop {
            let n = match self.cap.GetNextPacketSize() {
                Ok(n) => n,
                Err(_) => return false,
            };
            if n == 0 {
                return true;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if self.cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                return false;
            }
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let f = frames as usize;
            if silent || data.is_null() {
                out.extend(std::iter::repeat(0.0).take(f));
            } else {
                let s = std::slice::from_raw_parts(data as *const f32, f * self.ch);
                if self.ch == 1 {
                    out.extend_from_slice(s);
                } else {
                    let k = 1.0 / self.ch as f32;
                    out.extend(s.chunks_exact(self.ch).map(|c| c.iter().sum::<f32>() * k));
                }
            }
            let _ = self.cap.ReleaseBuffer(frames);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

struct Render {
    client: IAudioClient,
    ren: IAudioRenderClient,
    size: u32,
}

impl Render {
    unsafe fn open(dev: &IMMDevice) -> Result<Self> {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let fmt = format(1);
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &fmt, None)?;
        let size = client.GetBufferSize()?;
        let ren: IAudioRenderClient = client.GetService()?;
        // prime with a little silence so the first writes don't underrun
        if let Ok(p) = ren.GetBuffer(CHUNK as u32 * 2) {
            std::ptr::write_bytes(p, 0, CHUNK * 2 * 4);
            let _ = ren.ReleaseBuffer(CHUNK as u32 * 2, 0);
        }
        client.Start()?;
        Ok(Render { client, ren, size })
    }

    unsafe fn queued(&self) -> Option<usize> {
        self.client.GetCurrentPadding().ok().map(|p| p as usize)
    }

    /// Writes as much as fits, returns false if the device is gone.
    unsafe fn write(&self, x: &[f32]) -> bool {
        let Some(pad) = self.queued() else { return false };
        let room = (self.size as usize).saturating_sub(pad).min(x.len());
        if room == 0 {
            return true;
        }
        match self.ren.GetBuffer(room as u32) {
            Ok(p) => {
                std::ptr::copy_nonoverlapping(x.as_ptr(), p as *mut f32, room);
                self.ren.ReleaseBuffer(room as u32, 0).is_ok()
            }
            Err(_) => false,
        }
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

// ---------- per process loopback (Windows 10 2004+) ----------

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated(HANDLE);

impl IAgileObject_Impl for Activated_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        unsafe {
            let _ = SetEvent(self.0);
        }
        Ok(())
    }
}

unsafe fn process_loopback(pid: u32) -> Result<Capture> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let mut pv = PROPVARIANT::default();
    {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &mut params as *mut _ as *mut u8,
        };
    }
    let done = CreateEventW(None, true, false, None)?;
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
    let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&pv as *const PROPVARIANT), &handler);
    // the blob points at our stack, don't let PROPVARIANT try to free it
    std::mem::forget(pv);
    let op = match op {
        Ok(op) => op,
        Err(e) => {
            let _ = CloseHandle(done);
            return Err(e);
        }
    };
    let w = WaitForSingleObject(done, 3000);
    let _ = CloseHandle(done);
    if w != WAIT_OBJECT_0 {
        return Err(E_FAIL.into());
    }
    let mut hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    op.GetActivateResult(&mut hr, &mut unk)?;
    hr.ok()?;
    let client: IAudioClient = unk.ok_or(Error::from(E_FAIL))?.cast()?;
    Capture::open(client, 2, true)
}

// ---------- the loop ----------

struct Ring {
    buf: Vec<f32>,
}

impl Ring {
    fn take(&mut self, n: usize, out: &mut [f32], gain: f32) {
        let k = n.min(self.buf.len());
        for (o, s) in out.iter_mut().zip(self.buf.drain(..k)) {
            *o += s * gain;
        }
    }

    /// Keeps the backlog short when clocks drift apart.
    fn trim(&mut self, keep: usize) {
        if self.buf.len() > keep * 2 {
            let cut = self.buf.len() - keep;
            self.buf.drain(..cut);
        }
    }
}

fn level(x: &[f32]) -> u32 {
    let p = x.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    (p.min(1.0) * 1000.0) as u32
}

fn run(sh: &Shared) -> Result<()> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let (cable_in, cable_out) = find_cable(&en);
        let cable_in = cable_in.ok_or(Error::from(E_FAIL))?;
        let out = Render::open(&device(&en, &cable_in).ok_or(Error::from(E_FAIL))?)?;

        let mut s = sh.settings.lock().unwrap().clone();
        let mut ver = sh.version.load(Ordering::SeqCst);

        // the real mic: the one picked, else the default if it isn't the cable
        let caps = endpoints(&en, eCapture);
        let real = |id: &String| Some(id) != cable_out.as_ref() && caps.iter().any(|c| &c.id == id && !is_cable_out(&c.name));
        let src = s
            .source
            .clone()
            .filter(|id| real(id))
            .or_else(|| default_id(&en, eCapture).filter(|id| real(id)))
            .or_else(|| caps.iter().find(|c| real(&c.id)).map(|c| c.id.clone()));
        log(&format!("cable in {cable_in}, out {cable_out:?}, mic {src:?}"));
        for c in &caps {
            log(&format!("  capture {} = {}", c.name, c.id));
        }
        let mic = match &src {
            Some(id) => match device(&en, id) {
                Some(d) => match Capture::open(d.Activate(CLSCTX_ALL, None)?, 1, false) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        log(&format!("mic open failed: {e:?}"));
                        None
                    }
                },
                None => None,
            },
            None => None,
        };

        let mut voice = Voice::new(s.voice);
        let mut monitor: Option<Render> = None;
        let open_monitor = |en: &IMMDeviceEnumerator| -> Option<Render> {
            let id = default_id(en, eRender)?;
            if id == cable_in {
                return None;
            }
            Render::open(&device(en, &id)?).ok()
        };
        if s.monitor && s.voice_on {
            monitor = open_monitor(&en);
        }

        let mut loops: HashMap<u32, (Capture, Ring)> = HashMap::new();
        let mut failed: HashMap<u32, Instant> = HashMap::new();
        let mut last_scan = Instant::now() - Duration::from_secs(10);

        let mut micbuf: Vec<f32> = Vec::with_capacity(4800);
        let mut work: Vec<f32> = vec![0.0; CHUNK];
        let mut appbuf: Vec<f32> = Vec::new();
        let mut tick = Instant::now();
        sh.running.store(true, Ordering::SeqCst);
        post(WM_ENGINE, 1, 0);

        while !sh.stop.load(Ordering::SeqCst) {
            match &mic {
                Some(m) => {
                    WaitForSingleObject(m.event, 20);
                }
                None => std::thread::sleep(Duration::from_millis(10)),
            }

            let v = sh.version.load(Ordering::SeqCst);
            if v != ver {
                ver = v;
                let n = sh.settings.lock().unwrap().clone();
                if n.voice != s.voice {
                    voice.set(n.voice);
                }
                let want_mon = n.monitor && n.voice_on;
                if want_mon && monitor.is_none() {
                    monitor = open_monitor(&en);
                } else if !want_mon {
                    monitor = None;
                }
                if n.source != s.source {
                    return Err(RESTART.into()); // reopen with the new mic
                }
                if n.apps != s.apps || n.apps_mode != s.apps_mode || !n.apps_on {
                    loops.clear();
                    last_scan = Instant::now() - Duration::from_secs(10);
                }
                s = n;
            }

            // which apps to listen to
            if s.apps_on && last_scan.elapsed() > Duration::from_millis(1500) {
                last_scan = Instant::now();
                let now = apps::playing(&en, false);
                let wanted: Vec<u32> = now
                    .iter()
                    .filter(|a| if s.apps_mode == 1 { !apps::is_voice_chat(&a.exe) } else { s.apps.iter().any(|x| *x == a.exe) })
                    .map(|a| a.pid)
                    .collect();
                loops.retain(|pid, _| wanted.contains(pid));
                for pid in wanted {
                    if loops.contains_key(&pid) || failed.get(&pid).is_some_and(|t| t.elapsed() < Duration::from_secs(15)) {
                        continue;
                    }
                    match process_loopback(pid) {
                        Ok(c) => {
                            loops.insert(pid, (c, Ring { buf: Vec::new() }));
                        }
                        Err(e) => {
                            log(&format!("loopback {pid} failed: {e:?}"));
                            failed.insert(pid, Instant::now());
                        }
                    }
                }
            }

            // mic in
            let before = micbuf.len();
            if let Some(m) = &mic {
                if !m.read(&mut micbuf) {
                    return Err(AUDCLNT_E_DEVICE_INVALIDATED.into());
                }
            } else {
                // no mic: run on the clock
                let due = (tick.elapsed().as_secs_f64() * RATE as f64) as usize;
                if due >= CHUNK {
                    micbuf.extend(std::iter::repeat(0.0).take(due));
                    tick = Instant::now();
                }
            }
            if micbuf.len() == before {
                continue;
            }

            // app sound in
            let mut gone = Vec::new();
            for (pid, (c, r)) in loops.iter_mut() {
                if !c.read(&mut r.buf) {
                    gone.push(*pid);
                }
                r.trim(CHUNK * 6);
            }
            for p in gone {
                loops.remove(&p);
            }

            // process whole chunks
            while micbuf.len() >= CHUNK {
                work.copy_from_slice(&micbuf[..CHUNK]);
                micbuf.drain(..CHUNK);
                sh.mic_level.store(level(&work), Ordering::Relaxed);
                if s.voice_on {
                    voice.process(&mut work);
                }
                if let Some(mon) = &monitor {
                    if !mon.write(&work) {
                        monitor = None;
                    }
                }
                appbuf.clear();
                appbuf.resize(CHUNK, 0.0);
                if s.apps_on {
                    for (_, r) in loops.values_mut() {
                        r.take(CHUNK, &mut appbuf, s.apps_vol);
                    }
                }
                sh.app_level.store(level(&appbuf), Ordering::Relaxed);
                for (w, a) in work.iter_mut().zip(&appbuf) {
                    let x = *w + a;
                    // soft clip so loud games don't crackle
                    *w = if x.abs() > 0.9 { x.signum() * (0.9 + (x.abs() - 0.9).tanh() * 0.1) } else { x };
                }
                if s.muted {
                    work.fill(0.0);
                }
                // keep the cable around 40 ms ahead, drop if it runs away
                match out.queued() {
                    Some(q) if q > CHUNK * 12 => {}
                    Some(q) => {
                        if q < CHUNK / 2 {
                            let pad = [0.0f32; CHUNK];
                            out.write(&pad);
                        }
                        if !out.write(&work) {
                            return Err(AUDCLNT_E_DEVICE_INVALIDATED.into());
                        }
                    }
                    None => return Err(AUDCLNT_E_DEVICE_INVALIDATED.into()),
                }
            }
        }
        Ok(())
    }
}
