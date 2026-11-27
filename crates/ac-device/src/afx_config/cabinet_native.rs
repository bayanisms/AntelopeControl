//! Native cabinet kernel renderer: our own implementation of the stock
//! cabinet library's one-shot entry point. It holds none of the vendor's
//! response data; the tables are read from the caller's own copy of the stock
//! library (the caller verifies its hash). Output layout matches the stock
//! entry point: 512 LE i16 impulse samples, 1024 zero bytes, 20 LE f32 biquad
//! coefficients.
use super::cabinet_fft as fft;


const N: usize = 2048;
const OFF: usize = 4096;
const PULSES: usize = 0xe890;
const MICS: usize = 0x1dc890;
const XMAP: usize = 0x1de890;
const YMAP: usize = 0x1de8e0;
const ZMAP: usize = 0x1de930;
const NSPK: usize = 1974960;

fn f32s(b: &[u8], off: usize, n: usize) -> Vec<f32> {
    (0..n).map(|i| f32::from_le_bytes(b[off + 4 * i..off + 4 * i + 4].try_into().unwrap())).collect()
}
fn i32s(b: &[u8], off: usize, n: usize) -> Vec<i32> {
    (0..n).map(|i| i32::from_le_bytes(b[off + 4 * i..off + 4 * i + 4].try_into().unwrap())).collect()
}

// (type, min, max)
const PARAMS: [(u8, f32, f32); 20] = [
    (2, 0.0, 10.0), (2, 0.0, 3.0), (0, 0.0, 1.0), (0, 0.0, 1.0), (0, 0.0, 1.0), (0, 0.0, 1.0),
    (2, 0.0, 1.0), (2, 0.0, 3.0), (0, 0.0, 1.0), (0, 0.0, 1.0), (0, 0.0, 1.0), (0, 0.0, 1.0),
    (2, 0.0, 1.0), (3, -60.0, 0.0), (3, -60.0, 0.0), (3, -60.0, 0.0), (3, -60.0, 0.0),
    (2, 0.0, 1.0), (2, 0.0, 1.0), (2, 0.0, 1.0),
];

fn get_position(idx: usize, v: &mut f32) -> f32 {
    let (t, min, max) = PARAMS[idx];
    if t == 3 {
        if *v > max { *v = max; }
        if min > *v { 0.0 } else { (*v - min) / (max - min) }
    } else {
        if *v > max { *v = max; }
        if *v < min { *v = min; }
        (*v - min) / (max - min)
    }
}

struct Mic { x: f32, y: f32, dist: f32, spk: i32, spectrum: Vec<f32>, buf: Vec<f32> }

fn compute_mic(m: &mut Mic, cab: &[f32], xm: &[i32], ym: &[i32], zm: &[i32], fft: &mut fft::Fft) {
    let ax = (m.x + -0.5).abs();
    let ay = (m.y + -0.5).abs();
    let r = ((ay * ay + ax * ax) * 2.0).sqrt();
    let xs = m.x * 4.0; let mut ix = xs as i32; if ix == 4 { ix = 3; }
    let ys = m.y * 4.0; let mut iy = ys as i32; if iy == 4 { iy = 3; }
    let d = m.dist; let d2 = d + d; let mut iz = d2 as i32; if iz == 2 { iz = 1; }
    let spk = m.spk as usize;
    let (i0, i1, i2, i3, w0, w1, w2, w3);
    if 0.001 > r {
        let c = xm[spk * 5 + 2] as usize;
        i0 = c; i1 = c; i2 = c; i3 = c; w0 = 1.0f32; w1 = 0.0f32; w2 = 0.0f32; w3 = 0.0f32;
    } else {
        let fx = xs - ix as f32; let fy = ys - iy as f32;
        let inv = 1.0 / (ax + ay);
        i0 = xm[spk * 5 + ix as usize] as usize; i1 = xm[spk * 5 + ix as usize + 1] as usize;
        i2 = ym[spk * 5 + iy as usize] as usize; i3 = ym[spk * 5 + iy as usize + 1] as usize;
        w0 = inv * ((1.0 - fx) * ax); w1 = inv * (fx * ax);
        w2 = inv * ((1.0 - fy) * ay); w3 = inv * (fy * ay);
    }
    let c = if 0.001 > d { 0.0 } else { 1.0 / (r / d.powf(1.6) + 1.0) };
    let e = 1.0 - c;
    let fz = d2 - iz as f32;
    let z0 = zm[spk * 3 + iz as usize] as usize; let z1 = zm[spk * 3 + iz as usize + 1] as usize;
    let mut tmp = vec![0f32; N];
    let (g0, g1, g2, g3, g4, g5) = (e * w0, w1 * e, w2 * e, w3 * e, (1.0 - fz) * c, fz * c);
    for i in 0..N {
        let mut t = cab[i0 + i] * g0;
        t += cab[i1 + i] * g1; t += cab[i2 + i] * g2; t += cab[i3 + i] * g3;
        t += cab[z0 + i] * g4; t += cab[z1 + i] * g5;
        tmp[i] = t;
    }
    let (a, b, o) = (&tmp, &m.spectrum, &mut m.buf);
    o[0] = a[0] * b[0]; o[1] = a[1] * b[1];
    for k in 1..N / 2 {
        o[2 * k] = a[2 * k] * b[2 * k] - a[2 * k + 1] * b[2 * k + 1];
        o[2 * k + 1] = a[2 * k] * b[2 * k + 1] + a[2 * k + 1] * b[2 * k];
    }
    fft.rdft(-1, o);
    for v in o.iter_mut() { *v *= 2.0 / 2048.0; }
}

