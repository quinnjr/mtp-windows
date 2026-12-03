//! Thin safe wrapper over the Windows Portable Devices (WPD) COM API.

use anyhow::{Context, Result, bail};
use std::io::Read;
use windows::Win32::Devices::PortableDevices::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR, w};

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

pub struct Device {
    dev: IPortableDevice,
    content: IPortableDeviceContent,
    props: IPortableDeviceProperties,
    info_keys: IPortableDeviceKeyCollection,
}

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
        let keys: IPortableDeviceKeyCollection = create(&PortableDeviceKeyCollection)?;
        unsafe {
            keys.Add(&WPD_DEVICE_PROTOCOL)?;
            let v = self.props.GetValues(w!("DEVICE"), &keys)?;
            Ok(take(v.GetStringValue(&WPD_DEVICE_PROTOCOL)?))
        }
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
        let stream = stream.context("device returned no stream")?;
        let mut buf = vec![0u8; (buf_size as usize).clamp(64 * 1024, 4 * 1024 * 1024)];
        let mut done = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let mut off = 0usize;
            while off < n {
                let mut written = 0u32;
                unsafe {
                    stream
                        .Write(buf[off..].as_ptr() as _, (n - off) as u32, Some(&mut written))
                        .ok()?
                };
                if written == 0 {
                    bail!("device stopped accepting data for {name}");
                }
                off += written as usize;
            }
            done += n as u64;
            progress(done);
        }
        unsafe { stream.Commit(STGC_DEFAULT) }.with_context(|| format!("committing {name}"))?;
        Ok(())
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
