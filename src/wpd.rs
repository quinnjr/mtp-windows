//! Thin safe wrapper over the Windows Portable Devices (WPD) COM API.

use anyhow::{Context, Result};
use std::io::{Read, Write};
use windows::Win32::Devices::PortableDevices::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::core::{GUID, HSTRING, Interface, PCWSTR, PWSTR, w};

/// Takes ownership of a CoTaskMem-allocated wide string.
fn take(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { p.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(p.0 as _)) };
    s
}

fn create<T: windows::core::Interface>(clsid: &GUID) -> Result<T> {
    Ok(unsafe { CoCreateInstance(clsid, None, CLSCTX_INPROC_SERVER)? })
}

pub struct Com;
impl Com {
    pub fn init() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Com)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

/// Connected MTP devices. Windows also exposes USB drives (protocol `MSC:`) and cameras
/// (`PTP:`) as portable devices; those are left out. A device whose protocol can't be read
/// is kept, so that the caller sees the error when opening it.
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    Ok(list_all_devices()?
        .into_iter()
        .filter(|d| match Device::open(&d.id).and_then(|dev| dev.protocol()) {
            Ok(p) => p.to_ascii_uppercase().starts_with("MTP"),
            Err(_) => true,
        })
        .collect())
}

/// Every portable device Windows knows about, whatever its protocol.
pub fn list_all_devices() -> Result<Vec<DeviceInfo>> {
    let mgr: IPortableDeviceManager = create(&PortableDeviceManager)?;
    let mut count = 0u32;
    unsafe { mgr.GetDevices(std::ptr::null_mut(), &mut count)? };
    let mut ids = vec![PWSTR::null(); count as usize];
    if count > 0 {
        unsafe { mgr.GetDevices(ids.as_mut_ptr(), &mut count)? };
    }
    ids.truncate(count as usize);
    Ok(ids
        .into_iter()
        .map(|p| {
            let name = friendly_name(&mgr, PCWSTR(p.0));
            DeviceInfo { id: take(p), name }
        })
        .collect())
}

fn friendly_name(mgr: &IPortableDeviceManager, id: PCWSTR) -> String {
    let mut len = 0u32;
    unsafe {
        if mgr.GetDeviceFriendlyName(id, PWSTR::null(), &mut len).is_err() || len == 0 {
            return "<unknown>".into();
        }
        let mut buf = vec![0u16; len as usize];
        if mgr.GetDeviceFriendlyName(id, PWSTR(buf.as_mut_ptr()), &mut len).is_err() {
            return "<unknown>".into();
        }
        String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
    }
}

#[derive(Debug, Clone)]
pub struct ObjectInfo {
    pub id: String,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
}

/// The HRESULT behind a failure from this module, if there is one, so callers can tell
/// "disconnected" from "full" from "not found" without matching on message text.
/// Also sees through the `io::Error`s that [`Upload`] and [`Download`] return.
pub fn hresult(err: &anyhow::Error) -> Option<i32> {
    err.chain().find_map(|e| {
        e.downcast_ref::<windows::core::Error>()
            .or_else(|| {
                e.downcast_ref::<std::io::Error>()
                    .and_then(|io| io.get_ref())
                    .and_then(|inner| inner.downcast_ref::<windows::core::Error>())
            })
            .map(|w| w.code().0)
    })
}

/// Capacity and free space of one storage, plus how the device describes it.
#[derive(Debug, Clone)]
pub struct StorageInfo {
    pub capacity: u64,
    pub free: u64,
    /// As the device reports it, e.g. `FAT32`, `exFAT`; `None` when it doesn't say.
    pub file_system: Option<String>,
    /// e.g. "Internal shared storage", "SD card".
    pub description: Option<String>,
}

pub struct Device {
    dev: IPortableDevice,
    content: IPortableDeviceContent,
    props: IPortableDeviceProperties,
    info_keys: IPortableDeviceKeyCollection,
}

// SAFETY: the device is opened through `PortableDeviceFTM`, the free-threaded-marshaler
// variant of the WPD client, from a multithreaded apartment (see `Com::init`). Its
// interfaces may be called from any MTA thread, so moving the handle to another thread
// is sound. `Sync` is deliberately not claimed: callers sharing one `Device` between
// threads should serialise access themselves.
unsafe impl Send for Device {}

