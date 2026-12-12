//! 软边候选的快速评估。
//!
//! 软边图元的覆盖率 m 逐像素不同，误差变化量要用到按 m² 和按 m 加权的逐像素求和，不能像硬边那样用
//! 按行前缀和；直接逐像素求和的开销与图元面积成正比。
//!
//! 这里把逐像素的量预先算好，并逐级 2×2 求和成一组缩小的画面。m 在图元内部变化平缓，所以大图元可以在
//! 缩小的画面上、按每格中心的 m 近似求和：格内各量的和是精确的，只有 m 取了格中心的值。选哪一级由图元的
//! 短边决定，保证短边上至少有 MIN_SAMPLES_* 格，于是一个候选的开销大致不随面积增长。
//! 近似值只用来在搜索里比较候选；选定的图元要在第 0 级（逐像素，精确）复算。
//!
//! 贪心搜索与精修共用同一种格子。记上面图元的透过率为 g（贪心时为 1）、下面的画面为 B、
//! r = 去掉该图元后的最终画面 − 目标：
//! - 按 m² 加权的 8 个：g²、g²B（3 通道）、g²B²（3 通道）、g²(255 − A)²；
//! - 按 m 加权的 8 个：r·g（3 通道）、r·g·B（3 通道）、rA·g·(255 − A)、透明背景权重（仅贪心透明模式使用）。
//! 不保留透明度时 Alpha 项与透明背景权重均为 0。

use std::sync::OnceLock;

use rayon::prelude::*;

use crate::raster::{gradient_kernel, rasterize_scaled, trig, Shape, KIND_LINEAR, KIND_RADIAL};

pub(crate) const CELL: usize = 16;
pub(crate) const QUAD: usize = 8;
pub(crate) const LIN: usize = CELL - QUAD;
/// 图元短边上至少要有这么多格。单向渐变与光带的外框是硬边（格中心只有「在内 / 在外」两种），
/// 近似偏差比径向大，所以多取一倍。
const MIN_SAMPLES_RADIAL: i32 = 8;
const MIN_SAMPLES_RECT: i32 = 16;

const RADIAL_LUT_N: usize = 1024;

fn radial_lut() -> &'static [f64; RADIAL_LUT_N + 1] {
    static LUT: OnceLock<[f64; RADIAL_LUT_N + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0; RADIAL_LUT_N + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = gradient_kernel((i as f64 / RADIAL_LUT_N as f64).sqrt());
        }
        table
    })
}

#[inline(always)]
fn radial_kernel_sq(lut: &[f64; RADIAL_LUT_N + 1], r2: f64) -> f64 {
    if r2 <= 0.0 {
        1.0
    } else if r2 >= 1.0 {
        0.0
    } else {
        let pos = r2 * RADIAL_LUT_N as f64;
        let idx = pos as usize;
        let frac = pos - idx as f64;
        let lo = lut[idx];
        lo + frac * (lut[idx + 1] - lo)
    }
}

struct Level {
    w: usize,
    h: usize,
    data: Vec<f32>,
}

pub(crate) struct SoftPyramid {
    orig_w: usize,
    orig_h: usize,
    transparent: bool,
    /// 不存满分辨率级：levels[0] 为 2×2 降采样，之后每级宽高继续减半（向上取整）
    levels: Vec<Level>,
}

impl SoftPyramid {
    pub(crate) fn new(width: usize, height: usize, transparent: bool) -> Self {
        let mut levels = Vec::new();
        let (mut w, mut h) = (width, height);
        while w.min(h) >= 16 {
            w = (w + 1) / 2;
            h = (h + 1) / 2;
            levels.push(Level { w, h, data: vec![0.0f32; w * h * CELL] });
        }
        SoftPyramid { orig_w: width, orig_h: height, transparent, levels }
    }

