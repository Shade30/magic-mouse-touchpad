# magic-mouse-touchpad

Turns the touch surface of an Apple Magic Mouse into a regular touchpad on Linux,
so two-finger scrolling, pinch-to-zoom and other touchpad gestures work through
libinput and your desktop's own touchpad settings.

Not affiliated with Apple.

## How it works

The in-kernel `hid_magicmouse` driver already exposes raw finger positions, but
libinput treats the device as a mouse and ignores them. This daemon reads those
touches and replays them on a virtual touchpad created through `uinput`.

- Pointer movement and buttons stay with the kernel driver.
- Touches are forwarded only when two or more fingers are on the surface, so a
  single finger neither scrolls nor moves the pointer.
- Fingers that merely rest on the mouse are hidden until one of them moves, which
  prevents accidental tap-to-click.
- The kernel driver's own touch scrolling is switched off while the daemon runs
  and restored when it stops.

Tested with a first-generation Magic Mouse (`05AC:030D`) on Arch Linux with
KDE Plasma (Wayland). Other models handled by `hid_magicmouse` should work but
are untested.

## Requirements

- Linux with the `hid_magicmouse` and `uinput` kernel modules
- root privileges (reads `/dev/input`, writes `/dev/uinput`)
- Rust toolchain to build; no external crates

## Install

On Arch Linux, build and install the package:

```bash
cd packaging/arch
makepkg -si
sudo systemctl enable --now magic-mouse-touchpad
```

On other distributions, install manually:

```bash
cargo build --release
sudo install -m 0755 target/release/magic-mouse-touchpad /usr/local/bin/
sudo install -m 0644 magic-mouse-touchpad.service /etc/systemd/system/
sudo install -m 0644 magic-mouse-touchpad.conf /etc/magic-mouse-touchpad.conf
sudo systemctl daemon-reload
sudo systemctl enable --now magic-mouse-touchpad
```

To try it without installing, run `sudo target/release/magic-mouse-touchpad`
and stop it with `Ctrl+C`.

## Settings

Set as environment variables, for the service in `/etc/magic-mouse-touchpad.conf`.
An invalid value is a startup error.

| Variable | Default | Meaning |
|---|---|---|
| `MAGIC_MOUSE_MIN_FINGERS` | `2` | Fewest fingers that are forwarded. With `1` a single finger moves the pointer. |
| `MAGIC_MOUSE_MAX_FINGERS` | `5` | Most fingers that are forwarded (up to 5). With `2` only scrolling and pinch remain. |
| `MAGIC_MOUSE_START_MOVEMENT_MM` | `2.0` | How far a finger must move before touches are forwarded. |
| `MAGIC_MOUSE_SURFACE_WIDTH_MM` | `51.52` | Physical width of the touch surface. |
| `MAGIC_MOUSE_SURFACE_HEIGHT_MM` | `90.56` | Physical height of the touch surface. |
| `MAGIC_MOUSE_DISABLE_KERNEL_SCROLL` | `1` | `0` leaves the kernel driver's scrolling untouched. |

The surface size differs from what the kernel driver reports: it declares the
two dimensions swapped, which would distort gesture directions.

Scroll speed, scroll direction and tap-to-click are configured in the desktop's
touchpad settings, where the device appears as "Magic Mouse Touch Surface".

## Development

```bash
cargo test                # unit tests
cargo test -- --ignored   # creates a real device, needs write access to /dev/uinput
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
