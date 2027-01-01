# how framecorder records the frame

this is the long version of "how it works" from the readme: how framecorder gets the picture off the frame's panels, turns it into a normal flat video, and writes it out with audio, without costing the game anything you'd notice.

the short version: it reads the exact buffer the vr compositor is sending to the panels, un-warps one eye (or blends both) with a single compute shader, and hands the result straight to the hardware encoder. video frames stay off the cpu.

```
 vr compositor ──► scanout buffer (what the panels show, both eyes, lens-warped)
                          │  borrowed, zero copy (kms + dmabuf)
                          ▼
                 vulkan compute shader  ◄── lookup grid (steamvr's lens data, built once)
                          │  un-warp, fix color fringing, scale, rgb → nv12
                          ▼
                 hardware encoder (qcom iris, v4l2) ──► hevc / h264 packets
                                                           │
 pipewire: game audio + mic ──► mix ──► aac ───────────────┤
                                                           ▼
                                       session thread ──► recording (.mp4)
                                                      ├─► replay buffer ──► clips
                                                      └─► live view ──► paired apps (mpeg-ts)
```

## 1. finding what the panels show

most vr recorders record steamvr's mirror window, or ask the game for its eye textures. both give you something that isn't quite what you saw: no passthrough, no overlays, different timing, sometimes a different frame entirely.

framecorder goes one level lower, to the display itself (`src/kms.rs`). on linux the panels are driven through kms, and whatever's on them is a framebuffer attached to a plane on the display's crtc. the vr compositor owns the display (it's drm master), but anyone can *look* at it:

1. open `/dev/dri/card0`, turn on universal planes, and find the crtc with an active mode. that gives the panel's resolution and exact refresh rate (worked out from the mode's pixel clock, not the rounded number)
2. find the plane on that crtc with the biggest framebuffer. that's the compositor's output, not a cursor or anything small
3. every frame, wait for vblank, then ask the plane which framebuffer it's scanning out right now

getting from a framebuffer id to the actual memory behind it is the one privileged thing framecorder does. the kernel only hands out buffer handles for someone else's framebuffer to processes with `CAP_SYS_ADMIN`.

the installer gives that capability to `framecorder-grab`, a tiny root-owned helper in `~/.local/lib/framecorder`. it exports the buffer as a dmabuf, a file descriptor for a chunk of gpu memory, and passes it to the recorder over a socket.

automatic updates leave the helper alone, so replacing the recorder doesn't lose the permission. the installer compares the installed helper with the new one and asks for authorization if they differ. without an unlocked helper, the tab records steamvr's headset view instead, which needs no permission.

a couple of details that matter:

- **framebuffer ids get recycled.** when the compositor rebuilds its swapchain, the same id can point at a different buffer. so framecorder identifies buffers by the dmabuf's inode instead, since every export of one buffer shares the same dma_buf file
- **the compositor might still be drawing.** polling the dmabuf waits on its fence, so we never read a half-drawn frame
- **the compositor only flips between a few buffers.** each one gets imported once, near the start, and after that every frame is just "which of the ones we already know is on screen"

the frame's scanout is both eyes side by side, 2160 px per eye, with the lens distortion and chromatic aberration correction already baked in. that's about 37 MB per frame, which is why nothing about it should ever go near the cpu.

## 2. borrowing it in vulkan

the dmabuf gets imported into vulkan as an image (`src/gpu.rs`), exactly as it is:

- **same memory, no copy.** `VK_EXT_external_memory_dma_buf` imports the fd as device memory, and the image is bound straight onto it
- **same tiling.** the adreno keeps scanout buffers ubwc-compressed. `VK_EXT_image_drm_format_modifier` with the buffer's own modifier means vulkan reads the compressed layout directly, with no decompress pass
- **borrowed, then handed back.** every dispatch does a queue family ownership transfer from `VK_QUEUE_FAMILY_FOREIGN_EXT` to us and back again, in `GENERAL` layout both ways. so the driver never decompresses, discards or rearranges the image behind the compositor's back

the command buffers for every (scanout buffer, encoder buffer) pair are recorded once at import. per frame, framecorder just submits one of them and waits on a fence.

## 3. un-warping the eyes

the panels show the picture *after* the lens pre-distortion, so a straight crop looks like a fisheye with colored fringes. to get a normal flat video, framecorder undoes exactly what steamvr did, using steamvr's own lens data (`src/lut.rs`).

this all happens once, at startup:

