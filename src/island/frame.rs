//! One frame of the island: its shell, the header and the cards of the open menu.
//!
//! The header is drawn live. The cards are kept as a picture and only those that changed are
//! drawn again, so the menu can open, close and respond to the pointer without redrawing every
//! label on every frame.

use std::hash::{DefaultHasher, Hasher};

use gtk::cairo::{Filter, Format, ImageSurface, Operator};
use reko_lib::lens::{self, Bead, Glass, Pour};
use reko_lib::wayland_blur::RegionScratch;

use super::*;
use crate::motion::{shell_rim, EXPANDED_RADIUS, MAX_POWER_PROFILES, MAX_TRAY_ITEMS, SHADOW_STEPS};

/// What a frame shows, and how it looks.
pub(super) struct Frame<'a> {
    /// Widget units per logical unit.
    pub scale: f64,
    /// Middle of the surface in logical units.
    pub screen_center_x: f64,
    pub data: &'a IslandData,
    pub motion: &'a Motion,
    pub pinned: bool,
    pub palette: &'a Palette,
    pub material: Material,
    pub font: &'a str,
}

/// Opacity of everything inside the shell.
pub(super) fn content_alpha(motion: &Motion) -> f64 {
    smoothstep(0.30, 0.80, motion.pose().open) * motion.handoff_content_alpha()
}

/// Rectangle the shell and its shadow can touch, in logical units.
pub(super) fn painted_bounds(motion: &Motion, screen_center_x: f64) -> (f64, f64, f64, f64) {
    const PAD: f64 = 24.0;
    if motion.lift() > 0.0 {
        return motion.lens_shape(screen_center_x).bounds();
    }
    let pose = motion.pose();
    (
        screen_center_x + pose.x_offset - pose.width * 0.5 - PAD,
        pose.top_y - PAD,
        pose.width + PAD * 2.0,
        pose.height + PAD * 2.0,
    )
}

/// Add the area of the moving glass to the compositor blur region.
pub(super) fn append_moving_blur(
    motion: &Motion,
    scratch: &mut RegionScratch,
    surface_w: i32,
    scale: f64,
) {
    motion
        .lens_shape(f64::from(surface_w) / scale * 0.5)
        .region_rows(scale, surface_w, |rect| scratch.push_rect(rect));
}

