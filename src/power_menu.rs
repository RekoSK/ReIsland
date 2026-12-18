//! Custom ReCircles power menu generator and theme-synchronized Cairo icon renderer.
//!
//! Keeps the power menu strictly as a user-editable ReCircles custom menu JSON
//! (`<reko-config>/menus/reisland-power.json`, not built into ReCircles) with five
//! crisp vector-rendered HiDPI icons tinted from the active ReLib `Palette`.

use std::f64::consts::{PI, TAU};
use std::fs;
use std::path::{Path, PathBuf};

use gtk::cairo::{self, Context, Format, ImageSurface, LineCap, LineJoin};
use gtk::glib;
use reko_lib::appearance::{write_atomic, Palette, Rgb};
use serde::Serialize;
use serde_json::Value;

pub const POWER_MENU_NAME: &str = "reisland-power";
const ICONS_SUBDIR: &str = "icons/reisland-power";
const ICON_PX: i32 = 128;

/// ReCircles renders `pixbuf` icons scaled to `plate - 5.0` (27px on a 32px ring plate),
/// whereas built-in 24×24 Cairo vector glyphs render at `icon_size = 20px`. Scaling our
/// 24×24 logical canvas by `20 / 27` centers the glyph at the exact optical size of
/// native ReCircles icons.
const GLYPH_OPTICAL_SCALE: f64 = 20.0 / 27.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerAction {
    Shutdown,
    Reboot,
    Sleep,
    Logout,
    Lock,
}

impl PowerAction {
    pub const ALL: [Self; 5] = [
        Self::Shutdown,
        Self::Reboot,
        Self::Sleep,
        Self::Logout,
        Self::Lock,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Shutdown => "Shutdown",
            Self::Reboot => "Reboot",
            Self::Sleep => "Sleep",
            Self::Logout => "Logout",
            Self::Lock => "Lock",
        }
    }

    pub fn file_stem(self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::Reboot => "reboot",
            Self::Sleep => "sleep",
            Self::Logout => "logout",
            Self::Lock => "lock",
        }
    }

    pub fn command(self) -> &'static str {
        match self {
            Self::Shutdown => "systemctl poweroff",
            Self::Reboot => "systemctl reboot",
            Self::Sleep => "systemctl suspend",
            Self::Logout => {
                "if command -v hyprctl >/dev/null 2>&1 && [ -n \"$HYPRLAND_INSTANCE_SIGNATURE\" ]; then hyprctl dispatch exit; else loginctl terminate-session \"${XDG_SESSION_ID:-}\"; fi"
            }
            Self::Lock => {
                "if command -v hyprlock >/dev/null 2>&1; then pidof hyprlock >/dev/null 2>&1 || hyprlock; else loginctl lock-session; fi"
            }
        }
    }

    /// Semantic ReCircles accent token used on hover/focus/press (matching the main menu
    /// monochrome-at-rest -> per-item-accent-on-hover behavior).
    pub fn accent_token(self) -> &'static str {
        match self {
            Self::Shutdown => "windows",
            Self::Reboot => "wifi",
            Self::Sleep => "notifications",
            Self::Logout => "clipboard",
            Self::Lock => "bluetooth",
        }
    }
}

#[derive(Serialize)]
struct CustomMenuJson {
    title: &'static str,
    items: Vec<CustomMenuItemJson>,
}

#[derive(Serialize)]
struct CustomMenuItemJson {
    label: &'static str,
    icon: String,
    accent: &'static str,
    monochrome_icon: bool,
    left_click: &'static str,
}

pub fn icons_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(ICONS_SUBDIR)
}

pub fn icon_path(config_dir: &Path, action: PowerAction) -> PathBuf {
    icons_dir(config_dir).join(format!("{}.png", action.file_stem()))
}

pub fn menu_json_path(config_dir: &Path) -> PathBuf {
    config_dir
        .join("menus")
        .join(format!("{POWER_MENU_NAME}.json"))
}

