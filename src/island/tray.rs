//! System tray app icon strip (Row 4 at the end of the expanded ReIsland Bento grid)
//! and cohesive in-island DBusMenu browser.

use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::{PI, TAU};

use gtk::cairo::{self, Context, Filter, Format, ImageSurface, LineCap, LineJoin};
use gtk::gdk_pixbuf::Pixbuf;
use gtk::glib;
use gtk::pango::{Alignment, Weight};
use gtk::prelude::*;
use reko_lib::appearance::{lerp_rgb, Palette, Rgb};
use reko_lib::motion::Spring;

use super::{
    draw_chevron, draw_text_optical_y, measure_text_width, Rect, CARD_GAP, INNER_W, ROW1_Y, ROW3_H,
    ROW3_Y, SIDE_PAD,
};
use crate::motion::{color, press_scale, rounded_rect, ControlId, Material, Motion, EXPANDED_HEIGHT, MAX_TRAY_ITEMS};
use crate::tray::{DemoTrayKind, TrayItem, TrayMenuItem, TrayMenuPage, TrayStatus, TrayToggle};

pub(super) const ROW4_Y: f64 = ROW3_Y + ROW3_H; // 428.0 (frameless footer starts directly below Row 3)

// Variation D: frameless centered bare icons below a subtle hairline divider, no "Tray" text.
pub(super) const TRAY_COLS: usize = 8;
pub(super) const TRAY_MAX_ROWS: usize = 3;
const TRAY_DIVIDER_OFFSET_Y: f64 = 9.0;
const TRAY_DIVIDER_INSET_X: f64 = 10.0;
const TRAY_DIVIDER_GAP: f64 = 7.0;
const TRAY_TILE_SIZE: f64 = 34.0;
const TRAY_TILE_GAP: f64 = 6.0;
const TRAY_ROW_GAP: f64 = 6.0;
const TRAY_PAD_BOTTOM: f64 = 9.0;
const TRAY_ERROR_H: f64 = 16.0;
const TRAY_ERROR_GAP: f64 = 4.0;
const TRAY_ICON_SIZE: f64 = 20.0;

const MENU_PER_PAGE: usize = 5;
const MENU_BOTTOM_INSET: f64 = 14.0;
const MENU_HEADER_H: f64 = 28.0;
const MENU_LIST_Y: f64 = ROW1_Y + MENU_HEADER_H + CARD_GAP; // 90.0
const MENU_NAV_H: f64 = 38.0;
const MENU_ROW_GAP: f64 = CARD_GAP; // 8.0
const MENU_ROW_H: f64 = 40.0;

#[derive(Clone, Debug)]
struct DisplayMenuEntry {
    item: TrayMenuItem,
    separator_before: bool,
}

#[derive(Clone, Debug)]
pub(super) struct MenuStackEntry {
    page: TrayMenuPage,
    heading: String,
    entries: Vec<DisplayMenuEntry>,
    scroll_page: usize,
    /// Different for everything the menu has shown, so that a picture of it can be told apart.
    pub serial: u32,
    /// Middle of the tray icon or menu row that opened it, from the island's top left corner.
    origin: (f64, f64),
}

/// One page of the menu giving way to another.
struct PageTurn {
    /// The page that leaves.
    other: MenuStackEntry,
    /// How far the upper of both pages covers the lower one.
    front: Spring,
    origin: (f64, f64),
    /// Going back: the page that leaves flows back into where it came from.
    back: bool,
}

/// Liquid front behind which a page of the menu covers the cards or another page.
pub(super) struct MenuFront {
    pub covered: f64,
    pub origin: (f64, f64),
}

impl MenuStackEntry {
    /// Middle of the row that opens the submenu `id`, if this page shows it.
    fn row_origin(&self, id: i32) -> Option<(f64, f64)> {
        let index = self.entries.iter().position(|entry| entry.item.id == id)?;
        let slot = index.checked_sub(self.scroll_page * MENU_PER_PAGE)?;
        (slot < MENU_PER_PAGE).then(|| menu_row_rect(slot).center())
    }

    /// Rows on screen, as indices of the whole page.
    pub fn visible_rows(&self) -> std::ops::Range<usize> {
        let start = self.scroll_page * MENU_PER_PAGE;
        start..(start + MENU_PER_PAGE).min(self.entries.len())
    }

    fn from_page(page: TrayMenuPage, submenu: bool, serial: u32, origin: (f64, f64)) -> Self {
        let mut entries = Vec::with_capacity(page.items.len());
        let mut pending_sep = false;
        for item in &page.items {
            if item.is_separator {
                if !entries.is_empty() {
                    pending_sep = true;
                }
            } else {
                entries.push(DisplayMenuEntry {
                    item: item.clone(),
                    separator_before: pending_sep,
                });
                pending_sep = false;
            }
        }
        let heading = if submenu {
            format!("{} · {}", page.item_title, page.title)
        } else {
            page.title.clone()
        };
        Self {
            page,
            heading,
            entries,
            scroll_page: 0,
            serial,
            origin,
        }
    }
}

#[derive(Default)]
pub(super) struct TrayPanel {
    pub items: Vec<TrayItem>,
    menu_stack: Vec<MenuStackEntry>,
    last_menu: Option<MenuStackEntry>,
    pub menu_blend: Spring,
    /// Middle of the tray icon that opened the menu.
    menu_origin: (f64, f64),
    turn: Option<PageTurn>,
    serial: u32,
    pub error: Option<String>,
}

impl TrayPanel {
    pub fn visible_count(&self) -> usize {
        self.items.len().min(MAX_TRAY_ITEMS)
    }

    pub fn menu_open(&self) -> bool {
        !self.menu_stack.is_empty()
    }

    pub fn set_items(&mut self, items: Vec<TrayItem>, animate: bool) {
        self.items = items;
        if let Some(open_service) = self.menu_stack.first().map(|e| e.page.service_id.as_str()) {
            if !self.items.iter().any(|i| i.service_id == open_service) {
                self.close_menu(animate);
            }
        }
    }

