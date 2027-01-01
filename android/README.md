# framecorder for Android

The phone side of framecorder: gets clips, recordings and screenshots off your Steam Frame
over Wi-Fi, into the phone's gallery. Native Jetpack Compose with Material 3
Expressive, on top of the same Rust sync core the desktop app runs
(`../app/src/core`), through UniFFI.

**It only syncs while the Frame is on, on the same Wi-Fi, with framecorder
running on it.** Anything saved meanwhile waits on the Frame and catches up.

## What it does

- **Finding the Frame**, three ways at once, so a router that drops multicast
  doesn't stop it:
  - Android's own mDNS (`NsdManager`), which needs no multicast lock and keeps
    working in the background.
  - A sweep of the local /24 on port 38619 that says hello to whatever opens,
    and only counts a framecorder-sync whose certificate matches the
    fingerprint it claims (`discover::sweep` in the shared core, so desktop
    gets it too).
  - Its address typed in, or the `framecorder://pair?...` link pasted.
- **Pairing**, all in the frame tab: with nothing paired the tab is the
  pairing screen. Scan the QR code (Google's code scanner, so no camera
  permission), or pick the Frame and type its code: it pairs on the sixth
  digit. The QR link also opens the app straight from the camera app (deep
  link). Android 17 asks for the local network permission first. Pairing
  a Frame again after it got a new certificate (a reinstall) keeps
  everything it already sent: nothing downloads twice.
- **Syncing**: the core keeps an event stream open, downloads new files within
  a moment of them being saved, resumes with `Range` after a drop or a kill,
  and hands finished files to MediaStore. Videos go to `Movies/framecorder`,
  clips in `clips/`, and PNGs to `Pictures/framecorder`. A foreground service (`dataSync`) keeps it going with the app
  closed, with a partial wake lock only while a download runs.
- **Library** lets you play a video or open a screenshot and see its dimensions.
  Tap the image for full screen. Pinch or double-tap to zoom, then drag to pan.
  Tap the close button or tap once at the original size to return. Square
  thumbnails the phone makes itself, packed tight in rounded blocks by day,
  with the length on videos and a red dot for recordings. There are
  filters for clips, recordings and screenshots, plus search, the current
  download while one runs (wavy progress, size, data rate), and pull to
  retry. Scrolled, a frosted pill says which day you're on, and a fast
  scroller notched by day shows up at the side. A Frame that can't be
  reached shows as a small pill that leads to the frame tab. Holding a
  clip selects it, tapping adds more, and holding then dragging across
  the grid selects everything in between, scrolling by itself at the
  edges; the bar that takes the nav's place shares them all at once (one
  share sheet) or deletes them with the one confirmation Android shows.
- **Frame tab**: the Frame's name and state, with its battery (the
  percentage inside the icon, like the phone's own) and free space as
  chips; scrolled, that becomes a frosted pill in the middle up top with
  the battery, or the recording's timer. Once a page scrolls, what goes
  under the status bar blurs progressively (Haze) instead of ending at a
  hard edge. Then the remote (record and stop
  with a running timer, save clip, screenshot, the mic), the settings for its next
  recording (shape, clip length, quality, frame rate, game audio and mic,
  saved on the headset through framecorder-sync), what's on this phone from
  it, the connection check, try again, unpair and pair another. When the
  Frame says a newer framecorder is out, a card at the top offers to install
  it now, shows the wave while the headset does it (it drops off and comes
  back on the new version), and goes away once it's done. A headset whose
  framecorder can blend both eyes (it says how many are watching live) gets
  "both eyes blended" next to left and right eye.