    /// 把行范围向外扩到最粗一级的格子边界：刷新这个范围后，范围内每一级的格子都只含刷新过的行。
    pub(crate) fn aligned(&self, y0: usize, y1: usize) -> (usize, usize) {
        if self.levels.is_empty() {
            return (y0, y1);
        }
        let block = 1usize << self.levels.len();
        (y0 / block * block, ((y1 / block + 1) * block - 1).min(self.orig_h - 1))
    }

    /// 仅刷新矩形区域 `(x0..=x1, y0..=y1)` 对应的各降采样级；`fill(pixel, acc)` 将单个源像素累加进 `acc`。
    pub(crate) fn refresh_region(
        &mut self,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
        pool: Option<&rayon::ThreadPool>,
        fill: impl Fn(usize, &mut [f64; CELL]) + Sync,
    ) {
        if self.levels.is_empty() || self.orig_w == 0 || self.orig_h == 0 {
            return;
        }
        let x0 = x0.min(self.orig_w - 1);
        let x1 = x1.min(self.orig_w - 1);
        let y0 = y0.min(self.orig_h - 1);
        let y1 = y1.min(self.orig_h - 1);
        if x0 > x1 || y0 > y1 {
            return;
        }

        // levels[0]：直接由源像素 2×2 归约写入 f32
        {
            let (orig_w, orig_h) = (self.orig_w, self.orig_h);
            let dst = &mut self.levels[0];
            let (cx0, cx1) = (x0 >> 1, (x1 >> 1).min(dst.w - 1));
            let (cy0, cy1) = (y0 >> 1, (y1 >> 1).min(dst.h - 1));
            let dst_stride = dst.w * CELL;
            let fill_row = |(row_off, row_slice): (usize, &mut [f32])| {
                let cy = cy0 + row_off;
                let sy_end = (cy * 2 + 2).min(orig_h);
                for cx in cx0..=cx1 {
                    let mut sum = [0.0f64; CELL];
                    let sx_end = (cx * 2 + 2).min(orig_w);
                    for sy in (cy * 2)..sy_end {
                        let row_base = sy * orig_w;
                        for sx in (cx * 2)..sx_end {
                            fill(row_base + sx, &mut sum);
                        }
                    }
                    let o = cx * CELL;
                    for (out, &v) in row_slice[o..o + CELL].iter_mut().zip(&sum) {
                        *out = v as f32;
                    }
                }
            };
            let dst_slice = &mut dst.data[cy0 * dst_stride..(cy1 + 1) * dst_stride];
            if let Some(pool) = pool.filter(|_| (cy1 - cy0 + 1) * (cx1 - cx0 + 1) >= 1024) {
                pool.install(|| dst_slice.par_chunks_mut(dst_stride).enumerate().for_each(fill_row));
            } else {
                dst_slice.chunks_mut(dst_stride).enumerate().for_each(fill_row);
            }
        }

        for l in 1..self.levels.len() {
            let (lower, upper) = self.levels.split_at_mut(l);
            let (src, dst) = (&lower[l - 1], &mut upper[0]);
            let shift = l + 1;
            let (ly0, ly1) = (y0 >> shift, (y1 >> shift).min(dst.h - 1));
            let (lx0, lx1) = (x0 >> shift, (x1 >> shift).min(dst.w - 1));
            let dst_stride = dst.w * CELL;
            let reduce_row = |(row_off, row_slice): (usize, &mut [f32])| {
                let y = ly0 + row_off;
                let sy_end = (y * 2 + 2).min(src.h);
                for x in lx0..=lx1 {
                    let mut sum = [0.0f64; CELL];
                    let sx_end = (x * 2 + 2).min(src.w);
                    for sy in (y * 2)..sy_end {
                        for sx in (x * 2)..sx_end {
                            let o = (sy * src.w + sx) * CELL;
                            for (acc, &v) in sum.iter_mut().zip(&src.data[o..o + CELL]) {
                                *acc += v as f64;
                            }
                        }
                    }
                    let o = x * CELL;
                    for (out, &v) in row_slice[o..o + CELL].iter_mut().zip(&sum) {
                        *out = v as f32;
                    }
                }
            };
            let dst_slice = &mut dst.data[ly0 * dst_stride..(ly1 + 1) * dst_stride];
            if let Some(pool) = pool.filter(|_| (ly1 - ly0 + 1) * (lx1 - lx0 + 1) >= 1024) {
                pool.install(|| dst_slice.par_chunks_mut(dst_stride).enumerate().for_each(reduce_row));
            } else {
                dst_slice.chunks_mut(dst_stride).enumerate().for_each(reduce_row);
            }
        }
    }