impl Device {
    pub fn open(id: &str) -> Result<Self> {
        let client: IPortableDeviceValues = create(&PortableDeviceValues)?;
        unsafe {
            client.SetStringValue(&WPD_CLIENT_NAME, w!("mtp-windows"))?;
            client.SetUnsignedIntegerValue(&WPD_CLIENT_MAJOR_VERSION, 0)?;
            client.SetUnsignedIntegerValue(&WPD_CLIENT_MINOR_VERSION, 1)?;
            client.SetUnsignedIntegerValue(&WPD_CLIENT_REVISION, 0)?;
        }
        let dev: IPortableDevice = create(&PortableDeviceFTM)?;
        unsafe { dev.Open(&HSTRING::from(id), &client) }.context("opening device")?;
        let content = unsafe { dev.Content()? };
        let props = unsafe { content.Properties()? };
        let info_keys: IPortableDeviceKeyCollection = create(&PortableDeviceKeyCollection)?;
        for k in [
            &WPD_OBJECT_NAME,
            &WPD_OBJECT_ORIGINAL_FILE_NAME,
            &WPD_OBJECT_CONTENT_TYPE,
            &WPD_OBJECT_SIZE,
        ] {
            unsafe { info_keys.Add(k)? };
        }
        Ok(Device { dev, content, props, info_keys })
    }

    pub fn children(&self, parent: &str) -> Result<Vec<String>> {
        let en = unsafe { self.content.EnumObjects(0, &HSTRING::from(parent), None)? };
        let mut out = Vec::new();
        loop {
            let mut batch = [PWSTR::null(); 32];
            let mut fetched = 0u32;
            let hr = unsafe { en.Next(&mut batch, &mut fetched) };
            out.extend(batch[..fetched as usize].iter().map(|p| take(*p)));
            hr.ok()?;
            if fetched < batch.len() as u32 {
                break;
            }
        }
        Ok(out)
    }