    pub fn open_menu_page(&mut self, page: TrayMenuPage, push_submenu: bool, animate: bool) {
        let submenu = push_submenu && self.menu_open();
        let origin = if submenu {
            self.menu_stack.last().and_then(|top| top.row_origin(page.parent_id))
        } else if self.menu_blend.value > 0.05 {
            // Still on its way out. Keep the front where it is.
            Some(self.menu_origin)
        } else {
            let icon = self.items.iter().position(|item| item.service_id == page.service_id);
            icon.and_then(|i| self.tile_rect(i)).map(Rect::center)
        };
        let origin = origin.unwrap_or((SIDE_PAD + INNER_W * 0.5, MENU_LIST_Y));
        let serial = self.next_serial();
        let entry = MenuStackEntry::from_page(page, submenu, serial, origin);
        let before = self.menu_stack.last().cloned();
        if !submenu {
            self.menu_stack.clear();
            self.menu_origin = origin;
        }
        self.menu_stack.push(entry.clone());
        self.last_menu = Some(entry);
        self.turn = None;
        if let Some(other) = before.filter(|_| submenu && animate) {
            self.turn_page(other, origin, false);
        }
        self.menu_blend.retarget(1.0, animate);
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }

    fn turn_page(&mut self, other: MenuStackEntry, origin: (f64, f64), back: bool) {
        let goal = f64::from(!back);
        self.turn = Some(PageTurn {
            other,
            front: Spring { value: 1.0 - goal, velocity: 0.0, goal },
            origin,
            back,
        });
    }

    pub fn pop_menu(&mut self, animate: bool) {
        if self.menu_stack.len() > 1 {
            let child = self.menu_stack.pop();
            self.last_menu = self.menu_stack.last().cloned();
            self.turn = None;
            if let Some(child) = child.filter(|_| animate) {
                let origin = child.origin;
                self.turn_page(child, origin, true);
            }
        } else {
            self.close_menu(animate);
        }
    }

    pub fn close_menu(&mut self, animate: bool) {
        if let Some(top) = self.menu_stack.last() {
            self.last_menu = Some(top.clone());
        }
        self.menu_stack.clear();
        self.turn = None;
        self.menu_blend.retarget(0.0, animate);
    }

    #[cfg(test)]
    pub fn page_turning(&self) -> bool {
        self.turn.is_some()
    }

    /// Show the next or previous part of a long menu. Returns whether there is one.
    pub fn step_menu_page(&mut self, delta: isize, animate: bool) -> bool {
        let serial = self.next_serial();
        let nav_y = menu_nav_y(self.expanded_height(false));
        let Some(top) = self.menu_stack.last_mut() else {
            return false;
        };
        let button = if delta < 0 { ControlId::TrayMenuPrev } else { ControlId::TrayMenuNext };
        let origin = menu_nav_buttons(top, nav_y)
            .into_iter()
            .find(|(id, _, _)| *id == button)
            .map(|(_, rect, _)| rect.center());
        let max_page = top.entries.len().saturating_sub(1) / MENU_PER_PAGE;
        let next = if delta < 0 {
            top.scroll_page.saturating_sub(delta.unsigned_abs())
        } else {
            (top.scroll_page + delta as usize).min(max_page)
        };
        if next == top.scroll_page {
            return false;
        }
        let other = top.clone();
        top.scroll_page = next;
        top.serial = serial;
        self.last_menu = Some(top.clone());
        self.turn = None;
        if let Some(origin) = origin.filter(|_| animate) {
            self.turn_page(other, origin, false);
        }
        true
    }

    /// The page the menu shows, or showed last while it closes.
    pub fn shown_menu(&self) -> Option<&MenuStackEntry> {
        self.menu_stack.last().or(self.last_menu.as_ref())
    }

    /// The front between the cards and the menu.
    pub fn menu_front(&self) -> MenuFront {
        MenuFront {
            covered: self.menu_blend.value.clamp(0.0, 1.0),
            origin: self.menu_origin,
        }
    }

    /// While pages change: the lower and the upper one, and the front between them.
    pub fn page_front(&self) -> Option<(&MenuStackEntry, &MenuStackEntry, MenuFront)> {
        let turn = self.turn.as_ref()?;
        let shown = self.shown_menu()?;
        let (below, above) = if turn.back { (shown, &turn.other) } else { (&turn.other, shown) };
        let covered = turn.front.value.clamp(0.0, 1.0);
        Some((below, above, MenuFront { covered, origin: turn.origin }))
    }

    pub fn current_menu_item(&self, entry_index: usize) -> Option<(&TrayMenuPage, &TrayMenuItem)> {
        let top = self.menu_stack.last()?;
        let entry = top.entries.get(entry_index)?;
        Some((&top.page, &entry.item))
    }

    pub fn advance(&mut self, dt: f64, animate: bool) -> bool {
        if !animate {
            self.menu_blend.snap(self.menu_blend.goal);
            self.turn = None;
            return false;
        }
        // Slow enough to follow the front, quicker on the way back.
        let pace = |goal: f64| if goal > 0.5 { 15.0 } else { 19.0 };
        let mut moving = self.menu_blend.advance_critical(dt, pace(self.menu_blend.goal));
        if let Some(turn) = &mut self.turn {
            let front = &mut turn.front;
            moving = true;
            if !front.advance_critical(dt, pace(front.goal)) || (front.value - front.goal).abs() < 0.004 {
                self.turn = None;
            }
        }
        moving
    }

    pub fn strip_rect(&self) -> Option<Rect> {
        tray_strip_rect(self.visible_count(), self.error.is_some())
    }

    pub fn expanded_height(&self, devices_open: bool) -> f64 {
        if devices_open {
            return EXPANDED_HEIGHT;
        }
        if self.menu_open() {
            // Keep the shell at the same height as the tray view that opened the menu
            // so right-clicking a tray icon never shrinks the surface out from under the cursor.
            return expanded_height_for_tray(self.visible_count(), false).max(EXPANDED_HEIGHT);
        }
        expanded_height_for_tray(self.visible_count(), self.error.is_some())
    }

    pub fn hit_strip(&self, lx: f64, ly: f64) -> Option<ControlId> {
        let count = self.visible_count();
        let strip = tray_strip_rect(count, self.error.is_some())?;
        if !strip.contains(lx, ly, 0.0) {
            return None;
        }
        for idx in 0..count {
            if tray_tile_rect(strip, count, idx).contains(lx, ly, 1.5) {
                return Some(ControlId::TrayItem(idx));
            }
        }
        None
    }

    pub fn tile_rect(&self, idx: usize) -> Option<Rect> {
        let count = self.visible_count();
        if idx >= count {
            return None;
        }
        let strip = tray_strip_rect(count, self.error.is_some())?;
        Some(tray_tile_rect(strip, count, idx))
    }

