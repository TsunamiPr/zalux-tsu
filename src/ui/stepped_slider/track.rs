//! Vẽ dải thanh kéo phân nấc Flat 2.5D Filleted (không kẻ viền giữa các nấc đã đi qua).
use super::super::theme::{hexa, Palette};
use crate::ui::zoom::{logical, px};
use gpui::{
    linear_color_stop, linear_gradient, point, Bounds, Path, PathBuilder, Pixels, Window,
};

pub(super) const TRACK_PAD_X: f32 = 12.0;

#[derive(Clone, Copy)]
pub enum Scale {
    Progressive,
    #[allow(dead_code)] // Các dãy không biểu thị độ lớn dùng nấc đều.
    Uniform,
    Bipolar,
}

#[derive(Clone, Copy)]
pub(super) struct Track {
    pub scale: Scale,
    pub last: usize,
    pub default: usize,
    pub pos: f32,
    pub plump: f32,
    pub dragging: bool,
    pub disabled: bool,
}

impl Track {
    fn node_radius(self, i: usize) -> f32 {
        match self.scale {
            Scale::Uniform => 5.2,
            Scale::Progressive => 4.2 + 2.6 * i as f32 / self.last as f32,
            Scale::Bipolar => {
                let span = self.default.max(self.last - self.default).max(1);
                4.8 + 1.6 * i.abs_diff(self.default) as f32 / span as f32
            }
        }
    }

    fn interp_radius(self, t: f32) -> f32 {
        let lo = (t.floor() as usize).min(self.last);
        let hi = (t.ceil() as usize).min(self.last);
        let frac = t - lo as f32;
        let r0 = self.node_radius(lo);
        let r1 = self.node_radius(hi);
        r0 + (r1 - r0) * frac
    }

    pub(super) fn origin_idx(self) -> usize {
        if matches!(self.scale, Scale::Bipolar) {
            self.default
        } else {
            0
        }
    }

    #[cfg(test)]
    fn fill_range(self) -> (usize, usize) {
        let start = self.origin_idx();
        let selected = self.pos.round().clamp(0.0, self.last as f32) as usize;
        (start.min(selected), start.max(selected))
    }

    pub(super) fn x_for_pos(bounds: Bounds<Pixels>, last: usize, pos: f32) -> f32 {
        let width = logical(bounds.size.width);
        let span = (width - TRACK_PAD_X * 2.0).max(1.0);
        logical(bounds.left()) + TRACK_PAD_X + (pos / last.max(1) as f32) * span
    }

