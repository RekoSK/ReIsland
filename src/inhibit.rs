//! Native Wayland idle inhibition (`zwp_idle_inhibit_manager_v1`), matching Waybar's
//! `idle_inhibitor` module behavior on Hyprland / `hypridle`.

use std::ffi::{c_char, c_void};

use gtk::{gdk, prelude::*};
use wayland_client::{
    backend::{Backend, ObjectId},
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_registry, wl_surface::WlSurface},
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1 as Manager,
    zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1 as Inhibitor,
};

#[link(name = "gdk-3")]
// SAFETY: Standard GDK Wayland C ABI symbols linked dynamically via gtk-3/gdk-3.
unsafe extern "C" {
    fn gdk_wayland_display_get_wl_display(display: *mut gdk::ffi::GdkDisplay) -> *mut c_void;
    fn gdk_wayland_window_get_wl_surface(window: *mut gdk::ffi::GdkWindow) -> *mut c_void;
    fn gdk_wayland_display_query_registry(
        display: *mut gdk::ffi::GdkDisplay,
        name: *const c_char,
    ) -> i32;
}

#[derive(Default)]
struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore Manager);
delegate_noop!(State: ignore Inhibitor);

/// Holds a Wayland `zwp_idle_inhibit_manager_v1` handle bound to a mapped GTK toplevel
/// so Caffeinator can create and destroy `zwp_idle_inhibitor_v1` on demand.
pub struct IdleInhibitor {
    conn: Connection,
    queue: EventQueue<State>,
    manager: Manager,
    surface: WlSurface,
    window: gdk::Window,
    surface_ptr: *mut c_void,
    inhibitor: Option<Inhibitor>,
}

impl IdleInhibitor {
    /// Attach to a realized/mapped GTK window on Wayland.
    /// Returns `None` if the compositor does not advertise `zwp_idle_inhibit_manager_v1`.
    pub fn attach(widget: &gtk::Window) -> Option<Self> {
        let window = widget.window()?;
        let display = window.display();
        let display_ptr = display.as_ptr();
        // SAFETY: `display_ptr` and `window.as_ptr()` are valid live GDK objects on the main thread,
        // and the interface name literal is NUL-terminated.
        let (native, surface_ptr) = unsafe {
            if gdk_wayland_display_query_registry(
                display_ptr,
                c"zwp_idle_inhibit_manager_v1".as_ptr(),
            ) == 0
            {
                return None;
            }
            (
                gdk_wayland_display_get_wl_display(display_ptr),
                gdk_wayland_window_get_wl_surface(window.as_ptr()),
            )
        };
        if native.is_null() || surface_ptr.is_null() {
            return None;
        }
        // SAFETY: `native` is a valid borrowed `wl_display*` and `surface_ptr` is a valid `wl_surface*`
        // owned by the live GTK display/window.
        let (conn, surface) = unsafe {
            let conn = Connection::from_backend(Backend::from_foreign_display(native.cast()));
            let surface = WlSurface::from_id(
                &conn,
                ObjectId::from_ptr(WlSurface::interface(), surface_ptr.cast()).ok()?,
            )
            .ok()?;
            (conn, surface)
        };
        let (globals, mut queue) = registry_queue_init::<State>(&conn).ok()?;
        let qh = queue.handle();
        let manager = globals.bind::<Manager, _, _>(&qh, 1..=1, ()).ok();
        globals.destroy();
        let manager = manager?;
        let mut state = State;
        let _ = queue.roundtrip(&mut state);

        Some(Self {
            conn,
            queue,
            manager,
            surface,
            window,
            surface_ptr,
            inhibitor: None,
        })
    }

    pub fn is_valid(&self) -> bool {
        !self.window.is_destroyed()
            // SAFETY: `self.window` is a live non-destroyed GdkWindow on the GTK main thread.
            && unsafe {
                gdk_wayland_window_get_wl_surface(self.window.as_ptr()) == self.surface_ptr
            }
    }

    pub fn set_active(&mut self, active: bool) -> bool {
        if !self.is_valid() {
            return false;
        }
        if active {
            if self.inhibitor.is_none() {
                let qh = self.queue.handle();
                let inhibitor = self.manager.create_inhibitor(&self.surface, &qh, ());
                self.inhibitor = Some(inhibitor);
                let _ = self.conn.flush();
            }
        } else if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
            let _ = self.conn.flush();
        }
        true
    }
}

impl Drop for IdleInhibitor {
    fn drop(&mut self) {
        if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
        }
        self.manager.destroy();
        let _ = self.conn.flush();
    }
}
