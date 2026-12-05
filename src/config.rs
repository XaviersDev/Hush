use crate::keys::{Binding, ACTIONS, MOD_ALT, MOD_CTRL};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    All,
    Default,
    Device(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Overlay {
    pub enabled: bool,
    pub style: usize,
    /// 0 none, 1 left, 2 right, 3 middle
    pub click: u8,
    /// 0 always, 1 only muted, 2 only live
    pub show_when: u8,
    pub locked: bool,
    pub opacity: f32,
    pub hide_capture: bool,
    pub placed: bool,
    pub x: i32,
    pub y: i32,
    pub size: i32,
    /// monitor the overlay was placed on, and its center as a share of that
    /// monitor, so a game switching resolution doesn't lose the spot
    pub monitor: String,
    pub fx: f32,
    pub fy: f32,
}

impl Default for Overlay {
    fn default() -> Self {
        Self {
            enabled: true,
            style: 3,
            click: 1,
            show_when: 0,
            locked: false,
            opacity: 1.0,
            hide_capture: false,
            placed: false,
            x: 0,
            y: 0,
            size: 0,
            monitor: String::new(),
            fx: -1.0,
            fy: -1.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Sound {
    pub voice_on: bool,
    /// preset index, -1 when tuned by hand
    pub preset: i32,
    pub pitch: f32,
    pub formant: f32,
    pub breath: f32,
    pub tone: f32,
    pub fx: u8,
    pub monitor: bool,
    pub apps_on: bool,
    /// 0 picked apps, 1 everything except voice chats
    pub apps_mode: u8,
    /// lower case exe names
    pub apps: Vec<String>,
    pub apps_vol: f32,
    /// make CABLE Output the Windows default mic while active
    pub make_default: bool,
    /// default mic before we switched it, restored later
    pub prev_mic: String,
    pub switched: bool,
}

impl Default for Sound {
    fn default() -> Self {
        let p = crate::voice::preset(0);
        Self {
            voice_on: false,
            preset: 0,
            pitch: p.pitch,
            formant: p.formant,
            breath: p.breath,
            tone: p.tone,
            fx: 0,
            monitor: false,
            apps_on: false,
            apps_mode: 0,
            apps: Vec::new(),
            apps_vol: 0.7,
            make_default: true,
            prev_mic: String::new(),
            switched: false,
        }
    }
}

impl Sound {
    pub fn params(&self) -> crate::voice::Params {
        use crate::voice::Fx;
        crate::voice::Params {
            pitch: self.pitch,
            formant: self.formant,
            breath: self.breath,
            tone: self.tone,
            fx: match self.fx {
                1 => Fx::Robot,
                2 => Fx::Demon,
                3 => Fx::Radio,
                _ => Fx::None,
            },
        }
    }
}

/// Older configs have fewer actions, pad instead of throwing the file away.
fn de_keys<'de, D: serde::Deserializer<'de>>(d: D) -> Result<[Option<Binding>; ACTIONS], D::Error> {
    let v: Vec<Option<Binding>> = Vec::deserialize(d)?;
    let mut out = [None; ACTIONS];
    for (o, b) in out.iter_mut().zip(v) {
        *o = b;
    }
    Ok(out)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub target: Target,
    pub overlay: Overlay,
    #[serde(deserialize_with = "de_keys")]
    pub keys: [Option<Binding>; ACTIONS],
    pub autostart: bool,
    pub sound: bool,
    /// 0 toggles mic, 1 opens window
    pub tray_click: u8,
    /// 0 badge, 1 glyph
    pub tray_style: u8,
    pub hold_state: bool,
    pub tray_hint_shown: bool,
    /// empty = follow Windows
    pub lang: String,
    pub studio: Sound,
}

impl Default for Config {
    fn default() -> Self {
        let mut keys = [None; ACTIONS];
        keys[0] = Some(Binding { mods: MOD_CTRL | MOD_ALT, vk: b'M' as u16 });
        Self {
            target: Target::All,
            overlay: Overlay::default(),
            keys,
            autostart: true,
            sound: true,
            tray_click: 0,
            tray_style: 0,
            hold_state: false,
            tray_hint_shown: false,
            lang: String::new(),
            studio: Sound::default(),
        }
    }
}

fn dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Hush")
}

pub fn load() -> Config {
    let path = dir().join("config.json");
    match std::fs::read_to_string(&path) {
        Ok(s) => {
            let mut c: Config = serde_json::from_str(&s).unwrap_or_default();
            c.overlay.style %= crate::icons::STYLE_COUNT;
            c.overlay.opacity = c.overlay.opacity.clamp(0.2, 1.0);
            c.overlay.click = c.overlay.click.min(3);
            c.overlay.show_when = c.overlay.show_when.min(2);
            let v = &mut c.studio;
            v.pitch = v.pitch.clamp(-12.0, 12.0);
            v.formant = v.formant.clamp(-8.0, 8.0);
            v.breath = v.breath.clamp(0.0, 1.0);
            v.tone = v.tone.clamp(-1.0, 1.0);
            v.apps_vol = v.apps_vol.clamp(0.0, 2.0);
            v.apps_mode = v.apps_mode.min(1);
            c
        }
        Err(_) => Config::default(),
    }
}

pub fn save(c: &Config) {
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    let tmp = d.join("config.json.tmp");
    if let Ok(s) = serde_json::to_string_pretty(c) {
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, d.join("config.json"));
        }
    }
}
