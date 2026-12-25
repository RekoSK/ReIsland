//! GTK3 + `gtk-layer-shell` + Cairo/Pango Dynamic Island surface for ReIsland.
//! Implements Continuous navigation (hover-to-expand + pin + JAMeWi spring morph)
//! with Hyprland workspace circles on the left, clock-to-number swap on switch,
//! multi-island peer sync with JAMeWi & JANODI, and a baseline-clean Bento Quick Settings menu.

use std::cell::{Cell, RefCell, RefMut};
use std::f64::consts::{PI, TAU};
use std::rc::Rc;
use std::time::Duration;

use anyhow::Result;
use gtk::cairo::{self, Context, LineCap, LineJoin};
use gtk::pango::{
    Alignment, AttrFontFeatures, AttrList, EllipsizeMode, FontDescription, Layout as PangoLayout,
    Weight, SCALE,
};
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use reko_lib::appearance::{lerp_rgb, AppearanceConfig, Palette, Rgb};
use reko_lib::island_peer::{IslandSlotState, PeerSlot};
use reko_lib::lens::{self, Bead, Outline, SOFT_GLOSS};
use reko_lib::silk_progress::{SilkBar, SilkFlow, SilkMotion};
use reko_lib::wayland_blur::Blur;

mod frame;
mod status_pill;
mod transfer;
mod tray;
use frame::{append_moving_blur, content_alpha, painted_bounds, Card, Cards, Changes, Frame};
use status_pill::StatusPanel;
use transfer::TransferPanel;
use tray::TrayPanel;
use crate::localsend::{Peer, Transfer};
use crate::status::{bt_battery_color, is_bt_low_battery, PowerProfile, StatusAccent, StatusPill};
use crate::tray::{TrayItem, TrayMenuPage};
use crate::hyprland::WorkspaceState;
use crate::inhibit::IdleInhibitor;
use crate::morph_ipc::{MorphRect, RevealAck};
use crate::motion::{
    color, lerp, press_scale, rounded_rect, smoothstep, workspace_capsule_width, ControlId, Material, Motion,
    ShellPose, CIRCLE_SIZE, EXPANDED_WIDTH, ISLAND_GAP, MAX_EXPANDED_HEIGHT, PILL_HEIGHT,
    SURFACE_TOP, UNDER_MINIMIZED_TOP, WS_DOT_STEP,
};
#[cfg(test)]
use crate::motion::EXPANDED_HEIGHT;
use crate::system::{
    BatteryKind, BatteryStatus, BluetoothDeviceKind, FanSpeed, PowerProfileStatus, Radio,
    ResourceUsage, SystemSnapshot,
};

const SHADOW_GUTTER: f64 = 16.0;
const MAX_SURFACE_LOGICAL_H: f64 = MAX_EXPANDED_HEIGHT + UNDER_MINIMIZED_TOP + 12.0;

const HEADER_H: f64 = PILL_HEIGHT;
const SIDE_PAD: f64 = 12.0;
const CARD_GAP: f64 = 8.0;
const INNER_W: f64 = EXPANDED_WIDTH - SIDE_PAD * 2.0; // 348.0

const ROW1_Y: f64 = 54.0;
const ROW1_H: f64 = 62.0;
const SEND_Y: f64 = ROW1_Y + ROW1_H + CARD_GAP;
const SEND_H: f64 = 54.0;
const ROW2_Y: f64 = SEND_Y + SEND_H + CARD_GAP;
const ROW2_H: f64 = 78.0;
const ROW3_Y: f64 = ROW2_Y + ROW2_H + CARD_GAP; // 272.0
const ROW3_H: f64 = 156.0;

const POWER_TRACK_OFFSET_Y: f64 = 35.0;
const POWER_TRACK_H: f64 = 31.0;
const POWER_TRACK_PAD: f64 = 2.5;
const POWER_SEG_GAP: f64 = 2.0;

const PIN_BTN_SIZE: f64 = 26.0;
const PIN_BTN_X: f64 = EXPANDED_WIDTH - SIDE_PAD - PIN_BTN_SIZE;
const PIN_BTN_Y: f64 = 14.0;
const HEADER_BTN_GAP: f64 = 6.0;
const HEADER_BTN_HIT_PAD: f64 = 2.5;

const WS_DOT_RADIUS: f64 = 5.1;
const MAX_VISIBLE_DOTS: usize = 8;

const CAFFEINE_MINI_EXTRA_W: f64 = 19.0;
const LEAVE_GRACE_MS: u64 = 85;
const MAX_TICK_DT: f64 = 1.0 / 30.0;

pub enum Input {
    SwitchWorkspace(i32),
    StepWorkspace(i32),
    OpenDevices,
    PickFiles(Peer),
    Decide(String, bool),
    ToggleCaffeine,
    ToggleRadio(Radio),
    SetPowerProfile(PowerProfile),
    LaunchReCircles(&'static str, ControlId),
    OpenPowerMenu,
    TrayActivate(String, i32, i32),
    TraySecondaryActivate(String, i32, i32),
    TrayContextMenu(String, i32, i32),
    TrayScroll {
        service_id: String,
        delta: i32,
        horizontal: bool,
    },
    TrayOpenMenu {
        service_id: String,
        parent_id: i32,
        title: String,
        push_submenu: bool,
    },
    TrayMenuClick {
        service_id: String,
        item_id: i32,
    },
    SlotChanged(IslandSlotState),
    ExpandedChanged(bool),
}

type Handler = Rc<dyn Fn(Input)>;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn contains(self, px: f64, py: f64, pad: f64) -> bool {
        px >= self.x - pad
            && px <= self.x + self.w + pad
            && py >= self.y - pad
            && py <= self.y + self.h + pad
    }

    fn center(self) -> (f64, f64) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Clone, Copy)]
struct AppearanceFlags {
    animate: bool,
    high_contrast: bool,
    translucency: u8,
    blur_enabled: bool,
    ui_scale: f64,
}