    pub fn info(&self, id: &str) -> Result<ObjectInfo> {
        let v = unsafe { self.props.GetValues(&HSTRING::from(id), &self.info_keys)? };
        // Original file name is the real on-disk name; WPD_OBJECT_NAME can drop the extension.
        let name = unsafe { v.GetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME) }
            .or_else(|_| unsafe { v.GetStringValue(&WPD_OBJECT_NAME) })
            .map(take)
            .unwrap_or_default();
        let ct = unsafe { v.GetGuidValue(&WPD_OBJECT_CONTENT_TYPE) }.unwrap_or_default();
        let is_folder = ct == WPD_CONTENT_TYPE_FOLDER || ct == WPD_CONTENT_TYPE_FUNCTIONAL_OBJECT;
        let size = unsafe { v.GetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE) }.unwrap_or(0);
        Ok(ObjectInfo { id: id.to_string(), name, is_folder, size })
    }

    /// The transfer protocol the device reports, e.g. `MTP: 1.00`, or `MSC:` for a USB
    /// drive that Windows also exposes as a portable device.
    pub fn protocol(&self) -> Result<String> {
        self.device_string(&WPD_DEVICE_PROTOCOL)
    }

    pub fn storages(&self) -> Result<Vec<ObjectInfo>> {
        self.children("DEVICE")?.iter().map(|id| self.info(id)).collect()
    }

    pub fn create_folder(&self, parent: &str, name: &str) -> Result<String> {
        let v: IPortableDeviceValues = create(&PortableDeviceValues)?;
        unsafe {
            v.SetStringValue(&WPD_OBJECT_PARENT_ID, &HSTRING::from(parent))?;
            v.SetStringValue(&WPD_OBJECT_NAME, &HSTRING::from(name))?;
            v.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(name))?;
            v.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &WPD_CONTENT_TYPE_FOLDER)?;
            let mut new_id = PWSTR::null();
            self.content
                .CreateObjectWithPropertiesOnly(&v, &mut new_id)
                .with_context(|| format!("creating folder {name}"))?;
            Ok(take(new_id))
        }
    }

    /// Uploads `size` bytes from `src` as `name` under `parent`, calling
    /// `progress(bytes_done)` per chunk.
    pub fn upload(
        &self,
        parent: &str,
        name: &str,
        mut src: impl Read,
        size: u64,
        mut progress: impl FnMut(u64),
    ) -> Result<()> {
        let mut up = self.begin_upload(parent, name, size)?;
        let mut buf = vec![0u8; up.buffer_size()];
        let mut done = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            up.write_all(&buf[..n])
                .with_context(|| format!("uploading {name}"))?;
            done += n as u64;
            progress(done);
        }
        up.commit()?;
        Ok(())
    }

    /// Starts creating a `size`-byte object `name` under `parent`, to be filled through
    /// the returned [`Upload`]'s `Write` impl. Nothing is created on the device until
    /// [`Upload::commit`]; dropping the upload uncommitted cancels it.
    pub fn begin_upload(&self, parent: &str, name: &str, size: u64) -> Result<Upload> {
        let (content_type, format) = format_for(name);
        let v: IPortableDeviceValues = create(&PortableDeviceValues)?;
        let mut stream: Option<IStream> = None;
        let mut buf_size = 0u32;
        unsafe {
            v.SetStringValue(&WPD_OBJECT_PARENT_ID, &HSTRING::from(parent))?;
            v.SetStringValue(&WPD_OBJECT_NAME, &HSTRING::from(name))?;
            v.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(name))?;
            v.SetUnsignedLargeIntegerValue(&WPD_OBJECT_SIZE, size)?;
            v.SetGuidValue(&WPD_OBJECT_CONTENT_TYPE, &content_type)?;
            v.SetGuidValue(&WPD_OBJECT_FORMAT, &format)?;
            self.content
                .CreateObjectWithPropertiesAndData(&v, &mut stream, &mut buf_size, std::ptr::null_mut())
                .with_context(|| format!("starting upload of {name}"))?;
        }
        Ok(Upload {
            stream: stream.context("device returned no stream")?,
            name: name.to_string(),
            buf_size: (buf_size as usize).clamp(64 * 1024, 4 * 1024 * 1024),
            committed: false,
        })
    }

    /// Opens an object's contents for reading.
    pub fn download(&self, id: &str) -> Result<Download> {
        let resources = unsafe { self.content.Transfer()? };
        let mut stream: Option<IStream> = None;
        let mut optimal = 0u32;
        unsafe {
            resources
                .GetStream(
                    &HSTRING::from(id),
                    &WPD_RESOURCE_DEFAULT,
                    STGM_READ.0,
                    &mut optimal,
                    &mut stream,
                )
                .with_context(|| format!("opening {id} for reading"))?;
        }
        Ok(Download { stream: stream.context("device returned no stream")? })
    }

    /// Renames an object in place. Many MTP devices allow this; some refuse, which is
    /// reported as an error rather than ignored.
    pub fn rename(&self, id: &str, new_name: &str) -> Result<()> {
        let v: IPortableDeviceValues = create(&PortableDeviceValues)?;
        unsafe {
            v.SetStringValue(&WPD_OBJECT_ORIGINAL_FILE_NAME, &HSTRING::from(new_name))?;
            let results = self
                .props
                .SetValues(&HSTRING::from(id), &v)
                .with_context(|| format!("renaming {id}"))?;
            // SetValues succeeds overall and reports per-property failures in `results`.
            if let Ok(hr) = results.GetErrorValue(&WPD_OBJECT_ORIGINAL_FILE_NAME) {
                hr.ok().with_context(|| format!("renaming {id} to {new_name}"))?;
            }
        }
        Ok(())
    }

    /// Capacity, free space and description of a storage object (see [`Device::storages`]).
    pub fn storage_info(&self, storage: &str) -> Result<StorageInfo> {
        let keys: IPortableDeviceKeyCollection = create(&PortableDeviceKeyCollection)?;
        unsafe {
            for k in [
                &WPD_STORAGE_CAPACITY,
                &WPD_STORAGE_FREE_SPACE_IN_BYTES,
                &WPD_STORAGE_FILE_SYSTEM_TYPE,
                &WPD_STORAGE_DESCRIPTION,
            ] {
                keys.Add(k)?;
            }
            let v = self.props.GetValues(&HSTRING::from(storage), &keys)?;
            let text = |k| v.GetStringValue(k).map(take).ok().filter(|s: &String| !s.is_empty());
            Ok(StorageInfo {
                capacity: v.GetUnsignedLargeIntegerValue(&WPD_STORAGE_CAPACITY)?,
                free: v.GetUnsignedLargeIntegerValue(&WPD_STORAGE_FREE_SPACE_IN_BYTES)?,
                file_system: text(&WPD_STORAGE_FILE_SYSTEM_TYPE),
                description: text(&WPD_STORAGE_DESCRIPTION),
            })
        }
    }

    /// The device's serial number, or an empty string when it doesn't report one.
    pub fn serial_number(&self) -> Result<String> {
        self.device_string(&WPD_DEVICE_SERIAL_NUMBER)
    }

    /// An identifier for the object that stays the same across connections, unlike the
    /// object id, which the driver may reassign.
    pub fn persistent_id(&self, id: &str) -> Result<String> {
        let keys: IPortableDeviceKeyCollection = create(&PortableDeviceKeyCollection)?;
        unsafe {
            keys.Add(&WPD_OBJECT_PERSISTENT_UNIQUE_ID)?;
            let v = self.props.GetValues(&HSTRING::from(id), &keys)?;
            Ok(take(v.GetStringValue(&WPD_OBJECT_PERSISTENT_UNIQUE_ID)?))
        }
    }

    fn device_string(&self, key: &windows::Win32::Foundation::PROPERTYKEY) -> Result<String> {
        let keys: IPortableDeviceKeyCollection = create(&PortableDeviceKeyCollection)?;
        unsafe {
            keys.Add(key)?;
            let v = self.props.GetValues(w!("DEVICE"), &keys)?;
            Ok(take(v.GetStringValue(key)?))
        }
    }

    /// Deletes objects; folders are deleted with their contents.
    pub fn delete(&self, id: &str) -> Result<()> {
        let ids: IPortableDevicePropVariantCollection = create(&PortableDevicePropVariantCollection)?;
        unsafe {
            ids.Add(&PROPVARIANT::from(id))?;
            self.content
                .Delete(PORTABLE_DEVICE_DELETE_WITH_RECURSION.0 as u32, &ids, std::ptr::null_mut())
                .with_context(|| format!("deleting {id}"))?;
        }
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = unsafe { self.dev.Close() };
    }
}

