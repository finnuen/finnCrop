//! FFmpeg and ffprobe, packed inside finnCrop.exe.
//!
//! Windows cannot run a program out of a resource, so the two binaries are
//! written to `%LOCALAPPDATA%\finnCrop\ffmpeg\<version>\` the first time they
//! are needed and used from there afterwards. That is the whole of "installing":
//! nothing is registered, and deleting that folder only makes finnCrop write it
//! again on the next start.
//!
//! Each version gets its own folder so an update never has to overwrite a file
//! a running ffmpeg may still hold open, but only one version's folder is kept:
//! once the running version is unpacked, every other version's folder beside
//! it is removed. Running an older build removes the newer folder just the
//! same - whichever version ran last is the one that stays.
//!
//! A debug build does not carry the two 100 MB blobs - they would be relinked
//! on every change - and reads the copies in `vendor\` instead. That is also
//! what the tests use.

use crate::ffmpeg::{Bins, Res};
use std::path::{Path, PathBuf};

#[cfg(windows)]
const FFMPEG_NAME: &str = "ffmpeg.exe";
#[cfg(windows)]
const FFPROBE_NAME: &str = "ffprobe.exe";
#[cfg(not(windows))]
const FFMPEG_NAME: &str = "ffmpeg";
#[cfg(not(windows))]
const FFPROBE_NAME: &str = "ffprobe";

#[cfg(not(debug_assertions))]
const FFMPEG: &[u8] = include_bytes!("../vendor/ffmpeg.exe");
#[cfg(not(debug_assertions))]
const FFPROBE: &[u8] = include_bytes!("../vendor/ffprobe.exe");
/// The GPL text, unpacked beside the two programs: FFmpeg is not Apache-licensed
/// and the licence has to travel with the binary.
///
/// It is read from `third-party/`, which is in the repository, and not from
/// `vendor/`, which is a download folder the build fills and git ignores.  A
/// clone has to be able to compile this line without fetching anything first.
#[cfg(not(debug_assertions))]
const FFMPEG_LICENSE: &[u8] = include_bytes!("../third-party/GPL-3.0.txt");

/// The two programs this executable carries.
pub fn bins() -> Res<Bins> {
    #[cfg(debug_assertions)]
    {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor");
        let ffmpeg = dir.join(FFMPEG_NAME);
        let ffprobe = dir.join(FFPROBE_NAME);
        if ffmpeg.is_file() && ffprobe.is_file() {
            Ok(Bins { ffmpeg, ffprobe })
        } else {
            Err(format!(
                "The development copies in {} are missing; run build.ps1 once to fetch them.",
                dir.display()
            ))
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let root = unpack_root();
        let bins = unpack_into(&root)?;
        // Our own copy is in place, so every other version's folder beside it
        // can go. Best effort: see `prune_other_versions`.
        if let Some(ffmpeg_dir) = root.parent() {
            prune_other_versions(ffmpeg_dir, env!("FINN_CROP_VERSION"));
        }
        Ok(bins)
    }
}

/// One folder per version, so an update never has to overwrite a file that a
/// running ffmpeg may still hold open; [`prune_other_versions`] clears out the
/// others once this one is ready.
#[cfg(not(debug_assertions))]
fn unpack_root() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    base.join("finnCrop").join("ffmpeg").join(env!("FINN_CROP_VERSION"))
}

/// Writes both binaries into `dir` unless they are already there, and returns
/// their paths.
#[cfg(not(debug_assertions))]
pub fn unpack_into(dir: &Path) -> Res<Bins> {
    std::fs::create_dir_all(dir).map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    let ffmpeg = write_once(&dir.join(FFMPEG_NAME), FFMPEG)?;
    let ffprobe = write_once(&dir.join(FFPROBE_NAME), FFPROBE)?;
    write_once(&dir.join("FFmpeg-LICENSE.txt"), FFMPEG_LICENSE)?;
    Ok(Bins { ffmpeg, ffprobe })
}