    pub(super) fn paint(self, bounds: Bounds<Pixels>, pal: Palette, window: &mut Window) {
        if self.last == 0 {
            return;
        }
        let span = (logical(bounds.size.width) - TRACK_PAD_X * 2.0).max(1.0);
        let spacing = span / self.last as f32;
        if spacing <= 0.0 {
            return;
        }
        let scale_k = (spacing / 22.0).min(1.0);
        let x_at = |t: f32| logical(bounds.left()) + TRACK_PAD_X + t * spacing;
        let cy = logical(bounds.center().y);

        // 1. Dải nền (chưa tô): đường thẳng + các nấc tròn thực + cung nối lõm nhỏ 2.6px.
        let track_stations: Vec<(f32, f32)> = (0..=self.last)
            .map(|i| (x_at(i as f32), self.node_radius(i) * scale_k))
            .collect();
        let track_h = 2.1 * scale_k;
        let track_f = 2.6 * scale_k;

        if let Some(groove_top) = build_filleted_path(&track_stations, cy - 0.8, track_h, track_f) {
            window.paint_path(
                groove_top,
                hexa(0x000000, if pal.is_dark { 0.34 } else { 0.12 }),
            );
        }
        if let Some(groove_bot) = build_filleted_path(&track_stations, cy + 0.8, track_h, track_f) {
            window.paint_path(
                groove_bot,
                hexa(0xffffff, if pal.is_dark { 0.09 } else { 0.65 }),
            );
        }
        if let Some(track_fill) = build_filleted_path(&track_stations, cy, track_h, track_f) {
            let (top, bot) = if pal.is_dark {
                (hexa(0x283548, 0.96), hexa(0x1f2a3a, 0.96))
            } else {
                (hexa(0xd5dee8, 0.96), hexa(0xcbd5e1, 0.96))
            };
            window.paint_path(
                track_fill,
                linear_gradient(
                    180.0,
                    linear_color_stop(top, 0.0),
                    linear_color_stop(bot, 1.0),
                ),
            );
        }

        // 2. Dải chất lỏng đã tô (liền khối từ gốc đến đầu kéo liên tục `pos`).
        let pos = self.pos.clamp(0.0, self.last as f32);
        let cur_x = x_at(pos);
        let origin_idx = self.origin_idx();
        let origin_f = origin_idx as f32;
        let taut_swell = if self.dragging { 0.7 } else { 0.0 } + self.plump * 1.15;
        let lead_r = (self.interp_radius(pos) + 1.55 + taut_swell).max(5.0) * scale_k;
        let liq_h = 2.4 * scale_k;
        let liq_f = 3.0 * scale_k;

        let mut liquid_stations: Vec<(f32, f32)> = Vec::with_capacity(self.last + 2);
        let dist_from_origin = (pos - origin_f).abs();
        if dist_from_origin < 0.06 {
            liquid_stations.push((cur_x, lead_r));
        } else if pos >= origin_f {
            for i in origin_idx..=self.last {
                let xi = x_at(i as f32);
                let ri = (self.node_radius(i) + 0.55) * scale_k;
                if (i as f32) < pos - 0.14 && (cur_x - xi) > (ri + lead_r) * 0.72 {
                    liquid_stations.push((xi, ri));
                }
            }
            liquid_stations.push((cur_x, lead_r));
        } else {
            liquid_stations.push((cur_x, lead_r));
            for i in 0..=origin_idx {
                let xi = x_at(i as f32);
                let ri = (self.node_radius(i) + 0.55) * scale_k;
                if (i as f32) > pos + 0.14 && (xi - cur_x) > (ri + lead_r) * 0.72 {
                    liquid_stations.push((xi, ri));
                }
            }
        }

        let alpha_mul = if self.disabled { 0.45 } else { 1.0 };

        // Đổ bóng nhẹ 2.5D phía dưới dải active.
        if let Some(shadow_path) =
            build_filleted_path(&liquid_stations, cy + 1.1, liq_h, liq_f)
        {
            window.paint_path(
                shadow_path,
                pal.accent.opacity((if pal.is_dark { 0.28 } else { 0.22 }) * alpha_mul),
            );
        }
        // Mép bắt sáng mỏng 2.5D phía trên.
        if let Some(rim_top) = build_filleted_path(&liquid_stations, cy - 0.75, liq_h, liq_f) {
            window.paint_path(
                rim_top,
                hexa(0xffffff, (if pal.is_dark { 0.26 } else { 0.36 }) * alpha_mul),
            );
        }
        // Thân dải màu phẳng (flat 2.5D).
        if let Some(liq_fill) = build_filleted_path(&liquid_stations, cy, liq_h, liq_f) {
            window.paint_path(liq_fill, pal.accent.opacity(alpha_mul));
        }

        // Chấm tâm nhỏ tinh tế trên đầu kéo hiện tại.
        let pip_r = (if self.dragging { 2.4 } else { 1.9 }) * scale_k;
        let pip_alpha = (if self.dragging { 0.92 } else { 0.46 }) * alpha_mul;
        if let Some(pip) = build_circle_path(cur_x, cy, pip_r) {
            window.paint_path(pip, pal.accent_ink.opacity(pip_alpha));
        }
    }
}

fn build_circle_path(cx: f32, cy: f32, r: f32) -> Option<Path> {
    if r <= 0.1 {
        return None;
    }
    let pt = |x: f32, y: f32| point(px(x), px(y));
    let mut pb = PathBuilder::fill();
    pb.move_to(pt(cx - r, cy));
    pb.arc_to(pt(r, r), px(0.0), false, true, pt(cx + r, cy));
    pb.arc_to(pt(r, r), px(0.0), false, true, pt(cx - r, cy));
    pb.close();
    pb.build().ok()
}

