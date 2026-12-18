//! D-Bus control service (`dev.rekosk.Reisland`) built on `reko_lib::island_peer`
//! for live side-by-side and under-minimized coordination with JAMeWi and JANODI.

use std::rc::Rc;
use std::sync::Mutex;

use anyhow::{bail, Context as _, Result};
use gtk::gio::{self, DBusConnection};
use gtk::glib::thread_guard::ThreadGuard;
use gtk::prelude::*;
use reko_lib::island_peer::{self, IslandSlotState, REISLAND_ENDPOINT};

use crate::App;

pub const CONTROL_BUS_NAME: &str = REISLAND_ENDPOINT.bus_name;
pub const CONTROL_INTERFACE: &str = REISLAND_ENDPOINT.interface;
pub const CONTROL_PATH: &str = REISLAND_ENDPOINT.object_path;

const CONTROL_XML: &str = r#"
<node>
  <interface name="dev.rekosk.Reisland">
    <method name="GetIslandState">
      <arg name="visible" type="b" direction="out"/>
      <arg name="shown_at_us" type="t" direction="out"/>
      <arg name="target_width" type="d" direction="out"/>
      <arg name="minimized" type="b" direction="out"/>
    </method>
    <signal name="IslandStateChanged">
      <arg name="visible" type="b"/>
      <arg name="shown_at_us" type="t"/>
      <arg name="target_width" type="d"/>
      <arg name="minimized" type="b"/>
    </signal>
  </interface>
</node>
"#;

pub fn connect_session() -> Result<DBusConnection> {
    Ok(island_peer::connect_session()?)
}

pub fn register_control(
    connection: &DBusConnection,
    app: &Rc<App>,
    required: bool,
) -> Result<bool> {
    if !island_peer::request_bus_name(connection, CONTROL_BUS_NAME)? {
        if required {
            bail!("Another ReIsland instance already owns {CONTROL_BUS_NAME}.");
        }
        return Ok(false);
    }

    let node = gio::DBusNodeInfo::for_xml(CONTROL_XML)?;
    let interface = node
        .lookup_interface(CONTROL_INTERFACE)
        .context("Missing D-Bus control interface")?;
    let app_weak = Mutex::new(ThreadGuard::new(Rc::downgrade(app)));
    connection.register_object(
        CONTROL_PATH,
        &interface,
        move |_, _, _, _, method, _, invocation| {
            let Some(app) = app_weak.lock().unwrap().get_ref().upgrade() else {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.Failed",
                    "ReIsland exited",
                );
                return;
            };
            match method {
                "GetIslandState" => {
                    let state = app.island_slot_state();
                    invocation.return_value(Some(&state.to_variant()));
                }
                _ => invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.UnknownMethod",
                    "Unknown control method",
                ),
            }
        },
        |_, _, _, _, _| ().to_variant(),
        |_, _, _, _, _, _| false,
    )?;

    Ok(true)
}

pub fn emit_island_state_changed(connection: &DBusConnection, state: IslandSlotState) {
    if let Err(err) = island_peer::emit_island_state_changed(connection, REISLAND_ENDPOINT, state) {
        eprintln!("ReIsland: {err}");
    }
}