    pub fn hit_menu(&self, lx: f64, ly: f64) -> Option<ControlId> {
        let top = self.menu_stack.last()?;
        let nav_y = menu_nav_y(self.expanded_height(false));
        let start = top.scroll_page * MENU_PER_PAGE;
        for (slot, (idx, entry)) in top
            .entries
            .iter()
            .enumerate()
            .skip(start)
            .take(MENU_PER_PAGE)
            .enumerate()
        {
            if entry.item.enabled && menu_row_rect(slot).contains(lx, ly, 0.0) {
                return Some(ControlId::TrayMenuItem(idx));
            }
        }
        menu_nav_buttons(top, nav_y)
            .into_iter()
            .find(|(_, r, _)| r.contains(lx, ly, 0.0))
            .map(|(id, _, _)| id)
    }
}

pub(super) fn tray_rows(count: usize) -> usize {
    if count == 0 {
        0
    } else {
        count.min(MAX_TRAY_ITEMS).div_ceil(TRAY_COLS).min(TRAY_MAX_ROWS)
    }
}

pub(super) fn tray_strip_height(count: usize, has_error: bool) -> f64 {
    let rows = tray_rows(count);
    if rows == 0 {
        return 0.0;
    }
    let error_extra = if has_error {
        TRAY_ERROR_GAP + TRAY_ERROR_H
    } else {
        0.0
    };
    TRAY_DIVIDER_OFFSET_Y
        + TRAY_DIVIDER_GAP
        + rows as f64 * TRAY_TILE_SIZE
        + (rows.saturating_sub(1)) as f64 * TRAY_ROW_GAP
        + error_extra
        + TRAY_PAD_BOTTOM
}

pub(super) fn tray_strip_rect(count: usize, has_error: bool) -> Option<Rect> {
    let h = tray_strip_height(count, has_error);
    if h <= 0.0 {
        return None;
    }
    Some(Rect {
        x: SIDE_PAD,
        y: ROW4_Y,
        w: INNER_W,
        h,
    })
}

pub(super) fn expanded_height_for_tray(count: usize, has_error: bool) -> f64 {
    let h = tray_strip_height(count, has_error);
    if h <= 0.0 {
        EXPANDED_HEIGHT
    } else {
        ROW4_Y + h
    }
}

pub(super) fn tray_tile_rect(strip: Rect, total_count: usize, idx: usize) -> Rect {
    let capped = total_count.min(MAX_TRAY_ITEMS);
    let row = idx / TRAY_COLS;
    let col = idx % TRAY_COLS;
    let row_start = row * TRAY_COLS;
    let row_count = capped.saturating_sub(row_start).clamp(1, TRAY_COLS);
    let row_w = row_count as f64 * TRAY_TILE_SIZE
        + (row_count.saturating_sub(1)) as f64 * TRAY_TILE_GAP;
    let start_x = strip.x + (strip.w - row_w) * 0.5;
    Rect {
        x: start_x + col as f64 * (TRAY_TILE_SIZE + TRAY_TILE_GAP),
        y: strip.y
            + TRAY_DIVIDER_OFFSET_Y
            + TRAY_DIVIDER_GAP
            + row as f64 * (TRAY_TILE_SIZE + TRAY_ROW_GAP),
        w: TRAY_TILE_SIZE,
        h: TRAY_TILE_SIZE,
    }
}

fn menu_nav_y(menu_height: f64) -> f64 {
    (menu_height - MENU_BOTTOM_INSET - MENU_NAV_H).max(MENU_LIST_Y + MENU_ROW_H + CARD_GAP)
}

fn menu_row_rect(slot: usize) -> Rect {
    Rect {
        x: SIDE_PAD,
        y: MENU_LIST_Y + slot as f64 * (MENU_ROW_H + MENU_ROW_GAP),
        w: INNER_W,
        h: MENU_ROW_H,
    }
}