/// Dựng đường bao duy nhất cho dãy nút tròn nối nhau bằng thanh ngang thẳng + cung nối lõm nhỏ.
/// Đảm bảo không tự cắt ngay cả khi 2 trạm ở sát nhau trong lúc kéo liên tục.
fn build_filleted_path(
    stations: &[(f32, f32)],
    cy: f32,
    bar_half_h: f32,
    fillet_r: f32,
) -> Option<Path> {
    let n = stations.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        let (x, r) = stations[0];
        return build_circle_path(x, cy, r);
    }

    let join = |r: f32, f: f32| -> (f32, f32, f32) {
        let r_eff = r.max(bar_half_h + 0.5);
        let hy = bar_half_h + f;
        let sum = r_eff + f;
        let dx = (sum * sum - hy * hy).max(0.0).sqrt();
        let k = r_eff / sum;
        (dx, dx * k, hy * k)
    };

    // Tính bán kính fillet an toàn cho từng cặp liên tiếp để tránh đảo chiều đoạn thẳng.
    let mut pair_f = Vec::with_capacity(n - 1);
    for i in 0..(n - 1) {
        let (x1, r1) = stations[i];
        let (x2, r2) = stations[i + 1];
        let span = (x2 - x1).max(0.01);
        let mut f = fillet_r;
        let (d1, _, _) = join(r1, f);
        let (d2, _, _) = join(r2, f);
        if d1 + d2 > span - 0.4 {
            // Thu nhỏ fillet cho cặp quá gần để không tự cắt.
            f = 0.2;
        }
        pair_f.push(f);
    }

    let pt = |x: f32, y: f32| point(px(x), px(y));
    let mut pb = PathBuilder::fill();
    let (x0, r0) = stations[0];
    let (xl, rl) = stations[n - 1];

    pb.move_to(pt(x0 - r0, cy));

    // Nửa trên: trái → phải.
    for i in 0..(n - 1) {
        let (x1, r1) = stations[i];
        let (x2, r2) = stations[i + 1];
        let f = pair_f[i];
        let (d1, ax, ay) = join(r1, f);
        let (d2, bx, by) = join(r2, f);
        let bridge_start = x1 + d1;
        let bridge_end = x2 - d2;

        if bridge_end > bridge_start + 0.25 {
            pb.arc_to(pt(r1, r1), px(0.0), false, true, pt(x1 + ax, cy - ay));
            pb.arc_to(pt(f, f), px(0.0), false, false, pt(bridge_start, cy - bar_half_h));
            pb.line_to(pt(bridge_end, cy - bar_half_h));
            pb.arc_to(pt(f, f), px(0.0), false, false, pt(x2 - bx, cy - by));
        } else {
            // Hai vòng tròn rất gần nhau: nối thẳng đỉnh để giữ biên lồi sạch.
            pb.arc_to(pt(r1, r1), px(0.0), false, true, pt(x1, cy - r1));
            pb.line_to(pt(x2, cy - r2));
        }
    }
    pb.arc_to(pt(rl, rl), px(0.0), false, true, pt(xl + rl, cy));

    // Nửa dưới: phải → trái (đối xứng).
    for i in (0..(n - 1)).rev() {
        let (x1, r1) = stations[i];
        let (x2, r2) = stations[i + 1];
        let f = pair_f[i];
        let (d1, ax, ay) = join(r1, f);
        let (d2, bx, by) = join(r2, f);
        let bridge_start = x1 + d1;
        let bridge_end = x2 - d2;

        if bridge_end > bridge_start + 0.25 {
            pb.arc_to(pt(r2, r2), px(0.0), false, true, pt(x2 - bx, cy + by));
            pb.arc_to(pt(f, f), px(0.0), false, false, pt(bridge_end, cy + bar_half_h));
            pb.line_to(pt(bridge_start, cy + bar_half_h));
            pb.arc_to(pt(f, f), px(0.0), false, false, pt(x1 + ax, cy + ay));
        } else {
            pb.arc_to(pt(r2, r2), px(0.0), false, true, pt(x2, cy + r2));
            pb.line_to(pt(x1, cy + r1));
        }
    }
    pb.arc_to(pt(r0, r0), px(0.0), false, true, pt(x0 - r0, cy));
    pb.close();
    pb.build().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bipolar_fills_from_neutral_in_both_directions() {
        let mut track = Track {
            scale: Scale::Bipolar,
            last: 4,
            pos: 2.0,
            default: 2,
            plump: 0.0,
            dragging: false,
            disabled: false,
        };
        assert_eq!(track.fill_range(), (2, 2));
        assert_eq!(track.node_radius(0), track.node_radius(4));
        track.pos = 0.0;
        assert_eq!(track.fill_range(), (0, 2));
        track.pos = 3.0;
        assert_eq!(track.fill_range(), (2, 3));
        track.scale = Scale::Progressive;
        assert_eq!(track.fill_range(), (0, 3));
        assert!(track.node_radius(0) > 0.0 && track.node_radius(0) < track.node_radius(4));
        track.scale = Scale::Uniform;
        assert_eq!(track.node_radius(0), track.node_radius(4));
    }

    #[test]
    fn filleted_path_handles_close_and_single_stations() {
        assert!(build_filleted_path(&[(20.0, 6.0)], 18.0, 2.4, 3.0).is_some());
        assert!(build_filleted_path(&[(20.0, 6.0), (24.0, 7.5)], 18.0, 2.4, 3.0).is_some());
        assert!(build_filleted_path(&[(20.0, 4.5), (80.0, 6.0), (140.0, 7.5)], 18.0, 2.4, 3.0)
            .is_some());
    }
}
