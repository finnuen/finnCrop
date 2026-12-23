# finnCrop

A Windows video cropper and cutter in Rust (egui), one standalone exe with
FFmpeg and ffprobe packed inside. It opens a video, a picture or a sound file,
crops and trims it, mixes in music, and writes the result - re-encoding exactly
the range that was asked for. This file is for whoever changes it next; the
README is for whoever decides to download it.

## Build and run

```powershell
.\build.ps1                 # release build; bumps the version only when src/ or Cargo.toml changed
.\build.ps1 -Debug          # debug build, reads vendor\ ffmpeg instead of embedding it
.\build.ps1 -KeepVersion    # rebuild the same version
.\build.ps1 -Version 2.0    # set the version outright
cargo test                  # the test suite (needs vendor\ffmpeg.exe and ffprobe.exe)
```

The output lands in `dist\finnCrop_v<version>.exe` and the script prints the
path. Toolchain: Rust with the `x86_64-pc-windows-gnu` target; `.cargo\config.toml`
pins the mingw linker and caps test threads (every test spawns ffmpeg).

The version lives in `Cargo.toml` and nowhere else. `tools\bump-version.ps1`
moves it, `build.ps1` calls it, and `build.rs` trims `1.72.0` to `1.72` for the
title bar and About.

## Where things live

| Path | What it is |
|---|---|
| `src\app.rs` | The window: state, panels, playback, planning, merging list, undo |
| `src\ffmpeg.rs` | Every ffmpeg/ffprobe command, probing, merging, the GPU encoder |
| `src\audio.rs` | The preview's sound mixer (two decoded streams, waveOut) |
| `src\music.rs` | The music bed's timing maths (instances, fades, one pass) |
| `src\timeline.rs` | The timeline widget |
| `src\crop.rs` | The crop box geometry |
| `src\settings.rs` | `%LOCALAPPDATA%\finnCrop\settings.txt`, key=value |
| `src\bundled.rs` | Unpacks the packed FFmpeg once per version, prunes old ones |
| `src\update.rs` | The GitHub release check (WinHTTP) |
| `src\waveform.rs` | Peaks for a sound file's waveform |
| `build.ps1`, `tools\bump-version.ps1` | The build and the version tool |
| `vendor\` | FFmpeg binaries - downloaded, git ignored |

## What must keep working

- The export is exact: it starts and ends on the frames the trim points at.
- The picture is only re-encoded when it has to be; a pure tag rewrite is a
  stream copy.
- Every file that opens is probed first, and a file with no picture is a sound,
  never a crash.
- The preview and the export agree about sound levels and cuts.

## Do not edit

- `dist\`, `target\`, `vendor\`, `.version-stamp` - generated or downloaded.
- `RELEASENOTE.md` - the draft of the next release, local only and git ignored;
  it is cleared after each release and never committed.
- `Cargo.lock`'s version field by hand - `build.ps1` writes it with the rest.

## Recipes

- **A setting:** the field in `settings.rs` (`Settings`, `text`, `parse`), the
  App field plus its default, `apply_settings`/`current_settings`, the widget,
  and `Snapshot` in `app.rs` if it is part of the work rather than a preference.
- **A merge-list control:** draw it in `ui_top`'s list, collect the action, apply
  it after the loop, then `retime` if the length can change.
- **A format:** `OutFormat` (variant, `label`, `is_audio`), the list in
  `ui_bottom`, the extension in `plan`, and the suffix in `export_suffix`.

## Known caveats

- **The 107 MB build is not reproducible from a clone.** The bundled ffprobe is a
  trimmed build kept only in `vendor\` (git ignored): a fresh clone downloads the
  stock 100 MB one and builds ~204 MB. The full FFmpeg download is pinned by SHA
  in `build.ps1`.
- **The preview's sync is approximate.** Picture and sound start together, but
  the initial alignment depends on two decoders starting; seeking inside a music
  crossfade is approximate.
- **Animated WebP opens as its first frame.** Even full FFmpeg reports it via the
  still-WebP demuxer; playing it would need a forced `webp_anim` demuxer the
  shipped ffprobe does not carry.
- **Hardware encoding is HEVC only**, into MP4/MKV/MOV, with per-vendor quality
  numbers that are not comparable with x264's. Hardware decode is on the same
  switch and was *slower* than software decode when measured on an RTX 3050.
- **Loop video and follow audio length** repeats the whole file list (a hard cut
  at the loop point, at most 500 parts), is exclusive with the audio loop, and
  keeps the previous length for turning it off or undoing it.
- **Per-file audio levels** are inside the decoded bed: dragging one scales the
  whole bed live (exact while a single file plays) and restarts the sound on
  release. The master volume is live.
- **Undo is per run**, one step per settled change; two changes in the same
  frame collapse into one step.
- **A merge always re-encodes on save**, and its sound is always AAC.
- **Settings are one shared file**: two running copies overwrite each other's.