fn compute_appearance_flags(appearance: &AppearanceConfig, cli_animation: bool) -> AppearanceFlags {
    let settings = gtk::Settings::default();
    let animate = cli_animation
        && appearance.animations
        && settings
            .as_ref()
            .is_none_or(|s| s.is_gtk_enable_animations())
        && std::env::var_os("RECIRCLES_REDUCED_MOTION").is_none();
    let high_contrast = appearance.high_contrast
        || settings
            .and_then(|s| s.gtk_theme_name())
            .is_some_and(|s| s.to_ascii_lowercase().contains("highcontrast"));
    let solid = appearance.translucency == 0
        || high_contrast
        || std::env::var_os("RECIRCLES_REDUCED_TRANSPARENCY").is_some();
    let translucency = if solid {
        0
    } else {
        appearance.translucency.min(100)
    };
    let blur_enabled = appearance.blur && !solid;
    let ui_scale = if appearance.scale.is_finite() {
        appearance.scale.clamp(0.6, 2.0)
    } else {
        1.0
    };
    AppearanceFlags {
        animate,
        high_contrast,
        translucency,
        blur_enabled,
        ui_scale,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InputShapeKey {
    visible: bool,
    bridge_top: bool,
    surface_w: i32,
    x_q: i32,
    w_q: i32,
    h_q: i32,
    r_q: i32,
    y_q: i32,
}

struct IslandData {
    workspaces: WorkspaceState,
    system: SystemSnapshot,
    caffeine_active: bool,
    clock_text: String,
    date_text: String,
    clock_only_w: f64,
    ws_label_w: f64,
    battery_pct_w: f64,
    clock_pill_width: f64,
    ws_pill_width: f64,
    transfer: TransferPanel,
    status: StatusPanel,
    tray: TrayPanel,
    charge: SilkMotion,
    inline_error: Option<(ControlId, String)>,
    changes: Changes,
}

impl IslandData {
    /// Follow the battery with the menu's charge meter. The ribbons run while charging and drift
    /// while full on the charger. Reduced motion or high contrast keeps the flat bar.
    fn sync_charge(&mut self, flags: AppearanceFlags, visible: bool) {
        let battery = &self.system.battery;
        let flow = match battery.kind {
            _ if !flags.animate || flags.high_contrast => SilkFlow::Flat,
            BatteryKind::Charging => SilkFlow::Running,
            BatteryKind::Full => SilkFlow::Drifting,
            _ => SilkFlow::Flat,
        };
        self.charge
            .retarget(battery_fraction(battery), flow, visible && flags.animate);
    }

    /// The tray menu and the device picker replace the cards, including the battery strip.
    fn cards_visible(&self) -> bool {
        self.tray.menu_blend.value < 0.996 && self.transfer.menu_blend.value < 0.996
    }
}

fn battery_fraction(battery: &BatteryStatus) -> f64 {
    if battery.present {
        f64::from(battery.percent.min(100)) / 100.0
    } else {
        1.0
    }
}

pub struct Island {
    window: gtk::Window,
    canvas: gtk::DrawingArea,
    cli_animation: bool,
    flags: Cell<AppearanceFlags>,
    palette: Cell<Palette>,
    font_family: RefCell<String>,
    multi_logical_width: Cell<f64>,
    eff_scale: Cell<f64>,
    data: RefCell<IslandData>,
    motion: RefCell<Motion>,
    cards: RefCell<Cards>,
    last_emitted_slot: Cell<IslandSlotState>,
    last_emitted_expanded: Cell<bool>,
    blur: RefCell<Option<Option<Blur>>>,
    inhibitor: RefCell<Option<Option<IdleInhibitor>>>,
    last_input_shape: Cell<Option<InputShapeKey>>,
    ticking: Cell<bool>,
    pinned: Cell<bool>,
    pointer_inside: Cell<bool>,
    pointer_pos: Cell<Option<(f64, f64)>>,
    pointer_cursor_active: Cell<bool>,
    secondary_pressed: Cell<Option<ControlId>>,
    middle_pressed: Cell<Option<ControlId>>,
    leave_timer: RefCell<Option<glib::SourceId>>,
    error_timer: RefCell<Option<glib::SourceId>>,
    tray_error_timer: RefCell<Option<glib::SourceId>>,
    pending_reveal_ack: RefCell<Option<RevealAck>>,
    last_scroll_ms: Cell<i64>,
    input: Handler,
}

impl Island {
    pub fn new(
        screen: &gdk::Screen,
        cli_animation: bool,
        appearance: &AppearanceConfig,
        palette: Palette,
        workspaces: WorkspaceState,
        system: SystemSnapshot,
        input: Handler,
    ) -> Result<Rc<Self>> {
        let base_provider = gtk::CssProvider::new();
        base_provider.load_from_data(include_bytes!("style.css"))?;
        gtk::StyleContext::add_provider_for_screen(
            screen,
            &base_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("ReIsland");
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_app_paintable(true);
        window.set_visual(screen.rgba_visual().as_ref());
        window.style_context().add_class("reisland");
        window.init_layer_shell();
        window.set_namespace("reisland");
        window.set_layer(Layer::Top);
        window.set_anchor(Edge::Top, true);
        window.set_layer_shell_margin(Edge::Top, 0);
        window.set_exclusive_zone(0);
        window.set_keyboard_mode(KeyboardMode::None);

        let canvas = gtk::DrawingArea::new();
        if let Some(accessible) = canvas.accessible() {
            accessible.set_name("ReIsland Status & Quick Settings");
        }
        canvas.add_events(
            gdk::EventMask::ENTER_NOTIFY_MASK
                | gdk::EventMask::LEAVE_NOTIFY_MASK
                | gdk::EventMask::POINTER_MOTION_MASK
                | gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::SCROLL_MASK
                | gdk::EventMask::SMOOTH_SCROLL_MASK,
        );
        window.add(&canvas);
        canvas.show();

        let flags = compute_appearance_flags(appearance, cli_animation);
        let font_name = normalized_font_family(&appearance.font);
        let (clock_text, date_text) = current_clock_and_date();
        let clock_only_w = measure_clock_only_width(&font_name);
        let ws_label_w = measure_ws_label_width(&font_name);
        let battery_pct_w = measure_text_width(&font_name, 12.0, Weight::Semibold, "100%").ceil() + 2.0;
        let vis_ids = visible_workspaces(&workspaces);
        let clock_pill_width = compute_clock_pill_width(clock_only_w, false);
        let ws_pill_width = compute_ws_pill_width(vis_ids.len(), ws_label_w, false);
        let shown_at_us = glib::monotonic_time().max(1) as u64;

        let mut motion = Motion::new(
            clock_pill_width,
            ws_pill_width,
            &vis_ids,
            workspaces.active,
            shown_at_us,
            flags.animate,
        );
        let _ = motion.set_power_profile_index(system.power_profile.active_index(), false);
        let mut data = IslandData {
            workspaces,
            system,
            caffeine_active: false,
            clock_text,
            date_text,
            clock_only_w,
            ws_label_w,
            battery_pct_w,
            clock_pill_width,
            ws_pill_width,
            transfer: TransferPanel::default(),
            status: StatusPanel::default(),
            tray: TrayPanel::default(),
            charge: SilkMotion::default(),
            inline_error: None,
            changes: Changes::default(),
        };
        data.sync_charge(flags, false);

        let island = Rc::new(Self {
            window,
            canvas,
            cli_animation,
            flags: Cell::new(flags),
            palette: Cell::new(palette),
            font_family: RefCell::new(font_name),
            multi_logical_width: Cell::new(EXPANDED_WIDTH * 3.0 + ISLAND_GAP * 2.0 + 48.0),
            eff_scale: Cell::new(1.0),
            data: RefCell::new(data),
            motion: RefCell::new(motion),
            cards: RefCell::default(),
            last_emitted_slot: Cell::new(IslandSlotState::HIDDEN),
            last_emitted_expanded: Cell::new(false),
            blur: RefCell::new(None),
            inhibitor: RefCell::new(None),
            last_input_shape: Cell::new(None),
            ticking: Cell::new(false),
            pinned: Cell::new(false),
            pointer_inside: Cell::new(false),
            pointer_pos: Cell::new(None),
            pointer_cursor_active: Cell::new(false),
            secondary_pressed: Cell::new(None),
            middle_pressed: Cell::new(None),
            leave_timer: RefCell::new(None),
            error_timer: RefCell::new(None),
            tray_error_timer: RefCell::new(None),
            pending_reveal_ack: RefCell::new(None),
            last_scroll_ms: Cell::new(0),
            input,
        });

        island.update_surface_metrics();
        island.connect_events(screen);
        island.window.show();
        island.notify_slot_if_changed();
        island.sync_surface_and_redraw(flags.animate);
        Ok(island)
    }

    pub fn slot_state(&self) -> IslandSlotState {
        self.motion.borrow().slot_state()
    }

    pub fn set_peers(self: &Rc<Self>, peers: &[PeerSlot]) {
        let animate = self.flags.get().animate;
        let moving = self.motion.borrow_mut().set_peers(peers, animate);
        self.sync_surface_and_redraw(moving);
    }

    /// Change the island's data. `cards` are the parts of the menu that show the change.
    fn edit(&self, cards: &[Card]) -> RefMut<'_, IslandData> {
        let mut data = self.data.borrow_mut();
        for card in cards {
            data.changes.mark(*card);
        }
        data
    }

    fn notify_slot_if_changed(&self) {
        let (next, expanded) = {
            let m = self.motion.borrow();
            (m.slot_state(), m.is_expanded())
        };
        let prev = self.last_emitted_slot.get();
        if !prev.approx_eq(next) {
            self.last_emitted_slot.set(next);
            (self.input)(Input::SlotChanged(next));
        }
        if self.last_emitted_expanded.replace(expanded) != expanded {
            (self.input)(Input::ExpandedChanged(expanded));
        }
    }

    pub fn apply_config(self: &Rc<Self>, appearance: &AppearanceConfig, palette: Palette) {
        let flags = compute_appearance_flags(appearance, self.cli_animation);
        self.flags.set(flags);
        self.palette.set(palette);
        let font_name = normalized_font_family(&appearance.font);
        *self.font_family.borrow_mut() = font_name.clone();
        self.last_input_shape.set(None);
        self.update_surface_metrics();

        let (clock_w, ws_w) = {
            let mut data = self.edit(&Card::ALL);
            data.clock_only_w = measure_clock_only_width(&font_name);
            data.ws_label_w = measure_ws_label_width(&font_name);
            data.battery_pct_w =
                measure_text_width(&font_name, 12.0, Weight::Semibold, "100%").ceil() + 2.0;
            let count = visible_workspaces(&data.workspaces).len();
            data.sync_charge(flags, false);
            data.clock_pill_width = compact_pill_width(&data, &font_name);
            data.ws_pill_width =
                compute_ws_pill_width(count, data.ws_label_w, data.caffeine_active);
            (data.clock_pill_width, data.ws_pill_width)
        };
        let moving = {
            let mut m = self.motion.borrow_mut();
            if !flags.animate {
                m.snap_all_for_reduced_motion();
            }
            m.set_pill_widths(clock_w, ws_w, flags.animate)
        };
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving);
    }

    pub fn set_transfer(self: &Rc<Self>, transfer: Option<Transfer>) {
        let animate = self.flags.get().animate;
        let mut data = self.edit(&[Card::Send]);
        if data.transfer.active() == transfer.as_ref() {
            return;
        }
        if data.transfer.active().map(|t| (&t.id, t.pending))
            != transfer.as_ref().map(|t| (&t.id, t.pending))
        {
            self.motion.borrow_mut().take_pressed();
        }
        data.transfer.set(transfer, animate);
        let font = self.font_family.borrow();
        data.clock_pill_width = compact_pill_width(&data, &font);
        drop(font);
        let target_h = data.tray.expanded_height(data.transfer.page.is_some());
        let moving = {
            let mut m = self.motion.borrow_mut();
            let w_moving = m.set_pill_widths(data.clock_pill_width, data.ws_pill_width, animate);
            let h_moving = m.set_expanded_height(target_h, animate);
            w_moving || h_moving
        };
        drop(data);
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving || animate);
    }

    pub fn set_status_pill(self: &Rc<Self>, pill: Option<StatusPill>) {
        let animate = self.flags.get().animate;
        let mut data = self.edit(&[]);
        if data.status.active() == pill.as_ref() {
            return;
        }
        data.status.set(pill, animate);
        let font = self.font_family.borrow();
        data.clock_pill_width = compact_pill_width(&data, &font);
        drop(font);
        let moving = self.motion.borrow_mut().set_pill_widths(
            data.clock_pill_width,
            data.ws_pill_width,
            animate,
        );
        drop(data);
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving || animate);
    }

    pub fn devices_open(&self) -> bool {
        self.data.borrow().transfer.page.is_some()
    }

    pub fn show_devices(self: &Rc<Self>, peers: Vec<Peer>) {
        let animate = self.flags.get().animate;
        let mut data = self.edit(&[Card::Send]);
        if data.transfer.active().is_some() {
            return;
        }
        if data.transfer.page.is_some() && data.transfer.peers == peers {
            return;
        }
        let page = data
            .transfer
            .page
            .unwrap_or(0)
            .min(peers.len().saturating_sub(1) / transfer::PER_PAGE);
        data.tray.close_menu(animate);
        data.transfer.set_page(Some(page), animate);
        self.motion.borrow_mut().take_pressed();
        data.transfer.peers = peers;
        let target_h = data.tray.expanded_height(true);
        drop(data);
        let h_moving = self.motion.borrow_mut().set_expanded_height(target_h, animate);
        self.sync_surface_and_redraw(animate || h_moving);
    }

    pub fn set_tray_items(self: &Rc<Self>, items: Vec<TrayItem>) {
        let animate = self.flags.get().animate;
        let target_h = {
            let mut data = self.edit(&[Card::Tray]);
            data.tray.set_items(items, animate);
            data.tray.expanded_height(data.transfer.page.is_some())
        };
        let moving = self
            .motion
            .borrow_mut()
            .set_expanded_height(target_h, animate);
        self.sync_surface_and_redraw(moving);
    }

    pub fn open_tray_menu(self: &Rc<Self>, page: TrayMenuPage, push_submenu: bool) {
        let animate = self.flags.get().animate;
        let target_h = {
            let mut data = self.edit(&[Card::Tray]);
            data.transfer.set_page(None, animate);
            data.tray.open_menu_page(page, push_submenu, animate);
            data.tray.expanded_height(false)
        };
        self.motion.borrow_mut().take_pressed();
        let h_moving = self
            .motion
            .borrow_mut()
            .set_expanded_height(target_h, animate);
        self.sync_surface_and_redraw(animate || h_moving);
    }

    fn step_tray_menu(self: &Rc<Self>, delta: isize) {
        let animate = self.flags.get().animate;
        let stepped = self.edit(&[]).tray.step_menu_page(delta, animate);
        self.sync_surface_and_redraw(stepped && animate);
    }

    pub fn show_tray_error(self: &Rc<Self>, message: String) {
        if let Some(prev) = self.tray_error_timer.borrow_mut().take() {
            prev.remove();
        }
        let animate = self.flags.get().animate;
        let target_h = {
            let mut data = self.edit(&[Card::Tray]);
            data.tray.error = Some(message);
            data.tray.expanded_height(data.transfer.page.is_some())
        };
        let moving = self
            .motion
            .borrow_mut()
            .set_expanded_height(target_h, animate);
        self.sync_surface_and_redraw(moving);

        let weak = Rc::downgrade(self);
        let src = glib::timeout_add_local_once(Duration::from_millis(2_500), move || {
            if let Some(island) = weak.upgrade() {
                island.tray_error_timer.borrow_mut().take();
                let animate = island.flags.get().animate;
                let target_h = {
                    let mut data = island.edit(&[Card::Tray]);
                    data.tray.error = None;
                    data.tray.expanded_height(data.transfer.page.is_some())
                };
                let moving = island
                    .motion
                    .borrow_mut()
                    .set_expanded_height(target_h, animate);
                island.sync_surface_and_redraw(moving);
            }
        });
        *self.tray_error_timer.borrow_mut() = Some(src);
    }

    pub fn update_clock(self: &Rc<Self>) {
        let (clock_text, date_text) = current_clock_and_date();
        let changed = {
            let mut data = self.edit(&[]);
            if data.clock_text == clock_text && data.date_text == date_text {
                false
            } else {
                data.clock_text = clock_text;
                data.date_text = date_text;
                true
            }
        };
        if changed {
            self.queue_island_draw();
        }
    }

    pub fn set_workspaces(self: &Rc<Self>, next: WorkspaceState, flash_clock: bool) {
        let animate = self.flags.get().animate;
        let (prev_active, next_active, vis_ids, clock_w, ws_w) = {
            let mut data = self.edit(&[]);
            let prev = data.workspaces.active;
            if data.workspaces == next {
                return;
            }
            data.workspaces = next;
            let vis = visible_workspaces(&data.workspaces);
            let font = self.font_family.borrow();
            data.clock_pill_width = compact_pill_width(&data, &font);
            drop(font);
            data.ws_pill_width =
                compute_ws_pill_width(vis.len(), data.ws_label_w, data.caffeine_active);
            (
                prev,
                data.workspaces.active,
                vis,
                data.clock_pill_width,
                data.ws_pill_width,
            )
        };
        let should_flash = flash_clock && prev_active != next_active;
        let moving = {
            let mut m = self.motion.borrow_mut();
            let w_moving = m.set_pill_widths(clock_w, ws_w, animate);
            let ws_moving =
                m.set_workspace(&vis_ids, prev_active, next_active, should_flash, animate);
            w_moving || ws_moving
        };
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving);
    }

    pub fn set_system(self: &Rc<Self>, next: SystemSnapshot) {
        let flags = self.flags.get();
        let animate = flags.animate;
        let body_visible = Self::body_visible(&self.motion.borrow());
        let (changed, card_only, next_power_idx) = {
            let mut data = self.edit(&[]);
            if data.system == next {
                (false, false, None)
            } else {
                // Battery and resource polls arrive while the menu is open. They touch one card.
                let wifi_changed = data.system.wifi != next.wifi;
                let bluetooth_changed = data.system.bluetooth != next.bluetooth;
                let notifications_changed = data.system.notifications != next.notifications;
                let card_only = !(wifi_changed || bluetooth_changed || notifications_changed);
                let power_changed = data.system.power_profile != next.power_profile;
                for (card, changed) in [
                    (Card::Wifi, wifi_changed),
                    (Card::Bluetooth, bluetooth_changed),
                    (Card::Notifications, notifications_changed),
                    (Card::Battery, true),
                ] {
                    if changed {
                        data.changes.mark(card);
                    }
                }
                let idx = next.power_profile.active_index();
                let battery_changed = data.system.battery != next.battery;
                data.system = next;
                if battery_changed {
                    let visible = body_visible && data.cards_visible();
                    data.sync_charge(flags, visible);
                }
                (true, card_only, power_changed.then_some(idx))
            }
        };
        if let Some(idx) = next_power_idx {
            let moving = self
                .motion
                .borrow_mut()
                .set_power_profile_index(idx, animate);
            self.sync_surface_and_redraw(moving);
        } else if changed {
            if card_only {
                self.queue_battery_card_draw();
            } else {
                self.queue_island_draw();
            }
            // Plugging in or out starts the charge meter's own animation.
            self.start_ticking(false);
        }
    }

    pub fn set_caffeine(self: &Rc<Self>, active: bool) {
        let animate = self.flags.get().animate;
        let (clock_w, ws_w) = {
            let mut data = self.edit(&[Card::Caffeine]);
            data.caffeine_active = active;
            let count = visible_workspaces(&data.workspaces).len();
            let font = self.font_family.borrow();
            data.clock_pill_width = compact_pill_width(&data, &font);
            drop(font);
            data.ws_pill_width = compute_ws_pill_width(count, data.ws_label_w, active);
            (data.clock_pill_width, data.ws_pill_width)
        };
        self.apply_wayland_inhibit(active);
        let moving = {
            let mut m = self.motion.borrow_mut();
            let c_moving = m.set_caffeine(active, animate);
            let w_moving = m.set_pill_widths(clock_w, ws_w, animate);
            c_moving || w_moving
        };
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving);
    }

    /// Show a brief inline error directly on the control that triggered it ($baseline-ui).
    pub fn show_inline_error(self: &Rc<Self>, control: ControlId, message: String) {
        if let Some(prev) = self.error_timer.borrow_mut().take() {
            prev.remove();
        }
        self.edit(&Card::ALL).inline_error = Some((control, message));
        self.queue_island_draw();

        let weak = Rc::downgrade(self);
        let src = glib::timeout_add_local_once(Duration::from_millis(2_500), move || {
            if let Some(island) = weak.upgrade() {
                island.error_timer.borrow_mut().take();
                island.edit(&Card::ALL).inline_error = None;
                island.queue_island_draw();
            }
        });
        *self.error_timer.borrow_mut() = Some(src);
    }

    pub fn clear_power_profile_error(&self) {
        let mut data = self.edit(&Card::ALL);
        if data
            .inline_error
            .as_ref()
            .is_some_and(|(ctrl, _)| matches!(ctrl, ControlId::PowerProfile(_)))
        {
            data.inline_error = None;
            drop(data);
            if let Some(prev) = self.error_timer.borrow_mut().take() {
                prev.remove();
            }
            self.queue_island_draw();
        }
    }

    pub fn animations_enabled(&self) -> bool {
        self.flags.get().animate
    }

    pub fn current_palette(&self) -> Palette {
        self.palette.get()
    }

    pub fn is_handoff_active(&self) -> bool {
        let m = self.motion.borrow();
        m.is_handoff_pending() || m.is_hidden_for_recircles()
    }

    fn monitor_geometry(&self) -> (i32, i32, i32, i32) {
        let display = self.window.display();
        let monitor = self
            .window
            .monitor()
            .or_else(|| self.window.window().and_then(|w| display.monitor_at_window(&w)))
            .or_else(|| display.primary_monitor())
            .or_else(|| display.monitor_at_point(0, 0));
        monitor.map_or((0, 0, 1920, 1080), |m| {
            let g = m.geometry();
            (g.x(), g.y(), g.width().max(320), g.height().max(320))
        })
    }

    fn shell_pose_to_global_rect(&self, pose: ShellPose) -> MorphRect {
        let (mon_x, mon_y, mon_w, _mon_h) = self.monitor_geometry();
        let scale = self.eff_scale.get();
        MorphRect {
            cx: f64::from(mon_x) + f64::from(mon_w) * 0.5 + pose.x_offset * scale,
            cy: f64::from(mon_y) + (pose.top_y + pose.height * 0.5) * scale,
            width: pose.width * scale,
            height: pose.height * scale,
            radius: pose.radius * scale,
        }
    }

    pub fn current_global_rect(&self) -> MorphRect {
        let pose = self.motion.borrow().pose();
        self.shell_pose_to_global_rect(pose)
    }

    pub fn resting_pill_global_rect(&self) -> MorphRect {
        let pose = self.motion.borrow().resting_compact_pill_pose();
        self.shell_pose_to_global_rect(pose)
    }

    pub fn begin_recircles_handoff(self: &Rc<Self>) {
        self.cancel_leave_timer();
        self.pinned.set(false);
        self.pointer_inside.set(false);
        self.pointer_pos.set(None);
        self.secondary_pressed.set(None);
        self.middle_pressed.set(None);
        self.sync_cursor(false);
        let animate = self.flags.get().animate;
        let moving = self.motion.borrow_mut().begin_recircles_handoff(animate);
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving);
    }

    fn tray_item_screen_coords(&self, idx: usize) -> (i32, i32) {
        let (mon_x, mon_y, mon_w, _) = self.monitor_geometry();
        let scale = self.eff_scale.get();
        let pose = self.motion.borrow().pose();
        let shell_left = f64::from(mon_x) + f64::from(mon_w) * 0.5 + (pose.x_offset - pose.width * 0.5) * scale;
        let shell_top = f64::from(mon_y) + pose.top_y * scale;
        if let Some(tile) = self.data.borrow().tray.tile_rect(idx) {
            let (cx, cy) = tile.center();
            return (
                (shell_left + cx * scale).round() as i32,
                (shell_top + cy * scale).round() as i32,
            );
        }
        (
            (shell_left + pose.width * 0.5 * scale).round() as i32,
            (shell_top + pose.height * scale).round() as i32,
        )
    }

    pub fn hide_for_recircles(self: &Rc<Self>) {
        self.cancel_leave_timer();
        self.pinned.set(false);
        self.pointer_inside.set(false);
        self.pointer_pos.set(None);
        self.secondary_pressed.set(None);
        self.middle_pressed.set(None);
        self.sync_cursor(false);
        let target_h = {
            let mut data = self.edit(&[Card::Tray]);
            data.tray.close_menu(false);
            data.tray.expanded_height(false)
        };
        {
            let mut m = self.motion.borrow_mut();
            let _ = m.set_expanded_height(target_h, false);
            m.hide_for_recircles();
        }
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(false);
        self.window.display().flush();
    }

    pub fn prepare_return_from_recircles(self: &Rc<Self>) -> MorphRect {
        let pill_pose = self.motion.borrow_mut().prepare_return_from_recircles();
        self.notify_slot_if_changed();
        self.shell_pose_to_global_rect(pill_pose)
    }

    pub fn reveal_from_recircles(self: &Rc<Self>, ack: RevealAck) {
        self.cancel_leave_timer();
        self.pinned.set(false);
        self.pointer_inside.set(false);
        self.pointer_pos.set(None);
        self.secondary_pressed.set(None);
        self.middle_pressed.set(None);
        self.sync_cursor(false);
        *self.pending_reveal_ack.borrow_mut() = Some(ack);
        let animate = self.flags.get().animate;
        let moving = self.motion.borrow_mut().reveal_from_recircles(animate);
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving);
        self.window.display().flush();
    }

    pub fn restore_after_recircles_abort(self: &Rc<Self>) {
        self.pending_reveal_ack.borrow_mut().take();
        self.cancel_leave_timer();
        self.pinned.set(false);
        let animate = self.flags.get().animate;
        let moving = self.motion.borrow_mut().restore_after_recircles_abort(animate);
        self.notify_slot_if_changed();
        self.sync_surface_and_redraw(moving);
    }

    pub fn shutdown(&self) {
        self.pending_reveal_ack.borrow_mut().take();
        self.cancel_leave_timer();
        if let Some(t) = self.error_timer.borrow_mut().take() {
            t.remove();
        }
        if let Some(t) = self.tray_error_timer.borrow_mut().take() {
            t.remove();
        }
        self.inhibitor.borrow_mut().take();
        self.blur.borrow_mut().take();
    }

    fn apply_wayland_inhibit(&self, active: bool) {
        let mut slot = self.inhibitor.borrow_mut();
        let needs_reattach = match slot.as_ref() {
            Some(Some(inhib)) => !inhib.is_valid(),
            _ => false,
        };
        if needs_reattach {
            *slot = None;
        }
        if let Some(inhib) = slot
            .get_or_insert_with(|| IdleInhibitor::attach(&self.window))
            .as_mut()
        {
            if !inhib.set_active(active) {
                *slot = None;
            }
        }
    }

    fn update_surface_metrics(&self) {
        let display = self.window.display();
        let monitor = display
            .primary_monitor()
            // Wayland may leave the primary monitor unset. Use the layout origin.
            .or_else(|| display.monitor_at_point(0, 0));
        let (mon_w, mon_h) = monitor.map_or((1920, 1080), |monitor| {
            if self.window.monitor().as_ref() != Some(&monitor) {
                self.window.set_monitor(&monitor);
            }
            let geom = monitor.geometry();
            (geom.width().max(320), geom.height().max(320))
        });
        let user_scale = self.flags.get().ui_scale;
        let fit_w = f64::from(mon_w - 16) / (EXPANDED_WIDTH + SHADOW_GUTTER * 2.0);
        let fit_h = f64::from(mon_h - 24) / (MAX_SURFACE_LOGICAL_H + SHADOW_GUTTER * 2.0);
        let eff_scale = user_scale.min(fit_w).min(fit_h).max(0.5);
        let max_logical_w =
            ((f64::from(mon_w - 16) / eff_scale) - SHADOW_GUTTER * 2.0).max(EXPANDED_WIDTH);
        let multi_logical_w = (EXPANDED_WIDTH * 3.0 + ISLAND_GAP * 2.0 + 48.0).min(max_logical_w);

        self.multi_logical_width.set(multi_logical_w);
        self.eff_scale.set(eff_scale);
        let _ = self
            .motion
            .borrow_mut()
            .set_max_half_span(multi_logical_w * 0.5, false);

        let surface_w = ((multi_logical_w + SHADOW_GUTTER * 2.0) * eff_scale).ceil() as i32;
        let surface_h = ((MAX_SURFACE_LOGICAL_H + SHADOW_GUTTER * 2.0) * eff_scale).ceil() as i32;
        self.canvas.set_size_request(surface_w, surface_h);
    }

    fn surface_width(&self) -> i32 {
        let min_w = ((self.multi_logical_width.get() + SHADOW_GUTTER * 2.0) * self.eff_scale.get())
            .ceil() as i32;
        self.canvas.allocated_width().max(min_w)
    }

    fn logical_center_x(&self) -> f64 {
        (f64::from(self.surface_width()) / self.eff_scale.get()) * 0.5
    }

    fn shell_local_coords(&self, (sx, sy): (f64, f64), pose: ShellPose) -> (f64, f64) {
        let scale = self.eff_scale.get().max(0.1);
        let cx = self.logical_center_x() + pose.x_offset;
        let left = cx - pose.width * 0.5;
        (sx / scale - left, sy / scale - pose.top_y)
    }

    fn pos_inside_pose(&self, pos: (f64, f64)) -> bool {
        let motion = self.motion.borrow();
        let pose = motion.pose();
        let (lx, ly) = self.shell_local_coords(pos, pose);
        let top_slack = if motion.is_under_minimized_peer() {
            2.0
        } else {
            SURFACE_TOP
        };
        lx >= -4.0 && lx <= pose.width + 4.0 && ly >= -top_slack && ly <= pose.height + 4.0
    }

    fn hit_control(&self, pos: (f64, f64)) -> Option<ControlId> {
        let motion = self.motion.borrow();
        let pose = motion.pose();
        let (lx, ly) = self.shell_local_coords(pos, pose);
        if lx < 0.0 || lx > pose.width || ly < 0.0 || ly > pose.height {
            return None;
        }
        let t = motion.expand_blend();
        let ws_rect = workspace_capsule_rect_for_width(motion.ws_capsule_width(), t);

        // 1. Workspace circles (clickable while revealed during workspace switch or when expanded).
        if motion.ws_strip_visibility() > 0.35 && ws_rect.contains(lx, ly, 2.0) {
            let mut best: Option<(usize, f64)> = None;
            let dy = ws_rect.y + ws_rect.h * 0.5;
            for dot in motion.ws_dots() {
                let Some(idx) = dot.visible_index else {
                    continue;
                };
                if dot.presence <= 0.35 {
                    continue;
                }
                let dx = ws_rect.x + dot.local_x;
                let dist = (lx - dx).hypot(ly - dy);
                if dist <= WS_DOT_STEP * 0.58 && best.is_none_or(|(_, d)| dist < d) {
                    best = Some((idx, dist));
                }
            }
            if let Some((idx, _)) = best {
                return Some(ControlId::Workspace(idx));
            }
        }

        // 2. Expanded Bento interactive controls (Battery strip intentionally has NO hit target).
        if motion.expanded_body_alpha() > 0.35 {
            if pin_button_rect(pose.width).contains(lx, ly, HEADER_BTN_HIT_PAD) {
                return Some(ControlId::Pin);
            }
            if power_button_rect(pose.width).contains(lx, ly, HEADER_BTN_HIT_PAD) {
                return Some(ControlId::Power);
            }
            let rects = bento_rects();
            let data = self.data.borrow();
            if data.tray.menu_open() && ly > HEADER_H {
                return data.tray.hit_menu(lx, ly);
            }
            if data.transfer.page.is_some() && ly > HEADER_H {
                return transfer::hit_devices(&data.transfer, lx, ly);
            }
            if rects.send.contains(lx, ly, 0.0) {
                return data.transfer.hit(lx);
            }
            if rects.wifi.contains(lx, ly, 0.0) {
                return Some(ControlId::Wifi);
            }
            if rects.bluetooth.contains(lx, ly, 0.0) {
                return Some(ControlId::Bluetooth);
            }
            if rects.caffeine.contains(lx, ly, 0.0) {
                return Some(ControlId::Caffeine);
            }
            if rects.notifications.contains(lx, ly, 0.0) {
                return Some(ControlId::Notifications);
            }
            if rects.clipboard.contains(lx, ly, 0.0) {
                return Some(ControlId::Clipboard);
            }
            if let Some(hit) = hit_power_profile_switch(
                rects.battery,
                data.system.power_profile.profiles.len(),
                lx,
                ly,
            ) {
                return Some(hit);
            }
            if let Some(hit) = data.tray.hit_strip(lx, ly) {
                return Some(hit);
            }
        }

        None
    }

    fn is_clickable(&self, ctrl: Option<ControlId>) -> bool {
        match ctrl {
            Some(ControlId::PowerProfile(idx)) => {
                let data = self.data.borrow();
                let pp = &data.system.power_profile;
                !pp.available || pp.active_index() != Some(idx)
            }
            other => other.is_some(),
        }
    }

    fn sync_accessible_description(&self, ctrl: Option<ControlId>) {
        let Some(accessible) = self.canvas.accessible() else {
            return;
        };
        let data = self.data.borrow();
        let name: String = match ctrl {
            Some(ControlId::Workspace(idx)) => {
                let id = visible_workspaces(&data.workspaces)
                    .get(idx)
                    .copied()
                    .unwrap_or(data.workspaces.active);
                format!("Switch to workspace {id}")
            }
            Some(ControlId::Power) => {
                String::from("Power — Open shutdown, reboot, sleep, logout and lock menu")
            }
            Some(ControlId::Pin) => {
                if self.pinned.get() {
                    String::from("Unpin Quick Settings menu")
                } else {
                    String::from("Pin Quick Settings menu open")
                }
            }
            Some(ControlId::Wifi) => {
                String::from("Wi-Fi — Left-click for menu, right-click to toggle")
            }
            Some(ControlId::Bluetooth) => {
                String::from("Bluetooth — Left-click for menu, right-click to toggle")
            }
            Some(ControlId::Caffeine) => {
                if data.caffeine_active {
                    String::from("Caffeinator — Active, click to disable")
                } else {
                    String::from("Caffeinator — Inactive, click to keep awake")
                }
            }
            Some(ControlId::LocalSend) => String::from("LocalSend · Choose a device"),
            Some(ControlId::Accept) => String::from("Accept files"),
            Some(ControlId::Reject) => String::from("Decline or cancel transfer"),
            Some(ControlId::Recipient(i)) => data
                .transfer
                .peers
                .get(i)
                .map(|p| p.info.alias.clone())
                .unwrap_or_default(),
            Some(ControlId::Notifications) => String::from("Notifications — Open ReCircles menu"),
            Some(ControlId::Clipboard) => String::from("Clipboard — Open ReCircles menu"),
            Some(ControlId::PowerProfile(idx)) => data
                .system
                .power_profile
                .profiles
                .get(idx)
                .map(|&profile| {
                    if data.system.power_profile.active == Some(profile) {
                        format!("{} — Active power profile", profile.label())
                    } else {
                        format!("{} — Click to switch power profile", profile.label())
                    }
                })
                .unwrap_or_else(|| String::from("Power profile")),
            Some(ControlId::TrayItem(idx)) => data
                .tray
                .items
                .get(idx)
                .map(|item| {
                    let label = match item.display_detail() {
                        Some(detail) => format!("{} ({detail})", item.display_name()),
                        None => item.display_name(),
                    };
                    if item.item_is_menu {
                        format!("{label} — Click to open tray menu")
                    } else if item.has_menu() {
                        format!("{label} — Left-click to activate, right-click for menu")
                    } else {
                        format!("{label} — Click to activate")
                    }
                })
                .unwrap_or_else(|| String::from("Tray app")),
            Some(ControlId::TrayMenuItem(idx)) => data
                .tray
                .current_menu_item(idx)
                .map(|(_, item)| item.label.clone())
                .unwrap_or_else(|| String::from("Tray menu action")),
            Some(ControlId::TrayMenuBack) => String::from("Back"),
            Some(ControlId::TrayMenuPrev) => String::from("Previous menu page"),
            Some(ControlId::TrayMenuNext) => String::from("Next menu page"),
            _ => String::from("ReIsland Status & Quick Settings"),
        };
        if accessible.name().as_deref() != Some(name.as_str()) {
            accessible.set_name(&name);
        }
        #[derive(Default)]
        struct AccMemo {
            discovery: bool,
            ws_active: i32,
            clock: String,
            batt_pct: u8,
            batt_detail: String,
            power_profile: Option<PowerProfile>,
            cpu: Option<u8>,
            ram: Option<u8>,
            storage: Option<u8>,
            cpu_temp: Option<u8>,
            gpu: Option<u8>,
            fan: Option<FanSpeed>,
        }
        thread_local! {
            static ACC_DESC_MEMO: RefCell<std::collections::HashMap<usize, AccMemo>> =
                RefCell::new(std::collections::HashMap::new());
        }
        let discovery_flag = data.transfer.is_discovering() && self.motion.borrow().is_expanded();
        let acc_key = accessible.as_ptr() as usize;
        let desc_unchanged = ACC_DESC_MEMO.with(|cell| {
            let mut map = cell.borrow_mut();
            let entry = map.entry(acc_key).or_default();
            if entry.discovery == discovery_flag
                && entry.ws_active == data.workspaces.active
                && entry.batt_pct == data.system.battery.percent
                && entry.power_profile == data.system.power_profile.active
                && entry.cpu == data.system.resources.cpu_percent
                && entry.ram == data.system.resources.ram_percent
                && entry.storage == data.system.resources.storage_percent
                && entry.cpu_temp == data.system.resources.cpu_temp_c
                && entry.gpu == data.system.resources.gpu_percent
                && entry.fan == data.system.resources.fan_speed
                && entry.clock == data.clock_text
                && entry.batt_detail == data.system.battery.detail
            {
                true
            } else {
                entry.discovery = discovery_flag;
                entry.ws_active = data.workspaces.active;
                entry.batt_pct = data.system.battery.percent;
                entry.power_profile = data.system.power_profile.active;
                entry.cpu = data.system.resources.cpu_percent;
                entry.ram = data.system.resources.ram_percent;
                entry.storage = data.system.resources.storage_percent;
                entry.cpu_temp = data.system.resources.cpu_temp_c;
                entry.gpu = data.system.resources.gpu_percent;
                entry.fan = data.system.resources.fan_speed;
                entry.clock.clear();
                entry.clock.push_str(&data.clock_text);
                entry.batt_detail.clear();
                entry.batt_detail.push_str(&data.system.battery.detail);
                false
            }
        });
        if desc_unchanged {
            return;
        }
        let fmt_opt = |v: Option<u8>| match v {
            Some(p) => format!("{p}%"),
            None => String::from("unavailable"),
        };
        let fmt_temp = |v: Option<u8>| match v {
            Some(t) => format!("{t}°C"),
            None => String::from("unavailable"),
        };
        let fmt_fan = |v: Option<FanSpeed>| match v {
            Some(FanSpeed::Rpm { rpm, .. }) => format!("{rpm} RPM"),
            Some(FanSpeed::Percent(p)) => format!("{p}%"),
            None => String::from("unavailable"),
        };
        let discovery = if discovery_flag {
            "Looking for nearby devices · "
        } else {
            ""
        };
        let mode_str = data
            .system
            .power_profile
            .active
            .map(PowerProfile::label)
            .unwrap_or("Unavailable");
        let desc = format!(
            "{discovery}Workspace {} · {} · Battery {}% ({}) · Power {} · CPU {} · RAM {} · Storage {} · CPU Temp {} · GPU {} · Fan {}",
            data.workspaces.active,
            data.clock_text,
            data.system.battery.percent,
            data.system.battery.detail,
            mode_str,
            fmt_opt(data.system.resources.cpu_percent),
            fmt_opt(data.system.resources.ram_percent),
            fmt_opt(data.system.resources.storage_percent),
            fmt_temp(data.system.resources.cpu_temp_c),
            fmt_opt(data.system.resources.gpu_percent),
            fmt_fan(data.system.resources.fan_speed),
        );
        if accessible.description().as_deref() != Some(desc.as_str()) {
            accessible.set_description(&desc);
        }
    }

    fn sync_cursor(&self, clickable: bool) {
        if self.pointer_cursor_active.replace(clickable) == clickable {
            return;
        }
        let Some(gdk_win) = self.canvas.window() else {
            return;
        };
        if clickable {
            let cursor = gdk::Cursor::from_name(&gdk_win.display(), "pointer");
            gdk_win.set_cursor(cursor.as_ref());
        } else {
            gdk_win.set_cursor(None);
        }
    }

    fn cancel_leave_timer(&self) {
        if let Some(src) = self.leave_timer.borrow_mut().take() {
            src.remove();
        }
    }

    fn set_pointer_inside(self: &Rc<Self>, inside: bool) {
        if self.is_handoff_active() {
            return;
        }
        if self.pointer_inside.replace(inside) == inside {
            return;
        }
        if inside {
            self.cancel_leave_timer();
            let animate = self.flags.get().animate;
            let moving = self.motion.borrow_mut().set_expanded(true, animate);
            self.notify_slot_if_changed();
            self.sync_surface_and_redraw(moving);
        } else if !self.pinned.get() {
            self.cancel_leave_timer();
            let weak = Rc::downgrade(self);
            let src = glib::timeout_add_local_once(Duration::from_millis(LEAVE_GRACE_MS), move || {
                if let Some(island) = weak.upgrade() {
                    island.leave_timer.borrow_mut().take();
                    if !island.pointer_inside.get() && !island.pinned.get() {
                        let animate = island.flags.get().animate;
                        let target_h = {
                            let mut data = island.edit(&[Card::Tray]);
                            data.tray.close_menu(animate);
                            data.tray.expanded_height(data.transfer.page.is_some())
                        };
                        let moving = {
                            let mut m = island.motion.borrow_mut();
                            let h = m.set_expanded_height(target_h, animate);
                            let e = m.set_expanded(false, animate);
                            h || e
                        };
                        island.notify_slot_if_changed();
                        island.sync_surface_and_redraw(moving);
                    }
                }
            });
            *self.leave_timer.borrow_mut() = Some(src);
        }
    }

    fn activate_control(self: &Rc<Self>, ctrl: ControlId) {
        if self.is_handoff_active() {
            return;
        }
        match ctrl {
            ControlId::Workspace(idx) => {
                let target = visible_workspaces(&self.data.borrow().workspaces)
                    .get(idx)
                    .copied();
                if let Some(ws_id) = target {
                    (self.input)(Input::SwitchWorkspace(ws_id));
                }
            }
            ControlId::Power => {
                (self.input)(Input::OpenPowerMenu);
            }
            ControlId::Pin => {
                let next = !self.pinned.get();
                self.pinned.set(next);
                if !next && !self.pointer_inside.get() {
                    let animate = self.flags.get().animate;
                    let moving = self.motion.borrow_mut().set_expanded(false, animate);
                    self.notify_slot_if_changed();
                    self.sync_surface_and_redraw(moving);
                } else {
                    self.queue_island_draw();
                }
            }
            ControlId::LocalSend => (self.input)(Input::OpenDevices),
            ControlId::Accept | ControlId::Reject => {
                if let Some(t) = self.data.borrow().transfer.active() {
                    (self.input)(Input::Decide(t.id.clone(), ctrl == ControlId::Accept));
                }
            }
            ControlId::Recipient(i) => {
                let animate = self.flags.get().animate;
                let mut data = self.edit(&[Card::Send]);
                if let Some(p) = data.transfer.peers.get(i).cloned() {
                    data.transfer.set_page(None, animate);
                    let target_h = data.tray.expanded_height(false);
                    drop(data);
                    let _ = self.motion.borrow_mut().set_expanded_height(target_h, animate);
                    (self.input)(Input::PickFiles(p));
                }
            }
            ControlId::DevicesBack | ControlId::DevicesNext | ControlId::DevicesPrev => {
                let animate = self.flags.get().animate;
                let target_h = {
                    let mut data = self.edit(&[Card::Send]);
                    let page = data.transfer.page.unwrap_or(0);
                    let next = match ctrl {
                        ControlId::DevicesNext => Some(page + 1),
                        ControlId::DevicesPrev => Some(page.saturating_sub(1)),
                        _ => None,
                    };
                    data.transfer.set_page(next, animate);
                    data.tray.expanded_height(data.transfer.page.is_some())
                };
                let h_moving = self
                    .motion
                    .borrow_mut()
                    .set_expanded_height(target_h, animate);
                self.sync_surface_and_redraw(animate || h_moving);
            }
            ControlId::TrayItem(idx) => {
                let item = self.data.borrow().tray.items.get(idx).cloned();
                if let Some(item) = item {
                    if item.item_is_menu && item.has_menu() {
                        (self.input)(Input::TrayOpenMenu {
                            service_id: item.service_id.clone(),
                            parent_id: 0,
                            title: item.display_name(),
                            push_submenu: false,
                        });
                    } else {
                        let (gx, gy) = self.tray_item_screen_coords(idx);
                        (self.input)(Input::TrayActivate(item.service_id, gx, gy));
                    }
                }
            }
            ControlId::TrayMenuItem(idx) => {
                let animate = self.flags.get().animate;
                let selected = self
                    .data
                    .borrow()
                    .tray
                    .current_menu_item(idx)
                    .map(|(page, item)| (page.service_id.clone(), item.clone()));
                if let Some((service_id, item)) = selected {
                    if item.has_submenu {
                        (self.input)(Input::TrayOpenMenu {
                            service_id,
                            parent_id: item.id,
                            title: item.label,
                            push_submenu: true,
                        });
                    } else {
                        let target_h = {
                            let mut data = self.edit(&[Card::Tray]);
                            data.tray.close_menu(animate);
                            data.tray.expanded_height(data.transfer.page.is_some())
                        };
                        let h_moving = self
                            .motion
                            .borrow_mut()
                            .set_expanded_height(target_h, animate);
                        self.sync_surface_and_redraw(animate || h_moving);
                        (self.input)(Input::TrayMenuClick {
                            service_id,
                            item_id: item.id,
                        });
                    }
                }
            }
            ControlId::TrayMenuBack => {
                let animate = self.flags.get().animate;
                let target_h = {
                    let mut data = self.edit(&[Card::Tray]);
                    data.tray.pop_menu(animate);
                    data.tray.expanded_height(data.transfer.page.is_some())
                };
                let h_moving = self
                    .motion
                    .borrow_mut()
                    .set_expanded_height(target_h, animate);
                self.sync_surface_and_redraw(animate || h_moving);
            }
            ControlId::TrayMenuPrev => {
                self.step_tray_menu(-1);
            }
            ControlId::TrayMenuNext => {
                self.step_tray_menu(1);
            }
            ControlId::Caffeine => {
                (self.input)(Input::ToggleCaffeine);
            }
            ControlId::Wifi => {
                (self.input)(Input::LaunchReCircles("wifi", ControlId::Wifi));
            }
            ControlId::Bluetooth => {
                (self.input)(Input::LaunchReCircles("bluetooth", ControlId::Bluetooth));
            }
            ControlId::Notifications => {
                (self.input)(Input::LaunchReCircles(
                    "notifications",
                    ControlId::Notifications,
                ));
            }
            ControlId::Clipboard => {
                (self.input)(Input::LaunchReCircles("clipboard", ControlId::Clipboard));
            }
            ControlId::PowerProfile(idx) => {
                let profile = self
                    .data
                    .borrow()
                    .system
                    .power_profile
                    .profiles
                    .get(idx)
                    .copied();
                if let Some(profile) = profile {
                    (self.input)(Input::SetPowerProfile(profile));
                }
            }
        }
    }

    fn connect_events(self: &Rc<Self>, screen: &gdk::Screen) {
        let weak = Rc::downgrade(self);
        screen.connect_monitors_changed(move |_| {
            if let Some(island) = weak.upgrade() {
                island.last_input_shape.set(None);
                island.update_surface_metrics();
                island.sync_surface_and_redraw(false);
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_realize(move |_| {
            if let Some(island) = weak.upgrade() {
                let (bridge_top, pose) = {
                    let m = island.motion.borrow();
                    (m.is_expanded() && !m.is_under_minimized_peer(), m.pose())
                };
                island.update_input_shape(bridge_top, pose);
                if island.data.borrow().caffeine_active {
                    island.apply_wayland_inhibit(true);
                }
            }
        });

        let weak = Rc::downgrade(self);
        self.window.connect_unmap(move |_| {
            let Some(island) = weak.upgrade() else {
                return;
            };
            island.blur.borrow_mut().take();
            island.last_input_shape.set(None);
            LAST_DRAWN_RECTS.with(|cell| {
                cell.borrow_mut().remove(&(island.canvas.as_ptr() as usize));
            });
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_enter_notify_event(move |_, ev| {
            if let Some(island) = weak.upgrade() {
                if island.is_handoff_active() {
                    return glib::Propagation::Stop;
                }
                let pos = ev.position();
                island.pointer_pos.set(Some(pos));
                let inside = island.pos_inside_pose(pos);
                island.set_pointer_inside(inside);
                let hit = island.hit_control(pos);
                island.sync_cursor(island.is_clickable(hit));
                let animate = island.flags.get().animate;
                let moving = island.motion.borrow_mut().set_hovered(inside, hit, animate);
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_motion_notify_event(move |_, ev| {
            if let Some(island) = weak.upgrade() {
                if island.is_handoff_active() {
                    return glib::Propagation::Stop;
                }
                let pos = ev.position();
                island.pointer_pos.set(Some(pos));
                let inside = island.pos_inside_pose(pos);
                let prev_inside = island.pointer_inside.get();
                let prev_ctrl = island.motion.borrow().hovered_control();
                island.set_pointer_inside(inside);
                let hit = island.hit_control(pos);
                island.sync_cursor(island.is_clickable(hit));
                let animate = island.flags.get().animate;
                let moving = island.motion.borrow_mut().set_hovered(inside, hit, animate);
                if moving || prev_inside != inside || prev_ctrl != hit {
                    island.sync_surface_and_redraw(moving);
                }
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_leave_notify_event(move |_, ev| {
            if let Some(island) = weak.upgrade() {
                if island.is_handoff_active() {
                    return glib::Propagation::Stop;
                }
                if ev.mode() == gdk::CrossingMode::Grab {
                    return glib::Propagation::Proceed;
                }
                island.pointer_pos.set(None);
                island.secondary_pressed.set(None);
                island.middle_pressed.set(None);
                island.set_pointer_inside(false);
                island.sync_cursor(false);
                let animate = island.flags.get().animate;
                let mut m = island.motion.borrow_mut();
                let released = m.set_pressed(None);
                let moving = m.set_hovered(false, None, animate) || released;
                drop(m);
                island.sync_surface_and_redraw(moving);
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_button_press_event(move |_, ev| {
            if let Some(island) = weak.upgrade() {
                if island.is_handoff_active() {
                    return glib::Propagation::Stop;
                }
                let pos = ev.position();
                island.pointer_pos.set(Some(pos));
                if ev.button() == 2 {
                    if ev.event_type() == gdk::EventType::ButtonPress {
                        island.middle_pressed.set(island.hit_control(pos));
                    }
                    return glib::Propagation::Stop;
                }
                if ev.button() == 3 {
                    if ev.event_type() == gdk::EventType::ButtonPress {
                        island.secondary_pressed.set(island.hit_control(pos));
                    }
                    return glib::Propagation::Stop;
                }
                if ev.button() != 1 {
                    return glib::Propagation::Proceed;
                }
                let hit = island.hit_control(pos);
                if island.motion.borrow_mut().set_pressed(hit) {
                    island.queue_island_draw();
                    island.start_ticking(true);
                }
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_button_release_event(move |_, ev| {
            if let Some(island) = weak.upgrade() {
                if island.is_handoff_active() {
                    return glib::Propagation::Stop;
                }
                if ev.button() == 2 {
                    let pressed = island.middle_pressed.take();
                    let released = island.hit_control(ev.position());
                    if let (Some(ControlId::TrayItem(idx)), Some(ControlId::TrayItem(rel))) =
                        (pressed, released)
                    {
                        if idx == rel {
                            let item = island.data.borrow().tray.items.get(idx).cloned();
                            if let Some(item) = item {
                                let (gx, gy) = island.tray_item_screen_coords(idx);
                                (island.input)(Input::TraySecondaryActivate(
                                    item.service_id,
                                    gx,
                                    gy,
                                ));
                            }
                        }
                    }
                    return glib::Propagation::Stop;
                }
                if ev.button() == 3 {
                    let pressed = island.secondary_pressed.take();
                    let released = island.hit_control(ev.position());
                    match (pressed, released) {
                        (Some(ControlId::Wifi), Some(ControlId::Wifi)) => {
                            (island.input)(Input::ToggleRadio(Radio::Wifi));
                        }
                        (Some(ControlId::Bluetooth), Some(ControlId::Bluetooth)) => {
                            (island.input)(Input::ToggleRadio(Radio::Bluetooth));
                        }
                        (Some(ControlId::TrayItem(idx)), Some(ControlId::TrayItem(rel)))
                            if idx == rel =>
                        {
                            let item = island.data.borrow().tray.items.get(idx).cloned();
                            if let Some(item) = item {
                                if item.has_menu() {
                                    (island.input)(Input::TrayOpenMenu {
                                        service_id: item.service_id.clone(),
                                        parent_id: 0,
                                        title: item.display_name(),
                                        push_submenu: false,
                                    });
                                } else {
                                    let (gx, gy) = island.tray_item_screen_coords(idx);
                                    (island.input)(Input::TrayContextMenu(
                                        item.service_id,
                                        gx,
                                        gy,
                                    ));
                                }
                            }
                        }
                        _ => {}
                    }
                    return glib::Propagation::Stop;
                }
                if ev.button() != 1 {
                    return glib::Propagation::Proceed;
                }
                let pos = ev.position();
                island.pointer_pos.set(Some(pos));
                let hit = island.hit_control(pos);
                let was_pressed = island.motion.borrow_mut().take_pressed();
                island.queue_island_draw();
                island.start_ticking(true);
                if let Some(ctrl) = was_pressed {
                    if Some(ctrl) == hit {
                        island.activate_control(ctrl);
                    }
                }
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_scroll_event(move |_, ev| {
            if let Some(island) = weak.upgrade() {
                if island.is_handoff_active() {
                    return glib::Propagation::Stop;
                }
                let now_ms = glib::monotonic_time() / 1_000;
                if now_ms - island.last_scroll_ms.get() < 120 {
                    return glib::Propagation::Stop;
                }
                let (delta, horizontal) = match ev.direction() {
                    gdk::ScrollDirection::Up => (-1, false),
                    gdk::ScrollDirection::Down => (1, false),
                    gdk::ScrollDirection::Left => (-1, true),
                    gdk::ScrollDirection::Right => (1, true),
                    gdk::ScrollDirection::Smooth => {
                        let (dx, dy) = ev.delta();
                        let horiz = dx.abs() > dy.abs();
                        let axis = if horiz { dx } else { dy };
                        let d = if axis > 0.15 {
                            1
                        } else if axis < -0.15 {
                            -1
                        } else {
                            0
                        };
                        (d, horiz)
                    }
                    _ => (0, false),
                };
                if delta != 0 {
                    island.last_scroll_ms.set(now_ms);
                    if let Some(ControlId::TrayItem(idx)) = island.hit_control(ev.position()) {
                        if let Some(item) = island.data.borrow().tray.items.get(idx) {
                            (island.input)(Input::TrayScroll {
                                service_id: item.service_id.clone(),
                                delta: -delta,
                                horizontal,
                            });
                            return glib::Propagation::Stop;
                        }
                    }
                    (island.input)(Input::StepWorkspace(delta));
                }
            }
            glib::Propagation::Stop
        });

        let weak = Rc::downgrade(self);
        self.canvas.connect_draw(move |canvas, cr| {
            if let Some(island) = weak.upgrade() {
                island.draw(canvas, cr);
            }
            glib::Propagation::Stop
        });

        self.window.connect_delete_event(|_, _| {
            gtk::main_quit();
            glib::Propagation::Stop
        });
    }

    fn update_input_shape(&self, bridge_top: bool, pose: ShellPose) {
        let Some(gdk_win) = self.window.window() else {
            return;
        };
        let scale = self.eff_scale.get();
        let surface_w = self.surface_width();
        let key = InputShapeKey {
            visible: pose.open > 0.02,
            bridge_top,
            surface_w,
            x_q: (pose.x_offset * scale * 2.0).round() as i32,
            w_q: (pose.width * scale * 2.0).round() as i32,
            h_q: (pose.height * scale * 2.0).round() as i32,
            r_q: (pose.radius * scale * 2.0).round() as i32,
            y_q: (pose.top_y * scale * 2.0).round() as i32,
        };
        if self.last_input_shape.get() == Some(key) {
            return;
        }
        self.last_input_shape.set(Some(key));
        let region = pose.input_region(surface_w, scale, bridge_top);
        gdk_win.input_shape_combine_region(&region, 0, 0);
    }

    /// Widget pixels the island can touch.
    fn painted_widget_rect(
        motion: &Motion,
        surface_w: i32,
        surface_h: i32,
        scale: f64,
    ) -> Option<(i32, i32, i32, i32)> {
        if motion.pose().open <= 0.002
            || surface_w <= 0
            || surface_h <= 0
            || !scale.is_finite()
            || scale <= 0.0
        {
            return None;
        }
        let bounds = painted_bounds(motion, f64::from(surface_w) / scale * 0.5);
        let (x0, y0, x1, y1) = widget_area(bounds, scale);
        let (x0, y0, x1, y1) = (x0 - 1, y0 - 1, x1 + 1, y1 + 1);
        let cx0 = x0.clamp(0, surface_w);
        let cy0 = y0.clamp(0, surface_h);
        let cx1 = x1.clamp(0, surface_w);
        let cy1 = y1.clamp(0, surface_h);
        (cx1 > cx0 && cy1 > cy0).then_some((cx0, cy0, cx1, cy1))
    }

    fn queue_island_draw(&self) {
        let alloc_w = self.canvas.allocated_width();
        let alloc_h = self.canvas.allocated_height();
        if alloc_w <= 1 || alloc_h <= 1 {
            self.canvas.queue_draw();
            return;
        }
        let scale = self.eff_scale.get();
        let cur = Self::painted_widget_rect(&self.motion.borrow(), alloc_w, alloc_h, scale);
        let key = self.canvas.as_ptr() as usize;
        let prev_entry = LAST_DRAWN_RECTS.with(|cell| cell.borrow().get(&key).copied());
        let Some(prev) = prev_entry else {
            self.canvas.queue_draw();
            return;
        };
        let dirty = match (prev, cur) {
            (None, None) => return,
            (Some(r), None) | (None, Some(r)) => r,
            (Some(a), Some(b)) => (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)),
        };
        if dirty.2 > dirty.0 && dirty.3 > dirty.1 {
            self.canvas
                .queue_draw_area(dirty.0, dirty.1, dirty.2 - dirty.0, dirty.3 - dirty.1);
        }
    }

    fn queue_meter_draw(&self) {
        let meter = resting_meter(
            &self.motion.borrow(),
            &self.data.borrow(),
            &self.palette.get(),
            &self.font_family.borrow(),
            self.canvas.allocated_width(),
            self.eff_scale.get(),
        );
        self.queue_area_draw(meter.map(|(_, area)| area));
    }

    fn queue_battery_card_draw(&self) {
        let scale = self.eff_scale.get();
        let card = resting_battery_card(
            &self.motion.borrow(),
            &self.data.borrow(),
            self.canvas.allocated_width(),
            scale,
        );
        let area = card.map(|r| widget_area((r.x - 1.0, r.y - 1.0, r.w + 2.0, r.h + 2.0), scale));
        self.queue_area_draw(area);
    }

    /// Repaint part of the resting menu, or all of it while it moves.
    fn queue_area_draw(&self, area: Option<(i32, i32, i32, i32)>) {
        match area {
            Some((x0, y0, x1, y1)) => self.canvas.queue_draw_area(x0, y0, x1 - x0, y1 - y0),
            None => self.queue_island_draw(),
        }
    }

    fn is_visible(motion: &Motion) -> bool {
        motion.pose().open > 0.02
            && !motion.is_handoff_pending()
            && !motion.is_hidden_for_recircles()
    }

    fn body_visible(motion: &Motion) -> bool {
        let alpha = content_alpha(motion) * motion.expanded_body_alpha();
        Self::is_visible(motion) && alpha > 0.004
    }

    fn sync_surface_and_redraw(self: &Rc<Self>, moving: bool) {
        let (bridge_top, pose) = {
            let m = self.motion.borrow();
            (m.is_expanded() && !m.is_under_minimized_peer(), m.pose())
        };
        self.update_input_shape(bridge_top, pose);
        self.sync_accessible_description(
            self.pointer_pos.get().and_then(|pos| self.hit_control(pos)),
        );
        self.queue_island_draw();
        self.start_ticking(moving);
    }

    /// Run the frame loop if something moves or flows.
    fn start_ticking(self: &Rc<Self>, moving: bool) {
        let (bridge_top, pose) = {
            let m = self.motion.borrow();
            (m.is_expanded() && !m.is_under_minimized_peer(), m.pose())
        };
        let (discovery_running, status_snake_running, charge_running) = {
            let data = self.data.borrow();
            let anim = self.flags.get().animate && !self.is_handoff_active();
            let disc = bridge_top && anim && data.transfer.is_discovering();
            let snake = anim
                && pose.open > 0.02
                && data.status.active().is_some_and(|p| {
                    matches!(
                        p.body,
                        crate::status::StatusBody::Progress {
                            style: crate::status::ProgressStyle::Snake,
                            ..
                        }
                    )
                });
            let charge = anim
                && data.charge.is_animating()
                && data.cards_visible()
                && Self::body_visible(&self.motion.borrow());
            (disc, snake, charge)
        };
        if (moving || discovery_running || status_snake_running || charge_running)
            && !self.ticking.replace(true)
        {
            let weak = Rc::downgrade(self);
            let previous = Cell::new(None);
            let settled = Cell::new(false);
            let send_moved = Cell::new(true);
            let started = glib::monotonic_time();
            self.canvas.add_tick_callback(move |_, clock| {
                let Some(island) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                let now = clock.frame_time();
                let dt = match previous.replace(Some(now)) {
                    Some(prev) if now > prev => {
                        ((now - prev) as f64 / 1_000_000.0).min(MAX_TICK_DT)
                    }
                    None if now > started => {
                        ((now - started) as f64 / 1_000_000.0).clamp(1.0 / 240.0, MAX_TICK_DT)
                    }
                    _ => 1.0 / 120.0,
                };
                let animate = island.flags.get().animate;
                let (mut still_moving, visible, body_visible) = {
                    let mut motion = island.motion.borrow_mut();
                    let moving = motion.advance(dt, animate);
                    (moving, Self::is_visible(&motion), Self::body_visible(&motion))
                };
                let charge_moving = {
                    let mut data = island.edit(&[]);
                    let transfer = data.transfer.advance(dt, animate, visible, body_visible);
                    let tray = data.tray.advance(dt, animate);
                    // A step that comes to rest still changed something, so count it as well.
                    if send_moved.replace(transfer) || transfer {
                        data.changes.mark(Card::Send);
                    }
                    still_moving |= transfer | tray | data.status.advance(dt, animate, visible);
                    let flowing = body_visible && data.cards_visible() && data.charge.is_animating();
                    if flowing {
                        data.changes.mark_meter();
                    }
                    flowing && data.charge.advance(dt)
                };
                island.notify_slot_if_changed();

                if let Some(pos) = island.pointer_pos.get() {
                    let inside = island.pos_inside_pose(pos);
                    let hit = island.hit_control(pos);
                    island.sync_cursor(island.is_clickable(hit));
                    still_moving |= island.motion.borrow_mut().set_hovered(inside, hit, animate);
                }

                let (bridge_top, pose) = {
                    let m = island.motion.borrow();
                    (m.is_expanded() && !m.is_under_minimized_peer(), m.pose())
                };
                island.update_input_shape(bridge_top, pose);
                // The charge meter can flow for hours. Once everything else has drawn its last
                // frame, repaint only the meter instead of the whole menu.
                if still_moving || !settled.replace(!still_moving) {
                    island.queue_island_draw();
                } else {
                    island.queue_meter_draw();
                }

                if still_moving || charge_moving {
                    glib::ControlFlow::Continue
                } else {
                    island.ticking.set(false);
                    glib::ControlFlow::Break
                }
            });
        }
    }

    fn draw(&self, canvas: &gtk::DrawingArea, cr: &Context) {
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        let _ = cr.paint();
        cr.set_operator(cairo::Operator::Over);

        let flags = self.flags.get();
        let blur_wanted = flags.blur_enabled;
        let mut blur_slot = self.blur.borrow_mut();
        match (blur_wanted, blur_slot.as_ref()) {
            (false, Some(Some(_))) | (true, Some(None)) => {
                *blur_slot = None;
            }
            _ => {}
        }
        let effect = blur_slot
            .get_or_insert_with(|| {
                if blur_wanted {
                    Blur::attach(&self.window)
                } else {
                    None
                }
            })
            .as_mut();
        let blur_available = effect.as_deref().is_some_and(Blur::available);

        let motion = self.motion.borrow();
        let pose = motion.pose();
        let surface_w = canvas.allocated_width().max(1);
        let surface_h = canvas.allocated_height().max(1);
        let scale = self.eff_scale.get();
        let drawn_rect = Self::painted_widget_rect(&motion, surface_w, surface_h, scale);
        LAST_DRAWN_RECTS.with(|cell| {
            cell.borrow_mut().insert(canvas.as_ptr() as usize, drawn_rect);
        });

        if let Some(effect) = effect {
            if flags.blur_enabled && pose.open > 0.02 && motion.lift() > 0.0 {
                effect.update_with_scratch(|scratch| {
                    append_moving_blur(&motion, scratch, surface_w, scale);
                });
            } else if flags.blur_enabled && pose.open > 0.02 {
                let cx = f64::from(surface_w) * 0.5 + pose.x_offset * scale;
                let w = pose.width * scale;
                let h = pose.height * scale;
                let r = (pose.radius * scale).min(w * 0.5).min(h * 0.5);
                let cy = pose.top_y * scale + h * 0.5;
                effect.update_clamped_rounded_rect(cx, cy, w, h, r, surface_w);
            } else {
                effect.clear();
            }
        }

        if pose.open <= 0.002 {
            return;
        }

        let palette = self.palette.get();
        let material = Material {
            translucency: flags.translucency,
            compositor_blur: blur_available,
            high_contrast: flags.high_contrast,
        };
        let data = self.data.borrow();
        let font = self.font_family.borrow();
        let frame = Frame {
            scale,
            screen_center_x: (f64::from(surface_w) / scale) * 0.5,
            data: &data,
            motion: &motion,
            pinned: self.pinned.get(),
            palette: &palette,
            material,
            font: &font,
        };
        let meter_only = resting_meter(&motion, &data, &palette, &font, surface_w, scale)
            .filter(|(_, area)| clip_is_within(cr, *area))
            .map(|(bar, _)| bar);

        let _ = (|| -> Result<(), cairo::Error> {
            cr.save()?;
            configure_crisp_context(cr);
            cr.scale(scale, scale);

            if let Some(bar) = &meter_only {
                frame.paint_shell(cr)?;
                repaint_meter(cr, bar, &data.charge, &palette, material)?;
            } else {
                let mut cards = self.cards.borrow_mut();
                frame.paint(cr, &mut cards)?;
                if motion.lift() == 0.0 && pose.open >= 1.0 && !motion.is_expanded() {
                    cards.warm(cr, &frame)?;
                }
            }
            cr.restore()
        })();

        if let Some(ack) = self.pending_reveal_ack.borrow_mut().take() {
            let display = self.window.display();
            glib::idle_add_local_once(move || {
                display.flush();
                ack.send();
            });
        }
    }
}

fn clip_is_within(cr: &Context, (x0, y0, x1, y1): (i32, i32, i32, i32)) -> bool {
    cr.clip_extents().is_ok_and(|(left, top, right, bottom)| {
        left >= f64::from(x0)
            && top >= f64::from(y0)
            && right <= f64::from(x1)
            && bottom <= f64::from(y1)
    })
}

/// Where the battery card rests in the open menu, or nothing while the menu is still moving.
fn resting_battery_card(
    motion: &Motion,
    data: &IslandData,
    surface_w: i32,
    scale: f64,
) -> Option<Rect> {
    let pose = motion.pose();
    let at_rest = pose.open >= 1.0
        && motion.lift() == 0.0
        && motion.handoff_content_alpha() >= 1.0
        && motion.expanded_body_alpha() >= 1.0
        && data.tray.menu_blend.value <= 0.0
        && data.transfer.menu_blend.value <= 0.0;
    at_rest.then(|| {
        let (w, h) = motion.unscaled_size();
        let card = bento_rects().battery;
        Rect {
            x: f64::from(surface_w) / scale * 0.5 + pose.x_offset - w * 0.5 + card.x,
            y: pose.top_y + pose.height * 0.5 - h * 0.5 + card.y,
            ..card
        }
    })
}

/// Widget pixels covering a rectangle in logical units, as left, top, right and bottom.
fn widget_area((x, y, w, h): (f64, f64, f64, f64), scale: f64) -> (i32, i32, i32, i32) {
    (
        (x * scale).floor() as i32,
        (y * scale).floor() as i32,
        ((x + w) * scale).ceil() as i32,
        ((y + h) * scale).ceil() as i32,
    )
}

/// The resting charge meter and the widget pixels it can touch.
fn resting_meter(
    motion: &Motion,
    data: &IslandData,
    palette: &Palette,
    font_family: &str,
    surface_w: i32,
    scale: f64,
) -> Option<(SilkBar, (i32, i32, i32, i32))> {
    let card = resting_battery_card(motion, data, surface_w, scale)?;
    let bar = charge_meter(
        card,
        &data.system.battery,
        data.battery_pct_w,
        palette,
        font_family,
        1.0,
    );
    Some((bar, widget_area(bar.bounds(), scale)))
}

/// Repaint a clipped meter over the freshly drawn shell. Only the battery card lies between them.
fn repaint_meter(
    cr: &Context,
    bar: &SilkBar,
    charge: &SilkMotion,
    palette: &Palette,
    material: Material,
) -> Result<(), cairo::Error> {
    battery_card_fill(cr, palette, material, 1.0);
    cr.paint()?;
    bar.draw(cr, charge)
}

struct BentoRects {
    send: Rect,
    wifi: Rect,
    bluetooth: Rect,
    caffeine: Rect,
    notifications: Rect,
    clipboard: Rect,
    battery: Rect,
}

fn bento_rects() -> BentoRects {
    let hero_w = (INNER_W - CARD_GAP) * 0.5;
    let action_w = (INNER_W - CARD_GAP * 2.0) / 3.0;
    BentoRects {
        send: Rect {
            x: SIDE_PAD,
            y: SEND_Y,
            w: INNER_W,
            h: SEND_H,
        },
        wifi: Rect {
            x: SIDE_PAD,
            y: ROW1_Y,
            w: hero_w,
            h: ROW1_H,
        },
        bluetooth: Rect {
            x: SIDE_PAD + hero_w + CARD_GAP,
            y: ROW1_Y,
            w: hero_w,
            h: ROW1_H,
        },
        caffeine: Rect {
            x: SIDE_PAD,
            y: ROW2_Y,
            w: action_w,
            h: ROW2_H,
        },
        notifications: Rect {
            x: SIDE_PAD + action_w + CARD_GAP,
            y: ROW2_Y,
            w: action_w,
            h: ROW2_H,
        },
        clipboard: Rect {
            x: SIDE_PAD + (action_w + CARD_GAP) * 2.0,
            y: ROW2_Y,
            w: action_w,
            h: ROW2_H,
        },
        battery: Rect {
            x: SIDE_PAD,
            y: ROW3_Y,
            w: INNER_W,
            h: ROW3_H,
        },
    }
}

fn pin_button_rect(shell_w: f64) -> Rect {
    Rect {
        x: (shell_w - SIDE_PAD - PIN_BTN_SIZE).max(PIN_BTN_X),
        y: PIN_BTN_Y,
        w: PIN_BTN_SIZE,
        h: PIN_BTN_SIZE,
    }
}

fn power_button_rect(shell_w: f64) -> Rect {
    let pin = pin_button_rect(shell_w);
    Rect {
        x: pin.x - HEADER_BTN_GAP - PIN_BTN_SIZE,
        y: pin.y,
        w: PIN_BTN_SIZE,
        h: PIN_BTN_SIZE,
    }
}

fn visible_workspaces(ws: &WorkspaceState) -> Vec<i32> {
    if ws.ids.len() <= MAX_VISIBLE_DOTS {
        return ws.ids.clone();
    }
    let active_pos = ws.active_index().unwrap_or(0);
    let half = MAX_VISIBLE_DOTS / 2;
    let start = active_pos
        .saturating_sub(half)
        .min(ws.ids.len().saturating_sub(MAX_VISIBLE_DOTS));
    ws.ids[start..start + MAX_VISIBLE_DOTS].to_vec()
}

#[cfg(test)]
fn visible_active_index(ws: &WorkspaceState) -> usize {
    let vis = visible_workspaces(ws);
    vis.iter().position(|&id| id == ws.active).unwrap_or(0)
}

fn workspace_capsule_rect_for_width(w: f64, expand_t: f64) -> Rect {
    Rect {
        x: lerp(6.0, SIDE_PAD, expand_t),
        y: lerp(6.0, 10.0, expand_t),
        w: w.max(38.0),
        h: lerp(38.0, 34.0, expand_t),
    }
}

#[cfg(test)]
fn workspace_capsule_rect(dot_count: usize, expand_t: f64) -> Rect {
    workspace_capsule_rect_for_width(workspace_capsule_width(dot_count), expand_t)
}

fn compute_clock_pill_width(clock_only_w: f64, caffeine_active: bool) -> f64 {
    let caff_extra = if caffeine_active {
        CAFFEINE_MINI_EXTRA_W
    } else {
        0.0
    };
    (18.0 + clock_only_w + caff_extra + 18.0).clamp(CIRCLE_SIZE + 28.0, EXPANDED_WIDTH - 12.0)
}

fn compact_pill_width(data: &IslandData, font: &str) -> f64 {
    if data.transfer.active().is_some_and(|t| t.pending) {
        return data
            .transfer
            .pill_width(font, data.clock_only_w, data.caffeine_active);
    }
    if let Some(status_w) = data.status.pill_width(font) {
        return status_w;
    }
    data.transfer
        .pill_width(font, data.clock_only_w, data.caffeine_active)
}

fn compute_ws_pill_width(dot_count: usize, clock_slot_w: f64, caffeine_active: bool) -> f64 {
    let ws_w = workspace_capsule_width(dot_count);
    let caff_extra = if caffeine_active {
        CAFFEINE_MINI_EXTRA_W
    } else {
        0.0
    };
    (6.0 + ws_w + 12.0 + clock_slot_w + caff_extra + 16.0)
        .clamp(CIRCLE_SIZE + 40.0, EXPANDED_WIDTH - 12.0)
}

#[derive(Clone, Copy, Debug)]
struct HeaderAlphas {
    ws_capsule_vis: f64,
    transfer: f64,
    status: f64,
    clock: f64,
    ws_label: f64,
    compact_caff: f64,
}

/// Computes non-overlapping, staggered header layer opacities across compact status/transfer
/// overlays, the resting/expanded clock, and the workspace-switch indicator.
fn compute_header_alphas(
    raw_transfer_blend: f64,
    raw_status_blend: f64,
    pending_transfer: bool,
    expand_t: f64,
    ws_vis: f64,
    flash: f64,
) -> HeaderAlphas {
    let tb = raw_transfer_blend.clamp(0.0, 1.0);
    let sb = raw_status_blend.clamp(0.0, 1.0);
    let (transfer_blend, status_blend) = if pending_transfer {
        (tb, sb * (1.0 - tb))
    } else {
        (tb * (1.0 - sb), sb)
    };
    let overlay_blend = (transfer_blend + status_blend).clamp(0.0, 1.0);

    // Compact overlay clears before workspace dots/expanded header appear (`ws_vis`: 0.00..0.36)
    // and fades in only after resting clock clears (`overlay_blend`: 0.46..0.90).
    let overlay_fade_in = smoothstep(0.46, 0.90, overlay_blend);
    let overlay_vs_ws = 1.0 - smoothstep(0.0, 0.36, ws_vis);
    let overlay_vis = overlay_fade_in * overlay_vs_ws;
    let (transfer, status) = if overlay_blend > 1e-6 {
        (
            overlay_vis * (transfer_blend / overlay_blend),
            overlay_vis * (status_blend / overlay_blend),
        )
    } else {
        (0.0, 0.0)
    };

    // Workspace dots wait for the compact 38x38 badge to clear when an overlay is active,
    // and stay identical to `ws_vis` during normal clock <-> workspace/expanded transitions.
    let ws_capsule_vis = lerp(ws_vis, smoothstep(0.44, 0.88, ws_vis), overlay_blend);

    // Clock clears before compact overlays enter (`overlay_blend`: 0.00..0.40), reappears in the
    // expanded header only after the overlay clears (`expand_t`: 0.46..0.90), and clears during
    // workspace-switch flashes (`flash`: 0.00..0.65).
    let clock_vs_overlay =
        (1.0 - smoothstep(0.0, 0.40, overlay_blend)).max(smoothstep(0.46, 0.90, expand_t));
    let clock = clock_vs_overlay * (1.0 - smoothstep(0.0, 0.65, flash));

    // "Workspace N" label waits for the compact overlay to clear when switching mid-overlay.
    let ws_label = lerp(
        smoothstep(0.25, 0.92, flash),
        smoothstep(0.44, 0.92, flash),
        overlay_blend,
    );

    // Mini coffee glyph tracks the resting clock and workspace-switch label without overlapping
    // compact overlays.
    let compact_caff =
        (1.0 - smoothstep(0.0, 0.40, overlay_blend)).max(smoothstep(0.44, 0.92, flash));

    HeaderAlphas {
        ws_capsule_vis,
        transfer,
        status,
        clock,
        ws_label,
        compact_caff,
    }
}

/// The active workspace's dot on its way to another one: a single stretched drop that grows
/// thinner as it grows longer. Light falls on the drop itself, without a second outline.
#[allow(clippy::too_many_arguments)]
fn draw_travelling_drop(
    cr: &Context,
    x: f64,
    y: f64,
    half: f64,
    radius: f64,
    lift: f64,
    accent: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let core = radius * (radius / half.max(radius)).powf(0.34);
    rounded_rect(cr, x - half, y - core, half * 2.0, core * 2.0, core);
    color(cr, accent, alpha);
    cr.fill()?;
    let outline = Outline::Box {
        cx: x,
        cy: y,
        width: half * 2.0,
        height: core * 2.0,
        radius: core,
    };
    let look = Bead {
        tint: accent,
        tint_alpha: 0.0,
        zoom: 1.0,
        gloss: SOFT_GLOSS,
        bevel: core * 0.85,
        lift,
        opacity: alpha,
    };
    lens::bead(cr, &outline, (x, y), look)
}

#[allow(clippy::too_many_arguments)]
fn draw_header(
    cr: &Context,
    shell_left: f64,
    shell_top: f64,
    shell_w: f64,
    data: &IslandData,
    motion: &Motion,
    pinned: bool,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let t = motion.expand_blend();
    let ws_vis = motion.ws_strip_visibility();
    let flash = motion.ws_flash_blend();
    let pending_transfer = data
        .transfer
        .shown
        .as_ref()
        .is_some_and(|t| t.pending)
        && data.transfer.blend.goal > 0.0;
    let alphas = compute_header_alphas(
        data.transfer.blend.value,
        data.status.blend.value,
        pending_transfer,
        t,
        ws_vis,
        flash,
    );
    let local_cap = workspace_capsule_rect_for_width(motion.ws_capsule_width(), t);
    let cap_base = Rect {
        x: shell_left + local_cap.x,
        y: shell_top + local_cap.y,
        w: local_cap.w,
        h: local_cap.h,
    };
    let cap_r = lerp(19.0, 12.0, t);

    // 1. Left Workspace Circles capsule (○ ● ○ ○ — hidden at rest, revealed on switch or expand).
    let ws_alpha = alpha * alphas.ws_capsule_vis;
    if ws_alpha > 0.005 {
        let cap = Rect {
            x: cap_base.x + (1.0 - alphas.ws_capsule_vis) * -6.0,
            ..cap_base
        };
        rounded_rect(cr, cap.x, cap.y, cap.w, cap.h, cap_r);
        color(cr, palette.recessed_fill(), 0.78 * ws_alpha);
        cr.fill_preserve()?;
        let border_col = lerp_rgb(
            palette.capsule_border,
            palette.accent_action,
            0.34 * motion.ws_flash_blend(),
        );
        color(
            cr,
            border_col,
            (if material.high_contrast {
                0.90
            } else {
                0.26 + 0.20 * motion.ws_flash_blend()
            }) * ws_alpha,
        );
        cr.set_line_width(if material.high_contrast { 1.4 } else { 0.95 });
        cr.stroke()?;

        // Clip dots to the rounded capsule interior so newly created / exiting desktop dots
        // emerge smoothly from the right or left rim without spilling past the border.
        cr.save()?;
        rounded_rect(
            cr,
            cap.x + 1.0,
            cap.y + 1.0,
            (cap.w - 2.0).max(1.0),
            (cap.h - 2.0).max(1.0),
            (cap_r - 1.0).max(0.0),
        );
        cr.clip();

        let active_local_x = motion.active_dot_x();
        let (stretch, dot_lift) = motion.active_dot_glide();
        let dot_cy = cap.y + cap.h * 0.5;
        let inactive_stroke = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.18);

        for dot in motion.ws_dots() {
            let p = smoothstep(0.0, 1.0, dot.presence);
            if p <= 0.005 {
                continue;
            }
            let dx = cap.x + dot.local_x;
            let ctrl = dot.visible_index.map(ControlId::Workspace);
            let hovered = ctrl.is_some() && motion.hovered_control() == ctrl;
            let press = ctrl.map_or(0.0, |c| motion.press_depth(c));
            // A stretched drop hides every circle it covers, not only the one at its middle.
            let covered = if dot_lift > 0.0 { stretch } else { 0.0 };
            let dist_to_active =
                ((dot.local_x - active_local_x).abs() - covered).max(0.0) / WS_DOT_STEP;
            let hollow_vis = smoothstep(0.12, 0.55, dist_to_active);

            if hollow_vis > 0.01 {
                let scale = lerp(0.60, 1.0, p);
                let r = (WS_DOT_RADIUS - 0.35)
                    * scale
                    * lerp(if hovered { 1.08 } else { 1.0 }, 0.88, press);
                cr.new_sub_path();
                cr.arc(dx, dot_cy, r, 0.0, TAU);
                let ring_col = if hovered {
                    palette.text_primary
                } else {
                    inactive_stroke
                };
                color(
                    cr,
                    ring_col,
                    (if hovered { 0.85 } else { 0.62 }) * hollow_vis * p * ws_alpha,
                );
                cr.set_line_width(1.75);
                cr.stroke()?;
            }
        }

        // Smooth gliding filled active circle on top (single cohesive ReLib accent_action).
        let active_x = cap.x + active_local_x;
        let active_r = WS_DOT_RADIUS + 0.35 + 0.40 * motion.ws_flash_blend();
        if dot_lift > 0.0 {
            let half = (active_r + stretch).max(2.0);
            lens::buffered(cr, (cap.x, cap.y, cap.w, cap.h), |cr| {
                draw_travelling_drop(
                    cr, active_x, dot_cy, half, active_r, dot_lift, palette.accent_action, ws_alpha,
                )
            })?;
        } else {
            cr.new_sub_path();
            cr.arc(active_x, dot_cy, active_r, 0.0, TAU);
            color(cr, palette.accent_action, ws_alpha);
            cr.fill()?;
        }
        cr.restore()?;
    }

    // 2. Clock slot — optically centered (both horizontally and vertically by glyph ink extents)
    // in the resting minimized pill, gliding beside workspace circles on switch or expand.
    let right_alpha = alpha * motion.right_content_alpha();
    if right_alpha <= 0.004 {
        return Ok(());
    }

    let header_cy = cap_base.y + cap_base.h * 0.5;
    let clock_layout = cached_simple_layout(
        cr,
        font_family,
        15.5,
        Weight::Semibold,
        &data.clock_text,
        true,
    );
    let (clock_ink, clock_logical) = clock_layout.extents();
    let pango_scale = f64::from(SCALE);
    let ink_x = f64::from(clock_ink.x()) / pango_scale;
    let ink_y = f64::from(clock_ink.y()) / pango_scale;
    let ink_w = if clock_ink.width() > 0 {
        f64::from(clock_ink.width()) / pango_scale
    } else {
        f64::from(clock_logical.width()) / pango_scale
    };
    let ink_h = if clock_ink.height() > 0 {
        f64::from(clock_ink.height()) / pango_scale
    } else {
        f64::from(clock_logical.height()) / pango_scale
    };

    let compact_caff_weight = motion.caffeine_blend() * (1.0 - smoothstep(0.0, 0.45, t));
    // Scaled mini coffee icon (0.68x) spans ~11.5px visually, with a 7.0px optical gap after text.
    const MINI_CAFF_GAP: f64 = 7.0;
    const MINI_CAFF_LEFT_EXTENT: f64 = 5.4;
    const MINI_CAFF_VISUAL_W: f64 = 11.5;
    let caff_visual_extra = (MINI_CAFF_GAP + MINI_CAFF_VISUAL_W) * compact_caff_weight;

    let centered_ink_left = shell_left + (shell_w - (ink_w + caff_visual_extra)) * 0.5;
    let beside_ws_ink_left = cap_base.x + cap_base.w + 12.0;
    let clock_ink_left = lerp(centered_ink_left, beside_ws_ink_left, ws_vis);

    let dir = motion.ws_flash_dir();
    let clip_w = lerp(ink_w, data.ws_label_w, flash).max(ink_w);

    let clip_left = if ws_vis > 0.01 {
        clock_ink_left.min(cap_base.x + cap_base.w + 6.0) - 4.0
    } else {
        clock_ink_left - 4.0
    };
    let clip_right = if ws_vis > 0.01 && t < 0.99 {
        (clock_ink_left + clip_w + 4.0).max(shell_left + shell_w - 6.0)
    } else {
        clock_ink_left + clip_w + 4.0
    };

    if let Some(state) = data
        .transfer
        .shown
        .as_ref()
        .filter(|_| alphas.transfer > 0.004)
    {
        transfer::draw_compact(
            cr,
            shell_left,
            shell_top,
            header_cy,
            &data.transfer,
            state,
            palette,
            material,
            font_family,
            right_alpha * alphas.transfer,
        )?;
    }
    if let Some(pill) = data
        .status
        .shown
        .as_ref()
        .filter(|_| alphas.status > 0.004)
    {
        status_pill::draw_compact(
            cr,
            shell_left,
            shell_top,
            header_cy,
            &data.status,
            pill,
            palette,
            material,
            font_family,
            right_alpha * alphas.status,
        )?;
    }
    cr.save()?;
    cr.rectangle(
        clip_left,
        header_cy - 16.0,
        (clip_right - clip_left).max(1.0),
        32.0,
    );
    cr.clip();

    // Clock face (`21:05`, tabular-nums, optically centered by ink extents)
    let clock_alpha = alphas.clock * right_alpha;
    if clock_alpha > 0.004 {
        let dy = -dir * 9.0 * flash;
        let draw_x = clock_ink_left - ink_x;
        let draw_y = header_cy - (ink_y + ink_h * 0.5) + dy;
        show_layout_with_shadow(
            cr,
            &clock_layout,
            draw_x,
            draw_y,
            palette.text_primary,
            palette.text_shadow,
            clock_alpha,
        );
    }

    // Workspace number replacement (`Workspace 4` — number ONLY appears here as a replacement to the clock)
    let ws_alpha = right_alpha * alphas.ws_label;
    let mut ws_content_right: Option<f64> = None;
    if ws_alpha > 0.004 {
        let pulse_inv = (1.0 - motion.ws_pulse()).clamp(0.0, 1.0);
        let dy = dir * 9.0 * (1.0 - flash) + dir * 6.0 * pulse_inv * pulse_inv;
        let ws_num = motion.ws_flash_number().to_string();

        let prefix_layout =
            cached_simple_layout(cr, font_family, 12.0, Weight::Semibold, "Workspace", false);
        let (p_ink, p_log) = prefix_layout.extents();
        let p_ink_x = f64::from(p_ink.x()) / pango_scale;
        let p_ink_w = if p_ink.width() > 0 {
            f64::from(p_ink.width()) / pango_scale
        } else {
            f64::from(p_log.width()) / pango_scale
        };
        let p_base = f64::from(prefix_layout.baseline()) / pango_scale;

        let num_layout = cached_simple_layout(cr, font_family, 15.5, Weight::Bold, &ws_num, true);
        let (n_ink, n_log) = num_layout.extents();
        let n_ink_x = f64::from(n_ink.x()) / pango_scale;
        let n_ink_y = f64::from(n_ink.y()) / pango_scale;
        let n_ink_w = if n_ink.width() > 0 {
            f64::from(n_ink.width()) / pango_scale
        } else {
            f64::from(n_log.width()) / pango_scale
        };
        let n_ink_h = if n_ink.height() > 0 {
            f64::from(n_ink.height()) / pango_scale
        } else {
            f64::from(n_log.height()) / pango_scale
        };
        let n_base = f64::from(num_layout.baseline()) / pango_scale;

        // Center the live "Workspace N" (+ compact coffee glyph if active) inside the right pill slot.
        let ws_total_w = p_ink_w + 5.0 + n_ink_w;
        let slot_left = cap_base.x + cap_base.w + 10.0;
        let slot_right = shell_left + shell_w - 10.0;
        let centered_ws_x =
            (slot_left + ((slot_right - slot_left) - (ws_total_w + caff_visual_extra)) * 0.5)
                .max(cap_base.x + cap_base.w + 8.0);
        let ws_start_x = lerp(centered_ws_x, beside_ws_ink_left, t);
        ws_content_right = Some(ws_start_x + ws_total_w);

        // Center the digit ink optically on header_cy and lock "Workspace" to the exact same baseline.
        let num_draw_y = header_cy - (n_ink_y + n_ink_h * 0.5) + dy;
        let baseline_y = num_draw_y + n_base;
        let prefix_draw_x = ws_start_x - p_ink_x;
        let prefix_draw_y = baseline_y - p_base;
        let num_draw_x = ws_start_x + p_ink_w + 5.0 - n_ink_x;

        show_layout_with_shadow(
            cr,
            &prefix_layout,
            prefix_draw_x,
            prefix_draw_y,
            palette.text_suggestion,
            palette.text_shadow,
            ws_alpha * 0.88,
        );
        show_layout_with_shadow(
            cr,
            &num_layout,
            num_draw_x,
            num_draw_y,
            palette.accent_action,
            palette.text_shadow,
            ws_alpha,
        );
    }
    cr.restore()?;

    // Clean, unmistakable mini coffee glyph in compact pill ONLY when Caffeinator is active.
    let compact_caff_alpha = alphas.compact_caff * right_alpha * compact_caff_weight;
    if compact_caff_alpha > 0.01 {
        let ws_right = ws_content_right.unwrap_or(clock_ink_left + data.ws_label_w);
        let content_right = lerp(clock_ink_left + ink_w, ws_right, flash);
        let icon_x = content_right + MINI_CAFF_GAP + MINI_CAFF_LEFT_EXTENT;
        let icon_y = header_cy + 0.5;
        cr.save()?;
        cr.translate(icon_x, icon_y);
        cr.scale(0.68, 0.68);
        draw_coffee_icon(
            cr,
            0.0,
            0.0,
            true,
            1.0,
            palette.accent_action,
            compact_caff_alpha,
        )?;
        cr.restore()?;
    }

    // 3. Expanded-only right header chrome: Date (close to clock, optically centered on header_cy) + Power & Pin buttons.
    let extra_alpha = right_alpha * motion.expanded_body_alpha();
    if extra_alpha > 0.004 {
        let local_pin = pin_button_rect(shell_w);
        let pin_rect = Rect {
            x: shell_left + local_pin.x,
            y: shell_top + local_pin.y,
            w: local_pin.w,
            h: local_pin.h,
        };
        let local_power = power_button_rect(shell_w);
        let power_rect = Rect {
            x: shell_left + local_power.x,
            y: shell_top + local_power.y,
            w: local_power.w,
            h: local_power.h,
        };

        let power_err = data
            .inline_error
            .as_ref()
            .filter(|(c, _)| *c == ControlId::Power)
            .map(|(_, msg)| msg.as_str());
        let date_alpha = extra_alpha
            * if power_err.is_some() { 0.96 } else { 0.88 }
            * (1.0 - smoothstep(0.0, 0.45, flash));
        let date_x = clock_ink_left + ink_w + 10.0;
        let date_w = power_rect.x - 8.0 - date_x;
        if date_w >= 38.0 && date_alpha > 0.004 {
            draw_text_optical_y(
                cr,
                font_family,
                11.5,
                if power_err.is_some() {
                    Weight::Semibold
                } else {
                    Weight::Normal
                },
                power_err.unwrap_or(&data.date_text),
                date_x,
                header_cy,
                date_w,
                Alignment::Left,
                true,
                false,
                if power_err.is_some() {
                    palette.accent_windows
                } else {
                    palette.text_suggestion
                },
                palette.text_shadow,
                date_alpha,
            )?;
        }

        draw_power_button(
            cr,
            power_rect,
            motion.control_focus(ControlId::Power),
            motion.press_depth(ControlId::Power),
            palette,
            material.high_contrast,
            extra_alpha,
        )?;

        draw_pin_button(
            cr,
            pin_rect,
            pinned,
            motion.control_focus(ControlId::Pin),
            motion.press_depth(ControlId::Pin),
            palette,
            material.high_contrast,
            extra_alpha,
        )?;
    }

    Ok(())
}

#[derive(Clone, Copy)]
struct HeroWellProgress {
    fraction: Option<f64>,
    state_color: Rgb,
    charging: bool,
    tint_subtitle: bool,
}

#[allow(clippy::too_many_arguments)]
fn draw_hero_card(
    cr: &Context,
    rect: Rect,
    title: &str,
    subtitle: &str,
    is_error: bool,
    active: bool,
    accent: Rgb,
    hover: f64,
    press: f64,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
    draw_icon: impl FnOnce(&Context, f64, f64, Rgb, f64) -> Result<(), cairo::Error>,
) -> Result<(), cairo::Error> {
    draw_hero_card_inner(
        cr,
        rect,
        title,
        subtitle,
        is_error,
        active,
        accent,
        None,
        hover,
        press,
        palette,
        material,
        font_family,
        alpha,
        draw_icon,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_hero_card_inner(
    cr: &Context,
    rect: Rect,
    title: &str,
    subtitle: &str,
    is_error: bool,
    active: bool,
    accent: Rgb,
    well_progress: Option<HeroWellProgress>,
    hover: f64,
    press: f64,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
    draw_icon: impl FnOnce(&Context, f64, f64, Rgb, f64) -> Result<(), cairo::Error>,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.97, press), press_scale(0.97, press));
        cr.translate(-cx, -cy);
    }

    // Restrained semantic tint on outer card surface (55% blend toward state color when charging/low).
    let card_accent = match well_progress {
        Some(wp) if active => lerp_rgb(accent, wp.state_color, 0.55),
        _ => accent,
    };

    rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 16.0);
    let base_fill = lerp_rgb(palette.recessed_fill(), palette.capsule_top, 0.35 * hover);
    color(cr, base_fill, material.control_opacity(0.46, 0.80) * alpha);
    cr.fill_preserve()?;
    if active {
        color(cr, card_accent, (0.11 + 0.06 * hover) * alpha);
        cr.fill_preserve()?;
    }
    let stroke_col = if is_error {
        palette.accent_windows
    } else if active {
        lerp_rgb(card_accent, palette.text_primary, 0.22 * hover)
    } else {
        lerp_rgb(palette.capsule_border, palette.text_primary, 0.20 * hover)
    };
    let stroke_alpha = if material.high_contrast {
        0.95
    } else if is_error {
        0.70
    } else if active {
        0.34 + 0.20 * hover
    } else {
        0.20 + 0.18 * hover
    };
    color(cr, stroke_col, stroke_alpha * alpha);
    cr.set_line_width(if material.high_contrast { 1.4 } else { 1.0 });
    cr.stroke()?;

    // Left icon well
    let well = Rect {
        x: rect.x + 12.0,
        y: rect.y + (rect.h - 36.0) * 0.5,
        w: 36.0,
        h: 36.0,
    };
    let well_accent = well_progress.map_or(accent, |wp| wp.state_color);
    rounded_rect(cr, well.x, well.y, well.w, well.h, 11.0);
    if active {
        let base_well_alpha = if well_progress.is_some_and(|wp| wp.fraction.is_some()) {
            0.17
        } else {
            0.20
        };
        color(cr, well_accent, (base_well_alpha + 0.06 * hover) * alpha);
    } else {
        color(cr, palette.divider, (0.09 + 0.05 * hover) * alpha);
    }
    cr.fill()?;

    // Optional clockwise rounded-rectangle perimeter progress frame around the 36x36 well.
    if active
        && let Some(wp) = well_progress
        && let Some(frac) = wp.fraction
    {
        let sw = if material.high_contrast { 2.4 } else { 2.15 };
        let inset = sw * 0.5;
        let fw = well.w - sw;
        let fh = well.h - sw;
        let fr = (11.0 - inset).max(1.0);

        rounded_rect(cr, well.x + inset, well.y + inset, fw, fh, fr);
        color(
            cr,
            palette.divider,
            (if material.high_contrast { 0.36 } else { 0.16 }) * alpha,
        );
        cr.set_line_width(if material.high_contrast { 2.1 } else { 1.9 });
        cr.stroke()?;

        stroke_rounded_rect_progress(
            cr,
            well.x + inset,
            well.y + inset,
            fw,
            fh,
            fr,
            frac,
            wp.state_color,
            sw,
            0.96 * alpha,
        )?;
    }

    let (wcx, wcy) = well.center();
    let framed = active && well_progress.is_some_and(|wp| wp.fraction.is_some());
    if framed {
        cr.save()?;
        cr.translate(wcx, wcy);
        cr.scale(0.94, 0.94);
        draw_icon(cr, 0.0, 0.0, well_accent, alpha)?;
        cr.restore()?;
    } else {
        draw_icon(
            cr,
            wcx,
            wcy,
            if active {
                well_accent
            } else {
                palette.text_suggestion
            },
            alpha,
        )?;
    }

    // Subtle micro charging bolt perched cleanly on bottom-right corner of the well frame.
    if active && let Some(wp) = well_progress && wp.charging {
        draw_mini_charging_bolt_badge(
            cr,
            well.x + well.w - 1.5,
            well.y + well.h - 1.5,
            wp.state_color,
            palette.recessed_fill(),
            5.2,
            alpha,
        )?;
    }

    // Copy + right chevron (tabular-nums for percentages/frequencies)
    let text_x = well.x + well.w + 10.0;
    let chev_x = rect.x + rect.w - 13.0;
    let text_w = (chev_x - 8.0 - text_x).max(24.0);
    draw_text_optical_y(
        cr,
        font_family,
        12.5,
        Weight::Semibold,
        title,
        text_x,
        cy - 9.0,
        text_w,
        Alignment::Left,
        true,
        false,
        palette.text_primary,
        palette.text_shadow,
        alpha,
    )?;
    let sub_col = if is_error {
        palette.accent_windows
    } else if active && let Some(wp) = well_progress && wp.tint_subtitle {
        wp.state_color
    } else {
        palette.text_suggestion
    };
    draw_text_optical_y(
        cr,
        font_family,
        10.5,
        Weight::Normal,
        subtitle,
        text_x,
        cy + 9.5,
        text_w,
        Alignment::Left,
        true,
        true,
        sub_col,
        palette.text_shadow,
        alpha * 0.90,
    )?;

    let chev_col = lerp_rgb(palette.text_suggestion, palette.text_primary, hover);
    draw_chevron(
        cr,
        chev_x + 1.5 * hover,
        cy,
        chev_col,
        (0.48 + 0.44 * hover) * alpha,
    )?;

    cr.restore()
}

/// Stroke a clockwise fraction (`0.0..=1.0`) of a rounded rectangle's perimeter starting at
/// top-center (12 o'clock) using exact analytical lines and quarter-circle arcs.
#[allow(clippy::too_many_arguments)]
fn stroke_rounded_rect_progress(
    cr: &Context,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    r: f64,
    fraction: f64,
    col: Rgb,
    stroke_w: f64,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let frac = fraction.clamp(0.0, 1.0);
    if frac <= 0.001 {
        return Ok(());
    }
    let r = r.clamp(0.0, (w * 0.5).min(h * 0.5));
    let hx = (w - 2.0 * r).max(0.0);
    let hy = (h - 2.0 * r).max(0.0);
    let arc_len = (PI * 0.5) * r;
    let total_len = 2.0 * hx + 2.0 * hy + 4.0 * arc_len;
    let mut rem = total_len * frac;

    cr.save()?;
    cr.new_path();
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(stroke_w);
    color(cr, col, alpha);

    if frac >= 0.999 {
        rounded_rect(cr, x, y, w, h, r);
        cr.stroke()?;
        cr.restore()?;
        return Ok(());
    }

    let cx = x + w * 0.5;
    cr.move_to(cx, y);

    let seg_line = |cr: &Context, rem: &mut f64, x1: f64, y1: f64, x2: f64, y2: f64| {
        if *rem <= 1e-6 {
            return;
        }
        let dx = x2 - x1;
        let dy = y2 - y1;
        let seg = dx.hypot(dy);
        if seg <= 1e-6 {
            return;
        }
        if *rem >= seg {
            cr.line_to(x2, y2);
            *rem -= seg;
        } else {
            let t = *rem / seg;
            cr.line_to(x1 + dx * t, y1 + dy * t);
            *rem = 0.0;
        }
    };

    let seg_arc = |cr: &Context, rem: &mut f64, acx: f64, acy: f64, a0: f64, a1: f64| {
        if *rem <= 1e-6 || r <= 1e-6 {
            return;
        }
        let seg = (a1 - a0).abs() * r;
        if *rem >= seg {
            cr.arc(acx, acy, r, a0, a1);
            *rem -= seg;
        } else {
            let t = *rem / seg;
            cr.arc(acx, acy, r, a0, a0 + (a1 - a0) * t);
            *rem = 0.0;
        }
    };

    // 1. Top-right half edge -> 2. Top-right corner -> 3. Right edge
    seg_line(cr, &mut rem, cx, y, x + w - r, y);
    seg_arc(cr, &mut rem, x + w - r, y + r, -PI * 0.5, 0.0);
    seg_line(cr, &mut rem, x + w, y + r, x + w, y + h - r);
    // 4. Bottom-right corner -> 5. Bottom edge -> 6. Bottom-left corner
    seg_arc(cr, &mut rem, x + w - r, y + h - r, 0.0, PI * 0.5);
    seg_line(cr, &mut rem, x + w - r, y + h, x + r, y + h);
    seg_arc(cr, &mut rem, x + r, y + h - r, PI * 0.5, PI);
    // 7. Left edge -> 8. Top-left corner -> 9. Top-left half edge
    seg_line(cr, &mut rem, x, y + h - r, x, y + r);
    seg_arc(cr, &mut rem, x + r, y + r, PI, PI * 1.5);
    seg_line(cr, &mut rem, x + r, y, cx, y);

    cr.stroke()?;
    cr.restore()
}

/// While it switches, the card's new state pours out of the cup behind one curved, liquid front.
#[allow(clippy::too_many_arguments)]
fn draw_caffeine_card(
    cr: &Context,
    rect: Rect,
    active: bool,
    blend: f64,
    hover: f64,
    press: f64,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let draw = |active: bool, blend: f64| {
        draw_caffeine_state(
            cr, rect, active, blend, hover, press, palette, material, font_family, alpha,
        )
    };
    if blend <= 0.004 || blend >= 0.996 {
        return draw(active, blend);
    }
    let cup = (rect.x + 21.0, rect.y + 21.0);
    let front = ((rect.w - 21.0).hypot(rect.h - 21.0) + 12.0) * blend;
    for poured in [false, true] {
        cr.save()?;
        if !poured {
            cr.set_fill_rule(cairo::FillRule::EvenOdd);
            cr.rectangle(rect.x - 4.0, rect.y - 4.0, rect.w + 8.0, rect.h + 8.0);
        }
        cr.new_sub_path();
        cr.arc(cup.0, cup.1, front, 0.0, TAU);
        cr.clip();
        cr.set_fill_rule(cairo::FillRule::Winding);
        draw(poured, f64::from(poured))?;
        cr.restore()?;
    }
    cr.save()?;
    rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 16.0);
    cr.clip();
    let look = Bead {
        tint: palette.accent_action,
        tint_alpha: 0.0,
        zoom: 1.0,
        gloss: 0.26,
        bevel: 11.0,
        lift: (PI * blend).sin().max(0.0).sqrt() * 0.9,
        opacity: alpha,
    };
    let outline = Outline::Disc { cx: cup.0, cy: cup.1, radius: front };
    lens::bead(cr, &outline, cup, look)?;
    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_caffeine_state(
    cr: &Context,
    rect: Rect,
    active: bool,
    blend: f64,
    hover: f64,
    press: f64,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let accent = palette.accent_action;
    let (cx, cy) = rect.center();
    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.96, press), press_scale(0.96, press));
        cr.translate(-cx, -cy);
    }

    rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 16.0);
    let base_fill = lerp_rgb(palette.recessed_fill(), palette.capsule_top, 0.35 * hover);
    color(cr, base_fill, material.control_opacity(0.46, 0.80) * alpha);
    cr.fill_preserve()?;
    if blend > 0.005 {
        color(cr, accent, (0.20 + 0.06 * hover) * blend * alpha);
        cr.fill_preserve()?;
    }
    let stroke_col = lerp_rgb(
        lerp_rgb(palette.capsule_border, palette.text_primary, 0.20 * hover),
        accent,
        blend,
    );
    let stroke_alpha = if material.high_contrast {
        0.95
    } else {
        lerp(0.20 + 0.18 * hover, 0.54 + 0.22 * hover, blend)
    };
    color(cr, stroke_col, stroke_alpha * alpha);
    cr.set_line_width(if material.high_contrast { 1.4 } else { 1.0 });
    cr.stroke()?;

    // Top-left static coffee cup icon (hot steaming vs cold/crossed — no idle loop)
    let icon_col = lerp_rgb(palette.text_suggestion, accent, blend);
    draw_coffee_icon(
        cr,
        rect.x + 21.0,
        rect.y + 21.0,
        active,
        blend,
        icon_col,
        alpha,
    )?;

    draw_text_optical_y(
        cr,
        font_family,
        12.0,
        Weight::Semibold,
        "Caffeinator",
        rect.x + 12.0,
        rect.y + 47.0,
        rect.w - 24.0,
        Alignment::Left,
        true,
        false,
        palette.text_primary,
        palette.text_shadow,
        alpha,
    )?;
    let sub = if active { "Awake" } else { "Off" };
    let sub_col = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.30 * blend);
    draw_text_optical_y(
        cr,
        font_family,
        10.5,
        Weight::Normal,
        sub,
        rect.x + 12.0,
        rect.y + 63.0,
        rect.w - 24.0,
        Alignment::Left,
        true,
        false,
        sub_col,
        palette.text_shadow,
        alpha * 0.90,
    )?;

    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_action_card(
    cr: &Context,
    rect: Rect,
    title: &str,
    subtitle: &str,
    is_error: bool,
    active: bool,
    badge: Option<String>,
    accent: Rgb,
    hover: f64,
    press: f64,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
    draw_icon: impl FnOnce(&Context, f64, f64, Rgb, f64) -> Result<(), cairo::Error>,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.96, press), press_scale(0.96, press));
        cr.translate(-cx, -cy);
    }

    rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 16.0);
    let base_fill = lerp_rgb(palette.recessed_fill(), palette.capsule_top, 0.35 * hover);
    color(cr, base_fill, material.control_opacity(0.46, 0.80) * alpha);
    cr.fill_preserve()?;
    if active {
        color(cr, accent, (0.11 + 0.06 * hover) * alpha);
        cr.fill_preserve()?;
    }
    let stroke_col = if is_error {
        palette.accent_windows
    } else if active {
        lerp_rgb(accent, palette.text_primary, 0.22 * hover)
    } else {
        lerp_rgb(palette.capsule_border, palette.text_primary, 0.20 * hover)
    };
    let stroke_alpha = if material.high_contrast {
        0.95
    } else if is_error {
        0.70
    } else if active {
        0.34 + 0.20 * hover
    } else {
        0.20 + 0.18 * hover
    };
    color(cr, stroke_col, stroke_alpha * alpha);
    cr.set_line_width(if material.high_contrast { 1.4 } else { 1.0 });
    cr.stroke()?;

    // Top-left icon (accent only when active, calm neutral text_suggestion otherwise)
    let icon_col = if active {
        accent
    } else {
        lerp_rgb(palette.text_suggestion, palette.text_primary, 0.35 * hover)
    };
    draw_icon(cr, rect.x + 21.0, rect.y + 21.0, icon_col, alpha)?;

    // Top-right tabular count badge pill (when unread > 0) or subtle ReCircles chevron
    if let Some(count_label) = badge {
        let bw =
            (measure_text_width(font_family, 10.0, Weight::Bold, &count_label) + 10.0).max(19.0);
        let bh = 17.5;
        let bx = rect.x + rect.w - 11.0 - bw;
        let by = rect.y + 12.0;
        rounded_rect(cr, bx, by, bw, bh, bh * 0.5);
        color(cr, accent, 0.24 * alpha);
        cr.fill()?;
        draw_text_optical_y(
            cr,
            font_family,
            10.0,
            Weight::Bold,
            &count_label,
            bx,
            by + bh * 0.5,
            bw,
            Alignment::Center,
            false,
            true,
            palette.text_primary,
            palette.text_shadow,
            alpha,
        )?;
    } else {
        let chev_col = lerp_rgb(palette.text_suggestion, palette.text_primary, hover);
        draw_chevron(
            cr,
            rect.x + rect.w - 14.0 + 1.5 * hover,
            rect.y + 21.0,
            chev_col,
            (0.45 + 0.45 * hover) * alpha,
        )?;
    }

    draw_text_optical_y(
        cr,
        font_family,
        12.0,
        Weight::Semibold,
        title,
        rect.x + 12.0,
        rect.y + 47.0,
        rect.w - 24.0,
        Alignment::Left,
        true,
        false,
        palette.text_primary,
        palette.text_shadow,
        alpha,
    )?;
    let sub_col = if is_error {
        palette.accent_windows
    } else {
        palette.text_suggestion
    };
    draw_text_optical_y(
        cr,
        font_family,
        10.5,
        Weight::Normal,
        subtitle,
        rect.x + 12.0,
        rect.y + 63.0,
        rect.w - 24.0,
        Alignment::Left,
        true,
        false,
        sub_col,
        palette.text_shadow,
        alpha * 0.88,
    )?;

    cr.restore()
}

fn power_profile_track_rect(battery_rect: Rect) -> Rect {
    Rect {
        x: battery_rect.x + SIDE_PAD,
        y: battery_rect.y + POWER_TRACK_OFFSET_Y,
        w: (battery_rect.w - SIDE_PAD * 2.0).max(1.0),
        h: POWER_TRACK_H,
    }
}

fn power_profile_segment_rect(track: Rect, count: usize, idx: usize) -> Rect {
    let n = count.max(1);
    let inner_w = (track.w - POWER_TRACK_PAD * 2.0).max(1.0);
    let seg_w = ((inner_w - POWER_SEG_GAP * (n.saturating_sub(1) as f64)) / n as f64).max(1.0);
    Rect {
        x: track.x + POWER_TRACK_PAD + idx as f64 * (seg_w + POWER_SEG_GAP),
        y: track.y + POWER_TRACK_PAD,
        w: seg_w,
        h: (track.h - POWER_TRACK_PAD * 2.0).max(1.0),
    }
}

fn hit_power_profile_switch(
    battery_rect: Rect,
    profile_count: usize,
    lx: f64,
    ly: f64,
) -> Option<ControlId> {
    if profile_count == 0 {
        return None;
    }
    let track = power_profile_track_rect(battery_rect);
    if !track.contains(lx, ly, 0.0) {
        return None;
    }
    for idx in 0..profile_count {
        if power_profile_segment_rect(track, profile_count, idx).contains(lx, ly, 1.0) {
            return Some(ControlId::PowerProfile(idx));
        }
    }
    None
}

fn draw_power_profile_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    profile: PowerProfile,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    cr.translate(cx, cy);
    cr.scale(0.66, 0.66);
    let res = match profile {
        PowerProfile::PowerSaver => status_pill::draw_leaf_icon(cr, 0.0, 0.0, col, alpha),
        PowerProfile::Balanced => status_pill::draw_balanced_icon(cr, 0.0, 0.0, col, alpha),
        PowerProfile::Performance => status_pill::draw_gauge_icon(cr, 0.0, 0.0, col, alpha),
    };
    cr.restore()?;
    res
}

#[allow(clippy::too_many_arguments)]
fn draw_power_profile_switch(
    cr: &Context,
    track: Rect,
    status: &PowerProfileStatus,
    error: Option<&str>,
    motion: &Motion,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let is_error = error.is_some();
    rounded_rect(cr, track.x, track.y, track.w, track.h, 10.0);
    color(
        cr,
        palette.recessed_fill(),
        material.control_opacity(0.42, 0.72) * alpha,
    );
    cr.fill_preserve()?;
    let border_col = if is_error {
        palette.accent_windows
    } else {
        palette.capsule_border
    };
    let border_alpha = if material.high_contrast {
        0.75
    } else if is_error {
        0.70
    } else {
        0.16
    };
    color(cr, border_col, border_alpha * alpha);
    cr.set_line_width(if material.high_contrast { 1.2 } else { 0.9 });
    cr.stroke()?;

    if let Some(msg) = error {
        draw_text_optical_y(
            cr,
            font_family,
            10.5,
            Weight::Semibold,
            msg,
            track.x + 10.0,
            track.center().1,
            (track.w - 20.0).max(16.0),
            Alignment::Center,
            true,
            false,
            palette.accent_windows,
            palette.text_shadow,
            alpha * 0.96,
        )?;
        return Ok(());
    }

    let n = status.profiles.len();
    if n == 0 {
        draw_text_optical_y(
            cr,
            font_family,
            10.5,
            Weight::Normal,
            "Power profiles unavailable",
            track.x + 10.0,
            track.center().1,
            (track.w - 20.0).max(16.0),
            Alignment::Center,
            true,
            false,
            palette.text_suggestion,
            palette.text_shadow,
            alpha * 0.88,
        )?;
        return Ok(());
    }

    let seg_r = 7.5;
    let first_seg = power_profile_segment_rect(track, n, 0);
    let step = first_seg.w + POWER_SEG_GAP;
    let thumb_alpha = motion.power_profile_thumb_alpha();
    let thumb_pos = motion
        .power_profile_thumb_pos()
        .clamp(0.0, (n.saturating_sub(1)) as f64);
    let (glide_left, glide_width, glide_lift) = motion.power_profile_thumb_glide();
    let active_idx = status.active_index();

    // Subtle hover plates on inactive segments beneath the sliding active thumb.
    for idx in 0..n {
        if active_idx == Some(idx) {
            continue;
        }
        let hover = motion.control_focus(ControlId::PowerProfile(idx));
        if hover <= 0.004 {
            continue;
        }
        let seg = power_profile_segment_rect(track, n, idx);
        rounded_rect(cr, seg.x, seg.y, seg.w, seg.h, seg_r);
        color(
            cr,
            palette.divider,
            material.control_opacity(0.11, 0.18) * hover * alpha,
        );
        cr.fill()?;
    }

    // Spring-gliding active segment pill (single cohesive accent_action).
    if thumb_alpha > 0.004 {
        let mut thumb = Rect {
            x: track.x + POWER_TRACK_PAD + thumb_pos * step,
            ..first_seg
        };
        if glide_lift > 0.0 {
            thumb.x = track.x + POWER_TRACK_PAD + glide_left * step;
            thumb.w = (glide_width * step - POWER_SEG_GAP).max(8.0);
        }
        let active_hover = active_idx
            .map_or(0.0, |i| motion.control_focus(ControlId::PowerProfile(i)));
        rounded_rect(cr, thumb.x, thumb.y, thumb.w, thumb.h, seg_r);
        color(
            cr,
            palette.accent_action,
            (0.22 + 0.07 * active_hover) * thumb_alpha * alpha,
        );
        cr.fill_preserve()?;
        let stroke_col = lerp_rgb(
            palette.accent_action,
            palette.text_primary,
            0.18 * active_hover,
        );
        color(
            cr,
            stroke_col,
            (if material.high_contrast {
                0.95
            } else {
                0.48 + 0.22 * active_hover
            }) * thumb_alpha
                * alpha,
        );
        cr.set_line_width(if material.high_contrast { 1.3 } else { 0.95 });
        cr.stroke()?;
    }

    // Segment icons + labels with smooth thumb-synced color crossfade and tactile press feedback.
    const ICON_VIS_W: f64 = 10.5;
    const ICON_GAP: f64 = 4.5;
    const SEG_PAD_X: f64 = 5.0;
    let dim_factor = if status.available || material.high_contrast {
        1.0
    } else {
        0.78
    };
    for (idx, &profile) in status.profiles.iter().enumerate() {
        let seg = power_profile_segment_rect(track, n, idx);
        let id = ControlId::PowerProfile(idx);
        let hover = motion.control_focus(id);
        let is_active = active_idx == Some(idx);
        let press = if is_active { 0.0 } else { motion.press_depth(id) };
        let active_w = (1.0 - (thumb_pos - idx as f64).abs()).clamp(0.0, 1.0) * thumb_alpha;
        let (scx, scy) = seg.center();

        let idle_col = lerp_rgb(palette.text_suggestion, palette.text_primary, 0.45 * hover);
        let icon_col = lerp_rgb(idle_col, palette.accent_action, active_w);
        let text_col = lerp_rgb(idle_col, palette.text_primary, active_w);
        let base_alpha = if material.high_contrast {
            1.0
        } else {
            lerp(0.86, 1.0, active_w.max(hover))
        };
        let item_alpha = base_alpha * dim_factor * alpha;

        let label = profile.label();
        let max_text_w = (seg.w - ICON_VIS_W - ICON_GAP - SEG_PAD_X * 2.0).max(16.0);
        let text_w = measure_text_width(font_family, 10.5, Weight::Semibold, label)
            .ceil()
            .min(max_text_w);
        let group_w = ICON_VIS_W + ICON_GAP + text_w;
        let start_x = seg.x + (seg.w - group_w) * 0.5;
        let icon_cx = start_x + ICON_VIS_W * 0.5;
        let text_x = start_x + ICON_VIS_W + ICON_GAP;

        cr.save()?;
        if press != 0.0 {
            cr.translate(scx, scy);
            cr.scale(press_scale(0.97, press), press_scale(0.97, press));
            cr.translate(-scx, -scy);
        }
        draw_power_profile_icon(cr, icon_cx, scy, profile, icon_col, item_alpha)?;
        draw_text_optical_y(
            cr,
            font_family,
            10.5,
            Weight::Semibold,
            label,
            text_x,
            scy,
            (seg.x + seg.w - SEG_PAD_X - text_x).max(12.0),
            Alignment::Left,
            true,
            false,
            text_col,
            palette.text_shadow,
            item_alpha,
        )?;
        cr.restore()?;
    }

    // The gliding thumb is a small lens. It bends the labels it passes over.
    if glide_lift > 0.0 && thumb_alpha > 0.004 {
        let x = track.x + POWER_TRACK_PAD + glide_left * step - 2.5 * glide_lift;
        let width = (glide_width * step - POWER_SEG_GAP).max(8.0) + 5.0 * glide_lift;
        let thin = ((first_seg.w + 5.0) / width.max(first_seg.w)).powf(0.30);
        let half = (first_seg.h * 0.5 + 4.2 * glide_lift) * thin;
        let centre = (x + width * 0.5, first_seg.center().1);
        let outline = Outline::Box {
            cx: centre.0,
            cy: centre.1,
            width,
            height: half * 2.0,
            radius: lerp(seg_r, half, glide_lift),
        };
        let look = Bead {
            tint: palette.accent_action,
            tint_alpha: 0.06,
            zoom: 1.10,
            gloss: SOFT_GLOSS,
            bevel: half * 0.80,
            lift: glide_lift,
            opacity: thumb_alpha * alpha,
        };
        lens::bead(cr, &outline, centre, look)?;
    }

    Ok(())
}

const BATTERY_ROW_CY: f64 = 20.0;
const BATTERY_ICON_HALF_W: f64 = 10.265;

fn battery_card_fill(cr: &Context, palette: &Palette, material: Material, alpha: f64) {
    color(
        cr,
        palette.recessed_fill(),
        material.control_opacity(0.30, 0.56) * alpha,
    );
}

fn battery_color(battery: &BatteryStatus, palette: &Palette) -> Rgb {
    match battery.kind {
        BatteryKind::Discharging if battery.percent <= 20 => palette.accent_windows,
        _ => palette.accent_action,
    }
}

fn battery_detail_width(battery: &BatteryStatus, font_family: &str) -> f64 {
    (measure_text_width(font_family, 10.5, Weight::Normal, &battery.detail).ceil() + 4.0).min(144.0)
}

/// Lay out the charge meter between the percentage and the remaining time.
fn charge_meter(
    card: Rect,
    battery: &BatteryStatus,
    pct_w: f64,
    palette: &Palette,
    font_family: &str,
    alpha: f64,
) -> SilkBar {
    let x = card.x + SIDE_PAD + BATTERY_ICON_HALF_W * 2.0 + 8.0 + pct_w + 8.0;
    let end = card.x + card.w - SIDE_PAD - battery_detail_width(battery, font_family) - 10.0;
    SilkBar {
        x,
        center_y: card.y + BATTERY_ROW_CY,
        width: (end - x).max(24.0),
        height: 6.0,
        accent: battery_color(battery, palette),
        accent_opacity: 0.90,
        track: palette.divider,
        track_opacity: 0.14,
        opacity: alpha,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_battery_strip(
    cr: &Context,
    rect: Rect,
    battery: &BatteryStatus,
    power_profile: &PowerProfileStatus,
    power_profile_error: Option<&str>,
    resources: &ResourceUsage,
    pct_w: f64,
    charge: &SilkMotion,
    motion: &Motion,
    palette: &Palette,
    material: Material,
    font_family: &str,
    alpha: f64,
) -> Result<(), cairo::Error> {
    // Quieter recessed surface housing battery telemetry, power mode switch, and resource meters.
    rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 14.0);
    battery_card_fill(cr, palette, material, alpha);
    cr.fill_preserve()?;
    color(
        cr,
        palette.capsule_border,
        (if material.high_contrast { 0.65 } else { 0.14 }) * alpha,
    );
    cr.set_line_width(if material.high_contrast { 1.2 } else { 0.9 });
    cr.stroke()?;

    // Top row: Battery telemetry
    let cy = rect.y + BATTERY_ROW_CY;
    let bar_color = battery_color(battery, palette);

    let icon_cx = rect.x + SIDE_PAD + BATTERY_ICON_HALF_W;
    draw_battery_icon(
        cr,
        icon_cx,
        cy,
        battery.percent,
        matches!(battery.kind, BatteryKind::Charging),
        bar_color,
        alpha,
    )?;

    let pct_text = if battery.present {
        format!("{}%", battery.percent)
    } else {
        String::from("AC")
    };
    let pct_x = icon_cx + BATTERY_ICON_HALF_W + 8.0;
    draw_text_optical_y(
        cr,
        font_family,
        12.0,
        Weight::Semibold,
        &pct_text,
        pct_x,
        cy,
        pct_w,
        Alignment::Center,
        false,
        true,
        palette.text_primary,
        palette.text_shadow,
        alpha,
    )?;

    let detail_w = battery_detail_width(battery, font_family);
    let detail_x = rect.x + rect.w - SIDE_PAD - detail_w;
    draw_text_optical_y(
        cr,
        font_family,
        10.5,
        Weight::Normal,
        &battery.detail,
        detail_x,
        cy,
        detail_w,
        Alignment::Right,
        true,
        true,
        palette.text_suggestion,
        palette.text_shadow,
        alpha * 0.88,
    )?;

    // Charge meter between percentage and remaining time. Flat, with silk ribbons while charging.
    charge_meter(rect, battery, pct_w, palette, font_family, alpha).draw(cr, charge)?;

    // Middle row: Interactive performance mode switch directly under the battery indicator.
    let pp_track = power_profile_track_rect(rect);
    draw_power_profile_switch(
        cr,
        pp_track,
        power_profile,
        power_profile_error,
        motion,
        palette,
        material,
        font_family,
        alpha,
    )?;

    // Subtle hairline separator between power controls and resource meters.
    let div_y = rect.y + 76.5;
    cr.move_to(rect.x + SIDE_PAD, div_y);
    cr.line_to(rect.x + rect.w - SIDE_PAD, div_y);
    color(
        cr,
        palette.divider,
        (if material.high_contrast { 0.45 } else { 0.14 }) * alpha,
    );
    cr.set_line_width(0.85);
    cr.stroke()?;

    // Bottom 2x3 grid: Row 1 (CPU / RAM / Storage) + Row 2 (Temp / GPU / Fan) compact meters
    const COL_GAP: f64 = 12.0;
    const METER_ROW_STRIDE: f64 = 34.0;
    let inner_w = (rect.w - SIDE_PAD * 2.0).max(1.0);
    let col_w = (inner_w - COL_GAP * 2.0) / 3.0;
    let bar_h = 4.5;

    struct ResourceMeter {
        label: &'static str,
        value: String,
        unit: Option<&'static str>,
        available: bool,
        fraction: f64,
        active_min_cap: bool,
        draw_icon: fn(&Context, f64, f64, Rgb, f64) -> Result<(), cairo::Error>,
    }

    let pct_meter = |label: &'static str,
                     pct: Option<u8>,
                     draw_icon: fn(&Context, f64, f64, Rgb, f64) -> Result<(), cairo::Error>|
     -> ResourceMeter {
        ResourceMeter {
            label,
            value: match pct {
                Some(p) => format!("{p}%"),
                None => String::from("--"),
            },
            unit: None,
            available: pct.is_some(),
            fraction: pct.map_or(0.0, |p| f64::from(p.min(100)) / 100.0),
            active_min_cap: pct.is_some_and(|p| p > 0),
            draw_icon,
        }
    };

    let temp_meter = ResourceMeter {
        label: "Temp",
        value: match resources.cpu_temp_c {
            Some(c) => format!("{c}°C"),
            None => String::from("--"),
        },
        unit: None,
        available: resources.cpu_temp_c.is_some(),
        fraction: resources
            .cpu_temp_c
            .map_or(0.0, |c| f64::from(c.min(100)) / 100.0),
        active_min_cap: resources.cpu_temp_c.is_some_and(|c| c > 0),
        draw_icon: draw_temp_icon,
    };

    let fan_meter = match resources.fan_speed {
        Some(fan @ FanSpeed::Rpm { rpm, .. }) => ResourceMeter {
            label: "Fan",
            value: format_fan_rpm_number(rpm),
            unit: Some("RPM"),
            available: true,
            fraction: f64::from(fan.load_percent()) / 100.0,
            active_min_cap: rpm > 0,
            draw_icon: draw_fan_icon,
        },
        Some(fan @ FanSpeed::Percent(pct)) => ResourceMeter {
            label: "Fan",
            value: format!("{pct}%"),
            unit: None,
            available: true,
            fraction: f64::from(fan.load_percent()) / 100.0,
            active_min_cap: pct > 0,
            draw_icon: draw_fan_icon,
        },
        None => ResourceMeter {
            label: "Fan",
            value: String::from("--"),
            unit: None,
            available: false,
            fraction: 0.0,
            active_min_cap: false,
            draw_icon: draw_fan_icon,
        },
    };

    let rows: [[ResourceMeter; 3]; 2] = [
        [
            pct_meter("CPU", resources.cpu_percent, draw_cpu_icon),
            pct_meter("RAM", resources.ram_percent, draw_ram_icon),
            pct_meter("Storage", resources.storage_percent, draw_storage_icon),
        ],
        [
            temp_meter,
            pct_meter("GPU", resources.gpu_percent, draw_gpu_icon),
            fan_meter,
        ],
    ];

    for (row_idx, row) in rows.into_iter().enumerate() {
        let row_offset = row_idx as f64 * METER_ROW_STRIDE;
        let label_cy = rect.y + 92.0 + row_offset;
        let bar_y = rect.y + 105.5 + row_offset;

        for (col_idx, item) in row.into_iter().enumerate() {
            let col_x = rect.x + SIDE_PAD + col_idx as f64 * (col_w + COL_GAP);
            let (meter_col, icon_alpha, fill_alpha) = resource_meter_style(
                item.fraction,
                item.available,
                palette,
                material,
                alpha,
            );

            (item.draw_icon)(cr, col_x + 6.0, label_cy, meter_col, icon_alpha)?;

            let label_x = col_x + 16.0;
            let label_nat_w =
                measure_text_width(font_family, 10.5, Weight::Normal, item.label).ceil() + 1.0;
            let max_val_total_w = ((col_w - 16.0 - 4.0) - label_nat_w.min(24.0)).max(col_w * 0.44);

            let (unit_w, unit_gap) = match item.unit {
                Some(u) => (
                    measure_text_width(font_family, 8.5, Weight::Normal, u).ceil() + 1.0,
                    2.0,
                ),
                None => (0.0, 0.0),
            };
            let num_nat_w =
                measure_text_width(font_family, 11.0, Weight::Semibold, &item.value).ceil() + 2.0;
            let total_val_w = (num_nat_w + unit_gap + unit_w).min(max_val_total_w);
            let val_block_x = col_x + col_w - total_val_w;
            let label_w = (val_block_x - 4.0 - label_x).max(12.0);

            draw_text_optical_y(
                cr,
                font_family,
                10.5,
                Weight::Normal,
                item.label,
                label_x,
                label_cy,
                label_w,
                Alignment::Left,
                true,
                false,
                palette.text_suggestion,
                palette.text_shadow,
                alpha * 0.90,
            )?;

            let num_w = (total_val_w - unit_gap - unit_w).max(8.0);
            draw_text_optical_y(
                cr,
                font_family,
                11.0,
                Weight::Semibold,
                &item.value,
                val_block_x,
                label_cy,
                num_w,
                Alignment::Right,
                false,
                true,
                if item.available {
                    palette.text_primary
                } else {
                    palette.text_suggestion
                },
                palette.text_shadow,
                alpha,
            )?;

            if let Some(u) = item.unit {
                draw_text_optical_y(
                    cr,
                    font_family,
                    8.5,
                    Weight::Normal,
                    u,
                    col_x + col_w - unit_w,
                    label_cy + 0.9,
                    unit_w,
                    Alignment::Right,
                    false,
                    false,
                    palette.text_suggestion,
                    palette.text_shadow,
                    alpha * 0.82,
                )?;
            }

            rounded_rect(cr, col_x, bar_y, col_w, bar_h, bar_h * 0.5);
            color(cr, palette.divider, 0.14 * alpha);
            cr.fill()?;

            if item.available {
                let frac = item.fraction.clamp(0.0, 1.0);
                let fill_w = (col_w * frac).max(if item.active_min_cap { bar_h } else { 0.0 });
                if fill_w > 0.5 {
                    rounded_rect(cr, col_x, bar_y, fill_w, bar_h, bar_h * 0.5);
                    color(cr, meter_col, fill_alpha);
                    cr.fill()?;
                }
            }
        }
    }

    Ok(())
}

fn resource_meter_style(
    fraction: f64,
    available: bool,
    palette: &Palette,
    material: Material,
    alpha: f64,
) -> (Rgb, f64, f64) {
    let frac = if available {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let warm_t = smoothstep(0.55, 0.80, frac);
    let danger_t = smoothstep(0.80, 0.96, frac);
    let danger_col = StatusAccent::LowBattery.rgb(palette);
    let meter_col = lerp_rgb(
        lerp_rgb(palette.text_suggestion, palette.accent_windows, warm_t),
        danger_col,
        danger_t,
    );
    let base_fill_alpha = if material.high_contrast { 0.85 } else { 0.68 };
    let icon_alpha = lerp(lerp(0.90, 0.97, warm_t), 1.0, danger_t) * alpha;
    let fill_alpha = lerp(lerp(base_fill_alpha, 0.86, warm_t), 0.96, danger_t) * alpha;
    (meter_col, icon_alpha, fill_alpha)
}

fn format_fan_rpm_number(rpm: u32) -> String {
    if rpm >= 10_000 {
        format!("{:.1}k", f64::from(rpm) / 1000.0)
    } else {
        rpm.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_power_button(
    cr: &Context,
    rect: Rect,
    hover: f64,
    press: f64,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.92, press), press_scale(0.92, press));
        cr.translate(-cx, -cy);
    }

    rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 8.5);
    color(cr, palette.recessed_fill(), (0.56 + 0.14 * hover) * alpha);
    cr.fill_preserve()?;
    if hover > 0.005 {
        color(cr, palette.accent_windows, 0.22 * hover * alpha);
        cr.fill_preserve()?;
    }
    let border_col = lerp_rgb(palette.capsule_border, palette.accent_windows, hover);
    color(
        cr,
        border_col,
        (if high_contrast {
            0.85
        } else {
            0.24 + 0.44 * hover
        }) * alpha,
    );
    cr.set_line_width(if high_contrast { 1.3 } else { 0.9 });
    cr.stroke()?;

    let icon_hover_col = lerp_rgb(palette.accent_windows, palette.text_primary, 0.16);
    let icon_col = lerp_rgb(palette.text_suggestion, icon_hover_col, hover);
    let icon_scale = lerp(1.0, 1.06, hover);
    if (icon_scale - 1.0).abs() > 1e-4 {
        cr.translate(cx, cy);
        cr.scale(icon_scale, icon_scale);
        cr.translate(-cx, -cy);
    }
    draw_power_icon(cr, cx, cy, icon_col, alpha)?;
    cr.restore()
}

#[allow(clippy::too_many_arguments)]
fn draw_pin_button(
    cr: &Context,
    rect: Rect,
    pinned: bool,
    hover: f64,
    press: f64,
    palette: &Palette,
    high_contrast: bool,
    alpha: f64,
) -> Result<(), cairo::Error> {
    let (cx, cy) = rect.center();
    cr.save()?;
    if press != 0.0 {
        cr.translate(cx, cy);
        cr.scale(press_scale(0.92, press), press_scale(0.92, press));
        cr.translate(-cx, -cy);
    }

    rounded_rect(cr, rect.x, rect.y, rect.w, rect.h, 8.5);
    if pinned {
        color(cr, palette.accent_action, (0.24 + 0.10 * hover) * alpha);
        cr.fill_preserve()?;
        color(cr, palette.accent_action, (0.62 + 0.25 * hover) * alpha);
    } else {
        color(cr, palette.recessed_fill(), (0.56 + 0.22 * hover) * alpha);
        cr.fill_preserve()?;
        color(
            cr,
            palette.capsule_border,
            (if high_contrast { 0.85 } else { 0.24 + 0.22 * hover }) * alpha,
        );
    }
    cr.set_line_width(if high_contrast { 1.3 } else { 0.9 });
    cr.stroke()?;

    let icon_col = if pinned {
        palette.text_primary
    } else {
        lerp_rgb(palette.text_suggestion, palette.text_primary, hover)
    };
    draw_pin_icon(cr, cx, cy, pinned, icon_col, alpha)?;
    cr.restore()
}

/* =========================================================================
   Crisp Cairo Vector Icons
   ========================================================================= */

fn draw_wifi_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.85);
    let base_y = cy + 5.5;
    for r in [4.5, 8.2, 11.8] {
        cr.new_sub_path();
        cr.arc(cx, base_y, r, -PI * 0.77, -PI * 0.23);
        cr.stroke()?;
    }
    cr.new_sub_path();
    cr.arc(cx, base_y - 0.3, 1.55, 0.0, TAU);
    cr.fill()?;
    cr.restore()
}

fn draw_ethernet_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_width(1.75);
    cr.set_line_cap(LineCap::Round);
    let cy = cy - 1.0;
    rounded_rect(cr, cx - 7.5, cy - 6.0, 15.0, 11.0, 2.5);
    cr.stroke()?;
    for dx in [-3.5, 0.0, 3.5] {
        cr.move_to(cx + dx, cy - 5.5);
        cr.line_to(cx + dx, cy - 2.2);
    }
    cr.move_to(cx, cy + 5.0);
    cr.line_to(cx, cy + 8.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_bluetooth_icon(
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
    cr.set_line_width(1.85);
    cr.move_to(cx - 4.2, cy - 3.6);
    cr.line_to(cx + 4.4, cy + 3.6);
    cr.line_to(cx, cy + 7.6);
    cr.line_to(cx, cy - 7.6);
    cr.line_to(cx + 4.4, cy - 3.6);
    cr.line_to(cx - 4.2, cy + 3.6);
    cr.stroke()?;
    cr.restore()
}

fn draw_bt_device_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    kind: BluetoothDeviceKind,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    match kind {
        BluetoothDeviceKind::Headphones => draw_headphones_icon(cr, cx, cy, col, alpha),
        BluetoothDeviceKind::Earbuds => draw_earbuds_icon(cr, cx, cy, col, alpha),
        BluetoothDeviceKind::Controller => draw_controller_icon(cr, cx, cy, col, alpha),
        BluetoothDeviceKind::Mouse => draw_mouse_icon(cr, cx, cy, col, alpha),
        BluetoothDeviceKind::Keyboard => draw_keyboard_icon(cr, cx, cy, col, alpha),
        BluetoothDeviceKind::Speaker => draw_speaker_device_icon(cr, cx, cy, col, alpha),
        BluetoothDeviceKind::Generic => draw_bluetooth_icon(cr, cx, cy, col, alpha),
    }
}

fn draw_headphones_icon(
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
    cr.set_line_width(1.75);
    cr.new_sub_path();
    cr.arc(cx, cy + 0.2, 7.2, PI, 0.0);
    cr.stroke()?;
    rounded_rect(cr, cx - 8.5, cy, 3.5, 6.6, 1.7);
    cr.fill()?;
    rounded_rect(cr, cx + 5.0, cy, 3.5, 6.6, 1.7);
    cr.fill()?;
    cr.restore()
}

fn draw_earbuds_icon(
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
    for side in [-1.0, 1.0] {
        cr.new_sub_path();
        cr.arc(cx + side * 4.2, cy - 2.8, 3.2, 0.0, TAU);
        cr.fill()?;
        cr.new_sub_path();
        cr.arc(cx + side * 1.8, cy - 3.2, 1.6, 0.0, TAU);
        cr.fill()?;
        cr.set_line_width(2.0);
        cr.move_to(cx + side * 5.2, cy - 0.5);
        cr.line_to(cx + side * 5.2, cy + 6.4);
        cr.stroke()?;
    }
    cr.restore()
}

fn draw_controller_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    cr.translate(cx, cy);
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.65);
    cr.new_path();
    cr.move_to(-4.8, -4.6);
    cr.line_to(4.8, -4.6);
    cr.curve_to(7.8, -4.6, 9.2, -1.6, 9.5, 2.8);
    cr.curve_to(9.7, 5.4, 8.2, 6.4, 6.6, 5.8);
    cr.curve_to(5.2, 5.2, 4.2, 3.0, 3.2, 2.6);
    cr.line_to(-3.2, 2.6);
    cr.curve_to(-4.2, 3.0, -5.2, 5.2, -6.6, 5.8);
    cr.curve_to(-8.2, 6.4, -9.7, 5.4, -9.5, 2.8);
    cr.curve_to(-9.2, -1.6, -7.8, -4.6, -4.8, -4.6);
    cr.close_path();
    cr.stroke()?;

    cr.set_line_width(1.45);
    cr.move_to(-6.2, -0.8);
    cr.line_to(-3.0, -0.8);
    cr.move_to(-4.6, -2.4);
    cr.line_to(-4.6, 0.8);
    cr.stroke()?;

    for (dx, dy) in [(3.6, -0.1), (5.7, -1.6)] {
        cr.new_sub_path();
        cr.arc(dx, dy, 1.05, 0.0, TAU);
        cr.fill()?;
    }
    cr.restore()
}

fn draw_mouse_icon(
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
    rounded_rect(cr, cx - 5.2, cy - 7.8, 10.4, 15.6, 5.2);
    cr.stroke()?;
    cr.set_line_width(1.9);
    cr.move_to(cx, cy - 4.6);
    cr.line_to(cx, cy - 1.6);
    cr.stroke()?;
    cr.restore()
}

fn draw_keyboard_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_width(1.6);
    rounded_rect(cr, cx - 8.4, cy - 5.2, 16.8, 10.4, 2.2);
    cr.stroke()?;
    for kx in [-5.0, -1.7, 1.7, 5.0] {
        cr.new_sub_path();
        cr.arc(cx + kx, cy - 1.8, 0.95, 0.0, TAU);
        cr.fill()?;
    }
    cr.set_line_width(1.65);
    cr.move_to(cx - 4.2, cy + 2.0);
    cr.line_to(cx + 4.2, cy + 2.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_speaker_device_icon(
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
    rounded_rect(cr, cx - 5.8, cy - 7.6, 11.6, 15.2, 2.8);
    cr.stroke()?;
    cr.new_sub_path();
    cr.arc(cx, cy - 3.5, 1.25, 0.0, TAU);
    cr.fill()?;
    cr.new_sub_path();
    cr.arc(cx, cy + 2.4, 3.1, 0.0, TAU);
    cr.stroke()?;
    cr.new_sub_path();
    cr.arc(cx, cy + 2.4, 1.0, 0.0, TAU);
    cr.fill()?;
    cr.restore()
}

fn draw_mini_charging_bolt_badge(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    bg_col: Rgb,
    radius: f64,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    cr.new_sub_path();
    cr.arc(cx, cy, radius + 1.3, 0.0, TAU);
    color(cr, bg_col, 0.96 * alpha);
    cr.fill()?;

    cr.new_sub_path();
    cr.arc(cx, cy, radius, 0.0, TAU);
    color(cr, col, 0.24 * alpha);
    cr.fill_preserve()?;
    color(cr, col, 0.80 * alpha);
    cr.set_line_width(0.9);
    cr.stroke()?;

    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.3);
    cr.move_to(cx + 0.7, cy - 3.0);
    cr.line_to(cx - 1.5, cy + 0.2);
    cr.line_to(cx + 0.4, cy + 0.2);
    cr.line_to(cx - 0.7, cy + 3.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_coffee_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    active: bool,
    blend: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.75);

    // Mug body
    let left = cx - 7.0;
    let top = cy - 2.5;
    let w = 11.5;
    let h = 9.5;
    cr.move_to(left, top);
    cr.line_to(left + w, top);
    cr.line_to(left + w, top + h - 3.0);
    cr.arc(left + w - 3.0, top + h - 3.0, 3.0, 0.0, PI * 0.5);
    cr.line_to(left + 3.0, top + h);
    cr.arc(left + 3.0, top + h - 3.0, 3.0, PI * 0.5, PI);
    cr.close_path();
    cr.stroke()?;

    // Handle on right
    cr.new_sub_path();
    cr.arc(left + w + 0.5, top + 3.5, 2.8, -PI * 0.5, PI * 0.5);
    cr.stroke()?;

    // Static steam lines when active; crisp slash when inactive (matches Waybar 󰅶 / 󰾫)
    if active || blend > 0.5 {
        color(cr, col, 0.85 * blend * alpha);
        cr.set_line_width(1.55);
        for dx in [-3.4, 0.0, 3.4] {
            cr.move_to(left + w * 0.5 + dx, top - 2.4);
            cr.line_to(left + w * 0.5 + dx, top - 5.4);
            cr.stroke()?;
        }
    } else {
        color(cr, col, (1.0 - blend) * 0.65 * alpha);
        cr.set_line_width(1.6);
        cr.move_to(cx - 7.5, cy - 7.2);
        cr.line_to(cx + 8.0, cy + 7.8);
        cr.stroke()?;
    }

    cr.restore()
}

fn draw_bell_icon(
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
    cr.set_line_width(1.75);
    let cy = cy - 0.9;

    cr.move_to(cx - 6.2, cy + 3.5);
    cr.curve_to(cx - 4.5, cy + 2.5, cx - 4.8, cy - 5.2, cx, cy - 5.8);
    cr.curve_to(cx + 4.8, cy - 5.2, cx + 4.5, cy + 2.5, cx + 6.2, cy + 3.5);
    cr.close_path();
    cr.stroke()?;

    cr.new_sub_path();
    cr.arc(cx, cy + 5.8, 1.8, 0.0, PI);
    cr.stroke()?;
    cr.restore()
}

fn draw_clipboard_icon(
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

    rounded_rect(cr, cx - 3.2, cy - 7.5, 6.4, 3.0, 1.2);
    cr.stroke()?;
    cr.move_to(cx - 3.2, cy - 6.0);
    cr.line_to(cx - 5.6, cy - 6.0);
    cr.line_to(cx - 5.6, cy + 7.0);
    cr.line_to(cx + 5.6, cy + 7.0);
    cr.line_to(cx + 5.6, cy - 6.0);
    cr.line_to(cx + 3.2, cy - 6.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_battery_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    percent: u8,
    charging: bool,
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

    if charging {
        cr.set_line_width(1.55);
        cr.move_to(x + 9.2, y + 2.1);
        cr.line_to(x + 6.4, cy + 0.3);
        cr.line_to(x + 9.0, cy + 0.3);
        cr.line_to(x + 7.1, y + h - 2.1);
        cr.stroke()?;
    } else {
        let inner_max = w - 4.4;
        let fill_w = (inner_max * (f64::from(percent.min(100)) / 100.0)).max(1.8);
        rounded_rect(cr, x + 2.2, y + 2.2, fill_w, h - 4.4, 1.0);
        cr.fill()?;
    }
    cr.restore()
}

fn draw_cpu_icon(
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
    cr.set_line_width(1.3);

    rounded_rect(cr, cx - 3.5, cy - 3.5, 7.0, 7.0, 1.4);
    cr.stroke()?;

    rounded_rect(cr, cx - 1.35, cy - 1.35, 2.7, 2.7, 0.6);
    cr.fill()?;

    cr.set_line_width(1.2);
    for d in [-1.6, 1.6] {
        // Top & bottom pins
        cr.move_to(cx + d, cy - 3.7);
        cr.line_to(cx + d, cy - 5.3);
        cr.move_to(cx + d, cy + 3.7);
        cr.line_to(cx + d, cy + 5.3);
        // Left & right pins
        cr.move_to(cx - 3.7, cy + d);
        cr.line_to(cx - 5.3, cy + d);
        cr.move_to(cx + 3.7, cy + d);
        cr.line_to(cx + 5.3, cy + d);
    }
    cr.stroke()?;
    cr.restore()
}

fn draw_ram_icon(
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
    cr.set_line_width(1.3);

    let y = cy - 3.5;
    rounded_rect(cr, cx - 5.2, y, 10.4, 6.0, 1.3);
    cr.stroke()?;

    rounded_rect(cr, cx - 3.2, y + 1.8, 2.2, 2.4, 0.5);
    cr.fill()?;
    rounded_rect(cr, cx + 1.0, y + 1.8, 2.2, 2.4, 0.5);
    cr.fill()?;

    cr.set_line_width(1.2);
    for dx in [-2.8, 0.0, 2.8] {
        cr.move_to(cx + dx, y + 6.2);
        cr.line_to(cx + dx, y + 8.0);
    }
    cr.stroke()?;
    cr.restore()
}

fn draw_storage_icon(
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
    cr.set_line_width(1.3);

    rounded_rect(cr, cx - 5.0, cy - 4.2, 10.0, 8.4, 2.0);
    cr.stroke()?;

    cr.set_line_width(1.15);
    cr.move_to(cx - 4.7, cy + 0.8);
    cr.line_to(cx + 4.7, cy + 0.8);
    cr.stroke()?;

    cr.new_sub_path();
    cr.arc(cx + 2.4, cy + 2.5, 0.85, 0.0, TAU);
    cr.fill()?;
    cr.restore()
}

fn draw_temp_icon(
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
    cr.set_line_width(1.25);

    // Compact thermometer matching the 10px optical height of CPU/RAM/Storage icons.
    cr.move_to(cx - 1.45, cy + 1.1);
    cr.line_to(cx - 1.45, cy - 3.6);
    cr.arc(cx, cy - 3.6, 1.45, PI, 0.0);
    cr.line_to(cx + 1.45, cy + 1.1);
    cr.arc(cx, cy + 2.8, 2.45, -0.68, PI + 0.68);
    cr.close_path();
    cr.stroke()?;

    cr.new_sub_path();
    cr.arc(cx, cy + 2.8, 1.1, 0.0, TAU);
    cr.fill()?;

    cr.set_line_width(1.15);
    cr.move_to(cx, cy + 2.0);
    cr.line_to(cx, cy - 2.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_gpu_icon(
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
    cr.set_line_width(1.3);

    // Discrete graphics card shroud + cooling fan + heatsink vents + PCIe edge connector.
    rounded_rect(cr, cx - 5.1, cy - 3.6, 10.2, 6.2, 1.4);
    cr.stroke()?;

    // Cooler fan ring & hub on left side of shroud.
    cr.set_line_width(1.15);
    cr.new_sub_path();
    cr.arc(cx - 1.5, cy - 0.5, 1.8, 0.0, TAU);
    cr.stroke()?;
    cr.new_sub_path();
    cr.arc(cx - 1.5, cy - 0.5, 0.6, 0.0, TAU);
    cr.fill()?;

    // Two vent accents on right side of shroud.
    cr.set_line_width(1.1);
    cr.move_to(cx + 1.8, cy - 1.4);
    cr.line_to(cx + 3.4, cy - 1.4);
    cr.move_to(cx + 1.8, cy + 0.5);
    cr.line_to(cx + 3.4, cy + 0.5);
    cr.stroke()?;

    // Bottom PCIe edge contact strip.
    cr.set_line_width(1.2);
    cr.move_to(cx - 3.0, cy + 4.0);
    cr.line_to(cx + 1.8, cy + 4.0);
    cr.stroke()?;
    cr.restore()
}

fn draw_fan_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    color(cr, col, alpha);
    cr.translate(cx, cy);

    // 3 symmetrical curved blades around a crisp hub (reads cleanly at 10px scale).
    for k in 0..3 {
        cr.save()?;
        cr.rotate(f64::from(k) * (TAU / 3.0));
        cr.move_to(0.55, -1.25);
        cr.curve_to(2.85, -1.55, 3.25, -4.75, 0.25, -5.0);
        cr.curve_to(-1.55, -4.85, -1.35, -2.25, -0.75, -1.15);
        cr.close_path();
        cr.fill()?;
        cr.restore()?;
    }

    // Center hub ring.
    cr.set_line_width(1.15);
    cr.new_sub_path();
    cr.arc(0.0, 0.0, 1.2, 0.0, TAU);
    cr.stroke()?;
    cr.restore()
}

fn draw_power_icon(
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
    cr.set_line_width(1.6);

    let gap = 0.65;
    cr.new_sub_path();
    cr.arc(cx, cy + 0.45, 5.1, -PI * 0.5 + gap, PI * 1.5 - gap);
    cr.stroke()?;

    cr.move_to(cx, cy - 5.6);
    cr.line_to(cx, cy - 0.6);
    cr.stroke()?;
    cr.restore()
}

fn draw_pin_icon(
    cr: &Context,
    cx: f64,
    cy: f64,
    pinned: bool,
    col: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    cr.save()?;
    cr.translate(cx, cy);
    if !pinned {
        cr.rotate(0.45);
    }
    cr.translate(0.0, -0.45);
    color(cr, col, alpha);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);
    cr.set_line_width(1.55);

    cr.move_to(-3.2, -4.6);
    cr.line_to(3.2, -4.6);
    cr.move_to(-2.1, -4.6);
    cr.line_to(-2.1, -0.4);
    cr.line_to(-4.2, 1.6);
    cr.line_to(4.2, 1.6);
    cr.line_to(2.1, -0.4);
    cr.line_to(2.1, -4.6);
    cr.move_to(0.0, 1.6);
    cr.line_to(0.0, 5.5);
    cr.stroke()?;
    cr.restore()
}

fn draw_chevron(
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
    cr.move_to(cx - 2.0, cy - 3.8);
    cr.line_to(cx + 2.0, cy);
    cr.line_to(cx - 2.0, cy + 3.8);
    cr.stroke()?;
    cr.restore()
}

fn draw_share_icon(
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
    cr.set_line_width(1.75);

    let lx = cx - 5.2;
    let rx = cx + 4.6;
    let ty = cy - 5.4;
    let by = cy + 5.4;
    let node_r = 2.35;

    let dx = rx - lx;
    let dy = by - cy;
    let len = dx.hypot(dy);
    let ux = dx / len;
    let uy = dy / len;

    // Connecting stems trimmed cleanly to each circle's outline
    cr.move_to(lx + ux * node_r, cy - uy * node_r);
    cr.line_to(rx - ux * node_r, ty + uy * node_r);
    cr.move_to(lx + ux * node_r, cy + uy * node_r);
    cr.line_to(rx - ux * node_r, by - uy * node_r);
    cr.stroke()?;

    // Three outlined share nodes
    for (nx, ny) in [(lx, cy), (rx, ty), (rx, by)] {
        cr.new_sub_path();
        cr.arc(nx, ny, node_r, 0.0, TAU);
        cr.stroke()?;
    }

    cr.restore()
}

/* =========================================================================
   Pango Text Helpers
   ========================================================================= */

thread_local! {
    static LAST_DRAWN_RECTS: RefCell<std::collections::HashMap<usize, Option<(i32, i32, i32, i32)>>> =
        RefCell::new(std::collections::HashMap::new());
}

fn with_tnum_attrs<R>(f: impl FnOnce(&AttrList) -> R) -> R {
    thread_local! {
        static TNUM: AttrList = {
            let attrs = AttrList::new();
            attrs.insert(AttrFontFeatures::new("tnum=1"));
            attrs
        };
    }
    TNUM.with(f)
}

fn make_layout(
    cr: &Context,
    font_family: &str,
    size_px: f64,
    weight: Weight,
    text: &str,
    tabular: bool,
) -> PangoLayout {
    let layout = pangocairo::functions::create_layout(cr);
    let mut desc = FontDescription::new();
    desc.set_family(font_family);
    desc.set_absolute_size(size_px * f64::from(SCALE));
    desc.set_weight(weight);
    layout.set_font_description(Some(&desc));
    if tabular {
        with_tnum_attrs(|attrs| layout.set_attributes(Some(attrs)));
    }
    layout.set_text(text);
    layout
}

fn cached_simple_layout(
    cr: &Context,
    font_family: &str,
    size_px: f64,
    weight: Weight,
    text: &str,
    tabular: bool,
) -> PangoLayout {
    struct SimpleLayoutEntry {
        family: String,
        size_bits: u64,
        weight: i32,
        tabular: bool,
        dsx: u64,
        dsy: u64,
        xx: u64,
        xy: u64,
        yx: u64,
        yy: u64,
        text: String,
        layout: PangoLayout,
    }
    thread_local! {
        static SIMPLE_LAYOUT_CACHE: RefCell<std::collections::HashMap<u64, SimpleLayoutEntry>> =
            RefCell::new(std::collections::HashMap::with_capacity(32));
    }
    let mat = cr.matrix();
    let (dsx, dsy) = cr.target().device_scale();
    let size_bits = size_px.to_bits();
    let w_tag = weight_tag(weight);
    let (dsx_b, dsy_b, xx_b, xy_b, yx_b, yy_b) = (
        dsx.to_bits(),
        dsy.to_bits(),
        mat.xx().to_bits(),
        mat.xy().to_bits(),
        mat.yx().to_bits(),
        mat.yy().to_bits(),
    );
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        font_family.hash(&mut h);
        size_bits.hash(&mut h);
        w_tag.hash(&mut h);
        tabular.hash(&mut h);
        dsx_b.hash(&mut h);
        dsy_b.hash(&mut h);
        xx_b.hash(&mut h);
        xy_b.hash(&mut h);
        yx_b.hash(&mut h);
        yy_b.hash(&mut h);
        text.hash(&mut h);
        h.finish()
    };
    if let Some(layout) = SIMPLE_LAYOUT_CACHE.with(|cell| {
        cell.borrow().get(&hash).and_then(|e| {
            (e.size_bits == size_bits
                && e.weight == w_tag
                && e.tabular == tabular
                && e.dsx == dsx_b
                && e.dsy == dsy_b
                && e.xx == xx_b
                && e.xy == xy_b
                && e.yx == yx_b
                && e.yy == yy_b
                && e.family == font_family
                && e.text == text)
                .then(|| e.layout.clone())
        })
    }) {
        pangocairo::functions::update_layout(cr, &layout);
        return layout;
    }
    let layout = make_layout(cr, font_family, size_px, weight, text, tabular);
    layout.set_single_paragraph_mode(true);
    SIMPLE_LAYOUT_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.len() >= 96 {
            map.clear();
        }
        map.insert(
            hash,
            SimpleLayoutEntry {
                family: font_family.to_owned(),
                size_bits,
                weight: w_tag,
                tabular,
                dsx: dsx_b,
                dsy: dsy_b,
                xx: xx_b,
                xy: xy_b,
                yx: yx_b,
                yy: yy_b,
                text: text.to_owned(),
                layout: layout.clone(),
            },
        );
    });
    layout
}

