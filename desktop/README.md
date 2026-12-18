# framecorder desktop

the desktop app, native rust on [gpui-ce](https://github.com/gpui-ce/gpui-ce). it runs the same sync core as the android app (`../app/src/core`), so pairing, the pinned tls, the event stream and resumable downloads are all the same code.

this is the new design from the redesign canvas: a sidebar with your frame and updates, a grid of clips by day, pairing on its own screen, settings.

## running it

```sh
cargo run --release
```

linux needs a few dev packages to build (`libxkbcommon-dev libxkbcommon-x11-dev libfontconfig-dev libfreetype-dev libwayland-dev libasound2-dev`) and a vulkan driver to run. mac and windows need nothing extra. on a tag, ci makes `framecorder-x86_64.AppImage` (built on ubuntu 22.04 for older glibcs, run on fedora, arch, debian, ubuntu and opensuse; on first run it adds itself to the app menu), `framecorder-setup.exe` (an installer, from `windows/installer.iss`: per user, no admin, start menu and desktop shortcuts, listed in installed apps) and `framecorder-desktop-macos.dmg`: a universal `framecorder.app` (apple silicon and intel) with the Info.plist from `macos/`, which has the local network keys macos needs before it lets the app find the frame. the site's download buttons point at these.

no frame around? the demo fills it with made up frames and clips, nothing syncs and nothing's saved:

```sh
cargo run -- --demo clips      # `--help` lists the screens, demo.rs makes them
cargo run -- --demo live-on    # the live page with a made up picture; report-review, report-sent and so on for the report steps
```

## what it does

- recordings land in `~/Videos/framecorder` (`~/Movies/framecorder` on a mac) with clips in `clips/` and screenshots in `screenshots/`. settings lets you change the video folder or pick a separate screenshot folder. reset screenshots to follow the video folder again. existing files stay put. if either folder disappears, downloads pause until both are available. on linux, pick a subfolder inside a static mount point so it disappears when you unplug the drive
- keys 1 through 4 show everything, clips, recordings or screenshots. search accepts several words together, like `photo png` or `yesterday video`. open a screenshot and use the arrow keys to browse the results. ctrl+c (cmd+c on a mac) copies a single screenshot as both an image and a file. delete moves it to the trash. esc closes the viewer
- several at once, like the android app: ctrl-click (cmd on a mac) picks a clip, shift-click the range from the last one clicked, and a drag across the library picks everything it crosses, scrolling at the edges. while anything's picked a plain click picks or lets go instead of opening, ctrl+a picks everything on screen, ctrl+c copies the files, delete asks before moving them to the trash and esc lets go. the bar at the bottom says "3 selected · 195 MB", copies them, shows them in their folder, or moves them to the trash after asking once
- a notification per new clip, with open and show in folder. settings can turn them off
- pairing finds the frame by name (mdns) and by knocking on every nearby address, for routers that drop multicast, and takes its address typed in or a `framecorder://pair` link pasted. it pairs on the sixth digit
- the frame page: record, stop, save clip, screenshot and the mic, how it's doing (battery, storage, a download coming in), the settings for its next recording (shape, which eye, or both eyes blended into one level picture on a frame new enough to do it), what's here from it, and a connection check that runs the real checks one by one and says what each saw
- the live page: what the frame shows, as it shows it. the sync core pulls one stream from the frame and serves it at `http://127.0.0.1:38620/live.ts`, so obs (media source, local file off, that address as input) or anything that plays a url records it, and the page shows a small picture of it (ffmpeg decoding 5 frames a second at 480x270, about 40% of a core for a 1080p60 stream, only while the page is up; a dev build without an installed ffmpeg says so and obs still works). fullscreen fills the screen with it at up to 1080p, every frame, with sound, so the window can be cast (airplay, a projector, a capture card); esc, f or a double click leaves. it stops when you stop it or close the window
- report an issue, in the sidebar on every page: say what went wrong, see exactly what goes with it (this app's version and os, the frame's diagnostics and logs, this app's log) and that it lands on a public github issue, then send. the issue number and link come back, with a button to open it
- the tray icon (menu bar on a mac) lets you open the app, sync now or quit. with a connected frame you can start or stop recording, save a clip or take a screenshot. closing the window leaves it syncing there, the first time a notification says so. "keep running when closed" in settings turns that off, then closing quits. the tray on linux is a StatusNotifierItem over dbus (no gtk), which kde, and gnome with the appindicator extension, show. no tray means closing quits, same as turning keep running off
- "start with the computer" (`--minimized` starts it straight in the tray)
- choose release or nightly for each connected headset in settings → frames. switching starts the update on that frame. older headsets only show the update link in the frame's card when an update is available
- png thumbnails and the image viewer work on their own. video thumbnails come from ffmpeg (one frame a second in, cached in `~/.cache/com.framecorder.app/thumbs`). gpui can't decode video, so the app ships a small lgpl ffmpeg next to itself, built by `ffmpeg.sh` (decoding only, about 3.5 MB). `cargo run` uses an installed one, and without any videos show plain tiles
- settings → this computer → build branch sets which builds this app offers. release follows the latest release. nightly follows signed builds from dev. switching checks right away. the app looks for `framecorder-x86_64.AppImage` / `framecorder-setup.exe` / `framecorder-desktop-macos.dmg`, and the pill in the sidebar downloads it then restarts into it. on windows that's the installer, run silently, which closes the app, installs over it and starts it again. on linux the new AppImage is renamed over the old one (only from an AppImage, a build of your own doesn't update). on a mac the new `framecorder.app` is copied out of the dmg and swapped in for the old one, which reopens once it has quit (only from a `framecorder.app`)
- only one copy runs at a time. opening it again while it's running brings the running one's window up and leaves

## coming from the old tauri app

the old 0.1.x tauri app can't update itself. download the new app once from [the site](https://framecorder.coah80.com/) and open or install it. your pairings and settings carry over, and the new app closes the old one for you:

- same state folder (`~/.config/com.framecorder.app` on linux) and the same `prefs.json`, so pairings and settings carry over
- "start with the computer" goes by the old app's name, so if it was on, it gets pointed here on start
- if the old app is running, it gets closed on start (`oldapp.rs`), otherwise both would download everything

## layout

- `main.rs` args, the tokio runtime, the window
- `sync.rs` the engine, and the bridge from its listener to the ui thread
- `app.rs` all the state and everything you can do
- `sidebar.rs`, `clips.rs`, `frame.rs`, `check.rs`, `live.rs`, `report.rs`, `pair.rs`, `settings.rs` the screens; `remote.rs` what a frame's tab is up to; `preview.rs` the live page's picture, through ffmpeg; `sound.rs` its sound in fullscreen, ffmpeg into cpal
- `widgets.rs`, `theme.rs`, `assets.rs` buttons, colors, the fonts and icons (baked in)
- `tray.rs`, `prefs.rs`, `thumbs.rs`, `clipboard.rs`, `selfupdate.rs`, `autostart.rs`, `oldapp.rs`, `format.rs`, `demo.rs` the rest
