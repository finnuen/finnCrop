Direct download latest

Windows 10/11  :  https://github.com/finnuen/finnCrop/releases/latest/download/finnCrop.exe

<div align="center">

<img src="src/app-icon.png" width="110" alt="finnCrop">

# finnCrop

**Crop a region of a video and cut it - exactly where you asked.**

![version](https://img.shields.io/badge/version-1.22-blue) ![licence](https://img.shields.io/badge/licence-Apache--2.0-blue) ![platform](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-lightgrey) ![download](https://img.shields.io/badge/download-204%20MB-lightgrey)

</div>

![finnCrop with a video loaded: the crop box over the picture, the trim handles on the timeline](docs/screenshot-crop.png)

## About

finnCrop is a video cropper that does not ask you to run a command line. Drop a
file on the window, drag the crop box, set the two ends of the trim, press Save.

A picture works the same way. Drop a PNG, JPEG, BMP, WebP, TIFF or a one-frame
GIF and it opens as half a second of video: crop it, set how long the clip
should run, and save it as MP4, MKV, MOV or GIF.

Several files can be merged into one video. Drop them on the window together,
or open one and use *Add files…* to put more after it; the list under the top
row sets the order. The merge is a whole video as far as the window is
concerned: the crop box, the trim and the preview act on all of it, and the
result is saved under the first part's name. Nothing is joined on disk first —
the parts are read on the fly, so opening several big clips is as quick as
opening one.

What makes it worth having is what happens next. The cut starts and ends exactly
where the trim says, to the frame, whatever the file. The picture is re-encoded
with x264 and the audio is copied untouched wherever the container allows it,
so only what has to change does.

It is also one file. FFmpeg and ffprobe travel inside the exe and are unpacked
once to `%LOCALAPPDATA%\finnCrop\ffmpeg\1.22\`, so there is no installer, no
admin rights, and no DLL sitting beside it.

## Download

[finnCrop.exe](https://github.com/finnuen/finnCrop/releases/latest) — 204 MB, 64-bit Windows 10 or 11.

Nothing to install: put it wherever you keep programs and run it. The first
start takes a few seconds longer than the ones after it, because about 200 MB
has to be unpacked and virus-checked. Deleting that `%LOCALAPPDATA%` folder is
harmless — it is written again on the next start. Each version unpacks into its
own `ffmpeg\<version>` folder, and on startup finnCrop removes every other
version's folder there — older or newer — so only the version that ran last
keeps a copy; running an older build clears a newer one just the same.

Updating is replacing the file: download the new `finnCrop.exe` and drop it over
the old one, and the shortcut, the icon and the *Open with* entry keep working
because the name does not change. finnCrop tells you when there is something new
— see the update note under *Notes* — but it never downloads or installs
anything itself.

## How to use

<div align="center">
<img src="docs/screenshot-empty.png" width="640" alt="finnCrop before a video is opened">
</div>

1. **Drop a video or a picture on the window**, or click *Open video or
   picture…*. **Add files…** puts more files after what is open, and from two
   files on they are merged into one video; the list that appears under the top
   row sets the order with *Up*, *Down* and *Remove*. Dropping several files at
   once merges them in the order dropped. **Clear** closes everything and goes
   back to the empty window; it is dimmed while nothing is open.
2. **Crop** — drag the box or its handles. Aspect presets: 1:1, 16:9, 9:16, 4:3, 3:4.
   Scroll over the picture to zoom in and out, and right-drag to pan a zoomed
   one. *Disable video smoothing* is on to start with: the preview is drawn as
   whole pixels, like the picture actually is, and the crop edges land on whole
   pixels too. Neither is saved: the file is what the box says, smoothed or not.
3. **Trim** — drag the two handles on the timeline, or use *Set start* / *Set end*.
   Click or drag the bar to move the preview frame; <kbd>←</kbd> and <kbd>→</kbd>
   step one frame at a time. A picture has one handle, not two: only its end
   means anything, and that is how long the clip will run.
4. **Play** (or <kbd>Space</kbd>) plays from the playhead to the end of the trim,
   with sound. With a crop set it plays the crop and nothing else, so what is on
   screen is what will be in the file. It pauses with *Pause*, <kbd>Space</kbd>, or
   a click on the picture, and moving the playhead stops it. *Sound*, beside the
   button, silences the preview without touching what is saved, and it is
   remembered for the next run. The box right of it sets how loud the preview
   plays, from silence to twice the source's own level: drag it, scroll over it
   for 5% a notch, or click and type a number. A drag follows the mouse itself
   rather than the pointer, so it keeps going when the pointer is pinned against
   the edge of the screen. <kbd>↑</kbd> and <kbd>↓</kbd> move that volume in 5%
   steps, and holding one keeps stepping as the keyboard repeats. A picture is one
   frame, so *Play* is dimmed for it.
5. **Save…** — the original file is never overwritten. The dialog suggests the
   file's name plus what was done to it (`clip_cut.mp4`, `picture_clip.mp4`,
   `clip_merged.mp4`), numbered from the second save on: `clip_cut_2.mp4`,
   `clip_cut_3.mp4`, and so on.

The rows under the timeline, left to right: **Play** and **Sound** with the
volume box; **Set start** with the trim's first frame, the playhead's
**Position**, the trim's last frame with **Set end**, then **Reset trim** and
**Disable video smoothing**. Below them, **Aspect** with its five presets,
**Reset crop**, and the crop box's size and corner in source pixels; then
**Format**, the quality step, **Keep metadata**, **Keep audio**, and **Apply
current volume level to output**.

## Modes

*Format*, in the last row of the controls, is where the output is chosen:
*Same as source* keeps the file's own container, or pick MP4, MKV or MOV, *GIF*
for a silent looping clip, *Extract audio* for the soundtrack in the container
its codec belongs to, or *MP3* for it re-encoded. A picture has no sound and no
container of its own, so the two audio formats are left out of its list and
*Same as source* is dimmed: opening a picture chooses MP4. A merged video has no
single source container either, so *Same as source* is dimmed for it too and it
opens as MP4.

<div align="center">
<img src="docs/screenshot-format.png" width="240" alt="The Format menu: Same as source, MP4, MKV, MOV, GIF, Extract audio, MP3">
</div>

The mode is picked for you and shown under the controls:

| Mode | When | What it does |
| --- | --- | --- |
| **Cut** | always | picture re-encoded with x264, audio copied unless *Keep audio* is off or the container cannot play it (Opus or Vorbis into MP4/MOV is converted to AAC), quality selectable |
| **Crop** | the box is smaller than the frame | the same, plus the picture is cropped |
| **Clip** | the file is a picture | half a second of it, re-encoded at 30 fps with no sound; the end of the trim sets the length |
| **GIF** | format *GIF* | re-encoded to a palette, loops forever, no sound, no metadata |
| **Audio** | format *Extract audio* or *MP3* | the sound alone, trimmed but never cropped; no picture is written |

## Notes

- **A cut is exact.** It begins and ends on the frames the trim points at,
  whatever the file. That costs a re-encode of the picture: a lossless copy
  cannot start anywhere except on a keyframe, and keyframes can be seconds
  apart, which would make the clip longer than the range you selected.
- **A picture becomes a short clip.** A PNG, JPEG, BMP, WebP, TIFF or a GIF with
  one frame opens as half a second of video at 30 fps, with MP4 already chosen in
  *Format*. The crop box, the zoom and the format row work as they do on a video,
  *Play* is dimmed, and the single trim handle sets how long the clip runs — half
  a second unless you shorten it. It is always re-encoded, because there is no
  picture stream to copy, and it never has sound. A picture whose width or height
  is odd is written one pixel narrower, since x264 needs even numbers. An animated
  GIF opens as a video, as it should.
- **Several files merge into one video, on the fly.** Drop several files
  together, or use *Add files…* to put more after the open one; the list under
  the top row is the merge order, with *Up*, *Down* and *Remove*. Nothing is
  merged into a file first: opening only reads each file's header, the preview
  grabs a frame from whichever part the playhead is in, and *Play* decodes the
  trimmed slice of each part and joins them in the same pass, so a merge of
  long clips starts as quickly as a single file. The first part sets the
  picture size and frame rate; any other shape is fitted inside that frame with
  black bars, and a part with no sound contributes silence if another part has
  sound. *Save* then reads only the trimmed slice of each part and joins,
  crops and encodes it in one ffmpeg pass; the sound comes out of that same
  graph, so for a merge it is always encoded as AAC. Every format works on the
  whole thing: crop, trim across the join, GIF and extracting the sound. Saving
  suggests the first part's name with `_merged` (or `_cut`, `_cropped` and so
  on) and never overwrites one of the originals.
- **Saved names count up.** From the second save on the suggestion carries the
  number of saves finished so far: `clip_cut_2.mp4`, `clip_cut_3.mp4`, and so
  on, whatever was done to the file. The count is finnCrop's own, kept as
  `exports=` in `%LOCALAPPDATA%\finnCrop\settings.txt`, so it carries on after
  a restart and does not depend on the folder the dialog opens in. It moves
  only when a save actually finishes: a cancelled dialog or a failed export
  leaves the next suggestion where it was. A name typed by hand is kept as
  typed, and the shell still asks before replacing an existing file.
- **The preview settings are preview only.** Zooming, panning, the whole-pixel
  drawing and the snapped crop edges change nothing in the file: the box decides
  what is written, and the picture is encoded from the source at full resolution.
- **Playback has sound.** The soundtrack is decoded separately from the picture
  and handed to the default output device; a machine whose sound will not open
  still plays the picture, and a video with no audio track dims *Sound*. The
  switch silences the preview only — nothing about playback is saved — and its
  position is remembered in `%LOCALAPPDATA%\finnCrop\settings.txt` for the next
  run.
- **The volume box is the sound's loudness.** Beside *Sound*, it runs from
  silence to twice the source's own level (0–200%). Drag it for slow, whole-odd
  steps — the drag follows the mouse rather than the pointer, so it does not
  stall when the pointer reaches the edge of the screen — scroll over it for 5%
  a notch, or click it and type the number outright. *Apply current volume level
  to output* in the format row uses the same number for the saved file instead
  of only for the preview. Turning the sound up or down means re-encoding it — a
  copied stream cannot be filtered — so the audio is written again as AAC while
  the picture is left exactly as it would have been; at 100% nothing is
  re-encoded.
- **It says when there is a newer release.** Once per start, and only if the
  switch in *About* is on, finnCrop asks `api.github.com` for the newest release
  and puts `v1.22 is available` beside the *About* button if there is one; the
  line is a link to the release page. Nothing is downloaded — the new exe is
  dropped over the old one — and nothing about you, your machine or the file
  that is open is sent: one GET, with the repository's name in the path. A
  machine with no network simply hears nothing. The switch is remembered as
  `update=off` in `%LOCALAPPDATA%\finnCrop\settings.txt`, and off means the
  program does not go on the network at all.
- **Extracting the sound.** *Extract audio* copies the track untouched into the
  container its codec belongs to: `.m4a` for AAC and ALAC, `.mp3`, `.opus`,
  `.ogg` for Vorbis, `.flac`, `.wav` for PCM, and `.mka` for anything with no
  container of its own. *MP3* re-encodes it instead, at 320, 192 or 128 kbps
  following the quality step. The crop box is ignored and the trim still
  applies. A video with no audio track says so and refuses to save. With a
  volume other than 100% — or with a merged video, whose sound is joined in the
  filter graph — the track is encoded into that same container instead of
  copied.
- **GIF quality moves three things at once** — frame rate (15 / 12 / 10 fps),
  long side (800 / 640 / 480 px) and palette (256 / 192 / 128 colours). The
  picture is only ever made smaller, never bigger. A GIF is encoded in two
  passes, one to build the palette from the whole clip and one to encode it, so
  it takes about twice as long as a crop.
- **Codecs.** If the source codecs cannot be copied into the chosen container —
  some AVI or WMV audio into MP4, for instance — the app says so. Choose MKV, or
  *Same as source*.
- **Keep audio off** writes the file without an audio track at all, not a silent one.
  With nothing else changed the picture is remuxed rather than re-encoded.
- **Keep metadata OFF** removes tags (title, creation date, GPS, encoder name)
  and chapters. With nothing else changed it just remuxes, so it stays lossless.
  When the picture is re-encoded the x264 settings string is removed with it.
- **Opus and Vorbis in MP4.** The container allows them; most Windows players do
  not, and open the file to a still frame. When the output is MP4 or MOV the
  audio is converted to AAC instead, and the controls say so. MKV carries them
  as they are.
- **Subtitles and extra video streams are not copied** — first video plus all
  audio only.

## Licence

[Apache License 2.0](LICENSE) — Copyright 2026 finnuen. The licence text is built
into the program as well, under *About*.

FFmpeg is **not** covered by that licence. It is packed in under the GNU GPL v3
and runs as a separate process, which is what keeps the program itself Apache 2.0.
The build pins FFmpeg 9.0.2 and checks its SHA256, the licence text travels with
the exe, and the exact corresponding source is named in
[THIRD-PARTY.md](THIRD-PARTY.md) — which also covers the fonts the UI toolkit
embeds.

## Build from source

Rust with the `x86_64-pc-windows-gnu` toolchain:

```powershell
.\build.ps1                 # release build, bumped only when the sources changed
.\build.ps1 -Debug          # debug build, fast, ffmpeg read from vendor\
.\build.ps1 -KeepVersion    # rebuild the same version
.\build.ps1 -Version 2.0    # set the version outright
```

`Cargo.toml` holds the version and nothing else does; the script writes it into
the build's name, the exe's version block, the title bar and the About window.
The result is `dist\finnCrop_v1.22.exe`, about 205 MB with FFmpeg inside.

The number moves in `tools\bump-version.ps1`, and only when a file that ends up
inside the exe has changed since the last successful build: a README edit, a
touch without an edit, a rebuilt tree or a checkout consumes nothing. The
fingerprint of that last build is `.version-stamp` at the project root, which is
ignored by git.

The first build downloads FFmpeg once (about 110 MB), from the one pinned 9.0.2
package, and packs it into the executable. The download is checked against a
fixed SHA256 before it is unpacked, so a rebuild of the same version really does
carry the same binaries. The script looks for cargo in `%USERPROFILE%\.cargo\bin`
itself, so a rustup install that left that folder off PATH is still fine.

Tests use the `vendor\` copies:

```powershell
cargo test
```

## The icon

The artwork is drawing code, not a bitmap: [`tools/IconDraw.ps1`](tools/IconDraw.ps1)
holds the geometry and [`tools/make-icon.ps1`](tools/make-icon.ps1) renders
`src/app-icon.png`, `src/app.ico` and the window icon from it. The large sizes
are a crop frame around a play triangle; 32 px and below are one big triangle,
because the frame's stroke is thinner than a pixel there.

```powershell
powershell -ExecutionPolicy Bypass -File tools\make-icon.ps1
```
