//! Compact status pill renderer & spring animation state for ReIsland.
//! Matches `transfer::draw_compact` (`50px` pill, `38×38` concentric left badge,
//! two-line copy or smooth / segmented / `SnakeBar` progress meter).

use super::*;
use crate::status::{ProgressStyle, StatusBody, StatusIcon, StatusPill};
use reko_lib::{
    motion::Spring,
    snake_progress::{SnakeBar, SnakeMotion, SnakeWave},
};

#[derive(Default)]
pub(super) struct StatusPanel {
    pub shown: Option<StatusPill>,
    pub blend: Spring,
    bar_fill: Spring,
    rim_tint: Spring,
    snake: SnakeMotion,
}

const BADGE_AND_PAD_W: f64 = 6.0 + 38.0 + 10.0 + 16.0; // 70.0

impl StatusPanel {
    pub fn active(&self) -> Option<&StatusPill> {
        self.shown.as_ref().filter(|_| self.blend.goal > 0.0)
    }

    pub fn width_for_pill(pill: &StatusPill, font: &str) -> f64 {
        let title_w = measure_text_width(font, 12.0, Weight::Semibold, &pill.title).ceil() + 2.0;
        let content_w = match &pill.body {
            StatusBody::Detail { text, right_tag } => {
                let top_w = match right_tag {
                    Some((tag, _)) => {
                        let tag_w = measure_text_width(font, 10.5, Weight::Semibold, tag).ceil()
                            + 2.0;
                        title_w + 10.0 + tag_w
                    }
                    None => title_w,
                };
                let detail_w = measure_text_width(font, 10.5, Weight::Normal, text).ceil() + 2.0;
                top_w.max(detail_w.min(232.0))
            }
            StatusBody::Progress { right_value, .. } => {
                let val_w = measure_text_width(font, 10.5, Weight::Semibold, right_value)
                    .max(measure_text_width(font, 10.5, Weight::Semibold, "100%"))
                    .ceil()
                    + 2.0;
                (title_w + 10.0 + val_w).max(134.0)
            }
        };
        (BADGE_AND_PAD_W + content_w).clamp(192.0, EXPANDED_WIDTH - 12.0)
    }

    pub fn pill_width(&self, font: &str) -> Option<f64> {
        self.active().map(|pill| Self::width_for_pill(pill, font))
    }

    pub fn set(&mut self, pill: Option<StatusPill>, animate: bool) {
        self.blend.retarget(f64::from(pill.is_some()), animate);
        if let Some(next) = pill {
            let same_key = self.shown.as_ref().is_some_and(|old| old.key == next.key);
            let same_progress = self.shown.as_ref().is_some_and(|old| {
                old.key == next.key
                    && matches!(old.body, StatusBody::Progress { .. })
                    && old.title == next.title
            });
            self.rim_tint.retarget(next.rim_tint.clamp(0.0, 1.0), animate);
            if let StatusBody::Progress {
                fraction, style, ..
            } = &next.body
            {
                let frac = fraction.clamp(0.0, 1.0);
                if same_progress && self.blend.value > 0.05 {
                    self.bar_fill.retarget(frac, animate);
                } else {
                    self.bar_fill.snap(frac);
                    self.snake = SnakeMotion::default();
                }
                if *style == ProgressStyle::Snake {
                    self.snake.retarget(Some(frac), animate && same_key);
                }
            }
            self.shown = Some(next);
        } else {
            self.rim_tint.retarget(0.0, animate);
        }
    }

    pub fn rim_tint(&self, palette: &Palette, compact_weight: f64) -> Option<(Rgb, f64)> {
        let pill = self.shown.as_ref()?;
        let strength = (self.rim_tint.value * self.blend.value * compact_weight).clamp(0.0, 1.0);
        (strength > 0.004).then(|| (pill.accent.rgb(palette), strength))
    }

