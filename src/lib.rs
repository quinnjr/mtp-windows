//! Sync a music folder from a Windows PC to an MTP device (Android phone, music player)
//! through the Windows Portable Devices (WPD) COM API.
//!
//! COM must be initialized on the calling thread; hold a [`wpd::Com`] for as long as
//! devices are in use.
//!
//! ```no_run
//! use mtp_windows::{mirror::{Mirror, Options}, wpd};
//!
//! # fn main() -> anyhow::Result<()> {
//! let _com = wpd::Com::init()?;
//! let info = wpd::list_devices()?.into_iter().next().expect("no device");
//! let dev = wpd::Device::open(&info.id)?;
//! let storage = dev.storages()?.into_iter().next().expect("no storage");
//! let m = Mirror::prepare(&dev, &storage.id, "D:\\Music".as_ref(), &Options::default())?;
//! println!("{} uploads, {} deletes", m.plan().upload.len(), m.plan().delete.len());
//! m.execute(&dev, |_event| {})?;
//! # Ok(())
//! # }
//! ```

pub mod mirror;
pub mod playlist;
pub mod sync;
pub mod wpd;
