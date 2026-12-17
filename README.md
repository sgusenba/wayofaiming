# wayofaiming

A webcam-based shooting trainer in the style of optical aim-trace systems:
a camera on the barrel watches the target, the program draws your aim trace
live, detects the shot from the microphone and analyses your hold.

![Demo mode](docs/demo.png)

## Platform

**wayofaiming is a Windows-only program** (Windows 10/11, x64). Only the
Windows exe is built, tested and released; no other operating system is
supported. The code may still compile elsewhere for development (e.g.
`--demo` on Linux), but that is not a supported build.

## How it works

| Step | Where |
|---|---|
| Camera frame → find the black aiming mark → aim point in mm (image centre = aim) | `crates/core/src/detect.rs` |
| Microphone → shot detection (transient above threshold and background) | `crates/core/src/shot.rs` |
| Align audio/video clocks, interpolate aim at the shot, hold metrics | `crates/core/src/session.rs` |
| ISSF ring geometry and decimal scoring (10 m air rifle / air pistol) | `crates/core/src/target.rs` |
| Saving/loading sessions and settings (JSON) | `crates/core/src/storage.rs` |
| Camera thread (nokhwa), audio callback (cpal), UI (egui) | `crates/app/src/` |

`wayofaiming-core` has no hardware dependencies and is unit-tested
(`cargo test`). The app is a thin layer around it.

Per shot it reports: decimal score, share of the last second the aim was in
the 10, mean aim speed over the last 1 s and 250 ms, and hold spread. The shot
trace is coloured green (earlier), yellow (last second), blue (last 0.2 s)
and red (follow-through).

## Sessions, review and replay

- Every session is **saved automatically after each shot** (and on exit), so
  nothing is lost if the program or PC crashes. *New session* starts a fresh one.
- **Saved sessions** lists past sessions (date, target, shots, total). *Open*
  shows one for review; the live camera keeps recording in the background
  until you press *Back to live*.
- **Replay** plays back the aim movement of the selected shot; the hole
  appears at the moment of the shot. *Replay speed* is adjustable from 0.1×
  to 2× (1× = real time).
  Keys: `←` `→` previous/next shot, `Space` replay (or stop it).
- **Trace length** (under *Shots*): how much aim trace is stored with each
  shot before the shot (default 1.5 s) and after it (follow-through, default
  0.4 s), together up to 20 s, and how long the live trace is while aiming
  (0.5-20 s). Older parts of a long trace are drawn fainter. Applies to new
  shots; saved sessions keep the length they were recorded with.
- **Auto replay** (switch on under *Shots*) replays every shot by itself a
  chosen time after the shot (e.g. 4 s), so you can analyse it straight
  away. The target shows a countdown; `Space` or a new shot cancels it.
- **Series**: *Clear the target after 5 shots* shows only the current series
  on the target (as on an electronic scoring system); with the next shot the
  target is empty again. Nothing is deleted. Selecting an older shot shows
  its series. The shot list has a total per series. 0 shows all shots.
- **Overview** shows all shots of the session on the target, coloured by
  series, with total, ring total, average, best and worst shot, ring
  distribution, group centre (e.g. "1.2 mm right, 0.4 mm low"), group size
  and a table of all series.
- Settings (camera, microphone, target, threshold, latency, calibration) are
  remembered between runs.

Files are stored in `%APPDATA%\wayofaiming`.

`--data-dir <folder>` uses another folder (e.g. on a USB stick).
*Export CSV* writes the shown session to your Documents folder.

## Install