#[inline]
fn weight_tag(weight: Weight) -> i32 {
    match weight {
        Weight::Thin => 100,
        Weight::Ultralight => 200,
        Weight::Light => 300,
        Weight::Semilight => 350,
        Weight::Book => 380,
        Weight::Normal => 400,
        Weight::Medium => 500,
        Weight::Semibold => 600,
        Weight::Bold => 700,
        Weight::Ultrabold => 800,
        Weight::Heavy => 900,
        Weight::Ultraheavy => 1000,
        _ => 400,
    }
}

fn with_measure_context<R>(f: impl FnOnce(&Context) -> Option<R>) -> Option<R> {
    struct MeasureState {
        _surf: cairo::ImageSurface,
        cr: Context,
    }
    thread_local! {
        static STATE: RefCell<Option<MeasureState>> = const { RefCell::new(None) };
    }
    STATE.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1).ok()?;
            let cr = Context::new(&surf).ok()?;
            configure_crisp_context(&cr);
            *opt = Some(MeasureState { _surf: surf, cr });
        }
        f(&opt.as_ref()?.cr)
    })
}

fn show_layout_with_shadow(
    cr: &Context,
    layout: &PangoLayout,
    x: f64,
    y: f64,
    fg: Rgb,
    shadow: Rgb,
    alpha: f64,
) {
    let lum = |(r, g, b): Rgb| 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let shadow_alpha = if lum(shadow) > lum(fg) { 0.14 } else { 0.42 } * alpha;
    cr.move_to(x, y + 1.0);
    color(cr, shadow, shadow_alpha);
    pangocairo::functions::show_layout(cr, layout);

    cr.move_to(x, y);
    color(cr, fg, alpha);
    pangocairo::functions::show_layout(cr, layout);
}