impl Frame<'_> {
    fn status_rim(&self) -> Option<(Rgb, f64)> {
        let compact = (1.0 - self.motion.ws_strip_visibility()).clamp(0.0, 1.0);
        if self.data.transfer.active().is_some_and(|t| t.pending) {
            None
        } else {
            self.data.status.rim_tint(self.palette, compact)
        }
    }

    /// The resting shell without its content.
    pub fn paint_shell(&self, cr: &Context) -> Result<(), cairo::Error> {
        self.motion.pose().draw_shell(
            cr,
            self.screen_center_x,
            self.palette,
            self.material,
            self.motion.hover_blend(),
            self.motion.ws_flash_blend(),
            self.status_rim(),
        )
    }

    /// Paint the island. `cr` works in logical units.
    pub fn paint(&self, cr: &Context, cards: &mut Cards) -> Result<(), cairo::Error> {
        let motion = self.motion;
        let pose = motion.pose();
        if motion.lift() == 0.0 {
            self.paint_shell(cr)?;
            let center_x = self.screen_center_x + pose.x_offset;
            return self.paint_content(cr, center_x, pose.top_y, pose.width, pose.height, cards);
        }

        let shape = motion.lens_shape(self.screen_center_x);
        let (rim, rim_alpha, rim_width) = shell_rim(
            self.palette,
            self.material,
            motion.hover_blend(),
            motion.ws_flash_blend(),
            self.status_rim(),
        );
        let glass = Glass {
            fill: self.palette.ring_fill(),
            fill_alpha: self.material.panel_opacity(),
            rim,
            rim_alpha,
            rim_width,
            rim_offset: -0.5,
            shadow: self.palette.shadow,
            shadow_steps: SHADOW_STEPS.map(|(at, weight)| (at, 2.8, 0.13 * weight)),
            lift: motion.lift(),
            opacity: smoothstep(0.0, 0.28, pose.open),
            gloss: 0.0,
            bottom_fade: motion.bottom_fade(),
        };
        lens::shell(cr, &shape, &glass, |cr| {
            configure_crisp_context(cr);
            let top = shape.cy - shape.height * 0.5;
            self.paint_content(cr, shape.cx, top, shape.width, shape.height, cards)
        })
    }

    fn paint_content(
        &self,
        cr: &Context,
        center_x: f64,
        top: f64,
        width: f64,
        height: f64,
        cards: &mut Cards,
    ) -> Result<(), cairo::Error> {
        let motion = self.motion;
        let alpha = content_alpha(motion);
        if alpha <= 0.004 {
            return Ok(());
        }
        // Compact content stays centred while the pill's height breathes, but it does not follow
        // the glass down when the menu opens.
        let compact = 1.0 - smoothstep(0.0, 0.2, motion.expand_blend());
        let resting_height = motion.pose().height.max(PILL_HEIGHT);
        let header = Rect {
            x: center_x - width * 0.5,
            y: top + (height - resting_height) * 0.5 * compact,
            w: width,
            h: ROW1_Y,
        };
        if overlaps(header, cr.clip_extents()?) {
            cr.save()?;
            clip_inside(cr, Rect { y: top, h: height, ..header }, motion.pose().radius);
            draw_header(
                cr,
                header.x,
                header.y,
                header.w,
                self.data,
                motion,
                self.pinned,
                self.palette,
                self.material,
                self.font,
                alpha,
            )?;
            cr.restore()?;
        }

        let body_alpha = alpha * motion.expanded_body_alpha();
        if body_alpha > 0.004 {
            let scale = motion.expanded_body_scale();
            cr.save()?;
            cr.translate(center_x, top);
            cr.scale(scale, scale);
            cr.translate(-EXPANDED_WIDTH * 0.5, 0.0);
            self.paint_body(cr, body_alpha, cards)?;
            cr.restore()?;
        } else if motion.is_expanded() {
            // The menu is on its way. Draw its cards one by one before they come into view.
            cards.prepare_one(cr, self)?;
        }
        Ok(())
    }

    /// The part of the open menu below its header, with its own top left corner as the origin.
    pub fn paint_body(
        &self,
        cr: &Context,
        alpha: f64,
        cards: &mut Cards,
    ) -> Result<(), cairo::Error> {
        let (data, motion) = (self.data, self.motion);
        let tray_menu = data.tray.menu_front();
        if tray_menu.covered > MENU_GONE {
            return cards.paint_menu(cr, self, tray_menu, alpha);
        }
        let devices = data.transfer.menu_blend.value.clamp(0.0, 1.0);
        if devices > 0.004 {
            cr.save()?;
            clip_inside(cr, WHOLE_MENU, EXPANDED_RADIUS);
            transfer::draw_devices(
                cr,
                0.0,
                0.0,
                &data.transfer,
                motion,
                self.palette,
                self.material,
                self.font,
                alpha * devices,
            )?;
            cr.restore()?;
            if devices > 0.996 {
                return Ok(());
            }
        }
        cards.paint(cr, self, alpha * (1.0 - devices))
    }

    /// Draw one card where it lies in the menu.
    fn draw_card(&self, cr: &Context, card: Card, rect: Rect) -> Result<(), cairo::Error> {
        let Self { data, motion, palette, material, font, .. } = *self;
        // Single cohesive accent across the view ($baseline-ui), matching JAMeWi.
        let accent = palette.accent_action;
        let error_for = |id: ControlId| -> Option<&str> {
            data.inline_error
                .as_ref()
                .filter(|(c, _)| *c == id)
                .map(|(_, msg)| msg.as_str())
        };
        let hover = |id| motion.control_focus(id);
        let press = |id| motion.press_depth(id);
        match card {
            Card::Send => {
                transfer::draw_row(cr, rect, data, motion, palette, material, font, 1.0)
            }
            Card::Wifi => {
                let error = error_for(ControlId::Wifi);
                let wifi = &data.system.wifi;
                draw_hero_card(
                    cr,
                    rect,
                    &wifi.label,
                    error.unwrap_or(&wifi.detail),
                    error.is_some(),
                    wifi.connected,
                    accent,
                    hover(ControlId::Wifi),
                    press(ControlId::Wifi),
                    palette,
                    material,
                    font,
                    1.0,
                    |cr, cx, cy, col, a| {
                        if wifi.wired {
                            draw_ethernet_icon(cr, cx, cy, col, a)
                        } else {
                            draw_wifi_icon(cr, cx, cy, col, a)
                        }
                    },
                )
            }
            Card::Bluetooth => {
                let error = error_for(ControlId::Bluetooth);
                let bluetooth = &data.system.bluetooth;
                let primary = if error.is_none() && bluetooth.connected {
                    bluetooth.primary()
                } else {
                    None
                };
                let well = primary.map(|dev| HeroWellProgress {
                    fraction: dev.battery.map(|pct| f64::from(pct.min(100)) / 100.0),
                    state_color: bt_battery_color(palette, dev.battery, dev.charging),
                    charging: dev.charging && dev.battery.is_some(),
                    tint_subtitle: is_bt_low_battery(dev.battery, dev.charging),
                });
                let kind = primary.map_or(BluetoothDeviceKind::Generic, |dev| dev.kind);
                draw_hero_card_inner(
                    cr,
                    rect,
                    "Bluetooth",
                    error.unwrap_or(&bluetooth.detail),
                    error.is_some(),
                    bluetooth.connected || bluetooth.powered,
                    accent,
                    well,
                    hover(ControlId::Bluetooth),
                    press(ControlId::Bluetooth),
                    palette,
                    material,
                    font,
                    1.0,
                    |cr, cx, cy, col, a| draw_bt_device_icon(cr, cx, cy, kind, col, a),
                )
            }
            Card::Caffeine => draw_caffeine_card(
                cr,
                rect,
                data.caffeine_active,
                motion.caffeine_blend(),
                hover(ControlId::Caffeine),
                press(ControlId::Caffeine),
                palette,
                material,
                font,
                1.0,
            ),
            Card::Notifications => {
                let error = error_for(ControlId::Notifications);
                let notifications = &data.system.notifications;
                let any = notifications.count > 0;
                draw_action_card(
                    cr,
                    rect,
                    "Notifications",
                    error.unwrap_or(&notifications.latest),
                    error.is_some(),
                    any,
                    any.then(|| notifications.count.min(99).to_string()),
                    accent,
                    hover(ControlId::Notifications),
                    press(ControlId::Notifications),
                    palette,
                    material,
                    font,
                    1.0,
                    draw_bell_icon,
                )
            }
            Card::Clipboard => {
                let error = error_for(ControlId::Clipboard);
                draw_action_card(
                    cr,
                    rect,
                    "Clipboard",
                    error.unwrap_or("Open history"),
                    error.is_some(),
                    false,
                    None,
                    accent,
                    hover(ControlId::Clipboard),
                    press(ControlId::Clipboard),
                    palette,
                    material,
                    font,
                    1.0,
                    draw_clipboard_icon,
                )
            }
            // Battery, power profile, CPU, RAM and storage.
            Card::Battery => {
                let error = data
                    .inline_error
                    .as_ref()
                    .filter(|(c, _)| matches!(c, ControlId::PowerProfile(_)))
                    .map(|(_, msg)| msg.as_str());
                draw_battery_strip(
                    cr,
                    rect,
                    &data.system.battery,
                    &data.system.power_profile,
                    error,
                    &data.system.resources,
                    data.battery_pct_w,
                    &data.charge,
                    motion,
                    palette,
                    material,
                    font,
                    1.0,
                )
            }
            Card::Tray => {
                tray::draw_strip(cr, rect, &data.tray, motion, palette, material, font, 1.0)
            }
        }
    }
}