    pub fn advance(&mut self, dt: f64, animate: bool, visible: bool) -> bool {
        if !animate {
            self.blend.snap(self.blend.goal);
            self.bar_fill.snap(self.bar_fill.goal);
            self.rim_tint.snap(self.rim_tint.goal);
            return false;
        }
        let mut moving = self.blend.advance_critical(dt, 26.0)
            | self.bar_fill.advance_critical(dt, 34.0)
            | self.rim_tint.advance_critical(dt, 24.0);
        let snake_running = visible
            && self.active().is_some_and(|p| {
                matches!(
                    p.body,
                    StatusBody::Progress {
                        style: ProgressStyle::Snake,
                        ..
                    }
                )
            });
        moving |= self.snake.advance(dt, snake_running);
        moving
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_compact(
    cr: &Context,
    shell_left: f64,
    shell_top: f64,
    header_cy: f64,
    panel: &StatusPanel,
    pill: &StatusPill,
    p: &Palette,
    m: Material,
    font: &str,
    a: f64,
) -> Result<(), cairo::Error> {
    let accent = pill.accent.rgb(p);

    // 38x38 concentric circular badge (x=6, y=6, r=19 inside the 50px r=25 pill).
    let badge = Rect {
        x: shell_left + 6.0,
        y: shell_top + (PILL_HEIGHT - 38.0) * 0.5,
        w: 38.0,
        h: 38.0,
    };
    rounded_rect(cr, badge.x, badge.y, badge.w, badge.h, 19.0);
    color(cr, p.recessed_fill(), m.control_opacity(0.46, 0.80) * a);
    cr.fill_preserve()?;
    color(cr, accent, 0.19 * a);
    cr.fill_preserve()?;
    color(
        cr,
        accent,
        (if m.high_contrast { 0.95 } else { 0.36 }) * a,
    );
    cr.set_line_width(if m.high_contrast { 1.4 } else { 1.0 });
    cr.stroke()?;

    let (bcx, bcy) = badge.center();
    draw_status_icon(cr, bcx, bcy, pill.icon, accent, a)?;
    if matches!(pill.icon, StatusIcon::BluetoothDevice { charging: true, .. }) {
        draw_mini_charging_bolt_badge(
            cr,
            badge.x + badge.w - 5.0,
            badge.y + badge.h - 5.0,
            accent,
            p.ring_mid,
            5.4,
            a,
        )?;
    }

    // Lay out against the pill's stable target width; Island::draw's rounded shell clip
    // masks the edges cleanly during width springs without text truncation or bar crush.
    let layout_w = StatusPanel::width_for_pill(pill, font);
    let x = badge.x + badge.w + 10.0;
    let w = (layout_w - BADGE_AND_PAD_W).max(1.0);

    match &pill.body {
        StatusBody::Detail { text, right_tag } => {
            let title_w = if let Some((tag, tag_accent)) = right_tag {
                let tag_w = measure_text_width(font, 10.5, Weight::Semibold, tag).ceil() + 2.0;
                draw_text_optical_y(
                    cr,
                    font,
                    10.5,
                    Weight::Semibold,
                    tag,
                    x + w - tag_w,
                    header_cy - 6.5,
                    tag_w,
                    Alignment::Right,
                    false,
                    true,
                    tag_accent.rgb(p),
                    p.text_shadow,
                    a,
                )?;
                (w - tag_w - 8.0).max(1.0)
            } else {
                w
            };
            draw_text_optical_y(
                cr,
                font,
                12.0,
                Weight::Semibold,
                &pill.title,
                x,
                header_cy - 6.5,
                title_w,
                Alignment::Left,
                true,
                false,
                p.text_primary,
                p.text_shadow,
                a,
            )?;
            draw_text_optical_y(
                cr,
                font,
                10.5,
                Weight::Normal,
                text,
                x,
                header_cy + 8.5,
                w,
                Alignment::Left,
                true,
                false,
                p.text_suggestion,
                p.text_shadow,
                a * 0.90,
            )?;
        }
        StatusBody::Progress {
            right_value, style, ..
        } => {
            let val_w = measure_text_width(font, 10.5, Weight::Semibold, right_value).ceil() + 2.0;
            draw_text_optical_y(
                cr,
                font,
                10.5,
                Weight::Semibold,
                right_value,
                x + w - val_w,
                header_cy - 6.5,
                val_w,
                Alignment::Right,
                false,
                true,
                accent,
                p.text_shadow,
                a,
            )?;
            draw_text_optical_y(
                cr,
                font,
                12.0,
                Weight::Semibold,
                &pill.title,
                x,
                header_cy - 6.5,
                (w - val_w - 8.0).max(1.0),
                Alignment::Left,
                true,
                false,
                p.text_primary,
                p.text_shadow,
                a,
            )?;

            let bar_cy = header_cy + 8.0;
            match *style {
                ProgressStyle::Snake => {
                    let progress = panel.snake.progress();
                    SnakeBar {
                        x,
                        center_y: bar_cy,
                        width: w,
                        progress,
                        expansion: 0.0,
                        wave: SnakeWave::new(0.0, 1.0, progress, w),
                        phase: panel.snake.phase(),
                        accent,
                        track: p.text_suggestion,
                        high_contrast: m.high_contrast,
                        opacity: a,
                    }
                    .draw(cr)?;
                }
                ProgressStyle::Smooth => {
                    draw_smooth_bar(cr, x, bar_cy, w, panel.bar_fill.value, accent, p, m, a)?;
                }
                ProgressStyle::Segments { active, total } => {
                    draw_segmented_bar(cr, x, bar_cy, w, active, total, accent, p, m, a)?;
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_smooth_bar(
    cr: &Context,
    x: f64,
    cy: f64,
    w: f64,
    progress: f64,
    accent: Rgb,
    p: &Palette,
    m: Material,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let h = 5.0;
    let y = cy - h * 0.5;
    rounded_rect(cr, x, y, w, h, h * 0.5);
    color(cr, p.divider, (if m.high_contrast { 0.34 } else { 0.16 }) * alpha);
    cr.fill()?;

    let frac = progress.clamp(0.0, 1.0);
    let fill_w = if frac > 0.004 {
        (w * frac).max(h)
    } else {
        0.0
    };
    if fill_w > 0.5 {
        rounded_rect(cr, x, y, fill_w.min(w), h, h * 0.5);
        color(cr, accent, 0.94 * alpha);
        cr.fill()?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_segmented_bar(
    cr: &Context,
    x: f64,
    cy: f64,
    w: f64,
    active: u8,
    total: u8,
    accent: Rgb,
    p: &Palette,
    m: Material,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let total = total.max(1) as usize;
    let active = active as usize;
    let gap = 5.0;
    let seg_w = ((w - gap * (total.saturating_sub(1) as f64)) / total as f64).max(4.0);
    let h = 5.0;
    let y = cy - h * 0.5;
    let track_alpha = if m.high_contrast { 0.34 } else { 0.18 };
    for i in 0..total {
        let sx = x + i as f64 * (seg_w + gap);
        rounded_rect(cr, sx, y, seg_w, h, h * 0.5);
        if i < active {
            color(cr, accent, 0.94 * alpha);
        } else {
            color(cr, p.divider, track_alpha * alpha);
        }
        cr.fill()?;
    }
    Ok(())
}

// =========================================================================
// Crisp Cairo Vector Icons for Compact Status Pills
// =========================================================================

fn draw_status_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    icon: StatusIcon,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    match icon {
        StatusIcon::Wifi => draw_wifi_icon(cr, cx, cy, col, alpha),
        StatusIcon::WifiOff => draw_wifi_off_icon(cr, cx, cy, col, alpha),
        StatusIcon::Ethernet => draw_ethernet_icon(cr, cx, cy, col, alpha),
        StatusIcon::Bluetooth => draw_bluetooth_icon(cr, cx, cy, col, alpha),
        StatusIcon::BluetoothDevice { kind, .. } => draw_bt_device_icon(cr, cx, cy, kind, col, alpha),
        StatusIcon::BluetoothOff => draw_bluetooth_off_icon(cr, cx, cy, col, alpha),
        StatusIcon::Battery(pct) => draw_battery_icon(cr, cx, cy, pct, false, col, alpha),
        StatusIcon::BatteryCharging => draw_battery_icon(cr, cx, cy, 100, true, col, alpha),
        StatusIcon::BatteryFull => draw_battery_full_icon(cr, cx, cy, col, alpha),
        StatusIcon::Volume(pct) => draw_volume_icon(cr, cx, cy, pct, col, alpha),
        StatusIcon::VolumeMuted => draw_volume_muted_icon(cr, cx, cy, col, alpha),
        StatusIcon::Headphones => draw_headphones_icon(cr, cx, cy, col, alpha),
        StatusIcon::Speaker => draw_volume_icon(cr, cx, cy, 80, col, alpha),
        StatusIcon::Brightness => draw_sun_icon(cr, cx, cy, col, alpha),
        StatusIcon::KeyboardLight => draw_kbd_light_icon(cr, cx, cy, col, alpha),
        StatusIcon::PowerPerformance => draw_gauge_icon(cr, cx, cy, col, alpha),
        StatusIcon::PowerBalanced => draw_balanced_icon(cr, cx, cy, col, alpha),
        StatusIcon::PowerSaver => draw_leaf_icon(cr, cx, cy, col, alpha),
        StatusIcon::Thermometer => draw_thermometer_icon(cr, cx, cy, col, alpha),
        StatusIcon::Ram => {
            cr.save()?;
            cr.translate(cx, cy);
            cr.scale(1.38, 1.38);
            draw_ram_icon(cr, 0.0, 0.0, col, alpha)?;
            cr.restore()
        }
        StatusIcon::Storage => {
            cr.save()?;
            cr.translate(cx, cy);
            cr.scale(1.38, 1.38);
            draw_storage_icon(cr, 0.0, 0.0, col, alpha)?;
            cr.restore()
        }
        StatusIcon::Usb => draw_usb_icon(cr, cx, cy, col, alpha),
        StatusIcon::Monitor => draw_monitor_icon(cr, cx, cy, col, alpha),
        StatusIcon::Clipboard => draw_clipboard_icon(cr, cx, cy, col, alpha),
        StatusIcon::ClipboardSecret => draw_clipboard_secret_icon(cr, cx, cy, col, alpha),
    }
}

fn draw_wifi_off_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    draw_wifi_icon(cr, cx, cy, col, alpha * 0.45)?;
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.9);
    cr.move_to(cx - 7.5, cy - 7.0);
    cr.line_to(cx + 7.5, cy + 7.5);
    cr.stroke()?;
    cr.restore()
}

fn draw_bluetooth_off_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    draw_bluetooth_icon(cr, cx, cy, col, alpha * 0.45)?;
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.9);
    cr.move_to(cx - 7.0, cy - 7.0);
    cr.line_to(cx + 7.0, cy + 7.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_battery_full_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.65);

    let x = cx - 9.44;
    let y = cy - 5.2;
    let w = 16.5;
    let h = 10.4;
    rounded_rect(cr, x, y, w, h, 2.4);
    cr.stroke()?;
    cr.move_to(x + w + 2.2, cy - 2.0);
    cr.line_to(x + w + 2.2, cy + 2.0);
    cr.set_line_width(2.0);
    cr.stroke()?;

    cr.set_line_width(1.7);
    cr.move_to(x + 4.8, cy + 0.2);
    cr.line_to(x + 7.4, cy + 2.6);
    cr.line_to(x + 11.8, cy - 2.3);
    cr.stroke()?;
    cr.restore()
}

fn draw_volume_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    percent: u8,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.7);

    cr.move_to(cx - 7.5, cy - 2.6);
    cr.line_to(cx - 4.2, cy - 2.6);
    cr.line_to(cx - 0.5, cy - 6.0);
    cr.line_to(cx - 0.5, cy + 6.0);
    cr.line_to(cx - 4.2, cy + 2.6);
    cr.line_to(cx - 7.5, cy + 2.6);
    cr.close_path();
    cr.stroke()?;

    if percent > 0 {
        cr.new_sub_path();
        cr.arc(cx + 0.5, cy, 4.2, -0.72, 0.72);
        cr.stroke()?;
    }
    if percent >= 50 {
        cr.new_sub_path();
        cr.arc(cx + 0.5, cy, 7.6, -0.72, 0.72);
        cr.stroke()?;
    }
    cr.restore()
}

fn draw_volume_muted_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.7);