fn menu_nav_buttons(entry: &MenuStackEntry, nav_y: f64) -> Vec<(ControlId, Rect, &'static str)> {
    let w = (INNER_W - 2.0 * CARD_GAP) / 3.0;
    let slot = |col: usize| Rect {
        x: SIDE_PAD + col as f64 * (w + CARD_GAP),
        y: nav_y,
        w,
        h: MENU_NAV_H,
    };
    let mut items = vec![(ControlId::TrayMenuBack, slot(0), "Back")];
    if entry.scroll_page > 0 {
        items.push((ControlId::TrayMenuPrev, slot(1), "Prev"));
    }
    if (entry.scroll_page + 1) * MENU_PER_PAGE < entry.entries.len() {
        items.push((ControlId::TrayMenuNext, slot(2), "Next"));
    }
    items
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_strip(
    cr: &Context,
    rect: Rect,
    panel: &TrayPanel,
    motion: &Motion,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 || panel.items.is_empty() {
        return Ok(());
    }

    // Subtle hairline separator directly below Row 3 (no outer box, no resting "Tray" label).
    let div_y = rect.y + TRAY_DIVIDER_OFFSET_Y;
    cr.move_to(rect.x + TRAY_DIVIDER_INSET_X, div_y);
    cr.line_to(rect.x + rect.w - TRAY_DIVIDER_INSET_X, div_y);
    color(
        cr,
        palette.divider,
        (if material.high_contrast { 0.45 } else { 0.14 }) * alpha,
    );
    cr.set_line_width(0.85);
    cr.stroke()?;

    // Centered rows of bare app icons (34x34 hover plate, 20x20 icon, up to 8 per row).
    let count = panel.visible_count();
    for (idx, item) in panel.items.iter().take(count).enumerate() {
        let tile = tray_tile_rect(rect, count, idx);
        let id = ControlId::TrayItem(idx);
        let hover = motion.control_focus(id);
        let press = motion.press_depth(id);
        draw_tray_tile(cr, tile, item, hover, press, palette, material, font_family, alpha)?;
    }

    // Only surface transient errors inline below the icons; zero text at rest.
    if let Some(err) = panel.error.as_deref() {
        let err_cy = rect.y + rect.h - TRAY_PAD_BOTTOM - TRAY_ERROR_H * 0.5;
        draw_text_optical_y(
            cr,
            font_family,
            10.5,
            Weight::Semibold,
            err,
            rect.x + TRAY_DIVIDER_INSET_X,
            err_cy,
            (rect.w - TRAY_DIVIDER_INSET_X * 2.0).max(24.0),
            Alignment::Center,
            true,
            false,
            palette.accent_windows,
            palette.text_shadow,
            alpha * 0.96,
        )?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_tray_tile(
    cr: &Context,
    rect: Rect,
    item: &TrayItem,
    hover: f64,
    press: f64,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    let attention = item.status == TrayStatus::NeedsAttention;

    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.93, press), press_scale(0.93, press));
        cr.translate(-cx, -cy);
    }

    // Bare at rest; soft rounded plate appears only on hover (or crisp outline in high contrast).
    if hover > 0.004 || material.high_contrast {
        rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 10.0);
        if hover > 0.004 {
            color(
                cr,
                palette.divider,
                material.control_opacity(0.13, 0.22) * hover * alpha,
            );
            cr.fill_preserve()?;
        }
        let stroke_col = lerp_rgb(palette.capsule_border, palette.text_primary, 0.25 * hover);
        let stroke_alpha = if material.high_contrast {
            0.35 + 0.60 * hover
        } else {
            0.26 * hover
        };
        color(cr, stroke_col, stroke_alpha * alpha);
        cr.set_line_width(if material.high_contrast { 1.25 } else { 0.9 });
        cr.stroke()?;
    }

    // Centered app icon (20x20 logical).
    if let Some(ref pixbuf) = item.icon {
        draw_pixbuf_fitted(cr, pixbuf, cx, cy, TRAY_ICON_SIZE, alpha)?;
    } else if let Some(kind) = item.demo_kind {
        let icon_col = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.68 + 0.32 * hover);
        draw_demo_tray_icon(cr, cx, cy, kind, icon_col, alpha)?;
    } else {
        let initial = item
            .display_name()
            .chars()
            .find(|c| c.is_alphanumeric())
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| String::from("?"));
        draw_text_optical_y(
            cr,
            font_family,
            12.5,
            Weight::Semibold,
            &initial,
            rect.x,
            cy,
            rect.w,
            Alignment::Center,
            false,
            false,
            palette.text_primary,
            palette.text_shadow,
            alpha * 0.92,
        )?;
    }

    // Optional SNI overlay icon at bottom-right of the icon box.
    if let Some(ref overlay) = item.overlay_icon {
        draw_pixbuf_fitted(cr, overlay, cx + 6.0, cy + 6.0, 9.5, alpha)?;
    } else if attention {
        // Subtle solid attention indicator dot (single cohesive accent, no glow/pulse).
        let dot_x = rect.x + rect.w - 6.5;
        let dot_y = rect.y + 6.5;
        cr.new_sub_path();
        cr.arc(dot_x, dot_y, 3.4, 0.0, TAU);
        color(cr, palette.ring_fill(), 0.92 * alpha);
        cr.fill()?;
        cr.new_sub_path();
        cr.arc(dot_x, dot_y, 2.3, 0.0, TAU);
        color(cr, palette.accent_action, alpha);
        cr.fill()?;
    }

    cr.restore()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_menu(
    cr: &Context,
    shell_left: f64,
    shell_top: f64,
    panel: &TrayPanel,
    entry: &MenuStackEntry,
    motion: &Motion,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 {
        return Ok(());
    }
    let shift = |r: Rect| Rect {
        x: shell_left + r.x,
        y: shell_top + r.y,
        w: r.w,
        h: r.h,
    };

    // Plain left-aligned header matching transfer::draw_devices, with inline error or page count.
    let header_cy = shell_top + ROW1_Y + MENU_HEADER_H * 0.5;
    let total_pages = entry.entries.len().div_ceil(MENU_PER_PAGE).max(1);
    let right_meta: Option<(String, Rgb, Weight, bool)> = if let Some(err) = panel.error.as_deref()
    {
        Some((err.to_owned(), palette.accent_windows, Weight::Semibold, false))
    } else if total_pages > 1 {
        Some((
            format!("{} / {total_pages}", entry.scroll_page + 1),
            palette.text_suggestion,
            Weight::Normal,
            true,
        ))
    } else {
        None
    };
    let right_w = if let Some((ref text, col, weight, tabular)) = right_meta {
        let w = (measure_text_width(font_family, 10.5, weight, text).ceil() + 4.0)
            .min(INNER_W * 0.52);
        draw_text_optical_y(
            cr,
            font_family,
            10.5,
            weight,
            text,
            shell_left + SIDE_PAD + INNER_W - 2.0 - w,
            header_cy,
            w,
            Alignment::Right,
            true,
            tabular,
            col,
            palette.text_shadow,
            alpha * 0.92,
        )?;
        w + 8.0
    } else {
        0.0
    };
    draw_text_optical_y(
        cr,
        font_family,
        12.5,
        Weight::Semibold,
        &entry.heading,
        shell_left + SIDE_PAD + 2.0,
        header_cy,
        (INNER_W - 4.0 - right_w).max(24.0),
        Alignment::Left,
        true,
        false,
        palette.text_primary,
        palette.text_shadow,
        alpha,
    )?;

    if entry.entries.is_empty() {
        let empty = shift(Rect {
            x: SIDE_PAD,
            y: MENU_LIST_Y,
            w: INNER_W,
            h: 44.0,
        });
        rounded_rect(cr, empty.x, empty.y, empty.w, empty.h, 14.0);
        color(
            cr,
            palette.recessed_fill(),
            material.control_opacity(0.30, 0.56) * alpha,
        );
        cr.fill_preserve()?;
        color(
            cr,
            palette.capsule_border,
            (if material.high_contrast { 0.65 } else { 0.14 }) * alpha,
        );
        cr.set_line_width(if material.high_contrast { 1.2 } else { 0.9 });
        cr.stroke()?;
        draw_text_optical_y(
            cr,
            font_family,
            11.5,
            Weight::Normal,
            "No menu actions available",
            empty.x + 12.0,
            empty.center().1,
            empty.w - 24.0,
            Alignment::Left,
            true,
            false,
            palette.text_suggestion,
            palette.text_shadow,
            alpha * 0.90,
        )?;
    } else {
        let start = entry.scroll_page * MENU_PER_PAGE;
        for (slot, (idx, row)) in entry
            .entries
            .iter()
            .enumerate()
            .skip(start)
            .take(MENU_PER_PAGE)
            .enumerate()
        {
            let rect = shift(menu_row_rect(slot));
            if row.separator_before && slot > 0 {
                let div_y = rect.y - MENU_ROW_GAP * 0.5;
                cr.move_to(rect.x + 14.0, div_y);
                cr.line_to(rect.x + rect.w - 14.0, div_y);
                color(
                    cr,
                    palette.divider,
                    (if material.high_contrast { 0.45 } else { 0.18 }) * alpha,
                );
                cr.set_line_width(0.85);
                cr.stroke()?;
            }

            let id = ControlId::TrayMenuItem(idx);
            let hover = if row.item.enabled {
                motion.control_focus(id)
            } else {
                0.0
            };
            let press = if row.item.enabled { motion.press_depth(id) } else { 0.0 };
            let (cx, cy) = rect.center();

            cr.save()?;
            if press != 0.0 {
                cr.translate(cx, cy);
                cr.scale(press_scale(0.97, press), press_scale(0.97, press));
                cr.translate(-cx, -cy);
            }

            rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 14.0);
            let base_fill = lerp_rgb(palette.recessed_fill(), palette.capsule_top, 0.35 * hover);
            let fill_alpha = if row.item.enabled {
                material.control_opacity(0.46, 0.80)
            } else {
                material.control_opacity(0.24, 0.45)
            };
            color(cr, base_fill, fill_alpha * alpha);
            cr.fill_preserve()?;
            let stroke_col = lerp_rgb(palette.capsule_border, palette.text_primary, 0.20 * hover);
            let stroke_alpha = if material.high_contrast {
                if row.item.enabled { 0.95 } else { 0.45 }
            } else if row.item.enabled {
                0.20 + 0.18 * hover
            } else {
                0.10
            };
            color(cr, stroke_col, stroke_alpha * alpha);
            cr.set_line_width(if material.high_contrast { 1.3 } else { 0.95 });
            cr.stroke()?;

            let mut text_x = rect.x + 12.0;
            if let Some(toggle) = row.item.toggle {
                draw_menu_toggle(
                    cr,
                    text_x + 6.5,
                    cy,
                    toggle,
                    palette,
                    alpha * if row.item.enabled { 1.0 } else { 0.5 },
                )?;
                text_x += 20.0;
            }
            let right_pad = if row.item.has_submenu { 26.0 } else { 12.0 };
            let text_w = (rect.x + rect.w - right_pad - text_x).max(24.0);
            draw_text_optical_y(
                cr,
                font_family,
                12.0,
                if row.item.enabled {
                    Weight::Semibold
                } else {
                    Weight::Normal
                },
                &row.item.label,
                text_x,
                cy,
                text_w,
                Alignment::Left,
                true,
                false,
                if row.item.enabled {
                    palette.text_primary
                } else {
                    palette.text_suggestion
                },
                palette.text_shadow,
                alpha * if row.item.enabled { 1.0 } else { 0.65 },
            )?;

            if row.item.has_submenu {
                let chev_col = lerp_rgb(palette.text_suggestion, palette.text_primary, hover);
                draw_chevron(
                    cr,
                    rect.x + rect.w - 13.0 + 1.5 * hover,
                    cy,
                    chev_col,
                    (0.48 + 0.44 * hover) * alpha,
                )?;
            }
            cr.restore()?;
        }
    }

    let nav_y = menu_nav_y(panel.expanded_height(false));
    for (id, rect, caption) in menu_nav_buttons(entry, nav_y) {
        draw_menu_nav_button(
            cr,
            shift(rect),
            caption,
            id,
            motion,
            palette,
            material,
            font_family,
            alpha,
        )?;
    }

    Ok(())
}