- **Live tab**: what the headset shows, played on the phone a moment behind
  (Media3 on the core's local `http://127.0.0.1:38620/live.ts`), with the
  rate and how many players are on it, and the address with a copy button
  for any other player on the phone. It only runs while the tab is open:
  leaving it or the app stops it, so the headset never captures for
  nobody. A headset too old for live view gets a note to update instead.
- **Report an issue**, from the bug button on the library, the frame tab
  and settings: type what went wrong, see what goes with it (this app and
  Android version, never which phone, the Frame's diagnostics or why they couldn't be read, how many
  recent errors, which logs) and the full JSON, then send. The core posts
  it to the report relay, which opens a public GitHub issue, and the app
  shows the issue number with a button to open it. What's shown is exactly
  what's sent; nothing is gathered again after you've looked.
- **Outside the app**: while a Frame records, the syncing notification
  counts along with a stop button, and offers save clip otherwise. Quick
  settings tiles for save clip and record.
- **Player**: Media3, with resolution, frame rate, codec and shape read from
  the file; share, open elsewhere, delete. Opening a clip grows its tile
  into the player (a shared element, corners and all), back shrinks it home.
  Swiping goes through the clips in the library's order and filter, and back
  brings the last one's tile into view first. Play at the end plays it again.
  **Trim** shows a
  strip of frames with a handle at each end, loops the part that's kept, and
  shares just that, cut with Media3 Transformer (only the first moments get
  re-encoded).
- **Connection check**: runs the real checks one by one (Wi-Fi, permission,
  the last address with its certificate, mDNS, the sweep) and says what each
  one saw.
- While syncing, a notification with a segment per file (Android 16's
  progress style).
- A notification per clip that lands, with its picture, share and open (a
  switch in settings turns these off; the syncing one is Android's own);
  wallpaper colors on Android 12+; a vector adaptive icon with a themed
  (monochrome) layer.
- The first start asks to see your photos and videos, so a reinstall finds what the
  old install saved instead of downloading it all again; settings has a row
  to turn that on later. Once a day it also asks GitHub for a newer app and,
  if there is one, settings shows a quiet card that opens the download.

## Layout

- `rust/ffi`: the UniFFI face of the sync core: a `Core` object, plain
  records, and three things Kotlin implements (`Gallery` for MediaStore,
  `Events`, and `Finder` for NSD).
- `rust/bindgen`: the `uniffi-bindgen` binary that writes the Kotlin side.
- `app/src/main/kotlin/com/framecorder/app/`
  - `sync/`: `SyncHub` (owns the core, turns its events into `StateFlow`s,
    works out the data rate), `MediaGallery`, `NsdFinder`, `SyncService`,
    `Notifier`.
  - `ui/`: one folder per screen; `App.kt` is the Navigation 3 back stack,
    the floating nav and the shared element scope; `common/` has the icons
    (the design's own stroke paths), shapes and rows; `theme/` the colors and
    the type (Montserrat, Poppins, Space Grotesk, all OFL).

State (paired Frames, tokens, what's been synced) lives in the app's files
dir under `sync/`. On the first start after updating from the old Tauri app,
the app moves the old pairings and sync index there, so it remembers your
Frame and what it already downloaded. Pair again only if that migration
failed and your Frame is missing.

## Build

Needs the Android SDK (platform 37), the NDK, a JDK 17+, Rust with
`rustup target add aarch64-linux-android x86_64-linux-android`, and
`cargo install cargo-ndk`.

```sh
cd android
./gradlew assembleDebug        # -> app/build/outputs/apk/debug/app-debug.apk
./gradlew installDebug         # onto a phone or emulator
./gradlew assembleRelease      # -> app/build/outputs/apk/release/app-release.apk
```

Gradle builds the core with cargo-ndk (arm64 for phones, x86_64 for the
emulator) and writes the Kotlin bindings from a host build before compiling
anything. `-PskipRust` reuses what's already in `app/build`.

Release builds are signed with `keystore.properties` (`storeFile`,
`storePassword`, `keyAlias`, `keyPassword`) when there is one, otherwise with
the debug key. A release has to be signed with framecorder's release key (the
one 0.1.x was signed with, `CN=framecorder`, certificate SHA-256
`66f8d49d...0383f1`): Android won't install an update signed with any other
key over it, so people would have to uninstall first.

Material 3 Expressive (button groups, floating toolbars, wavy progress,
shapes) only ships in the material3 1.5 alphas so far, so that one
dependency is an alpha; the rest is stable.

## Trying it without a Frame

`framecorder-sync` runs on any Linux, WSL included. The emulator reaches the
computer at `10.0.2.2`, which the sweep finds by itself:

```sh
cd sync && cargo build --release
mkdir -p /tmp/fc/Videos/framecorder/clips /tmp/fc/.config/framecorder/sync
HOME=/tmp/fc ./target/release/framecorder-sync --no-mdns &
# a pairing code, the way the headset tab writes one
echo "{\"code\":\"123456\",\"expires\":$(( $(date +%s) + 600 ))}" > /tmp/fc/.config/framecorder/sync/pairing.json
# a new clip, the way the recorder saves one
cp some.mp4 /tmp/fc/Videos/framecorder/clips/a.mp4.part && mv /tmp/fc/Videos/framecorder/clips/a.mp4.part /tmp/fc/Videos/framecorder/clips/a.mp4
```

## Not yet

- Thumbnails made on the headset, and which game a clip is from.
- Deleting from the Frame only works once the headset's
  `delete_after_sync` gets set from somewhere; nothing writes it yet.