fn measure_text_width(font_family: &str, size_px: f64, weight: Weight, text: &str) -> f64 {
    #[derive(Clone)]
    struct WidthEntry {
        family: String,
        size_bits: u64,
        weight: i32,
        text: String,
        width: f64,
    }
    thread_local! {
        static WIDTH_CACHE: RefCell<std::collections::HashMap<u64, WidthEntry>> =
            RefCell::new(std::collections::HashMap::with_capacity(64));
    }
    let size_bits = size_px.to_bits();
    let w_tag = weight_tag(weight);
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        font_family.hash(&mut h);
        size_bits.hash(&mut h);
        w_tag.hash(&mut h);
        text.hash(&mut h);
        h.finish()
    };
    if let Some(cached) = WIDTH_CACHE.with(|cell| {
        cell.borrow().get(&hash).and_then(|e| {
            (e.size_bits == size_bits
                && e.weight == w_tag
                && e.family == font_family
                && e.text == text)
                .then_some(e.width)
        })
    }) {
        return cached;
    }
    let Some(width) = with_measure_context(|cr| {
        let layout = make_layout(cr, font_family, size_px, weight, text, true);
        layout.set_single_paragraph_mode(true);
        Some(f64::from(layout.pixel_size().0))
    }) else {
        return text.len() as f64 * size_px * 0.6;
    };
    WIDTH_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.len() >= 192 {
            map.clear();
        }
        map.insert(
            hash,
            WidthEntry {
                family: font_family.to_owned(),
                size_bits,
                weight: w_tag,
                text: text.to_owned(),
                width,
            },
        );
    });
    width
}

