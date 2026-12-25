use super::*;
use reko_lib::{
    motion::Spring,
    snake_progress::{SnakeBar, SnakeMotion, SnakeSweep, SnakeWave},
};

pub(super) const PER_PAGE: usize = 4;
const ACTION_W: f64 = 66.0;
const ACTION_H: f64 = 30.0;
const ACTION_GAP: f64 = 6.0;
const ACTION_PAD_RIGHT: f64 = 10.0;

const DEVICES_BOTTOM: f64 = ROW3_Y + ROW3_H; // 428.0 (matches Bento grid 14px bottom inset)
const DEVICES_HEADER_H: f64 = 28.0;
const DEVICES_LIST_Y: f64 = ROW1_Y + DEVICES_HEADER_H + CARD_GAP; // 90.0
const DEVICES_NAV_H: f64 = 38.0;
const DEVICES_NAV_Y: f64 = DEVICES_BOTTOM - DEVICES_NAV_H; // 320.0
const PEER_ROW_H: f64 =
    (DEVICES_NAV_Y - CARD_GAP - DEVICES_LIST_Y - 3.0 * CARD_GAP) / PER_PAGE as f64;

#[derive(Default)]
pub(super) struct TransferPanel {
    pub shown: Option<Transfer>,
    pub blend: Spring,
    snake: SnakeMotion,
    discovery: SnakeSweep,
    pub page: Option<usize>,
    pub menu_blend: Spring,
    last_page: usize,
    pub peers: Vec<Peer>,
}

const BADGE_AND_PAD_W: f64 = 6.0 + 38.0 + 10.0 + 16.0; // 70.0

impl TransferPanel {
    pub fn active(&self) -> Option<&Transfer> {
        self.shown.as_ref().filter(|_| self.blend.goal > 0.0)
    }
    pub fn width_for_transfer(t: &Transfer, font: &str) -> f64 {
        let title_w = measure_text_width(font, 12.0, Weight::Semibold, &t.title).ceil() + 2.0;
        let content_w = if t.pending {
            let detail_w =
                measure_text_width(font, 10.5, Weight::Normal, &t.detail).ceil() + 2.0;
            title_w.max(detail_w.min(220.0))
        } else if t.progress.is_some() {
            let pct_w = measure_text_width(font, 10.5, Weight::Semibold, "100%").ceil() + 2.0;
            title_w + 8.0 + pct_w
        } else {
            title_w.max(120.0)
        };
        (BADGE_AND_PAD_W + content_w).clamp(180.0, EXPANDED_WIDTH - 12.0)
    }
    pub fn pill_width(&self, font: &str, clock_only_w: f64, caffeine_active: bool) -> f64 {
        let Some(t) = self.active() else {
            return compute_clock_pill_width(clock_only_w, caffeine_active);
        };
        Self::width_for_transfer(t, font)
    }
    pub fn set(&mut self, transfer: Option<Transfer>, animate: bool) {
        self.blend.retarget(f64::from(transfer.is_some()), animate);
        if let Some(t) = transfer {
            self.set_page(None, animate);
            if self.shown.as_ref().is_none_or(|old| old.id != t.id) {
                self.snake = SnakeMotion::default();
            }
            self.snake.retarget(t.progress, animate);
            self.shown = Some(t);
        }
    }
    pub fn advance(&mut self, dt: f64, animate: bool, visible: bool, body_visible: bool) -> bool {
        if !animate {
            self.blend.snap(self.blend.goal);
            self.menu_blend.snap(self.menu_blend.goal);
            return false;
        }
        let moving = self.blend.advance_critical(dt, 26.0);
        let running = visible && self.active().is_some_and(|t| !t.pending);
        let discovering = body_visible && self.is_discovering();
        moving
            | self.menu_blend.advance_critical(dt, 32.0)
            | self.snake.advance(dt, running)
            | self.discovery.advance(dt, discovering)
    }