/// The tray menu covers this little of the cards when it counts as closed, and all but this much
/// when it counts as open.
const MENU_GONE: f64 = 0.004;

/// The open menu at its tallest, from its own top left corner.
const WHOLE_MENU: Rect = Rect { x: 0.0, y: 0.0, w: EXPANDED_WIDTH, h: MAX_EXPANDED_HEIGHT };

/// Clip to the inside of the shell's hairline. Cairo places letters by a different rule under a
/// rounded clip, by up to a quarter of a pixel. Everything with letters is drawn under one, both
/// at rest and in motion, so that they do not shift when the island comes to rest.
fn clip_inside(cr: &Context, shell: Rect, radius: f64) {
    rounded_rect(
        cr,
        shell.x + 1.0,
        shell.y + 1.0,
        (shell.w - 2.0).max(1.0),
        (shell.h - 2.0).max(1.0),
        (radius - 1.0).max(0.0),
    );
    cr.clip();
}

/// Outlines, and cards that swing back from a press, reach this far past their rectangle.
const EDGE: f64 = 2.0;

/// Whether a card can show inside the current clip.
fn overlaps(r: Rect, (left, top, right, bottom): (f64, f64, f64, f64)) -> bool {
    r.x - EDGE < right && r.x + r.w + EDGE > left && r.y - EDGE < bottom && r.y + r.h + EDGE > top
}