    /// 图元 s 该用哪一级；过小或无降采样级时返回 None（调用方走精确逐像素求和）。
    fn level_for(&self, s: &Shape) -> Option<usize> {
        if self.levels.is_empty() {
            return None;
        }
        let side = s.w.min(s.h);
        let min = if s.k == KIND_RADIAL { MIN_SAMPLES_RADIAL } else { MIN_SAMPLES_RECT };
        if (side >> 1) < min {
            return None;
        }
        let mut idx = 0;
        while idx + 1 < self.levels.len() && (side >> (idx + 2)) >= min {
            idx += 1;
        }
        Some(idx)
    }

    /// 图元覆盖范围内的近似加权和；小图元返回 None，由调用方直接走精确逐像素求和。
    /// lines 至少要有 画面高 × 3 个元素。
    pub(crate) fn sums(&self, s: &Shape, lines: &mut [i32]) -> Option<([f64; QUAD], [f64; LIN])> {
        let idx = self.level_for(s)?;
        let level = &self.levels[idx];
        let step = (1usize << (idx + 1)) as f64;
        let rows = rasterize_scaled(s, 1.0 / step, level.w, level.h, lines);
        let (cos, sin) = trig(s.r);
        let (inv_w, inv_h) = (1.0 / s.w as f64, 1.0 / s.h as f64);
        let (step_x, step_y) = (cos * step, -sin * step);
        let mut quad = [0.0f64; QUAD];
        let mut lin = [0.0f64; LIN];
        let transparent = self.transparent;

        #[inline(always)]
        fn accum(m: f64, cell: &[f32], quad: &mut [f64; QUAD], lin: &mut [f64; LIN], transparent: bool) {
            let m2 = m * m;
            if transparent {
                for (acc, &v) in quad.iter_mut().zip(&cell[..QUAD]) {
                    *acc += m2 * v as f64;
                }
                for (acc, &v) in lin.iter_mut().zip(&cell[QUAD..]) {
                    *acc += m * v as f64;
                }
            } else {
                for (acc, &v) in quad[..7].iter_mut().zip(&cell[..7]) {
                    *acc += m2 * v as f64;
                }
                for (acc, &v) in lin[..6].iter_mut().zip(&cell[QUAD..QUAD + 6]) {
                    *acc += m * v as f64;
                }
            }
        }

        if s.k == KIND_RADIAL {
            let lut = radial_lut();
            let (du, dv) = (2.0 * step_x * inv_w, 2.0 * step_y * inv_h);
            for line in lines[..rows * 3].chunks_exact(3) {
                let (y, x1, x2) = (line[0] as usize, line[1] as usize, line[2] as usize);
                let dx = (x1 as f64 + 0.5) * step - s.x as f64;
                let dy = (y as f64 + 0.5) * step - s.y as f64;
                let mut u = 2.0 * (dx * cos + dy * sin) * inv_w;
                let mut v = 2.0 * (-dx * sin + dy * cos) * inv_h;
                let o = (y * level.w + x1) * CELL;
                for cell in level.data[o..o + (x2 - x1 + 1) * CELL].chunks_exact(CELL) {
                    let r2 = u * u + v * v;
                    u += du;
                    v += dv;
                    if r2 >= 1.0 {
                        continue;
                    }
                    let m = radial_kernel_sq(lut, r2);
                    accum(m, cell, &mut quad, &mut lin, transparent);
                }
            }
        } else if s.k == KIND_LINEAR {
            let ds = step_x * inv_w / 0.860;
            for line in lines[..rows * 3].chunks_exact(3) {
                let (y, x1, x2) = (line[0] as usize, line[1] as usize, line[2] as usize);
                let dx = (x1 as f64 + 0.5) * step - s.x as f64;
                let dy = (y as f64 + 0.5) * step - s.y as f64;
                let lx = dx * cos + dy * sin;
                let mut t = (lx * inv_w + 0.5 - 0.120) / 0.860;
                let o = (y * level.w + x1) * CELL;
                for cell in level.data[o..o + (x2 - x1 + 1) * CELL].chunks_exact(CELL) {
                    let cur = t;
                    t += ds;
                    if cur >= 1.0 {
                        continue;
                    }
                    let m = gradient_kernel(cur);
                    accum(m, cell, &mut quad, &mut lin, transparent);
                }
            }
        } else {
            let du = 2.0 * step_x * inv_w;
            const INV_SPAN: f64 = 1.0 / 0.830;
            for line in lines[..rows * 3].chunks_exact(3) {
                let (y, x1, x2) = (line[0] as usize, line[1] as usize, line[2] as usize);
                let dx = (x1 as f64 + 0.5) * step - s.x as f64;
                let dy = (y as f64 + 0.5) * step - s.y as f64;
                let mut u = 2.0 * (dx * cos + dy * sin) * inv_w;
                let o = (y * level.w + x1) * CELL;
                for cell in level.data[o..o + (x2 - x1 + 1) * CELL].chunks_exact(CELL) {
                    let s_band = (u.abs() - 0.145) * INV_SPAN;
                    u += du;
                    if s_band >= 1.0 {
                        continue;
                    }
                    let m = gradient_kernel(s_band);
                    accum(m, cell, &mut quad, &mut lin, transparent);
                }
            }
        }
        Some((quad, lin))
    }
}