fn draw_menu_toggle(
    cr: &Context,
    cx: f64,
    cy: f64,
    toggle: TrayToggle,
    palette: &Palette,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    match toggle {
        TrayToggle::Checkmark(checked) => {
            rounded_rect(cr, cx - 5.5, cy - 5.5, 11.0, 11.0, 3.0);
            if checked {
                color(cr, palette.accent_action, 0.24 * alpha);
                cr.fill_preserve()?;
                color(cr, palette.accent_action, alpha);
                cr.set_line_width(1.2);
                cr.stroke()?;
                cr.move_to(cx - 2.8, cy + 0.1);
                cr.line_to(cx - 0.6, cy + 2.4);
                cr.line_to(cx + 3.1, cy - 2.2);
                cr.set_line_width(1.6);
                cr.stroke()?;
            } else {
                color(cr, palette.text_suggestion, 0.60 * alpha);
                cr.set_line_width(1.2);
                cr.stroke()?;
            }
        }
        TrayToggle::Radio(selected) => {
            cr.new_sub_path();
            cr.arc(cx, cy, 5.2, 0.0, TAU);
            if selected {
                color(cr, palette.accent_action, alpha);
                cr.set_line_width(1.3);
                cr.stroke()?;
                cr.new_sub_path();
                cr.arc(cx, cy, 2.5, 0.0, TAU);
                cr.fill()?;
            } else {
                color(cr, palette.text_suggestion, 0.60 * alpha);
                cr.set_line_width(1.2);
                cr.stroke()?;
            }
        }
    }
    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_menu_nav_button(
    cr: &Context,
    r: Rect,
    text: &str,
    id: ControlId,
    motion: &Motion,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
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
    rounded_rect(cr, r.x, r.y, r.w, r.h, 14.0);
    let base_fill = lerp_rgb(palette.recessed_fill(), palette.capsule_top, 0.35 * hover);
    color(cr, base_fill, material.control_opacity(0.46, 0.80) * alpha);
    cr.fill_preserve()?;
    let stroke_col = lerp_rgb(palette.capsule_border, palette.text_primary, 0.20 * hover);
    color(
        cr,
        stroke_col,
        (if material.high_contrast {
            0.95
        } else {
            0.20 + 0.18 * hover
        }) * alpha,
    );
    cr.set_line_width(if material.high_contrast { 1.4 } else { 1.0 });
    cr.stroke()?;
    draw_text_optical_y(
        cr,
        font_family,
        12.0,
        Weight::Semibold,
        text,
        r.x + 8.0,
        cy,
        r.w - 16.0,
        Alignment::Center,
        true,
        false,
        palette.text_primary,
        palette.text_shadow,
        alpha,
    )?;
    cr.restore()
}

fn pixbuf_surface(pixbuf: &Pixbuf) -> Result<ImageSurface, cairo::Error> {
    thread_local! {
        static CACHE: RefCell<HashMap<usize, (glib::WeakRef<Pixbuf>, ImageSurface)>> =
            RefCell::new(HashMap::new());
    }
    let key = pixbuf.as_ptr() as usize;
    CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some((weak, surface)) = map.get(&key) {
            if weak.upgrade().is_some_and(|alive| alive == *pixbuf) {
                return Ok(surface.clone());
            }
        }
        let surface = ImageSurface::create(Format::ARgb32, pixbuf.width(), pixbuf.height())?;
        {
            let ctx = Context::new(&surface)?;
            ctx.set_operator(cairo::Operator::Source);
            ctx.set_source_pixbuf(pixbuf, 0.0, 0.0);
            ctx.paint()?;
        }
        if map.len() >= 64 {
            map.retain(|_, (weak, _)| weak.upgrade().is_some());
        }
        map.insert(key, (pixbuf.downgrade(), surface.clone()));
        Ok(surface)
    })
}

