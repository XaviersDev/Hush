//! Voice changer. Mono, 48 kHz, any block size.
//!
//! Chain: high pass, soft gate, Signalsmith pitch and formant shift,
//! tone shaping for the target voice, breath layer, gentle compressor.

use std::f32::consts::PI;

pub const RATE: f32 = 48000.0;

extern "C" {
    fn hush_ss_new(block: i32, interval: i32) -> *mut std::ffi::c_void;
    fn hush_ss_free(p: *mut std::ffi::c_void);
    fn hush_ss_reset(p: *mut std::ffi::c_void);
    fn hush_ss_latency(p: *mut std::ffi::c_void) -> i32;
    fn hush_ss_params(p: *mut std::ffi::c_void, transpose: f32, formant: f32, base_hz: f32);
    fn hush_ss_process(p: *mut std::ffi::c_void, input: *const f32, output: *mut f32, n: i32);
}

struct Shifter(*mut std::ffi::c_void);

unsafe impl Send for Shifter {}

impl Shifter {
    fn new(block: i32, interval: i32) -> Self {
        Shifter(unsafe { hush_ss_new(block, interval) })
    }
}

impl Drop for Shifter {
    fn drop(&mut self) {
        unsafe { hush_ss_free(self.0) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fx {
    None,
    Robot,
    Demon,
    Radio,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    /// semitones
    pub pitch: f32,
    /// formant shift in semitones, on top of pitch compensation
    pub formant: f32,
    /// 0..1, airy layer typical for higher voices
    pub breath: f32,
    /// -1 darker .. 1 brighter
    pub tone: f32,
    pub fx: Fx,
}

pub const PRESET_COUNT: usize = 7;

/// Girl, soft girl, anime, guy, kid, demon, robot
pub fn preset(i: usize) -> Params {
    let p = |pitch, formant, breath, tone, fx| Params { pitch, formant, breath, tone, fx };
    match i {
        0 => p(7.0, 3.0, 0.35, 0.35, Fx::None),
        1 => p(6.0, 2.4, 0.55, 0.15, Fx::None),
        2 => p(10.0, 4.2, 0.30, 0.55, Fx::None),
        3 => p(-6.0, -2.6, 0.0, -0.35, Fx::None),
        4 => p(9.0, 5.0, 0.15, 0.4, Fx::None),
        5 => p(-9.0, -5.0, 0.0, -0.6, Fx::Demon),
        _ => p(0.0, 0.0, 0.0, 0.2, Fx::Robot),
    }
}

// ---------- small DSP parts ----------

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn set(&mut self, b: [f32; 3], a: [f32; 3]) {
        self.b0 = b[0] / a[0];
        self.b1 = b[1] / a[0];
        self.b2 = b[2] / a[0];
        self.a1 = a[1] / a[0];
        self.a2 = a[2] / a[0];
    }

    fn highpass(f: f32, q: f32) -> Self {
        let mut s = Self::default();
        let w = 2.0 * PI * f / RATE;
        let (c, al) = (w.cos(), w.sin() / (2.0 * q));
        s.set([(1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0], [1.0 + al, -2.0 * c, 1.0 - al]);
        s
    }

    fn lowpass(f: f32, q: f32) -> Self {
        let mut s = Self::default();
        let w = 2.0 * PI * f / RATE;
        let (c, al) = (w.cos(), w.sin() / (2.0 * q));
        s.set([(1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0], [1.0 + al, -2.0 * c, 1.0 - al]);
        s
    }

    fn peak(f: f32, q: f32, db: f32) -> Self {
        let mut s = Self::default();
        let a = 10f32.powf(db / 40.0);
        let w = 2.0 * PI * f / RATE;
        let (c, al) = (w.cos(), w.sin() / (2.0 * q));
        s.set([1.0 + al * a, -2.0 * c, 1.0 - al * a], [1.0 + al / a, -2.0 * c, 1.0 - al / a]);
        s
    }

    fn shelf(f: f32, db: f32, high: bool) -> Self {
        let mut s = Self::default();
        let a = 10f32.powf(db / 40.0);
        let w = 2.0 * PI * f / RATE;
        let (c, sn) = (w.cos(), w.sin());
        let al = sn / 2.0 * (2.0f32).sqrt();
        let k = 2.0 * a.sqrt() * al;
        if high {
            s.set(
                [a * ((a + 1.0) + (a - 1.0) * c + k), -2.0 * a * ((a - 1.0) + (a + 1.0) * c), a * ((a + 1.0) + (a - 1.0) * c - k)],
                [(a + 1.0) - (a - 1.0) * c + k, 2.0 * ((a - 1.0) - (a + 1.0) * c), (a + 1.0) - (a - 1.0) * c - k],
            );
        } else {
            s.set(
                [a * ((a + 1.0) - (a - 1.0) * c + k), 2.0 * a * ((a - 1.0) - (a + 1.0) * c), a * ((a + 1.0) - (a - 1.0) * c - k)],
                [(a + 1.0) + (a - 1.0) * c + k, -2.0 * ((a - 1.0) + (a + 1.0) * c), (a + 1.0) + (a - 1.0) * c - k],
            );
        }
        s
    }

    /// keeps the filter state, swaps coefficients
    fn retune(&mut self, other: Biquad) {
        let (z1, z2) = (self.z1, self.z2);
        *self = other;
        self.z1 = z1;
        self.z2 = z2;
    }

    #[inline]
    fn run(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

fn coef(ms: f32) -> f32 {
    (-1.0 / (ms * 0.001 * RATE)).exp()
}

struct Follower {
    att: f32,
    rel: f32,
    v: f32,
}

impl Follower {
    fn new(att_ms: f32, rel_ms: f32) -> Self {
        Self { att: coef(att_ms), rel: coef(rel_ms), v: 0.0 }
    }

    #[inline]
    fn run(&mut self, x: f32) -> f32 {
        let x = x.abs();
        let c = if x > self.v { self.att } else { self.rel };
        self.v = x + c * (self.v - x);
        self.v
    }
}

fn db(x: f32) -> f32 {
    20.0 * x.max(1e-9).log10()
}

fn undb(d: f32) -> f32 {
    10f32.powf(d / 20.0)
}

// ---------- the voice ----------

pub struct Voice {
    params: Params,
    shift: Shifter,
    hp: Biquad,
    // gate
    gate_env: Follower,
    gate_gain: f32,
    // tone
    low: Biquad,
    body: Biquad,
    presence: Biquad,
    air: Biquad,
    // breath layer
    noise: u32,
    breath_bp1: Biquad,
    breath_bp2: Biquad,
    breath_env: Follower,
    // effects
    phase: f32,
    demon_lp: Biquad,
    radio_hp: Biquad,
    radio_lp: Biquad,
    // dynamics
    comp_env: Follower,
    tmp: Vec<f32>,
    latency: usize,
}

impl Voice {
    pub fn new(p: Params) -> Self {
        // 2048 / 512 at 48 kHz: about 50 ms through the shifter, enough
        // resolution for low male voices
        let shift = Shifter::new(2048, 512);
        let latency = unsafe { hush_ss_latency(shift.0) } as usize;
        let mut v = Voice {
            params: p,
            shift,
            hp: Biquad::highpass(85.0, 0.707),
            gate_env: Follower::new(1.0, 80.0),
            gate_gain: 0.0,
            low: Biquad::default(),
            body: Biquad::default(),
            presence: Biquad::default(),
            air: Biquad::default(),
            noise: 0x1234_5678,
            breath_bp1: Biquad::highpass(2800.0, 0.6),
            breath_bp2: Biquad::lowpass(9000.0, 0.6),
            breath_env: Follower::new(8.0, 60.0),
            phase: 0.0,
            demon_lp: Biquad::lowpass(3800.0, 0.707),
            radio_hp: Biquad::highpass(420.0, 0.9),
            radio_lp: Biquad::lowpass(3200.0, 0.9),
            comp_env: Follower::new(3.0, 140.0),
            tmp: Vec::new(),
            latency,
        };
        v.set(p);
        v
    }

    pub fn latency(&self) -> usize {
        self.latency
    }

    pub fn params(&self) -> Params {
        self.params
    }

    pub fn reset(&mut self) {
        unsafe { hush_ss_reset(self.shift.0) }
    }

    pub fn set(&mut self, p: Params) {
        self.params = p;
        let transpose = 2f32.powf(p.pitch / 12.0);
        let formant = 2f32.powf(p.formant / 12.0);
        // a hint about where the speaker's pitch sits helps the formant
        // estimate; 0 lets the shifter guess
        let base = if p.pitch > 0.0 { 120.0 } else if p.pitch < 0.0 { 210.0 } else { 0.0 };
        unsafe { hush_ss_params(self.shift.0, transpose, formant, base) }

        let up = (p.pitch / 12.0).clamp(-1.0, 1.0);
        let t = p.tone;
        // higher voices carry less chest, more presence and air
        self.low.retune(Biquad::shelf(170.0, -4.5 * up.max(0.0) + 3.0 * (-up).max(0.0), false));
        self.body.retune(Biquad::peak(420.0, 1.0, -1.5 * up.max(0.0) + 1.5 * (-up).max(0.0)));
        self.presence.retune(Biquad::peak(3200.0, 0.9, 2.0 * t));
        self.air.retune(Biquad::shelf(8500.0, 3.0 * t, true));
    }

    #[inline]
    fn rand(&mut self) -> f32 {
        let mut x = self.noise;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.noise = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }

    /// Processes in place. Output is delayed by `latency()` samples.
    pub fn process(&mut self, buf: &mut [f32]) {
        let n = buf.len();
        if n == 0 {
            return;
        }
        // input: high pass and a soft gate so room noise doesn't get
        // pitched into hiss
        for x in buf.iter_mut() {
            let y = self.hp.run(*x);
            let e = db(self.gate_env.run(y));
            let target = ((e + 58.0) / 10.0).clamp(0.0, 1.0);
            let c = if target > self.gate_gain { 0.02 } else { 0.0015 };
            self.gate_gain += (target - self.gate_gain) * c;
            *x = y * (0.06 + 0.94 * self.gate_gain);
        }

        let p = self.params;
        if p.pitch != 0.0 || p.formant != 0.0 {
            self.tmp.resize(n, 0.0);
            unsafe { hush_ss_process(self.shift.0, buf.as_ptr(), self.tmp.as_mut_ptr(), n as i32) }
            buf.copy_from_slice(&self.tmp);
        }

        for i in 0..n {
            let mut x = buf[i];
            x = self.low.run(x);
            x = self.body.run(x);
            x = self.presence.run(x);
            x = self.air.run(x);

            if p.breath > 0.0 {
                let env = self.breath_env.run(x);
                let r = self.rand();
                let nz = self.breath_bp2.run(self.breath_bp1.run(r));
                x += nz * env * p.breath * 0.55;
            }

            match p.fx {
                Fx::None => {}
                Fx::Robot => {
                    self.phase = (self.phase + 62.0 / RATE).fract();
                    let m = (2.0 * PI * self.phase).sin();
                    x = x * 0.25 + x * m * 0.95;
                }
                Fx::Demon => {
                    self.phase = (self.phase + 38.0 / RATE).fract();
                    let m = (2.0 * PI * self.phase).sin();
                    let d = (x * 2.5).tanh() * 0.6;
                    x = self.demon_lp.run(d + x * m * 0.15);
                }
                Fx::Radio => {
                    let y = self.radio_lp.run(self.radio_hp.run(x));
                    x = (y * 3.0).tanh() * 0.5;
                }
            }

            // gentle compressor (3:1 above -20 dB) with a soft ceiling
            let e = db(self.comp_env.run(x));
            let over = (e + 20.0).max(0.0);
            let g = undb(-over * (1.0 - 1.0 / 3.0) + 2.0);
            x *= g;
            buf[i] = x.clamp(-1.5, 1.5).tanh() * 0.98;
        }
    }
}
