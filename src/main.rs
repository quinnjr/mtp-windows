mod playlist;
mod sync;
mod wpd;

use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use sync::{Local, RemoteEntry};
use wpd::{Device, ObjectInfo};

const USAGE: &str = "\
usage:
  mtp-spike list
  mtp-spike sync <music-dir> [--device NAME] [--storage NAME] [--dest FOLDER]
                 [--playlists DIR] [--dry-run]

sync mirrors <music-dir> into FOLDER (default: Music) on the device: copies new or
size-changed files and DELETES device files under FOLDER that aren't in <music-dir>.
Playlists (.m3u/.m3u8) found in <music-dir> or DIR are rewritten to point at the synced
songs and written as FOLDER/<name>.m3u8.";

struct SyncArgs {
    src: PathBuf,
    device: Option<String>,
    storage: Option<String>,
    dest: String,
    playlists: Option<PathBuf>,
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
    let mut out = SyncArgs { src: PathBuf::new(), device: None, storage: None, dest: "Music".into(), playlists: None, dry_run: false };
    let mut src = None;
    while let Some(a) = it.next() {
        let mut val = || it.next().cloned().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--device" => out.device = Some(val()?),
            "--storage" => out.storage = Some(val()?),
            "--dest" => out.dest = val()?,
            "--playlists" => out.playlists = Some(PathBuf::from(val()?)),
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

/// Returns the music files and folders, plus the playlist files found among them
/// (playlists are not synced as-is; they're converted).
fn walk_local(root: &Path) -> Result<(Local, Vec<PathBuf>)> {
    fn rec(root: &Path, dir: &Path, out: &mut Local, lists: &mut Vec<PathBuf>) -> Result<()> {
        for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("thumbs.db") {
                continue;
            }
            let path = e.path();
            let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            let ft = e.file_type()?;
            if ft.is_dir() {
                out.dirs.insert(rel);
                rec(root, &path, out, lists)?;
            } else if ft.is_file() && playlist::is_playlist(&name) {
                lists.push(path);
            } else if ft.is_file() {
                out.files.insert(rel, e.metadata()?.len());
            }
        }
        Ok(())
    }
    let mut out = Local::default();
    let mut lists = Vec::new();
    rec(root, root, &mut out, &mut lists)?;
    Ok((out, lists))
}

fn find_playlists(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        let path = e.path();
        if e.file_type()?.is_dir() {
            find_playlists(&path, out)?;
        } else if playlist::is_playlist(&e.file_name().to_string_lossy()) {
            out.push(path);
        }
    }
    Ok(())
}

/// Converts playlists and adds them to `local` as forced files at the sync root.
/// Returns device-relative name -> file contents.
fn add_playlists(local: &mut Local, sources: &[PathBuf], music_root: &Path, verbose: bool) -> Result<HashMap<String, Vec<u8>>> {
    let index: HashMap<String, String> = local.files.keys().map(|p| (p.to_lowercase(), p.clone())).collect();
    let mut taken: HashSet<String> = local
        .files
        .keys()
        .chain(local.dirs.iter())
        .filter(|p| !p.contains('/'))
        .map(|p| p.to_lowercase())
        .collect();
    let mut out = HashMap::new();
    for src in sources {
        let bytes = std::fs::read(src).with_context(|| format!("reading {}", src.display()))?;
        let dir = std::path::absolute(src.parent().unwrap_or(music_root))?;
        let c = playlist::convert(&playlist::decode(&bytes), &dir, music_root, &index);
        let name = playlist::device_name(src, &mut taken);
        println!(
            "Playlist {name}: {} tracks{}",
            c.tracks,
            if c.missing.is_empty() { String::new() } else { format!(", {} entries skipped", c.missing.len()) }
        );
        if verbose {
            for m in c.missing.iter().take(5) {
                println!("    skipped: {m}");
            }
            if c.missing.len() > 5 {
                println!("    ... {} more", c.missing.len() - 5);
            }
        }
        local.files.insert(name.clone(), c.text.len() as u64);
        local.force.insert(name.clone());
        out.insert(name, c.text.into_bytes());
    }
    Ok(out)
}

fn walk_remote(dev: &Device, root_id: &str) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut stack = vec![(root_id.to_string(), String::new())];
    while let Some((id, prefix)) = stack.pop() {
        for child in dev.children(&id)? {
            let ObjectInfo { id, name, is_folder, size } = dev.info(&child)?;
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if is_folder {
                stack.push((id.clone(), path.clone()));
            }
            out.push(RemoteEntry { id, path, is_folder, size });
        }
    }
    Ok(out)
}

