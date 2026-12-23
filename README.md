Direct download latest

Windows 10/11  :  https://github.com/finnuen/finnCrop/releases/latest/download/finnCrop.exe

<div align="center">

<img src="src/app-icon.png" width="110" alt="finnCrop">

# finnCrop

**Crop a region of a video and cut it - exactly where you asked.**

![version](https://img.shields.io/badge/version-1.73-blue) ![licence](https://img.shields.io/badge/licence-Apache--2.0-blue) ![platform](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-lightgrey) ![download](https://img.shields.io/badge/download-107%20MB-lightgrey)

</div>

![finnCrop with a video loaded: the crop box over the picture, the trim handles on the timeline](docs/screenshot-crop.png)

## About

finnCrop is a video cropper that does not ask you to run a command line. Drop a
file on the window, drag the crop box, set the two ends of the trim, press Save.

A picture works the same way. Drop a PNG, JPEG, BMP, WebP, TIFF or a one-frame
GIF and it opens as half a second of video: crop it, set how long the clip
should run, and save it as MP4, MKV, MOV or GIF.

A sound file opens on its own as a trimmer: an MP3, WAV, FLAC, M4A, OGG or any
other sound file shows its waveform instead of a picture, and the timeline,
playback and trim work as they do on a video. Several sounds dropped together
are joined, in order, into one longer sound.

Music or any other sound can be laid under the video: add one or more files,
fade them in and out, crossfade between them, loop them, and mix them with the
original sound - or replace it.

Several files can be merged into one video. Drop them on the window together,
or open one and use *Add files…* to put more after it; the list under the top
row sets the order. The merge is a whole video as far as the window is
concerned: the crop box, the trim and the preview act on all of it, and the
result is saved under the first part's name. Nothing is joined on disk first —
the parts are read on the fly, so opening several big clips is as quick as
opening one.

What makes it worth having is what happens next. The cut starts and ends exactly
where the trim says, to the frame, whatever the file. The picture is re-encoded
with x264, or as HEVC on the graphics card when *Use GPU* is ticked, and the
audio is copied untouched wherever the container allows it, so only what has to
change does.

It is also one file. FFmpeg and ffprobe travel inside the exe and are unpacked
once to `%LOCALAPPDATA%\finnCrop\ffmpeg\1.73\`, so there is no installer, no
admin rights, and no DLL sitting beside it.

## Download

[finnCrop.exe](https://github.com/finnuen/finnCrop/releases/latest) — 107 MB, 64-bit Windows 10 or 11.

Nothing to install: put it wherever you keep programs and run it. The first
start takes a few seconds longer than the ones after it, because about 103 MB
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
<img src="docs/screenshot-empty.png" width="640" alt="finnCrop before a file is opened">
</div>

1. **Drop a video, a picture or an audio file on the window**, or click *Add
   files…* - the picker is one list of everything finnCrop opens, and with
   nothing open it is the only file button. Once something is open, *Open
   file…* replaces it and *Add files…* adds to it, and from two files on they
   are merged into one video (or one sound); audio picked there goes under an
   open video, or into an open sound's own list. The list under the top row
   sets the order with *Up*, *Down* and *Remove*, and a slide's end is edited
   there. Dropping several files at once does the same. **Clear** closes
   everything and goes back to the empty window; it is dimmed while nothing is
   open. Anything open asks before *Open file…*, *Clear* or a drop throws it
   away.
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
   a click on the picture; moving the playhead while it plays seeks instead of
   stopping, and it carries on from wherever the playhead is let go. A picture is
   one frame, so *Play* is dimmed for it.
5. **Save…** — the original file is never overwritten. The dialog suggests the
   file's name plus what was done to it (`clip_cut.mp4`, `picture_clip.mp4`,
   `clip_merged.mp4`), numbered from the second save on: `clip_cut_2.mp4`,
   `clip_cut_3.mp4`, and so on.

The rows under the timeline, left to right: **Play**; **Set start** with the
trim's first frame, the playhead's **Position**, the trim's last frame with
**Set end**, then **Reset trim** and **Disable video smoothing**. Below them,
**Aspect** with its five presets, **Reset crop**, and the crop box's size and
corner in source pixels (and the saved size, when it is lowered); then
**Format**, the quality step and **Keep metadata**. The **Audio** row under that
is where every sound level lives: the bed's **Add audio…** and **Master
volume**, the fade in and out (each with its switch), the crossfade switch and
its seconds, *Loop audio and follow video length*, *Loop video and follow audio
length*, *picture follows audio*, and the list - line 0 is the file's own
sound, with its percentage and **Mute**, and the added files follow, each with
its own percentage and **Remove**.

## Modes

*Format*, in the last row of the controls, is where the output is chosen:
*Same as source* keeps the file's own container, or pick MP4, MKV or MOV, *GIF*
for a silent looping clip, *Extract audio* for the soundtrack in the container
its codec belongs to, or *MP3* for it re-encoded. A picture has no sound and no
container of its own, so the two audio formats are left out of its list and
*Same as source* is dimmed: opening a picture chooses MP4. A merged video has no
single source container either, so *Same as source* is dimmed for it too and it
opens as MP4. A sound file has no picture, so only *Same as source*, *Extract
audio* and *MP3* are offered for it.


The mode is picked for you and shown under the controls:

| Mode | When | What it does |
| --- | --- | --- |
| **Cut** | always | picture re-encoded with x264 (or HEVC on the GPU), audio copied unless the file's sound is muted or the container cannot play it (Opus or Vorbis into MP4/MOV is converted to AAC), quality selectable |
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
  is odd is written one pixel narrower, since the encoders need even numbers. An animated
  GIF opens as a video, as it should. A picture that ffmpeg cannot decode a frame
  from is refused when it is picked, by name, rather than added and left to break
  the timing later.
- **Several files merge into one video, on the fly.** Drop several files
  together, or use *Add files…* to put more after the open one; the list under
  the top row is the merge order, with *Up*, *Down* and *Remove*, and every
  entry shows when it ends (`End at 00:00:02.000`): a slide's end is editable
  (the wheel moves it a second a notch), and moving it moves the switch point -
  the slide after it gives or takes the difference, so the end of the list
  stays where it is. The last slide's end is the clip's end; a video's is its
  own length. A slide that starts past the end of the clip is drawn in red: it
  would not be shown.
  Nothing is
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
  on) and never overwrites one of the originals. Adding files to the list, or
  removing or reordering one, keeps the music already under it; opening a new
  file starts without one. Two or more
  sounds opened together can be crossfaded instead of butted together: each
  crossfade shortens the joined sound by its length, and the timeline follows it.
- **Saved names count up.** From the second save on the suggestion carries the
  number of saves finished so far: `clip_cut_2.mp4`, `clip_cut_3.mp4`, and so
  on, whatever was done to the file. The count is finnCrop's own, kept as
  `exports=` in `%LOCALAPPDATA%\finnCrop\settings.txt`, so it carries on after
  a restart and does not depend on the folder the dialog opens in. It moves
  only when a save actually finishes: a cancelled dialog or a failed export
  leaves the next suggestion where it was. A name typed by hand is kept as
  typed, and the shell still asks before replacing an existing file.
- **Undo and redo.** <kbd>Ctrl</kbd>+<kbd>Z</kbd> goes back and
  <kbd>Ctrl</kbd>+<kbd>Y</kbd> or <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Z</kbd>
  forward, through the changes of this run: opening, merging or dropping files,
  trims, crops, formats, added audio, fades, volume and the rest. A change
  becomes one step when it settles - a drag when it is let go - and the
  playhead's own movement during playback is not a step. The history is not
  kept between runs.
- **The controls are remembered.** The file's own volume, *Keep metadata*,
  *Disable video smoothing* and the music row's fades (with their on/off boxes),
  crossfade, both loops, volume and *picture follows audio* come back as they were
  left, in `settings.txt` beside the update switch. *Format* and the quality step
  are not kept: they follow the file that is opened.
- **A sound opens as a trimmer.** An MP3, WAV, FLAC, M4A, OGG, Opus or any other
  audio file fills the window with its waveform: the trim handles, *Set start* /
  *Set end*, playback with sound, <kbd>Space</kbd> and the arrow keys all work
  as they do on a video, and the *Audio* row can lay more sound under it. Its
  *fade in* and *fade out* fade the whole sound, unless added audio is present,
  which they fade instead; each has an on/off box beside it. With several sounds
  open, *crossfade* blends them at the joins. Only the audio formats are offered. Several sounds
  opened together are joined in order into one longer sound.
- **A music bed under the video.** *Add audio…* puts one or more sound files
  under the picture. They play in order, crossfaded if asked; the bed is cut to
  the clip's length, or repeated when *Loop audio and follow video length* is on
  and it is shorter. *Loop video and follow audio length* does the opposite: when
  the music is longer than the video, the video repeats and the clip becomes the
  music's length (only one of the two loops is on at a time, and the trim still
  picks the range). Fade in and
  fade out are in seconds and apply to the added audio; with none added, they
  fade a sound file's whole sound (a video's own sound is never faded). The
  volume beside them is the bed's master level, and each added file has its own
  percentage in the list, for a loud track beside a quiet one. The original
  sound and the bed are mixed together, and with the file's sound muted the
  bed is the only sound. A mix cannot be copied, so the sound is always written
  again (AAC for MP4, MKV and MOV), while the picture is still copied when
  nothing else changes. The bed also goes into *Extract audio* and *MP3*; a GIF
  ignores it, having no sound to put it in. For pictures - one or a list -
  *picture follows audio* makes the clip as long as the added audio instead of
  as long as the slides say.
- **Lowering the resolution.** *Downscale*, in the aspect row, lowers the saved
  picture: it is the output height in pixels, dragged like the volume box or
  moved with the wheel, never larger than the crop, with the width following the
  ratio and both sides even. *Reset* puts it back to the crop's own size. The
  size beside it (`cropped: 1280 x 720 at (0, 0)`) is what will be written. It applies to the file, not the preview; at the crop's
  own height nothing is downscaled.
- **The preview settings are preview only.** Zooming, panning, the whole-pixel
  drawing and the snapped crop edges change nothing in the file: the box decides
  what is written, and the picture is encoded from the source at full resolution.
- **Playback has sound.** The soundtrack is decoded separately from the picture
  and handed to the default output device; a machine whose sound will not open
  still plays the picture.
- **Every sound level is in the Audio row.** Line 0 of the list is the file's
  own sound with its percentage (0-200 %: silence to twice the source's level,
  under the row's master level, which scales everything)
  and **Mute**, which silences it in the preview as well as leaving it out of the
  save, and each added file has its own percentage under the bed's master
  volume. The file's percentage is always written to the saved file -
  turning the sound up or down means re-encoding it, since a copied stream
  cannot be filtered, so the audio is written again as AAC while the picture is
  left exactly as it would have been; at 100 % nothing is re-encoded. The boxes
  drag from the mouse's own travel (so they keep going at the edge of the
  screen), take 5 % a wheel notch, and can be typed into; <kbd>↑</kbd> and
  <kbd>↓</kbd> move the file's level in 5 % steps.
- **It says when there is a newer release.** Once per start, and only if the
  switch in *About* is on, finnCrop asks `api.github.com` for the newest release
  and puts `v1.73 is available` beside the *About* button if there is one; the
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
  volume other than 100% — or with a merged video or a music bed, whose sound is
  joined in the filter graph — the track is encoded into that same container
  instead of copied.
- **Use GPU.** Inside the *Format* list, it encodes the picture as HEVC on the
  graphics card instead of the CPU, and lets the card decode the video as well
  (the frames come back for the crop and join filters). The first encoder that
  answers is used - NVIDIA, Intel, AMD, then the generic Windows one. Each
  entry says which side writes it: `CPU - …` as usual, and `GPU - …` in green -
  only MP4, MKV and MOV can hold the HEVC the card writes - while the box is
  ticked; the CPU entries stay selectable. The quality
  steps are not comparable with the CPU's: the same number looks different per
  encoder, and the file is usually a little larger for the same look. Where no
  hardware encoder answers, the box is dimmed and the CPU is used.
- **GIF quality moves three things at once** — frame rate (15 / 12 / 10 fps),
  long side (800 / 640 / 480 px) and palette (256 / 192 / 128 colours). The
  picture is only ever made smaller, never bigger. A GIF is encoded in two
  passes, one to build the palette from the whole clip and one to encode it, so
  it takes about twice as long as a crop.
- **Codecs.** If the source codecs cannot be copied into the chosen container —
  some AVI or WMV audio into MP4, for instance — the app says so. Choose MKV, or
  *Same as source*.
- **Mute** (line 0 of the Audio row) writes the file without the original track at all,
  not a silent one - and with no track whatsoever unless a music bed was added,
  which then becomes the only sound. With nothing else changed the picture is
  remuxed rather than re-encoded.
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
The result is `dist\finnCrop_v1.73.exe`, about 107 MB with FFmpeg inside.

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