fn has_existing_menu(config_dir: &Path) -> bool {
    config_dir
        .join(format!("{POWER_MENU_NAME}.json"))
        .is_file()
        || menu_json_path(config_dir).is_file()
}

fn accent_stamp_path(config_dir: &Path) -> PathBuf {
    icons_dir(config_dir).join(".accent")
}

fn format_accent_stamp((r, g, b): Rgb) -> String {
    format!("{:016x}{:016x}{:016x}\n", r.to_bits(), g.to_bits(), b.to_bits())
}

/// Render and atomically write all 5 monochrome power menu icons tinted with the
/// active theme's `accent_custom` (matching other ReCircles menus at rest; ReCircles
/// uses their alpha channel to smoothly shift color toward each item's `accent` on hover).
pub fn sync_icons(config_dir: &Path, palette: &Palette) -> Result<(), String> {
    let dir = icons_dir(config_dir);
    let stamp = format_accent_stamp(palette.accent_custom);
    let stamp_path = accent_stamp_path(config_dir);
    if fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str())
        && PowerAction::ALL
            .into_iter()
            .all(|action| icon_path(config_dir, action).is_file())
    {
        return Ok(());
    }
    fs::create_dir_all(&dir)
        .map_err(|err| format!("Could not create {}: {err}", dir.display()))?;
    for action in PowerAction::ALL {
        let png = render_icon_png(action, palette.accent_custom)?;
        let target = icon_path(config_dir, action);
        write_atomic(&dir, &target, &png)?;
    }
    write_atomic(&dir, &stamp_path, stamp.as_bytes())?;
    Ok(())
}

/// Upgrade an earlier auto-generated `menus/reisland-power.json` (which lacked
/// `monochrome_icon` and `accent`) in-place while preserving any custom commands.
fn upgrade_legacy_menu_if_needed(config_dir: &Path) -> Result<(), String> {
    let path = menu_json_path(config_dir);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let Ok(mut doc) = serde_json::from_str::<Value>(&raw) else {
        return Ok(());
    };
    if doc.get("title").and_then(Value::as_str) != Some("Power") {
        return Ok(());
    }
    let Some(items) = doc.get_mut("items").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    if items.len() != PowerAction::ALL.len() {
        return Ok(());
    }
    let matches_default_labels = items
        .iter()
        .zip(PowerAction::ALL)
        .all(|(item, action)| item.get("label").and_then(Value::as_str) == Some(action.label()));
    let missing_monochrome_meta = items
        .iter()
        .all(|item| item.get("accent").is_none() && item.get("monochrome_icon").is_none());
    if !matches_default_labels || !missing_monochrome_meta {
        return Ok(());
    }
    for (item, action) in items.iter_mut().zip(PowerAction::ALL) {
        if let Some(obj) = item.as_object_mut() {
            obj.insert(
                "accent".to_owned(),
                Value::String(action.accent_token().to_owned()),
            );
            obj.insert("monochrome_icon".to_owned(), Value::Bool(true));
        }
    }
    let mut json = serde_json::to_string_pretty(&doc)
        .map_err(|err| format!("Could not serialize power menu: {err}"))?;
    json.push('\n');
    let menus_dir = config_dir.join("menus");
    write_atomic(&menus_dir, &path, json.as_bytes())
}

/// Ensure both the monochrome icon PNGs and the custom ReCircles menu JSON exist.
/// Existing user-edited `reisland-power.json` files are preserved untouched while
/// icons stay synced with the active ReLib theme.
pub fn ensure_menu(config_dir: &Path, palette: &Palette) -> Result<(), String> {
    sync_icons(config_dir, palette)?;
    if has_existing_menu(config_dir) {
        return upgrade_legacy_menu_if_needed(config_dir);
    }
    let menu = CustomMenuJson {
        title: "Power",
        items: PowerAction::ALL
            .into_iter()
            .map(|action| CustomMenuItemJson {
                label: action.label(),
                icon: icon_path(config_dir, action).to_string_lossy().into_owned(),
                accent: action.accent_token(),
                monochrome_icon: true,
                left_click: action.command(),
            })
            .collect(),
    };
    let mut json = serde_json::to_string_pretty(&menu)
        .map_err(|err| format!("Could not serialize power menu: {err}"))?;
    json.push('\n');
    let path = menu_json_path(config_dir);
    let menus_dir = config_dir.join("menus");
    write_atomic(&menus_dir, &path, json.as_bytes())
}