fn measure_clock_only_width(font_family: &str) -> f64 {
    measure_text_width(font_family, 15.5, Weight::Semibold, "00:00").ceil()
}

fn measure_ws_label_width(font_family: &str) -> f64 {
    let clock_w = measure_text_width(font_family, 15.5, Weight::Semibold, "00:00");
    let ws_w = measure_text_width(font_family, 12.0, Weight::Semibold, "Workspace")
        + 5.0
        + measure_text_width(font_family, 15.5, Weight::Bold, "10");
    clock_w.max(ws_w).ceil() + 2.0
}

fn measure_cap_height(cr: &Context, font_family: &str, size_px: f64, weight: Weight) -> f64 {
    thread_local! {
        static CAP_CACHE: RefCell<Vec<(String, u64, i32, u64, u64, f64)>> =
            const { RefCell::new(Vec::new()) };
    }
    let mat = cr.matrix();
    let (dsx, dsy) = cr.target().device_scale();
    let eff_sx = (mat.xx().hypot(mat.yx()) * dsx).to_bits();
    let eff_sy = (mat.xy().hypot(mat.yy()) * dsy).to_bits();
    let size_bits = size_px.to_bits();
    let w_tag = weight_tag(weight);
    if let Some(hit) = CAP_CACHE.with(|cell| {
        cell.borrow()
            .iter()
            .find(|(fam, s, w, sx, sy, _)| {
                *s == size_bits && *w == w_tag && *sx == eff_sx && *sy == eff_sy && fam == font_family
            })
            .map(|(_, _, _, _, _, h)| *h)
    }) {
        return hit;
    }
    let layout = make_layout(cr, font_family, size_px, weight, "0H", false);
    layout.set_single_paragraph_mode(true);
    let (ink, _) = layout.extents();
    let pango_scale = f64::from(SCALE);
    let cap_h = (f64::from(layout.baseline()) - f64::from(ink.y())) / pango_scale;
    let res = if cap_h > 0.5 { cap_h } else { size_px * 0.72 };
    CAP_CACHE.with(|cell| {
        let mut vec = cell.borrow_mut();
        if vec.len() >= 64 {
            vec.remove(0);
        }
        vec.push((font_family.to_owned(), size_bits, w_tag, eff_sx, eff_sy, res));
    });
    res
}

