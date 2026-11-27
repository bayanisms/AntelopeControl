// Ooura fft4g real DFT, single precision (public algorithm, re-typed).
pub struct Fft { pub n: usize, pub ip: Vec<i32>, pub w: Vec<f32> }
const D: f32 = 0.785398163397448_f32;
impl Fft {
    pub fn new(n: usize) -> Fft {
        let mut f = Fft { n, ip: vec![0; 64], w: vec![0.0; n / 2 + 8] };
        let nw = n >> 2; makewt(nw, &mut f.ip, &mut f.w);
        let nc = n >> 2; let (ip, w) = (&mut f.ip, &mut f.w); makect(nc, ip, &mut w[nw..]);
        f
    }
    pub fn rdft(&mut self, isgn: i32, a: &mut [f32]) {
        let n = self.n; let nw = self.ip[0] as usize; let nc = self.ip[1] as usize;
        if isgn >= 0 {
            bitrv2(n, &mut self.ip[2..], a); cftfsub(n, a, &self.w); rftfsub(n, a, nc, &self.w[nw..]);
            let xi = a[0] - a[1]; a[0] += a[1]; a[1] = xi;
        } else {
            a[1] = 0.5 * (a[0] - a[1]); a[0] -= a[1];
            rftbsub(n, a, nc, &self.w[nw..]); bitrv2(n, &mut self.ip[2..], a); cftbsub(n, a, &self.w);
        }
    }
}
fn makewt(nw: usize, ip: &mut [i32], w: &mut [f32]) {
    ip[0] = nw as i32; ip[1] = 1;
    if nw > 2 {
        let nwh = nw >> 1; let delta = D / nwh as f32;
        w[0] = 1.0; w[1] = 0.0; w[nwh] = (delta * nwh as f32).cos(); w[nwh + 1] = w[nwh];
        if nwh > 2 {
            let mut j = 2;
            while j < nwh { let x = (delta * j as f32).cos(); let y = (delta * j as f32).sin();
                w[j] = x; w[j + 1] = y; w[nw - j] = y; w[nw - j + 1] = x; j += 2; }
            bitrv2(nw, &mut ip[2..], w);
        }
    }
}
fn makect(nc: usize, ip: &mut [i32], c: &mut [f32]) {
    ip[1] = nc as i32;
    if nc > 1 {
        let nch = nc >> 1; let delta = D / nch as f32;
        c[0] = (delta * nch as f32).cos(); c[nch] = 0.5 * c[0];
        for j in 1..nch { c[j] = 0.5 * (delta * j as f32).cos(); c[nc - j] = 0.5 * (delta * j as f32).sin(); }
    }
}
fn sw(a: &mut [f32], j1: usize, k1: usize) { a.swap(j1, k1); a.swap(j1 + 1, k1 + 1); }
fn bitrv2(n: usize, ip: &mut [i32], a: &mut [f32]) {
    ip[0] = 0; let mut l = n; let mut m = 1usize;
    while (m << 3) < l { l >>= 1; for j in 0..m { ip[m + j] = ip[j] + l as i32; } m <<= 1; }
    let m2 = 2 * m;
    if (m << 3) == l {
        for k in 0..m {
            for j in 0..k {
                let mut j1 = 2 * j + ip[k] as usize; let mut k1 = 2 * k + ip[j] as usize;
                sw(a, j1, k1); j1 += m2; k1 += 2 * m2; sw(a, j1, k1);
                j1 += m2; k1 -= m2; sw(a, j1, k1); j1 += m2; k1 += 2 * m2; sw(a, j1, k1);
            }
            let j1 = 2 * k + m2 + ip[k] as usize; let k1 = j1 + m2; sw(a, j1, k1);
        }
    } else {
        for k in 1..m { for j in 0..k {
            let mut j1 = 2 * j + ip[k] as usize; let mut k1 = 2 * k + ip[j] as usize;
            sw(a, j1, k1); j1 += m2; k1 += m2; sw(a, j1, k1);
        } }
    }
}
fn cftfsub(n: usize, a: &mut [f32], w: &[f32]) {
    let mut l = 2;
    if n > 8 { cft1st(n, a, w); l = 8; while (l << 2) < n { cftmdl(n, l, a, w); l <<= 2; } }
    if (l << 2) == n {
        let mut j = 0; while j < l { let j1 = j + l; let j2 = j1 + l; let j3 = j2 + l;
            let x0r = a[j] + a[j1]; let x0i = a[j + 1] + a[j1 + 1]; let x1r = a[j] - a[j1]; let x1i = a[j + 1] - a[j1 + 1];
            let x2r = a[j2] + a[j3]; let x2i = a[j2 + 1] + a[j3 + 1]; let x3r = a[j2] - a[j3]; let x3i = a[j2 + 1] - a[j3 + 1];
            a[j] = x0r + x2r; a[j + 1] = x0i + x2i; a[j2] = x0r - x2r; a[j2 + 1] = x0i - x2i;
            a[j1] = x1r - x3i; a[j1 + 1] = x1i + x3r; a[j3] = x1r + x3i; a[j3 + 1] = x1i - x3r; j += 2; }
    } else {
        let mut j = 0; while j < l { let j1 = j + l;
            let x0r = a[j] - a[j1]; let x0i = a[j + 1] - a[j1 + 1];
            a[j] += a[j1]; a[j + 1] += a[j1 + 1]; a[j1] = x0r; a[j1 + 1] = x0i; j += 2; }
    }
}
fn cftbsub(n: usize, a: &mut [f32], w: &[f32]) {
    let mut l = 2;
    if n > 8 { cft1st(n, a, w); l = 8; while (l << 2) < n { cftmdl(n, l, a, w); l <<= 2; } }
    if (l << 2) == n {
        let mut j = 0; while j < l { let j1 = j + l; let j2 = j1 + l; let j3 = j2 + l;
            let x0r = a[j] + a[j1]; let x0i = -a[j + 1] - a[j1 + 1]; let x1r = a[j] - a[j1]; let x1i = -a[j + 1] + a[j1 + 1];
            let x2r = a[j2] + a[j3]; let x2i = a[j2 + 1] + a[j3 + 1]; let x3r = a[j2] - a[j3]; let x3i = a[j2 + 1] - a[j3 + 1];
            a[j] = x0r + x2r; a[j + 1] = x0i - x2i; a[j2] = x0r - x2r; a[j2 + 1] = x0i + x2i;
            a[j1] = x1r - x3i; a[j1 + 1] = x1i - x3r; a[j3] = x1r + x3i; a[j3 + 1] = x1i + x3r; j += 2; }
    } else {
        let mut j = 0; while j < l { let j1 = j + l;
            let x0r = a[j] - a[j1]; let x0i = -a[j + 1] + a[j1 + 1];
            a[j] += a[j1]; a[j + 1] = -a[j + 1] - a[j1 + 1]; a[j1] = x0r; a[j1 + 1] = x0i; j += 2; }
    }
}
fn cft1st(n: usize, a: &mut [f32], w: &[f32]) {
    let (mut x0r, mut x0i, mut x1r, mut x1i, mut x2r, mut x2i, mut x3r, mut x3i);
    x0r = a[0] + a[2]; x0i = a[1] + a[3]; x1r = a[0] - a[2]; x1i = a[1] - a[3];
    x2r = a[4] + a[6]; x2i = a[5] + a[7]; x3r = a[4] - a[6]; x3i = a[5] - a[7];
    a[0] = x0r + x2r; a[1] = x0i + x2i; a[4] = x0r - x2r; a[5] = x0i - x2i;
    a[2] = x1r - x3i; a[3] = x1i + x3r; a[6] = x1r + x3i; a[7] = x1i - x3r;
    let mut wk1r = w[2];
    x0r = a[8] + a[10]; x0i = a[9] + a[11]; x1r = a[8] - a[10]; x1i = a[9] - a[11];
    x2r = a[12] + a[14]; x2i = a[13] + a[15]; x3r = a[12] - a[14]; x3i = a[13] - a[15];
    a[8] = x0r + x2r; a[9] = x0i + x2i; a[12] = x2i - x0i; a[13] = x0r - x2r;
    x0r = x1r - x3i; x0i = x1i + x3r; a[10] = wk1r * (x0r - x0i); a[11] = wk1r * (x0r + x0i);
    x0r = x3i + x1r; x0i = x3r - x1i; a[14] = wk1r * (x0i - x0r); a[15] = wk1r * (x0i + x0r);
    let mut k1 = 0; let mut j = 16;
    while j < n {
        k1 += 2; let k2 = 2 * k1; let wk2r = w[k1]; let wk2i = w[k1 + 1]; wk1r = w[k2]; let mut wk1i = w[k2 + 1];
        let mut wk3r = wk1r - 2.0 * wk2i * wk1i; let mut wk3i = 2.0 * wk2i * wk1r - wk1i;
        x0r = a[j] + a[j + 2]; x0i = a[j + 1] + a[j + 3]; x1r = a[j] - a[j + 2]; x1i = a[j + 1] - a[j + 3];
        x2r = a[j + 4] + a[j + 6]; x2i = a[j + 5] + a[j + 7]; x3r = a[j + 4] - a[j + 6]; x3i = a[j + 5] - a[j + 7];
        a[j] = x0r + x2r; a[j + 1] = x0i + x2i;
        x0r -= x2r; x0i -= x2i; a[j + 4] = wk2r * x0r - wk2i * x0i; a[j + 5] = wk2r * x0i + wk2i * x0r;
        x0r = x1r - x3i; x0i = x1i + x3r; a[j + 2] = wk1r * x0r - wk1i * x0i; a[j + 3] = wk1r * x0i + wk1i * x0r;
        x0r = x1r + x3i; x0i = x1i - x3r; a[j + 6] = wk3r * x0r - wk3i * x0i; a[j + 7] = wk3r * x0i + wk3i * x0r;
        wk1r = w[k2 + 2]; wk1i = w[k2 + 3];
        wk3r = wk1r - 2.0 * wk2r * wk1i; wk3i = 2.0 * wk2r * wk1r - wk1i;
        x0r = a[j + 8] + a[j + 10]; x0i = a[j + 9] + a[j + 11]; x1r = a[j + 8] - a[j + 10]; x1i = a[j + 9] - a[j + 11];
        x2r = a[j + 12] + a[j + 14]; x2i = a[j + 13] + a[j + 15]; x3r = a[j + 12] - a[j + 14]; x3i = a[j + 13] - a[j + 15];
        a[j + 8] = x0r + x2r; a[j + 9] = x0i + x2i;
        x0r -= x2r; x0i -= x2i; a[j + 12] = -wk2i * x0r - wk2r * x0i; a[j + 13] = -wk2i * x0i + wk2r * x0r;
        x0r = x1r - x3i; x0i = x1i + x3r; a[j + 10] = wk1r * x0r - wk1i * x0i; a[j + 11] = wk1r * x0i + wk1i * x0r;
        x0r = x1r + x3i; x0i = x1i - x3r; a[j + 14] = wk3r * x0r - wk3i * x0i; a[j + 15] = wk3r * x0i + wk3i * x0r;
        j += 16;
    }
}
fn cftmdl(n: usize, l: usize, a: &mut [f32], w: &[f32]) {
    let m = l << 2;
    macro_rules! x { ($j:expr) => {{ let j = $j; let j1 = j + l; let j2 = j1 + l; let j3 = j2 + l;
        (j1, j2, j3, a[j] + a[j1], a[j + 1] + a[j1 + 1], a[j] - a[j1], a[j + 1] - a[j1 + 1],
         a[j2] + a[j3], a[j2 + 1] + a[j3 + 1], a[j2] - a[j3], a[j2 + 1] - a[j3 + 1]) }} }
    let mut j = 0;
    while j < l { let (j1, j2, j3, x0r, x0i, x1r, x1i, x2r, x2i, x3r, x3i) = x!(j);
        a[j] = x0r + x2r; a[j + 1] = x0i + x2i; a[j2] = x0r - x2r; a[j2 + 1] = x0i - x2i;
        a[j1] = x1r - x3i; a[j1 + 1] = x1i + x3r; a[j3] = x1r + x3i; a[j3 + 1] = x1i - x3r; j += 2; }
    let mut wk1r = w[2];
    j = m;
    while j < l + m { let (j1, j2, j3, mut x0r, mut x0i, x1r, x1i, x2r, x2i, x3r, x3i) = x!(j);
        a[j] = x0r + x2r; a[j + 1] = x0i + x2i; a[j2] = x2i - x0i; a[j2 + 1] = x0r - x2r;
        x0r = x1r - x3i; x0i = x1i + x3r; a[j1] = wk1r * (x0r - x0i); a[j1 + 1] = wk1r * (x0r + x0i);
        x0r = x3i + x1r; x0i = x3r - x1i; a[j3] = wk1r * (x0i - x0r); a[j3 + 1] = wk1r * (x0i + x0r); j += 2; }
    let mut k1 = 0; let m2 = 2 * m; let mut k = m2;
    while k < n {
        k1 += 2; let k2 = 2 * k1; let wk2r = w[k1]; let wk2i = w[k1 + 1]; wk1r = w[k2]; let mut wk1i = w[k2 + 1];
        let mut wk3r = wk1r - 2.0 * wk2i * wk1i; let mut wk3i = 2.0 * wk2i * wk1r - wk1i;
        j = k;
        while j < l + k { let (j1, j2, j3, mut x0r, mut x0i, x1r, x1i, x2r, x2i, x3r, x3i) = x!(j);
            a[j] = x0r + x2r; a[j + 1] = x0i + x2i; x0r -= x2r; x0i -= x2i;
            a[j2] = wk2r * x0r - wk2i * x0i; a[j2 + 1] = wk2r * x0i + wk2i * x0r;
            x0r = x1r - x3i; x0i = x1i + x3r; a[j1] = wk1r * x0r - wk1i * x0i; a[j1 + 1] = wk1r * x0i + wk1i * x0r;
            x0r = x1r + x3i; x0i = x1i - x3r; a[j3] = wk3r * x0r - wk3i * x0i; a[j3 + 1] = wk3r * x0i + wk3i * x0r; j += 2; }
        wk1r = w[k2 + 2]; wk1i = w[k2 + 3]; wk3r = wk1r - 2.0 * wk2r * wk1i; wk3i = 2.0 * wk2r * wk1r - wk1i;
        j = k + m;
        while j < l + (k + m) { let (j1, j2, j3, mut x0r, mut x0i, x1r, x1i, x2r, x2i, x3r, x3i) = x!(j);
            a[j] = x0r + x2r; a[j + 1] = x0i + x2i; x0r -= x2r; x0i -= x2i;
            a[j2] = -wk2i * x0r - wk2r * x0i; a[j2 + 1] = -wk2i * x0i + wk2r * x0r;
            x0r = x1r - x3i; x0i = x1i + x3r; a[j1] = wk1r * x0r - wk1i * x0i; a[j1 + 1] = wk1r * x0i + wk1i * x0r;
            x0r = x1r + x3i; x0i = x1i - x3r; a[j3] = wk3r * x0r - wk3i * x0i; a[j3 + 1] = wk3r * x0i + wk3i * x0r; j += 2; }
        k += m2;
    }
}
fn rftfsub(n: usize, a: &mut [f32], nc: usize, c: &[f32]) {
    let m = n >> 1; let ks = 2 * nc / m; let mut kk = 0; let mut j = 2;
    while j < m { let k = n - j; kk += ks; let wkr = 0.5 - c[nc - kk]; let wki = c[kk];
        let xr = a[j] - a[k]; let xi = a[j + 1] + a[k + 1]; let yr = wkr * xr - wki * xi; let yi = wkr * xi + wki * xr;
        a[j] -= yr; a[j + 1] -= yi; a[k] += yr; a[k + 1] -= yi; j += 2; }
}
fn rftbsub(n: usize, a: &mut [f32], nc: usize, c: &[f32]) {
    a[1] = -a[1]; let m = n >> 1; let ks = 2 * nc / m; let mut kk = 0; let mut j = 2;
    while j < m { let k = n - j; kk += ks; let wkr = 0.5 - c[nc - kk]; let wki = c[kk];
        let xr = a[j] - a[k]; let xi = a[j + 1] + a[k + 1]; let yr = wkr * xr + wki * xi; let yi = wkr * xi - wki * xr;
        a[j] -= yr; a[j + 1] = yi - a[j + 1]; a[k] += yr; a[k + 1] = yi - a[k + 1]; j += 2; }
    a[m + 1] = -a[m + 1];
}