/// A separate piece of the open menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Card {
    Send,
    Wifi,
    Bluetooth,
    Caffeine,
    Notifications,
    Clipboard,
    Battery,
    Tray,
}

impl Card {
    pub const ALL: [Self; 8] = [
        Self::Wifi,
        Self::Bluetooth,
        Self::Send,
        Self::Caffeine,
        Self::Notifications,
        Self::Clipboard,
        Self::Battery,
        Self::Tray,
    ];

    fn rect(self, data: &IslandData) -> Option<Rect> {
        let rects = bento_rects();
        Some(match self {
            Self::Send => rects.send,
            Self::Wifi => rects.wifi,
            Self::Bluetooth => rects.bluetooth,
            Self::Caffeine => rects.caffeine,
            Self::Notifications => rects.notifications,
            Self::Clipboard => rects.clipboard,
            Self::Battery => rects.battery,
            Self::Tray => return data.tray.strip_rect(),
        })
    }

    /// Everything about the card that can differ between two frames.
    fn fingerprint(self, frame: &Frame) -> u64 {
        let motion = frame.motion;
        let mut hash = DefaultHasher::new();
        let mut add = |value: f64| hash.write_u64(value.to_bits());
        add(f64::from(frame.data.changes.cards[self as usize]));
        let mut control = |id: ControlId| {
            add(motion.control_focus(id));
            add(motion.press_depth(id));
        };
        match self {
            Self::Send => {
                control(ControlId::LocalSend);
                control(ControlId::Accept);
                control(ControlId::Reject);
            }
            Self::Wifi => control(ControlId::Wifi),
            Self::Bluetooth => control(ControlId::Bluetooth),
            Self::Notifications => control(ControlId::Notifications),
            Self::Clipboard => control(ControlId::Clipboard),
            Self::Caffeine => {
                control(ControlId::Caffeine);
                add(motion.caffeine_blend());
            }
            Self::Battery => {
                (0..MAX_POWER_PROFILES).for_each(|i| control(ControlId::PowerProfile(i)));
                let (left, width, lift) = motion.power_profile_thumb_glide();
                for value in [
                    motion.power_profile_thumb_pos(),
                    motion.power_profile_thumb_alpha(),
                    left,
                    width,
                    lift,
                ] {
                    add(value);
                }
            }
            Self::Tray => (0..MAX_TRAY_ITEMS).for_each(|i| control(ControlId::TrayItem(i))),
        }
        hash.finish()
    }
}

/// Counts changes of the data behind each card, so that [`Cards`] knows which to draw again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Changes {
    cards: [u32; Card::ALL.len()],
    meter: u32,
}

impl Changes {
    pub fn mark(&mut self, card: Card) {
        self.cards[card as usize] = self.cards[card as usize].wrapping_add(1);
    }

    /// The charge meter flowed. The rest of its card is unchanged.
    pub fn mark_meter(&mut self) {
        self.meter = self.meter.wrapping_add(1);
    }
}

/// Everything that changes the look of every card.
#[derive(PartialEq)]
struct Look {
    /// Pixels per logical unit, and per unit of the surface the picture is painted on.
    density: f64,
    device: f64,
    /// Where the open menu rests between two pixels. Keeping it makes the picture line up with
    /// a menu drawn directly.
    phase: (f64, f64),
    palette: Palette,
    material: Material,
    font: String,
}

/// The cards of the open menu as a picture.
#[derive(Default)]
pub(super) struct Cards {
    picture: Option<(ImageSurface, Look)>,
    /// Fingerprint of each card as it was drawn.
    drawn: [Option<u64>; Card::ALL.len()],
    meter: u32,
    /// The page the tray menu shows and the one it showed before.
    menus: Vec<MenuPicture>,
}

