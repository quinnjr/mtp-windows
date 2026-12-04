# mtp-windows

A Rust library that copies a music folder from a Windows PC to an MTP device, such as a
music player or an Android phone, over USB. Playlists are included.

It uses the Windows Portable Devices (WPD) API that ships with Windows, through the
[`windows`](https://crates.io/crates/windows) crate. You don't need to install any drivers
or other libraries.

> **Status:** experimental. The sync planning and the playlist conversion have unit tests.
> Listing devices and storages works on real hardware (an Astell&Kern SP3000M). A full sync to a
> device has not been tried yet. Do a dry run first.

## Requirements

- Windows, with the MSVC Rust toolchain (`x86_64-pc-windows-msvc`)
- The device plugged in over USB, unlocked, and in **File transfer** (MTP) mode

## Using the library

```rust
use mtp_windows::{mirror::{Mirror, Options}, wpd};

let _com = wpd::Com::init()?; // keep this alive while you use any device

let info = wpd::list_devices()?.into_iter().next().expect("no device");
let dev = wpd::Device::open(&info.id)?;
let storage = dev.storages()?.into_iter().next().expect("no storage");

let m = Mirror::prepare(&dev, &storage.id, r"D:\Music".as_ref(), &Options::default())?;
println!("upload {}, delete {}", m.plan().upload.len(), m.plan().delete.len());
m.execute(&dev, |event| println!("{event:?}"))?;
```

- `wpd::list_devices()` returns only MTP devices. Windows also lists USB drives and cameras
  as portable devices, and these are left out. `wpd::list_all_devices()` returns all of them.
- `Device::storages()` returns the device's storage areas, such as internal memory and an
  SD card.
- `Mirror::prepare` reads both folders and works out what to change, without changing
  anything. Use `plan()`, `playlists()` and `upload_bytes()` to see what it will do.
- `Mirror::execute` makes the changes and reports progress through `mirror::Event`.
- `Options` sets the folder on the device (default `Music`) and an optional extra folder of
  playlists.

### Lower-level access

For callers that run their own sync logic, `wpd::Device` also exposes the individual
operations:

- `begin_upload(parent, name, size)` returns an `Upload` that implements `std::io::Write`.
  The object only exists on the device after `Upload::commit()`, which returns its id;
  dropping an upload without committing cancels it.
- `download(id)` returns a `Download` that implements `std::io::Read`.
- `rename(id, new_name)`, `delete(id)`, `create_folder(parent, name)`.
- `storage_info(storage)` gives capacity, free space, file system and description.
- `serial_number()` and `persistent_id(id)` identify a device and its objects across
  connections.
- `wpd::hresult(&err)` pulls the Windows error code out of a failure, so callers can tell
  a disconnected device from a full one.

`Device`, `Upload` and `Download` are `Send`, so they can be used from a worker thread, as
long as that thread has also called `Com::init`.

## How sync works

Sync makes the device folder an exact copy of the PC folder. Changes go only from the PC
to the device.

> **Warning:** sync **deletes** anything in the device folder that isn't in the PC folder.
> Files elsewhere on the device are not touched.

1. Both folders are scanned.
2. Files are matched by their path inside the folder, ignoring case, and their size is compared:
   - Same path, same size: left as is.
   - Same path, different size: replaced.
   - Only on the device: deleted. Deleting a folder deletes everything in it.
   - Only on the PC: uploaded.
3. Deletes happen first to make space. Then new folders are created, then files are
   uploaded. If one upload fails, the others still run, and the failures are reported at
   the end.

Hidden files (names starting with `.`), `desktop.ini` and `Thumbs.db` are skipped.
Audio files (mp3, flac, m4a, aac, ogg, wav, wma) and cover images (jpg, png) are sent with
their file type, so the device's music library picks them up.

Modification dates aren't compared, because many devices report them wrongly. So if you
edit a file's tags and its size stays the same, the change won't be synced. To force it,
delete the file on the device.

## Playlists

Playlists on a PC usually contain full paths such as `D:\Music\Artist\Album\01 Song.mp3`,
which the device can't follow. Each playlist is therefore rewritten instead of copied:

- Each playlist is saved in the top level of the device folder as a UTF-8 `<name>.m3u8`
  file. Its entries are paths inside that folder, such as `Artist/Album/01 Song.mp3`.
  Android and most player apps can import playlists in this form.
- The original entries can be full paths, paths relative to the playlist, or `file:///`
  URLs. Matching ignores case. Track titles and lengths (`#EXTINF` lines) are kept.
- Entries for files outside the music folder or missing from it are dropped, and so are
  stream URLs. A dry run lists what was dropped.
- Playlist files are read as UTF-8 if possible. Otherwise they're read as Latin-1, which
  is close to the Windows-1252 encoding that older programs use.
- If two playlists have the same name, ` (2)`, ` (3)` and so on are added to the later ones.
- Playlists are uploaded on every sync, because reordering a playlist doesn't change its
  size. A playlist deleted on the PC is deleted on the device too.

## Test CLI

`examples/cli.rs` is a small command-line program for testing the library with a real
device. `cargo install` does not install it.

```powershell
cargo run --example cli -- list
cargo run --example cli -- sync <music-dir> [--device NAME] [--storage NAME] [--dest FOLDER]
                               [--playlists DIR] [--dry-run]
```

`list` prints each MTP device and its storages, for example `Internal storage` and an
SD card.

| Option | Meaning |
|---|---|
| `<music-dir>` | Folder on the PC to copy from |
| `--device NAME` | Use the device whose name contains `NAME`. Needed only when more than one is connected |
| `--storage NAME` | Use the storage whose name contains `NAME`. Default: the first one, usually internal memory |
| `--dest FOLDER` | Folder on the device to copy into. Default: `Music`. Created if it doesn't exist |
| `--playlists DIR` | Also take playlists from `DIR` and its subfolders. Playlists inside `<music-dir>` are always included |
| `--dry-run`, `-n` | Print what would change without changing anything, including dropped playlist entries |

Examples:

```powershell
cargo run --example cli -- sync D:\Music --dry-run
cargo run --example cli -- sync D:\Music --storage disk --dest Music
cargo run --example cli -- sync D:\Music --playlists D:\Playlists
```

To build from WSL, use the Windows toolchain and put the build output on the Windows drive:

```sh
cmd.exe /c "set CARGO_TARGET_DIR=C:\Users\<you>\.cache\mtp-windows-target&& cargo run --example cli --manifest-path $(wslpath -w Cargo.toml) -- list"
```

## Source files

- `src/wpd.rs`: safe wrapper over the WPD API (find devices, browse, upload, delete)
- `src/sync.rs`: works out what to change, without touching the device (unit-tested)
- `src/playlist.rs`: rewrites playlists for the device (unit-tested)
- `src/mirror.rs`: scans the folders and carries out the sync
- `src/lib.rs`: crate root
- `examples/cli.rs`: the test CLI

## Tests

```powershell
cargo test
```

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed
as above, without any additional terms or conditions.
