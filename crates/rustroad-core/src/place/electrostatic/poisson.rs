//! Separable orthonormal cosine solve of the symmetric finite-volume Neumann operator.
use super::{Failure, Meter};
use rayon::prelude::*;

pub(super) struct Grid {
    pub nx: usize,
    pub ny: usize,
    pub hx: f64,
    pub hy: f64,
    fast_x: Option<Cosine>,
    fast_y: Option<Cosine>,
    cx: Vec<f64>,
    cy: Vec<f64>,
    eigenvalues: Vec<f64>,
}
impl Grid {
    pub fn new(nx: usize, ny: usize, extent: [f64; 2]) -> Result<Self, Failure> {
        if !(2..=512).contains(&nx)
            || !(2..=512).contains(&ny)
            || extent.iter().any(|x| !x.is_finite() || *x <= 0.0)
        {
            return Err(Failure::Numerical("invalid_poisson_grid"));
        }
        let (hx, hy) = (extent[0] / nx as f64, extent[1] / ny as f64);
        let fast_x = nx.is_power_of_two().then(|| Cosine::new(nx));
        let fast_y = ny.is_power_of_two().then(|| Cosine::new(ny));
        let basis = |n: usize| {
            if n.is_power_of_two() {
                return Vec::new();
            }
            (0..n)
                .flat_map(|k| {
                    (0..n).map(move |j| {
                        let factor: f64 = if k == 0 { 1.0 } else { 2.0 };
                        let alpha = (factor / n as f64).sqrt();
                        alpha
                            * (std::f64::consts::PI * k as f64 * (j as f64 + 0.5) / n as f64).cos()
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut eigenvalues = Vec::with_capacity(nx * ny);
        for k in 0..nx {
            for l in 0..ny {
                let value = 4.0
                    * ((std::f64::consts::PI * k as f64 / (2 * nx) as f64).sin() / hx).powi(2)
                    + 4.0
                        * ((std::f64::consts::PI * l as f64 / (2 * ny) as f64).sin() / hy).powi(2);
                if (k != 0 || l != 0) && (!value.is_finite() || value <= 0.0) {
                    return Err(Failure::Numerical("nonpositive_poisson_eigenvalue"));
                }
                eigenvalues.push(value);
            }
        }
        Ok(Self {
            nx,
            ny,
            hx,
            hy,
            cx: basis(nx),
            cy: basis(ny),
            fast_x,
            fast_y,
            eigenvalues,
        })
    }
    pub fn bins(&self) -> usize {
        self.nx * self.ny
    }
    pub fn terms(&self) -> u64 {
        let terms = |n: usize, fast: &Option<Cosine>| {
            if fast.is_some() {
                2 * u64::from(n.ilog2()) + 1
            } else {
                n as u64
            }
        };
        2 * self.bins() as u64 * (terms(self.nx, &self.fast_x) + terms(self.ny, &self.fast_y))
    }

    // Transform each column and transpose. Both directions use the same
    // strides, even if only one axis admits a radix-two factorization.
    fn transform(&self, x_axis: bool, src: &[f64], dst: &mut [f64], inverse: bool, workers: usize) {
        let (n, stride, plan, basis) = if x_axis {
            (self.nx, self.ny, &self.fast_x, &self.cx)
        } else {
            (self.ny, self.nx, &self.fast_y, &self.cy)
        };
        if let Some(plan) = plan {
            plan.columns(src, dst, inverse, workers);
            return;
        }
        let rows = stride.div_ceil(workers.max(1));
        let run = |(chunk, out): (usize, &mut [f64])| {
            for (i, row) in out.chunks_exact_mut(n).enumerate() {
                let col = chunk * rows + i;
                for (k, v) in row.iter_mut().enumerate() {
                    let mut sum = 0.0;
                    for j in 0..n {
                        sum += basis[if inverse { j * n + k } else { k * n + j }]
                            * src[j * stride + col];
                    }
                    *v = sum;
                }
            }
        };
        if workers <= 1 {
            run((0, dst))
        } else {
            dst.par_chunks_mut(n * rows).enumerate().for_each(run)
        }
    }
    pub fn solve(
        &self,
        rho: &[f64],
        phi: &mut [f64],
        temp: &mut [f64],
        spectral: &mut [f64],
        workers: usize,
        meter: &mut Meter<'_>,
    ) -> Result<f64, Failure> {
        let n = self.bins();
        if [rho.len(), phi.len(), temp.len(), spectral.len()]
            .iter()
            .any(|x| *x != n)
            || rho.iter().any(|x| !x.is_finite())
        {
            return Err(Failure::Numerical("invalid_poisson_buffer"));
        }
        meter.transforms(self.terms())?;
        meter.work((2 * n) as u64)?;
        let (nx, ny) = (self.nx, self.ny);
        self.transform(true, rho, temp, false, workers);
        self.transform(false, temp, spectral, false, workers);
        spectral[0] = 0.0;
        for (s, &e) in spectral[1..].iter_mut().zip(&self.eigenvalues[1..]) {
            *s /= e;
        }
        self.transform(true, spectral, temp, true, workers);
        self.transform(false, temp, phi, true, workers);
        let mean = phi.iter().sum::<f64>() / n as f64;
        for p in phi.iter_mut() {
            *p -= mean;
        }
        if phi.iter().any(|x| !x.is_finite()) {
            return Err(Failure::Numerical("nonfinite_poisson_potential"));
        }
        let mean_rho = rho.iter().sum::<f64>() / n as f64;
        // Reuse the transform scratch for independent stencil evaluations.
        // Reduce both norms in flat bin order, including for a single worker.
        let stencil = |x: usize, row: &mut [f64]| {
            let at = x * ny;
            let center = &phi[at..at + ny];
            let above = (x > 0).then(|| &phi[at - ny..at]);
            let below = (x + 1 < nx).then(|| &phi[at + ny..at + 2 * ny]);
            let charge = &rho[at..at + ny];
            let (dx, dy) = (self.hx.powi(2), self.hy.powi(2));
            for (y, out) in row.iter_mut().enumerate() {
                let mut applied = 0.0;
                if let Some(other) = above {
                    applied += (center[y] - other[y]) / dx;
                }
                if let Some(other) = below {
                    applied += (center[y] - other[y]) / dx;
                }
                if y > 0 {
                    applied += (center[y] - center[y - 1]) / dy;
                }
                if y + 1 < ny {
                    applied += (center[y] - center[y + 1]) / dy;
                }
                *out = (applied - (charge[y] - mean_rho)).powi(2);
            }
        };
        if workers > 1 && n >= 16384 {
            temp.par_chunks_exact_mut(ny)
                .enumerate()
                .with_min_len((nx / (2 * workers)).max(1))
                .for_each(|(x, row)| stencil(x, row));
        } else {
            for (x, row) in temp.chunks_exact_mut(ny).enumerate() {
                stencil(x, row);
            }
        }
        let (mut residual, mut norm) = (0.0, 0.0);
        for (&r, &charge) in temp.iter().zip(rho) {
            residual += r;
            norm += (charge - mean_rho).powi(2);
        }
        let relative = residual.sqrt() / norm.sqrt().max(1e-13);
        if !relative.is_finite() || residual.sqrt() > 1e-11 + 1e-10 * norm.sqrt() {
            return Err(Failure::Numerical("poisson_residual"));
        }
        Ok(relative)
    }
}

// Radix-two DCT-II by even/odd frequency splitting. The inverse is the
// transpose of the same butterfly network, with the normalization applied
// before the butterflies instead of after them. No parallel reductions.
struct Cosine {
    side: usize,
    secant: Vec<f64>,
    scale: f64,
    dc: f64,
}
impl Cosine {
    fn new(side: usize) -> Self {
        let mut secant = vec![0.0; side];
        let mut n = side;
        while n >= 2 {
            let half = n / 2;
            for i in 0..half {
                secant[half + i] = 0.5 / (std::f64::consts::PI * (i as f64 + 0.5) / n as f64).cos();
            }
            n = half;
        }
        Self {
            side,
            secant,
            scale: (2.0 / side as f64).sqrt(),
            dc: (1.0 / side as f64).sqrt(),
        }
    }

    // Fold the last two butterfly levels into register operations. The
    // order of every sum/product is the same as in the recursive path.
    #[inline]
    fn four(&self, x: &mut [f64], inverse: bool) {
        let (a, b, c, d) = (x[0], x[1], x[2], x[3]);
        let s = &self.secant;
        if inverse {
            let (e, f) = (a + c * s[1], a - c * s[1]);
            let (g, h) = ((b + (d + b) * s[1]) * s[2], (b - (d + b) * s[1]) * s[3]);
            x.copy_from_slice(&[e + g, f + h, f - h, e - g]);
        } else {
            let (e, f) = (a + d, b + c);
            let (g, h) = ((a - d) * s[2], (b - c) * s[3]);
            let t = (g - h) * s[1];
            x.copy_from_slice(&[e + f, g + h + t, (e - f) * s[1], t]);
        }
    }

    // A fixed-size leaf lets the compiler keep the two half transforms
    // in registers. Preserve the recursive butterfly's operation order.
    #[inline]
    fn eight(&self, x: &mut [f64], inverse: bool) {
        let (mut even, mut odd) = ([0.0; 4], [0.0; 4]);
        let secant = &self.secant[4..8];
        if inverse {
            let mut prev = 0.0;
            for i in 0..4 {
                even[i] = x[2 * i];
                odd[i] = x[2 * i + 1] + prev;
                prev = x[2 * i + 1];
            }
            self.four(&mut even, true);
            self.four(&mut odd, true);
            for i in 0..4 {
                let v = odd[i] * secant[i];
                x[i] = even[i] + v;
                x[7 - i] = even[i] - v;
            }
        } else {
            for i in 0..4 {
                even[i] = x[i] + x[7 - i];
                odd[i] = (x[i] - x[7 - i]) * secant[i];
            }
            self.four(&mut even, false);
            self.four(&mut odd, false);
            for i in 0..4 {
                x[2 * i] = even[i];
                x[2 * i + 1] = odd[i] + odd.get(i + 1).copied().unwrap_or(0.0);
            }
        }
    }

    fn forward(&self, x: &mut [f64], tmp: &mut [f64]) {
        let n = x.len();
        if n == 8 {
            self.eight(x, false);
            return;
        }
        if n == 4 {
            self.four(x, false);
            return;
        }
        if n == 2 {
            let (a, b) = (x[0], x[1]);
            x[0] = a + b;
            x[1] = (a - b) * self.secant[1];
            return;
        }
        let h = n / 2;
        let (even, odd) = tmp.split_at_mut(h);
        for i in 0..h {
            even[i] = x[i] + x[n - 1 - i];
            odd[i] = (x[i] - x[n - 1 - i]) * self.secant[h + i];
        }
        self.forward(even, &mut x[..h]);
        self.forward(odd, &mut x[h..]);
        for i in 0..h {
            x[2 * i] = even[i];
            x[2 * i + 1] = odd[i] + odd.get(i + 1).copied().unwrap_or(0.0);
        }
    }

    fn inverse(&self, x: &mut [f64], tmp: &mut [f64]) {
        let n = x.len();
        if n == 8 {
            self.eight(x, true);
            return;
        }
        if n == 4 {
            self.four(x, true);
            return;
        }
        if n == 2 {
            let (a, b) = (x[0], x[1]);
            let v = b * self.secant[1];
            x[0] = a + v;
            x[1] = a - v;
            return;
        }
        let h = n / 2;
        let (even, odd) = tmp.split_at_mut(h);
        let mut prev = 0.0;
        for i in 0..h {
            even[i] = x[2 * i];
            odd[i] = x[2 * i + 1] + prev;
            prev = x[2 * i + 1];
        }
        self.inverse(even, &mut x[..h]);
        self.inverse(odd, &mut x[h..]);
        for i in 0..h {
            let v = odd[i] * self.secant[h + i];
            x[i] = even[i] + v;
            x[n - 1 - i] = even[i] - v;
        }
    }

    // Write transposed rows so both passes have the same access pattern.
    fn columns(&self, src: &[f64], dst: &mut [f64], inverse: bool, workers: usize) {
        let n = self.side;
        let stride = src.len() / n;
        let rows = stride.div_ceil(workers.max(1));
        let run = |(chunk, out): (usize, &mut [f64])| {
            let mut tmp = [0.0; 512];
            for (i, x) in out.chunks_exact_mut(n).enumerate() {
                let col = chunk * rows + i;
                for (value, row) in x.iter_mut().zip(src.chunks_exact(stride)) {
                    *value = row[col];
                }
                let scale = |x: &mut [f64]| {
                    x[0] *= self.dc;
                    for v in &mut x[1..] {
                        *v *= self.scale;
                    }
                };
                if inverse {
                    scale(x);
                    self.inverse(x, &mut tmp[..n]);
                } else {
                    self.forward(x, &mut tmp[..n]);
                    scale(x);
                }
            }
        };
        if workers <= 1 {
            run((0, dst));
        } else {
            dst.par_chunks_mut(n * rows).enumerate().for_each(run);
        }
    }
}

#[test]
fn rectangular_transforms_match_direct_cosine_sums() {
    for (nx, ny) in [(512, 16), (32, 128), (7, 64), (64, 5)] {
        let g = Grid::new(nx, ny, [1.0, 0.9]).unwrap();
        assert_eq!(g.fast_x.is_some(), nx.is_power_of_two());
        assert_eq!(g.fast_y.is_some(), ny.is_power_of_two());
        let src: Vec<_> = (0..nx * ny)
            .map(|i| (i * 37 % 103) as f64 / 103.0 - 0.5)
            .collect();
        for axis in [true, false] {
            let (n, stride) = if axis { (nx, ny) } else { (ny, nx) };
            let mut out = vec![0.0; src.len()];
            g.transform(axis, &src, &mut out, false, 4);
            for k in 0..n {
                let scale = if k == 0 { 1.0 } else { 2.0 };
                let basis: Vec<_> = (0..n)
                    .map(|j| {
                        (scale / n as f64).sqrt()
                            * (std::f64::consts::PI * k as f64 * (j as f64 + 0.5) / n as f64).cos()
                    })
                    .collect();
                for c in 0..stride {
                    let expected = (0..n).map(|j| basis[j] * src[j * stride + c]).sum::<f64>();
                    assert!((out[c * n + k] - expected).abs() < 2e-11);
                }
            }
        }
        let mut a = vec![0.0; src.len()];
        let mut b = a.clone();
        g.transform(true, &src, &mut a, false, 1);
        g.transform(false, &a, &mut b, false, 4);
        g.transform(true, &b, &mut a, true, 12);
        g.transform(false, &a, &mut b, true, 4);
        assert!(src.iter().zip(b).all(|(x, y)| (x - y).abs() < 2e-11));
    }
}
