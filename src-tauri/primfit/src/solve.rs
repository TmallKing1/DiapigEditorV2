//! 统一矩和与 O(1) 最优 `(a, c)` 联合求解器。
//!
//! 给定几何形状后，所有像素矩和均与不透明度 `alpha = a / 255` 无关：
//! - 误差变化量是关于 `alpha` 与三通道颜色 `k_c` 的二次函数；
//! - 固定 `alpha` 时，`k_c` 有闭式解并钳制到 `[0, 255]`；
//! - 消去 `k_c` 后，总误差变化量关于 `alpha` 是一维分段二次凸函数（最多 6 个分段点），
//!   可在 O(1) 时间内求得全局最优 `(a, c)`。

use crate::target::js_round;

/// 与不透明度无关的像素矩和（每项均已乘像素权重 `ω`）。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Moments {
    /// Σ ω · m² · Tr²
    pub q0: f64,
    /// Σ ω · m² · Tr² · B_c
    pub q1: [f64; 3],
    /// Σ ω · m² · Tr² · B_c²
    pub q2: [f64; 3],
    /// Σ ω · m · r_c · Tr（其中 r_c = F0_c − T_c）
    pub l1: [f64; 3],
    /// Σ ω · m · r_c · Tr · B_c
    pub l2: [f64; 3],
    /// Alpha 通道二次项系数：Σ ω · m² · Tr² · (255 − BA)²（非透明模式为 0）
    pub q_extra: f64,
    /// Alpha 通道一次项系数（除以 2）：Σ ω · m · r_A · Tr · (255 − BA)（非透明模式为 0）
    pub l_extra: f64,
    /// 透明背景溢出线性惩罚项系数：λ · 255² · Σ_{TA=0} ω · m（非透明或无惩罚时为 0）
    pub spill: f64,
}

impl Moments {
    /// 给定不透明度 `a ∈ 1..=255`，求最优整数颜色 `0xRRGGBB` 与误差变化量 `delta`。
    #[inline]
    pub(crate) fn eval_at(&self, a: i32) -> (u32, f64) {
        let al = a as f64 / 255.0;
        let g = self.q0;
        let mut color = 0u32;
        let mut delta = al * (2.0 * self.l_extra + self.spill + al * self.q_extra);
        for c in 0..3 {
            let (gb, gbb, rg, rgb) = (self.q1[c], self.q2[c], self.l1[c], self.l2[c]);
            let k = if g > 1e-12 {
                js_round(gb / g - (rg / g) / al).clamp(0.0, 255.0)
            } else {
                0.0
            };
            delta += al * al * k.mul_add(k * g - 2.0 * gb, gbb) + 2.0 * al * k.mul_add(rg, -rgb);
            color = (color << 8) | k as u32;
        }
        if delta.is_finite() {
            (color, delta)
        } else {
            (0, f64::INFINITY)
        }
    }

    /// 给定已有颜色与不透明度 `(a, color)`，直接评估误差变化量（不重算颜色）。
    #[inline]
    pub(crate) fn eval_fixed(&self, a: i32, color: u32) -> f64 {
        let al = a as f64 / 255.0;
        let g = self.q0;
        let mut delta = al * (2.0 * self.l_extra + self.spill + al * self.q_extra);
        for c in 0..3 {
            let k = ((color >> (16 - c * 8)) & 255) as f64;
            let (gb, gbb, rg, rgb) = (self.q1[c], self.q2[c], self.l1[c], self.l2[c]);
            delta += al * al * k.mul_add(k * g - 2.0 * gb, gbb) + 2.0 * al * k.mul_add(rg, -rgb);
        }
        if delta.is_finite() {
            delta
        } else {
            f64::INFINITY
        }
    }