1. **read the lens model.** ask steamvr's `ComputeDistortion` on a 97×97 grid over each eye's panel. for every panel spot, that says which point of the eye's render target it shows, separately for red, green and blue (the compositor shifts the channels differently to cancel the lens's color fringing)
2. **work out the widest clean view.** steamvr's hidden area mesh says which parts of the render target are never drawn, and the distortion grid says which parts land on the panel at all. a binary search finds the widest view at your aspect ratio (16:9, 1:1 or 9:16) whose edges are all actually drawn, so there are no black corners. that comes out around 77° square or 64°×96° tall, then pulls in 3% from the edge, where the lens is blurriest
3. **invert the lens, per output pixel.** for every point on a grid 8 output pixels apart: turn it into a view direction, undo the eye's roll (so the video stays level with your head), turn that into a render target spot, then solve for the panel position that shows it with newton's method on the distortion grid. that runs three times, once per color channel
4. **decide how hard the shader has to work.** if the color fringes are narrower than a third of a video pixel everywhere, the per-channel correction gets turned off entirely. if the video shrinks the panel by more than 1.5×, supersampling gets turned on so it doesn't alias
5. **sort the picture into tiles.** the video is cut into tiles of 32×8 pixels, four grid cells in a row (`src/tiles.rs`). every cell gets a note of what it needs: one read per pixel where the three channels line up, a read per channel where red or blue drift more than 0.3 px from green, nothing where the lens shows nothing. with both eyes, a cell also takes the eye its blend weights ask for, and only the cells inside the crossfade read both. tiles with a cell that reads both eyes go on one list, all the others on another

one gotcha: the frame's compositor scans each eye out turned 180° inside its own half, while steamvr describes the panels upright. that was only found by recording on a real headset and getting upside-down videos. the shader flips each half back per sample, which keeps the seam between the eyes clean.

`--eye both` builds two grids for the same level view direction, centered between the eyes. the automatic crop fits the area visible in either eye at the chosen aspect ratio. hidden areas are checked in the level render target before applying the compositor's cant. the blend copies steamvr's own headset view in its "both eyes, left/right dominant" modes (vrmonitor calls `SetHeadsetViewBlendRange(0.9, 1.0)` or `(0.0, 0.1)` for them, and the compositor draws the right eye over the left with a linear alpha ramp across that part of the overlap). so the dominant eye (`--dominant`, right by default) fills everything it sees, and the other eye shows only past the dominant eye's inner edge, fading in linearly over the tenth of the overlap next to that edge. the middle of the picture comes from one eye, so nothing ghosts there; nearby objects can only ghost inside that narrow fade. like steamvr, the overlap is measured at the picture's top and bottom rows, where the round lens edge pulls it in most (the middle row if a corner is one eye only). if one eye cannot show a direction, the other supplies it.

the result is a small lookup grid (a few thousand points), the cell notes and the two tile lists, uploaded to the gpu once. per frame, the gpu does no lens math and decides nothing.

## 4. the one shader

every recorded frame is one small job for `shaders/convert.comp`, reading the scanout and writing the encoder's input. one workgroup converts one tile:

- **tiles.** the workgroup loads the grid points and cell notes its tile needs into shared memory once. each invocation does a 2×2 block of pixels, and each pixel's source position is a bilinear blend of its cell's corners
- **blended eyes.** with `--eye both`, the tiles that read both eyes run through a second build of the same shader. every other tile reads one eye, exactly like a single-eye recording does
- **sharp reads.** each sample is catmull-rom in 5 bilinear taps instead of plain bilinear. the panel image has already been resampled once by the compositor, and a soft filter on top of that looked noticeably blurrier than steam's own recorder
- **color fringing, only where it matters.** near the middle of the lens the three channels line up, so a pixel gets one read. only tiles with a cell where red or blue drift more than 0.3 px from green do three separate reads
- **straight to nv12.** colors go through bt.709 limited range. the scanout is already gamma-encoded, which is what video expects, so there's no transfer conversion. a 2×2 block is exactly one chroma sample, so an invocation writes its two pairs of luma and its pair of chroma as 16-bit words straight into the encoder's input buffer (a dmabuf the encoder owns). no two invocations share a word, so there are no atomics

that costs about 0.45 ms of gpu per recorded frame for one eye and 0.6 ms for both eyes blended, with the gpu at its top clock (903 mhz) and busy with something else.

### why it's cut up like that

