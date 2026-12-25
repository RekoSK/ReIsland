# ReIsland

**Dynamic Island status & Quick Settings widget for Linux Wayland (Hyprland)** — built in Rust on [ReLib](https://github.com/RekoSK/ReLib), sharing JAMeWi's frosted-glass look, Wayland live blur, and liquid glass motion.

## Features

- **Truncated pill**: Shows only the tabular `HH:MM` clock at rest (plus a small coffee icon when Caffeinator is active). Switching workspaces smoothly widens the pill to reveal the Hyprland workspace circles (`○ ● ○ ○`) and briefly replaces the clock with `Workspace N` before collapsing back to the clock. Scroll on the pill anytime to step workspaces.
- **Continuous navigation → Bento Quick Settings**: Hover the pill to expand the menu. Click the pin button to keep it open. Move the pointer away to collapse the unpinned menu.
  - **Wi-Fi** & **Bluetooth**: Left-click a card to open its ReCircles menu. Right-click a card to turn its radio on or off while keeping Quick Settings open.
  - **LocalSend** runs while ReIsland is open. Choose a nearby device, then use the ReCircles file picker. Ctrl+S or right-click toggles a file, Ctrl+A selects all files in the current list, and Enter or a left-click on a file sends the selection. With an empty selection, activating a file sends that file.
  - **Incoming file requests** replace the compact clock. Expand the island to accept or decline. During a transfer, the pill shows progress and the expanded view offers Cancel. Workspace changes briefly take priority. Received files go into the first existing directory among `~/Downloads`, `~/downloads`, `~/download`, and `~/Download`. ReIsland creates `~/Downloads` when needed and adds a numeric suffix to duplicate filenames.
  - **Caffeinator**: native Wayland idle inhibitor (`zwp_idle_inhibit_manager_v1`), matching Waybar's `idle_inhibitor` behavior.
  - **Notifications**: live JANODI unread count & latest sender via `reko-lib`'s `notification-history`, opening `recircles --run notifications`.
  - **Clipboard**: launches `recircles --run clipboard`.
  - **Battery**: charge level and remaining time from `/sys/class/power_supply/`. The meter opens into flowing ribbons while charging and drifts slowly when the battery is full but still plugged in.
  - **Power profiles**: switch between the profiles your computer offers, using `power-profiles-daemon` over D-Bus with `powerprofilesctl` and `asusctl` as fallbacks.
  - **System meters**: CPU, RAM and storage use, CPU temperature, GPU load and fan speed. The discrete GPU is preferred when there are two. A reading your hardware does not expose shows `--`.
- **Multi-island coordination with JAMeWi & JANODI**: Exchanges `IslandSlotState` over session D-Bus (`dev.rekosk.Reisland` ↔ `dev.rekosk.Jamewi` ↔ `dev.rekosk.Janodi`). Shifts smoothly side-by-side with 2 islands, stays dead-center between both peers whenever an odd number of islands (1 or 3) is active, and glides cleanly beneath a minimized top-docked JAMeWi lip.
- **Shared ReLib appearance**: Live-reloads `~/.config/reko/reko.json` and `~/.config/reko/themes/*.json` (colors, translucency, Wayland blur, scale, font, and reduced motion).

## Install

Download the package for your system from [v1.0.0](https://github.com/RekoSK/ReIsland/releases/tag/v1.0.0). These builds are for x86-64 Linux on Wayland with layer-shell support.

On Debian 13, run `sudo apt install ./linux-amd64.deb`.

You can also extract `linux-x86_64.tar.gz` and run `./reisland`. The archive uses your system’s GTK 3, gtk-layer-shell, Wayland, OpenSSL 3 and glibc 2.39 or newer.

Run `reisland --demo` to try Quick Settings without starting the file transfer service. For sending files, install [ReCircles 2.0.0](https://github.com/RekoSK/ReCircles/releases/tag/v2.0.0) or newer.

## Build and run

On Arch Linux, install `gtk3`, `gtk-layer-shell`, `wayland`, `openssl`, and `pkgconf`. Sending requires a ReCircles build with `--pick-files` on your PATH or at `RECIRCLES_BIN`. Demo mode leaves the network service off.

```sh
cargo run --locked -- --demo
```

Run live on Hyprland:

```sh
cargo run --release --locked
```

Pass `--no-animation` to disable spring transitions and subtle steam motion.

## License

ReIsland is licensed under the [GNU General Public License, version 3.0 only](LICENSE).

Copyright © 2026 Andrej "Reko" Revák.

Third-party licenses and binary release instructions are in [LICENSES](LICENSES/README.md).