/// An object being written; see [`Device::begin_upload`].
pub struct Upload {
    stream: IStream,
    name: String,
    buf_size: usize,
    committed: bool,
}

// SAFETY: the stream comes from a device opened through `PortableDeviceFTM` in the MTA
// (see `Device`), so it may be used from whichever MTA thread owns the `Upload`.
unsafe impl Send for Upload {}

impl Upload {
    /// The chunk size the driver asked for, clamped to a sane range.
    pub fn buffer_size(&self) -> usize {
        self.buf_size
    }

    /// Finishes the transfer; the object exists on the device only after this. Returns
    /// the new object's id.
    pub fn commit(mut self) -> Result<String> {
        unsafe { self.stream.Commit(STGC_DEFAULT) }
            .with_context(|| format!("committing {}", self.name))?;
        self.committed = true;
        let data: IPortableDeviceDataStream = self.stream.cast()?;
        Ok(take(unsafe { data.GetObjectID()? }))
    }
}

impl Write for Upload {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        let mut written = 0u32;
        unsafe { self.stream.Write(buf.as_ptr() as _, len, Some(&mut written)) }
            .ok()
            .map_err(std::io::Error::other)?;
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                format!("device stopped accepting data for {}", self.name),
            ));
        }
        Ok(written as usize)
    }

    /// Data goes straight to the driver; there is nothing to flush. Call
    /// [`Upload::commit`] to finish the object.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        if !self.committed {
            // Cancels the pending object so a failed or abandoned transfer leaves nothing
            // half-written behind.
            let _ = unsafe { self.stream.Revert() };
        }
    }
}

/// An object being read; see [`Device::download`].
pub struct Download {
    stream: IStream,
}

// SAFETY: as for `Upload`.
unsafe impl Send for Download {}

impl Read for Download {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let len = buf.len().min(u32::MAX as usize) as u32;
        let mut read = 0u32;
        unsafe { self.stream.Read(buf.as_mut_ptr() as _, len, Some(&mut read)) }
            .ok()
            .map_err(std::io::Error::other)?;
        Ok(read as usize)
    }
}

fn format_for(name: &str) -> (GUID, GUID) {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let audio = |f| (WPD_CONTENT_TYPE_AUDIO, f);
    match ext.as_str() {
        "mp3" => audio(WPD_OBJECT_FORMAT_MP3),
        "flac" => audio(WPD_OBJECT_FORMAT_FLAC),
        "m4a" => audio(WPD_OBJECT_FORMAT_M4A),
        "aac" => audio(WPD_OBJECT_FORMAT_AAC),
        "ogg" | "oga" => audio(WPD_OBJECT_FORMAT_OGG),
        "wav" => audio(WPD_OBJECT_FORMAT_WAVE),
        "wma" => audio(WPD_OBJECT_FORMAT_WMA),
        "jpg" | "jpeg" => (WPD_CONTENT_TYPE_IMAGE, WPD_OBJECT_FORMAT_EXIF),
        "png" => (WPD_CONTENT_TYPE_IMAGE, WPD_OBJECT_FORMAT_PNG),
        "m3u" | "m3u8" => (WPD_CONTENT_TYPE_PLAYLIST, WPD_OBJECT_FORMAT_M3UPLAYLIST),
        _ => (WPD_CONTENT_TYPE_GENERIC_FILE, WPD_OBJECT_FORMAT_UNSPECIFIED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hresult_is_found_directly_and_through_io_errors() {
        let win = || windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0070_u32 as i32));
        assert_eq!(hresult(&anyhow::Error::from(win())), Some(0x8007_0070_u32 as i32));
        let io = std::io::Error::other(win());
        assert_eq!(hresult(&anyhow::Error::from(io)), Some(0x8007_0070_u32 as i32));
        let wrapped = anyhow::Error::from(win()).context("uploading x.flac");
        assert_eq!(hresult(&wrapped), Some(0x8007_0070_u32 as i32));
        assert_eq!(hresult(&anyhow::anyhow!("no code here")), None);
    }
}