    cr.move_to(cx - 7.5, cy - 2.6);
    cr.line_to(cx - 4.2, cy - 2.6);
    cr.line_to(cx - 0.5, cy - 6.0);
    cr.line_to(cx - 0.5, cy + 6.0);
    cr.line_to(cx - 4.2, cy + 2.6);
    cr.line_to(cx - 7.5, cy + 2.6);
    cr.close_path();
    cr.stroke()?;

    cr.move_to(cx + 2.8, cy - 3.0);
    cr.line_to(cx + 8.0, cy + 3.0);
    cr.move_to(cx + 8.0, cy - 3.0);
    cr.line_to(cx + 2.8, cy + 3.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_sun_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.7);
    cr.new_sub_path();
    cr.arc(cx, cy, 4.0, 0.0, TAU);
    cr.stroke()?;
    for i in 0..8 {
        let ang = f64::from(i) * TAU / 8.0;
        cr.move_to(cx + ang.cos() * 6.5, cy + ang.sin() * 6.5);
        cr.line_to(cx + ang.cos() * 8.6, cy + ang.sin() * 8.6);
    }
    cr.stroke()?;
    cr.restore()
}

fn draw_kbd_light_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.7);
    rounded_rect(cr, cx - 7.8, cy + 0.5, 15.6, 5.5, 1.8);
    cr.stroke()?;
    for ang in [-PI * 0.78, -PI * 0.5, -PI * 0.22] {
        cr.move_to(cx + ang.cos() * 4.5, cy - 1.5 + ang.sin() * 4.5);
        cr.line_to(cx + ang.cos() * 7.8, cy - 1.5 + ang.sin() * 7.8);
    }
    cr.stroke()?;
    cr.restore()
}

