//! Veto mounts for this storage device while USB capture tears down and republishes its media.
use crate::{
    disk::{self, Device},
    registry,
};
use anyhow::{Context, Result, ensure};
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_disk_arbitration::*;
use std::{
    collections::HashSet,
    ffi::{CStr, CString, c_void},
    ptr::{self, NonNull},
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

pub fn unmount_whole(bsd: &str, media_id: u64) -> Result<()> {
    let _pin = registry::pin_whole_media(bsd, media_id)?;
    disk::diskutil(&["unmountDisk", bsd])?;
    Ok(())
}

unsafe extern "C-unwind" fn deny_mount(_: NonNull<DADisk>, _: *mut c_void) -> *const DADissenter {
    let no = unsafe { DADissenter::new(None, kDAReturnNotPermitted, None) };
    CFRetained::into_raw(no).as_ptr()
}

unsafe extern "C-unwind" fn appeared(disk: NonNull<DADisk>, ctx: *mut c_void) {
    // Look up the IOMedia generation, since BSD numbers can be reused after release.
    let name = unsafe { disk.as_ref().bsd_name() };
    if !name.is_null()
        && let Ok(name) = unsafe { CStr::from_ptr(name) }.to_str()
        && let Ok(id) = registry::media_entry(name).and_then(|e| e.id())
    {
        let _ = unsafe { &*ctx.cast::<Sender<u64>>() }.send(id);
    }
}

pub struct MountGuard {
    session: CFRetained<DASession>,
    queue: DispatchRetained<DispatchQueue>,
    sender: Box<Sender<u64>>,
    receiver: Receiver<u64>,
    seen: HashSet<u64>,
    original_media: u64,
}

impl MountGuard {
    pub fn start(d: &Device) -> Result<Self> {
        let mut guard = Self::register(&d.disk)?;
        ensure!(
            guard.original_media == d.media_id,
            "selected disk was replaced before USB capture"
        );
        guard
            .wait(d, false)
            .context("establish target-specific mount veto")?;
        Ok(guard)
    }
    fn register(bsd: &str) -> Result<Self> {
        let session = unsafe { DASession::new(None) }.context("create Disk Arbitration session")?;
        let path = CString::new(format!("/dev/{bsd}"))?;
        let disk = unsafe {
            DADisk::from_bsd_name(
                None,
                &session,
                NonNull::new(path.as_ptr().cast_mut()).unwrap(),
            )
        }
        .context("resolve Disk Arbitration target")?;
        let desc = unsafe { disk.description() }.context("read Disk Arbitration description")?;
        // Disk Arbitration descriptions use CFString keys and CFType values.
        let desc = unsafe { desc.cast_unchecked::<CFString, CFType>() };
        let key = unsafe { kDADiskDescriptionDevicePathKey };
        let path = desc
            .get(key)
            .and_then(|p| p.downcast::<CFString>().ok())
            .context("target storage device path unavailable")?;
        let filter = CFDictionary::from_slices(&[key], &[&*path]);
        let queue = DispatchQueue::new("rtl9210-util.mount-approval", None);
        let (tx, rx) = mpsc::channel();
        let guard = Self {
            original_media: registry::media_entry(bsd)?.id()?,
            session,
            queue,
            sender: Box::new(tx),
            receiver: rx,
            seen: HashSet::new(),
        };
        let ctx = ptr::from_ref(&*guard.sender).cast_mut().cast();
        unsafe {
            DARegisterDiskMountApprovalCallback(
                &guard.session,
                Some(filter.as_opaque()),
                Some(deny_mount),
                ptr::null_mut(),
            );
            DARegisterDiskAppearedCallback(
                &guard.session,
                Some(filter.as_opaque()),
                Some(appeared),
                ctx,
            );
            guard.session.set_dispatch_queue(Some(&guard.queue));
        }
        Ok(guard)
    }

    pub fn wait_for_republication(&mut self, target: &Device) -> Result<()> {
        self.wait(target, true)
    }
    fn wait(&mut self, target: &Device, republished: bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut last_discovery_error = None;
        loop {
            self.seen.extend(self.receiver.try_iter());
            let devices = match disk::discover() {
                Ok(devices) => devices,
                Err(error) => {
                    last_discovery_error = Some(error);
                    Vec::new()
                }
            };
            if let Some(d) = devices.iter().find(|d| target.matches_republication(d))
                && let Ok(whole) = registry::media_entry(&d.disk).and_then(|e| e.id())
                && (if republished {
                    whole != self.original_media
                } else {
                    whole == self.original_media
                        && d.disk == target.disk
                        && d.registry_id == target.registry_id
                })
                && d.apfs_volumes.len() == target.apfs_volumes.len()
                && d.partitions.len() == target.partitions.len()
                && self.seen.contains(&whole)
                && d.partitions.iter().chain(&d.apfs_volumes).all(|name| {
                    registry::media_entry(name)
                        .and_then(|e| e.id())
                        .is_ok_and(|id| self.seen.contains(&id))
                })
            {
                d.require_capture_topology(&devices)?;
                ensure!(
                    d.mounts.is_empty(),
                    "target volumes are mounted despite mount veto"
                );
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(republication_timeout(last_discovery_error));
            }
            if let Ok(id) = self.receiver.recv_timeout(Duration::from_millis(250)) {
                self.seen.insert(id);
            }
        }
    }
}
fn republication_timeout(last_error: Option<anyhow::Error>) -> anyhow::Error {
    let message =
        "timed out waiting for Disk Arbitration to present the unmounted target; verify with info";
    match last_error {
        Some(error) => error.context(message),
        None => anyhow::anyhow!(message),
    }
}
impl Drop for MountGuard {
    fn drop(&mut self) {
        let ctx = ptr::from_ref(&*self.sender).cast_mut().cast();
        // Stop new deliveries, then drain the serial queue before touching the
        // registrations or allowing the callback context to go out of scope.
        unsafe {
            self.session.set_dispatch_queue(None);
        }
        self.queue.exec_sync(|| {});
        unsafe {
            DAUnregisterCallback(
                &self.session,
                NonNull::new(appeared as *mut c_void).unwrap(),
                ctx,
            );
            DAUnregisterCallback(
                &self.session,
                NonNull::new(deny_mount as *mut c_void).unwrap(),
                ptr::null_mut(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::{path::Path, process::Command};

    #[test]
    fn timeout_keeps_last_discovery_failure() {
        let error = republication_timeout(Some(anyhow::anyhow!("could not find disk8")));
        let message = format!("{error:#}");
        assert!(message.contains("timed out") && message.contains("could not find disk8"));
    }

    #[derive(Deserialize)]
    struct Attached {
        #[serde(rename = "system-entities")]
        entities: Vec<Entity>,
    }
    #[derive(Deserialize)]
    struct Entity {
        #[serde(rename = "dev-entry")]
        path: String,
    }

    struct Image(String);
    impl Drop for Image {
        fn drop(&mut self) {
            let _ = Command::new("/usr/bin/hdiutil")
                .args(["detach", &self.0])
                .output();
        }
    }

    #[test]
    #[ignore = "attaches and detaches a disposable HFS+ disk image"]
    fn veto_and_pinned_unmount_on_disposable_image() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let image = tmp.path().join("fixture.dmg");
        let make = Command::new("/usr/bin/hdiutil")
            .args([
                "create",
                "-size",
                "16m",
                "-fs",
                "HFS+",
                "-layout",
                "NONE",
                "-volname",
                "RTLMountTest",
            ])
            .arg(&image)
            .output()?;
        ensure!(
            make.status.success(),
            "hdiutil create: {}",
            String::from_utf8_lossy(&make.stderr)
        );
        let attach = Command::new("/usr/bin/hdiutil")
            .args(["attach", "-nomount", "-plist"])
            .arg(image)
            .output()?;
        ensure!(attach.status.success(), "hdiutil attach failed");
        let result: Attached = plist::from_reader(std::io::Cursor::new(attach.stdout))?;
        let target = Image(
            result
                .entities
                .into_iter()
                .next()
                .context("missing test disk")?
                .path,
        );
        let bsd = Path::new(&target.0)
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid disk image path")?;
        let guard = MountGuard::register(bsd)?;
        assert_eq!(
            guard.receiver.recv_timeout(Duration::from_secs(10))?,
            guard.original_media
        );
        let attempt = disk::diskutil(&["mount", &target.0]);
        ensure!(
            attempt.is_err(),
            "Disk Arbitration allowed the protected mount"
        );
        let generation = guard.original_media;
        drop(guard);
        disk::diskutil(&["mount", &target.0]).context("mount after guard release")?;
        #[derive(Deserialize)]
        struct Info {
            #[serde(rename = "MountPoint")]
            mount: Option<String>,
        }
        let is_mounted = || -> Result<bool> {
            let info: Info = plist::from_bytes(&disk::diskutil(&["info", "-plist", &target.0])?)?;
            Ok(info.mount.is_some_and(|path| !path.is_empty()))
        };
        ensure!(is_mounted()?, "test image failed to mount");
        let error = unmount_whole(bsd, generation.wrapping_add(1)).unwrap_err();
        ensure!(error.to_string().contains("identity changed"), "{error:#}");
        ensure!(
            is_mounted()?,
            "generation mismatch unmounted the test image"
        );
        unmount_whole(bsd, generation)?;
        ensure!(!is_mounted()?, "pinned unmount left the test image mounted");
        let error = disk::mount_whole(bsd, generation.wrapping_add(1)).unwrap_err();
        ensure!(error.to_string().contains("identity changed"), "{error:#}");
        ensure!(!is_mounted()?, "generation mismatch mounted the test image");
        disk::mount_whole(bsd, generation)?;
        ensure!(is_mounted()?, "pinned mount left the test image unmounted");
        Ok(())
    }
}