#[allow(clippy::too_many_arguments)]
fn draw_text_optical_y(
    cr: &Context,
    font_family: &str,
    size_px: f64,
    weight: Weight,
    text: &str,
    x: f64,
    center_y: f64,
    width: f64,
    align: Alignment,
    ellipsize: bool,
    tabular: bool,
    fg: Rgb,
    shadow: Rgb,
    alpha: f64,
) -> Result<(), cairo::Error> {
    if alpha <= 0.004 || width <= 1.0 {
        return Ok(());
    }
    struct TextLayoutEntry {
        family: String,
        size_bits: u64,
        weight: i32,
        width_bits: u64,
        align_tag: u8,
        ellipsize: bool,
        tabular: bool,
        dsx: u64,
        dsy: u64,
        xx: u64,
        xy: u64,
        yx: u64,
        yy: u64,
        text: String,
        layout: PangoLayout,
        dy_offset: f64,
        dx_offset: f64,
    }
    thread_local! {
        static TEXT_LAYOUT_CACHE: RefCell<std::collections::HashMap<u64, TextLayoutEntry>> =
            RefCell::new(std::collections::HashMap::with_capacity(96));
    }
    let mat = cr.matrix();
    let (dsx, dsy) = cr.target().device_scale();
    let size_bits = size_px.to_bits();
    let w_tag = weight_tag(weight);
    let width_bits = width.to_bits();
    let align_tag = match align {
        Alignment::Left => 0u8,
        Alignment::Center => 1u8,
        Alignment::Right => 2u8,
        _ => 3u8,
    };
    let (dsx_b, dsy_b, xx_b, xy_b, yx_b, yy_b) = (
        dsx.to_bits(),
        dsy.to_bits(),
        mat.xx().to_bits(),
        mat.xy().to_bits(),
        mat.yx().to_bits(),
        mat.yy().to_bits(),
    );
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        font_family.hash(&mut h);
        size_bits.hash(&mut h);
        w_tag.hash(&mut h);
        width_bits.hash(&mut h);
        align_tag.hash(&mut h);
        ellipsize.hash(&mut h);
        tabular.hash(&mut h);
        dsx_b.hash(&mut h);
        dsy_b.hash(&mut h);
        xx_b.hash(&mut h);
        xy_b.hash(&mut h);
        yx_b.hash(&mut h);
        yy_b.hash(&mut h);
        text.hash(&mut h);
        h.finish()
    };

    let cached_hit = TEXT_LAYOUT_CACHE.with(|cell| {
        cell.borrow().get(&hash).and_then(|e| {
            (e.size_bits == size_bits
                && e.weight == w_tag
                && e.width_bits == width_bits
                && e.align_tag == align_tag
                && e.ellipsize == ellipsize
                && e.tabular == tabular
                && e.dsx == dsx_b
                && e.dsy == dsy_b
                && e.xx == xx_b
                && e.xy == xy_b
                && e.yx == yx_b
                && e.yy == yy_b
                && e.family == font_family
                && e.text == text)
                .then(|| (e.layout.clone(), e.dx_offset, e.dy_offset))
        })
    });
    if let Some((layout, dx_offset, dy_offset)) = cached_hit {
        pangocairo::functions::update_layout(cr, &layout);
        show_layout_with_shadow(cr, &layout, x + dx_offset, center_y - dy_offset, fg, shadow, alpha);
        return Ok(());
    }

    let layout = make_layout(cr, font_family, size_px, weight, text, tabular);
    layout.set_single_paragraph_mode(true);
    let pango_scale = f64::from(SCALE);
    let cap_h = measure_cap_height(cr, font_family, size_px, weight);
    let baseline = f64::from(layout.baseline()) / pango_scale;
    let dy_offset = baseline - cap_h * 0.5;
    let draw_y = center_y - dy_offset;

    let dx_offset = if align == Alignment::Center {
        let (ink, logical) = layout.extents();
        let ink_x = f64::from(ink.x()) / pango_scale;
        let ink_w = if ink.width() > 0 {
            f64::from(ink.width()) / pango_scale
        } else {
            f64::from(logical.width()) / pango_scale
        };
        if ellipsize && ink_w > width {
            layout.set_alignment(align);
            layout.set_width((width * pango_scale).round() as i32);
            layout.set_ellipsize(EllipsizeMode::End);
            0.0
        } else {
            (width - ink_w) * 0.5 - ink_x
        }
    } else {
        layout.set_alignment(align);
        layout.set_width((width * pango_scale).round() as i32);
        if ellipsize {
            layout.set_ellipsize(EllipsizeMode::End);
        }
        0.0
    };
    let draw_x = x + dx_offset;

    TEXT_LAYOUT_CACHE.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.len() >= 192 {
            map.clear();
        }
        map.insert(
            hash,
            TextLayoutEntry {
                family: font_family.to_owned(),
                size_bits,
                weight: w_tag,
                width_bits,
                align_tag,
                ellipsize,
                tabular,
                dsx: dsx_b,
                dsy: dsy_b,
                xx: xx_b,
                xy: xy_b,
                yx: yx_b,
                yy: yy_b,
                text: text.to_owned(),
                layout: layout.clone(),
                dy_offset,
                dx_offset,
            },
        );
    });

    show_layout_with_shadow(cr, &layout, draw_x, draw_y, fg, shadow, alpha);
    Ok(())
}

fn normalized_font_family(font: &str) -> String {
    let trimmed = font.trim();
    if trimmed.is_empty() {
        String::from("Sans")
    } else {
        trimmed.to_owned()
    }
}

fn configure_crisp_context(cr: &Context) {
    thread_local! {
        static CRISP_OPTS: Option<cairo::FontOptions> = {
            let Ok(mut opts) = cairo::FontOptions::new() else {
                return None;
            };
            opts.set_antialias(cairo::Antialias::Gray);
            opts.set_hint_style(cairo::HintStyle::Slight);
            opts.set_hint_metrics(cairo::HintMetrics::On);
            Some(opts)
        };
    }
    cr.set_antialias(cairo::Antialias::Best);
    CRISP_OPTS.with(|opts| {
        if let Some(opts) = opts {
            cr.set_font_options(opts);
        }
    });
}