fn resample(phase: f32, ratio: f32, inp: &[f32], out: &mut [f32]) {
    let mut f = phase; let mut p = 0usize;
    if ratio > 1.25 {
        // Downsampling by 1.25..=1.5 (32 kHz): stock switches to a two-point
        // linear read that always advances at least one input sample.
        let step = ratio + -1.0;
        for o in out.iter_mut() {
            let x1 = inp[p + 1];
            *o = (inp[p + 2] - x1) * f + x1;
            f += step;
            if f < 1.0 { p += 1; } else { f += -1.0; p += 2; }
        }
        return;
    }
    for o in out.iter_mut() {
        let (x0, x1, x2, x3) = (inp[p], inp[p + 1], inp[p + 2], inp[p + 3]);
        let c1 = (x2 - x0) * 0.5;
        let c2 = ((x2 + x2) + (x1 * -2.5 + x0)) - x3 * 0.5;
        let c3 = (x1 - x2) * 1.5 + (x3 - x0) * 0.5;
        *o = ((c3 * f + c2) * f + c1) * f + x1;
        f += ratio;
        while f >= 1.0 { f += -1.0; p += 1; }
    }
}

fn prewarp(fs: f32, a: f32, b: f32, c: f32, d: f32) -> [f32; 3] {
    let m = if b / d > a / c { b / d } else { a / c };
    let a1 = a / m; let b1 = b / m; let pf = 3.1415f32 * fs;
    let small = a1.abs() < 1e-8f32;
    let h = ((b1 * b1 + (a1 * pf) * (a1 * pf)) / (d * d + (pf * c) * (pf * c))).sqrt();
    let a2 = if small { 1e-8f32 } else { a1 };
    let r1 = b1 / a2; let r2 = d / c;
    let (n0, w, n1f);
    if 1e-6f64 > r1 as f64 {
        let t = ((-0.075f32 * r2) / pf) + 1.0; let mm = if 0.75f32 > t { 0.75 } else { t };
        let f = h * mm; w = r2 * f; n0 = 0.0f32; n1f = m * f;
    } else {
        let x = b1 / d;
        if r2 > r1 { let y = r1 * h; n0 = m * y; w = y / x; n1f = m * h; }
        else {
            let t = ((-0.13f32 * r2) / pf) + 1.0; let mm = if 0.35f32 > t { 0.35 } else { t };
            n0 = ((x * r2) * mm) * m; w = r2 * mm; n1f = m * h;
        }
    }
    let k = 2.0 * fs as f64; let inv = 1.0 / (w as f64 + k); let n1 = n1f as f64 * k;
    [((n0 as f64 + n1) * inv) as f32, ((n0 as f64 - n1) * inv) as f32, ((k - w as f64) * inv) as f32]
}
fn bilin(p: [f32; 3]) -> [f32; 5] { [p[0], p[1], 0.0, p[2], 0.0] }