fn draw_gauge_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.75);
    cr.new_sub_path();
    cr.arc(cx, cy + 1.8, 7.6, PI * 0.85, PI * 2.15);
    cr.stroke()?;
    cr.move_to(cx, cy + 1.8);
    cr.line_to(cx + 4.8, cy - 2.8);
    cr.stroke()?;
    cr.new_sub_path();
    cr.arc(cx, cy + 1.8, 1.6, 0.0, TAU);
    cr.fill()?;
    cr.restore()
}

fn draw_balanced_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.75);
    cr.new_sub_path();
    cr.arc(cx, cy + 1.8, 7.6, PI * 0.85, PI * 2.15);
    cr.stroke()?;
    cr.move_to(cx, cy + 1.8);
    cr.line_to(cx, cy - 4.2);
    cr.stroke()?;
    cr.new_sub_path();
    cr.arc(cx, cy + 1.8, 1.6, 0.0, TAU);
    cr.fill()?;
    cr.restore()
}

fn draw_leaf_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.7);
    cr.move_to(cx - 5.5, cy + 5.8);
    cr.curve_to(cx - 7.5, cy - 1.5, cx - 1.5, cy - 7.2, cx + 6.8, cy - 6.8);
    cr.curve_to(cx + 6.8, cy + 1.2, cx + 1.5, cy + 7.2, cx - 5.5, cy + 5.8);
    cr.stroke()?;
    cr.move_to(cx - 6.5, cy + 6.8);
    cr.line_to(cx + 1.8, cy - 1.5);
    cr.stroke()?;
    cr.restore()
}

