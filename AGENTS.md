# AGENTS.md

Guide for anyone changing the code of this repository: coding agents and human contributors alike.

## Essentials

1. **Branch:** work on a topic branch and open a pull request into `main`. Don't commit to `main`
   directly.
2. **Language:** reply in the user's language; write code, comments, docs and commits in English.
3. **Odd code:** before changing it, read the `PITFALLS #N` entry it cites in `docs/PITFALLS.md`.
4. **Real devices are personal devices:** pass `--udid`, look at the screen before any input, never
   approve prompts, restore what you change, never send `stopAll` to the display service. Details
   in "Verifying on a real device".
5. **Don't commit or push unless asked.**

## Language

- Reply to the user in the user's language.
- Everything that lands in the repository is English: code comments, doc comments, CLI help,
  output, error messages, Markdown and commit messages.
- Keep a non-English string literal only when the code compares it against what the device shows or
  types, with a short English comment saying why.
- **The exception: the viewer's locale catalogs** (`app/src/locales/*.json`), its translations into
  Korean, Japanese, Simplified and Traditional Chinese, Spanish, French, German, Brazilian
  Portuguese and Italian. `en.json` is the source; `app/src/locales/TRANSLATING.md` has the format
  and the terms.
- **Every string the viewer shows a person goes through `t()`** (`app/src/i18n/i18n.ts`; components
  use `useT()` from `app/src/i18n/react.ts`, so they render again when the language changes), with its key added to every catalog in the same PR, translated, not
  copied in English. `npm test` (in `app/`) checks that every catalog has every key with the same
  placeholders. Labels that name something on the device (Settings › Privacy & Security ›
  Developer Mode, Trust) use Apple's wording in that language. Not translated: what agents read
  (CLI output, JSON, `skill.md`, the daemon's errors) and core or daemon messages the viewer shows
  as they are; for a message the Tauri shell writes for the person, return a `code` the page maps
  to a catalog key (`errorText` in `app/src/i18n/i18n.ts`).
- **The homepage stays English** (`site/`). It names the viewer's languages, so adding or dropping
  a catalog updates `site/index.html` and `site/llms.txt` in the same PR ("Keep the homepage in
  step" below).

## What this is

DeviceSteer (formerly a Swift CLI on Xcode's private CoreDevice stack) is a rewrite as a
Rust core that works on macOS and Windows, with no Xcode dependency. The device layer is
[idevice](https://github.com/jkcoxson/idevice):

```text
usbmuxd (USB or Wi-Fi) -> lockdown -> CoreDeviceProxy -> CDTunnel
  -> userspace TCP stack (jktcp) -> RSD handshake -> RemoteXPC services
```

Shape: one daemon per device owns the tunnel, the screen-sharing media session, HID and the
accessibility subscription, and tells the viewer (its own socket, `crates/daemon/src/viewer.rs`)
when its agent session starts, changes owner or ends, opening the viewer for a new session when
none runs; the CLI, the Tauri viewer (live screen, human control, touch indicators
with the agent's labels, and a panel to take over, hand back or stop an agent's session) and later
an MCP server all attach to it.

**Agent sessions** (`crates/daemon/src/control.rs`): an agent runs `session start "<goal>"` and
sends input with the id (`--session` or `DEVICESTEER_SESSION`). One session per device; its owner is
`agent`, `delegated_to_user` (the agent ran `session handoff`), `user` (the human pressed Take over)
or `finished`. Agent input is refused unless the owner is `agent`, and the refusal tells the agent
to stop and tell the user. Sessions expire when their agent goes quiet (10 min; 30 while the human
has the device), since a CLI agent has no connection the daemon could watch. Input without a
session works while none runs, with a `note`.

There is no public API for any of this, so **observation, not documentation, is the source of
truth.** `docs/PITFALLS.md` records why things are the way they are.

## Layout

```text
Cargo.toml          Workspace; pins idevice to a git commit (see below)
crates/core/        devicesteer-core: all device I/O. Tunnel session, display info, media streams
                    (media.rs), HID input, keyboard (keyboard.rs: key names and layouts;
                    typing.rs: `type` and `paste`), accessibility tree (ax/), screenshots
                    (screenshot.rs: capture, 8-bit PNG), video frames, MP4 recording, Wi-Fi
                    pairing and discovery without usbmuxd (remote.rs), and Controller, which ties
                    them together for one device
crates/daemon/      devicesteer-daemon: the per-device daemon (Unix socket; a named pipe limited
                    to the current user on Windows), its wire format, agent/human control state,
                    and the Client both the CLI and the viewer use
crates/agents/      devicesteer-agents: agent setup (the `devicesteer` command and the skill linked
                    into the installed app), shared by the app's Settings › Agents and the CLI's
                    `devicesteer agents`
crates/cli/         binary `devicesteer`: JSON CLI. Device commands go through the daemon, which
                    it starts on demand (`--no-daemon` for the direct path). `src/skill.md` is the
                    agent guide `devicesteer skill` prints: keep it in step with the commands
skills/devicesteer/  SKILL.md: a bootstrap that tells agents to run `devicesteer skill`; bundled
                    into the app, which links agents' skill folders to it
app/                Tauri v2 viewer: React + TypeScript front end built with Vite and React
                    Compiler (WebCodecs HEVC decoding); two pages, index.html (the viewer) and
                    settings.html (the Settings window). See "The viewer front end" below
app/src-tauri/      Tauri shell (workspace member), a daemon client. agent_setup.rs serves the
                    Agents pane (crates/agents makes the links); tauri.bundle.conf.json adds the CLI and the skill to
                    bundles, with the licenses file. A new command also goes in build.rs's COMMANDS and the
                    capabilities/*.json of each window that calls it, or the window can't
app/notices/        generate.mjs: writes THIRD_PARTY_LICENSES.txt, the licenses of all dependencies, for
                    each bundle, from the lockfiles; texts/ has those a package doesn't ship itself
scripts/            build-cli.sh (the CLI for the bundle), release.sh (release Mac only),
                    check-version.sh (shared with CI), install.sh (macOS terminal installer) and
                    install.ps1 (Windows PowerShell installer), both attached to releases
.github/workflows/  build-windows.yml (Windows installer, checked on PRs), release-windows.yml
                    (attaches it to a draft release; see docs/RELEASING.md)
app/src-tauri/windows/  installer-hooks.nsh: additions to Tauri's NSIS installer
site/               The product homepage, devicesteer.sunghyunkim.com (download/: the download
                    page, /download): static HTML/CSS with no build
                    step, served by Vercel from this folder (production branch main); llms.txt
                    summarises the product for agents; images/ holds its pictures; fonts/ holds
                    Instrument Sans and IBM Plex Mono (OFL)
vendor/jktcp/        A patched copy of idevice's TCP stack (`[patch.crates-io]`), until a release
                    has the fix (docs/PITFALLS.md #86)
THIRD_PARTY_NOTICES.md  Code adapted from other projects, with their licenses (dependencies:
                    app/notices/)
docs/PITFALLS.md    Numbered observations, cited from code as PITFALLS #N
docs/SETUP.md       Device setup without Xcode: steps, detection, where the disk image comes from
docs/RELEASING.md   Signing, notarizing and publishing a release; the updater key
```

### The viewer front end

```text
app/src/
  main.tsx, settings-main.tsx   Entries of the two pages: the mock (dev `?mock`), start-up, React root
  app/          App.tsx: the main window's layout; start.ts: page-long listeners and the first look
  backend/      Every Tauri invoke and event, typed (commands.ts), the mirrored types, the wire format
  store/        viewer.ts: the main window's Zustand store (devices, selection, sessions, stage, ...)
  device/       connection.ts: the daemon connection (attach, messages, stream start and stop);
                device texts, stats and the viewer.log report
  stream/       The decoder and the canvas (screen.ts), screen geometry: plain TypeScript
  input/        Pointer and key input to HID, the key map: plain TypeScript
  overlay/      The touch indicators, cursor and labels drawn over the screen: plain TypeScript
  features/     One folder per part of the window, each a component with its logic and CSS module:
                devices (the list), stage (screen, toolbar, banners, zoom, capture), session (the
                agent session strip), keyboard, inspector, setup (setup and pairing cards),
                agents (launch sheets, update banner), settings-window
  components/   Shared pieces: icons, menus, sheets
  i18n/  lib/  mock/  styles/   Localization; small helpers; the dev-only fake backend; global CSS
```

Rules that keep it fast and easy to change:

- **Components don't call the backend.** They read the store (`useViewer`) and call functions in
  their feature's module or `device/connection.ts`, which talk to `backend/commands.ts`.
- **Nothing per frame goes through React.** `stream/`, `input/` and `overlay/` are plain modules
  that live as long as the page; a component only lends them its elements in an effect and takes
  them back in the cleanup. Lending again (StrictMode's second effect run, a remount) never makes a
  second decoder or restarts the stream.
- **Text kept in state is a `Text`** (a message key and its values, `msg()`), not a translated
  string, so a language change says it again.
- **Styles:** `styles/global.css` holds the tokens and the controls every feature uses (`.btn`,
  settings rows, sheets); everything else is a CSS module next to its component. No UI library.
- Element ids the mock and the verification scripts use (`#refresh`, `#screen`, `#session-primary`,
  ...) stay as they are.

### The idevice pin

`idevice` is a git dependency pinned to a commit (`rev = ...` in the root `Cargo.toml`), not the
crates.io release: fixes to the tunnel, usbmuxd, RSD and TSS code are unreleased. Move the pin on
purpose, and re-run the device checks below when you do. It is built with the `ring` TLS backend so
Windows builds need no CMake or NASM.

### Borrowed code

[iphone-cli](https://github.com/HyunSeob/iphone-cli) (MIT, also on idevice) is the reference for
what idevice lacks: stopping only our own display streams, HID input timing, waiting for the first
media packet and reconnecting. Don't vendor it wholesale; write ours on idevice. When you copy or
closely adapt code from it (or from any other project), say so in a comment at the top of the file
with the source path, and add the project's MIT notice to `THIRD_PARTY_NOTICES.md`.

## Build and run

```sh
cargo build                                    # core + CLI + Tauri shell
./target/debug/devicesteer devices

cd app && npm install
npx tauri dev                                  # viewer, hot reload
npx vite                                       # the viewer in a browser: open /?mock (fake devices)
                                               # or /settings.html?mock; see src/mock/mock.ts
npm run build                                  # type-check and build the pages
npm test                                       # Vitest: catalogs, key map, geometry, ...
npm run lint                                   # ESLint, with React Compiler's rules
npm run bundle -- --bundles app                # macOS .app with the CLI and skill inside
                                               # (add --debug for a quick unsigned check)
```

Bundles go through `npm run bundle`, which adds `app/src-tauri/tauri.bundle.conf.json`: it builds
the CLI for the target (`scripts/build-cli.sh`) and bundles it with the skill and the third-party
licenses (`app/notices/generate.mjs`). A new or updated dependency can stop it there, when it has no
license text or a license that isn't permissive: see "Third-party licenses" in `docs/RELEASING.md`.
A plain `tauri
build` makes an app without them, whose Settings window (Agents) says so. Releases are made only on the release
Mac with `scripts/release.sh`; see `docs/RELEASING.md`. Never commit the updater's private key or
anything else from that Mac's keychain.

**Agent setup** (Settings › Agents and `devicesteer agents`, `crates/agents`) writes to the user's home: `~/.local/bin`,
`~/.local/share/devicesteer` and agents' skill folders. Test it with unit tests or a temporary
`HOME`, never against your real agent folders.

A running daemon keeps the code it started with: after changing `crates/daemon` or `crates/core`,
run `devicesteer daemon stop` (the next command starts the new build); a viewer attached to it
attaches again by itself, which starts the new build. `tauri dev` restarts the viewer itself when the daemon crate changes.

There is no test suite against devices; a clean `cargo build` and `cargo clippy --workspace` is the
minimum for every change, plus `npm run build`, `npm test` and `npm run lint` in `app/` for a
change to the viewer. Pure logic (parsing, geometry) should get unit tests (`*.test.ts` next to
the module).

## Conventions

- **Comments explain why, not what.** The best comment says what breaks if the code is done the
  obvious way. When you learn such a thing by observation, add a `docs/PITFALLS.md` entry and cite it.
- **The core crate owns all device I/O.** The CLI, the app and later the daemon/MCP stay thin.
- **Output:** machine-readable output is JSON on stdout (`skill` prints Markdown). Errors go to stderr as
  `{"error": "..."}` with exit code 1, and tell the reader what to do next: agents follow them
  literally.
- **Connection-failure messages say "connection" or "tunnel".** The future daemon drops its cached
  session when it sees those words.
- **Keep private data out of the repository:** no real names, device names, SSIDs, UDIDs, message
  contents or third-party app specifics in code, docs, examples or commit messages.
- **Keep the homepage in step.** A change that alters what users or agents see or do (commands,
  setup steps, supported devices or OS versions, the pairing flow, viewer features or languages)
  updates `site/index.html` and `site/llms.txt` in the same PR, alongside README, `docs/SETUP.md`
  and `crates/cli/src/skill.md`.
- **Images (site and README) are checked for private data before they are committed**: names,
  notifications, messages, accounts, codes. Captures from the viewer's mock mode (`?mock`, fake
  devices), drawings and approved captures of a real device all qualify. Keep images small (WebP
  or AVIF; PNG only where needed, such as `site/og.png` and icons). `.gitignore` ignores `*.png`
  everywhere else; keep its exceptions for `site/` that narrow. Large media such as video goes to
  external storage (`MEDIA_BASE` in `site/hero.js`); `site/tools/hero-cut.py` makes the hero clip
  from a take.

## Verifying on a real device: rules you must follow

A connected phone or tablet is usually **someone's personal device**, with messaging and banking apps
on it.

- **If several devices are connected, the owner decides which one to test on.** Always pass `--udid`.
- **Look at the current screen (`screenshot`) before any input.** The owner may have just been using
  another app. If the screen isn't what you expected, stop and ask.
- **Back up the clipboard before pasting** and restore it afterwards. Handle the contents only
  through files; never print them into logs.
- **Never approve a permission or consent prompt** on the owner's behalf. Decline it or hand it to
  the owner.
- **Restore anything the owner would notice**: input source, volume, brightness, settings. If you
  can't restore something, say so.
- **Never send `stopAll` to the display service** (or anything like `stop_all_streams`). It ends
  other sessions' streams and has wedged the device's media daemon until a reboot (PITFALLS #1).
  Stop only the streams you started.
- **Don't record private data you see on screen** (message previews, codes, account details)
  anywhere, including chat and reports. Don't commit device logs.
- **Destructive actions** (delete, send, report, purchase) only when the owner explicitly names the
  target.
- **Device syslog contains personal data:** filter by process, look only at the lines you need,
  never save or paste it wholesale.

**A dedicated test device.** The owner may say a device is test equipment and lift some of these
rules for it (approving prompts, changing settings, installing apps). That covers only the device
and the rules they named, in that session. The rules about private data and about `stopAll` always
hold. Say at the end what you left changed.

**Device-specific traps** (see `docs/PITFALLS.md`): USB and Wi-Fi share code but not timing, so test
input and teardown on Wi-Fi too; iPad touch coordinates follow the panel's native orientation;
foldables have two panels.

## Commits

- **Agents: don't commit or push unless asked.**
- **Subject:** one line, English, imperative, saying what now works or what changed.
- **Body:** the changes, as bullet points. Non-obvious reasoning goes in code comments and
  `docs/PITFALLS.md`; the message points to them.
- **Before committing, remove investigation leftovers:** code marked `TEMP`, ad-hoc debug
  environment variables, temporary subcommands.
- **Don't commit** device logs, or an image that wasn't checked for private data ("Images" under
  Conventions).