an earlier version of this shader made the same reads and wrote the same bytes, and cost over six times as much: 4 ms a frame with both eyes. none of that was the reads. it was how the work was laid out for the adreno:

- **nothing is decided while it runs.** the filter, the channels and the eyes are baked in when the shader is built (specialization constants). a branch on a setting the shader looks up as it runs costs as much as running both sides, even when every pixel goes the same way
- **a tile does one thing.** the gpu runs invocations 64 at a time, a workgroup at a time. when they branch differently inside one, each side costs about as much as if all 64 had taken it. so what a tile needs is settled for the whole tile, once, at startup
- **small invocations.** how many workgroups the gpu keeps going at once depends on how many registers the shader needs at its worst point, and that grows with the pixels one invocation holds on to. 2×2 pixels converts a frame well over one and a half times as fast as 4×2 did
- **one read at a time.** left alone, the compiler starts every read an invocation is going to make before it uses any of them, and has to hold all their results at once. so each sharp read is made to wait for the one before it: its position gets that earlier result added, times a zero the shader is only handed as it runs, which the compiler can't see through. that takes the shader from 19 registers to 13, and the gpu from 10 workgroups at a time to 14
- **the heavy tiles get their own build.** reading both eyes takes the most registers. with that path in the same shader, every other tile would be held to fewer workgroups at a time as well, so those tiles run through a build that has only that path
- **no handing pixels around.** packing bytes from several invocations into one 32-bit word through shared memory cost more than all the texture reads together. 16-bit writes mean an invocation finishes its own block

it runs on its own vulkan queue with a global priority (`--gpu-priority`), `high` by default. `low` only runs when the game leaves the gpu idle, which is the nicest to the game, but on the frame the compositor draws every frame into the one scanout buffer, so in a heavy game `low` reads late: missed frames, and frames torn by the compositor drawing the next one in while we read. `high` costs the game the shader's time on the frames it's gpu bound, for a steady, clean capture.

## 5. timing

capture is paced off the display itself:

- the frame rate defaults to the panel's refresh rate (72 or 90), or half of it at 120 or 144, so every recorded frame is the same distance apart
- each loop waits for vblank, and only grabs a frame when the next slot on the frame grid is due (with half a refresh of tolerance). so 60 fps on a 72 hz panel still works, it just judders a bit
- timestamps come from the vblank's own `CLOCK_MONOTONIC` time, the moment the frame actually went to the panels. audio uses the same clock, which is what keeps them in sync
- if the encoder is still busy with all its input buffers, that frame gets dropped instead of blocking. the loop never waits on anything but vblank and its own shader
- once the os starts thermally throttling (non-fan `cpufreq`/`devfreq`/`cpuidle`/`gpu`/`kgsl` cooling devices or passive trip cooling devices on cpu, gpu or video zones showing `cur_state > 0`), a cpu, gpu or video encoder sensor holds at 102°C (temporary ceiling until telemetry sets a permanent cap), or the PMIC's battery current/voltage limiter (BCL) trips an alarm, recordings at 60 fps or more grab every other frame at half the bitrate until throttling and BCL alarms clear (and back down to 95°C if the ceiling tripped) for 30 s, and the tab says so. a frame pushed that hard (a heavy game with passthrough on) has rebooted itself, and at that point the game needs the headroom more than the video needs the frames

## 6. encoding

the snapdragon's hardware encoder (qcom iris) is driven directly through the v4l2 stateful encoder interface (`src/encoder.rs`). nothing is in between: no gstreamer, no ffmpeg for the video.

- the encoder's input queue takes the nv12 dmabufs the shader writes into, so the frame goes gpu → encoder without anyone copying it
- hevc (default) or h264, 40 mbit/s by default, no b-frames, a keyframe every 2 seconds, and the profile, level and tier worked out from the resolution, fps and bitrate
- starting a recording mid-session forces a keyframe, so the file doesn't open on a wait for the next one
- if opening the encoder returns EBUSY, EAGAIN or EEXIST, the recorder retries every 200 ms for up to 2 seconds. that gives the driver time to close the previous session. if it still refuses, the recorder names the processes it can see holding the encoder open. if it finds none, it suggests restarting the headset.

encoded packets come out of mmapped buffers and go off to the session thread. the capture loop itself never touches a file.

### screenshots

the tab lists both thumbstick bindings under **Settings → Shortcuts**. holding the left thumbstick saves a clip from the replay buffer. holding the right one takes a screenshot, even when the buffer is off. **Change in SteamVR** opens the controller bindings.