    pub fn is_discovering(&self) -> bool {
        self.page.is_some() && self.peers.is_empty()
    }
    pub fn set_page(&mut self, page: Option<usize>, animate: bool) {
        self.last_page = page.or(self.page).unwrap_or(0);
        self.page = page;
        self.menu_blend.retarget(f64::from(page.is_some()), animate);
    }
    pub fn hit(&self, x: f64) -> Option<ControlId> {
        let Some(t) = self.active() else {
            return Some(ControlId::LocalSend);
        };
        let reject_right = SIDE_PAD + INNER_W - ACTION_PAD_RIGHT;
        let reject_left = reject_right - ACTION_W;
        if x >= reject_left && x <= reject_right {
            return Some(ControlId::Reject);
        }
        let accept_right = reject_left - ACTION_GAP;
        let accept_left = accept_right - ACTION_W;
        (t.pending && x >= accept_left && x <= accept_right).then_some(ControlId::Accept)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn draw_bar(
        &self,
        cr: &Context,
        x: f64,
        cy: f64,
        w: f64,
        expansion: f64,
        p: &Palette,
        m: Material,
        alpha: f64,
    ) -> Result<(), cairo::Error> {
        let progress = self.snake.progress();
        SnakeBar {
            x,
            center_y: cy,
            width: w,
            progress,
            expansion,
            wave: SnakeWave::new(expansion, 1.0, progress, w),
            phase: self.snake.phase(),
            accent: p.accent_action,
            track: p.text_suggestion,
            high_contrast: m.high_contrast,
            opacity: alpha,
        }
        .draw(cr)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_compact(
    cr: &Context,
    shell_left: f64,
    shell_top: f64,
    header_cy: f64,
    panel: &TransferPanel,
    state: &Transfer,
    p: &Palette,
    m: Material,
    font: &str,
    a: f64,
) -> Result<(), cairo::Error> {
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
    color(cr, p.accent_action, 0.18 * a);
    cr.fill_preserve()?;
    color(
        cr,
        p.accent_action,
        (if m.high_contrast { 0.95 } else { 0.34 }) * a,
    );
    cr.set_line_width(if m.high_contrast { 1.4 } else { 1.0 });
    cr.stroke()?;
    let (bcx, bcy) = badge.center();
    draw_share_icon(cr, bcx, bcy, p.accent_action, a)?;

    // Lay out against the transfer pill's stable target width; Island::draw's rounded shell
    // clip masks edges cleanly during width springs without text truncation or bar crush.
    let layout_w = TransferPanel::width_for_transfer(state, font);
    let x = badge.x + badge.w + 10.0;
    let w = (layout_w - BADGE_AND_PAD_W).max(1.0);
    if state.pending {
        draw_text_optical_y(
            cr,
            font,
            12.0,
            Weight::Semibold,
            &state.title,
            x,
            header_cy - 6.5,
            w,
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
            &state.detail,
            x,
            header_cy + 8.5,
            w,
            Alignment::Left,
            true,
            true,
            p.text_suggestion,
            p.text_shadow,
            a * 0.90,
        )?;
    } else {
        let title_w = if let Some(progress) = state.progress {
            let pct = format!("{:.0}%", (progress * 100.0).clamp(0.0, 100.0));
            let pct_w = measure_text_width(font, 10.5, Weight::Semibold, "100%").ceil() + 2.0;
            draw_text_optical_y(
                cr,
                font,
                10.5,
                Weight::Semibold,
                &pct,
                x + w - pct_w,
                header_cy - 6.5,
                pct_w,
                Alignment::Right,
                false,
                true,
                p.accent_action,
                p.text_shadow,
                a,
            )?;
            (w - pct_w - 8.0).max(1.0)
        } else {
            w
        };
        draw_text_optical_y(
            cr,
            font,
            12.0,
            Weight::Semibold,
            &state.title,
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
        panel.draw_bar(cr, x, header_cy + 8.0, w, 0.0, p, m, a)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn label(
    cr: &Context,
    font: &str,
    text: &str,
    x: f64,
    cy: f64,
    w: f64,
    p: &Palette,
    a: f64,
) -> Result<(), cairo::Error> {
    draw_text_optical_y(
        cr,
        font,
        12.5,
        Weight::Semibold,
        text,
        x,
        cy,
        w,
        Alignment::Left,
        true,
        false,
        p.text_primary,
        p.text_shadow,
        a,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_bento_surface(
    cr: &Context,
    r: Rect,
    radius: f64,
    hover: f64,
    active_accent: Option<(f64, f64)>,
    p: &Palette,
    m: Material,
    a: f64,
) -> Result<(), cairo::Error> {
    rounded_rect(cr, r.x, r.y, r.w, r.h, radius);
    let base_fill = lerp_rgb(p.recessed_fill(), p.capsule_top, 0.35 * hover);
    color(cr, base_fill, m.control_opacity(0.46, 0.80) * a);
    cr.fill_preserve()?;
    if let Some((fill_base, _)) = active_accent {
        color(cr, p.accent_action, (fill_base + 0.06 * hover) * a);
        cr.fill_preserve()?;
    }
    let (stroke_col, stroke_alpha) = if let Some((_, stroke_base)) = active_accent {
        (
            lerp_rgb(p.accent_action, p.text_primary, 0.22 * hover),
            if m.high_contrast {
                0.95
            } else {
                stroke_base + 0.20 * hover
            },
        )
    } else {
        (
            lerp_rgb(p.capsule_border, p.text_primary, 0.20 * hover),
            if m.high_contrast {
                0.95
            } else {
                0.20 + 0.18 * hover
            },
        )
    };
    color(cr, stroke_col, stroke_alpha * a);
    cr.set_line_width(if m.high_contrast { 1.4 } else { 1.0 });
    cr.stroke()
}

#[allow(clippy::too_many_arguments)]
fn draw_action_pill(
    cr: &Context,
    r: Rect,
    text: &str,
    id: ControlId,
    primary: bool,
    motion: &Motion,
    p: &Palette,
    m: Material,
    font: &str,
    a: f64,
) -> Result<(), cairo::Error> {
    let hover = motion.control_focus(id);
    let press = motion.press_depth(id);
    let (cx, cy) = r.center();
    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.95, press), press_scale(0.95, press));
        cr.translate(-cx, -cy);
    }
    draw_bento_surface(
        cr,
        r,
        r.h * 0.5,
        hover,
        primary.then_some((0.20, 0.48)),
        p,
        m,
        a,
    )?;
    draw_text_optical_y(
        cr,
        font,
        11.5,
        Weight::Semibold,
        text,
        r.x + 6.0,
        cy,
        r.w - 12.0,
        Alignment::Center,
        true,
        false,
        p.text_primary,
        p.text_shadow,
        a,
    )?;
    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_nav_button(
    cr: &Context,
    r: Rect,
    text: &str,
    id: ControlId,
    motion: &Motion,
    p: &Palette,
    m: Material,
    font: &str,
    a: f64,
) -> Result<(), cairo::Error> {
    let hover = motion.control_focus(id);
    let press = motion.press_depth(id);
    let (cx, cy) = r.center();
    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.96, press), press_scale(0.96, press));
        cr.translate(-cx, -cy);
    }
    draw_bento_surface(cr, r, 14.0, hover, None, p, m, a)?;
    draw_text_optical_y(
        cr,
        font,
        12.0,
        Weight::Semibold,
        text,
        r.x + 8.0,
        cy,
        r.w - 16.0,
        Alignment::Center,
        true,
        false,
        p.text_primary,
        p.text_shadow,
        a,
    )?;
    cr.restore()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_row(
    cr: &Context,
    r: Rect,
    data: &IslandData,
    motion: &Motion,
    p: &Palette,
    m: Material,
    font: &str,
    a: f64,
) -> Result<(), cairo::Error> {
    let panel = &data.transfer;
    let blend = panel.blend.value;
    if blend < 0.996 {
        let err = data
            .inline_error
            .as_ref()
            .filter(|(id, _)| *id == ControlId::LocalSend)
            .map(|(_, e)| e.as_str());
        draw_hero_card(
            cr,
            r,
            "LocalSend",
            err.unwrap_or("Send to nearby device"),
            err.is_some(),
            false,
            p.accent_action,
            motion.control_focus(ControlId::LocalSend),
            motion.press_depth(ControlId::LocalSend),
            p,
            m,
            font,
            a * (1.0 - blend),
            draw_share_icon,
        )?;
    }
    if let Some(t) = panel.shown.as_ref().filter(|_| blend > 0.004) {
        let a = a * blend;
        draw_bento_surface(cr, r, 16.0, 0.0, Some((0.11, 0.34)), p, m, a)?;
        let mut action = Rect {
            x: r.x + r.w - ACTION_PAD_RIGHT - ACTION_W,
            y: r.y + (r.h - ACTION_H) * 0.5,
            w: ACTION_W,
            h: ACTION_H,
        };
        draw_action_pill(
            cr,
            action,
            if t.pending { "Decline" } else { "Cancel" },
            ControlId::Reject,
            false,
            motion,
            p,
            m,
            font,
            a,
        )?;
        if t.pending {
            action.x -= ACTION_W + ACTION_GAP;
            draw_action_pill(
                cr,
                action,
                "Accept",
                ControlId::Accept,
                true,
                motion,
                p,
                m,
                font,
                a,
            )?;
        }
        let x = r.x + 12.0;
        let w = (action.x - x - 10.0).max(24.0);
        label(cr, font, &t.title, x, r.y + 14.0, w, p, a)?;
        let detail = match t.progress {
            Some(f) => format!("{:.0}% · {}", f * 100.0, t.detail),
            None => t.detail.clone(),
        };
        draw_text_optical_y(
            cr,
            font,
            10.5,
            Weight::Normal,
            &detail,
            x,
            r.y + 29.0,
            w,
            Alignment::Left,
            true,
            true,
            p.text_suggestion,
            p.text_shadow,
            a * 0.90,
        )?;
        panel.draw_bar(cr, x, r.y + 44.0, w, 1.0, p, m, a)?;
    }
    Ok(())
}

fn peer_row_rect(slot: usize) -> Rect {
    Rect {
        x: SIDE_PAD,
        y: DEVICES_LIST_Y + slot as f64 * (PEER_ROW_H + CARD_GAP),
        w: INNER_W,
        h: PEER_ROW_H,
    }
}

fn nav_buttons(panel: &TransferPanel) -> Vec<(ControlId, Rect, &'static str)> {
    let page = panel.page.unwrap_or(panel.last_page);
    let w = (INNER_W - 2.0 * CARD_GAP) / 3.0;
    let slot = |col: usize| Rect {
        x: SIDE_PAD + col as f64 * (w + CARD_GAP),
        y: DEVICES_NAV_Y,
        w,
        h: DEVICES_NAV_H,
    };
    let mut items = vec![(ControlId::DevicesBack, slot(0), "Back")];
    if page > 0 {
        items.push((ControlId::DevicesPrev, slot(1), "Prev"));
    }
    if (page + 1) * PER_PAGE < panel.peers.len() {
        items.push((ControlId::DevicesNext, slot(2), "Next"));
    }
    items
}

pub(super) fn hit_devices(panel: &TransferPanel, lx: f64, ly: f64) -> Option<ControlId> {
    let page = panel.page.unwrap_or(panel.last_page);
    for (slot, (i, _)) in panel
        .peers
        .iter()
        .enumerate()
        .skip(page * PER_PAGE)
        .take(PER_PAGE)
        .enumerate()
    {
        if peer_row_rect(slot).contains(lx, ly, 0.0) {
            return Some(ControlId::Recipient(i));
        }
    }
    nav_buttons(panel)
        .into_iter()
        .find(|(_, r, _)| r.contains(lx, ly, 0.0))
        .map(|(id, _, _)| id)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_devices(
    cr: &Context,
    shell_left: f64,
    shell_top: f64,
    panel: &TransferPanel,
    motion: &Motion,
    p: &Palette,
    m: Material,
    font: &str,
    a: f64,
) -> Result<(), cairo::Error> {
    let shift = |r: Rect| Rect {
        x: shell_left + r.x,
        y: shell_top + r.y,
        w: r.w,
        h: r.h,
    };

    // Plain left-aligned section header (non-interactive — no button chrome).
    draw_text_optical_y(
        cr,
        font,
        12.5,
        Weight::Semibold,
        "Choose a LocalSend device",
        shell_left + SIDE_PAD + 2.0,
        shell_top + ROW1_Y + DEVICES_HEADER_H * 0.5,
        INNER_W - 4.0,
        Alignment::Left,
        true,
        false,
        p.text_primary,
        p.text_shadow,
        a,
    )?;

    let page = panel.page.unwrap_or(panel.last_page);
    if panel.peers.is_empty() {
        // Passive recessed surface matching draw_battery_strip for non-interactive status.
        let empty = shift(Rect {
            x: SIDE_PAD,
            y: DEVICES_LIST_Y,
            w: INNER_W,
            h: 40.0,
        });
        rounded_rect(cr, empty.x, empty.y, empty.w, empty.h, 14.0);
        color(cr, p.recessed_fill(), m.control_opacity(0.30, 0.56) * a);
        cr.fill_preserve()?;
        color(
            cr,
            p.capsule_border,
            (if m.high_contrast { 0.65 } else { 0.14 }) * a,
        );
        cr.set_line_width(if m.high_contrast { 1.2 } else { 0.9 });
        cr.stroke()?;
        let width = empty.w - 24.0;
        SnakeBar {
            x: empty.x + 12.0,
            center_y: empty.center().1,
            width,
            progress: None,
            expansion: 1.0,
            wave: SnakeWave::new(1.0, 1.0, None, width),
            phase: 0.0,
            accent: p.accent_action,
            track: p.text_suggestion,
            high_contrast: m.high_contrast,
            opacity: a,
        }
        .draw_indeterminate(cr, &panel.discovery)?;
    } else {
        for (slot, (i, peer)) in panel
            .peers
            .iter()
            .enumerate()
            .skip(page * PER_PAGE)
            .take(PER_PAGE)
            .enumerate()
        {
            let id = ControlId::Recipient(i);
            let hover = motion.control_focus(id);
            let press = motion.press_depth(id);
            let rect = shift(peer_row_rect(slot));
            let (cx, cy) = rect.center();
            cr.save()?;
            if press != 0.0 {
                cr.translate(cx, cy);
                cr.scale(press_scale(0.97, press), press_scale(0.97, press));
                cr.translate(-cx, -cy);
            }
            draw_bento_surface(cr, rect, 14.0, hover, None, p, m, a)?;
            let text_x = rect.x + 12.0;
            let chev_x = rect.x + rect.w - 13.0;
            let text_w = (chev_x - 8.0 - text_x).max(24.0);
            draw_text_optical_y(
                cr,
                font,
                12.5,
                Weight::Semibold,
                &peer.info.alias,
                text_x,
                cy - 7.5,
                text_w,
                Alignment::Left,
                true,
                false,
                p.text_primary,
                p.text_shadow,
                a,
            )?;
            let ip = peer.addr.ip().to_string();
            draw_text_optical_y(
                cr,
                font,
                10.5,
                Weight::Normal,
                &ip,
                text_x,
                cy + 8.5,
                text_w,
                Alignment::Left,
                true,
                true,
                p.text_suggestion,
                p.text_shadow,
                a * 0.90,
            )?;
            let chev_col = lerp_rgb(p.text_suggestion, p.text_primary, hover);
            draw_chevron(
                cr,
                chev_x + 1.5 * hover,
                cy,
                chev_col,
                (0.48 + 0.44 * hover) * a,
            )?;
            cr.restore()?;
        }
    }

    for (id, rect, caption) in nav_buttons(panel) {
        draw_nav_button(cr, shift(rect), caption, id, motion, p, m, font, a)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_keeps_ticking_only_while_the_picker_is_visible_and_empty() {
        let mut panel = TransferPanel::default();
        let dt = 1.0 / 60.0;
        assert!(!panel.advance(dt, true, true, true));

        panel.set_page(Some(0), false);
        assert!(panel.advance(dt, true, true, true));
        assert!(!panel.advance(dt, true, true, false));
        assert!(!panel.advance(dt, false, true, true));

        panel.peers.push(Peer {
            info: serde_json::from_value(serde_json::json!({
                "alias": "Phone",
                "fingerprint": "test-peer",
                "version": "2.0"
            }))
            .unwrap(),
            addr: "127.0.0.1:53317".parse().unwrap(),
        });
        assert!(!panel.advance(dt, true, true, true));
        panel.peers.clear();
        assert!(panel.advance(dt, true, true, true));

        panel.set_page(None, true);
        assert!(panel.advance(dt, true, true, true));
        for _ in 0..120 {
            panel.advance(dt, true, true, true);
        }
        assert!(!panel.advance(dt, true, true, true));
    }

    #[test]
    fn accept_cancel_and_clock_transition_follow_the_current_request() {
        let mut panel = TransferPanel::default();
        panel.set_page(Some(0), false);
        let mut state = Transfer {
            id: "request".into(),
            title: "From phone".into(),
            detail: "photo.jpg".into(),
            pending: true,
            progress: None,
        };
        let reject_right = SIDE_PAD + INNER_W - ACTION_PAD_RIGHT;
        let accept_x = reject_right - ACTION_W - ACTION_GAP - ACTION_W * 0.5;
        let reject_x = reject_right - ACTION_W * 0.5;
        panel.set(Some(state.clone()), true);
        assert!(panel.page.is_none());
        assert_eq!(panel.hit(accept_x), Some(ControlId::Accept));
        for _ in 0..10 {
            panel.advance(1.0 / 60.0, true, true, true);
        }
        let interrupted = panel.blend.value;
        panel.set(None, true);
        assert_eq!(panel.blend.value, interrupted);
        assert_eq!(panel.hit(accept_x), Some(ControlId::LocalSend));
        state.pending = false;
        state.progress = Some(0.25);
        panel.set(Some(state), false);
        assert_eq!(panel.hit(accept_x), None);
        assert_eq!(panel.hit(reject_x), Some(ControlId::Reject));
        assert_eq!(panel.snake.progress(), Some(0.25));
        assert!(!panel.advance(1.0 / 60.0, false, true, true));
        let active_w = panel.pill_width("Sans", 50.0, false);
        assert_eq!(active_w, panel.pill_width("Sans", 50.0, true));
        assert!(active_w >= 180.0 && active_w <= EXPANDED_WIDTH - 12.0);
        panel.set(None, false);
        assert_eq!(
            panel.pill_width("Sans", 50.0, false),
            compute_clock_pill_width(50.0, false)
        );
    }
}