fn draw_thermometer_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.65);
    cr.move_to(cx - 2.2, cy + 1.8);
    cr.line_to(cx - 2.2, cy - 5.6);
    cr.arc(cx, cy - 5.6, 2.2, PI, 0.0);
    cr.line_to(cx + 2.2, cy + 1.8);
    cr.arc(cx, cy + 4.4, 3.6, -0.7, PI + 0.7);
    cr.close_path();
    cr.stroke()?;
    cr.new_sub_path();
    cr.arc(cx, cy + 4.4, 1.7, 0.0, TAU);
    cr.fill()?;
    cr.move_to(cx, cy + 3.0);
    cr.line_to(cx, cy - 3.0);
    cr.set_line_width(1.5);
    cr.stroke()?;
    cr.restore()
}

fn draw_usb_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.65);
    cr.move_to(cx, cy + 7.2);
    cr.line_to(cx, cy - 6.6);
    cr.move_to(cx - 2.4, cy - 4.2);
    cr.line_to(cx, cy - 7.2);
    cr.line_to(cx + 2.4, cy - 4.2);
    cr.move_to(cx, cy + 2.2);
    cr.line_to(cx - 4.5, cy - 0.8);
    cr.line_to(cx - 4.5, cy - 2.6);
    cr.move_to(cx, cy + 0.6);
    cr.line_to(cx + 4.5, cy - 2.2);
    cr.line_to(cx + 4.5, cy - 3.6);
    cr.stroke()?;
    cr.new_sub_path();
    cr.arc(cx, cy + 6.8, 1.7, 0.0, TAU);
    cr.fill()?;
    cr.new_sub_path();
    cr.arc(cx - 4.5, cy - 3.2, 1.4, 0.0, TAU);
    cr.fill()?;
    rounded_rect(cr, cx + 3.2, cy - 5.2, 2.6, 2.6, 0.5);
    cr.fill()?;
    cr.restore()
}

