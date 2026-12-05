// Offline check of the voice changer: voicefx in.wav out.wav preset [pitch formant breath tone]
use hush::voice::{preset, Voice};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut r = hound::WavReader::open(&a[1]).unwrap();
    let spec = r.spec();
    assert_eq!(spec.sample_rate, 48000);
    let x: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().map(|s| s.unwrap()).collect(),
        hound::SampleFormat::Int => r.samples::<i32>().map(|s| s.unwrap() as f32 / (1 << (spec.bits_per_sample - 1)) as f32).collect(),
    };
    let mut p = preset(a[3].parse().unwrap());
    if a.len() > 7 {
        p.pitch = a[4].parse().unwrap();
        p.formant = a[5].parse().unwrap();
        p.breath = a[6].parse().unwrap();
        p.tone = a[7].parse().unwrap();
    }
    let mut v = Voice::new(p);
    let lat = v.latency();
    let mut buf = x.clone();
    buf.extend(std::iter::repeat(0.0).take(lat + 4800));
    let t = std::time::Instant::now();
    // real time sized chunks, 10 ms
    for c in buf.chunks_mut(480) {
        v.process(c);
    }
    let el = t.elapsed().as_secs_f32();
    eprintln!("latency {} samples ({:.1} ms), speed {:.1}x realtime", lat, lat as f32 / 48.0, x.len() as f32 / 48000.0 / el);
    let out = &buf[lat..lat + x.len()];
    let mut w = hound::WavWriter::create(&a[2], hound::WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 32, sample_format: hound::SampleFormat::Float }).unwrap();
    for s in out {
        w.write_sample(*s).unwrap();
    }
}