a screenshot takes the next frame the shader produces, before video compression. with `--control` the recorder has one extra nv12 buffer. a worker holds the chosen buffer while it reads the visible rows, converts limited-range bt.709 to rgb and writes a png one row at a time. the other three buffers stay available to video. a paused recorder can run the shader once without queueing video or advancing the recording. the tab waits through the same fade as recording unless "Record this tab" is on. before capturing, the tab hides any active toast and, for keybind screenshots, buzzes once the hold registers and waits for release plus a brief delay so SteamVR's hold ring clears.

when nothing is capturing, the tab runs `--screenshot` in a separate process. it needs one buffer and skips the audio and video encoders. either way the writer renames `.png.part` to `.png` when it's done. the sync service watches the `screenshots` folder and includes its files in listings and events only for apps that send `X-Framecorder-Screenshots: 1`.

the desktop sync client puts recordings in the video folder and clips in its `clips` subfolder. screenshots follow the video folder in `screenshots` unless the user picks a separate destination. the client stages each download beside its final file so the rename stays on one drive. it checks both destinations every two seconds and pauses downloads if either disappears. it never recreates a missing custom folder during sync.

## 7. audio

audio comes from pipewire (`src/audio.rs`):

- **game audio** is a capture stream with `stream.capture.sink`, which listens to the monitor of whatever the default output is. it's marked passive, so listening in doesn't keep the speakers awake when nothing's playing
- **the mic** is a normal capture stream. the frame mutes it whenever the headset's off your head, so desk tests come out silent. the frame's two mic capsules show up in pipewire as a chain (the raw capture, eq, echo cancelling, noise suppression) ending at "Built-in Audio Capture", a loopback steamos puts in front of every mic, usb and bluetooth ones too. apps may record only from those loopbacks (`/etc/wireplumber/wireplumber.conf.d/10-access.conf`), and smart filters or wrapped raw nodes refuse a link, so `src/mics.rs` skips those and lists hardware loopbacks, unwrapped devices, virtual sources (`Audio/Source`, `Audio/Source/Virtual`, `Audio/Duplex`), and a sink monitor when an `Audio/Sink` is set as `default.audio.source`. the recorder pins the mic stream to the picked mic, or the default while it isn't plugged in. it sets `target.object` together with `node.dont-fallback`, `node.dont-move`, `node.dont-reconnect` and `node.linger`, since wireplumber otherwise marks a stream on the default mic to follow default changes, and adds `stream.capture.sink` when targeting an `Audio/Duplex` or `Audio/Sink` node. the default is steamos's, except a bluetooth headset's: wireplumber switches a headset to its call profile (hsp/hfp) as soon as anything records from it, and then the game plays through it at phone-call quality, so the frame's own mic stands in. the recorder watches the default mic and sources coming and going, and replaces the mic stream in place when the one it should use changes. steamos's echo cancelling follows the default mic, so a picked one that isn't the default comes in without it

every chunk gets stamped with `CLOCK_MONOTONIC`, the same clock the video uses. the mixer puts both sources on the video's timeline and mixes them into one track, so every player plays the mic. while the mic's talking, the game ducks to 6 db under it (never more than 26 db, and not at all when it's already quieter), dropping in 15 ms and coming back over about half a second once you've stopped for 0.4 s, so a loud game never drowns out the voice. the mic is digital silence when nobody's talking, so only speech sets it off. with split tracks on (`--mic-track`, the tab's default) the game and the mic also get a track each, raw, for editing. the mix stays first, since that's the one players, phones and the live view play. each track is aac-encoded with ffmpeg (`src/aac.rs`). it's our own small ffmpeg, linked into the recorder (`packaging/ffmpeg.sh`), so a steamos update that swaps the system's ffmpeg can't stop it starting:

- small timing wobbles get bridged
- anything more than 50 ms off gets resynced by padding silence or dropping samples, so it can't slowly drift out of sync
- a source that goes quiet for a second gets padded with silence, so files always have continuous audio

## 8. files, pausing and clips

one session thread (`src/mux.rs`) takes the video and audio packets and sends them wherever they're wanted. one encoder feeds everything, so recording and clipping at once never means two encodes.