    /// 在 `a ∈ [min_alpha, 255]` 上联合求解最优 `(a, color, delta)`。
    pub(crate) fn solve_best(&self, min_alpha: i32, fallback_a: i32) -> (i32, u32, f64) {
        let min_a = min_alpha.clamp(1, 255);
        let g = self.q0;
        if g <= 1e-12 {
            let a = fallback_a.clamp(min_a, 255);
            let (color, delta) = self.eval_at(a);
            return (a, color, delta);
        }

        let al_min = min_a as f64 / 255.0;

        // 快速路径：先假设三通道均未被 [0, 255] 钳制，直接求全局二次顶点
        let mut a_quad = self.q_extra;
        let mut b_lin = self.l_extra + 0.5 * self.spill;
        for c in 0..3 {
            let (gb, gbb, rg, rgb) = (self.q1[c], self.q2[c], self.l1[c], self.l2[c]);
            a_quad += (gbb - gb * gb / g).max(0.0);
            b_lin += gb * rg / g - rgb;
        }
        let alpha0 = if a_quad > 1e-18 {
            (-b_lin / a_quad).clamp(al_min, 1.0)
        } else if b_lin < 0.0 {
            1.0
        } else {
            al_min
        };

        let mut all_interior = true;
        for c in 0..3 {
            let kc = (self.q1[c] - self.l1[c] / alpha0) / g;
            if kc < 0.0 || kc > 255.0 {
                all_interior = false;
                break;
            }
        }
        if all_interior {
            let a = (js_round(alpha0 * 255.0) as i32).clamp(min_a, 255);
            let (color, delta) = self.eval_at(a);
            return (a, color, delta);
        }

        // 慢速路径：收集 [al_min, 1.0] 与最多 6 个通道钳制转折点
        let mut knots = [0.0f64; 8];
        let mut n_knots = 2;
        knots[0] = al_min;
        knots[1] = 1.0;
        for c in 0..3 {
            let gb = self.q1[c];
            let rg = self.l1[c];
            if gb.abs() > 1e-18 {
                let t0 = rg / gb;
                if t0 > al_min && t0 < 1.0 {
                    knots[n_knots] = t0;
                    n_knots += 1;
                }
            }
            let d255 = gb - 255.0 * g;
            if d255.abs() > 1e-18 {
                let t1 = rg / d255;
                if t1 > al_min && t1 < 1.0 {
                    knots[n_knots] = t1;
                    n_knots += 1;
                }
            }
        }
        knots[..n_knots].sort_by(f64::total_cmp);

        // 先评估端点 min_a 与 255（平局取更小 a）
        let (c_min, d_min) = self.eval_at(min_a);
        let mut best = (min_a, c_min, d_min);
        if min_a < 255 {
            let (c_max, d_max) = self.eval_at(255);
            if d_max < best.2 {
                best = (255, c_max, d_max);
            }
        }

        for w in knots[..n_knots].windows(2) {
            let (lo, hi) = (w[0], w[1]);
            if hi - lo < 1e-9 {
                continue;
            }
            let mid = 0.5 * (lo + hi);
            let mut aq = self.q_extra;
            let mut bl = self.l_extra + 0.5 * self.spill;
            for c in 0..3 {
                let (gb, gbb, rg, rgb) = (self.q1[c], self.q2[c], self.l1[c], self.l2[c]);
                let kc = (gb - rg / mid) / g;
                if kc <= 0.0 {
                    aq += gbb;
                    bl -= rgb;
                } else if kc >= 255.0 {
                    aq += 255.0 * (255.0 * g - 2.0 * gb) + gbb;
                    bl += 255.0 * rg - rgb;
                } else {
                    aq += (gbb - gb * gb / g).max(0.0);
                    bl += gb * rg / g - rgb;
                }
            }
            let alpha = if aq > 1e-18 {
                (-bl / aq).clamp(lo, hi)
            } else if bl < 0.0 {
                hi
            } else {
                lo
            };
            let a = (js_round(alpha * 255.0) as i32).clamp(min_a, 255);
            let (color, delta) = self.eval_at(a);
            if delta < best.2 || (delta == best.2 && a < best.0) {
                best = (a, color, delta);
            }
        }

        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    fn random_moments(rng: &mut Rng, transparent: bool, with_spill: bool, zero_bg: bool) -> Moments {
        let count = 4 + rng.int(40);
        let mut m = Moments::default();
        for _ in 0..count {
            let cov = 0.1 + 0.9 * rng.next();
            let tr = 0.2 + 0.8 * rng.next();
            let wt = 1.0 + 4.0 * rng.next();
            let w_q = wt * cov * cov * tr * tr;
            let w_l = wt * cov * tr;
            m.q0 += w_q;
            for c in 0..3 {
                let b = if zero_bg { 0.0 } else { rng.next() * 255.0 };
                let t = rng.next() * 255.0;
                let f0 = if zero_bg {
                    0.0
                } else {
                    (b + (rng.next() - 0.5) * 180.0).clamp(0.0, 255.0)
                };
                let r = f0 - t;
                m.q1[c] += w_q * b;
                m.q2[c] += w_q * b * b;
                m.l1[c] += w_l * r;
                m.l2[c] += w_l * r * b;
            }
            if transparent {
                let ba = if zero_bg { 0.0 } else { rng.next() * 255.0 };
                let rem = 255.0 - ba;
                let ta = if with_spill && rng.next() < 0.3 { 0.0 } else { rng.next() * 255.0 };
                let ra = if zero_bg { 0.0 } else { rng.next() * 255.0 } - ta;
                m.q_extra += w_q * rem * rem;
                m.l_extra += w_l * ra * rem;
                if with_spill && ta == 0.0 {
                    m.spill += 16.0 * 65025.0 * wt * cov;
                }
            }
        }
        m
    }

    #[test]
    fn solve_best_matches_bruteforce_alpha_sweep() {
        let mut rng = Rng::new(202612);
        for case in 0..400 {
            let transparent = case % 2 == 1;
            let with_spill = case % 4 == 3;
            let zero_bg = case % 5 == 0;
            let min_alpha = if transparent { 1 } else { 24 };
            let m = random_moments(&mut rng, transparent, with_spill, zero_bg);

            let (best_a, best_c, best_d) = m.solve_best(min_alpha, 128);
            assert!((min_alpha..=255).contains(&best_a));
            assert_eq!((best_c, best_d), m.eval_at(best_a));

            let mut brute_best = (min_alpha, 0u32, f64::INFINITY);
            for a in min_alpha..=255 {
                let (c, d) = m.eval_at(a);
                if d < brute_best.2 {
                    brute_best = (a, c, d);
                }
            }

            // 连续极小值取整到最近整数 alpha 最多差 1 个离散档位附近的舍入微差
            let tol = 1e-3 * brute_best.2.abs().max(1.0) + 50.0;
            assert!(
                best_d <= brute_best.2 + tol,
                "case {case}: solve_best ({best_a}, {best_d}) 明显差于暴力最优 ({}, {})",
                brute_best.0,
                brute_best.2
            );
        }
    }

    #[test]
    fn solve_best_handles_occluded_moments() {
        let m = Moments::default();
        let (a, c, d) = m.solve_best(24, 150);
        assert_eq!(a, 150);
        assert_eq!(c, 0);
        assert_eq!(d, 0.0);
    }
}