pub fn current_clock_and_date() -> (String, String) {
    if let Ok(now) = glib::DateTime::now_local() {
        let time = now
            .format("%H:%M")
            .map(|s| s.to_string())
            .unwrap_or_else(|_| String::from("00:00"));
        let date = now
            .format("%a, %b %-d")
            .map(|s| s.to_string())
            .unwrap_or_default();
        return (time, date);
    }
    (String::from("00:00"), String::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bento_rects_fit_inside_expanded_shell_without_overlap() {
        let r = bento_rects();
        let all = [
            r.wifi,
            r.bluetooth,
            r.send,
            r.caffeine,
            r.notifications,
            r.clipboard,
            r.battery,
        ];
        for rect in all {
            assert!(rect.x >= SIDE_PAD - 0.01);
            assert!(rect.y >= HEADER_H);
            assert!(rect.x + rect.w <= EXPANDED_WIDTH - SIDE_PAD + 0.01);
            assert!(rect.y + rect.h <= EXPANDED_HEIGHT - 12.0 + 0.01);
        }
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                let separated = a.x + a.w <= b.x + 0.01
                    || b.x + b.w <= a.x + 0.01
                    || a.y + a.h <= b.y + 0.01
                    || b.y + b.h <= a.y + 0.01;
                assert!(separated, "overlapping bento rects: {a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn workspace_windowing_keeps_active_visible() {
        let ws = WorkspaceState::normalized((1..=12).collect(), 10);
        let vis = visible_workspaces(&ws);
        assert_eq!(vis.len(), MAX_VISIBLE_DOTS);
        assert!(vis.contains(&10));
        assert_eq!(vis[visible_active_index(&ws)], 10);
    }

    #[test]
    fn clock_is_optically_centered_in_minimized_pill() {
        let font = "Sans";
        let clock_only_w = measure_clock_only_width(font);
        let ws_label_w = measure_ws_label_width(font);
        let clock_pill_w = compute_clock_pill_width(clock_only_w, false);
        let ws_pill_w = compute_ws_pill_width(4, ws_label_w, false);
        let palette = Palette::default();
        let material = Material {
            translucency: 80,
            compositor_blur: false,
            high_contrast: false,
        };

        let surf_w = 200;
        let surf_h = 80;
        let shell_left = 40.0;
        let shell_top = 15.0;

        for time in ["00:00", "11:11", "13:40", "23:59"] {
            let mut surf =
                cairo::ImageSurface::create(cairo::Format::ARgb32, surf_w, surf_h).unwrap();
            {
                let cr = Context::new(&surf).unwrap();
                configure_crisp_context(&cr);
                let data = IslandData {
                    workspaces: WorkspaceState::demo(),
                    system: SystemSnapshot::demo(),
                    caffeine_active: false,
                    clock_text: time.to_string(),
                    date_text: String::from("Thu, Dec 3"),
                    clock_only_w,
                    ws_label_w,
                    battery_pct_w: 36.0,
                    clock_pill_width: clock_pill_w,
                    ws_pill_width: ws_pill_w,
                    transfer: TransferPanel::default(),
                    status: StatusPanel::default(),
                    tray: TrayPanel::default(),
                    charge: SilkMotion::at(0.78),
                    inline_error: None,
            changes: Changes::default(),
                };
                let motion = Motion::new(clock_pill_w, ws_pill_w, &[1, 2, 3, 4], 2, 1_000, false);
                draw_header(
                    &cr,
                    shell_left,
                    shell_top,
                    clock_pill_w,
                    &data,
                    &motion,
                    false,
                    &palette,
                    material,
                    font,
                    1.0,
                )
                .unwrap();
            }
            surf.flush();
            let stride = surf.stride() as usize;
            let bytes = surf.data().unwrap();
            let mut min_x = surf_w;
            let mut max_x = 0;
            let mut min_y = surf_h;
            let mut max_y = 0;
            for y in 0..surf_h {
                for x in 0..surf_w {
                    let a = bytes[y as usize * stride + x as usize * 4 + 3];
                    if a > 32 {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            assert!(max_x > min_x && max_y > min_y, "clock '{time}' drew no pixels");
            let ink_cx = f64::from(min_x + max_x + 1) * 0.5;
            let ink_cy = f64::from(min_y + max_y + 1) * 0.5;
            let pill_cx = shell_left + clock_pill_w * 0.5;
            let pill_cy = shell_top + PILL_HEIGHT * 0.5;
            assert!(
                (ink_cx - pill_cx).abs() <= 1.0,
                "clock '{time}' horizontally off-center: ink_cx={ink_cx:.2}, pill_cx={pill_cx:.2}"
            );
            assert!(
                (ink_cy - pill_cy).abs() <= 1.0,
                "clock '{time}' vertically off-center: ink_cy={ink_cy:.2}, pill_cy={pill_cy:.2}"
            );
        }

        // Also verify horizontal centering when Caffeinator's mini coffee icon is shown.
        let caff_pill_w = compute_clock_pill_width(clock_only_w, true);
        let caff_ws_w = compute_ws_pill_width(4, ws_label_w, true);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, surf_w, surf_h).unwrap();
        {
            let cr = Context::new(&surf).unwrap();
            configure_crisp_context(&cr);
            let data = IslandData {
                workspaces: WorkspaceState::demo(),
                system: SystemSnapshot::demo(),
                caffeine_active: true,
                clock_text: String::from("13:40"),
                date_text: String::from("Thu, Dec 3"),
                clock_only_w,
                ws_label_w,
                battery_pct_w: 36.0,
                clock_pill_width: caff_pill_w,
                ws_pill_width: caff_ws_w,
                transfer: TransferPanel::default(),
                status: StatusPanel::default(),
                tray: TrayPanel::default(),
                charge: SilkMotion::at(0.78),
                inline_error: None,
            changes: Changes::default(),
            };
            let mut motion = Motion::new(caff_pill_w, caff_ws_w, &[1, 2, 3, 4], 2, 1_000, false);
            motion.set_caffeine(true, false);
            draw_header(
                &cr,
                shell_left,
                shell_top,
                caff_pill_w,
                &data,
                &motion,
                false,
                &palette,
                material,
                font,
                1.0,
            )
            .unwrap();
        }
        surf.flush();
        let stride = surf.stride() as usize;
        let bytes = surf.data().unwrap();
        let mut min_x = surf_w;
        let mut max_x = 0;
        for y in 0..surf_h {
            for x in 0..surf_w {
                if bytes[y as usize * stride + x as usize * 4 + 3] > 32 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        let ink_cx = f64::from(min_x + max_x + 1) * 0.5;
        let pill_cx = shell_left + caff_pill_w * 0.5;
        assert!(
            (ink_cx - pill_cx).abs() <= 1.0,
            "clock+coffee horizontally off-center: ink_cx={ink_cx:.2}, pill_cx={pill_cx:.2}"
        );
    }

    #[test]
    fn battery_percentage_and_date_are_optically_centered() {
        let font = "Sans";
        let palette = Palette::default();
        let surf_w = 180;
        let surf_h = 60;
        let target_cy = 30.0;

        // Battery percentage: centered both horizontally and vertically in its slot.
        let pct_x = 40.0;
        let pct_w = measure_text_width(font, 12.0, Weight::Semibold, "100%").ceil() + 2.0;
        for label in ["8%", "85%", "100%", "AC"] {
            let mut surf =
                cairo::ImageSurface::create(cairo::Format::ARgb32, surf_w, surf_h).unwrap();
            {
                let cr = Context::new(&surf).unwrap();
                configure_crisp_context(&cr);
                draw_text_optical_y(
                    &cr,
                    font,
                    12.0,
                    Weight::Semibold,
                    label,
                    pct_x,
                    target_cy,
                    pct_w,
                    Alignment::Center,
                    false,
                    true,
                    palette.text_primary,
                    palette.text_shadow,
                    1.0,
                )
                .unwrap();
            }
            surf.flush();
            let stride = surf.stride() as usize;
            let bytes = surf.data().unwrap();
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (surf_w, 0, surf_h, 0);
            for y in 0..surf_h {
                for x in 0..surf_w {
                    if bytes[y as usize * stride + x as usize * 4 + 3] > 32 {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            let ink_cx = f64::from(min_x + max_x + 1) * 0.5;
            let ink_cy = f64::from(min_y + max_y + 1) * 0.5;
            let slot_cx = pct_x + pct_w * 0.5;
            assert!(
                (ink_cx - slot_cx).abs() <= 1.0,
                "battery '{label}' horizontally off-center: ink_cx={ink_cx:.2}, slot_cx={slot_cx:.2}"
            );
            assert!(
                (ink_cy - target_cy).abs() <= 1.0,
                "battery '{label}' vertically off-center: ink_cy={ink_cy:.2}, target_cy={target_cy:.2}"
            );
        }

        // Cap-height optical centering: descenders (comma, g, p) must NOT shift cap tops upward.
        let render_top_y = |text: &str, size_px: f64| -> i32 {
            let mut surf =
                cairo::ImageSurface::create(cairo::Format::ARgb32, surf_w, surf_h).unwrap();
            {
                let cr = Context::new(&surf).unwrap();
                configure_crisp_context(&cr);
                draw_text_optical_y(
                    &cr,
                    font,
                    size_px,
                    Weight::Normal,
                    text,
                    12.0,
                    target_cy,
                    140.0,
                    Alignment::Left,
                    true,
                    false,
                    palette.text_suggestion,
                    palette.text_shadow,
                    1.0,
                )
                .unwrap();
            }
            surf.flush();
            let stride = surf.stride() as usize;
            let bytes = surf.data().unwrap();
            let mut min_y = surf_h;
            for y in 0..surf_h {
                for x in 0..surf_w {
                    if bytes[y as usize * stride + x as usize * 4 + 3] > 32 {
                        min_y = min_y.min(y);
                    }
                }
            }
            min_y
        };
        assert_eq!(
            render_top_y("Thu, Dec 3", 11.5),
            render_top_y("Thu Dec 3", 11.5),
            "comma descender should not shift date upward"
        );
        assert_eq!(
            render_top_y("Plugged in", 10.5),
            render_top_y("4h 20m left", 10.5),
            "g/p descenders should not shift battery detail upward"
        );
    }

    #[test]
    fn expanded_header_and_battery_strip_are_symmetrically_centered() {
        // Expanded header chrome centers on ROW1_Y * 0.5 (27.0).
        let header_mid = ROW1_Y * 0.5;
        let cap = workspace_capsule_rect(4, 1.0);
        let pin = pin_button_rect(EXPANDED_WIDTH);
        let power = power_button_rect(EXPANDED_WIDTH);
        assert!((cap.center().1 - header_mid).abs() <= 0.01);
        assert!((pin.center().1 - header_mid).abs() <= 0.01);
        assert!((power.center().1 - header_mid).abs() <= 0.01);
        assert!(
            power.x + power.w + HEADER_BTN_HIT_PAD * 2.0 < pin.x,
            "power and pin hit regions must not overlap: power={power:?}, pin={pin:?}"
        );

        // End-to-end battery strip: percentage text sits equidistant between icon and charge track.
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 80,
            compositor_blur: false,
            high_contrast: false,
        };
        let rect = bento_rects().battery;
        let pct_w = measure_text_width(font, 12.0, Weight::Semibold, "100%").ceil() + 2.0;
        let icon_cx = rect.x + SIDE_PAD + 10.265;
        let icon_right = icon_cx + 10.265;
        let pct_x = icon_right + 8.0;
        let track_x = pct_x + pct_w + 8.0;
        let slot_mid = (icon_right + track_x) * 0.5;

        // Render only the percentage label into a strip-sized surface and verify it lands on slot_mid.
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 400).unwrap();
        {
            let cr = Context::new(&surf).unwrap();
            configure_crisp_context(&cr);
            draw_text_optical_y(
                &cr,
                font,
                12.0,
                Weight::Semibold,
                "78%",
                pct_x,
                rect.y + 20.0,
                pct_w,
                Alignment::Center,
                false,
                true,
                palette.text_primary,
                palette.text_shadow,
                1.0,
            )
            .unwrap();
        }
        surf.flush();
        let stride = surf.stride() as usize;
        let bytes = surf.data().unwrap();
        let (mut min_x, mut max_x) = (400, 0);
        for y in 0..400 {
            for x in 0..400 {
                if bytes[y as usize * stride + x as usize * 4 + 3] > 32 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        let ink_cx = f64::from(min_x + max_x + 1) * 0.5;
        assert!(
            (ink_cx - slot_mid).abs() <= 1.0,
            "battery pct off-center between icon and track: ink_cx={ink_cx:.2}, slot_mid={slot_mid:.2}"
        );

        // End-to-end smoke render of draw_battery_strip (with performance switch + CPU/RAM/Storage) and draw_header.
        let strip_surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 460).unwrap();
        {
            let cr = Context::new(&strip_surf).unwrap();
            configure_crisp_context(&cr);
            let demo = SystemSnapshot::demo();
            let mut m = Motion::new(84.0, 178.0, &[1, 2, 3, 4], 2, 1_000, false);
            m.set_power_profile_index(demo.power_profile.active_index(), false);
            draw_battery_strip(
                &cr,
                rect,
                &demo.battery,
                &demo.power_profile,
                None,
                &demo.resources,
                pct_w,
                &SilkMotion::at(0.78),
                &m,
                &palette,
                material,
                font,
                1.0,
            )
            .unwrap();
        }

        let clock_only_w = measure_clock_only_width(font);
        let ws_label_w = measure_ws_label_width(font);
        let clock_pill_w = compute_clock_pill_width(clock_only_w, false);
        let ws_pill_w = compute_ws_pill_width(4, ws_label_w, false);
        let mut ws_surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 320, 80).unwrap();
        {
            let cr = Context::new(&ws_surf).unwrap();
            configure_crisp_context(&cr);
            let data = IslandData {
                workspaces: WorkspaceState::demo(),
                system: SystemSnapshot::demo(),
                caffeine_active: false,
                clock_text: String::from("13:55"),
                date_text: String::from("Thu, Dec 3"),
                clock_only_w,
                ws_label_w,
                battery_pct_w: pct_w,
                clock_pill_width: clock_pill_w,
                ws_pill_width: ws_pill_w,
                transfer: TransferPanel::default(),
                status: StatusPanel::default(),
                tray: TrayPanel::default(),
                charge: SilkMotion::at(0.78),
                inline_error: None,
            changes: Changes::default(),
            };
            let mut motion = Motion::new(clock_pill_w, ws_pill_w, &[1, 2, 3, 4], 1, 1_000, false);
            motion.set_workspace(&[1, 2, 3, 4], 1, 2, true, false);
            draw_header(
                &cr,
                20.0,
                15.0,
                ws_pill_w,
                &data,
                &motion,
                false,
                &palette,
                material,
                font,
                1.0,
            )
            .unwrap();
        }
        ws_surf.flush();
        let stride = ws_surf.stride() as usize;
        let bytes = ws_surf.data().unwrap();
        let ws_cap = workspace_capsule_rect(4, 0.0);
        let cap_right = (20.0 + ws_cap.x + ws_cap.w).ceil() as i32 + 2;
        let pill_right = (20.0 + ws_pill_w).floor() as i32;
        let (mut min_x, mut max_x) = (pill_right, cap_right);
        for y in 15..65 {
            for x in cap_right..pill_right {
                if bytes[y as usize * stride + x as usize * 4 + 3] > 32 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        let left_gap = f64::from(min_x) - (20.0 + ws_cap.x + ws_cap.w);
        let right_gap = (20.0 + ws_pill_w) - f64::from(max_x + 1);
        assert!(
            (left_gap - right_gap).abs() <= 2.0,
            "Workspace 2 not centered in switch pill: left_gap={left_gap:.2}, right_gap={right_gap:.2}"
        );
    }

    #[test]
    fn power_profile_switch_segments_fit_under_battery_and_hit_cleanly() {
        let batt = bento_rects().battery;
        let track = power_profile_track_rect(batt);
        // Directly below the battery row (y=20) and above the divider (y=76.5).
        assert!(track.y > batt.y + 26.0);
        assert!(track.y + track.h < batt.y + 76.0);
        assert!(track.x >= batt.x + SIDE_PAD - 0.01);
        assert!(track.x + track.w <= batt.x + batt.w - SIDE_PAD + 0.01);

        // Battery bar row and both resource telemetry rows remain non-interactive.
        assert_eq!(hit_power_profile_switch(batt, 3, batt.x + 60.0, batt.y + 20.0), None);
        assert_eq!(hit_power_profile_switch(batt, 3, batt.x + 60.0, batt.y + 95.0), None);
        assert_eq!(hit_power_profile_switch(batt, 3, batt.x + 60.0, batt.y + 130.0), None);

        // Progressive severity ramp stays calm <= 55%, warms 55..80%, and reaches full danger >= 96%.
        let palette = Palette::default();
        let mat = Material {
            translucency: 80,
            compositor_blur: false,
            high_contrast: false,
        };
        let (calm_col, _, calm_fill) = resource_meter_style(0.40, true, &palette, mat, 1.0);
        let (warn_col, _, warn_fill) = resource_meter_style(0.80, true, &palette, mat, 1.0);
        let (danger_col, _, danger_fill) = resource_meter_style(0.98, true, &palette, mat, 1.0);
        assert_eq!(calm_col, palette.text_suggestion);
        assert_eq!(warn_col, palette.accent_windows);
        assert_eq!(danger_col, StatusAccent::LowBattery.rgb(&palette));
        assert!(calm_fill < warn_fill && warn_fill < danger_fill);

        for count in [2usize, 3usize] {
            let mut prev_right = track.x;
            for idx in 0..count {
                let seg = power_profile_segment_rect(track, count, idx);
                assert!(seg.x >= prev_right - 0.01);
                assert!(seg.x + seg.w <= track.x + track.w - POWER_TRACK_PAD + 0.01);
                let (cx, cy) = seg.center();
                assert_eq!(
                    hit_power_profile_switch(batt, count, cx, cy),
                    Some(ControlId::PowerProfile(idx))
                );
                prev_right = seg.x + seg.w;
            }
        }
    }

    #[test]
    fn renders_expanded_bento_with_system_telemetry() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 80,
            compositor_blur: false,
            high_contrast: false,
        };
        let scale = 2.0;
        let pad = 20.0;
        let logical_w = EXPANDED_WIDTH + pad * 2.0;
        let logical_h = EXPANDED_HEIGHT + pad * 2.0;
        let px_w = (logical_w * scale) as i32;
        let px_h = (logical_h * scale) as i32;

        let render_snapshot = |system: SystemSnapshot, palette: &Palette| -> cairo::ImageSurface {
            let clock_only_w = measure_clock_only_width(font);
            let ws_label_w = measure_ws_label_width(font);
            let pct_w = measure_text_width(font, 12.0, Weight::Semibold, "100%").ceil() + 2.0;
            let clock_pill_w = compute_clock_pill_width(clock_only_w, false);
            let ws_pill_w = compute_ws_pill_width(4, ws_label_w, false);
            let charge = SilkMotion::at(battery_fraction(&system.battery));
            let data = IslandData {
                workspaces: WorkspaceState::demo(),
                system,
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
                tray: TrayPanel::default(),
                charge,
                inline_error: None,
            changes: Changes::default(),
            };
            let mut motion = Motion::new(clock_pill_w, ws_pill_w, &[1, 2, 3, 4], 2, 1_000, false);
            motion.set_power_profile_index(data.system.power_profile.active_index(), false);
            motion.set_expanded(true, false);
            let mut pose = motion.pose();
            pose.top_y = pad;

            let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, px_w, px_h).unwrap();
            {
                let cr = Context::new(&surf).unwrap();
                configure_crisp_context(&cr);
                cr.scale(scale, scale);
                let cx = logical_w * 0.5;
                pose.draw_shell(&cr, cx, palette, material, 0.0, 0.0, None)
                    .unwrap();
                let left = cx - pose.width * 0.5;
                draw_header(
                    &cr, left, pose.top_y, pose.width, &data, &motion, false, palette, material,
                    font, 1.0,
                )
                .unwrap();
                let frame = Frame {
                    scale,
                    screen_center_x: cx,
                    data: &data,
                    motion: &motion,
                    pinned: false,
                    palette,
                    material,
                    font,
                };
                cr.translate(left, pose.top_y);
                frame.paint_body(&cr, 1.0, &mut Cards::default()).unwrap();
            }
            surf
        };

        let save_png = |surf: &mut cairo::ImageSurface, path: &str| {
            surf.flush();
            let stride = surf.stride() as usize;
            let data = surf.data().unwrap();
            let mut rgba = Vec::with_capacity((px_w * px_h * 4) as usize);
            for y in 0..px_h as usize {
                for x in 0..px_w as usize {
                    let i = y * stride + x * 4;
                    let (b, g, r, a) = (data[i], data[i + 1], data[i + 2], data[i + 3]);
                    if a == 0 {
                        rgba.extend_from_slice(&[0, 0, 0, 0]);
                    } else if a == 255 {
                        rgba.extend_from_slice(&[r, g, b, 255]);
                    } else {
                        let a_f = f64::from(a);
                        rgba.push(((f64::from(r) * 255.0 / a_f).round()).clamp(0.0, 255.0) as u8);
                        rgba.push(((f64::from(g) * 255.0 / a_f).round()).clamp(0.0, 255.0) as u8);
                        rgba.push(((f64::from(b) * 255.0 / a_f).round()).clamp(0.0, 255.0) as u8);
                        rgba.push(a);
                    }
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
            pixbuf.savev(path, "png", &[]).unwrap();
        };

        let mut normal = render_snapshot(SystemSnapshot::demo(), &palette);
        if let Ok(path) = std::env::var("REISLAND_PREVIEW_OUT") {
            save_png(&mut normal, &path);
        }

        let mut stressed = SystemSnapshot::demo();
        stressed.battery.percent = 14;
        stressed.battery.detail = String::from("38m left");
        stressed.resources = ResourceUsage {
            cpu_percent: Some(92),
            ram_percent: Some(88),
            storage_percent: Some(100),
            cpu_temp_c: Some(92),
            gpu_percent: Some(94),
            fan_speed: Some(FanSpeed::from_rpm(5600, Some(6000))),
        };
        let mut high = render_snapshot(stressed, &palette);
        if let Ok(path) = std::env::var("REISLAND_PREVIEW_HIGH_OUT") {
            save_png(&mut high, &path);
        }

        if let Ok(dir) = std::env::var("REISLAND_PREVIEW_THEMES_DIR") {
            std::fs::create_dir_all(&dir).unwrap();
            for theme in reko_lib::appearance::builtin_themes() {
                if let Ok(pal) = theme.colors.to_palette() {
                    let mut surf = render_snapshot(SystemSnapshot::demo(), &pal);
                    let out = format!("{dir}/{}.png", theme.id);
                    save_png(&mut surf, &out);
                }
            }
        }

        if let Ok(dir) = std::env::var("REISLAND_PREVIEW_THEMES_HIGH_DIR") {
            std::fs::create_dir_all(&dir).unwrap();
            let mut stressed = SystemSnapshot::demo();
            stressed.battery.percent = 14;
            stressed.battery.detail = String::from("38m left");
            stressed.resources = ResourceUsage {
                cpu_percent: Some(92),
                ram_percent: Some(88),
                storage_percent: Some(96),
                cpu_temp_c: Some(92),
                gpu_percent: Some(94),
                fan_speed: Some(FanSpeed::from_rpm(5600, Some(6000))),
            };
            for theme in reko_lib::appearance::builtin_themes() {
                if let Ok(pal) = theme.colors.to_palette() {
                    let mut surf = render_snapshot(stressed.clone(), &pal);
                    let out = format!("{dir}/{}.png", theme.id);
                    save_png(&mut surf, &out);
                }
            }
        }
    }

    #[test]
    fn header_alphas_stagger_compact_overlay_without_ghosting() {
        // 1. Clock <-> compact status pill: outgoing clears completely before incoming appears.
        for i in 0..=100 {
            let b = i as f64 / 100.0;
            let a = compute_header_alphas(0.0, b, false, 0.0, 0.0, 0.0);
            assert!(
                a.status.min(a.clock) == 0.0,
                "clock and status overlapped at blend={b}: status={}, clock={}",
                a.status,
                a.clock
            );
            assert_eq!(a.ws_capsule_vis, 0.0);
            assert_eq!(a.ws_label, 0.0);
        }
        let at_clock = compute_header_alphas(0.0, 0.0, false, 0.0, 0.0, 0.0);
        assert_eq!(at_clock.clock, 1.0);
        assert_eq!(at_clock.status, 0.0);
        let at_status = compute_header_alphas(0.0, 1.0, false, 0.0, 0.0, 0.0);
        assert_eq!(at_status.clock, 0.0);
        assert_eq!(at_status.status, 1.0);

        // 2. Active status pill <-> expanded header: badge clears before workspace dots & clock.
        for i in 0..=100 {
            let t = i as f64 / 100.0;
            let a = compute_header_alphas(0.0, 1.0, false, t, t, 0.0);
            assert!(
                a.status.min(a.ws_capsule_vis) == 0.0,
                "status badge and workspace dots overlapped at t={t}: status={}, ws={}",
                a.status,
                a.ws_capsule_vis
            );
            assert!(
                a.status.min(a.clock) == 0.0,
                "status and expanded clock overlapped at t={t}: status={}, clock={}",
                a.status,
                a.clock
            );
        }
        let at_expanded = compute_header_alphas(0.0, 1.0, false, 1.0, 1.0, 0.0);
        assert_eq!(at_expanded.status, 0.0);
        assert_eq!(at_expanded.ws_capsule_vis, 1.0);
        assert_eq!(at_expanded.clock, 1.0);

        // 3. Active status pill <-> workspace switch: no overlap with dots or "Workspace N",
        //    and resting clock never blips in during the switch.
        for i in 0..=100 {
            let flash = i as f64 / 100.0;
            let a = compute_header_alphas(0.0, 1.0, false, 0.0, flash, flash);
            assert!(
                a.status.min(a.ws_capsule_vis) == 0.0,
                "status and ws capsule overlapped at flash={flash}"
            );
            assert!(
                a.status.min(a.ws_label) == 0.0,
                "status and ws label overlapped at flash={flash}"
            );
            assert_eq!(a.clock, 0.0, "clock blipped at flash={flash}: {}", a.clock);
        }
    }

    #[test]
    fn renders_big_view_bluetooth_framed_states() {
        use crate::system::{BluetoothDevice, BluetoothStatus};
        use gtk::cairo::{Format, ImageSurface};

        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: false,
            high_contrast: false,
        };
        let font = "Sans";
        let states = [
            BluetoothStatus {
                powered: true,
                connected: true,
                detail: String::from("WH-1000XM5 · 82%"),
                devices: vec![BluetoothDevice {
                    mac: String::from("00:11:22:33:44:55"),
                    name: String::from("WH-1000XM5"),
                    kind: BluetoothDeviceKind::Headphones,
                    battery: Some(82),
                    charging: false,
                }],
            },
            BluetoothStatus {
                powered: true,
                connected: true,
                detail: String::from("DualSense · 64%"),
                devices: vec![BluetoothDevice {
                    mac: String::from("AA:BB:CC:DD:EE:FF"),
                    name: String::from("DualSense"),
                    kind: BluetoothDeviceKind::Controller,
                    battery: Some(64),
                    charging: true,
                }],
            },
            BluetoothStatus {
                powered: true,
                connected: true,
                detail: String::from("MX Master · 14%"),
                devices: vec![BluetoothDevice {
                    mac: String::from("11:22:33:44:55:66"),
                    name: String::from("MX Master 3S"),
                    kind: BluetoothDeviceKind::Mouse,
                    battery: Some(14),
                    charging: false,
                }],
            },
            BluetoothStatus {
                powered: true,
                connected: true,
                detail: String::from("JBL Flip 6"),
                devices: vec![BluetoothDevice {
                    mac: String::from("22:33:44:55:66:77"),
                    name: String::from("JBL Flip 6"),
                    kind: BluetoothDeviceKind::Speaker,
                    battery: None,
                    charging: false,
                }],
            },
            BluetoothStatus {
                powered: true,
                connected: false,
                detail: String::from("On · Idle"),
                devices: Vec::new(),
            },
        ];

        let scale = 2.0;
        let card_w = 170.0;
        let card_h = 62.0;
        let gap = 16.0;
        let pad = 20.0;
        let total_w = pad * 2.0 + card_w * states.len() as f64 + gap * (states.len() - 1) as f64;
        let total_h = pad * 2.0 + card_h;
        let px_w = (total_w * scale).ceil() as i32;
        let px_h = (total_h * scale).ceil() as i32;

        let mut surf = ImageSurface::create(Format::ARgb32, px_w, px_h).unwrap();
        {
            let cr = Context::new(&surf).unwrap();
            configure_crisp_context(&cr);
            cr.scale(scale, scale);
            color(&cr, (0.09, 0.07, 0.06), 1.0);
            cr.paint().unwrap();

            for (idx, bt) in states.iter().enumerate() {
                let x = pad + idx as f64 * (card_w + gap);
                let y = pad;
                let shell = ShellPose {
                    x_offset: 0.0,
                    width: card_w + 12.0,
                    height: card_h + 12.0,
                    radius: 20.0,
                    top_y: y - 6.0,
                    open: 1.0,
                };
                shell
                    .draw_shell(&cr, x + card_w * 0.5, &palette, material, 0.0, 0.0, None)
                    .unwrap();

                let primary = bt.connected.then(|| bt.primary()).flatten();
                let well = primary.map(|dev| HeroWellProgress {
                    fraction: dev.battery.map(|pct| f64::from(pct.min(100)) / 100.0),
                    state_color: bt_battery_color(&palette, dev.battery, dev.charging),
                    charging: dev.charging && dev.battery.is_some(),
                    tint_subtitle: is_bt_low_battery(dev.battery, dev.charging),
                });
                let kind = primary.map_or(BluetoothDeviceKind::Generic, |dev| dev.kind);
                draw_hero_card_inner(
                    &cr,
                    Rect {
                        x,
                        y,
                        w: card_w,
                        h: card_h,
                    },
                    "Bluetooth",
                    &bt.detail,
                    false,
                    bt.connected || bt.powered,
                    palette.accent_action,
                    well,
                    0.0,
                    0.0,
                    &palette,
                    material,
                    font,
                    1.0,
                    |cr, cx, cy, col, a| draw_bt_device_icon(cr, cx, cy, kind, col, a),
                )
                .unwrap();
            }
        }
        surf.flush();
        let stride = surf.stride() as usize;
        let bytes = surf.data().unwrap();
        assert!(bytes.iter().any(|&b| b > 80));

        if let Ok(path) = std::env::var("REISLAND_BT_BIG_PREVIEW_OUT") {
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

#[cfg(test)]
mod perf_bench {
    use super::*;
    use crate::status::{
        ProgressStyle, StatusAccent, StatusBody, StatusIcon, StatusKey, StatusPill, StatusPriority,
    };
    use gtk::cairo::{Context, Format, ImageSurface};
    use gtk::gdk_pixbuf::{Colorspace, Pixbuf};
    use std::fs;
    use std::hint::black_box;
    use std::path::Path;
    use std::time::Instant;

    struct BenchResult {
        name: String,
        iters: usize,
        mean_us: f64,
        median_us: f64,
        p95_us: f64,
        p99_us: f64,
        min_us: f64,
    }

    struct DiffResult {
        name: String,
        width: i32,
        height: i32,
        max_channel_diff: u8,
        mean_abs_diff: f64,
        rmse: f64,
        pct_changed: f64,
    }

    fn summarize(name: String, mut samples: Vec<u128>) -> BenchResult {
        samples.sort_unstable();
        let n = samples.len().max(1);
        let sum: u128 = samples.iter().sum();
        BenchResult {
            name,
            iters: n,
            mean_us: (sum as f64 / n as f64) / 1000.0,
            median_us: samples[n / 2] as f64 / 1000.0,
            p95_us: samples[((n * 95) / 100).min(n - 1)] as f64 / 1000.0,
            p99_us: samples[((n * 99) / 100).min(n - 1)] as f64 / 1000.0,
            min_us: samples[0] as f64 / 1000.0,
        }
    }

    fn run_bench(name: &str, warmup: usize, iters: usize, mut f: impl FnMut(usize)) -> BenchResult {
        for i in 0..warmup {
            f(i);
        }
        let mut samples = Vec::with_capacity(iters);
        for i in 0..iters {
            let t0 = Instant::now();
            f(i);
            samples.push(t0.elapsed().as_nanos());
        }
        summarize(name.to_owned(), samples)
    }

    fn golden(name: &str, surf: &mut ImageSurface, diffs: &mut Vec<DiffResult>) {
        let Ok(dir) = std::env::var("PERF_GOLDEN_DIR") else {
            return;
        };
        let mode = std::env::var("PERF_GOLDEN_MODE").unwrap_or_default();
        surf.flush();
        let (w, h) = (surf.width(), surf.height());
        let stride = surf.stride() as usize;
        let data = surf.data().unwrap();
        let mut packed = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h as usize {
            packed.extend_from_slice(&data[y * stride..y * stride + (w as usize) * 4]);
        }
        let path = Path::new(&dir).join(format!("{name}.raw"));
        if mode == "save" {
            fs::create_dir_all(&dir).unwrap();
            let mut blob = Vec::with_capacity(8 + packed.len());
            blob.extend_from_slice(&w.to_le_bytes());
            blob.extend_from_slice(&h.to_le_bytes());
            blob.extend_from_slice(&packed);
            fs::write(&path, blob).unwrap();
        } else if mode == "compare" {
            let expected =
                fs::read(&path).unwrap_or_else(|e| panic!("missing golden {}: {e}", path.display()));
            let ew = i32::from_le_bytes(expected[0..4].try_into().unwrap());
            let eh = i32::from_le_bytes(expected[4..8].try_into().unwrap());
            assert_eq!((w, h), (ew, eh), "golden size mismatch for {name}");
            let exp = &expected[8..];
            let mut max_diff = 0u8;
            let mut sum_abs = 0u64;
            let mut sum_sq = 0u64;
            let mut changed = 0usize;
            let px_count = (w * h) as usize;
            for p in 0..px_count {
                let b = p * 4;
                let mut any = false;
                for c in 0..4 {
                    let d = packed[b + c].abs_diff(exp[b + c]);
                    if d > 0 {
                        any = true;
                        max_diff = max_diff.max(d);
                        sum_abs += u64::from(d);
                        sum_sq += u64::from(d) * u64::from(d);
                    }
                }
                if any {
                    changed += 1;
                }
            }
            let ch = (px_count * 4) as f64;
            diffs.push(DiffResult {
                name: name.to_owned(),
                width: w,
                height: h,
                max_channel_diff: max_diff,
                mean_abs_diff: sum_abs as f64 / ch,
                rmse: (sum_sq as f64 / ch).sqrt(),
                pct_changed: (changed as f64 / px_count as f64) * 100.0,
            });
        }
    }

    fn synth_pixbuf(size: i32, seed: u8) -> Pixbuf {
        let mut rgba = Vec::with_capacity((size * size * 4) as usize);
        for y in 0..size {
            for x in 0..size {
                let dx = x - size / 2;
                let dy = y - size / 2;
                let dist2 = dx * dx + dy * dy;
                let r_lim = (size / 2 - 2) * (size / 2 - 2);
                if dist2 <= r_lim {
                    rgba.push(((x as u8).wrapping_mul(5)).wrapping_add(seed));
                    rgba.push(((y as u8).wrapping_mul(6)).wrapping_add(seed));
                    rgba.push(210);
                    rgba.push(255);
                } else {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        Pixbuf::from_bytes(
            &glib::Bytes::from_owned(rgba),
            Colorspace::Rgb,
            true,
            8,
            size,
            size,
            size * 4,
        )
    }

    thread_local! {
        static CARDS: RefCell<Cards> = RefCell::default();
    }

    fn render_full_frame(
        surf: &ImageSurface,
        scale: f64,
        logical_w: f64,
        data: &IslandData,
        motion: &Motion,
        palette: &Palette,
        material: Material,
        font: &str,
    ) {
        render_clipped_frame(
            surf, None, scale, logical_w, data, motion, palette, material, font,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_clipped_frame(
        surf: &ImageSurface,
        clip: Option<(i32, i32, i32, i32)>,
        scale: f64,
        logical_w: f64,
        data: &IslandData,
        motion: &Motion,
        palette: &Palette,
        material: Material,
        font: &str,
    ) {
        let cr = Context::new(surf).unwrap();
        if let Some((x, y, w, h)) = clip {
            cr.rectangle(f64::from(x), f64::from(y), f64::from(w), f64::from(h));
            cr.clip();
        }
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.paint().unwrap();
        cr.set_operator(cairo::Operator::Over);

        if motion.pose().open <= 0.002 {
            return;
        }
        configure_crisp_context(&cr);
        cr.scale(scale, scale);
        let frame = Frame {
            scale,
            screen_center_x: logical_w * 0.5,
            data,
            motion,
            pinned: false,
            palette,
            material,
            font,
        };
        CARDS.with(|cards| frame.paint(&cr, &mut cards.borrow_mut())).unwrap();
    }

    fn base_data(font: &str) -> IslandData {
        let clock_only_w = measure_clock_only_width(font);
        let ws_label_w = measure_ws_label_width(font);
        let battery_pct_w = measure_text_width(font, 12.0, Weight::Semibold, "100%").ceil() + 2.0;
        let clock_pill_width = compute_clock_pill_width(clock_only_w, false);
        let ws_pill_width = compute_ws_pill_width(4, ws_label_w, false);
        IslandData {
            workspaces: WorkspaceState::demo(),
            system: SystemSnapshot::demo(),
            caffeine_active: false,
            clock_text: String::from("13:55"),
            date_text: String::from("Thu, Dec 3"),
            clock_only_w,
            ws_label_w,
            battery_pct_w,
            clock_pill_width,
            ws_pill_width,
            transfer: TransferPanel::default(),
            status: StatusPanel::default(),
            tray: TrayPanel::default(),
            charge: SilkMotion::at(0.78),
            inline_error: None,
            changes: Changes::default(),
        }
    }

    fn charging_menu(font: &str) -> (IslandData, Motion) {
        let mut data = base_data(font);
        data.system.battery.kind = BatteryKind::Charging;
        data.system.battery.detail = String::from("Charging · 48m to full");
        data.tray.set_items(TrayItem::demo_items(), false);
        data.charge.retarget(0.78, SilkFlow::Running, true);
        for _ in 0..300 {
            data.charge.advance(1.0 / 144.0);
        }
        let mut motion = Motion::new(
            data.clock_pill_width,
            data.ws_pill_width,
            &[1, 2, 3, 4],
            2,
            1_000,
            false,
        );
        motion.set_expanded_height(data.tray.expanded_height(false), false);
        motion.set_expanded(true, false);
        (data, motion)
    }

    /// The same steps `Island::draw` takes when only the meter was invalidated.
    fn render_meter_frame(
        surf: &ImageSurface,
        scale: f64,
        data: &IslandData,
        motion: &Motion,
        palette: &Palette,
        material: Material,
        font: &str,
    ) {
        let surface_w = surf.width();
        let (bar, (x0, y0, x1, y1)) =
            resting_meter(motion, data, palette, font, surface_w, scale).expect("menu at rest");
        let cr = Context::new(surf).unwrap();
        cr.rectangle(
            f64::from(x0),
            f64::from(y0),
            f64::from(x1 - x0),
            f64::from(y1 - y0),
        );
        cr.clip();
        assert!(clip_is_within(&cr, (x0, y0, x1, y1)));
        cr.set_operator(cairo::Operator::Source);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.paint().unwrap();
        cr.set_operator(cairo::Operator::Over);
        configure_crisp_context(&cr);
        cr.scale(scale, scale);
        motion
            .pose()
            .draw_shell(
                &cr,
                f64::from(surface_w) / scale * 0.5,
                palette,
                material,
                motion.hover_blend(),
                motion.ws_flash_blend(),
                data.status
                    .rim_tint(palette, (1.0 - motion.ws_strip_visibility()).clamp(0.0, 1.0)),
            )
            .unwrap();
        repaint_meter(&cr, &bar, &data.charge, palette, material).unwrap();
    }

    #[test]
    fn repainting_only_the_meter_matches_a_full_frame() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        for scale in [1.0, 1.2, 1.5, 2.0] {
            let (mut data, motion) = charging_menu(font);
            let surface = || {
                ImageSurface::create(Format::ARgb32, (500.0 * scale) as i32, (520.0 * scale) as i32)
                    .unwrap()
            };
            let logical_w = f64::from(surface().width()) / scale;
            let mut partial = surface();
            render_full_frame(
                &partial, scale, logical_w, &data, &motion, &palette, material, font,
            );
            for step in 0..80 {
                if step == 40 {
                    data.charge.retarget(0.78, SilkFlow::Drifting, true);
                }
                data.charge.advance(1.0 / 144.0);
                data.changes.mark_meter();
                render_meter_frame(&partial, scale, &data, &motion, &palette, material, font);
            }
            let mut full = surface();
            render_full_frame(
                &full, scale, logical_w, &data, &motion, &palette, material, font,
            );
            let (a, b) = (partial.data().unwrap(), full.data().unwrap());
            let worst = a.iter().zip(b.iter()).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(worst <= Some(1), "meter repaint drifted at {scale}x: {worst:?}");
        }
    }

    #[test]
    fn repainting_only_the_battery_card_matches_a_full_frame() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        for scale in [1.0, 1.2, 1.5, 2.0] {
            let (mut data, motion) = charging_menu(font);
            let size = ((500.0 * scale) as i32, (520.0 * scale) as i32);
            let logical_w = f64::from(size.0) / scale;
            let surface = || ImageSurface::create(Format::ARgb32, size.0, size.1).unwrap();
            let mut partial = surface();
            render_full_frame(
                &partial, scale, logical_w, &data, &motion, &palette, material, font,
            );
            data.system.resources.cpu_percent = Some(91);
            data.system.resources.fan_speed = Some(FanSpeed::from_rpm(5200, None));
            data.system.battery.percent = 79;
            data.system.battery.detail = String::from("Charging · 46m to full");
            data.charge.retarget(0.79, SilkFlow::Running, true);
            data.charge.advance(1.0 / 144.0);
            data.changes.mark_meter();

            let r = resting_battery_card(&motion, &data, size.0, scale).expect("menu at rest");
            let (x0, y0, x1, y1) =
                widget_area((r.x - 1.0, r.y - 1.0, r.w + 2.0, r.h + 2.0), scale);
            let clip = (x0, y0, x1 - x0, y1 - y0);
            render_clipped_frame(
                &partial, Some(clip), scale, logical_w, &data, &motion, &palette, material, font,
            );
            let mut full = surface();
            render_full_frame(
                &full, scale, logical_w, &data, &motion, &palette, material, font,
            );
            let (a, b) = (partial.data().unwrap(), full.data().unwrap());
            let worst = a.iter().zip(b.iter()).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(worst <= Some(1), "card repaint drifted at {scale}x: {worst:?}");
        }
    }

    #[test]
    fn charge_meter_moves_only_on_the_charger() {
        let font = "Sans";
        let flags = |animate, high_contrast| AppearanceFlags {
            animate,
            high_contrast,
            translucency: 70,
            blur_enabled: true,
            ui_scale: 1.0,
        };
        let (mut data, motion) = charging_menu(font);
        assert!(Island::body_visible(&motion) && data.cards_visible());

        for (kind, animate, high_contrast, flowing) in [
            (BatteryKind::Charging, true, false, true),
            (BatteryKind::Charging, false, false, false),
            (BatteryKind::Charging, true, true, false),
            (BatteryKind::Discharging, true, false, false),
            (BatteryKind::Full, true, false, true),
            (BatteryKind::Full, false, false, false),
            (BatteryKind::Full, true, true, false),
            (BatteryKind::NotCharging, true, false, false),
        ] {
            data.system.battery.kind = kind;
            data.sync_charge(flags(animate, high_contrast), false);
            assert_eq!(data.charge.is_animating(), flowing, "{kind:?}");
        }

        // Unplugging in view folds the ribbons away over a few frames, then stops asking for more.
        data.system.battery.kind = BatteryKind::Charging;
        data.sync_charge(flags(true, false), false);
        data.system.battery.kind = BatteryKind::Discharging;
        data.sync_charge(flags(true, false), true);
        assert!(data.charge.advance(1.0 / 144.0));
        assert!((0..600).any(|_| !data.charge.advance(1.0 / 144.0)));
    }

    /// Every frame of the island appearing, opening its menu and closing it, with its drawing time.
    fn lens_frames(scale: f64, mut each: impl FnMut(&Motion, &mut ImageSurface, f64)) {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material { translucency: 60, compositor_blur: true, high_contrast: false };
        let mut data = base_data(font);
        data.tray.set_items(TrayItem::demo_items(), false);
        let mut motion = Motion::new(
            data.clock_pill_width,
            data.ws_pill_width,
            &[1, 2, 3, 4],
            2,
            1_000,
            true,
        );
        motion.set_expanded_height(data.tray.expanded_height(false), false);
        motion.set_power_profile_index(Some(1), false);
        let (w, h) = ((700.0 * scale) as i32, (700.0 * scale) as i32);
        let mut surface = ImageSurface::create(Format::ARgb32, w, h).unwrap();
        let logical_w = f64::from(w) / scale;
        CARDS.with(|cards| *cards.borrow_mut() = Cards::default());
        for expanded in [false, true, false] {
            motion.set_expanded(expanded, true);
            for frame in 0..400 {
                let moving = motion.advance(1.0 / 144.0, true);
                let started = Instant::now();
                render_full_frame(
                    &surface, scale, logical_w, &data, &motion, &palette, material, font,
                );
                each(&motion, &mut surface, started.elapsed().as_secs_f64() * 1000.0);
                if !moving {
                    break;
                }
                assert!(frame < 399, "the island never came to rest");
            }
        }
    }

    #[test]
    fn moving_glass_hands_over_to_the_resting_shell_without_a_visible_step() {
        let mut previous: Option<(bool, Vec<u8>)> = None;
        let mut handovers = 0;
        lens_frames(1.2, |motion, surface, _| {
            let rests = motion.lift() == 0.0;
            let pixels = surface.data().unwrap().to_vec();
            if let Some((rested, before)) = &previous
                && *rested != rests
                && rests
            {
                let step = before.iter().zip(&pixels).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                assert!(step <= 32, "the island jumps by {step} when it comes to rest");
                handovers += 1;
            }
            previous = Some((rests, pixels));
        });
        assert_eq!(handovers, 3);
    }

    #[test]
    fn repainting_only_what_moved_covers_every_changed_pixel() {
        let scale = 1.2;
        let mut previous: Option<(Vec<u8>, Option<(i32, i32, i32, i32)>)> = None;
        lens_frames(scale, |motion, surface, _| {
            let (w, h) = (surface.width(), surface.height());
            let stride = surface.stride() as usize;
            let area = Island::painted_widget_rect(motion, w, h, scale);
            let pixels = surface.data().unwrap().to_vec();
            if let Some((before, earlier)) = &previous {
                let inside = |x: i32, y: i32| {
                    [area, *earlier]
                        .iter()
                        .flatten()
                        .any(|r| x >= r.0 && y >= r.1 && x < r.2 && y < r.3)
                };
                for (i, (a, b)) in before.iter().zip(&pixels).enumerate() {
                    let (x, y) = ((i % stride / 4) as i32, (i / stride) as i32);
                    assert!(a == b || inside(x, y), "pixel {x},{y} changed outside the repaint");
                }
            }
            previous = Some((pixels, area));
        });
    }

    #[test]
    fn cards_drawn_from_their_picture_match_cards_drawn_directly() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material { translucency: 60, compositor_blur: true, high_contrast: false };
        for scale in [1.0, 1.2, 1.5, 2.0] {
            let mut data = base_data(font);
            data.tray.set_items(TrayItem::demo_items(), false);
            let mut motion =
                Motion::new(data.clock_pill_width, data.ws_pill_width, &[1, 2, 3, 4], 2, 1_000, false);
            motion.set_expanded_height(data.tray.expanded_height(false), false);
            motion.set_expanded(true, false);
            let size = (500.0 * scale) as i32;
            let draw = |data: &IslandData, motion: &Motion| {
                let mut surface = ImageSurface::create(Format::ARgb32, size, size).unwrap();
                let logical_w = f64::from(size) / scale;
                render_full_frame(&surface, scale, logical_w, data, motion, &palette, material, font);
                surface.data().unwrap().to_vec()
            };
            // Change one thing after another and compare with a picture started from nothing.
            let steps: [&dyn Fn(&mut IslandData, &mut Motion); 6] = [
                &|_, _| {},
                &|_, motion| {
                    motion.set_hovered(true, Some(ControlId::Wifi), true);
                    motion.advance(0.02, true);
                },
                &|_, motion| {
                    motion.set_pressed(Some(ControlId::Wifi));
                    motion.advance(0.02, true);
                },
                &|data, motion| {
                    data.caffeine_active = true;
                    data.changes.mark(Card::Caffeine);
                    motion.set_caffeine(true, true);
                    motion.advance(0.05, true);
                },
                &|_, motion| {
                    motion.set_power_profile_index(Some(2), true);
                    motion.advance(0.05, true);
                },
                &|data, _| {
                    data.system.notifications.count += 1;
                    data.changes.mark(Card::Notifications);
                },
            ];
            CARDS.with(|cards| *cards.borrow_mut() = Cards::default());
            for (i, step) in steps.iter().enumerate() {
                step(&mut data, &mut motion);
                let updated = draw(&data, &motion);
                let kept = CARDS.with(|cards| std::mem::take(&mut *cards.borrow_mut()));
                let fresh = draw(&data, &motion);
                let worst = updated.iter().zip(&fresh).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                assert!(worst <= 2, "step {i} at {scale}x left something out of date: {worst}");
                CARDS.with(|cards| *cards.borrow_mut() = kept);
            }
        }
    }

    /// Every frame of a tray menu opening, turning its pages and closing, with its drawing time.
    fn tray_menu_frames(scale: f64, mut each: impl FnMut(&str, &IslandData, &Motion, &mut ImageSurface, f64)) {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material { translucency: 60, compositor_blur: true, high_contrast: false };
        let mut data = base_data(font);
        data.tray.set_items(TrayItem::demo_items(), false);
        let mut motion =
            Motion::new(data.clock_pill_width, data.ws_pill_width, &[1, 2, 3, 4], 2, 1_000, false);
        motion.set_expanded_height(data.tray.expanded_height(false), false);
        motion.set_expanded(true, false);
        let mut surface =
            ImageSurface::create(Format::ARgb32, (420.0 * scale) as i32, (560.0 * scale) as i32).unwrap();
        let logical_w = f64::from(surface.width()) / scale;
        let service = data.tray.items[1].service_id.clone();
        let page = |parent| {
            let mut page = TrayMenuPage::demo_menu(&service, "Player", parent);
            if parent == 0 {
                for i in 0..6 {
                    let mut extra = page.items[0].clone();
                    (extra.id, extra.label) = (500 + i, format!("Playlist {i}"));
                    page.items.push(extra);
                }
            }
            page
        };
        CARDS.with(|cards| *cards.borrow_mut() = Cards::default());
        for what in ["rest", "open", "submenu", "back", "next page", "close"] {
            match what {
                "open" => data.tray.open_menu_page(page(0), false, true),
                "submenu" => data.tray.open_menu_page(page(100), true, true),
                "back" => data.tray.pop_menu(true),
                "next page" => assert!(data.tray.step_menu_page(1, true)),
                "close" => data.tray.close_menu(true),
                _ => {}
            }
            for frame in 0..300 {
                let moving = data.tray.advance(1.0 / 144.0, true);
                let started = Instant::now();
                render_full_frame(&surface, scale, logical_w, &data, &motion, &palette, material, font);
                each(what, &data, &motion, &mut surface, started.elapsed().as_secs_f64() * 1000.0);
                if !moving {
                    break;
                }
                assert!(frame < 299, "{what} never came to rest");
            }
        }
    }

    #[test]
    fn tray_menu_pours_in_and_rests_exactly_like_a_freshly_drawn_one() {
        for scale in [1.0, 1.2, 2.0] {
            let mut first = Vec::new();
            let mut last: Option<(String, Vec<u8>)> = None;
            let mut poured = 0;
            tray_menu_frames(scale, |what, data, motion, surface, _| {
                let pixels = surface.data().unwrap().to_vec();
                if what == "rest" {
                    first.clone_from(&pixels);
                }
                let resting = !data.tray.page_turning() && matches!(data.tray.menu_blend.value, 0.0 | 1.0);
                if resting {
                    // Nothing of the way there may stay behind.
                    let kept = CARDS.with(|cards| std::mem::take(&mut *cards.borrow_mut()));
                    let palette = Palette::default();
                    let material =
                        Material { translucency: 60, compositor_blur: true, high_contrast: false };
                    let fresh = ImageSurface::create(Format::ARgb32, surface.width(), surface.height()).unwrap();
                    let logical_w = f64::from(surface.width()) / scale;
                    render_full_frame(&fresh, scale, logical_w, data, motion, &palette, material, "Sans");
                    let mut fresh = fresh;
                    assert!(pixels == *fresh.data().unwrap(), "{what} at {scale}x left traces");
                    CARDS.with(|cards| *cards.borrow_mut() = kept);
                    if let Some((_, before)) = last.as_ref().filter(|(w, _)| w == what) {
                        let step = before.iter().zip(&pixels).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
                        assert!(step <= 24, "{what} at {scale}x jumps by {step} at the end");
                    }
                } else {
                    poured += 1;
                }
                last = Some((what.to_owned(), pixels));
            });
            assert!(poured > 120, "{poured}");
            assert!(last.unwrap().1 == first, "closing the menu must bring the cards back unchanged");
        }
    }

    #[test]
    #[ignore]
    fn tray_menu_frame_times() {
        for scale in [1.0, 1.2, 2.0] {
            let mut times = Vec::new();
            for _ in 0..4 {
                tray_menu_frames(scale, |_, _, _, _, ms| times.push(ms));
            }
            times.sort_by(f64::total_cmp);
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
            println!("scale {scale}: mean {mean:.2} ms, 99% under {:.2} ms, worst {:.2} ms", at(0.99), at(1.0));
        }
    }

    #[test]
    #[ignore]
    fn lens_frame_times() {
        for scale in [1.0, 1.2, 2.0] {
            let mut times = Vec::new();
            for _ in 0..4 {
                lens_frames(scale, |_, _, ms| times.push(ms));
            }
            times.sort_by(f64::total_cmp);
            let mean = times.iter().sum::<f64>() / times.len() as f64;
            let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
            println!(
                "scale {scale}: mean {mean:.2} ms, 99% under {:.2} ms, worst {:.2} ms over {} frames",
                at(0.99),
                at(1.0),
                times.len()
            );
        }
    }

    #[test]
    #[ignore]
    fn perf_bench_suite() {
        let font = "Sans";
        let palette = Palette::default();
        let material = Material {
            translucency: 70,
            compositor_blur: true,
            high_contrast: false,
        };
        let logical_w = 1220.0;
        let logical_h = 618.0;
        let mut results = Vec::new();
        let mut diffs = Vec::new();

        for (scale_tag, scale) in [("1x", 1.0_f64), ("1.2x", 1.2_f64), ("2x", 2.0_f64)] {
            let px_w = (logical_w * scale) as i32;
            let px_h = (logical_h * scale) as i32;
            let mut surf = ImageSurface::create(Format::ARgb32, px_w, px_h).unwrap();

            // 1. collapsed_clock_steady
            {
                let data = base_data(font);
                let motion = Motion::new(
                    data.clock_pill_width,
                    data.ws_pill_width,
                    &[1, 2, 3, 4],
                    1,
                    1_000,
                    false,
                );
                let name = format!("collapsed_clock_steady_{scale_tag}");
                results.push(run_bench(&name, 20, 300, |_| {
                    render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                    black_box(motion.pose().width);
                }));
                render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                golden(&name, &mut surf, &mut diffs);
            }

            // 2. workspace_switch_anim
            {
                let data = base_data(font);
                let mut motion = Motion::new(
                    data.clock_pill_width,
                    data.ws_pill_width,
                    &[1, 2, 3, 4],
                    1,
                    1_000,
                    false,
                );
                motion.set_workspace(&[1, 2, 3, 4], 1, 2, true, true);
                motion.advance(0.06, true);
                let name = format!("workspace_switch_anim_{scale_tag}");
                results.push(run_bench(&name, 20, 250, |i| {
                    let mut m = Motion::new(
                        data.clock_pill_width,
                        data.ws_pill_width,
                        &[1, 2, 3, 4],
                        1,
                        1_000,
                        false,
                    );
                    m.set_workspace(&[1, 2, 3, 4], 1, 2, true, true);
                    m.advance(0.01 + (i % 20) as f64 * 0.008, true);
                    render_full_frame(&surf, scale, logical_w, &data, &m, &palette, material, font);
                }));
                render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                golden(&name, &mut surf, &mut diffs);
            }

            // 3. expanded_bento_with_8_tray_icons
            {
                let mut data = base_data(font);
                let mut tray_items = TrayItem::demo_items();
                tray_items.extend(TrayItem::demo_items().into_iter().take(3));
                for (i, item) in tray_items.iter_mut().enumerate() {
                    item.icon = Some(synth_pixbuf(40, (i as u8) * 31));
                }
                data.tray.set_items(tray_items, false);
                let target_h = data.tray.expanded_height(false);
                let mut motion = Motion::new(
                    data.clock_pill_width,
                    data.ws_pill_width,
                    &[1, 2, 3, 4],
                    2,
                    1_000,
                    false,
                );
                motion.set_expanded_height(target_h, false);
                motion.set_expanded(true, false);
                motion.set_hovered(true, Some(ControlId::Wifi), false);
                let name = format!("expanded_bento_with_8_tray_icons_{scale_tag}");
                results.push(run_bench(&name, 15, 200, |_| {
                    render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                }));
                render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                golden(&name, &mut surf, &mut diffs);
            }

            // 3b. charging menu: a full frame, then the meter-only frame used while it flows
            {
                let (mut data, motion) = charging_menu(font);
                let name = format!("expanded_bento_charging_full_{scale_tag}");
                results.push(run_bench(&name, 15, 200, |_| {
                    data.charge.advance(1.0 / 144.0);
                    data.changes.mark_meter();
                    render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                }));
                let name = format!("battery_card_poll_{scale_tag}");
                let r = resting_battery_card(&motion, &data, surf.width(), scale).unwrap();
                let (x0, y0, x1, y1) = widget_area((r.x - 1.0, r.y - 1.0, r.w + 2.0, r.h + 2.0), scale);
                results.push(run_bench(&name, 15, 200, |_| {
                    render_clipped_frame(
                        &surf, Some((x0, y0, x1 - x0, y1 - y0)), scale, logical_w, &data, &motion,
                        &palette, material, font,
                    );
                }));
                let name = format!("charge_meter_frame_{scale_tag}");
                results.push(run_bench(&name, 100, 2_000, |_| {
                    data.charge.advance(1.0 / 144.0);
                    data.changes.mark_meter();
                    render_meter_frame(&surf, scale, &data, &motion, &palette, material, font);
                }));
            }

            // 3c. the meter-only frame while the battery is full and still plugged in
            {
                let (mut data, motion) = charging_menu(font);
                data.system.battery.kind = BatteryKind::Full;
                data.system.battery.percent = 100;
                data.system.battery.detail = String::from("Full · Plugged in");
                data.charge.retarget(1.0, SilkFlow::Drifting, false);
                let name = format!("full_meter_frame_{scale_tag}");
                results.push(run_bench(&name, 100, 2_000, |_| {
                    data.charge.advance(1.0 / 144.0);
                    data.changes.mark_meter();
                    render_meter_frame(&surf, scale, &data, &motion, &palette, material, font);
                }));
            }

            // 4. expanded_bento_morph
            {
                let mut data = base_data(font);
                let mut tray_items = TrayItem::demo_items();
                for (i, item) in tray_items.iter_mut().enumerate() {
                    item.icon = Some(synth_pixbuf(40, (i as u8) * 29));
                }
                data.tray.set_items(tray_items, false);
                let target_h = data.tray.expanded_height(false);
                let mut g_motion = Motion::new(
                    data.clock_pill_width,
                    data.ws_pill_width,
                    &[1, 2, 3, 4],
                    2,
                    1_000,
                    false,
                );
                g_motion.set_expanded_height(target_h, false);
                g_motion.set_expanded(true, true);
                g_motion.advance(0.08, true);

                let name = format!("expanded_bento_morph_{scale_tag}");
                results.push(run_bench(&name, 15, 200, |i| {
                    let mut m = Motion::new(
                        data.clock_pill_width,
                        data.ws_pill_width,
                        &[1, 2, 3, 4],
                        2,
                        1_000,
                        false,
                    );
                    m.set_expanded_height(target_h, false);
                    m.set_expanded(true, true);
                    m.advance(0.02 + (i % 15) as f64 * 0.01, true);
                    render_full_frame(&surf, scale, logical_w, &data, &m, &palette, material, font);
                }));
                render_full_frame(&surf, scale, logical_w, &data, &g_motion, &palette, material, font);
                golden(&name, &mut surf, &mut diffs);
            }

            // 5. status_pill_osd_charging_snake
            {
                let mut data = base_data(font);
                let charging = StatusPill {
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
                };
                data.status.set(Some(charging), false);
                let pw = data.status.pill_width(font).unwrap();
                let mut motion = Motion::new(pw, data.ws_pill_width, &[1, 2, 3, 4], 1, 1_000, false);
                motion.set_pill_widths(pw, data.ws_pill_width, false);
                let name = format!("status_pill_osd_charging_snake_{scale_tag}");
                results.push(run_bench(&name, 20, 250, |_| {
                    data.status.advance(1.0 / 144.0, true, true);
                    render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                }));
                data.status = StatusPanel::default();
                let charging_g = StatusPill {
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
                };
                data.status.set(Some(charging_g), false);
                data.status.advance(0.15, true, true);
                render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                golden(&name, &mut surf, &mut diffs);
            }

            // 6. transfer_active_snake
            {
                let mut data = base_data(font);
                let tr = Transfer {
                    id: "tx-1".into(),
                    title: "Sending archive.tar.zst".into(),
                    detail: "124 MB / 256 MB".into(),
                    pending: false,
                    progress: Some(0.54),
                };
                data.transfer.set(Some(tr), false);
                let pw = data.transfer.pill_width(font, data.clock_only_w, false);
                let mut motion = Motion::new(pw, data.ws_pill_width, &[1, 2, 3, 4], 1, 1_000, false);
                motion.set_pill_widths(pw, data.ws_pill_width, false);
                let name = format!("transfer_active_snake_{scale_tag}");
                results.push(run_bench(&name, 20, 250, |_| {
                    data.transfer.advance(1.0 / 144.0, true, true, false);
                    render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                }));
                data.transfer = TransferPanel::default();
                data.transfer.set(
                    Some(Transfer {
                        id: "tx-1".into(),
                        title: "Sending archive.tar.zst".into(),
                        detail: "124 MB / 256 MB".into(),
                        pending: false,
                        progress: Some(0.54),
                    }),
                    false,
                );
                data.transfer.advance(0.20, true, true, false);
                render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                golden(&name, &mut surf, &mut diffs);
            }

            // 7. tray_menu_open
            {
                let mut data = base_data(font);
                data.tray.set_items(TrayItem::demo_items(), false);
                data.tray.open_menu_page(
                    TrayMenuPage::demo_menu("demo.chat/StatusNotifierItem", "Messages", 0),
                    false,
                    false,
                );
                let target_h = data.tray.expanded_height(false);
                let mut motion = Motion::new(
                    data.clock_pill_width,
                    data.ws_pill_width,
                    &[1, 2, 3, 4],
                    2,
                    1_000,
                    false,
                );
                motion.set_expanded_height(target_h, false);
                motion.set_expanded(true, false);
                motion.set_hovered(true, Some(ControlId::TrayMenuItem(1)), false);
                let name = format!("tray_menu_open_{scale_tag}");
                results.push(run_bench(&name, 15, 200, |_| {
                    render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                }));
                render_full_frame(&surf, scale, logical_w, &data, &motion, &palette, material, font);
                golden(&name, &mut surf, &mut diffs);
            }
        }

        let mut json = String::from("{\n  \"project\": \"ReIsland\",\n  \"benchmarks\": [\n");
        for (i, r) in results.iter().enumerate() {
            let fps_med = if r.median_us > 0.0 { 1_000_000.0 / r.median_us } else { 0.0 };
            println!(
                "BENCH ReIsland {} iters={} mean={:.2}us median={:.2}us p95={:.2}us p99={:.2}us fps_med={:.1}",
                r.name, r.iters, r.mean_us, r.median_us, r.p95_us, r.p99_us, fps_med
            );
            if i > 0 {
                json.push_str(",\n");
            }
            json.push_str(&format!(
                "    {{\"name\":\"{}\",\"iters\":{},\"mean_us\":{:.3},\"median_us\":{:.3},\"p95_us\":{:.3},\"p99_us\":{:.3},\"min_us\":{:.3}}}",
                r.name, r.iters, r.mean_us, r.median_us, r.p95_us, r.p99_us, r.min_us
            ));
        }
        json.push_str("\n  ],\n  \"golden_diffs\": [\n");
        for (i, d) in diffs.iter().enumerate() {
            println!(
                "GOLDEN ReIsland {} {}x{} max_diff={} mean_abs={:.4} rmse={:.4} pct_changed={:.3}%",
                d.name, d.width, d.height, d.max_channel_diff, d.mean_abs_diff, d.rmse, d.pct_changed
            );
            if i > 0 {
                json.push_str(",\n");
            }
            json.push_str(&format!(
                "    {{\"name\":\"{}\",\"width\":{},\"height\":{},\"max_channel_diff\":{},\"mean_abs_diff\":{:.6},\"rmse\":{:.6},\"pct_changed\":{:.4}}}",
                d.name, d.width, d.height, d.max_channel_diff, d.mean_abs_diff, d.rmse, d.pct_changed
            ));
        }
        json.push_str("\n  ]\n}\n");
        if let Ok(out) = std::env::var("PERF_BENCH_OUT") {
            if let Some(p) = Path::new(&out).parent() {
                fs::create_dir_all(p).unwrap();
            }
            fs::write(&out, json).unwrap();
        }
    }
}