fn draw_monitor_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.7);
    rounded_rect(cr, cx - 8.2, cy - 6.2, 16.4, 10.6, 2.0);
    cr.stroke()?;
    cr.move_to(cx, cy + 4.4);
    cr.line_to(cx, cy + 7.4);
    cr.move_to(cx - 4.2, cy + 7.4);
    cr.line_to(cx + 4.2, cy + 7.4);
    cr.stroke()?;
    cr.restore()
}

fn draw_clipboard_secret_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    draw_clipboard_icon(cr, cx, cy, col, alpha)?;
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.55);
    rounded_rect(cr, cx - 2.6, cy + 0.6, 5.2, 3.8, 1.0);
    cr.fill()?;
    cr.new_sub_path();
    cr.arc(cx, cy + 0.6, 1.8, PI, 0.0);
    cr.stroke()?;
    cr.restore()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hyprland::MonitorInfo;
    use crate::status::{
        build_bluetooth_pill, pill_audio_output, pill_brightness, pill_clipboard,
        pill_keyboard_brightness, pill_monitor, pill_power_profile, pill_usb, pill_volume,
        ClipboardPreview, PowerProfile, StatusAccent, StatusKey, StatusPriority,
    };
    use crate::system::{BluetoothDevice, BluetoothDeviceKind};

    fn sample_pills() -> Vec<StatusPill> {
        vec![
            StatusPill {
                key: StatusKey::Wifi,
                priority: StatusPriority::Event,
                icon: StatusIcon::Wifi,
                accent: StatusAccent::Action,
                rim_tint: 0.0,
                title: String::from("Connected to Wi-Fi"),
                body: StatusBody::Detail {
                    text: String::from("RekoNet-5G · 5 GHz"),
                    right_tag: None,
                },
                duration: None,
            },
            StatusPill {
                key: StatusKey::Wifi,
                priority: StatusPriority::Event,
                icon: StatusIcon::WifiOff,
                accent: StatusAccent::Warning,
                rim_tint: 0.25,
                title: String::from("Wi-Fi Disconnected"),
                body: StatusBody::Detail {
                    text: String::from("Connection lost"),
                    right_tag: None,
                },
                duration: None,
            },
            build_bluetooth_pill(
                &BluetoothDevice {
                    mac: String::from("00:11:22:33:44:55"),
                    name: String::from("WH-1000XM5"),
                    kind: BluetoothDeviceKind::Headphones,
                    battery: Some(82),
                    charging: false,
                },
                Duration::from_secs(3),
            ),
            build_bluetooth_pill(
                &BluetoothDevice {
                    mac: String::from("AA:BB:CC:DD:EE:FF"),
                    name: String::from("DualSense"),
                    kind: BluetoothDeviceKind::Controller,
                    battery: Some(64),
                    charging: true,
                },
                Duration::from_secs(3),
            ),
            build_bluetooth_pill(
                &BluetoothDevice {
                    mac: String::from("11:22:33:44:55:66"),
                    name: String::from("MX Master 3S"),
                    kind: BluetoothDeviceKind::Mouse,
                    battery: Some(14),
                    charging: false,
                },
                Duration::from_secs(4),
            ),
            build_bluetooth_pill(
                &BluetoothDevice {
                    mac: String::from("22:33:44:55:66:77"),
                    name: String::from("JBL Flip 6"),
                    kind: BluetoothDeviceKind::Speaker,
                    battery: None,
                    charging: false,
                },
                Duration::from_secs(3),
            ),
            StatusPill {
                key: StatusKey::Charging,
                priority: StatusPriority::Event,
                icon: StatusIcon::BatteryCharging,
                accent: StatusAccent::Action,
                rim_tint: 0.18,
                title: String::from("Charging · 42m"),
                body: StatusBody::Progress {
                    right_value: String::from("78%"),
                    fraction: 0.78,
                    style: ProgressStyle::Snake,
                },
                duration: None,
            },
            StatusPill {
                key: StatusKey::CriticalBattery,
                priority: StatusPriority::Critical,
                icon: StatusIcon::Battery(7),
                accent: StatusAccent::Warning,
                rim_tint: 0.45,
                title: String::from("Critical Battery"),
                body: StatusBody::Detail {
                    text: String::from("Plug in charger now"),
                    right_tag: Some((String::from("7%"), StatusAccent::Warning)),
                },
                duration: None,
            },
            pill_volume(64, false, "Speakers"),
            pill_volume(0, true, "WH-1000XM5"),
            pill_audio_output("Sony WH-1000XM5", true),
            pill_brightness(75),
            pill_keyboard_brightness(2, 3),
            pill_power_profile(PowerProfile::Performance),
            pill_power_profile(PowerProfile::PowerSaver),
            StatusPill {
                key: StatusKey::Thermal,
                priority: StatusPriority::Event,
                icon: StatusIcon::Thermometer,
                accent: StatusAccent::Warning,
                rim_tint: 0.38,
                title: String::from("High CPU Temp"),
                body: StatusBody::Detail {
                    text: String::from("Throttling risk · 98% load"),
                    right_tag: Some((String::from("92°C"), StatusAccent::Warning)),
                },
                duration: None,
            },
            StatusPill {
                key: StatusKey::MemoryPressure,
                priority: StatusPriority::Event,
                icon: StatusIcon::Ram,
                accent: StatusAccent::Warning,
                rim_tint: 0.38,
                title: String::from("Memory Pressure"),
                body: StatusBody::Progress {
                    right_value: String::from("94%"),
                    fraction: 0.94,
                    style: ProgressStyle::Smooth,
                },
                duration: None,
            },
            pill_usb(true, "Samsung T7", Some("1 TB")),
            pill_monitor(
                true,
                &MonitorInfo {
                    name: String::from("DP-1"),
                    label: String::from("LG 27GL850"),
                    refresh_hz: Some(144),
                },
            ),
            pill_clipboard(ClipboardPreview::Text(String::from("cargo build --release"))),
            pill_clipboard(ClipboardPreview::Secret),
        ]
    }

    #[test]
    fn renders_all_compact_status_pills_cleanly_and_handles_spring_updates() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: false,
            high_contrast: false,
        };
        let pills = sample_pills();

        // Verify same-key volume updates glide smoothly while key switches snap cleanly.
        let mut panel = StatusPanel::default();
        panel.set(Some(pill_volume(30, false, "Speakers")), false);
        assert!((panel.bar_fill.value - 0.30).abs() < 1e-4);
        panel.set(Some(pill_volume(80, false, "Speakers")), true);
        assert!(panel.advance(1.0 / 60.0, true, true));
        assert!(panel.bar_fill.value > 0.30 && panel.bar_fill.value < 0.80);

        // Render every sample pill onto a real Cairo contact sheet and verify visible ink.
        let cols = 2usize;
        let rows = pills.len().div_ceil(cols);
        let cell_w = 340.0;
        let cell_h = 74.0;
        let pad = 16.0;
        let total_w = pad * 2.0 + cols as f64 * cell_w;
        let total_h = pad * 2.0 + rows as f64 * cell_h;
        let scale = 2.0;
        let px_w = (total_w * scale).ceil() as i32;
        let px_h = (total_h * scale).ceil() as i32;

        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, px_w, px_h).unwrap();
        {
            let cr = Context::new(&surf).unwrap();
            configure_crisp_context(&cr);
            cr.scale(scale, scale);
            color(&cr, (0.09, 0.07, 0.06), 1.0);
            cr.paint().unwrap();

            for (idx, pill) in pills.iter().enumerate() {
                let col_idx = idx % cols;
                let row_idx = idx / cols;
                let mut p = StatusPanel::default();
                p.set(Some(pill.clone()), false);
                let w = p.pill_width(font).unwrap();
                assert!((192.0..=EXPANDED_WIDTH - 12.0).contains(&w));
                let cx = pad + col_idx as f64 * cell_w + cell_w * 0.5;
                let top = pad + row_idx as f64 * cell_h + (cell_h - PILL_HEIGHT) * 0.5;
                let pose = ShellPose {
                    x_offset: 0.0,
                    width: w,
                    height: PILL_HEIGHT,
                    radius: PILL_HEIGHT * 0.5,
                    top_y: top,
                    pop_scale: 1.0,
                    open: 1.0,
                };
                pose.draw_shell(&cr, cx, &palette, material, 0.0, 0.0, p.rim_tint(&palette, 1.0))
                    .unwrap();
                draw_compact(
                    &cr,
                    cx - w * 0.5,
                    top,
                    top + PILL_HEIGHT * 0.5,
                    &p,
                    pill,
                    &palette,
                    material,
                    font,
                    1.0,
                )
                .unwrap();
            }
        }
        surf.flush();
        let stride = surf.stride() as usize;
        let bytes = surf.data().unwrap();
        assert!(bytes.iter().any(|&b| b > 40));

        if let Ok(path) = std::env::var("REISLAND_STATUS_PREVIEW_OUT") {
            let mut rgba = Vec::with_capacity((px_w * px_h * 4) as usize);
            for y in 0..px_h as usize {
                for x in 0..px_w as usize {
                    let i = y * stride + x * 4;
                    let (b, g, r, a) = (bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]);
                    rgba.extend_from_slice(&[r, g, b, a]);
                }
            }
            let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_bytes(
                &glib::Bytes::from_owned(rgba),
                gtk::gdk_pixbuf::Colorspace::Rgb,
                true,
                8,
                px_w,
                px_h,
                px_w * 4,
            );
            pixbuf.savev(&path, "png", &[]).unwrap();
        }
    }
}
