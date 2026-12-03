//! Convert PC playlists (.m3u / .m3u8) into device playlists.
//!
//! On the device every playlist is written as UTF-8 `<name>.m3u8` at the root of the sync
//! folder, with entries relative to that folder (`Artist/Album/01 Song.mp3`). Entries
//! that don't point at a file inside the music folder are dropped and reported.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

pub fn is_playlist(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".m3u") || n.ends_with(".m3u8")
}

/// UTF-8 (with or without BOM); otherwise Latin-1, which is close to the Windows-1252
/// that most legacy `.m3u` writers produce.
pub fn decode(bytes: &[u8]) -> String {
    let b = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => b.iter().map(|&c| c as char).collect(),
    }
}

#[derive(Debug, PartialEq)]
pub struct Converted {
    pub text: String,
    pub tracks: usize,
    /// Entries that were dropped, as written in the source playlist.
    pub missing: Vec<String>,
}

/// Lexically resolves `.` and `..` (the file need not exist).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Turns one playlist entry into a path relative to `music_root` ('/'-separated,
/// lowercased for lookup), or None if it can't be inside the music folder.
fn relative_key(entry: &str, playlist_dir: &Path, music_root: &Path) -> Option<String> {
    let lower = entry.to_ascii_lowercase();
    let raw = if let Some(rest) = lower.strip_prefix("file:///").map(|_| &entry[8..]) {
        percent_decode(rest)
    } else if lower.contains("://") {
        return None; // streams and other URLs
    } else {
        entry.to_string()
    };
    let raw = raw.replace('/', "\\");
    let p = Path::new(&raw);
    let abs = normalize(&if p.is_absolute() { p.to_path_buf() } else { playlist_dir.join(p) });

    let root: Vec<String> = normalize(music_root)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let parts: Vec<String> = abs.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    if parts.len() <= root.len() || parts[..root.len()].iter().map(|s| s.to_lowercase()).ne(root.iter().cloned()) {
        return None;
    }
    Some(parts[root.len()..].join("/").to_lowercase())
}

/// `index` maps lowercased relative path -> relative path as it is on disk.
pub fn convert(text: &str, playlist_dir: &Path, music_root: &Path, index: &HashMap<String, String>) -> Converted {
    let mut out = String::from("#EXTM3U\n");
    let mut pending_extinf: Option<&str> = None;
    let mut tracks = 0;
    let mut missing = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.eq_ignore_ascii_case("#EXTM3U") {
            continue;
        }
        if line.starts_with("#EXTINF") {
            pending_extinf = Some(line);
            continue;
        }
        if line.starts_with('#') {
            continue; // other directives refer to the PC; drop them
        }
        match relative_key(line, playlist_dir, music_root).and_then(|k| index.get(&k)) {
            Some(rel) => {
                if let Some(inf) = pending_extinf {
                    out.push_str(inf);
                    out.push('\n');
                }
                out.push_str(rel);
                out.push('\n');
                tracks += 1;
            }
            None => missing.push(line.to_string()),
        }
        pending_extinf = None;
    }
    Converted { text: out, tracks, missing }
}

/// Device file name for a playlist, unique (case-insensitively) against `taken`.
pub fn device_name(source: &Path, taken: &mut std::collections::HashSet<String>) -> String {
    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "playlist".into());
    let mut name = format!("{stem}.m3u8");
    let mut n = 2;
    while !taken.insert(name.to_lowercase()) {
        name = format!("{stem} ({n}).m3u8");
        n += 1;
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(paths: &[&str]) -> HashMap<String, String> {
        paths.iter().map(|p| (p.to_lowercase(), p.to_string())).collect()
    }

    #[test]
    fn rewrites_absolute_relative_and_file_urls() {
        let idx = index(&["Artist/Album/01 Song.mp3", "Other/Two.flac", "Root.mp3"]);
        let text = "#EXTM3U\r\n\
            #EXTINF:200,Artist - Song\r\n\
            d:\\MUSIC\\artist\\album\\01 song.mp3\r\n\
            ..\\Other\\Two.flac\r\n\
            file:///D:/Music/Root.mp3\r\n";
        let c = convert(text, Path::new(r"D:\Music\Lists"), Path::new(r"D:\Music"), &idx);
        assert_eq!(
            c.text,
            "#EXTM3U\n#EXTINF:200,Artist - Song\nArtist/Album/01 Song.mp3\nOther/Two.flac\nRoot.mp3\n"
        );
        assert_eq!(c.tracks, 3);
        assert!(c.missing.is_empty());
    }

    #[test]
    fn percent_encoded_file_url() {
        let idx = index(&["A B/Ç.mp3"]);
        let c = convert("file:///D:/Music/A%20B/%C3%87.mp3", Path::new(r"D:\x"), Path::new(r"D:\Music"), &idx);
        assert_eq!(c.text, "#EXTM3U\nA B/Ç.mp3\n");
    }

    #[test]
    fn drops_outside_missing_and_urls_with_their_extinf() {
        let idx = index(&["a.mp3"]);
        let text = "#EXTINF:1,gone\nE:\\Elsewhere\\x.mp3\n#EXTINF:1,nope\nnope.mp3\nhttp://radio/stream\na.mp3\n..\\..\\escape.mp3";
        let c = convert(text, Path::new(r"D:\Music"), Path::new(r"D:\Music"), &idx);
        assert_eq!(c.text, "#EXTM3U\na.mp3\n");
        assert_eq!(c.missing, vec!["E:\\Elsewhere\\x.mp3", "nope.mp3", "http://radio/stream", "..\\..\\escape.mp3"]);
    }

    #[test]
    fn decodes_bom_and_latin1() {
        assert_eq!(decode(b"\xEF\xBB\xBFcaf\xC3\xA9"), "café");
        assert_eq!(decode(b"caf\xE9"), "café");
    }

    #[test]
    fn unique_device_names() {
        let mut taken = std::collections::HashSet::new();
        assert_eq!(device_name(Path::new(r"D:\a\Mix.m3u"), &mut taken), "Mix.m3u8");
        assert_eq!(device_name(Path::new(r"D:\b\mix.m3u8"), &mut taken), "mix (2).m3u8");
    }
}