fn biquad_hpf(fs: f32, f: f32, q: f32) -> [f32; 5] {
    let k = 2.0 * fs as f64; let w = f * 6.283f32;
    let mut x1 = q as f64 * k; let k2 = k * k; let ww = (w * w) as f64; let s = ww + k2;
    x1 = x1 * w as f64; let inv = 1.0 / (s + x1);
    let c0 = (k2 * inv) as f32;
    [c0, c0 * -2.0f32, c0, ((ww * inv - c0 as f64) * -2.0) as f32, ((x1 - s) * inv) as f32]
}
fn peak2(fs: f32, gain: f32, f: f32, q: f32) -> [f32; 5] {
    if 0.01 > gain.abs() { return [1.0, 0.0, 0.0, 0.0, 0.0]; }
    let w = f * 6.283f32; let iq = 1.0f32 / q; let k = 2.0 * fs as f64; let ww = (w * w) as f64;
    let k2 = k * k; let s = ww + k2; let diff = ww - k2;
    if gain > 0.0 {
        let g = 10.0f32.powf(gain / 20.0);
        let a = (g * iq) * w; let b = w * iq;
        let x3 = a as f64 * k; let x0 = b as f64 * k; let inv = 1.0 / (x0 + s);
        [((x3 + s) * inv) as f32, ((diff + diff) * inv) as f32, ((s - x3) * inv) as f32,
         ((diff * -2.0) * inv) as f32, ((x0 - s) * inv) as f32]
    } else {
        let g = 10.0f32.powf(gain / -20.0);
        let b = w * iq; let a = (g * iq) * w;
        let x1 = b as f64 * k; let x0 = a as f64 * k; let inv = 1.0 / (x0 + s);
        [((x1 + s) * inv) as f32, ((diff + diff) * inv) as f32, ((s - x1) * inv) as f32,
         ((diff * -2.0) * inv) as f32, ((x0 - s) * inv) as f32]
    }
}
fn lshelf(fs: f32, gain: f32, f: f32, q1: f32, q2: f32) -> [f32; 5] {
    let w = (f + f) * 3.1415f32; let g = 10.0f32.powf(gain / 40.0f32);
    let i1 = 1.0f32 / q1; let i2 = 1.0f32 / q2; let k = 2.0 * fs as f64; let k2 = k * k;
    if g > 1.0 {
        let r = (i1 * g) * w; let q = ((g * g) * w) * w; let p = i2 * w; let ww = w * w;
        let rd = r as f64 * k; let pd = p as f64 * k; let s1 = q as f64 + k2; let s2 = ww as f64 + k2;
        let inv = 1.0 / (pd + s2); let x = q as f64 - k2;
        [((rd + s1) * inv) as f32, ((x + x) * inv) as f32, ((s1 - rd) * inv) as f32,
         (((ww as f64 - k2) * -2.0) * inv) as f32, ((pd - s2) * inv) as f32]
    } else if g < 1.0 {
        let gg = g * g; let p = ((i2 * g) * g) * w; let q = (w * gg) * w; let r = (i1 * g) * w; let ww = w * w;
        let pd = p as f64 * k; let rd = r as f64 * k; let gk = gg as f64 * k2;
        let s1 = q as f64 + gk; let s2 = ww as f64 + gk; let inv = 1.0 / (rd + s2); let x = q as f64 - gk;
        [((pd + s1) * inv) as f32, ((x + x) * inv) as f32, ((s1 - pd) * inv) as f32,
         (((ww as f64 - gk) * -2.0) * inv) as f32, ((rd - s2) * inv) as f32]
    } else { [1.0, 0.0, 0.0, 0.0, 0.0] }
}

pub const LIBRARY_LEN: usize = 4_111_232;