#[cfg(test)]
mod tests {
    use crate::fitter::{FitOptions, Fitter};
    use crate::raster::Shape;
    use crate::rng::Rng;

    const W: usize = 96;
    const H: usize = 72;

    /// 平缓的底色加噪声
    fn target(rng: &mut Rng) -> Vec<u8> {
        let mut data = vec![0u8; W * H * 3];
        for y in 0..H {
            for x in 0..W {
                for c in 0..3 {
                    let smooth = 40.0 + 150.0 * (x as f64 / W as f64) * (c as f64 + 1.0) / 3.0 + 40.0 * (y as f64 / H as f64);
                    data[(y * W + x) * 3 + c] = (smooth + rng.next() * 30.0) as u8;
                }
            }
        }
        data
    }

    fn fitter(transparent: bool) -> Fitter {
        let mut rng = Rng::new(7);
        let options = FitOptions { kinds: vec![1, 2, 3, 4, 5, 6], ..FitOptions::default() };
        let data = target(&mut rng);
        let mut fit = if transparent {
            let alpha = (0..W * H).map(|p| if (p % W) < W / 3 { 0 } else { 200 + (p % 50) as u8 }).collect();
            Fitter::new_alpha(data, W, H, alpha, &options)
        } else {
            Fitter::new(data, W, H, &options)
        };
        // 先叠几个图元，让画面不是一片纯色
        let mut scratch = fit.scratch();
        for (i, k) in [2u8, 4, 1, 5, 6, 3, 4].into_iter().enumerate() {
            let mut s = Shape { k, x: 10 + 12 * i as i32, y: 8 + 9 * i as i32, w: 50 - 4 * i as i32, h: 20 + 5 * i as i32, r: 25 * i as i32, a: 90 + 20 * i as i32, c: 0, delta: 0.0 };
            fit.evaluate(&mut s, &mut scratch);
            fit.add(&s);
        }
        fit
    }