fn split_parent(p: &str) -> (&str, &str) {
    p.rsplit_once('/').unwrap_or(("", p))
}

fn sync(a: SyncArgs) -> Result<()> {
    if !a.src.is_dir() {
        bail!("{} is not a directory", a.src.display());
    }
    let devices = wpd::list_devices()?;
    let d = pick(&devices, a.device.as_deref(), |d| &d.name, "device")?;
    println!("Device:  {}", d.name);
    let dev = Device::open(&d.id)?;
    let storages = dev.storages()?;
    let st = pick(&storages, a.storage.as_deref(), |s| &s.name, "storage")?;
    println!("Storage: {}", st.name);

    let dest = dev
        .children(&st.id)?
        .iter()
        .map(|c| dev.info(c))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .find(|o| o.is_folder && o.name.eq_ignore_ascii_case(&a.dest));

    print!("Scanning... ");
    let (mut local, mut lists) = walk_local(&a.src)?;
    if let Some(dir) = &a.playlists {
        find_playlists(dir, &mut lists)?;
    }
    let remote = match &dest {
        Some(f) => walk_remote(&dev, &f.id)?,
        None => Vec::new(),
    };
    println!("{} local files, {} device files", local.files.len(), remote.iter().filter(|e| !e.is_folder).count());
    let music_root = std::path::absolute(&a.src)?;
    let generated = add_playlists(&mut local, &lists, &music_root, a.dry_run)?;

    let plan = sync::plan(&local, &remote);
    let upload_bytes: u64 = plan.upload.iter().map(|p| local.files[p]).sum();
    println!(
        "Plan: delete {}, create {} folders, upload {} files ({:.1} MB)",
        plan.delete.len(),
        plan.mkdir.len(),
        plan.upload.len(),
        upload_bytes as f64 / 1e6
    );

    if a.dry_run {
        for (_, p) in &plan.delete {
            println!("  - {}/{p}", a.dest);
        }
        for p in &plan.mkdir {
            println!("  + {}/{p}/", a.dest);
        }
        for p in &plan.upload {
            println!("  + {}/{p}", a.dest);
        }
        println!("Dry run: nothing changed.");
        return Ok(());
    }

    let root_id = match dest {
        Some(f) => f.id,
        None => dev.create_folder(&st.id, &a.dest)?,
    };

    for (id, p) in &plan.delete {
        println!("  - {p}");
        dev.delete(id)?;
    }

    // Lowercased relative folder path -> object id.
    let mut folders: std::collections::HashMap<String, String> = remote
        .iter()
        .filter(|e| e.is_folder)
        .map(|e| (e.path.to_lowercase(), e.id.clone()))
        .collect();
    folders.insert(String::new(), root_id);
    let parent_id = |folders: &std::collections::HashMap<String, String>, p: &str| {
        folders.get(&split_parent(p).0.to_lowercase()).cloned().with_context(|| format!("no parent folder for {p}"))
    };

    for p in &plan.mkdir {
        let id = dev.create_folder(&parent_id(&folders, p)?, split_parent(p).1)?;
        folders.insert(p.to_lowercase(), id);
    }

    let total = plan.upload.len();
    let mut failed = 0;
    for (i, p) in plan.upload.iter().enumerate() {
        let size = local.files[p];
        let res = parent_id(&folders, p).and_then(|parent| {
            let src: Box<dyn std::io::Read> = match generated.get(p) {
                Some(bytes) => Box::new(std::io::Cursor::new(bytes.as_slice())),
                None => {
                    let path = a.src.join(p);
                    Box::new(std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?)
                }
            };
            dev.upload(&parent, split_parent(p).1, src, size, |done| {
                eprint!("\r  [{}/{total}] {p} {:>3}%", i + 1, (done * 100).checked_div(size).unwrap_or(100));
            })
        });
        match res {
            Ok(()) => eprintln!("\r  [{}/{total}] {p} done ", i + 1),
            Err(e) => {
                failed += 1;
                eprintln!("\r  [{}/{total}] {p} FAILED: {e:#}", i + 1);
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {total} uploads failed");
    }
    println!("Sync complete.");
    Ok(())
}
