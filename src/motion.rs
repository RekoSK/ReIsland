//! ReIsland spring choreography (Continuous navigation + Bento container morph),
//! workspace-switch clock replacement, multi-island peer sync with JAMeWi and JANODI,
//! and ReLib frosted-glass shell rendering.

use std::f64::consts::{FRAC_PI_2, PI};

use gtk::cairo::{self, Context, FillRule, LineJoin, RectangleInt, Region};
use reko_lib::appearance::{lerp_rgb, Palette, Rgb};
use reko_lib::island_peer::{
    compute_multi_placement, slide_tuning, IslandRole, IslandSlotState, PeerSlot, PlacementConfig,
};
use reko_lib::lens::{Edges, Lift, Shape, SpringTuning, GATHER, SPREAD};
use reko_lib::wayland_blur::clamped_rounded_rect_region;

pub use reko_lib::appearance::Material;
pub use reko_lib::island_peer::{
    CIRCLE_SIZE, ISLAND_GAP, SURFACE_TOP, UNDER_MINIMIZED_TOP,
};
pub use reko_lib::motion::{lerp, smoothstep, Spring};

pub const PILL_HEIGHT: f64 = CIRCLE_SIZE;
pub const PILL_RADIUS: f64 = PILL_HEIGHT * 0.5;

pub const EXPANDED_WIDTH: f64 = 372.0;
pub const EXPANDED_HEIGHT: f64 = 442.0;
pub const MAX_EXPANDED_HEIGHT: f64 = 622.0;
pub const EXPANDED_RADIUS: f64 = 24.0;

pub const MAX_POWER_PROFILES: usize = 3;
pub const MAX_TRAY_ITEMS: usize = 24;
pub const TRAY_MENU_SLOTS: usize = 5;

pub const WS_DOT_STEP: f64 = 17.5;
pub const WS_DOT_PAD_X: f64 = 13.5;

pub fn workspace_capsule_width(dot_count: usize) -> f64 {
    let n = dot_count.max(1);
    let span = WS_DOT_PAD_X * 2.0 + (n.saturating_sub(1) as f64) * WS_DOT_STEP;
    span.max(38.0)
}

