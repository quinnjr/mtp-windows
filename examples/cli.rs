//! Command-line harness for trying the library against a real device.
//!
//!     cargo run --example cli -- list
//!     cargo run --example cli -- sync D:\Music --dry-run

use anyhow::{Context, Result, bail};
use mtp_windows::mirror::{Event, Mirror, Options};
use mtp_windows::wpd::{self, Device};
use std::path::PathBuf;

const USAGE: &str = "\
usage:
  cli list
  cli sync <music-dir> [--device NAME] [--storage NAME] [--dest FOLDER]
                       [--playlists DIR] [--dry-run]

sync mirrors <music-dir> into FOLDER (default: Music) on the device: copies new or
size-changed files and DELETES device files under FOLDER that aren't in <music-dir>.
Playlists (.m3u/.m3u8) found in <music-dir> or DIR are rewritten to point at the synced
songs and written as FOLDER/<name>.m3u8.";

struct SyncArgs {
    src: PathBuf,
    device: Option<String>,
    storage: Option<String>,
    opts: Options,
    dry_run: bool,
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let _com = wpd::Com::init()?;
    match args.first().map(String::as_str) {
        Some("list") => list(),
        Some("sync") => sync(parse_sync(&args[1..])?),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

fn parse_sync(args: &[String]) -> Result<SyncArgs> {
    let mut it = args.iter();
    let mut out = SyncArgs { src: PathBuf::new(), device: None, storage: None, opts: Options::default(), dry_run: false };
    let mut src = None;
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--device" => out.device = Some(val()?),
            "--storage" => out.storage = Some(val()?),
            "--dest" => out.opts.dest = val()?,
            "--playlists" => out.opts.playlists = Some(PathBuf::from(val()?)),
            "--dry-run" | "-n" => out.dry_run = true,
            s if s.starts_with('-') => bail!("unknown flag {s}\n\n{USAGE}"),
            s => src = Some(PathBuf::from(s)),
        }
    }
    out.src = src.with_context(|| format!("missing <music-dir>\n\n{USAGE}"))?;
    Ok(out)
}

fn list() -> Result<()> {
    let devices = wpd::list_devices()?;
    if devices.is_empty() {
        println!("No portable devices found. Is the phone unlocked and in File transfer mode?");
    }
    for d in devices {
        println!("{}\n  {}", d.name, d.id);
        match Device::open(&d.id).and_then(|dev| dev.storages()) {
            Ok(st) => st.iter().for_each(|s| println!("  storage: {}", s.name)),
            Err(e) => println!("  (could not open: {e:#})"),
        }
    }
    Ok(())
}

fn pick<'a, T>(items: &'a [T], want: Option<&str>, name: impl Fn(&T) -> &str, what: &str) -> Result<&'a T> {
    let matches: Vec<&T> = match want {
        Some(w) => items.iter().filter(|i| name(i).to_lowercase().contains(&w.to_lowercase())).collect(),
        None => items.iter().collect(),
    };
    match matches.as_slice() {
        [one] => Ok(one),
        [] => bail!("no {what} found{}", want.map(|w| format!(" matching '{w}'")).unwrap_or_default()),
        many if want.is_none() && what == "storage" => Ok(many[0]),
        many => bail!(
            "several {what}s match, pick one with --{what}: {}",
            many.iter().map(|i| name(i)).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn sync(a: SyncArgs) -> Result<()> {
    let devices = wpd::list_devices()?;
    let d = pick(&devices, a.device.as_deref(), |d| &d.name, "device")?;
    println!("Device:  {}", d.name);
    let dev = Device::open(&d.id)?;
    let storages = dev.storages()?;
    let st = pick(&storages, a.storage.as_deref(), |s| &s.name, "storage")?;
    println!("Storage: {}", st.name);

    print!("Scanning... ");
    let m = Mirror::prepare(&dev, &st.id, &a.src, &a.opts)?;
    println!("{} local files, {} device files", m.local_files(), m.remote_files());
    for p in m.playlists() {
        println!(
            "Playlist {}: {} tracks{}",
            p.name,
            p.tracks,
            if p.missing.is_empty() { String::new() } else { format!(", {} entries skipped", p.missing.len()) }
        );
        if a.dry_run {
            for e in p.missing.iter().take(5) {
                println!("    skipped: {e}");
            }
            if p.missing.len() > 5 {
                println!("    ... {} more", p.missing.len() - 5);
            }
        }
    }

    let plan = m.plan();
    println!(
        "Plan: delete {}, create {} folders, upload {} files ({:.1} MB)",
        plan.delete.len(),
        plan.mkdir.len(),
        plan.upload.len(),
        m.upload_bytes() as f64 / 1e6
    );

    if a.dry_run {
        let dest = &a.opts.dest;
        for (_, p) in &plan.delete {
            println!("  - {dest}/{p}");
        }
        for p in &plan.mkdir {
            println!("  + {dest}/{p}/");
        }
        for p in &plan.upload {
            println!("  + {dest}/{p}");
        }
        println!("Dry run: nothing changed.");
        return Ok(());
    }

    m.execute(&dev, |ev| match ev {
        Event::Deleting { path } => println!("  - {path}"),
        Event::CreatingFolder { .. } => {}
        Event::Uploading { index, total, path, done, size } => {
            eprint!("\r  [{}/{total}] {path} {:>3}%", index + 1, (done * 100).checked_div(size).unwrap_or(100))
        }
        Event::Uploaded { index, total, path } => eprintln!("\r  [{}/{total}] {path} done ", index + 1),
        Event::UploadFailed { index, total, path, error } => {
            eprintln!("\r  [{}/{total}] {path} FAILED: {error:#}", index + 1)
        }
    })?;
    println!("Sync complete.");
    Ok(())
}