Download `wayofaiming-windows-x64.zip` from the latest
[release](https://github.com/sgusenba/wayofaiming/releases/latest), unzip it
into a folder you can write to (e.g. `Documents` or `%LOCALAPPDATA%`, not
`Program Files`, so updates can be installed) and double-click
`wayofaiming.exe`. Pick camera and microphone in the window. No installer or
extra runtime is needed. Windows "N" editions need the *Media Feature Pack*
for camera access.

## Updates

At startup the program asks GitHub for the latest release. If it is newer
than the running version it downloads `wayofaiming.exe`, checks it against
the published SHA-256 checksum and replaces the program file; a banner
offers *Restart now*, and the new version runs from the next start. The
replaced file is kept as `wayofaiming.exe.old` until then and deleted
automatically. Under *Updates* in the side panel you can see the current
version, *Check now*, and switch off *Install updates automatically* (you
then only get a notice with an *Install update* button). Nothing is sent to
GitHub except the request for the release info.

## Versions and releases

Releases are fully automatic (`.github/workflows/build.yml`, all jobs on
Windows):

1. Every push and pull request runs the tests, clippy and a release build.
2. When a pull request is merged into `main` and these succeed, the
   *release* job takes the last released version (the highest `vX.Y.Z`
   tag), raises the patch number (`0.1.4` → `0.1.5`), builds the exe with
   that version and publishes a GitHub release tagged `vX.Y.Z` on the merged
   commit, with the zip, the exe and its checksum. Nothing is committed to
   `main`, so branch rules (required checks) don't block it.
3. For a minor or major step, set the new version (e.g. `0.2.0`) in the
   workspace `Cargo.toml` in your pull request; if it is above the last
   release it is used as is. Otherwise `Cargo.toml` can stay unchanged; the
   released exe always reports the tag's version.

## Hardware notes

- **Field of view is the key constraint.** A normal webcam sees ~60°; at 10 m
  the black aiming mark would be ~2 px wide. You need a narrow lens (USB
  camera with M12/CS-mount 25-50 mm lens) or a scaled-down target at short
  dry-fire distance. Aim for a black mark at least ~80-100 px across.
- **Frame rate**: higher is better for trace detail. Use `--width --height
  --fps` to request a mode; the side panel shows the actual rate.
- **Microphone**: the camera's built-in mic works. Adjust *shot threshold*
  (white line in the meter, dB scale) until the meter only goes red on the
  shot / trigger click.

## Quiet (electronic) triggers in dry fire

An electronic trigger in dry-fire mode makes almost no sound. Options, best
first:

1. **Microphone close to the trigger** (clip-on/lavalier mic or a cheap piezo
   contact mic taped to the stock) plus **Quiet trigger filter**: a 2 kHz
   high-pass that removes hum, fans and voices so the faint click stands
   out. Then lower *shot threshold* (it now goes down to 0.002) until the
   click just crosses the white line.
2. **Shot key**: any key registers a shot. Click *Shot key*, then press the
   key. A USB foot switch or a presenter remote (they send PageDown, F5,
   etc.) works as a hands-free release button. The shot time is when the
   key arrives (within one screen frame), so it is a little less exact than
   the microphone. The program window must have focus.

## Shot rules (against false shots)

Cocking, reloading or putting the gun down can click just like the trigger.
Under *Camera & microphone* two rules decide whether a sound from the
microphone counts as a shot:

- **Only count shots while aiming at the target** (on by default): the aim
  must be on the target face at the sound and for most of the second
  before it. With the gun lowered or the target out of view, nothing counts.
- **Min. time between shots** (default 10 s, 0 = off): a sound sooner than
  this after the last shot does not count.

Sounds that don't count are listed in the status lines with the reason.
The shot key always counts.

## Learned trigger sound (against false shots)

The microphone alone cannot tell a trigger click from a cable knock: both
are short, sharp sounds. Under *Camera & microphone* → *Trigger sound* the
program can learn what your trigger sounds like:

1. Set the *shot threshold* so the trigger click crosses the white line.
2. **Learn trigger**: release the trigger 5 times, about a second apart.
   Then switch on *Only count the learned trigger sound* (off by default):
   from then on only sounds that match it count as shots.
3. **Learn noises** (recommended): make the noises that caused false shots
   (knock the cable, put the gun down, …), then press *Done*. A sound that
   is more like these than like the trigger is ignored.

Each sound's fingerprint is its spectral shape (energy in 10 frequency bands,
independent of loudness; the lowest, below 150 Hz, catches the dull thumps of
handling the gun), how fast it decays and its level. Sounds learned with an
older version (9 bands) keep working; learn them again to use the low band. *min. match*
sets how similar a sound must be (higher: fewer false shots, but a real
shot may be missed). The side panel shows the match of the last sound;
ignored noises are listed in the status lines. The shot time is still the
start of the click; the decision takes about 0.1 s. The learned sound is
stored in the profile, so each gun can have its own.

*Save last … sounds (WAV)* writes the most recent sounds (shots, ignored
noises, taught examples) into a folder in Documents, to check them or send
them in for improving the detection.

If the side panel says **Microphone overdriven**, loud sounds are being cut
off (all sounds reach the same level and stay there, or hit full scale), so
the trigger is hard to tell apart from other sounds. Lower the microphone
level, or switch off *Audio enhancements* / automatic gain for the
microphone in the Windows sound settings.

If your trigger makes different sounds from shot to shot (e.g. sometimes a
click, sometimes a dull thump), the learned sound ignores real shots: then
switch *Only count the learned trigger sound* off and rely on the shot rules.

Works best with the microphone close to the trigger (clip-on or contact
mic), where a cable knock is much quieter than the click. If the two sound
alike at the microphone, learning can only help so much; the shot key with
a foot switch is the reliable alternative.

## Protection against misclicks and false targets

- *Calibration shots*, *Reset calibration* and *Centre group* ask before
  they change anything.