fn scaled_pixbuf_surface(
    cr: &Context,
    pixbuf: &Pixbuf,
    box_size: f64,
) -> Result<(ImageSurface, f64, f64), cairo::Error> {
    thread_local! {
        static SCALED_CACHE: RefCell<HashMap<(usize, i32, i32), (glib::WeakRef<Pixbuf>, ImageSurface)>> =
            RefCell::new(HashMap::new());
    }
    let iw = f64::from(pixbuf.width().max(1));
    let ih = f64::from(pixbuf.height().max(1));
    let scale = (box_size / iw.max(ih)).min(2.0);
    let target_w = iw * scale;
    let target_h = ih * scale;
    let mat = cr.matrix();
    let (dsx, dsy) = cr.target().device_scale();
    let sx = mat.xx().hypot(mat.yx()) * dsx;
    let sy = mat.xy().hypot(mat.yy()) * dsy;
    let sx = if sx.is_finite() && sx > 0.05 { sx } else { 1.0 };
    let sy = if sy.is_finite() && sy > 0.05 { sy } else { 1.0 };
    let dev_w = (target_w * sx).ceil().max(1.0) as i32;
    let dev_h = (target_h * sy).ceil().max(1.0) as i32;
    let key = (pixbuf.as_ptr() as usize, dev_w, dev_h);
    let surf = SCALED_CACHE.with(|cache| -> Result<ImageSurface, cairo::Error> {
        let mut map = cache.borrow_mut();
        if let Some((weak, surf)) = map.get(&key) {
            if weak.upgrade().is_some_and(|alive| alive == *pixbuf) {
                return Ok(surf.clone());
            }
        }
        let orig = pixbuf_surface(pixbuf)?;
        let surf = ImageSurface::create(Format::ARgb32, dev_w, dev_h)?;
        surf.set_device_scale(f64::from(dev_w) / target_w, f64::from(dev_h) / target_h);
        {
            let ctx = Context::new(&surf)?;
            ctx.set_operator(cairo::Operator::Source);
            ctx.scale(scale, scale);
            ctx.set_source_surface(&orig, 0.0, 0.0)?;
            ctx.source().set_filter(Filter::Best);
            ctx.paint()?;
        }
        if map.len() >= 64 {
            map.retain(|_, (weak, _)| weak.upgrade().is_some());
            if map.len() >= 64 {
                map.clear();
            }
        }
        map.insert(key, (pixbuf.downgrade(), surf.clone()));
        Ok(surf)
    })?;
    Ok((surf, target_w, target_h))
}

fn draw_pixbuf_fitted(
    cr: &Context,
    pixbuf: &Pixbuf,
    cx: f64,
    cy: f64,
    box_size: f64,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if let Ok((surf, tw, th)) = scaled_pixbuf_surface(cr, pixbuf, box_size) {
        cr.set_source_surface(&surf, cx - tw * 0.5, cy - th * 0.5)?;
        cr.source().set_filter(Filter::Bilinear);
        return cr.paint_with_alpha(alpha.clamp(0.0, 1.0));
    }
    let iw = f64::from(pixbuf.width().max(1));
    let ih = f64::from(pixbuf.height().max(1));
    let scale = (box_size / iw.max(ih)).min(2.0);
    cr.save()?;
    cr.translate(cx, cy);
    cr.scale(scale, scale);
    cr.set_source_pixbuf(pixbuf, -iw * 0.5, -ih * 0.5);
    cr.paint_with_alpha(alpha.clamp(0.0, 1.0))?;
    cr.restore()
}