fn render_icon_png(action: PowerAction, color: Rgb) -> Result<Vec<u8>, String> {
    let mut surf = ImageSurface::create(Format::ARgb32, ICON_PX, ICON_PX)
        .map_err(|err| format!("Could not create icon surface: {err}"))?;
    {
        let cr = Context::new(&surf)
            .map_err(|err| format!("Could not create cairo context: {err}"))?;
        cr.set_antialias(cairo::Antialias::Best);
        let dim = f64::from(ICON_PX);
        let glyph_px = dim * GLYPH_OPTICAL_SCALE;
        let offset = (dim - glyph_px) * 0.5;
        cr.translate(offset, offset);
        cr.scale(glyph_px / 24.0, glyph_px / 24.0);
        draw_power_action_glyph(&cr, action, color)
            .map_err(|err| format!("Could not render icon {:?}: {err}", action))?;
    }
    surface_to_png(&mut surf)
}

fn surface_to_png(surf: &mut ImageSurface) -> Result<Vec<u8>, String> {
    surf.flush();
    let w = surf.width();
    let h = surf.height();
    let stride = surf.stride() as usize;
    let data = surf
        .data()
        .map_err(|err| format!("Could not read icon pixels: {err}"))?;
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        for x in 0..w as usize {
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
        w,
        h,
        w * 4,
    );
    pixbuf
        .save_to_bufferv("png", &[])
        .map_err(|err| format!("Could not encode PNG icon: {err}"))
}