/// Writes `data` to `dest` unless a file of exactly that size is already there.
#[cfg(not(debug_assertions))]
fn write_once(dest: &Path, data: &[u8]) -> Res<PathBuf> {
    if has_size(dest, data.len()) {
        return Ok(dest.to_path_buf());
    }

    let tmp = dest.with_extension("tmp");
    std::fs::write(&tmp, data).map_err(|e| format!("Could not write {}: {e}", tmp.display()))?;
    match std::fs::rename(&tmp, dest) {
        Ok(()) => Ok(dest.to_path_buf()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            // Either another copy of finnCrop wrote the file a moment ago, or a
            // running ffmpeg is holding it open. A file of the right size is
            // what we came for, whether we wrote it or not.
            if has_size(dest, data.len()) {
                Ok(dest.to_path_buf())
            } else {
                Err(format!("Could not place {}: {e}", dest.display()))
            }
        }
    }
}

#[cfg(not(debug_assertions))]
fn has_size(path: &Path, len: usize) -> bool {
    std::fs::metadata(path).map(|m| m.len() == len as u64).unwrap_or(false)
}

/// Removes every other version's folder from `root` (the `...\finnCrop\ffmpeg`
/// folder), keeping the one named `keep` - the running version.
///
/// Only directories whose names look like a version number (`1.19`, `1.20.1`)
/// are touched, so anything else someone put in the folder stays. Each removal
/// is best effort and a failure is ignored: another running finnCrop may still
/// have its ffmpeg open in the folder being removed, and that must never stop
/// this one from starting. A folder that could not be removed goes on a later
/// run.
#[cfg_attr(debug_assertions, allow(dead_code))]
fn prune_other_versions(root: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == keep || !looks_like_version(name) {
            continue;
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// True for a folder name that can only be a version: digits and dots, at
/// least one digit. An empty name or one with anything else in it is somebody
/// else's and is left alone.
#[cfg_attr(debug_assertions, allow(dead_code))]
fn looks_like_version(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_digit() || c == '.')
        && name.chars().any(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_version_shaped_names_are_considered_versions() {
        for good in ["1.14", "1.20", "1.20.1", "12", "2.0"] {
            assert!(looks_like_version(good), "{good} is a version");
        }
        for bad in ["", "v1.20", "1.20 beta", "notes", "1.20-ready", "ffmpeg"] {
            assert!(!looks_like_version(bad), "{bad} is not a version");
        }
    }

    #[test]
    fn every_other_version_folder_is_removed_and_the_rest_survives() {
        let root = std::env::temp_dir().join("vc_bundled_tests").join(format!("prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for name in ["1.14", "1.19", "1.20", "1.20.1", "notes"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("ffmpeg.exe"), b"x").unwrap();
        }
        std::fs::write(root.join("notes.txt"), b"a file, not a folder").unwrap();

        prune_other_versions(&root, "1.20");

        assert!(root.join("1.20").join("ffmpeg.exe").is_file(), "the running version stays");
        assert!(!root.join("1.14").exists(), "an older version goes");
        assert!(!root.join("1.19").exists(), "an older version goes");
        assert!(!root.join("1.20.1").exists(), "a newer version goes too");
        assert!(root.join("notes").join("ffmpeg.exe").is_file(), "a folder that is not a version is left alone");
        assert!(root.join("notes.txt").is_file(), "a file beside the folders is left alone");

        // Running an older version removes the newer folder, keeping its own.
        std::fs::create_dir_all(root.join("1.21")).unwrap();
        std::fs::create_dir_all(root.join("1.19")).unwrap();
        prune_other_versions(&root, "1.19");
        assert!(root.join("1.19").is_dir(), "the running version stays");
        assert!(!root.join("1.20").exists(), "the newer version's folder goes");
        assert!(!root.join("1.21").exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