/// A page of the tray menu as a picture of the same size as the cards.
struct MenuPicture {
    serial: u32,
    fingerprint: u64,
    surface: ImageSurface,
}

impl Cards {
    /// Paint the cards with the menu's top left corner at the origin of `cr`.
    fn paint(&mut self, cr: &Context, frame: &Frame, alpha: f64) -> Result<(), cairo::Error> {
        let clip = cr.clip_extents()?;
        self.prepare(cr.target().device_scale().0, frame)?;
        // Cards outside the repainted area may stay out of date until they are needed.
        for card in Card::ALL {
            if card.rect(frame.data).is_some_and(|rect| overlaps(rect, clip)) {
                self.refresh(card, frame)?;
            }
        }
        self.refresh_meter(frame)?;

        match &self.picture {
            Some((picture, look)) => look.show(cr, frame.scale, picture, alpha),
            None => Ok(()),
        }
    }

    /// Paint the tray menu, and while it opens or closes also the cards around it.
    fn paint_menu(
        &mut self,
        cr: &Context,
        frame: &Frame,
        front: tray::MenuFront,
        alpha: f64,
    ) -> Result<(), cairo::Error> {
        self.prepare(cr.target().device_scale().0, frame)?;
        let tray = &frame.data.tray;
        let Some(shown) = tray.shown_menu() else {
            return Ok(());
        };
        let turning = tray.page_front();
        // Keep the page that leaves, which needs no more changes, and draw the other one.
        let kept = turning.as_ref().map(|(below, above, _)| {
            if below.serial == shown.serial { above.serial } else { below.serial }
        });
        self.menus.retain(|menu| menu.serial == shown.serial || Some(menu.serial) == kept);
        if let Some((below, above, page)) = &turning {
            for entry in [below, above] {
                self.refresh_menu(entry, entry.serial == shown.serial, frame)?;
            }
            let (Some((_, look)), Some(below), Some(above)) =
                (&self.picture, self.menu(below.serial), self.menu(above.serial))
            else {
                return Ok(());
            };
            return look.pour(frame, page, below, above, |out| look.show(cr, frame.scale, out, alpha));
        }
        self.refresh_menu(shown, true, frame)?;
        let opening = front.covered < 1.0 - MENU_GONE;
        if opening {
            for card in Card::ALL {
                self.refresh(card, frame)?;
            }
            self.refresh_meter(frame)?;
        }
        let (Some((cards, look)), Some(menu)) = (&self.picture, self.menu(shown.serial)) else {
            return Ok(());
        };
        if opening {
            look.pour(frame, &front, cards, menu, |out| look.show(cr, frame.scale, out, alpha))
        } else {
            look.show(cr, frame.scale, menu, alpha)
        }
    }

    fn menu(&self, serial: u32) -> Option<&ImageSurface> {
        self.menus.iter().find(|menu| menu.serial == serial).map(|menu| &menu.surface)
    }

    /// Draw a page of the tray menu if there is no picture of it yet, or if it is the one that
    /// answers the pointer and something about it changed.
    fn refresh_menu(
        &mut self,
        entry: &tray::MenuStackEntry,
        live: bool,
        frame: &Frame,
    ) -> Result<(), cairo::Error> {
        let Some((cards, look)) = &self.picture else {
            return Ok(());
        };
        let fingerprint = if live { menu_fingerprint(entry, frame) } else { 0 };
        let found = self.menus.iter().position(|menu| menu.serial == entry.serial);
        if found.is_some_and(|i| !live || self.menus[i].fingerprint == fingerprint) {
            return Ok(());
        }
        let surface = match found {
            Some(i) => self.menus.swap_remove(i).surface,
            None => ImageSurface::create(Format::ARgb32, cards.width(), cards.height())?,
        };
        surface.set_device_scale(look.device, look.device);
        let cr = look.clean(&surface, (0.0, 0.0, EXPANDED_WIDTH, MAX_EXPANDED_HEIGHT))?;
        clip_inside(&cr, WHOLE_MENU, EXPANDED_RADIUS);
        tray::draw_menu(
            &cr,
            0.0,
            0.0,
            &frame.data.tray,
            entry,
            frame.motion,
            frame.palette,
            frame.material,
            frame.font,
            1.0,
        )?;
        drop(cr);
        self.menus.push(MenuPicture { serial: entry.serial, fingerprint, surface });
        Ok(())
    }