/// Crisp 24×24 vector glyphs matching ReCircles' native stroke weight and rounded geometry.
fn draw_power_action_glyph(
    cr: &Context,
    action: PowerAction,
    (r, g, b): Rgb,
) -> Result<(), cairo::Error> {
    cr.save()?;
    cr.set_source_rgba(r, g, b, 1.0);
    cr.set_line_width(1.8);
    cr.set_line_cap(LineCap::Round);
    cr.set_line_join(LineJoin::Round);

    match action {
        PowerAction::Shutdown => {
            // IEC 5009 power symbol: open circular arc + centered top vertical stem.
            let gap = 0.62; // ~35.5 deg half-gap on each side of -PI/2
            cr.new_sub_path();
            cr.arc(12.0, 12.6, 6.8, -PI * 0.5 + gap, PI * 1.5 - gap);
            cr.stroke()?;
            cr.move_to(12.0, 3.6);
            cr.line_to(12.0, 11.4);
            cr.stroke()?;
        }
        PowerAction::Reboot => {
            // Circular clockwise restart arrow with crisp open chevron head.
            let cx = 12.0;
            let cy = 12.0;
            let rad = 6.8;
            let start = 0.42; // bottom-right opening
            let end = -0.68; // top-right tip (~ -39 deg)
            cr.new_sub_path();
            cr.arc(cx, cy, rad, start, end + TAU);
            cr.stroke()?;

            // Arrowhead at the leading (end) point pointing along the clockwise tangent.
            let tip_x = cx + rad * end.cos();
            let tip_y = cy + rad * end.sin();
            cr.move_to(tip_x - 3.6, tip_y + 0.6);
            cr.line_to(tip_x, tip_y);
            cr.line_to(tip_x - 0.5, tip_y - 3.6);
            cr.stroke()?;
        }
        PowerAction::Sleep => {
            // Balanced crescent moon + delicate 4-point star sparkle and companion dot.
            cr.move_to(13.8, 4.4);
            cr.curve_to(9.1, 4.7, 5.5, 8.6, 5.8, 13.4);
            cr.curve_to(6.1, 17.9, 10.0, 20.8, 14.5, 20.1);
            cr.curve_to(16.5, 19.8, 18.2, 18.7, 19.3, 17.2);
            cr.curve_to(16.7, 17.7, 13.9, 16.5, 12.5, 14.1);
            cr.curve_to(11.0, 11.5, 11.5, 8.1, 13.8, 4.4);
            cr.close_path();
            cr.stroke()?;

            // Delicate filled 4-point star sparkle at upper-right.
            let (sx, sy, sr, si) = (17.9, 7.0, 2.5, 0.72);
            cr.new_sub_path();
            cr.move_to(sx, sy - sr);
            cr.curve_to(sx + si * 0.35, sy - si, sx + si, sy - si * 0.35, sx + sr, sy);
            cr.curve_to(sx + si, sy + si * 0.35, sx + si * 0.35, sy + si, sx, sy + sr);
            cr.curve_to(sx - si * 0.35, sy + si, sx - si, sy + si * 0.35, sx - sr, sy);
            cr.curve_to(sx - si, sy - si * 0.35, sx - si * 0.35, sy - si, sx, sy - sr);
            cr.close_path();
            cr.fill()?;

            cr.new_sub_path();
            cr.arc(19.5, 11.4, 0.95, 0.0, TAU);
            cr.fill()?;
        }
        PowerAction::Logout => {
            // Open door frame on the left + exiting right arrow.
            cr.move_to(10.6, 4.4);
            cr.line_to(6.6, 4.4);
            cr.curve_to(5.1, 4.4, 4.4, 5.2, 4.4, 6.6);
            cr.line_to(4.4, 17.4);
            cr.curve_to(4.4, 18.8, 5.1, 19.6, 6.6, 19.6);
            cr.line_to(10.6, 19.6);
            cr.stroke()?;

            cr.move_to(10.0, 12.0);
            cr.line_to(19.6, 12.0);
            cr.move_to(16.0, 8.4);
            cr.line_to(19.6, 12.0);
            cr.line_to(16.0, 15.6);
            cr.stroke()?;
        }
        PowerAction::Lock => {
            // Padlock: rounded body, arched shackle, centered keyhole.
            crate::motion::rounded_rect(cr, 5.4, 10.6, 13.2, 9.2, 2.5);
            cr.stroke()?;

            cr.new_sub_path();
            cr.move_to(8.2, 10.6);
            cr.line_to(8.2, 7.8);
            cr.arc(12.0, 7.8, 3.8, PI, 0.0);
            cr.line_to(15.8, 10.6);
            cr.stroke()?;

            cr.new_sub_path();
            cr.arc(12.0, 14.6, 1.2, 0.0, TAU);
            cr.fill()?;
            cr.set_line_width(1.65);
            cr.move_to(12.0, 15.2);
            cr.line_to(12.0, 17.2);
            cr.stroke()?;
        }
    }

    cr.restore()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::PixbufLoaderExt;
    use serde_json::Value;

    #[test]
    fn generates_valid_custom_menu_and_preserves_user_edits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let palette = Palette::default();

        ensure_menu(dir.path(), &palette).expect("create custom power menu");
        let json_path = menu_json_path(dir.path());
        assert!(json_path.is_file());

        let raw = fs::read_to_string(&json_path).expect("read menu json");
        let parsed: Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed["title"], "Power");
        let items = parsed["items"].as_array().expect("items array");
        assert_eq!(items.len(), 5);

        let expected = [
            ("Shutdown", "windows"),
            ("Reboot", "wifi"),
            ("Sleep", "notifications"),
            ("Logout", "clipboard"),
            ("Lock", "bluetooth"),
        ];
        for (item, (expected_label, expected_accent)) in items.iter().zip(expected) {
            assert_eq!(item["label"], expected_label);
            assert_eq!(item["accent"], expected_accent);
            assert_eq!(item["monochrome_icon"], true);
            let icon = item["icon"].as_str().expect("icon path");
            let icon_pb = PathBuf::from(icon);
            assert!(icon_pb.is_file(), "icon file missing: {icon}");
            let bytes = fs::read(&icon_pb).expect("read icon png");
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "valid PNG header");
            let cmd = item["left_click"].as_str().expect("left_click command");
            assert!(!cmd.trim().is_empty());
        }

        // Legacy v1 generated menu (without accent/monochrome_icon) upgrades seamlessly
        // while keeping any custom command edits intact.
        let legacy_json = serde_json::json!({
            "title": "Power",
            "items": [
                {"label": "Shutdown", "icon": "a.png", "left_click": "custom-shutdown"},
                {"label": "Reboot", "icon": "b.png", "left_click": "systemctl reboot"},
                {"label": "Sleep", "icon": "c.png", "left_click": "systemctl suspend"},
                {"label": "Logout", "icon": "d.png", "left_click": "hyprctl dispatch exit"},
                {"label": "Lock", "icon": "e.png", "left_click": "hyprlock"}
            ]
        });
        fs::write(&json_path, serde_json::to_string_pretty(&legacy_json).unwrap()).unwrap();
        ensure_menu(dir.path(), &palette).expect("upgrade legacy menu");
        let upgraded: Value =
            serde_json::from_str(&fs::read_to_string(&json_path).unwrap()).unwrap();
        assert_eq!(upgraded["items"][0]["left_click"], "custom-shutdown");
        assert_eq!(upgraded["items"][0]["accent"], "windows");
        assert_eq!(upgraded["items"][0]["monochrome_icon"], true);

        // User edits to the custom menu JSON must be preserved on subsequent syncs,
        // while icons update cleanly when the theme palette changes.
        let custom_json = "{\"title\":\"My Power\",\"items\":[]}\n";
        fs::write(&json_path, custom_json).expect("write user edit");
        let alt_palette = reko_lib::appearance::builtin_themes_slice()
            .iter()
            .find(|t| t.id == "midnight")
            .expect("midnight theme")
            .colors
            .to_palette()
            .expect("midnight palette");
        let before_icon = fs::read(icon_path(dir.path(), PowerAction::Shutdown)).unwrap();
        ensure_menu(dir.path(), &alt_palette).expect("resync with new palette");
        let after_json = fs::read_to_string(&json_path).expect("read preserved json");
        assert_eq!(after_json, custom_json);
        let after_icon = fs::read(icon_path(dir.path(), PowerAction::Shutdown)).unwrap();
        assert_ne!(before_icon, after_icon, "icon PNG should reflect new palette");
    }

    #[test]
    fn renders_all_five_icons_with_visible_centered_ink() {
        let palette = Palette::default();
        let out_dir = std::env::var("REISLAND_POWER_ICONS_OUT").ok();
        if let Some(ref d) = out_dir {
            fs::create_dir_all(d).unwrap();
        }
        for action in PowerAction::ALL {
            let png = render_icon_png(action, palette.accent_custom).expect("render png");
            if let Some(ref d) = out_dir {
                fs::write(Path::new(d).join(format!("{}.png", action.file_stem())), &png).unwrap();
            }
            let loader = gtk::gdk_pixbuf::PixbufLoader::new();
            loader.write(&png).unwrap();
            loader.close().unwrap();
            let pb = loader.pixbuf().expect("decoded pixbuf");
            assert_eq!(pb.width(), ICON_PX);
            assert_eq!(pb.height(), ICON_PX);
            // SAFETY: `pb` is uniquely owned in this test and has no concurrent writers while reading pixels.
            let pixels = unsafe { pb.pixels() };
            let non_empty = pixels.chunks_exact(4).filter(|px| px[3] > 32).count();
            assert!(
                non_empty > 200,
                "icon {:?} rendered too few visible pixels: {non_empty}",
                action
            );
        }
    }
}
