# mtp-windows

A Rust library for syncing a music folder from a Windows PC to an MTP device (Android phone,
music player) over USB.

It talks to the device through the Windows Portable Devices (WPD) COM API, using the
[`windows`](https://crates.io/crates/windows) crate directly. No extra drivers or libraries are needed.

> **Status:** experimental. It builds and the sync planning and playlist rewriting are unit-tested, but it has not yet been
> run against a real device. Use `--dry-run` first.

## Requirements

- Windows with the MSVC Rust toolchain (`x86_64-pc-windows-msvc`)
- The device connected over USB, unlocked, and set to **File transfer** (MTP) mode

## Library use

```rust
use mtp_windows::{mirror::{Mirror, Options}, wpd};

let _com = wpd::Com::init()?;                       // COM must stay initialized
let info = wpd::list_devices()?.into_iter().next().expect("no device");
let dev = wpd::Device::open(&info.id)?;
let storage = dev.storages()?.into_iter().next().expect("no storage");

let m = Mirror::prepare(&dev, &storage.id, "D:\Music".as_ref(), &Options::default())?;
// Inspect m.plan(), m.playlists(), m.upload_bytes() ... then:
m.execute(&dev, |event| println!("{event:?}"))?;
```

`Mirror::prepare` scans and plans without touching the device; `execute` reports progress
through `mirror::Event`.

## Test CLI

`examples/cli.rs` is a command-line harness for trying the library against a real device.
It is not installed or shipped.

```powershell
cargo run --example cli -- list
cargo run --example cli -- sync <music-dir> [--device NAME] [--storage NAME] [--dest FOLDER]
                               [--playlists DIR] [--dry-run]
```

`list` shows each connected device and its storages (e.g. "Internal shared storage").

| Option | Meaning |
|---|---|
| `<music-dir>` | Local folder to copy from (a Windows path) |
| `--device NAME` | Pick the device whose name contains `NAME`. Required when more than one device is connected |
| `--storage NAME` | Pick the storage whose name contains `NAME`. Defaults to the device's first storage |
| `--dest FOLDER` | Folder on the device to sync into. Default: `Music`. Created if missing |
| `--playlists DIR` | Also sync the `.m3u`/`.m3u8` playlists in `DIR` (searched recursively). Playlists inside `<music-dir>` are always included |
| `--dry-run`, `-n` | Print the plan without changing anything. Also lists playlist entries that will be skipped |

Examples:

```powershell
cargo run --example cli -- sync D:\Music --dry-run
cargo run --example cli -- sync D:\Music --device Pixel --storage "SD card" --dest Music
cargo run --example cli -- sync D:\Music --playlists D:\Playlists
```

From WSL, build with the Windows toolchain and put the build output on the Windows drive:

```sh
cmd.exe /c "set CARGO_TARGET_DIR=C:\Users\<you>\.cache\mtp-windows-target&& cargo run --example cli --manifest-path $(wslpath -w Cargo.toml) -- list"
```

## How sync works

Sync is a **one-way mirror**: afterwards, the device folder matches the PC folder.

> **Warning:** files and folders in the device folder that aren't in `<music-dir>` are **deleted**.

1. Scans the local folder and the device folder.
2. Compares them by relative path, ignoring case, and file size:
   - same path and size: left alone
   - same path, different size: deleted and uploaded again
   - only on the device: deleted (folders are deleted with their contents)
   - only on the PC: uploaded
3. Deletes first (to free space), then creates folders, then uploads with per-file progress.
   If an upload fails, the rest still run and the failures are counted at the end.

Dotfiles, `desktop.ini` and `Thumbs.db` are skipped. Audio files (mp3, flac, m4a, aac, ogg,
wav, wma) and cover images (jpg, png) are uploaded with their real format, so the device's
media apps pick them up.

Modified dates are not compared, because many devices report them unreliably. A tag edit
that keeps a file's size the same won't be synced; delete the file on the device to force it.

## Playlists

PC playlists usually hold paths like `D:\Music\Artist\Album\01 Song.mp3`, which mean nothing
on the device. So playlists aren't copied as-is; each one is rewritten:

- Every playlist is written to the root of the device folder as UTF-8 `<name>.m3u8`, with
  entries relative to that folder (`Artist/Album/01 Song.mp3`). Android's media library and
  most player apps import playlists in this form.
- Entries can be absolute paths, paths relative to the playlist file, or `file:///` URLs.
  Matching ignores case. `#EXTINF` lines (title and length) are kept.
- An entry is skipped if it points outside `<music-dir>` or at a file that isn't there, as
  are stream URLs. `--dry-run` lists the skipped entries.
- Playlist files are read as UTF-8 if they are valid UTF-8, otherwise as Latin-1
  (close to the Windows-1252 that older `.m3u` writers use).
- Two playlists with the same name get ` (2)`, ` (3)`, ... added.
- Playlists are uploaded again on every sync, since reordering one doesn't change its size.
  Deleting a playlist on the PC removes it from the device, like any other file.

## Layout

- `src/wpd.rs`: safe wrapper over the WPD COM API (devices, browsing, upload, delete)
- `src/sync.rs`: works out the mirror plan without touching the device (unit-tested)
- `src/playlist.rs`: rewrites playlists for the device (unit-tested)
- `src/mirror.rs`: folder scanning and running the sync (`Mirror::prepare` / `execute`)
- `src/lib.rs`: crate root
- `examples/cli.rs`: test command line

## Tests

```powershell
cargo test
```