    /// Draw every card ahead of time while the closed island rests, so that the menu opens
    /// smoothly the first time as well.
    pub fn warm(&mut self, cr: &Context, frame: &Frame) -> Result<(), cairo::Error> {
        if self.prepare(cr.target().device_scale().0, frame)? {
            for card in Card::ALL {
                self.refresh(card, frame)?;
            }
        }
        Ok(())
    }

    /// Draw one card that is out of date.
    fn prepare_one(&mut self, cr: &Context, frame: &Frame) -> Result<(), cairo::Error> {
        self.prepare(cr.target().device_scale().0, frame)?;
        for card in Card::ALL {
            if self.refresh(card, frame)? {
                break;
            }
        }
        Ok(())
    }

    /// Start over when the look of the cards changed, and say so. `device` is the surface's scale.
    fn prepare(&mut self, device: f64, frame: &Frame) -> Result<bool, cairo::Error> {
        let device = if device.is_finite() && device > 0.0 { device } else { 1.0 };
        let density = frame.scale * device;
        let (x_offset, top) = frame.motion.resting_place();
        let left = frame.screen_center_x + x_offset - EXPANDED_WIDTH * 0.5;
        let phase = |v: f64| (v * density).rem_euclid(1.0);
        let look = Look {
            density,
            device,
            phase: (phase(left), phase(top)),
            palette: *frame.palette,
            material: frame.material,
            font: frame.font.to_owned(),
        };
        if self.picture.as_ref().is_some_and(|(_, current)| *current == look) {
            return Ok(false);
        }
        self.drawn = Default::default();
        self.menus.clear();
        let size = |logical: f64| (logical * density).ceil() as i32 + 1;
        let (w, h) = (size(EXPANDED_WIDTH), size(MAX_EXPANDED_HEIGHT));
        let picture = match self.picture.take() {
            Some((old, _)) if (old.width(), old.height()) == (w, h) => old,
            _ => ImageSurface::create(Format::ARgb32, w, h)?,
        };
        picture.set_device_scale(device, device);
        self.picture = Some((picture, look));
        Ok(true)
    }

    /// Draw a card again if it changed. Returns whether it did.
    fn refresh(&mut self, card: Card, frame: &Frame) -> Result<bool, cairo::Error> {
        let Some(rect) = card.rect(frame.data) else {
            return Ok(false);
        };
        let fingerprint = Some(card.fingerprint(frame));
        if self.drawn[card as usize] == fingerprint {
            return Ok(false);
        }
        // The tray starts right at the battery card's outline, with nothing near its own top.
        let above = if card == Card::Tray { -EDGE } else { EDGE };
        let area = (rect.x - EDGE, rect.y - above, rect.w + EDGE * 2.0, rect.h + above + EDGE);
        if let Some((picture, look)) = &self.picture {
            let cr = look.clean(picture, area)?;
            clip_inside(&cr, WHOLE_MENU, EXPANDED_RADIUS);
            frame.draw_card(&cr, card, rect)?;
        }
        self.drawn[card as usize] = fingerprint;
        if card == Card::Battery {
            self.meter = frame.data.changes.meter;
        }
        Ok(true)
    }

    fn refresh_meter(&mut self, frame: &Frame) -> Result<(), cairo::Error> {
        if self.meter == frame.data.changes.meter || self.drawn[Card::Battery as usize].is_none() {
            return Ok(());
        }
        let bar = charge_meter(
            bento_rects().battery,
            &frame.data.system.battery,
            frame.data.battery_pct_w,
            frame.palette,
            frame.font,
            1.0,
        );
        if let Some((picture, look)) = &self.picture {
            let cr = look.clean(picture, bar.bounds())?;
            repaint_meter(&cr, &bar, &frame.data.charge, frame.palette, frame.material)?;
        }
        self.meter = frame.data.changes.meter;
        Ok(())
    }
}

