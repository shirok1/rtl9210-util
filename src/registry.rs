use anyhow::{Context, Result, ensure};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_io_kit::*;
use std::{
    ffi::{CStr, CString, c_char},
    fs::{File, OpenOptions},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
};

// objc2-io-kit 0.3.2 omits this IOKitLib.h function. Keep the kernel's bounded wait.
unsafe extern "C" {
    fn IOServiceWaitQuiet(
        service: io_service_t,
        timeout: *mut mach2::clock_types::mach_timespec,
    ) -> libc::kern_return_t;
}

// The bindings model io_name_t as a pointer to a 128-byte array.
fn io_name(name: &CStr) -> [c_char; 128] {
    let mut buffer = [0; 128];
    let bytes = name.to_bytes_with_nul();
    for (dst, &src) in buffer[..bytes.len()].iter_mut().zip(bytes) {
        *dst = src as c_char;
    }
    buffer
}

/// An owned send right returned by IOKit.
pub struct Entry(io_object_t);
impl Drop for Entry {
    fn drop(&mut self) {
        IOObjectRelease(self.0);
    }
}
impl Entry {
    pub fn as_raw(&self) -> io_object_t {
        self.0
    }
    pub fn retain(raw: io_object_t) -> Result<Entry> {
        ensure!(
            raw != 0 && IOObjectRetain(raw) == 0,
            "captured USB service unavailable"
        );
        Ok(Entry(raw))
    }
    fn property(&self, key: &str) -> Option<CFRetained<CFType>> {
        unsafe { IORegistryEntryCreateCFProperty(self.0, Some(&CFString::from_str(key)), None, 0) }
    }
    pub fn number(&self, key: &str) -> Option<u16> {
        self.property(key)?
            .downcast_ref::<CFNumber>()?
            .as_i64()?
            .try_into()
            .ok()
    }
    pub fn serial(&self) -> Option<String> {
        let serial = self
            .property("USB Serial Number")?
            .downcast::<CFString>()
            .ok()?
            .to_string();
        (!serial.trim().is_empty() && !serial.chars().any(char::is_control)).then_some(serial)
    }
    pub fn id(&self) -> Result<u64> {
        let mut id = 0;
        ensure!(
            unsafe { IORegistryEntryGetRegistryEntryID(self.0, &mut id) } == 0,
            "USB registry ID unavailable"
        );
        Ok(id)
    }
    pub fn location(&self) -> Option<i64> {
        self.property("locationID")?
            .downcast_ref::<CFNumber>()?
            .as_i64()
    }
    pub fn interface(&self) -> Result<Entry> {
        let mut iter = 0;
        ensure!(
            unsafe {
                IORegistryEntryGetChildIterator(self.0, &mut io_name(kIOServicePlane), &mut iter)
            } == 0,
            "USB interface enumeration failed"
        );
        let iterator = Entry(iter);
        loop {
            let raw = IOIteratorNext(iterator.0);
            ensure!(
                raw != 0,
                "no IOUSBHostInterface with bInterfaceNumber=0 on captured service"
            );
            let child = Entry(raw);
            if unsafe { IOObjectConformsTo(child.0, &mut io_name(c"IOUSBHostInterface")) }
                && child.number("bInterfaceNumber") == Some(0)
            {
                return Ok(child);
            }
        }
    }
    pub fn wait_quiet(&self) {
        let mut timeout = mach2::clock_types::mach_timespec {
            tv_sec: 2,
            tv_nsec: 0,
        };
        unsafe {
            IOServiceWaitQuiet(self.0, &mut timeout);
        }
    }
}
pub fn media_entry(disk: &str) -> Result<Entry> {
    let name = CString::new(disk)?;
    let matching = unsafe { IOBSDNameMatching(0, 0, name.as_ptr()) }
        .context("create BSD matching dictionary")?;
    let raw = unsafe { IOServiceGetMatchingService(0, Some(CFDictionary::retain(&matching))) };
    ensure!(raw != 0, "disk disappeared");
    Ok(Entry(raw))
}

pub fn pin_whole_media(disk: &str, media_id: u64) -> Result<File> {
    ensure!(
        disk.strip_prefix("disk")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())),
        "expected a whole BSD disk name"
    );
    // IOMediaBSDClient keeps the devfs nodes and disk number allocated while
    // a normal raw-device open is outstanding, even if the media terminates.
    // Open first, then verify the generation to catch reuse before the open.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(format!("/dev/r{disk}"))
        .context("pin whole disk")?;
    let stat = file.metadata()?;
    let media = media_entry(disk)?;
    let minor = media.property("BSD Minor");
    ensure!(
        stat.file_type().is_char_device()
            && media.id()? == media_id
            && minor
                .as_ref()
                .and_then(|n| n.downcast_ref::<CFNumber>())
                .and_then(CFNumber::as_i64)
                == Some(i64::from(libc::minor(stat.rdev() as libc::dev_t))),
        "whole-disk identity changed"
    );
    Ok(file)
}

pub fn bridge_for_disk(disk: &str) -> Result<Option<Entry>> {
    bridge_for_media(&media_entry(disk)?)
}

pub fn bridge_for_media(media: &Entry) -> Result<Option<Entry>> {
    let mut entry = Entry::retain(media.as_raw())?;
    loop {
        if unsafe { IOObjectConformsTo(entry.0, &mut io_name(c"IOUSBHostDevice")) } {
            let supported = entry.number("idVendor") == Some(0x0bda)
                && entry.number("idProduct") == Some(0x9210);
            return Ok(supported.then_some(entry));
        }
        let mut parent = 0;
        if unsafe {
            IORegistryEntryGetParentEntry(entry.0, &mut io_name(kIOServicePlane), &mut parent)
        } != 0
        {
            return Ok(None);
        }
        entry = Entry(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a connected RTL9210; only reads I/O Registry"]
    fn enumerate_attached_interface() -> Result<()> {
        let devices = crate::disk::discover()?;
        let disk = devices.first().context("no RTL9210 attached")?;
        bridge_for_disk(&disk.disk)?
            .context("bridge disappeared")?
            .interface()?;
        Ok(())
    }
}