- **Undo** (under the calibration offset) restores the aim point and zero
  from before the last calibration change: calibration shots, reset,
  centre group, *Correct zero* or a click into the camera preview.
- `Space` and the arrow keys only control the replay and shot selection;
  they never press a button that still has the focus from an earlier click.
- **Other dark spots**: the program remembers how big the target's black is
  in the camera image (the distance doesn't change) and ignores dark round
  spots of a clearly different size, e.g. in the background when you swing
  off the target to put the gun down. The side panel then says "other dark
  spot ignored". If the size really changes (other distance or zoom), the
  new size is taken over after about 2-3 s of steady detection. The size is
  stored in the profile.

## Checking the calibration

*Check calibration* (under *Aim point in the camera image*): aim at the
centre with your sights and release a few times (the number next to
*Calibration shots*). These shots are scored with the current calibration
but not added to the session, and nothing is changed. The result shows the
group centre: within a quarter ring (0.6 mm air rifle, 2 mm air pistol) the
calibration is OK; otherwise *Correct zero* moves the zero by the group
centre, or *Recalibrate* starts calibration shots. Use it after mounting the
camera again or when the shots seem to drift.

The program cannot see on its own whether the camera has moved on the
barrel: the target and the surroundings move in the image whenever you aim
elsewhere, so a shifted camera and a shifted aim look the same.

## Aim point in the camera image (calibration shots)

A camera on the barrel never looks exactly where the sights point, so with
the sights on the centre the target appears somewhere off the image centre,
e.g. in the lower third. The **aim point** (green cross in the camera
preview) is where the target centre appears when you are aimed correctly.

- **Calibration shots**: press *Calibration shots*, aim at the centre with
  your sights and release 3 (1-10) times. At each shot the program records
  where it sees the target centre at that moment; the mean becomes the
  aim point. These shots are not scored. The millimetre offset is reset,
  since the aim point now does the zeroing.
- **By hand**: click into the camera preview, enter X/Y in % with two
  decimals, or move it one camera pixel at a time with the arrow buttons.

The whole black must stay inside the image, so the aim point should not be
too close to an edge.

## Older laptops / graphics problems

The program draws with DirectX 12 / Vulkan. Older graphics chips whose
driver can no longer be updated (e.g. older Intel HD/UHD onboard graphics)
may fail there, so it falls back automatically:

1. DirectX 12 / Vulkan
2. OpenGL (works with almost every older driver)
3. Software (Windows' built-in WARP renderer, no graphics driver needed;
   slower but sufficient)

If a mode fails to start the next one is tried at once; if it closes the
program, the next start skips it. The mode that works is remembered. Under
*Graphics* in the side panel you can see the mode in use and choose one by
hand (takes effect at the next start), or start with
`wayofaiming.exe --graphics opengl` (or `software`).

## Build and run

On Windows with the Rust toolchain (MSVC):

```bash
cargo run --release -- --demo
```

`--demo` uses a synthetic camera and shots, no hardware needed (it can also
be picked from the camera list in the window).

```bash
cargo run --release -- --list-cameras --list-mics
```

```bash
cargo run --release -- --camera 0 --target rifle --threshold 0.25
```

Command-line options override the remembered settings for that run.

Cross-compiling the Windows exe from Linux (development only):

```bash
rustup target add x86_64-pc-windows-gnu
```

```bash
sudo apt install mingw-w64
```

```bash
cargo build --release --target x86_64-pc-windows-gnu -p wayofaiming
```

## Profiles (one calibration per gun)

The calibration is remembered between runs: aim point, zero (*Centre
group*), target, video latency and shot detection stay until you calibrate
again or press *Reset calibration*.

To switch between guns or shooting positions, save each calibration as a
**profile** (*Target & calibration* → *Save as new profile*, e.g. "LG club",
"LP home"). The profile in use is kept up to date with every change, shows
when it was last calibrated, and is remembered at the next start. Picking
another profile loads its calibration and starts a new session, so shots of
two guns are never mixed; saved sessions show their profile. *Rename* and
*Delete* manage the list (deleting keeps the current calibration). *none*
works as before, without a profile.

## Calibration

1. **Video latency**: audio arrives faster than video. Shots will look
   "late" in the trace if the latency is too low. Start at 50 ms and adjust
   the slider; a better USB camera usually needs less.
2. **Aim point**: use *Calibration shots* (see above) with the sights on
   the centre.
3. **Fine zero** (optional): shoot a group of 5 with a zeroed gun, then press
   *Centre group*. This shifts in millimetres on top of the aim point.

## Status / next steps

- Calibration from real hit positions
- Session statistics over time
- Camera mount rotation / mirroring options
- Manual exposure control for the camera