impl Look {
    /// Show a picture with the menu's top left corner at the origin of `cr`. `scale` is what `cr`
    /// has when the menu rests; anything less shows the picture smaller.
    fn show(
        &self,
        cr: &Context,
        scale: f64,
        picture: &ImageSurface,
        alpha: f64,
    ) -> Result<(), cairo::Error> {
        let matrix = cr.matrix();
        let shown = matrix.xx() / scale;
        let x = matrix.x0() - self.phase.0 / self.device * shown;
        let y = matrix.y0() - self.phase.1 / self.device * shown;
        cr.save()?;
        cr.identity_matrix();
        // Less than a third of a pixel at the far edge counts as full size, which stays sharp.
        if (1.0 - shown).abs() * MAX_EXPANDED_HEIGHT * self.density < 0.3 {
            let whole = |v: f64| (v * self.device).round() / self.device;
            cr.set_source_surface(picture, whole(x), whole(y))?;
            cr.source().set_filter(Filter::Nearest);
        } else {
            cr.translate(x, y);
            cr.scale(shown, shown);
            cr.set_source_surface(picture, 0.0, 0.0)?;
            cr.source().set_filter(Filter::Bilinear);
        }
        cr.paint_with_alpha(alpha)?;
        cr.restore()
    }

    /// Let the picture `above` flow over the one `below` from where the front starts.
    fn pour(
        &self,
        frame: &Frame,
        front: &tray::MenuFront,
        below: &ImageSurface,
        above: &ImageSurface,
        paint: impl FnOnce(&ImageSurface) -> Result<(), cairo::Error>,
    ) -> Result<(), cairo::Error> {
        let (x, y) = front.origin;
        let far = (EXPANDED_WIDTH - x).max(x).hypot((frame.motion.unscaled_size().1 - y).max(y - ROW1_Y));
        let flow = Pour {
            below,
            above,
            centre: (x + self.phase.0 / self.density, y + self.phase.1 / self.density),
            radius: (far + 14.0) * front.covered,
            // The header lies above the menu and does not take part.
            top: ROW1_Y - 3.0 + self.phase.1 / self.density,
            density: self.density,
        };
        let look = Bead {
            tint: frame.palette.accent_action,
            tint_alpha: 0.0,
            zoom: 1.0,
            gloss: if frame.material.high_contrast { 0.0 } else { 0.26 },
            bevel: 16.0,
            lift: (std::f64::consts::PI * front.covered).sin().max(0.0).sqrt() * 0.9,
            opacity: 1.0,
        };
        lens::pour(&flow, look, paint)
    }

    /// Clear part of a picture. The returned context draws there and nowhere else, with the
    /// menu's top left corner as its origin.
    fn clean(
        &self,
        picture: &ImageSurface,
        (x, y, w, h): (f64, f64, f64, f64),
    ) -> Result<Context, cairo::Error> {
        let cr = Context::new(picture)?;
        let (left, top) = (self.phase.0 / self.device, self.phase.1 / self.device);
        let scale = self.density / self.device;
        let low = |phase: f64, v: f64| (phase + v * self.density).floor() / self.device;
        let high = |phase: f64, v: f64| (phase + v * self.density).ceil() / self.device;
        let (x0, y0) = (low(self.phase.0, x), low(self.phase.1, y));
        cr.rectangle(x0, y0, high(self.phase.0, x + w) - x0, high(self.phase.1, y + h) - y0);
        cr.clip();
        cr.set_operator(Operator::Clear);
        cr.paint()?;
        cr.set_operator(Operator::Over);
        configure_crisp_context(&cr);
        cr.translate(left, top);
        cr.scale(scale, scale);
        Ok(cr)
    }
}

/// Everything about the shown page of the tray menu that can differ between two frames.
fn menu_fingerprint(entry: &tray::MenuStackEntry, frame: &Frame) -> u64 {
    let (motion, panel) = (frame.motion, &frame.data.tray);
    let mut hash = DefaultHasher::new();
    hash.write_u64(panel.expanded_height(false).to_bits());
    hash.write(panel.error.as_deref().unwrap_or_default().as_bytes());
    let nav = [ControlId::TrayMenuBack, ControlId::TrayMenuPrev, ControlId::TrayMenuNext];
    for id in entry.visible_rows().map(ControlId::TrayMenuItem).chain(nav) {
        hash.write_u64(motion.control_focus(id).to_bits());
        hash.write_u64(motion.press_depth(id).to_bits());
    }
    hash.finish()
}
