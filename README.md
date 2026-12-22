# DeviceSteer

See and control your connected iPhone or iPad. DeviceSteer operates a **real iPhone or iPad**
connected over USB or Wi-Fi, from macOS or Windows, for you or for an agent.

https://github.com/user-attachments/assets/87d2fa16-3cd8-4961-99bb-e5d61fb6d757

See it on the homepage: [devicesteer.sunghyunkim.com](https://devicesteer.sunghyunkim.com)

An agent reads the screen's accessibility tree, taps (long press, double tap, several fingers),
swipes, pinches, types, presses buttons, launches, installs and stops apps, turns the device to landscape and back,
records the screen, reads the log of the app under development (in memory only, filtered to that
app) and changes the device's settings (appearance, text size, Liquid Glass, accessibility
switches, VoiceOver, simulated location). The viewer shows the live screen, where you
watch the agent work and can take over at any moment. No Xcode needed: DeviceSteer talks to the
device through [idevice](https://github.com/jkcoxson/idevice).

DeviceSteer 1.0 is in beta. It runs on macOS 14 Sonoma or later (Apple silicon or Intel) and Windows 10 and 11 (x64); on macOS it is tested on 26 and later.

## Install

### macOS (14 Sonoma or later)

1. Download [`DeviceSteer_universal.dmg`](https://github.com/sunghyun-k/devicesteer/releases/latest/download/DeviceSteer_universal.dmg) (the latest
   [release](https://github.com/sunghyun-k/devicesteer/releases/latest)), open it and drag
   DeviceSteer to Applications.
2. Open DeviceSteer. On first launch it offers to set up agents: the `devicesteer` command
   (`~/.local/bin/devicesteer`) and the DeviceSteer skill for the coding agents it finds (Claude
   Code, Codex and others that read `~/.agents/skills`, Cursor, GitHub Copilot CLI). Both are links
   into the app, so they update with it. Change this any time in Settings › Agents (⌘,).
3. If the pane says `~/.local/bin` isn't on your PATH, add it to your shell profile:
   `export PATH="$HOME/.local/bin:$PATH"`.

Or from a terminal (an SSH session, or a coding agent installing it for you):

```sh
curl -fsSL https://github.com/sunghyun-k/devicesteer/releases/latest/download/install.sh | sh
```

It downloads the latest release's app, checks it against the release's `SHA256SUMS` and its code
signature, installs it in `/Applications` (`~/Applications` when that isn't writable; an installed
copy is updated in place) and sets up the command and the skill as Settings › Agents does. Options
go after `sh -s --`: `--version 1.0.0`, `--quit` (quit a running DeviceSteer first), `--dir
<folder>`, `--no-agents`. Afterwards `devicesteer agents` shows what is set up and `devicesteer
agents install|uninstall` changes it. See [the download page](https://devicesteer.sunghyunkim.com/download).

### Windows (10 and 11, x64)

1. For USB, install **Apple Devices** from the Microsoft Store (or iTunes), open it once and accept
   its license: it brings the usbmuxd service DeviceSteer talks to. A device paired over Wi-Fi
   needs neither.
2. Install DeviceSteer from PowerShell (recommended):

   ```powershell
   irm https://github.com/sunghyun-k/devicesteer/releases/latest/download/install.ps1 | iex
   ```

   It downloads the latest installer, checks it against the release's `SHA256SUMS`, installs it
   for your account only (in `%LOCALAPPDATA%\DeviceSteer`), without administrator rights, and sets
   up the `devicesteer` command and the skill as Settings › Agents does (`-NoAgents` skips that;
   see [docs/SETUP.md](docs/SETUP.md#installing) for options). Or
   download [`DeviceSteer_x64-setup.exe`](https://github.com/sunghyun-k/devicesteer/releases/latest/download/DeviceSteer_x64-setup.exe) (the latest
   [release](https://github.com/sunghyun-k/devicesteer/releases/latest)) and run it.
3. DeviceSteer isn't code-signed yet, so Windows may stop it:
   - **SmartScreen** stops the installer when a browser downloaded it ("Windows protected your
     PC"): click **More info**, then **Run anyway**. The PowerShell install doesn't hit this.
   - **Smart App Control** (Windows 11) blocks unsigned apps outright, however they were
     downloaded, and has no exception for a single app. While it is on, DeviceSteer can't be
     installed; it is listed under Windows Security › App & browser control › Smart App Control
     settings.
4. After the PowerShell install the command (`%USERPROFILE%\.local\bin\devicesteer.exe`) and the
   skill links are set up; after the installer, DeviceSteer offers to set them up on first launch,
   as on macOS. If `%USERPROFILE%\.local\bin` isn't on your PATH, add it to your user Path
   (Edit environment variables for your account) and open a new terminal.
5. Pairing a device over Wi-Fi (**Pair over Wi-Fi**, or `devicesteer setup wifi`) is the one time
   DeviceSteer accepts a connection from the network, so Windows Defender Firewall asks then
   whether to allow it: allow it on **private networks**, or the device can't connect to pair.
   Finding and using devices doesn't ask.

Before uninstalling, turn the items off in Settings › Agents: the uninstaller removes the app's
folder but not the links it made (see [docs/SETUP.md](docs/SETUP.md#uninstalling)).

The app updates itself from GitHub Releases. To build from source instead, see
[Build from source](#build-from-source).

## Requirements

- An iPhone or iPad on iOS / iPadOS 27 or later; `devicesteer devices` marks an older one
  `unsupported` (before iOS 27 the device refuses screen sharing and remote control).
  On Wi-Fi a device shows up when usbmuxd lists it (paired over USB, with "Show this iPhone when
  on Wi-Fi" on), or once it was paired over Wi-Fi with `devicesteer setup wifi` or the viewer's
  Pair over Wi-Fi (no cable; the pairing is started on the device). `devicesteer setup` makes a new one ready without Xcode:
  it pairs ("Trust This Computer"), shows the Developer Mode switch, and mounts the Developer Disk
  Image (from Xcode's copy when there is one, else Apple's files downloaded from a pinned commit of
  [DeveloperDiskImage](https://github.com/doronz88/DeveloperDiskImage) and checked by SHA-256).
  This repository contains no Apple files. See [docs/SETUP.md](docs/SETUP.md).
- macOS 14 Sonoma or later (Apple silicon or Intel), tested on macOS 26: nothing extra (usbmuxd ships with
  the OS). Older versions can't decode the screen (docs/PITFALLS.md #69). Windows 10 or 11 (x64): for USB,
  [Apple Devices](https://apps.microsoft.com/detail/9NP83LWLPZ9K) from the Microsoft Store (or
  iTunes), opened once with its license accepted; devices paired over Wi-Fi work without it. See
  [docs/SETUP.md](docs/SETUP.md#windows).
- To build from source: Rust 1.88+; Node.js 20.19+ or 22.12+ for the viewer app.

## Use

```sh
devicesteer devices
devicesteer setup      --udid <UDID>            # trust, Developer Mode, disk image
devicesteer setup wifi                          # or pair over Wi-Fi, no cable
devicesteer session start --udid <UDID> "turn on dark mode"   # prints a session id
export DEVICESTEER_SESSION=<id>                 # or --session <id> on each command
devicesteer screenshot --udid <UDID> -o screen.png
devicesteer ui         --udid <UDID>            # one line per element, with its @eN ref
devicesteer tap        --udid <UDID> @e3 --label "open Display settings" --settle
                                                # or a label, or x,y in points; --settle adds
                                                # the screen once it holds still
devicesteer wait       --udid <UDID> --text "Wi-Fi"   # or --gone, --changed; until it settles
devicesteer swipe      --udid <UDID> 200,700 200,300
devicesteer scroll     --udid <UDID> down --until "Privacy"   # swipe until it is on screen
devicesteer tap        --udid <UDID> @e3 --hold 800 # long press; --count 2, --fingers 2
devicesteer pinch      --udid <UDID> 200,400 --scale 2   # two fingers; --rotate 90
                                                # (every gesture takes --settle)
devicesteer type       --udid <UDID> "hello"    # paste for emoji; key for return, cmd+a, ...
devicesteer button     --udid <UDID> home
devicesteer launch     --udid <UDID> com.apple.calculator
devicesteer app list   --udid <UDID>            # or app install MyApp.ipa, app terminate
devicesteer audit      --udid <UDID>            # small targets, unnamed and same-named controls
                                                # <bundle id>, app uninstall <bundle id>
devicesteer app files pull --udid <UDID> <bundle id> /Documents -o out  # a development
                                                # build's container; also list, push
devicesteer app crashes list --udid <UDID> <bundle id>   # its crash reports; then pull one
devicesteer record start --udid <UDID> -o screen.mp4   # then: record stop
devicesteer settings set --udid <UDID> appearance dark # or text-size ax1, voiceover off,
                                                # location set 37.3349 -122.0090, ...
devicesteer rotate   --udid <UDID> right        # or left; rotate restore undoes it
devicesteer syslog start --udid <UDID> --app com.example.app  # then: syslog read, syslog stop
devicesteer session handoff --udid <UDID> --reason "enter the passcode"
devicesteer session finish  --udid <UDID>
```

Output is JSON. Device commands go through a per-device daemon that the first command starts
(`daemon status`, `daemon stop`). `ui` and `session status` say whether the device is `locked`
(null when it doesn't say) and whether its screen has gone dark (`screen_off`, when an agent's
touches and keys are refused), and `session start --keep-awake` keeps it from locking itself while
the agent drives. A command whose CLI is killed stops at its next touch or key. `screenshot` saves an 8-bit PNG; `--raw` keeps the device's
16-bit one. `devicesteer --help` lists every command.

While an agent drives a device, or the viewer shows its screen, the device's camera is unavailable
and its on-screen keyboard hidden: the screen-sharing session that carries input holds them. They
come back when the session finishes or is handed to you, 30 seconds after the last input, or 10
seconds after the viewer's window is hidden. If the camera stays unavailable (a killed process can
leave streams running), `devicesteer media release` stops them.

**Agents:** run `devicesteer skill` for the usage guide that matches the binary (sessions, handing
off to the user, reading the screen, labels). `skills/devicesteer/SKILL.md` is a bootstrap that
points there.

### The viewer

The viewer shows the live screen. While an agent session runs it glows around the screen and shows
the session at the bottom, with Take over / Hand back (Done after a handoff) and Stop. An agent's
`session start` shows that device's screen at once: the viewer selects it (or, while you watch
another device, shows a notice with View), comes forward without taking the keyboard, and opens
for the device when it isn't running (Settings › General › "Open the viewer when an agent starts
a session", on by default; `DEVICESTEER_NO_VIEWER=1` turns it off for scripts and CI). The sidebar
marks every device with a session: blue while the agent works, amber while it waits for you or you
have it. A device whose screen was showing when you switched away shows it again when you come
back.

Its interface is in English, Korean, Japanese, Simplified and Traditional Chinese, Spanish, French,
German, Brazilian Portuguese and Italian. It follows the system's language; Settings › General
picks another. The CLI stays in English.

## Build from source

```sh
cargo build
./target/debug/devicesteer devices
cd app && npm install && npx tauri dev    # the viewer
```

Releases: see [docs/RELEASING.md](docs/RELEASING.md).

## License

MIT. See [LICENSE](LICENSE). Code adapted from other projects is listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