- **recordings** go to a writer thread (`src/writer.rs`, ffmpeg's muxer) as `name.mp4.part`, which gets renamed to `name.mp4` once it's finished. a slow disk can't hold up capture, and the sync service never picks up half a file. mp4s are hybrid (ffmpeg's `hybrid_fragmented`, the same idea as obs's hybrid mp4): fragmented every keyframe while they're written, then turned into a regular mp4 on any clean stop (ctrl+c, ssh dropping, the tab quitting). if the headset dies partway, the `.part` still plays up to the last couple of seconds, and the tab gives it its real name back the next time it starts the recorder. mkvs survive the same way. with `--remux` ("remux recordings to mp4" in the tab) a finished mkv recording is copied packet for packet into an mp4 straight from its `.part`, with the video put back on its exact frame grid since mkv only keeps milliseconds, and the mkv goes. clips are never remuxed, that would hold up the next one
- **the folder** is `~/Videos/framecorder` or `framecorder` on a drive under `/run/media` (`src/folder.rs`, from `/proc/self/mountinfo`; an `mmcblk` source is the microSD card). a picked drive counts only while what's mounted deepest above its folder isn't in memory, because a card that's pulled leaves its mount point behind on `/run`, which is tmpfs, and recording there would fill ram. until it's back, files go to `~/Videos/framecorder`. the tab names each file and passes the path to the recorder, so changing format or folder never restarts it. the sync service watches whichever folder is in use: it wakes on mountinfo changes and on `ui.conf` changes, and re-execs itself in the new folder when it moves
- **live view** sends the same video and mixed AAC packets to paired apps as MPEG-TS through the sync service's authenticated `GET /live`. The tab starts capture for the first viewer and stops it after the last leaves, unless recording or clipping still needs it. Each viewer has at most 8 MiB queued; a slow viewer skips ahead to the next keyframe. Local socket writes never wait for a reader: the recorder asks for a 4 MiB socket send buffer and holds up to 8 MiB in backlog, dropping stale backlog on overflow while keeping a fresh keyframe, since a keyframe at 40–80 Mbit/s can be bigger than the default socket buffer. On the desktop, a player like OBS stays connected while the relay reconnects to the headset, and picks up again at the next keyframe. Live holds the last frame while capture is paused.
- **pausing.** by default the recorder starts paused and skips the framecorder tab and its closing animation. paused time is cut out of the timeline. with "Record this tab" on, capture starts immediately and continues through the tab for recordings, clips and live view
- **clips** come from a replay buffer (`src/replay.rs`): the last N seconds of already-encoded packets, kept in temporary segments on disk. ram holds their locations and recent writes waiting to reach disk; if disk storage is unavailable or fails, the buffer falls back to ram. the segment files are unlinked as soon as they're opened, so they disappear when the buffer and any clips being saved let go of them, even after a crash. nothing gets re-encoded. saving a clip finds the last keyframe far enough back, rebases the timestamps to zero and writes those packets out, on its own thread. starting a recording turns the buffer off, since the recording has it all anyway

## 9. the other source: steamvr's headset view

`--source headset` records steamvr's headset view instead, the same picture steam's own recorder saves (`src/headset_view.rs`). it's steamvr's flat render of the game's eye images, before any lens distortion, so it's only resampled once.

framecorder shares its vulkan device with steamvr through `IVROverlayView`, and every frame it acquires the newest view texture. it copies that into an image of its own and runs it through the same shader, with a plain fit-to-frame grid.

the catch is that steamvr only renders that view while something's recording it. that costs the game about 0.45 ms of gpu per frame and the odd reprojected frame. on the frame it's also fixed at 1920×1080 of the left eye, and steamvr ignores requests for another size or eye. the recorder can scale that picture down to 1280×720. if you picked 1440p, the tab uses 1080p until the panels are available again. the panel source makes steamvr render nothing extra, which is why it's the default.

## what it all costs

measured on a steam frame (snapdragon 8 gen 3, adreno 750), 1920×1080 hevc:

| | |
|---|---|
| gpu | ~0.45 ms per recorded frame for one eye, ~0.6 ms for both eyes blended, at the gpu's top clock. 3 to 5% of the gpu at 72 fps |
| cpu | ~5-7% of one core (out of 8) with game audio + mic, ~2% more with split tracks |
| ram | ~10 mb of its own, plus replay packet locations and pending disk writes when clips are on; packet bytes fall back to ram if disk storage fails |
| encoding | the hardware encoder, no cpu or gpu time |
| the dashboard tab | under 1% of a core, sleeps when the menu's closed |

every recording writes a `<video>.perf.csv` next to it with the cpu, gpu and memory use, so you can check it in your own games (`--no-perf-log` turns that off).
