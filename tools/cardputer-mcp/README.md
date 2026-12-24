# cardputer-mcp

MCP server (stdio) that lets Claude Code operate an M5Stack Cardputer Zero over
USB adb: see the screen, press its keys. Rust, no external crates.

```sh
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
cargo build --release     # target/release/cardputer-mcp
cargo test --release
claude mcp add cardputer -e ADB=/opt/homebrew/bin/adb -- "$PWD/target/release/cardputer-mcp"
```

Set `CARDPUTER_SERIAL` (another `-e`) if more than one Cardputer is online.

| tool | does |
|---|---|
| `screenshot` | PNG of the screen (`scale` 1-4, default 3; `save_to` a Mac path) |
| `press_keys` | `keys: ["ctrl+a", "fn+z", "pageup", "sym+q"]`, `hold_ms`, `repeat`, `gap_ms` |
| `type_text` | printable ASCII, `\n`, `\t` |
| `shell` | root shell command, timeout and bounded output |
| `push_file` | Mac file to device, optional `mode` |
| `device_info` | model, OS, memory, disk, battery, dst version, UI processes |

## How it works

* Screen: `adb exec-out cat /dev/fb0` (320x170 RGB565), encoded to PNG on the Mac.
* Keys: `input_event` records written with `printf` into
  `/dev/input/cardputer-zero-internal`. Writing an evdev node injects the event
  into that device. The launcher opens exactly that node through libinput and
  turns keys into terminal bytes for the app it runs, so a `uinput` virtual
  keyboard would never be seen by it. The fn/sym layers are done by the kernel
  driver, so the server sends the translated code with fn/sym held around it.
* Each call's key script runs on the device and releases all keys on exit, so a
  dropped USB link cannot leave a key down.
* Nothing is installed or left on the device.

## Keys on the real device

* `esc` held 3500 ms: launcher home. `tab` held 3500 ms: lock. Unlock: wake
  with any key, `tab`, then `enter` (taps under ~100 ms are ignored there).
* Held keys auto-repeat (the launcher's own repeat). `hold_ms` of `tab` in dst
  is push-to-talk, which records and spends API credit.
* The launcher sends **Ctrl+Space as a plain space** and drops **Alt** (so
  `alt+enter` is just Enter, which submits). `delete` (fn+backspace) arrives as
  0x7f, the same as backspace.
* Refused: `ctrl+alt+delete` and `alt+sysrq` (the kernel console sees these
  events too, and they can reboot the device).
* Injected events also reach the text console (tty1), as physical keys do.
* The driver's sticky fn/sym state and its LEDs are not emulated.

`shell` is root on a real device and has no filter beyond the timeout: review
those calls before allowing them.