pub fn workspace_dot_local_x(dot_count: usize, index: usize) -> f64 {
    if dot_count <= 1 {
        workspace_capsule_width(1) * 0.5
    } else {
        WS_DOT_PAD_X + (index as f64) * WS_DOT_STEP
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkspaceDotPose {
    pub id: i32,
    pub local_x: f64,
    pub presence: f64,
    pub visible_index: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
struct WorkspaceDotAnim {
    id: i32,
    slot_x: Spring,
    presence: Spring,
    exiting: bool,
    visible_index: Option<usize>,
}

/// Initial beat at `50 × 50` circle before expanding horizontally into the compact pill.
pub const PILL_EXPAND_DELAY: f64 = 0.130;
/// Duration the workspace number replaces the clock after a workspace switch.
pub const WS_FLASH_HOLD_SECS: f64 = 0.95;
/// Brief directional pulse duration when switching workspaces rapidly while already flashing.
const WS_PULSE_DUR: f64 = 0.145;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlId {
    Workspace(usize),
    Power,
    Pin,
    Wifi,
    Bluetooth,
    Caffeine,
    Notifications,
    Clipboard,
    PowerProfile(usize),
    LocalSend,
    Accept,
    Reject,
    Recipient(usize),
    DevicesBack,
    DevicesNext,
    DevicesPrev,
    TrayItem(usize),
    TrayMenuItem(usize),
    TrayMenuBack,
    TrayMenuPrev,
    TrayMenuNext,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HandoffState {
    #[default]
    Visible,
    /// User clicked a ReCircles tile; fading Bento contents out while holding the glass shell steady.
    PendingHandoff,
    /// ReCircles has taken over the glass surface; ReIsland stays invisible and click-through.
    Hidden,
    /// ReCircles is morphing back into ReIsland's resting compact pill; peers make room in sync.
    Returning,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShellPose {
    pub x_offset: f64,
    pub width: f64,
    pub height: f64,
    pub radius: f64,
    pub top_y: f64,
    pub open: f64,
}

/// Distance and strength of each step of the shell's drop shadow.
pub const SHADOW_STEPS: [(f64, f64); 3] = [(1.4, 0.85), (4.0, 0.50), (6.6, 0.18)];

/// Colour, opacity and width of the shell's hairline.
pub fn shell_rim(
    palette: &Palette,
    material: Material,
    hover_blend: f64,
    flash_blend: f64,
    status_rim: Option<(Rgb, f64)>,
) -> (Rgb, f64, f64) {
    let hover_rim = lerp_rgb(palette.rim_stroke(), palette.text_primary, 0.18 * hover_blend);
    let ws_rim = lerp_rgb(hover_rim, palette.accent_action, 0.28 * flash_blend);
    let (rim, status_amt) = match status_rim {
        Some((col, amt)) => {
            let a = amt.clamp(0.0, 1.0);
            (lerp_rgb(ws_rim, col, a), a)
        }
        None => (ws_rim, 0.0),
    };
    if material.high_contrast {
        (rim, 1.0, 1.8)
    } else {
        let alpha = 0.45 + 0.15 * hover_blend + 0.12 * flash_blend + 0.14 * status_amt;
        (rim, alpha.min(1.0), 1.0)
    }
}

/// Size of a control under the pointer. `full` is its scale when held down, and the release
/// swings a little past its resting size.
pub fn press_scale(full: f64, press: f64) -> f64 {
    1.0 - (1.0 - full) * 1.35 * press
}

impl ShellPose {
    /// Draws the ReLib frosted-glass shell, stepped EvenOdd exterior drop shadow, and rim highlight,
    /// Render the dynamic glass container (shadow + fill + hairline rim),
    /// matching JAMeWi's exact shell visual language.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_shell(
        &self,
        cr: &Context,
        screen_center_x: f64,
        palette: &Palette,
        material: Material,
        hover_blend: f64,
        flash_blend: f64,
        status_rim: Option<(Rgb, f64)>,
    ) -> Result<(), cairo::Error> {
        if self.open <= 0.002 {
            return Ok(());
        }
        let shell_alpha = smoothstep(0.0, 0.28, self.open);
        let center_x = screen_center_x + self.x_offset;
        let x = center_x - self.width * 0.5;
        let y = self.top_y;
        let w = self.width;
        let h = self.height;
        let r = self.radius.min(w * 0.5).min(h * 0.5);

        let (rim, rim_alpha, rim_line_w) =
            shell_rim(palette, material, hover_blend, flash_blend, status_rim);
        let fill_rgb = palette.ring_fill();
        let fill_alpha = material.panel_opacity() * shell_alpha;

        let mat = cr.matrix();
        let can_cache = self.open >= 0.998
            && mat.xy().abs() < 1e-6
            && mat.yx().abs() < 1e-6
            && mat.xx() > 0.05
            && mat.yy() > 0.05;
        if can_cache {
            #[derive(Clone, Copy, PartialEq, Eq)]
            struct ShellCacheKey {
                x_sub: u64,
                y_sub: u64,
                w: u64,
                h: u64,
                r: u64,
                fill_rgb: (u64, u64, u64),
                fill_alpha: u64,
                rim_rgb: (u64, u64, u64),
                rim_alpha: u64,
                rim_w: u64,
                shadow_rgb: (u64, u64, u64),
                shell_alpha: u64,
                eff_sx: u64,
                eff_sy: u64,
            }
            thread_local! {
                static SHELL_CACHE: std::cell::RefCell<Vec<(ShellCacheKey, gtk::cairo::ImageSurface)>> =
                    const { std::cell::RefCell::new(Vec::new()) };
            }
            const PAD: f64 = 16.0;
            let (dsx, dsy) = cr.target().device_scale();
            let eff_sx = mat.xx() * if dsx.is_finite() && dsx > 0.05 { dsx } else { 1.0 };
            let eff_sy = mat.yy() * if dsy.is_finite() && dsy > 0.05 { dsy } else { 1.0 };
            // Whole pixels at every scale, so the copy lands exactly where the shell was asked for.
            let (pad_x, pad_y) = ((PAD * eff_sx).ceil() / eff_sx, (PAD * eff_sy).ceil() / eff_sy);
            let x_floor = (x * eff_sx).floor() / eff_sx;
            let y_floor = (y * eff_sy).floor() / eff_sy;
            let x_sub = x - x_floor;
            let y_sub = y - y_floor;
            let key = ShellCacheKey {
                x_sub: x_sub.to_bits(),
                y_sub: y_sub.to_bits(),
                w: w.to_bits(),
                h: h.to_bits(),
                r: r.to_bits(),
                fill_rgb: (fill_rgb.0.to_bits(), fill_rgb.1.to_bits(), fill_rgb.2.to_bits()),
                fill_alpha: fill_alpha.to_bits(),
                rim_rgb: (rim.0.to_bits(), rim.1.to_bits(), rim.2.to_bits()),
                rim_alpha: rim_alpha.to_bits(),
                rim_w: rim_line_w.to_bits(),
                shadow_rgb: (
                    palette.shadow.0.to_bits(),
                    palette.shadow.1.to_bits(),
                    palette.shadow.2.to_bits(),
                ),
                shell_alpha: shell_alpha.to_bits(),
                eff_sx: eff_sx.to_bits(),
                eff_sy: eff_sy.to_bits(),
            };
            let surf = SHELL_CACHE.with(|cache| -> Result<gtk::cairo::ImageSurface, cairo::Error> {
                let mut vec = cache.borrow_mut();
                if let Some(pos) = vec.iter().position(|(k, _)| *k == key) {
                    if pos > 0 {
                        let item = vec.remove(pos);
                        vec.insert(0, item);
                    }
                    return Ok(vec[0].1.clone());
                }
                let dev_w = ((w + pad_x * 2.0).ceil() * eff_sx).ceil().max(1.0) as i32;
                let dev_h = ((h + pad_y * 2.0 + 4.0).ceil() * eff_sy).ceil().max(1.0) as i32;
                let surf = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, dev_w, dev_h)?;
                surf.set_device_scale(eff_sx, eff_sy);
                {
                    let ctx = Context::new(&surf)?;
                    Self::draw_shell_uncached(
                        &ctx,
                        pad_x + x_sub,
                        pad_y + y_sub,
                        w,
                        h,
                        r,
                        palette.shadow,
                        shell_alpha,
                        fill_rgb,
                        fill_alpha,
                        rim,
                        rim_alpha,
                        rim_line_w,
                    )?;
                }
                if vec.len() >= 4 {
                    vec.pop();
                }
                vec.insert(0, (key, surf.clone()));
                Ok(surf)
            })?;
            cr.save()?;
            cr.set_source_surface(&surf, x_floor - pad_x, y_floor - pad_y)?;
            cr.source().set_filter(gtk::cairo::Filter::Nearest);
            cr.paint()?;
            return cr.restore();
        }

        Self::draw_shell_uncached(
            cr,
            x,
            y,
            w,
            h,
            r,
            palette.shadow,
            shell_alpha,
            fill_rgb,
            fill_alpha,
            rim,
            rim_alpha,
            rim_line_w,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shell_uncached(
        cr: &Context,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        r: f64,
        shadow: Rgb,
        shell_alpha: f64,
        fill_rgb: Rgb,
        fill_alpha: f64,
        rim: Rgb,
        rim_alpha: f64,
        rim_line_w: f64,
    ) -> Result<(), cairo::Error> {
        // Stepped soft shadow strictly outside the glass outline (EvenOdd clip prevents
        // shadow tint from darkening the translucent glass interior).
        cr.save()?;
        let pad_outer = 14.0;
        cr.set_fill_rule(FillRule::EvenOdd);
        cr.rectangle(
            x - pad_outer,
            y - pad_outer,
            w + pad_outer * 2.0,
            h + pad_outer * 2.0 + 4.0,
        );
        rounded_rect(cr, x, y, w, h, r);
        cr.clip();
        cr.set_fill_rule(FillRule::Winding);
        cr.set_line_join(LineJoin::Round);
        cr.set_line_width(2.8);
        for (expand, weight) in SHADOW_STEPS {
            cr.new_path();
            rounded_rect(
                cr,
                x - expand,
                y - expand + 1.0,
                w + 2.0 * expand,
                h + 2.0 * expand,
                r + expand,
            );
            color(cr, shadow, 0.13 * weight * shell_alpha);
            cr.stroke()?;
        }
        cr.restore()?;

        // Frosted / translucent glass fill (exact ReLib ring_fill + panel_opacity).
        cr.new_path();
        rounded_rect(cr, x, y, w, h, r);
        color(cr, fill_rgb, fill_alpha);
        cr.fill()?;

        // Crisp rim stroke (subtly brightened on hover, warmed on workspace switch or status pill).
        cr.new_path();
        rounded_rect(
            cr,
            x + 0.5,
            y + 0.5,
            (w - 1.0).max(1.0),
            (h - 1.0).max(1.0),
            (r - 0.5).max(0.0),
        );
        color(cr, rim, rim_alpha * shell_alpha);
        cr.set_line_width(rim_line_w);
        cr.stroke()
    }

    #[allow(dead_code)]
    pub fn surface_region(&self, surface_width: i32, ui_scale: f64) -> Region {
        self.build_region(surface_width, ui_scale, false)
    }

    /// Surface-space pointer input region. When `bridge_top` is `true` (Expanded and not sitting
    /// beneath a minimized peer), bridges `y = 0..top_y` across the shell width so hovering near
    /// the top edge never drops focus.
    pub fn input_region(&self, surface_width: i32, ui_scale: f64, bridge_top: bool) -> Region {
        self.build_region(surface_width, ui_scale, bridge_top)
    }

    fn build_region(&self, surface_width: i32, ui_scale: f64, bridge_top: bool) -> Region {
        if self.open <= 0.02 || ui_scale <= 0.0 || surface_width <= 0 {
            return Region::create();
        }
        let cx = f64::from(surface_width) * 0.5 + self.x_offset * ui_scale;
        let w = self.width * ui_scale;
        let h = self.height * ui_scale;
        let r = (self.radius * ui_scale).min(w * 0.5).min(h * 0.5);
        let top = self.top_y * ui_scale;
        let cy = top + h * 0.5;
        let region = clamped_rounded_rect_region(cx, cy, w, h, r, surface_width);

        if bridge_top {
            let first_pixel = |edge: f64| (edge - 0.5).ceil() as i32;
            let y0 = first_pixel(top).max(0);
            if y0 > 0 {
                let left = first_pixel(cx - w * 0.5).max(0);
                let right = first_pixel(cx + w * 0.5).min(surface_width);
                if right > left {
                    let _ = region.union_rectangle(&RectangleInt::new(left, 0, right - left, y0));
                }
            }
        }
        region
    }
}

pub struct Motion {
    // Multi-island peer sync (JAMeWi / JANODI)
    x_offset: Spring,
    top_y: Spring,
    /// Spring of `x_offset`, at the pace of the island that changed.
    slide: SpringTuning,
    shown_at_us: u64,
    peers: Vec<PeerSlot>,
    max_half_span: f64,
    under_minimized_peer: bool,

    // Shell morph state
    open: Spring,
    width: Spring,
    height: Spring,
    expand: Spring,
    lift: Lift,
    clock_pill_width: f64,
    ws_pill_width: f64,
    expanded_height: f64,
    pill_hold: f64,
    initial_pill_expand: bool,
    expanded: bool,

    // Workspace circles capsule + ID-keyed directional enter/exit + active dot glide
    ws_capsule_width: Spring,
    ws_dots: Vec<WorkspaceDotAnim>,
    active_ws_id: i32,
    /// The drop marking the active workspace, from its left to its right side.
    dot: Edges,
    dot_lift: Lift,
    ws_flash: Spring,
    ws_flash_hold: f64,
    ws_flash_dir: f64,
    ws_flash_number: i32,
    ws_pulse: f64,

    // Caffeinator state blend (no ambient loop — stops ticking completely once settled)
    caffeine_blend: Spring,

    // Power profile segmented thumb glide + presence blend
    power_profile_thumb: Spring,
    power_profile_thumb_active: Spring,
    /// Sides of the gliding thumb in segments.
    thumb: Edges,
    thumb_lift: Lift,

    // ReCircles morph handoff (hide ReIsland seamlessly while ReCircles owns the glass shell)
    handoff_state: HandoffState,
    handoff_content: Spring,

    // Interactive focus springs
    hover_focus: Spring,
    power_focus: Spring,
    pin_focus: Spring,
    wifi_focus: Spring,
    bluetooth_focus: Spring,
    caffeine_focus: Spring,
    notifications_focus: Spring,
    clipboard_focus: Spring,
    power_profile_focus: [Spring; MAX_POWER_PROFILES],
    localsend_focus: Spring,
    accept_focus: Spring,
    reject_focus: Spring,
    recipient_focus: [Spring; 4],
    devices_back_focus: Spring,
    devices_prev_focus: Spring,
    devices_next_focus: Spring,
    tray_focus: [Spring; MAX_TRAY_ITEMS],
    tray_menu_focus: [Spring; TRAY_MENU_SLOTS],
    tray_menu_back_focus: Spring,
    tray_menu_prev_focus: Spring,
    tray_menu_next_focus: Spring,
    hovered_control: Option<ControlId>,
    pressed_control: Option<ControlId>,
    /// Depth of the last press, `1.0` when held. It outlives the press to spring back.
    press: Spring,
    press_control: Option<ControlId>,
}

/// Radius of the drop marking the active workspace.
const WS_DROP_RADIUS: f64 = 5.45;

fn dot_edges(x: f64) -> Edges {
    Edges::at(x - WS_DROP_RADIUS, x + WS_DROP_RADIUS)
}

/// Where the first bead of the island waits behind the edge of the screen.
const DROP_FROM_Y: f64 = -58.0;

/// Lift of the glass when ReCircles hands it back.
const HANDOFF_LIFT: f64 = 0.5;

impl Motion {
    pub fn new(
        clock_pill_width: f64,
        ws_pill_width: f64,
        visible_ws_ids: &[i32],
        active_ws: i32,
        shown_at_us: u64,
        animate: bool,
    ) -> Self {
        let clock_w = clock_pill_width.clamp(CIRCLE_SIZE, EXPANDED_WIDTH);
        let ws_w = ws_pill_width.clamp(CIRCLE_SIZE, EXPANDED_WIDTH);
        let (open, width, pill_hold, initial_pill_expand) = if animate {
            (
                Spring {
                    value: 0.0,
                    velocity: 0.0,
                    goal: 1.0,
                },
                Spring::at(CIRCLE_SIZE),
                PILL_EXPAND_DELAY,
                true,
            )
        } else {
            (Spring::at(1.0), Spring::at(clock_w), 0.0, false)
        };
        let init_ids: Vec<i32> = if visible_ws_ids.is_empty() {
            vec![active_ws.max(1)]
        } else {
            visible_ws_ids.to_vec()
        };
        let count = init_ids.len();
        let active_idx = init_ids
            .iter()
            .position(|&id| id == active_ws)
            .unwrap_or(0);
        let ws_dots = init_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| WorkspaceDotAnim {
                id,
                slot_x: Spring::at(workspace_dot_local_x(count, i)),
                presence: Spring::at(1.0),
                exiting: false,
                visible_index: Some(i),
            })
            .collect();
        let active_x = workspace_dot_local_x(count, active_idx);
        Self {
            x_offset: Spring::at(0.0),
            top_y: if animate {
                Spring {
                    value: DROP_FROM_Y,
                    velocity: 0.0,
                    goal: SURFACE_TOP,
                }
            } else {
                Spring::at(SURFACE_TOP)
            },
            slide: SPREAD,
            shown_at_us,
            peers: Vec::new(),
            max_half_span: 580.0,
            under_minimized_peer: false,
            open,
            width,
            height: Spring::at(PILL_HEIGHT),
            expand: Spring::at(0.0),
            lift: Lift::default(),
            clock_pill_width: clock_w,
            ws_pill_width: ws_w,
            expanded_height: EXPANDED_HEIGHT,
            pill_hold,
            initial_pill_expand,
            expanded: false,
            ws_capsule_width: Spring::at(workspace_capsule_width(count)),
            ws_dots,
            active_ws_id: active_ws,
            dot: dot_edges(active_x),
            dot_lift: Lift::default(),
            ws_flash: Spring::at(0.0),
            ws_flash_hold: 0.0,
            ws_flash_dir: 1.0,
            ws_flash_number: active_ws,
            ws_pulse: 1.0,
            caffeine_blend: Spring::at(0.0),
            power_profile_thumb: Spring::at(0.0),
            power_profile_thumb_active: Spring::at(0.0),
            thumb: Edges::at(0.0, 1.0),
            thumb_lift: Lift::default(),
            handoff_state: HandoffState::Visible,
            handoff_content: Spring::at(1.0),
            hover_focus: Spring::at(0.0),
            power_focus: Spring::at(0.0),
            pin_focus: Spring::at(0.0),
            wifi_focus: Spring::at(0.0),
            bluetooth_focus: Spring::at(0.0),
            caffeine_focus: Spring::at(0.0),
            notifications_focus: Spring::at(0.0),
            clipboard_focus: Spring::at(0.0),
            power_profile_focus: [Spring::at(0.0); MAX_POWER_PROFILES],
            localsend_focus: Spring::at(0.0),
            accept_focus: Spring::at(0.0),
            reject_focus: Spring::at(0.0),
            recipient_focus: [Spring::at(0.0); 4],
            devices_back_focus: Spring::at(0.0),
            devices_prev_focus: Spring::at(0.0),
            devices_next_focus: Spring::at(0.0),
            tray_focus: [Spring::at(0.0); MAX_TRAY_ITEMS],
            tray_menu_focus: [Spring::at(0.0); TRAY_MENU_SLOTS],
            tray_menu_back_focus: Spring::at(0.0),
            tray_menu_prev_focus: Spring::at(0.0),
            tray_menu_next_focus: Spring::at(0.0),
            hovered_control: None,
            pressed_control: None,
            press: Spring::at(0.0),
            press_control: None,
        }
    }

    fn active_compact_width(&self) -> f64 {
        if self.ws_flash_hold > 0.0 || self.ws_flash.goal > 0.5 {
            self.ws_pill_width
        } else {
            self.clock_pill_width
        }
    }

    /// Advertised slot state broadcast over `dev.rekosk.Reisland` to JAMeWi and JANODI.
    pub fn slot_state(&self) -> IslandSlotState {
        match self.handoff_state {
            HandoffState::Hidden => IslandSlotState::HIDDEN,
            HandoffState::Returning => IslandSlotState {
                visible: true,
                shown_at_us: self.shown_at_us,
                target_width: self.clock_pill_width.max(CIRCLE_SIZE),
                minimized: false,
            },
            HandoffState::Visible | HandoffState::PendingHandoff => {
                let target_width = if self.expanded {
                    EXPANDED_WIDTH
                } else {
                    self.active_compact_width().max(CIRCLE_SIZE)
                };
                IslandSlotState {
                    visible: true,
                    shown_at_us: self.shown_at_us,
                    target_width,
                    minimized: false,
                }
            }
        }
    }

    #[cfg(test)]
    pub fn handoff_state(&self) -> HandoffState {
        self.handoff_state
    }

    pub fn is_hidden_for_recircles(&self) -> bool {
        matches!(
            self.handoff_state,
            HandoffState::Hidden | HandoffState::Returning
        )
    }

    pub fn is_handoff_pending(&self) -> bool {
        self.handoff_state == HandoffState::PendingHandoff
    }

    pub fn handoff_content_alpha(&self) -> f64 {
        self.handoff_content.value.clamp(0.0, 1.0)
    }

    /// Compute the resting compact clock pill pose without mutating live motion state.
    pub fn resting_compact_pill_pose(&self) -> ShellPose {
        let width = self.clock_pill_width.max(CIRCLE_SIZE);
        let compact_slot = IslandSlotState {
            visible: true,
            shown_at_us: self.shown_at_us,
            target_width: width,
            minimized: false,
        };
        let cfg = PlacementConfig::for_role(IslandRole::Reisland, self.max_half_span);
        let placement =
            compute_multi_placement(IslandRole::Reisland, compact_slot, &self.peers, cfg);
        ShellPose {
            x_offset: placement.x_offset,
            width,
            height: PILL_HEIGHT,
            radius: PILL_RADIUS,
            top_y: placement.top_y,
            open: 1.0,
        }
    }

    /// Phase 1 of the ReIsland -> ReCircles container morph: lock the glass shell at its
    /// current expanded size and swiftly fade internal Bento cards/header out while ReCircles maps.
    pub fn begin_recircles_handoff(&mut self, animate: bool) -> bool {
        self.handoff_state = HandoffState::PendingHandoff;
        self.pill_hold = 0.0;
        self.initial_pill_expand = false;
        self.ws_flash_hold = 0.0;
        self.pressed_control = None;
        if animate {
            self.handoff_content.retarget(0.0, true)
        } else {
            // Reduced motion: hold current frame crisp until ReCircles maps and hides us.
            self.handoff_content.snap(1.0);
            false
        }
    }

    /// ReCircles has mapped its overlay at our exact shell rect: vanish immediately and reset
    /// internal shell dimensions to the resting compact pill so reveal is seamless.
    pub fn hide_for_recircles(&mut self) {
        self.handoff_state = HandoffState::Hidden;
        self.expanded = false;
        self.pill_hold = 0.0;
        self.initial_pill_expand = false;
        self.ws_flash_hold = 0.0;
        self.ws_flash.snap(0.0);
        self.open.snap(0.0);
        self.expand.snap(0.0);
        self.width.snap(self.clock_pill_width);
        self.height.snap(PILL_HEIGHT);
        self.handoff_content.snap(0.0);
        self.lift.snap_to_rest();
        self.hovered_control = None;
        self.pressed_control = None;
        self.press.snap(0.0);
        self.hover_focus.snap(0.0);
        self.power_focus.snap(0.0);
        self.pin_focus.snap(0.0);
        self.wifi_focus.snap(0.0);
        self.bluetooth_focus.snap(0.0);
        self.caffeine_focus.snap(0.0);
        self.notifications_focus.snap(0.0);
        self.clipboard_focus.snap(0.0);
        for s in &mut self.power_profile_focus {
            s.snap(0.0);
        }
        self.localsend_focus.snap(0.0);
        self.accept_focus.snap(0.0);
        self.reject_focus.snap(0.0);
        for s in &mut self.recipient_focus {
            s.snap(0.0);
        }
        self.devices_back_focus.snap(0.0);
        self.devices_prev_focus.snap(0.0);
        self.devices_next_focus.snap(0.0);
        for s in &mut self.tray_focus {
            s.snap(0.0);
        }
        for s in &mut self.tray_menu_focus {
            s.snap(0.0);
        }
        self.tray_menu_back_focus.snap(0.0);
        self.tray_menu_prev_focus.snap(0.0);
        self.tray_menu_next_focus.snap(0.0);
    }

    /// ReCircles is beginning its reverse close morph back to ReIsland's compact pill:
    /// advertise our returning pill slot so peer islands glide aside in sync, and return
    /// the exact target pill pose for ReCircles to land on.
    pub fn prepare_return_from_recircles(&mut self) -> ShellPose {
        self.handoff_state = HandoffState::Returning;
        let pill = self.resting_compact_pill_pose();
        let cfg = PlacementConfig::for_role(IslandRole::Reisland, self.max_half_span);
        let placement =
            compute_multi_placement(IslandRole::Reisland, self.slot_state(), &self.peers, cfg);
        self.under_minimized_peer = placement.under_minimized_peer;
        self.x_offset.snap(placement.x_offset);
        self.top_y.snap(placement.top_y);
        self.open.snap(0.0);
        pill
    }

    /// ReCircles' close morph has arrived at our compact pill rect: take over the glass shell
    /// immediately at `open = 1.0` and softly materialize the pill's clock face.
    pub fn reveal_from_recircles(&mut self, animate: bool) -> bool {
        self.handoff_state = HandoffState::Visible;
        self.expanded = false;
        self.pill_hold = 0.0;
        self.initial_pill_expand = false;
        self.ws_flash_hold = 0.0;
        self.ws_flash.snap(0.0);
        self.expand.snap(0.0);
        self.width.snap(self.clock_pill_width);
        self.height.snap(PILL_HEIGHT);
        self.open.snap(1.0);
        let mut moving = self.recompute_peer_placement(false, animate);
        if animate {
            // Take the glass over as lifted as ReCircles leaves it, then let it settle.
            self.lift.set(HANDOFF_LIFT);
            self.handoff_content = Spring {
                value: 0.0,
                velocity: 0.0,
                goal: 1.0,
            };
            moving = true;
        } else {
            self.handoff_content.snap(1.0);
        }
        moving
    }

    /// Failsafe recovery when ReCircles exits without a reverse morph (e.g. floated into an
    /// independent window and later closed, replaced by a new launcher, or failed to launch).
    pub fn restore_after_recircles_abort(&mut self, animate: bool) -> bool {
        let was_hidden = self.is_hidden_for_recircles();
        self.handoff_state = HandoffState::Visible;
        if was_hidden {
            self.expanded = false;
            self.expand.snap(0.0);
            self.ws_flash_hold = 0.0;
            self.ws_flash.snap(0.0);
            self.height.snap(PILL_HEIGHT);
            self.handoff_content.snap(1.0);
            if animate {
                self.open = Spring {
                    value: 0.0,
                    velocity: 0.0,
                    goal: 1.0,
                };
                self.width = Spring::at(CIRCLE_SIZE);
                self.pill_hold = PILL_EXPAND_DELAY;
                self.initial_pill_expand = true;
                let _ = self.recompute_peer_placement(true, true);
                self.top_y.value = DROP_FROM_Y;
                self.top_y.velocity = 0.0;
                true
            } else {
                self.open.snap(1.0);
                self.width.snap(self.clock_pill_width);
                self.pill_hold = 0.0;
                self.initial_pill_expand = false;
                let _ = self.recompute_peer_placement(false, false);
                false
            }
        } else {
            let mut moving = self.handoff_content.retarget(1.0, animate);
            moving |= self.set_expanded(false, animate);
            moving
        }
    }

    pub fn set_max_half_span(&mut self, max_half_span: f64, animate: bool) -> bool {
        let clamped = max_half_span.max(EXPANDED_WIDTH * 0.5);
        if (self.max_half_span - clamped).abs() < 0.5 {
            return false;
        }
        self.max_half_span = clamped;
        self.recompute_peer_placement(false, animate)
    }

    pub fn set_peers(&mut self, peers: &[PeerSlot], animate: bool) -> bool {
        let sanitized: Vec<PeerSlot> = peers
            .iter()
            .map(|p| PeerSlot {
                role: p.role,
                state: p.state.sanitized(),
            })
            .collect();
        let unchanged = self.peers.len() == sanitized.len()
            && self
                .peers
                .iter()
                .zip(&sanitized)
                .all(|(a, b)| a.role == b.role && a.state.approx_eq(b.state));
        if unchanged {
            return false;
        }
        self.slide = slide_tuning(&self.peers, &sanitized);
        self.peers = sanitized;
        self.recompute_peer_placement(false, animate)
    }

    fn recompute_peer_placement(&mut self, snap_spawn: bool, animate: bool) -> bool {
        let cfg = PlacementConfig::for_role(IslandRole::Reisland, self.max_half_span);
        let placement =
            compute_multi_placement(IslandRole::Reisland, self.slot_state(), &self.peers, cfg);
        self.under_minimized_peer = placement.under_minimized_peer;

        let y_moving = self.top_y.retarget(placement.top_y, animate);
        let x_moving = if !animate {
            self.x_offset.snap(placement.x_offset);
            false
        } else if snap_spawn && placement.side_by_side {
            self.x_offset = Spring {
                value: placement.spawn_x_offset,
                velocity: 0.0,
                goal: placement.x_offset,
            };
            true
        } else {
            self.x_offset.retarget(placement.x_offset, true)
        };
        x_moving || y_moving
    }

    pub fn is_expanded(&self) -> bool {
        self.expanded
    }

    pub fn is_under_minimized_peer(&self) -> bool {
        self.under_minimized_peer
    }

    pub fn expand_blend(&self) -> f64 {
        smoothstep(0.0, 1.0, self.expand.value.clamp(0.0, 1.0))
    }

    /// The cards come into focus where they will rest while the glass is still opening.
    pub fn expanded_body_alpha(&self) -> f64 {
        smoothstep(0.30, 0.92, self.expand_blend())
    }

    pub fn expanded_body_scale(&self) -> f64 {
        lerp(0.93, 1.0, self.expand_blend())
    }

    /// Where the open menu rests: its horizontal offset and top edge.
    pub fn resting_place(&self) -> (f64, f64) {
        (self.x_offset.goal, self.top_y.goal)
    }

    /// How far the glass has lifted, `0.0` at rest.
    pub fn lift(&self) -> f64 {
        self.lift.get()
    }

    /// Outline of the moving glass. Speed swells the side that leads and thins the pill.
    pub fn lens_shape(&self, screen_center_x: f64) -> Shape {
        let pose = self.pose();
        let (vw, vh) = (self.width.velocity, self.height.velocity);
        let vx = self.x_offset.velocity.abs();
        let expand = self.expand.value;
        let compact = 1.0 - smoothstep(0.05, 0.45, expand);
        let thin = ((vw.abs() + vx * 0.6) * 0.0052).min(7.0) * compact;
        let fall = (self.top_y.velocity.abs() * 0.022).min(13.0);
        let width = (pose.width - fall * 0.75).max(20.0);
        let height = (pose.height - thin + fall).max(20.0);
        let half = width.min(height) * 0.5;
        // Rounder in motion, less so once the menu is nearly open.
        let round = 0.72 * self.lift.get() * lerp(1.0, 0.16, smoothstep(0.45, 0.90, expand));
        Shape {
            cx: screen_center_x + pose.x_offset,
            cy: pose.top_y + pose.height * 0.5,
            width,
            height,
            radius: lerp(pose.radius, half.min(66.0).max(pose.radius), round).min(half),
            hole: 0.0,
            top: 0.0,
            bottom: (vh * 0.0088).clamp(-13.0, 22.0).min(width * 0.055),
            side: (vw * 0.0040 - vh * 0.0005).clamp(-3.0, 9.0).min(height * 0.055),
        }
    }

    /// Strength of the content fade along the travelling bottom edge.
    pub fn bottom_fade(&self) -> f64 {
        (self.height.velocity.abs() * 0.00055).min(1.0)
    }

    pub fn right_content_alpha(&self) -> f64 {
        let ref_w = lerp(self.active_compact_width(), EXPANDED_WIDTH, self.expand_blend())
            .clamp(CIRCLE_SIZE + 1.0, 220.0);
        let span = (ref_w - CIRCLE_SIZE).max(1.0);
        let x_progress = ((self.width.value - CIRCLE_SIZE) / span).clamp(0.0, 1.0);
        smoothstep(0.18, 0.84, x_progress)
    }

    /// Visibility of the workspace circles capsule: hidden in the resting clock-only pill,
    /// revealed while switching workspaces or when expanded into the Bento panel.
    pub fn ws_strip_visibility(&self) -> f64 {
        self.expand_blend().max(self.ws_flash_blend())
    }

    pub fn hover_blend(&self) -> f64 {
        self.hover_focus.value.clamp(0.0, 1.0)
    }

    pub fn ws_capsule_width(&self) -> f64 {
        self.ws_capsule_width.value.max(38.0)
    }

    pub fn ws_dots(&self) -> impl Iterator<Item = WorkspaceDotPose> + '_ {
        self.ws_dots.iter().map(|dot| WorkspaceDotPose {
            id: dot.id,
            local_x: dot.slot_x.value,
            presence: dot.presence.value.clamp(0.0, 1.0),
            visible_index: dot.visible_index,
        })
    }

    pub fn active_dot_x(&self) -> f64 {
        self.dot.middle()
    }

    /// Half the stretch of the active drop beyond a circle, and its lift.
    pub fn active_dot_glide(&self) -> (f64, f64) {
        (self.dot.length() * 0.5 - WS_DROP_RADIUS, self.dot_lift.get())
    }

    pub fn ws_flash_blend(&self) -> f64 {
        self.ws_flash.value.clamp(0.0, 1.0)
    }

    pub fn ws_flash_dir(&self) -> f64 {
        self.ws_flash_dir
    }

    pub fn ws_flash_number(&self) -> i32 {
        self.ws_flash_number
    }

    pub fn ws_pulse(&self) -> f64 {
        self.ws_pulse
    }

    pub fn caffeine_blend(&self) -> f64 {
        self.caffeine_blend.value.clamp(0.0, 1.0)
    }

    pub fn power_profile_thumb_pos(&self) -> f64 {
        self.power_profile_thumb.value
    }

    /// Left side and width of the gliding thumb in segments, and its lift.
    pub fn power_profile_thumb_glide(&self) -> (f64, f64, f64) {
        (self.thumb.start.value, self.thumb.length(), self.thumb_lift.get())
    }

    pub fn power_profile_thumb_alpha(&self) -> f64 {
        self.power_profile_thumb_active.value.clamp(0.0, 1.0)
    }

    pub fn unscaled_size(&self) -> (f64, f64) {
        (
            self.width.value.max(CIRCLE_SIZE * 0.8),
            self.height.value.max(PILL_HEIGHT * 0.8),
        )
    }

    pub fn pose(&self) -> ShellPose {
        let (width, height) = self.unscaled_size();
        let radius = lerp(
            PILL_RADIUS,
            EXPANDED_RADIUS,
            smoothstep(0.0, 0.85, self.expand.value.clamp(0.0, 1.0)),
        );
        ShellPose {
            x_offset: self.x_offset.value,
            width,
            height,
            radius: radius.min(width * 0.5).min(height * 0.5),
            top_y: self.top_y.value,
            open: self.open.value.clamp(0.0, 1.0),
        }
    }

    pub fn set_pill_widths(
        &mut self,
        clock_width: f64,
        ws_width: f64,
        animate: bool,
    ) -> bool {
        let clock_w = clock_width.clamp(CIRCLE_SIZE, EXPANDED_WIDTH);
        let ws_w = ws_width.clamp(CIRCLE_SIZE, EXPANDED_WIDTH);
        if (self.clock_pill_width - clock_w).abs() < 0.1
            && (self.ws_pill_width - ws_w).abs() < 0.1
        {
            return false;
        }
        self.clock_pill_width = clock_w;
        self.ws_pill_width = ws_w;
        if self.is_hidden_for_recircles() {
            self.width.snap(self.clock_pill_width);
            let _ = self.recompute_peer_placement(false, false);
            return false;
        }
        let mut moving = false;
        if !self.expanded && self.pill_hold == 0.0 {
            moving |= self.retarget_pill(self.active_compact_width(), animate);
        }
        moving |= self.recompute_peer_placement(false, animate);
        moving
    }

    pub fn set_expanded_height(&mut self, height: f64, animate: bool) -> bool {
        let clamped = height.clamp(EXPANDED_HEIGHT, MAX_EXPANDED_HEIGHT);
        if (self.expanded_height - clamped).abs() < 0.1 {
            return false;
        }
        self.expanded_height = clamped;
        if self.expanded && !self.is_hidden_for_recircles() && !self.is_handoff_pending() {
            self.height.retarget(self.expanded_height, animate)
        } else {
            false
        }
    }

    pub fn set_expanded(&mut self, expanded: bool, animate: bool) -> bool {
        if self.is_hidden_for_recircles() || self.is_handoff_pending() {
            return false;
        }
        if self.expanded == expanded {
            return false;
        }
        self.expanded = expanded;
        self.slide = if expanded { SPREAD } else { GATHER };
        self.pill_hold = 0.0;
        self.initial_pill_expand = false;
        let mut moving = if expanded {
            let m1 = self.expand.retarget(1.0, animate);
            let m2 = self.width.retarget(EXPANDED_WIDTH, animate);
            let m3 = self.height.retarget(self.expanded_height, animate);
            m1 || m2 || m3
        } else {
            let m1 = self.expand.retarget(0.0, animate);
            let m2 = self.width.retarget(self.active_compact_width(), animate);
            let m3 = self.height.retarget(PILL_HEIGHT, animate);
            m1 || m2 || m3
        };
        moving |= self.recompute_peer_placement(false, animate);
        moving
    }

    /// Resize the pill. Its neighbours and its own position keep the same pace.
    fn retarget_pill(&mut self, width: f64, animate: bool) -> bool {
        self.slide = if width > self.width.value { SPREAD } else { GATHER };
        self.width.retarget(width, animate)
    }

    pub fn set_caffeine(&mut self, active: bool, animate: bool) -> bool {
        self.caffeine_blend.retarget(f64::from(active), animate)
    }

    pub fn set_power_profile_index(&mut self, index: Option<usize>, animate: bool) -> bool {
        match index {
            Some(idx) => {
                let target = (idx.min(MAX_POWER_PROFILES - 1)) as f64;
                let was_hidden = self.power_profile_thumb_active.goal < 0.5
                    && self.power_profile_thumb_active.value < 0.05;
                self.thumb.aim(target, target + 1.0);
                let pos_moving = if was_hidden || !animate {
                    self.power_profile_thumb.snap(target);
                    self.thumb.snap();
                    false
                } else {
                    self.power_profile_thumb.retarget(target, true)
                };
                let alpha_moving = self.power_profile_thumb_active.retarget(1.0, animate);
                pos_moving || alpha_moving
            }
            None => self.power_profile_thumb_active.retarget(0.0, animate),
        }
    }

    /// Update visible workspaces with directional left/right enter/exit springs for newly created
    /// or vacated desktops, smoothly glide the active dot, and optionally swap clock -> number.
    pub fn set_workspace(
        &mut self,
        visible_ws_ids: &[i32],
        prev_ws: i32,
        next_ws: i32,
        flash_clock: bool,
        animate: bool,
    ) -> bool {
        let next_ids: Vec<i32> = if visible_ws_ids.is_empty() {
            vec![next_ws.max(1)]
        } else {
            visible_ws_ids.to_vec()
        };
        let next_count = next_ids.len();
        let mut moving = self
            .ws_capsule_width
            .retarget(workspace_capsule_width(next_count), animate);

        let prev_present_min = self.ws_dots.iter().filter(|d| !d.exiting).map(|d| d.id).min();
        let prev_present_max = self.ws_dots.iter().filter(|d| !d.exiting).map(|d| d.id).max();
        let next_min = next_ids.first().copied();
        let next_max = next_ids.last().copied();

        // Retarget existing dots (including interrupted exits) and slide removed ones out directionally.
        for dot in &mut self.ws_dots {
            if let Some(idx) = next_ids.iter().position(|&id| id == dot.id) {
                let target_x = workspace_dot_local_x(next_count, idx);
                dot.exiting = false;
                dot.visible_index = Some(idx);
                moving |= dot.slot_x.retarget(target_x, animate);
                moving |= dot.presence.retarget(1.0, animate);
            } else {
                dot.visible_index = None;
                if !dot.exiting {
                    dot.exiting = true;
                    let exit_dir = if next_max.is_some_and(|max_id| dot.id > max_id) {
                        1.0
                    } else if next_min.is_some_and(|min_id| dot.id < min_id) || next_ws >= prev_ws {
                        -1.0
                    } else {
                        1.0
                    };
                    let exit_x = dot.slot_x.value + exit_dir * WS_DOT_STEP * 0.85;
                    moving |= dot.slot_x.retarget(exit_x, animate);
                    moving |= dot.presence.retarget(0.0, animate);
                }
            }
        }

        // Spawn newly visible desktops (e.g. switching to an empty desktop) from right or left.
        for (idx, &id) in next_ids.iter().enumerate() {
            if self.ws_dots.iter().any(|d| d.id == id) {
                continue;
            }
            let target_x = workspace_dot_local_x(next_count, idx);
            if animate {
                let enter_dir = if prev_present_max.is_some_and(|max_id| id > max_id) {
                    1.0
                } else if prev_present_min.is_some_and(|min_id| id < min_id) {
                    -1.0
                } else if next_ws >= prev_ws {
                    0.85
                } else {
                    -0.85
                };
                self.ws_dots.push(WorkspaceDotAnim {
                    id,
                    slot_x: Spring {
                        value: target_x + enter_dir * WS_DOT_STEP * 1.15,
                        velocity: 0.0,
                        goal: target_x,
                    },
                    presence: Spring {
                        value: 0.0,
                        velocity: 0.0,
                        goal: 1.0,
                    },
                    exiting: false,
                    visible_index: Some(idx),
                });
                moving = true;
            } else {
                self.ws_dots.push(WorkspaceDotAnim {
                    id,
                    slot_x: Spring::at(target_x),
                    presence: Spring::at(1.0),
                    exiting: false,
                    visible_index: Some(idx),
                });
            }
        }

        if !animate {
            self.ws_dots.retain(|d| !d.exiting);
        }

        self.active_ws_id = next_ws;
        let active_idx = next_ids
            .iter()
            .position(|&id| id == next_ws)
            .unwrap_or(0);
        let active_target_x = workspace_dot_local_x(next_count, active_idx);
        let active_live_x = self
            .ws_dots
            .iter()
            .find(|d| d.id == next_ws)
            .map_or(active_target_x, |d| d.slot_x.value);
        if animate {
            self.aim_dot(active_live_x);
            moving = true;
        } else {
            self.dot = dot_edges(active_target_x);
        }

        if flash_clock && !self.is_hidden_for_recircles() && !self.is_handoff_pending() {
            self.ws_flash_dir = if next_ws >= prev_ws { 1.0 } else { -1.0 };
            self.ws_flash_number = next_ws;
            self.ws_flash_hold = WS_FLASH_HOLD_SECS;
            self.ws_pulse = if animate { 0.0 } else { 1.0 };
            let _ = self.ws_flash.retarget(1.0, animate);
            if !self.expanded {
                self.pill_hold = 0.0;
                self.initial_pill_expand = false;
                let _ = self.retarget_pill(self.ws_pill_width, animate);
                let _ = self.recompute_peer_placement(false, animate);
            }
            moving = true;
        }
        moving
    }

    pub fn set_hovered(
        &mut self,
        shell_hovered: bool,
        control: Option<ControlId>,
        animate: bool,
    ) -> bool {
        self.hovered_control = control;
        let mut changed = false;
        let mut set = |spring: &mut Spring, active: bool| {
            let goal = f64::from(active);
            if (spring.goal - goal).abs() > 1e-6 {
                spring.goal = goal;
                changed = true;
            }
            if !animate {
                spring.snap(goal);
            }
        };
        set(&mut self.hover_focus, shell_hovered);
        set(&mut self.power_focus, control == Some(ControlId::Power));
        set(&mut self.pin_focus, control == Some(ControlId::Pin));
        set(&mut self.wifi_focus, control == Some(ControlId::Wifi));
        set(
            &mut self.bluetooth_focus,
            control == Some(ControlId::Bluetooth),
        );
        set(
            &mut self.caffeine_focus,
            control == Some(ControlId::Caffeine),
        );
        set(
            &mut self.notifications_focus,
            control == Some(ControlId::Notifications),
        );
        set(
            &mut self.clipboard_focus,
            control == Some(ControlId::Clipboard),
        );
        let hovered_power_profile = match control {
            Some(ControlId::PowerProfile(i)) if i < self.power_profile_focus.len() => Some(i),
            _ => None,
        };
        for (idx, spring) in self.power_profile_focus.iter_mut().enumerate() {
            set(spring, hovered_power_profile == Some(idx));
        }
        set(
            &mut self.localsend_focus,
            control == Some(ControlId::LocalSend),
        );
        set(&mut self.accept_focus, control == Some(ControlId::Accept));
        set(&mut self.reject_focus, control == Some(ControlId::Reject));
        let hovered_slot = match control {
            Some(ControlId::Recipient(i)) => Some(i % self.recipient_focus.len()),
            _ => None,
        };
        for (slot, spring) in self.recipient_focus.iter_mut().enumerate() {
            set(spring, hovered_slot == Some(slot));
        }
        set(
            &mut self.devices_back_focus,
            control == Some(ControlId::DevicesBack),
        );
        set(
            &mut self.devices_prev_focus,
            control == Some(ControlId::DevicesPrev),
        );
        set(
            &mut self.devices_next_focus,
            control == Some(ControlId::DevicesNext),
        );
        let hovered_tray = match control {
            Some(ControlId::TrayItem(i)) if i < self.tray_focus.len() => Some(i),
            _ => None,
        };
        for (idx, spring) in self.tray_focus.iter_mut().enumerate() {
            set(spring, hovered_tray == Some(idx));
        }
        let hovered_menu = match control {
            Some(ControlId::TrayMenuItem(i)) => Some(i % self.tray_menu_focus.len()),
            _ => None,
        };
        for (slot, spring) in self.tray_menu_focus.iter_mut().enumerate() {
            set(spring, hovered_menu == Some(slot));
        }
        set(
            &mut self.tray_menu_back_focus,
            control == Some(ControlId::TrayMenuBack),
        );
        set(
            &mut self.tray_menu_prev_focus,
            control == Some(ControlId::TrayMenuPrev),
        );
        set(
            &mut self.tray_menu_next_focus,
            control == Some(ControlId::TrayMenuNext),
        );
        changed && animate
    }

    pub fn hovered_control(&self) -> Option<ControlId> {
        self.hovered_control
    }

    pub fn set_pressed(&mut self, pressed: Option<ControlId>) -> bool {
        let prev = self.pressed_control;
        self.pressed_control = pressed;
        prev != pressed
    }

    pub fn take_pressed(&mut self) -> Option<ControlId> {
        self.pressed_control.take()
    }

    /// How deep a control is pressed: `1.0` when held, below zero while it springs back.
    pub fn press_depth(&self, id: ControlId) -> f64 {
        if self.press_control == Some(id) { self.press.value } else { 0.0 }
    }

    /// Follow the held control, as long as the pointer stays on it.
    fn aim_press(&mut self) {
        let held = self.pressed_control.filter(|id| self.hovered_control == Some(*id));
        if held.is_some() && held != self.press_control {
            self.press_control = held;
            self.press.snap(0.0);
        }
        self.press.goal = f64::from(held.is_some());
    }

    fn aim_dot(&mut self, x: f64) {
        self.dot.aim(x - WS_DROP_RADIUS, x + WS_DROP_RADIUS);
    }

    pub fn control_focus(&self, id: ControlId) -> f64 {
        match id {
            ControlId::Power => self.power_focus.value.clamp(0.0, 1.0),
            ControlId::Pin => self.pin_focus.value.clamp(0.0, 1.0),
            ControlId::Wifi => self.wifi_focus.value.clamp(0.0, 1.0),
            ControlId::Bluetooth => self.bluetooth_focus.value.clamp(0.0, 1.0),
            ControlId::Caffeine => self.caffeine_focus.value.clamp(0.0, 1.0),
            ControlId::Notifications => self.notifications_focus.value.clamp(0.0, 1.0),
            ControlId::Clipboard => self.clipboard_focus.value.clamp(0.0, 1.0),
            ControlId::PowerProfile(i) => self
                .power_profile_focus
                .get(i)
                .map_or(0.0, |s| s.value.clamp(0.0, 1.0)),
            ControlId::LocalSend => self.localsend_focus.value.clamp(0.0, 1.0),
            ControlId::Accept => self.accept_focus.value.clamp(0.0, 1.0),
            ControlId::Reject => self.reject_focus.value.clamp(0.0, 1.0),
            ControlId::Recipient(i) => self.recipient_focus[i % self.recipient_focus.len()]
                .value
                .clamp(0.0, 1.0),
            ControlId::DevicesBack => self.devices_back_focus.value.clamp(0.0, 1.0),
            ControlId::DevicesPrev => self.devices_prev_focus.value.clamp(0.0, 1.0),
            ControlId::DevicesNext => self.devices_next_focus.value.clamp(0.0, 1.0),
            ControlId::TrayItem(i) => self
                .tray_focus
                .get(i)
                .map_or(0.0, |s| s.value.clamp(0.0, 1.0)),
            ControlId::TrayMenuItem(i) => self.tray_menu_focus[i % self.tray_menu_focus.len()]
                .value
                .clamp(0.0, 1.0),
            ControlId::TrayMenuBack => self.tray_menu_back_focus.value.clamp(0.0, 1.0),
            ControlId::TrayMenuPrev => self.tray_menu_prev_focus.value.clamp(0.0, 1.0),
            ControlId::TrayMenuNext => self.tray_menu_next_focus.value.clamp(0.0, 1.0),
            ControlId::Workspace(_) => {
                if self.hovered_control == Some(id) {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }

    pub fn snap_all_for_reduced_motion(&mut self) {
        self.pill_hold = 0.0;
        self.initial_pill_expand = false;
        if self.is_hidden_for_recircles() {
            self.open.snap(0.0);
            self.expand.snap(0.0);
            self.width.snap(self.clock_pill_width);
            self.height.snap(PILL_HEIGHT);
            self.handoff_content.snap(0.0);
        } else {
            self.open.snap(1.0);
            if self.expanded {
                self.expand.snap(1.0);
                self.width.snap(EXPANDED_WIDTH);
                self.height.snap(self.expanded_height);
            } else {
                self.expand.snap(0.0);
                self.width.snap(self.active_compact_width());
                self.height.snap(PILL_HEIGHT);
            }
            self.handoff_content.snap(if self.is_handoff_pending() { 1.0 } else { self.handoff_content.goal });
        }
        let _ = self.recompute_peer_placement(false, false);
        self.ws_capsule_width.snap(self.ws_capsule_width.goal);
        self.ws_dots.retain(|d| !d.exiting);
        for dot in &mut self.ws_dots {
            dot.slot_x.snap(dot.slot_x.goal);
            dot.presence.snap(dot.presence.goal);
        }
        if let Some(x) = self.ws_dots.iter().find(|d| d.id == self.active_ws_id).map(|d| d.slot_x.goal) {
            self.aim_dot(x);
        }
        self.dot.snap();
        self.thumb.snap();
        for lift in [&mut self.lift, &mut self.dot_lift, &mut self.thumb_lift] {
            lift.snap_to_rest();
        }
        self.aim_press();
        self.press.snap(self.press.goal);
        self.ws_flash.snap(self.ws_flash.goal);
        self.ws_pulse = 1.0;
        self.caffeine_blend.snap(self.caffeine_blend.goal);
        self.power_profile_thumb.snap(self.power_profile_thumb.goal);
        self.power_profile_thumb_active
            .snap(self.power_profile_thumb_active.goal);
        self.hover_focus.snap(self.hover_focus.goal);
        self.power_focus.snap(self.power_focus.goal);
        self.pin_focus.snap(self.pin_focus.goal);
        self.wifi_focus.snap(self.wifi_focus.goal);
        self.bluetooth_focus.snap(self.bluetooth_focus.goal);
        self.caffeine_focus.snap(self.caffeine_focus.goal);
        self.notifications_focus.snap(self.notifications_focus.goal);
        self.clipboard_focus.snap(self.clipboard_focus.goal);
        for s in &mut self.power_profile_focus {
            s.snap(s.goal);
        }
        self.localsend_focus.snap(self.localsend_focus.goal);
        self.accept_focus.snap(self.accept_focus.goal);
        self.reject_focus.snap(self.reject_focus.goal);
        for s in &mut self.recipient_focus {
            s.snap(s.goal);
        }
        self.devices_back_focus.snap(self.devices_back_focus.goal);
        self.devices_prev_focus.snap(self.devices_prev_focus.goal);
        self.devices_next_focus.snap(self.devices_next_focus.goal);
        for s in &mut self.tray_focus {
            s.snap(s.goal);
        }
        for s in &mut self.tray_menu_focus {
            s.snap(s.goal);
        }
        self.tray_menu_back_focus
            .snap(self.tray_menu_back_focus.goal);
        self.tray_menu_prev_focus
            .snap(self.tray_menu_prev_focus.goal);
        self.tray_menu_next_focus
            .snap(self.tray_menu_next_focus.goal);
    }

    pub fn advance(&mut self, dt: f64, animate: bool) -> bool {
        let dt_clamped = dt.clamp(0.0, 0.05);

        if self.pill_hold > 0.0 {
            self.pill_hold = (self.pill_hold - dt_clamped).max(0.0);
            if self.pill_hold == 0.0 && !self.expanded {
                self.width.goal = self.active_compact_width();
                let _ = self.recompute_peer_placement(false, animate);
            }
        }

        // Hold timer for workspace circles + number replacing the clock.
        if self.ws_flash_hold > 0.0 {
            self.ws_flash_hold = (self.ws_flash_hold - dt_clamped).max(0.0);
            if self.ws_flash_hold == 0.0 {
                if animate {
                    self.ws_flash.goal = 0.0;
                } else {
                    self.ws_flash.snap(0.0);
                }
                if !self.expanded {
                    let _ = self.retarget_pill(self.clock_pill_width, animate);
                    let _ = self.recompute_peer_placement(false, animate);
                }
            }
        }

        if !animate {
            self.snap_all_for_reduced_motion();
            return self.ws_flash_hold > 0.0;
        }

        let (width, height, expand_omega) = if self.expanded {
            // The sides part first, then the glass pours down.
            (SPREAD, (14.5, 0.76), 15.0)
        } else if self.expand.value > 0.02 || self.height.value > PILL_HEIGHT + 4.0 {
            // Drawn back up first, then gathered in. Quicker, and it hardly rebounds.
            (GATHER, (24.0, 0.84), 30.0)
        } else if self.initial_pill_expand {
            ((16.5, 0.62), (28.0, 0.80), 30.0)
        } else if self.width.goal > self.width.value {
            (SPREAD, (24.0, 0.84), 30.0)
        } else {
            (GATHER, (24.0, 0.84), 30.0)
        };
        let glide = |spring: &mut Spring, (omega, zeta): SpringTuning| {
            spring.advance_damped(dt_clamped, omega, zeta) && spring.settle_pixels()
        };
        let width_moving = glide(&mut self.width, width);
        let height_moving = glide(&mut self.height, height);
        let slide_moving = glide(&mut self.x_offset, self.slide) | glide(&mut self.top_y, (16.0, 0.70));
        if self.initial_pill_expand && self.pill_hold == 0.0 && !width_moving {
            self.initial_pill_expand = false;
        }

        let cap_omega = if self.ws_capsule_width.goal >= self.ws_capsule_width.value {
            26.0
        } else {
            32.0
        };
        let mut dots_moving = self.ws_capsule_width.advance_critical(dt_clamped, cap_omega);
        for dot in &mut self.ws_dots {
            let (pos_omega, pres_omega) = if dot.exiting {
                (30.0, 34.0)
            } else {
                (24.0, 22.0)
            };
            dots_moving |= dot.slot_x.advance_critical(dt_clamped, pos_omega);
            dots_moving |= dot.presence.advance_critical(dt_clamped, pres_omega);
        }
        self.ws_dots
            .retain(|d| !d.exiting || d.presence.value > 0.01 || d.presence.velocity.abs() >= 0.05);
        if let Some(x) = self.ws_dots.iter().find(|d| d.id == self.active_ws_id).map(|d| d.slot_x.value) {
            self.aim_dot(x);
        }
        dots_moving |= self.dot.advance(dt_clamped, 21.0, 12.5, 0.80);
        dots_moving |= self.dot_lift.advance(dt_clamped, self.dot.speed(), 10.0, 120.0);

        self.aim_press();
        let press_moving = if self.press.goal > 0.5 {
            self.press.advance_critical(dt_clamped, 34.0)
        } else {
            self.press.advance_damped(dt_clamped, 21.0, 0.42)
        };
        let speed = (self.width.velocity.abs())
            .max(self.height.velocity.abs() * 0.8)
            .max(self.top_y.velocity.abs() * 1.4)
            .max(self.x_offset.velocity.abs() * 1.3);
        let lens_moving = self.lift.advance(dt_clamped, speed, 45.0, 620.0)
            | self.thumb.advance(dt_clamped, 19.0, 11.5, 0.80)
            | self.thumb_lift.advance(dt_clamped, self.thumb.speed(), 0.15, 2.2);

        let handoff_omega = if self.handoff_content.goal < 0.5 {
            42.0
        } else {
            38.0
        };
        let mut moving = self.open.advance_critical(dt_clamped, 28.0)
            | slide_moving
            | width_moving
            | height_moving
            | lens_moving
            | press_moving
            | self.expand.advance_critical(dt_clamped, expand_omega)
            | dots_moving
            | self.ws_flash.advance_critical(dt_clamped, 32.0)
            // Slow enough to follow the new state as it pours across the card.
            | self.caffeine_blend.advance_critical(dt_clamped, 8.5)
            | self.power_profile_thumb.advance_critical(dt_clamped, 38.0)
            | self.power_profile_thumb_active.advance_critical(dt_clamped, 38.0)
            | self.handoff_content.advance_critical(dt_clamped, handoff_omega)
            | self.hover_focus.advance_critical(dt_clamped, 58.0)
            | self.power_focus.advance_critical(dt_clamped, 58.0)
            | self.pin_focus.advance_critical(dt_clamped, 58.0)
            | self.wifi_focus.advance_critical(dt_clamped, 58.0)
            | self.bluetooth_focus.advance_critical(dt_clamped, 58.0)
            | self.caffeine_focus.advance_critical(dt_clamped, 58.0)
            | self.notifications_focus.advance_critical(dt_clamped, 58.0)
            | self.clipboard_focus.advance_critical(dt_clamped, 58.0)
            | self.power_profile_focus[0].advance_critical(dt_clamped, 58.0)
            | self.power_profile_focus[1].advance_critical(dt_clamped, 58.0)
            | self.power_profile_focus[2].advance_critical(dt_clamped, 58.0)
            | self.localsend_focus.advance_critical(dt_clamped, 58.0)
            | self.accept_focus.advance_critical(dt_clamped, 58.0)
            | self.reject_focus.advance_critical(dt_clamped, 58.0)
            | self.recipient_focus[0].advance_critical(dt_clamped, 58.0)
            | self.recipient_focus[1].advance_critical(dt_clamped, 58.0)
            | self.recipient_focus[2].advance_critical(dt_clamped, 58.0)
            | self.recipient_focus[3].advance_critical(dt_clamped, 58.0)
            | self.devices_back_focus.advance_critical(dt_clamped, 58.0)
            | self.devices_prev_focus.advance_critical(dt_clamped, 58.0)
            | self.devices_next_focus.advance_critical(dt_clamped, 58.0)
            | self.tray_menu_back_focus.advance_critical(dt_clamped, 58.0)
            | self.tray_menu_prev_focus.advance_critical(dt_clamped, 58.0)
            | self.tray_menu_next_focus.advance_critical(dt_clamped, 58.0)
            | (self.pill_hold > 0.0)
            | (self.ws_flash_hold > 0.0);

        for s in &mut self.tray_focus {
            moving |= s.advance_critical(dt_clamped, 58.0);
        }
        for s in &mut self.tray_menu_focus {
            moving |= s.advance_critical(dt_clamped, 58.0);
        }

        if self.ws_pulse < 0.999 {
            if dt_clamped > 0.0 {
                self.ws_pulse = (self.ws_pulse + dt_clamped / WS_PULSE_DUR).min(1.0);
            }
            if self.ws_pulse < 0.999 {
                moving = true;
            }
        }

        moving
    }
}

pub fn color(cr: &Context, (r, g, b): Rgb, alpha: f64) {
    cr.set_source_rgba(r, g, b, alpha.clamp(0.0, 1.0));
}

pub fn rounded_rect(cr: &Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let w = width.max(0.0);
    let h = height.max(0.0);
    let r = radius.clamp(0.0, w * 0.5).min(h * 0.5);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
    cr.arc(x + r, y + r, r, PI, PI + FRAC_PI_2);
    cr.close_path();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settle(m: &mut Motion) {
        for _ in 0..240 {
            if !m.advance(1.0 / 120.0, true) {
                return;
            }
        }
        panic!("motion did not settle");
    }

    #[test]
    fn circle_expands_into_clock_pill_morphs_to_bento_and_collapses_cleanly() {
        let mut m = Motion::new(84.0, 178.0, &[1, 2, 3, 4], 2, 1_000, true);
        for _ in 0..10 {
            m.advance(0.01, true);
        }
        assert!((m.unscaled_size().0 - CIRCLE_SIZE).abs() < 1e-4);

        settle(&mut m);
        let compact = m.pose();
        assert!((compact.width - 84.0).abs() < 0.05);
        assert!((compact.height - PILL_HEIGHT).abs() < 0.05);
        assert!(m.ws_strip_visibility() < 0.01);

        assert!(m.set_expanded(true, true));
        settle(&mut m);
        let expanded = m.pose();
        assert!((expanded.width - EXPANDED_WIDTH).abs() < 0.05);
        assert!((expanded.height - EXPANDED_HEIGHT).abs() < 0.05);
        assert!((expanded.radius - EXPANDED_RADIUS).abs() < 0.05);
        assert!(m.ws_strip_visibility() > 0.99);

        // Interruptible asymmetric collapse returns smoothly to clock-only compact pill.
        assert!(m.set_expanded(false, true));
        settle(&mut m);
        assert!((m.pose().width - 84.0).abs() < 0.05);
        assert!((m.pose().height - PILL_HEIGHT).abs() < 0.05);
        assert!(m.ws_strip_visibility() < 0.01);
    }

    #[test]
    fn reduced_motion_changes_state_without_moving_glass() {
        let mut m = Motion::new(84.0, 178.0, &[1, 2, 3], 1, 1_000, false);
        m.set_power_profile_index(Some(0), false);
        let still = |m: &mut Motion| {
            m.advance(1.0 / 144.0, false);
            assert_eq!(m.lift(), 0.0);
            assert_eq!(m.active_dot_glide().1, 0.0);
            assert_eq!(m.power_profile_thumb_glide().2, 0.0);
        };
        m.set_expanded(true, false);
        still(&mut m);
        assert_eq!(m.pose().height, EXPANDED_HEIGHT);
        m.set_workspace(&[1, 2, 3], 1, 3, true, false);
        m.set_power_profile_index(Some(2), false);
        still(&mut m);
        assert_eq!(m.power_profile_thumb_glide().0, 2.0);
        // Switching animations off midway stops what still moves.
        m.set_expanded(false, true);
        for _ in 0..12 {
            m.advance(1.0 / 144.0, true);
        }
        assert!(m.lift() > 0.1);
        still(&mut m);
        assert_eq!(m.pose().height, PILL_HEIGHT);
    }

    #[test]
    fn workspace_switch_widens_pill_reveals_dots_and_returns_to_clock_pill() {
        let mut m = Motion::new(84.0, 178.0, &[1, 2, 3, 4], 2, 1_000, false);
        assert_eq!(m.ws_flash_blend(), 0.0);
        assert_eq!(m.ws_strip_visibility(), 0.0);
        assert!((m.pose().width - 84.0).abs() < 0.05);

        assert!(m.set_workspace(&[1, 2, 3, 4], 2, 4, true, true));
        assert!((m.slot_state().target_width - 178.0).abs() < 0.05);
        for _ in 0..30 {
            m.advance(1.0 / 60.0, true);
        }
        assert!(m.ws_flash_blend() > 0.95);
        assert!(m.ws_strip_visibility() > 0.95);
        assert!((m.pose().width - 178.0).abs() < 0.5);
        assert_eq!(m.ws_flash_number(), 4);
        assert_eq!(m.ws_flash_dir(), 1.0);

        for _ in 0..200 {
            if !m.advance(1.0 / 60.0, true) {
                break;
            }
        }
        assert!(m.ws_flash_blend() < 0.01);
        assert!(m.ws_strip_visibility() < 0.01);
        assert!((m.pose().width - 84.0).abs() < 0.05);
        assert!((m.slot_state().target_width - 84.0).abs() < 0.05);
        assert!(!m.advance(1.0 / 60.0, true));
    }

    #[test]
    fn new_empty_workspace_slides_in_from_right_or_left_and_exits_smoothly() {
        let mut m = Motion::new(84.0, 180.0, &[2, 3], 3, 1_000, false);
        let initial_cap = m.ws_capsule_width();

        // Switching to a brand-new empty desktop on the right (ws 4): spawns right of its target slot.
        assert!(m.set_workspace(&[2, 3, 4], 3, 4, false, true));
        let target_right = workspace_dot_local_x(3, 2);
        let dot4_start = m.ws_dots().find(|d| d.id == 4).unwrap();
        assert!(
            dot4_start.local_x > target_right + WS_DOT_STEP * 0.5,
            "new right desktop should enter from the right: start={} target={target_right}",
            dot4_start.local_x
        );
        assert!(dot4_start.presence < 0.05);

        // Mid-animation: capsule smoothly widens and dot 4 glides leftward into target_right.
        for _ in 0..6 {
            m.advance(1.0 / 60.0, true);
        }
        assert!(m.ws_capsule_width() > initial_cap);
        let dot4_mid = m.ws_dots().find(|d| d.id == 4).unwrap();
        assert!(dot4_mid.local_x < dot4_start.local_x && dot4_mid.local_x > target_right);
        assert!(dot4_mid.presence > 0.25 && dot4_mid.presence < 0.99);

        settle(&mut m);
        let dot4_end = m.ws_dots().find(|d| d.id == 4).unwrap();
        assert!((dot4_end.local_x - target_right).abs() < 0.05);
        assert!((dot4_end.presence - 1.0).abs() < 0.01);
        assert!((m.active_dot_x() - target_right).abs() < 0.05);

        // Leaving empty desktop 4 and creating empty desktop 1 on the left ([2, 3, 4] -> [1, 2, 3]):
        // ws 1 enters from the left while ws 4 slides out to the right and gets pruned on settle.
        assert!(m.set_workspace(&[1, 2, 3], 4, 1, false, true));
        let target_left = workspace_dot_local_x(3, 0);
        let dot1_start = m.ws_dots().find(|d| d.id == 1).unwrap();
        assert!(
            dot1_start.local_x < target_left - WS_DOT_STEP * 0.5,
            "new left desktop should enter from the left: start={} target={target_left}",
            dot1_start.local_x
        );
        assert!(m.ws_dots().any(|d| d.id == 4 && d.visible_index.is_none()));

        settle(&mut m);
        assert!(m.ws_dots().all(|d| d.id != 4), "exited empty desktop dot should be pruned");
        let dot1_end = m.ws_dots().find(|d| d.id == 1).unwrap();
        assert!((dot1_end.local_x - target_left).abs() < 0.05);
        assert!((m.active_dot_x() - target_left).abs() < 0.05);
    }

    #[test]
    fn reisland_shifts_for_two_islands_and_re_centers_for_three_islands() {
        let mut m = Motion::new(84.0, 180.0, &[1], 1, 100, false);
        let jm = IslandSlotState {
            visible: true,
            shown_at_us: 200,
            target_width: 240.0,
            minimized: false,
        };
        let jn = IslandSlotState {
            visible: true,
            shown_at_us: 300,
            target_width: 260.0,
            minimized: false,
        };

        // 2 islands (even): ReIsland shifts left beside JAMeWi.
        assert!(m.set_peers(
            &[
                PeerSlot { role: IslandRole::Jamewi, state: jm },
                PeerSlot { role: IslandRole::Janodi, state: IslandSlotState::HIDDEN },
            ],
            true,
        ));
        settle(&mut m);
        assert!((m.pose().x_offset - -(240.0 + ISLAND_GAP) * 0.5).abs() < 0.05);

        // 3 islands (odd): ReIsland (clock) moves straight to dead center (x = 0.0).
        assert!(m.set_peers(
            &[
                PeerSlot { role: IslandRole::Jamewi, state: jm },
                PeerSlot { role: IslandRole::Janodi, state: jn },
            ],
            true,
        ));
        settle(&mut m);
        assert!(m.pose().x_offset.abs() < 0.05);

        // Minimized JAMeWi drops ReIsland beneath the top-edge lip cleanly.
        let jm_min = IslandSlotState {
            minimized: true,
            ..jm
        };
        assert!(m.set_peers(
            &[
                PeerSlot { role: IslandRole::Jamewi, state: jm_min },
                PeerSlot { role: IslandRole::Janodi, state: IslandSlotState::HIDDEN },
            ],
            true,
        ));
        settle(&mut m);
        assert!(m.pose().x_offset.abs() < 0.05);
        assert!((m.pose().top_y - UNDER_MINIMIZED_TOP).abs() < 0.05);
    }

    #[test]
    fn recircles_handoff_fades_content_hides_slot_and_reveals_compact_pill() {
        let mut m = Motion::new(84.0, 178.0, &[1], 1, 100, false);
        assert!(!m.set_expanded(true, false));
        assert!((m.pose().width - EXPANDED_WIDTH).abs() < 0.05);
        assert!((m.pose().height - EXPANDED_HEIGHT).abs() < 0.05);

        // Phase 1: begin handoff keeps expanded shell locked while fading Bento content out.
        assert!(m.begin_recircles_handoff(true));
        assert!(m.is_handoff_pending());
        assert!(!m.set_expanded(false, true));
        for _ in 0..8 {
            m.advance(1.0 / 60.0, true);
        }
        assert!(m.handoff_content_alpha() < 0.35);
        assert!((m.pose().width - EXPANDED_WIDTH).abs() < 0.05);

        // Phase 2: ReCircles takes over -> ReIsland becomes invisible and hides its peer slot.
        m.hide_for_recircles();
        assert!(m.is_hidden_for_recircles());
        assert_eq!(m.pose().open, 0.0);
        assert_eq!(m.slot_state(), IslandSlotState::HIDDEN);
        assert!(!m.advance(1.0 / 60.0, true));

        // Phase 3: ReCircles begins close morph -> ReIsland advertises returning compact pill slot
        // and supplies the exact target pill pose while remaining visually hidden until reveal.
        let pill_pose = m.prepare_return_from_recircles();
        assert_eq!(m.handoff_state(), HandoffState::Returning);
        assert_eq!(m.pose().open, 0.0);
        assert!(m.slot_state().visible);
        assert!((m.slot_state().target_width - 84.0).abs() < 0.05);
        assert!((pill_pose.width - 84.0).abs() < 0.05);
        assert!((pill_pose.height - PILL_HEIGHT).abs() < 0.05);

        // Phase 4: ReCircles finishes close morph -> ReIsland reveals immediately at exact pill
        // and fades its clock text in cleanly.
        assert!(m.reveal_from_recircles(true));
        assert_eq!(m.handoff_state(), HandoffState::Visible);
        assert_eq!(m.pose().open, 1.0);
        assert!((m.pose().width - 84.0).abs() < 0.05);
        assert!(m.handoff_content_alpha() < 0.05);
        settle(&mut m);
        assert!((m.handoff_content_alpha() - 1.0).abs() < 0.01);

        // Failsafe abort while hidden replays the gentle circle->pill pop-in.
        m.hide_for_recircles();
        assert!(m.restore_after_recircles_abort(true));
        assert_eq!(m.handoff_state(), HandoffState::Visible);
        settle(&mut m);
        assert_eq!(m.pose().open, 1.0);
        assert!((m.pose().width - 84.0).abs() < 0.05);
    }

    #[test]
    fn power_button_hover_spring_animates_and_resets_on_handoff() {
        let mut m = Motion::new(84.0, 178.0, &[1, 2], 1, 100, false);
        assert_eq!(m.control_focus(ControlId::Power), 0.0);

        assert!(m.set_hovered(true, Some(ControlId::Power), true));
        for _ in 0..3 {
            m.advance(1.0 / 60.0, true);
        }
        let mid = m.control_focus(ControlId::Power);
        assert!(mid > 0.2 && mid < 0.99, "expected smooth spring rise: {mid}");

        settle(&mut m);
        assert!(m.control_focus(ControlId::Power) > 0.99);

        m.hide_for_recircles();
        assert_eq!(m.control_focus(ControlId::Power), 0.0);
    }

    #[test]
    fn workspace_switch_contracts_from_wide_status_pill_to_ws_width() {
        let mut m = Motion::new(86.0, 176.0, &[1, 2], 1, 100, false);
        assert!(m.set_pill_widths(278.0, 176.0, true));
        settle(&mut m);
        assert!((m.pose().width - 278.0).abs() < 0.2);

        // Switching workspaces while a wide status pill is active contracts to the
        // tight 2-workspace pill width (~176px) instead of staying bloated at 278px.
        assert!(m.set_workspace(&[1, 2], 1, 2, true, true));
        for _ in 0..24 {
            m.advance(1.0 / 60.0, true);
        }
        let during_ws = m.pose().width;
        assert!(
            (during_ws - 176.0).abs() < 4.0,
            "expected workspace-switch pill to contract to ~176px, got {during_ws}"
        );

        // Once the workspace flash hold finishes, the shell restores the active 278px pill.
        settle(&mut m);
        assert!((m.pose().width - 278.0).abs() < 0.2);
    }

    #[test]
    fn power_profile_thumb_snaps_on_initial_show_and_glides_between_modes() {
        let mut m = Motion::new(84.0, 178.0, &[1, 2], 1, 100, false);
        assert_eq!(m.power_profile_thumb_alpha(), 0.0);

        // First known profile snaps horizontally to index 1 and fades in without sliding from 0.
        assert!(m.set_power_profile_index(Some(1), true));
        assert!((m.power_profile_thumb_pos() - 1.0).abs() < 1e-6);
        settle(&mut m);
        assert!(m.power_profile_thumb_alpha() > 0.99);

        // Switching to Performance (index 2) glides smoothly without overshoot.
        assert!(m.set_power_profile_index(Some(2), true));
        for _ in 0..4 {
            m.advance(1.0 / 60.0, true);
        }
        let mid = m.power_profile_thumb_pos();
        assert!(mid > 1.1 && mid < 1.98, "expected smooth glide: {mid}");

        settle(&mut m);
        assert!((m.power_profile_thumb_pos() - 2.0).abs() < 0.01);

        // Hover spring animates and resets on ReCircles handoff.
        assert!(m.set_hovered(true, Some(ControlId::PowerProfile(0)), true));
        settle(&mut m);
        assert!(m.control_focus(ControlId::PowerProfile(0)) > 0.99);
        m.hide_for_recircles();
        assert_eq!(m.control_focus(ControlId::PowerProfile(0)), 0.0);
    }
}