    fn soft_shape(rng: &mut Rng, min: i32, max: i32) -> Shape {
        let size = |rng: &mut Rng| min + rng.int((max - min + 1) as usize) as i32;
        Shape {
            k: 4 + rng.int(3) as u8,
            x: rng.int(W + 1) as i32,
            y: rng.int(H + 1) as i32,
            w: size(rng),
            h: size(rng),
            r: rng.int(360) as i32,
            a: 20 + rng.int(236) as i32,
            c: 0,
            delta: 0.0,
        }
    }

    #[test]
    fn small_shapes_match_the_per_pixel_formula() {
        for transparent in [false, true] {
            let fit = fitter(transparent);
            let mut scratch = fit.scratch();
            let mut rng = Rng::new(11);
            let mut checked = 0;
            for _ in 0..400 {
                // 短边不到 16：一定落在第 0 级
                let mut fast = soft_shape(&mut rng, 1, 15);
                let mut exact = fast;
                let a = fit.evaluate_search(&mut fast, &mut scratch);
                let b = fit.evaluate(&mut exact, &mut scratch);
                if !b.is_finite() {
                    assert!(!a.is_finite(), "{fast:?}");
                    continue;
                }
                assert!((a - b).abs() <= 1e-9 * b.abs().max(1.0) + 1e-6, "{a} vs {b}: {fast:?}");
                assert_eq!(fast.c, exact.c, "{fast:?}");
                checked += 1;
            }
            assert!(checked > 300);
        }
    }

    #[test]
    fn large_shapes_are_close_to_the_per_pixel_formula() {
        for transparent in [false, true] {
            let fit = fitter(transparent);
            let mut scratch = fit.scratch();
            let mut rng = Rng::new(13);
            let (mut worst, mut checked) = (0.0f64, 0);
            for _ in 0..400 {
                let mut fast = soft_shape(&mut rng, 16, 90);
                let mut exact = fast;
                let a = fit.evaluate_search(&mut fast, &mut scratch);
                let b = fit.evaluate(&mut exact, &mut scratch);
                assert!(a.is_finite() && b.is_finite(), "{fast:?}");
                // 相对「不放这个图元也不换颜色」的尺度：用目标图总误差作参照
                worst = worst.max((a - b).abs() / fit.error());
                checked += 1;
            }
            assert_eq!(checked, 400);
            assert!(worst < 0.02, "近似偏差占整图误差的比例过大：{worst}");
        }
    }

    #[test]
    fn incremental_refresh_matches_a_full_rebuild() {
        for transparent in [false, true] {
            let mut fit = fitter(transparent);
            let mut scratch = fit.scratch();
            let mut rng = Rng::new(17);
            let shapes: Vec<Shape> = (0..300).map(|_| soft_shape(&mut rng, 1, 90)).collect();
            let before: Vec<f64> = shapes.iter().map(|s| fit.evaluate_search(&mut s.clone(), &mut scratch)).collect();
            // 整体重算一遍评估数据：结果应与逐次 add 时增量刷新的一致
            fit.refresh_all();
            for (s, old) in shapes.iter().zip(&before) {
                let new = fit.evaluate_search(&mut s.clone(), &mut scratch);
                assert!((new - old).abs() <= 1e-6 * old.abs().max(1.0) + 1e-3 || (!new.is_finite() && !old.is_finite()), "{new} vs {old}: {s:?}");
            }
        }
    }

    #[test]
    fn radial_lut_matches_exact_kernel() {
        let lut = super::radial_lut();
        for i in 0..=2000 {
            let r2 = i as f64 / 2000.0;
            let got = super::radial_kernel_sq(lut, r2);
            let want = super::gradient_kernel(r2.sqrt());
            let tol = if r2 >= 0.01 { 2e-4 } else { 5e-3 };
            assert!((got - want).abs() <= tol, "r2={r2}: {got} vs {want}");
        }
    }
}