fn draw_demo_tray_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    kind: DemoTrayKind,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.65);

    match kind {
        DemoTrayKind::Chat => {
            // Minimal rounded speech bubble with subtle message lines
            let left = cx - 7.0;
            let right = cx + 7.0;
            let top = cy - 6.0;
            let bottom = cy + 3.4;
            let r = 2.8;
            cr.move_to(left + r, top);
            cr.line_to(right - r, top);
            cr.arc(right - r, top + r, r, -PI * 0.5, 0.0);
            cr.line_to(right, bottom - r);
            cr.arc(right - r, bottom - r, r, 0.0, PI * 0.5);
            cr.line_to(cx - 0.8, bottom);
            cr.line_to(cx - 4.2, cy + 6.2);
            cr.line_to(left + r, bottom);
            cr.arc(left + r, bottom - r, r, PI * 0.5, PI);
            cr.line_to(left, top + r);
            cr.arc(left + r, top + r, r, PI, PI * 1.5);
            cr.close_path();
            cr.stroke()?;

            cr.set_line_width(1.45);
            cr.move_to(cx - 3.4, cy - 2.4);
            cr.line_to(cx + 3.4, cy - 2.4);
            cr.move_to(cx - 3.4, cy + 0.4);
            cr.line_to(cx + 1.2, cy + 0.4);
            cr.stroke()?;
        }
        DemoTrayKind::Music => {
            // Clean beamed eighth notes
            cr.new_sub_path();
            cr.arc(cx - 3.8, cy + 4.3, 2.1, 0.0, TAU);
            cr.fill()?;
            cr.new_sub_path();
            cr.arc(cx + 3.8, cy + 2.9, 2.1, 0.0, TAU);
            cr.fill()?;

            cr.move_to(cx - 1.9, cy + 4.1);
            cr.line_to(cx - 1.9, cy - 4.6);
            cr.line_to(cx + 5.7, cy - 6.3);
            cr.line_to(cx + 5.7, cy + 2.7);
            cr.stroke()?;
        }
        DemoTrayKind::Recorder => {
            // Clean video camera silhouette
            rounded_rect(cr, cx - 7.2, cy - 4.6, 10.0, 9.2, 2.2);
            cr.stroke()?;
            cr.move_to(cx + 3.2, cy - 1.8);
            cr.line_to(cx + 7.2, cy - 4.0);
            cr.line_to(cx + 7.2, cy + 4.0);
            cr.line_to(cx + 3.2, cy + 1.8);
            cr.close_path();
            cr.stroke()?;
        }
        DemoTrayKind::Sync => {
            // Opposing circular sync arcs with clean tangent arrowheads
            let r = 5.8;
            let draw_arc_arrow = |start: f64, end: f64| -> Result<(), cairo::Error> {
                cr.new_sub_path();
                cr.arc(cx, cy, r, start, end);
                cr.stroke()?;

                let tip_x = cx + r * end.cos();
                let tip_y = cy + r * end.sin();
                let back_angle = end.sin().atan2(-end.cos());
                let barb = 2.9;
                for spread in [-0.72, 0.72] {
                    let a = back_angle + spread;
                    cr.move_to(tip_x + barb * a.cos(), tip_y + barb * a.sin());
                    cr.line_to(tip_x, tip_y);
                }
                cr.stroke()
            };
            draw_arc_arrow(-2.55, -0.45)?;
            draw_arc_arrow(PI - 2.55, PI - 0.45)?;
        }
        DemoTrayKind::Keyboard => {
            // Compact keyboard keycaps outline
            rounded_rect(cr, cx - 7.5, cy - 5.0, 15.0, 10.0, 2.4);
            cr.stroke()?;
            for dx in [-4.0, 0.0, 4.0] {
                cr.move_to(cx + dx, cy - 1.6);
                cr.line_to(cx + dx + 0.01, cy - 1.6);
            }
            cr.move_to(cx - 3.5, cy + 2.0);
            cr.line_to(cx + 3.5, cy + 2.0);
            cr.stroke()?;
        }
    }
    cr.restore()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_strip_geometry_fits_inner_width_without_overlap() {
        assert_eq!(tray_strip_height(0, false), 0.0);
        assert_eq!(expanded_height_for_tray(0, false), EXPANDED_HEIGHT);

        for count in [1usize, 3, 5, 8, 9, 16, 24] {
            let strip = tray_strip_rect(count, false).unwrap();
            assert!((strip.x - SIDE_PAD).abs() < 0.01);
            assert!((strip.w - INNER_W).abs() < 0.01);
            let mut tiles = Vec::new();
            for i in 0..count {
                let t = tray_tile_rect(strip, count, i);
                assert!(t.x >= strip.x - 0.01);
                assert!(t.x + t.w <= strip.x + strip.w + 0.01);
                assert!(t.y >= strip.y + TRAY_DIVIDER_OFFSET_Y - 0.01);
                assert!(t.y + t.h <= strip.y + strip.h - TRAY_PAD_BOTTOM + 0.01);
                tiles.push(t);
            }
            // Verify every row is horizontally centered inside the island.
            let strip_cx = strip.x + strip.w * 0.5;
            for row in 0..tray_rows(count) {
                let start = row * TRAY_COLS;
                let end = (start + TRAY_COLS).min(count);
                let row_left = tiles[start].x;
                let row_right = tiles[end - 1].x + tiles[end - 1].w;
                let row_cx = (row_left + row_right) * 0.5;
                assert!(
                    (row_cx - strip_cx).abs() < 0.01,
                    "row {row} of {count} not centered: row_cx={row_cx}, strip_cx={strip_cx}"
                );
            }
            for (i, a) in tiles.iter().enumerate() {
                for b in &tiles[i + 1..] {
                    let separated = a.x + a.w <= b.x + 0.01
                        || b.x + b.w <= a.x + 0.01
                        || a.y + a.h <= b.y + 0.01
                        || b.y + b.h <= a.y + 0.01;
                    assert!(separated, "overlapping tray tiles: {a:?} vs {b:?}");
                }
            }
        }
        assert!(
            expanded_height_for_tray(MAX_TRAY_ITEMS, true) <= crate::motion::MAX_EXPANDED_HEIGHT
        );
    }

    #[test]
    fn tray_menu_stack_handles_submenus_pagination_and_closing() {
        let mut panel = TrayPanel::default();
        let items = TrayItem::demo_items();
        panel.set_items(items, false);
        assert!(!panel.menu_open());

        let root = TrayMenuPage::demo_menu("demo.chat/StatusNotifierItem", "Messages", 0);
        let height_before = panel.expanded_height(false);
        let tile = panel.tile_rect(0).unwrap();
        panel.open_menu_page(root, false, false);
        assert!(panel.menu_open());
        // Opening a tray menu must NOT shrink the island out from under the user's cursor.
        let height_open = panel.expanded_height(false);
        assert_eq!(height_open, height_before);
        assert!(tile.y + tile.h <= height_open);

        // Separator is collapsed onto the next item instead of taking a row slot.
        assert_eq!(panel.menu_stack[0].entries.len(), 4);
        assert!(panel.menu_stack[0].entries[3].separator_before);

        let sub = TrayMenuPage::demo_menu("demo.chat/StatusNotifierItem", "Messages", 100);
        panel.open_menu_page(sub, true, false);
        assert_eq!(panel.menu_stack.len(), 2);

        panel.pop_menu(false);
        assert_eq!(panel.menu_stack.len(), 1);
        panel.pop_menu(false);
        assert!(!panel.menu_open());
    }

    #[test]
    fn renders_tray_strip_and_tray_menu_cleanly() {
        use super::super::{
            compute_clock_pill_width, compute_ws_pill_width, configure_crisp_context,
            draw_header, measure_clock_only_width, measure_text_width,
            measure_ws_label_width, Cards, Changes, Frame, IslandData, StatusPanel, TransferPanel,
        };
        use crate::hyprland::WorkspaceState;
        use crate::motion::EXPANDED_WIDTH;
        use crate::system::SystemSnapshot;

        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 80,
            compositor_blur: false,
            high_contrast: false,
        };
        let scale = 2.0;
        let pad = 20.0;

        let render_scene = |tray_panel: TrayPanel, hovered: Option<ControlId>, out_env: &str| {
            let clock_only_w = measure_clock_only_width(font);
            let ws_label_w = measure_ws_label_width(font);
            let pct_w = measure_text_width(font, 12.0, Weight::Semibold, "100%").ceil() + 2.0;
            let clock_pill_w = compute_clock_pill_width(clock_only_w, false);
            let ws_pill_w = compute_ws_pill_width(4, ws_label_w, false);
            let target_h = tray_panel.expanded_height(false);
            let logical_w = EXPANDED_WIDTH + pad * 2.0;
            let logical_h = target_h + pad * 2.0;
            let px_w = (logical_w * scale) as i32;
            let px_h = (logical_h * scale) as i32;

            let data = IslandData {
                workspaces: WorkspaceState::demo(),
                system: SystemSnapshot::demo(),
                caffeine_active: false,
                clock_text: String::from("11:17"),
                date_text: String::from("Fri, Dec 4"),
                clock_only_w,
                ws_label_w,
                battery_pct_w: pct_w,
                clock_pill_width: clock_pill_w,
                ws_pill_width: ws_pill_w,
                transfer: TransferPanel::default(),
                status: StatusPanel::default(),
                tray: tray_panel,
                charge: reko_lib::silk_progress::SilkMotion::at(0.78),
                inline_error: None,
                changes: Changes::default(),
            };
            let mut motion = Motion::new(clock_pill_w, ws_pill_w, &[1, 2, 3, 4], 2, 1_000, false);
            motion.set_expanded_height(target_h, false);
            motion.set_expanded(true, false);
            if let Some(ctrl) = hovered {
                motion.set_hovered(true, Some(ctrl), false);
            }
            let mut pose = motion.pose();
            pose.top_y = pad;

            let mut surf = ImageSurface::create(Format::ARgb32, px_w, px_h).unwrap();
            {
                let cr = Context::new(&surf).unwrap();
                configure_crisp_context(&cr);
                cr.scale(scale, scale);
                let cx = logical_w * 0.5;
                pose.draw_shell(&cr, cx, &palette, material, 0.0, 0.0, None)
                    .unwrap();
                let left = cx - pose.width * 0.5;
                draw_header(
                    &cr, left, pose.top_y, pose.width, &data, &motion, false, &palette, material,
                    font, 1.0,
                )
                .unwrap();
                let frame = Frame {
                    scale,
                    screen_center_x: cx,
                    data: &data,
                    motion: &motion,
                    pinned: false,
                    palette: &palette,
                    material,
                    font,
                };
                cr.translate(left, pose.top_y);
                frame.paint_body(&cr, 1.0, &mut Cards::default()).unwrap();
            }
            surf.flush();
            let stride = surf.stride() as usize;
            let bytes = surf.data().unwrap();
            assert!(bytes.iter().skip(3).step_by(4).any(|&a| a > 32));

            if let Ok(path) = std::env::var(out_env) {
                let mut rgba = Vec::with_capacity((px_w * px_h * 4) as usize);
                for y in 0..px_h as usize {
                    for x in 0..px_w as usize {
                        let i = y * stride + x * 4;
                        let (b, g, r, a) = (bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]);
                        if a == 0 {
                            rgba.extend_from_slice(&[0, 0, 0, 0]);
                        } else if a == 255 {
                            rgba.extend_from_slice(&[r, g, b, 255]);
                        } else {
                            let af = f64::from(a);
                            rgba.push((f64::from(r) * 255.0 / af).round().clamp(0.0, 255.0) as u8);
                            rgba.push((f64::from(g) * 255.0 / af).round().clamp(0.0, 255.0) as u8);
                            rgba.push((f64::from(b) * 255.0 / af).round().clamp(0.0, 255.0) as u8);
                            rgba.push(a);
                        }
                    }
                }
                let pb = Pixbuf::from_bytes(
                    &glib::Bytes::from_owned(rgba),
                    gtk::gdk_pixbuf::Colorspace::Rgb,
                    true,
                    8,
                    px_w,
                    px_h,
                    px_w * 4,
                );
                pb.savev(&path, "png", &[]).unwrap();
            }
        };

        // 1. Default 1-row tray with 5 demo apps
        let mut p1 = TrayPanel::default();
        p1.set_items(TrayItem::demo_items(), false);
        render_scene(p1, None, "REISLAND_TRAY_PREVIEW_1");

        // 2. Hovered first tray app (Messages with NeedsAttention & detail)
        let mut p2 = TrayPanel::default();
        p2.set_items(TrayItem::demo_items(), false);
        render_scene(p2, Some(ControlId::TrayItem(0)), "REISLAND_TRAY_PREVIEW_HOVER");

        // 3. Two rows and overflow
        let mut two_rows = TrayPanel::default();
        let mut items = TrayItem::demo_items();
        items.extend(TrayItem::demo_items());
        two_rows.set_items(items, false);
        render_scene(two_rows, None, "REISLAND_TRAY_PREVIEW_2ROWS");

        let mut items_overflow = Vec::new();
        while items_overflow.len() < MAX_TRAY_ITEMS + 2 {
            items_overflow.extend(TrayItem::demo_items());
        }
        let mut p3 = TrayPanel::default();
        p3.set_items(items_overflow, false);
        assert_eq!(p3.visible_count(), MAX_TRAY_ITEMS);
        render_scene(p3, None, "REISLAND_TRAY_PREVIEW_OVERFLOW");

        // 4. Open in-island tray DBusMenu (root + submenu)
        let mut p4 = TrayPanel::default();
        p4.set_items(TrayItem::demo_items(), false);
        p4.open_menu_page(
            TrayMenuPage::demo_menu("demo.chat/StatusNotifierItem", "Messages", 0),
            false,
            false,
        );
        render_scene(p4, Some(ControlId::TrayMenuItem(1)), "REISLAND_TRAY_PREVIEW_MENU");

        let mut p5 = TrayPanel::default();
        p5.set_items(TrayItem::demo_items(), false);
        p5.open_menu_page(
            TrayMenuPage::demo_menu("demo.chat/StatusNotifierItem", "Messages", 0),
            false,
            false,
        );
        p5.open_menu_page(
            TrayMenuPage::demo_menu("demo.chat/StatusNotifierItem", "Messages", 100),
            true,
            false,
        );
        render_scene(p5, Some(ControlId::TrayMenuItem(0)), "REISLAND_TRAY_PREVIEW_SUBMENU");

        // 5. Real application-supplied Pixbuf icon still renders on top of demo fallback
        let pixbuf = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, true, 8, 40, 40).unwrap();
        pixbuf.fill(0x4a_90_e2_ff);
        let mut real_items = TrayItem::demo_items();
        real_items[0].icon = Some(pixbuf);
        real_items[0].demo_kind = None;
        let mut p6 = TrayPanel::default();
        p6.set_items(real_items, false);
        render_scene(p6, None, "REISLAND_TRAY_PREVIEW_REAL");
    }
}