/// `lib` is the whole stock library file; `p` is the 22-float parameter block.
pub fn render(lib: &[u8], p: &[f32; 22]) -> Result<Vec<u8>, String> {
    if lib.len() != LIBRARY_LEN {
        return Err("unexpected stock cabinet library size".into());
    }
    let xm = i32s(lib, OFF + XMAP, 20); let ym = i32s(lib, OFF + YMAP, 20); let zm = i32s(lib, OFF + ZMAP, 12);
    let nspk = i32s(lib, OFF + NSPK, 11);
    if !(xm[0] == 43008 && ym[0] == 24576 && zm[0] == 28672 && nspk[1] == 4) {
        return Err("unexpected stock cabinet library tables".into());
    }
    if p.iter().any(|v| !v.is_finite()) {
        return Err("non-finite cabinet parameter".into());
    }
    let mut fft = fft::Fft::new(N);

    let mut rate = 44100.0f32;
    if (rate - p[20]).abs() > 1.0 { rate = p[20]; }
    let half = rate > 48000.0;
    let mut cabinet = -1i32;
    let mut cab = vec![0f32; 36 * N];
    let new_mic = || Mic { x: 0.5, y: 0.5, dist: 0.0, spk: 1, spectrum: vec![0.0; N], buf: vec![0.0; N] };
    let mut mics = [new_mic(), new_mic()];
    let mut model = [-1i32; 2];
    let mut gains = [1.0f32; 4];
    let mut signs = [1.0f32; 4];
    let (mut respire, mut hpf, mut lpf) = (true, false, false);

    for idx in 0..20 {
        let mut v = p[idx];
        let pos = get_position(idx, &mut v);
        match idx {
            0 => if v as i32 != cabinet {
                cabinet = v as i32;
                let mut t = vec![0f32; 36 * N];
                let src = f32s(lib, OFF + PULSES + cabinet as usize * 0x2a000, 21 * N);
                t[..21 * N].copy_from_slice(&src);
                let (a, b, c, d, e, f, g) = (0.9f32, 0.1f32, 0.8f32, 0.2f32, 0.7f32, 0.3f32, 0.5f32);
                let mix: [(usize, usize, f32, usize, f32); 15] = [
                    (21, 0, a, 12, b), (22, 1, c, 13, d), (23, 3, c, 15, d), (24, 4, a, 16, b),
                    (25, 9, a, 4, b), (26, 10, c, 5, d), (27, 11, c, 7, d), (28, 12, a, 4, b),
                    (29, 13, e, 5, f), (30, 14, g, 6, g), (31, 15, e, 7, f), (32, 16, a, 8, b),
                    (33, 5, c, 13, d), (34, 7, c, 15, d), (35, 8, c, 16, d)];
                for i in 0..N {
                    for &(o, s1, k1, s2, k2) in mix.iter() {
                        t[o * N + i] = t[s1 * N + i] * k1 + t[s2 * N + i] * k2;
                    }
                }
                for s in 0..36 {
                    let dst = &mut cab[s * N..(s + 1) * N];
                    dst[..1024].copy_from_slice(&t[s * N..s * N + 1024]);
                    for x in dst[1024..].iter_mut() { *x = 0.0; }
                    if s != 19 && s != 20 { fft.rdft(1, dst); }
                }
            },
            1 | 7 => { let m = (idx == 7) as usize; if v as i32 != model[m] {
                model[m] = v as i32;
                let src = f32s(lib, OFF + MICS + model[m] as usize * 512 * 4, 512);
                let sp = &mut mics[m].spectrum;
                sp[..512].copy_from_slice(&src);
                for x in sp[512..].iter_mut() { *x = 0.0; }
                fft.rdft(1, sp);
            } },
            2 => mics[0].x = pos, 3 => mics[0].y = pos, 4 => mics[0].dist = pos,
            8 => mics[1].x = pos, 9 => mics[1].y = pos, 10 => mics[1].dist = pos,
            5 | 11 => {
                let n = if cabinet < 0 { 0 } else { nspk[cabinet as usize] };
                let s = if n == 4 { (pos * 3.0 + 0.5) as i32 } else if n == 2 { if 0.5 <= pos { 2 } else { 1 } } else { 1 };
                mics[(idx == 11) as usize].spk = s;
            }
            6 | 12 => signs[(idx == 12) as usize] = if 0.5 > pos { 1.0 } else { -1.0 },
            13..=16 => gains[idx - 13] = 10.0f32.powf(v / 20.0),
            17 => respire = pos > 0.5, 18 => hpf = pos > 0.5, _ => lpf = pos > 0.5,
        }
    }

    // ComputeCabinet
    let (ratio, da, db);
    if half {
        ratio = 44100.0 / (0.5 * rate);
        da = ((mics[0].dist / 330.0) * 0.5) * rate; db = ((mics[1].dist / 330.0) * 0.5) * rate;
    } else {
        ratio = 44100.0 / rate;
        da = (mics[0].dist / 330.0) * rate; db = (mics[1].dist / 330.0) * rate;
    }
    if ratio > 1.5 { return Err(format!("sample rate {rate} is outside the supported range")); }
    let dl = [da, db]; let il = [da as i32, db as i32]; let mn = il[0].min(il[1]);
    let mut ir = vec![0f32; 1024];
    let mut inp = vec![0f32; 2 * N + 8]; let mut out = vec![0f32; 1024];
    for m in 0..2 {
        compute_mic(&mut mics[m], &cab, &xm, &ym, &zm, &mut fft);
        inp[0] = 0.0; inp[1..=N].copy_from_slice(&mics[m].buf);
        resample(dl[m] - il[m] as f32, ratio, &inp, &mut out);
        let g = signs[m] * gains[m]; let off = (il[m] - mn) as usize;
        for i in off..1024 { ir[i] += out[i - off] * g; }
    }
    for (j, slot) in [19usize, 20].iter().enumerate() {
        inp[0] = 0.0; inp[1..=N].copy_from_slice(&cab[slot * N..(slot + 1) * N]);
        resample(0.0, ratio, &inp, &mut out);
        let g = signs[2 + j] * gains[2 + j];
        for i in 0..1024 { ir[i] += out[i] * g; }
    }

    // filters
    let fs = rate;
    let mut st = [[1.0f32, 0.0, 0.0, 0.0, 0.0]; 4];
    st[1] = if respire { peak2(fs, 3.0, 100.0, 1.0) } else { lshelf(fs, -2.0, 140.0, 1.0, 1.42) };
    st[0] = if hpf { biquad_hpf(fs, 65.0, 1.0) } else {
        let k = 2.0 * fs as f64; let w = (40.0f32 * 6.283f32) as f64; let inv = 1.0 / (w + k);
        let o0 = (k * inv) as f32; bilin([o0, -o0, ((k - w) * inv) as f32]) };
    if lpf {
        st[3] = bilin(prewarp(fs, 0.0, 188490.0, 1.0, 75396.0));
        let pp = prewarp(fs, 0.0, 75396.0, 1.0, 75396.0); let q = pp;
        st[2] = [pp[0] * q[0], q[0] * pp[1] + pp[0] * q[1], pp[1] * q[1], pp[2] + q[2], -(pp[2] * q[2])];
    } else {
        let w = 12000.0f32 * 6.283f32;
        st[2] = bilin(prewarp(fs, 0.0, w, 1.0, w));
        st[3] = bilin([2.5, 0.0, 0.0]);
    }

    // pack
    let mut res = vec![0u8; 2128];
    let n = p[21] as i32;
    if n <= 0x400 && n >= 0 {
        let n = n as usize; let n1 = (3 * n) >> 2; let q = (n / 4) as f32;
        let mut put = |i: usize, x: f32| {
            let x = if x > 1.0 { 1.0 } else if x < -1.0 { -1.0 } else { x };
            let s = (x * 32767.0) as i16;
            if 2 * i + 2 <= 1024 { res[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes()); }
        };
        for i in 0..n1 { put(i, ir[i]); }
        for k in 0..n - n1 {
            let w = (((k as f32 * 3.1415f32) / q).cos() + 1.0) * 0.5;
            put(n1 + k, w * ir[n1 + k]);
        }
    }
    for s in 0..4 { for c in 0..5 { res[2048 + (s * 5 + c) * 4..2048 + (s * 5 + c) * 4 + 4].copy_from_slice(&st[s][c].to_le_bytes()); } }
    Ok(res)
}
