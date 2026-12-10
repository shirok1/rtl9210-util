use crate::registry;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{io::Cursor, process::Command, thread, time::Duration};
pub fn diskutil(args: &[impl AsRef<str>]) -> Result<Vec<u8>> {
    let args: Vec<_> = args.iter().map(AsRef::as_ref).collect();
    let output = Command::new("/usr/sbin/diskutil").args(&args).output()?;
    if !output.status.success() {
        bail!(
            "{}",
            format_diskutil_error(&args, &output.stdout, &output.stderr, output.status)
        );
    }
    Ok(output.stdout)
}

fn format_diskutil_error(
    args: &[&str],
    stdout: &[u8],
    stderr: &[u8],
    status: impl std::fmt::Display,
) -> String {
    let reason = diskutil_failure(stdout, stderr).unwrap_or_else(|| status.to_string());
    format!("diskutil {} failed: {reason}", args.join(" "))
}

fn diskutil_failure(stdout: &[u8], stderr: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Failure {
        #[serde(rename = "ErrorMessage")]
        message: String,
    }
    plist::from_bytes::<Failure>(stdout)
        .ok()
        .map(|e| e.message)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            [stderr, stdout]
                .into_iter()
                .map(String::from_utf8_lossy)
                .find(|text| !text.trim().is_empty())
                .map(|text| text.trim().to_owned())
        })
}

pub fn mount_whole(bsd: &str, media_id: u64) -> Result<()> {
    let _pin = registry::pin_whole_media(bsd, media_id)?;
    diskutil(&["mountDisk", bsd])?;
    Ok(())
}
fn query<T: serde::de::DeserializeOwned>(args: &[&str]) -> Result<T> {
    Ok(plist::from_reader(Cursor::new(diskutil(args)?))?)
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Listing {
    all_disks_and_partitions: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Node {
    content: Option<String>,
    device_identifier: String,
    #[serde(default)]
    partitions: Vec<Node>,
    #[serde(default, rename = "APFSPhysicalStores")]
    stores: Vec<Node>,
    #[serde(default, rename = "APFSVolumes")]
    volumes: Vec<Node>,
    #[serde(rename = "VolumeUUID")]
    uuid: Option<String>,
    #[serde(rename = "DiskUUID")]
    disk_uuid: Option<String>,
    mount_point: Option<String>,
    #[serde(default)]
    mounted_snapshots: Vec<Snapshot>,
}
impl Listing {
    fn apfs_containers_for<'a>(&'a self, disk: &'a Node) -> impl Iterator<Item = &'a Node> {
        self.all_disks_and_partitions
            .iter()
            .filter(move |container| {
                container.stores.iter().any(|store| {
                    std::iter::once(disk)
                        .chain(&disk.partitions)
                        .any(|part| part.device_identifier == store.device_identifier)
                })
            })
    }
    fn capture_blocker(&self, disk: &Node) -> Option<String> {
        disk.unsupported_member().or_else(|| {
            let shared = self
                .apfs_containers_for(disk)
                .find(|c| c.stores.len() > 1)?;
            let stores = shared
                .stores
                .iter()
                .map(|s| s.device_identifier.as_str())
                .collect::<Vec<_>>();
            Some(format!(
                "APFS container {} spans physical stores {}",
                shared.device_identifier,
                stores.join(", ")
            ))
        })
    }
}
impl Node {
    fn unsupported_member(&self) -> Option<String> {
        let is_raid = self.content.as_deref().is_some_and(|content| {
            [
                "Apple_RAID",
                "Apple_RAID_Offline",
                "52414944-0000-11AA-AA11-00306543ECAC",
                "52414944-5F4F-11AA-AA11-00306543ECAC",
            ]
            .iter()
            .any(|kind| content.eq_ignore_ascii_case(kind))
        });
        if is_raid {
            Some(format!("{} is an AppleRAID member", self.device_identifier))
        } else if self.content.as_deref().is_some_and(|kind| {
            kind.eq_ignore_ascii_case("Apple_CoreStorage")
                || kind.eq_ignore_ascii_case("53746F72-6167-11AA-AA11-00306543ECAC")
        }) {
            Some(format!(
                "{} is a CoreStorage physical volume",
                self.device_identifier
            ))
        } else {
            self.partitions.iter().find_map(Node::unsupported_member)
        }
    }
}
#[derive(Deserialize)]
struct Snapshot {
    #[serde(rename = "SnapshotMountPoint")]
    mount: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Media {
    whole_disk: bool,
    bus_protocol: Option<String>,
    media_name: String,
    #[serde(rename = "IOKitSize")]
    size: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
pub struct Mount {
    pub path: String,
    pub apfs_uuid: Option<String>,
    pub flags: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
pub struct Device {
    pub disk: String,
    pub media: String,
    pub size: u64,
    pub revision: Option<u16>,
    pub serial: Option<String>,
    pub registry_id: u64,
    pub media_id: u64,
    pub location: Option<i64>,
    pub partitions: Vec<String>,
    pub unsupported_member: Option<String>,
    pub mounts: Vec<Mount>,
    pub apfs_volumes: Vec<String>,
    pub volume_uuids: Vec<String>,
    pub partition_uuids: Vec<String>,
    pub unmounted_volumes: Vec<String>,
}

pub fn discover() -> Result<Vec<Device>> {
    let external: Listing = query(&["list", "-plist", "external", "physical"])?;
    let topology: Listing = query(&["list", "-plist"])?;
    let mut devices = Vec::new();
    for node in external.all_disks_and_partitions {
        let id = &node.device_identifier;
        let whole = registry::media_entry(id)?;
        let Some(bridge) = registry::bridge_for_media(&whole)? else {
            continue;
        };
        let media: Media = query(&["info", "-plist", id])?;
        ensure!(
            media.whole_disk && media.bus_protocol.as_deref() == Some("USB"),
            "unexpected disk type for {id}"
        );
        let partitions: Vec<_> = node
            .partitions
            .iter()
            .map(|p| p.device_identifier.clone())
            .collect();
        let mut mounts = Vec::new();
        let mut apfs_volumes = Vec::new();
        let mut volume_uuids = Vec::new();
        let mut partition_uuids = Vec::new();
        let mut unmounted_volumes = Vec::new();
        for p in std::iter::once(&node).chain(&node.partitions) {
            volume_uuids.extend(p.uuid.iter().cloned());
            partition_uuids.extend(p.disk_uuid.iter().cloned());
            if p.uuid.is_some() && p.mount_point.is_none() {
                unmounted_volumes.push(p.device_identifier.clone());
            }
            if let Some(path) = &p.mount_point {
                mounts.push(Mount {
                    path: path.clone(),
                    apfs_uuid: None,
                    flags: None,
                });
            }
        }
        for container in topology.apfs_containers_for(&node) {
            for v in &container.volumes {
                apfs_volumes.push(v.device_identifier.clone());
                volume_uuids.extend(v.uuid.iter().cloned());
                if let Some(path) = &v.mount_point {
                    let uuid = if container.stores.len() == 1 {
                        v.uuid.clone()
                    } else {
                        None
                    };
                    let flags = if let Some(uuid) = &uuid {
                        let info: VolumeInfo = query(&["info", "-plist", &v.device_identifier])?;
                        ensure!(
                            &info.uuid == uuid && info.mount.as_ref() == Some(path),
                            "APFS mount changed while inspecting {}",
                            v.device_identifier
                        );
                        Some(mount_flags(path, &v.device_identifier)?)
                    } else {
                        None
                    };
                    mounts.push(Mount {
                        path: path.clone(),
                        apfs_uuid: uuid,
                        flags,
                    });
                }
                if v.mount_point.is_none() && v.mounted_snapshots.is_empty() {
                    unmounted_volumes.push(v.device_identifier.clone());
                }
                for snapshot in &v.mounted_snapshots {
                    mounts.push(Mount {
                        path: snapshot.mount.clone(),
                        apfs_uuid: None,
                        flags: None,
                    });
                }
            }
        }
        mounts.sort_by(|a, b| a.path.cmp(&b.path));
        volume_uuids.sort();
        partition_uuids.sort();
        unmounted_volumes.sort();
        devices.push(Device {
            disk: id.clone(),
            media: media.media_name,
            size: media.size,
            revision: bridge.number("bcdDevice"),
            serial: bridge.serial(),
            registry_id: bridge.id()?,
            media_id: whole.id()?,
            location: bridge.location(),
            unsupported_member: topology.capture_blocker(&node),
            partitions,
            apfs_volumes,
            volume_uuids,
            partition_uuids,
            unmounted_volumes,
            mounts,
        });
    }
    Ok(devices)
}
impl Device {
    pub fn require_capture_topology(&self, devices: &[Device]) -> Result<()> {
        if let Some(member) = &self.unsupported_member {
            bail!("refusing USB capture: {member}");
        }
        let disks: Vec<_> = devices
            .iter()
            .filter(|device| device.registry_id == self.registry_id)
            .map(|device| device.disk.as_str())
            .collect();
        ensure!(
            disks == [self.disk.as_str()],
            "USB capture requires exactly one whole disk on the selected bridge; found {}",
            disks.join(", ")
        );
        Ok(())
    }

    pub fn needs_unmount(&self, allow_unmount: bool, remount: bool) -> Result<bool> {
        ensure!(
            !remount || self.has_medium_identity(),
            "--remount requires a persistent partition or filesystem UUID to identify the disk after USB release"
        );
        if self.mounts.is_empty() {
            return Ok(false);
        }
        if !allow_unmount {
            let paths = self
                .mounts
                .iter()
                .map(|m| m.path.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "/dev/{0} still has mounted volumes: {paths}\nUnmount the whole disk with `diskutil unmountDisk /dev/{0}`, then retry health. Use --unmount for automatic unmount.",
                self.disk
            );
        }
        ensure!(
            !remount || self.mounts.iter().all(|m| m.apfs_uuid.is_some()),
            "--remount can only restore single-store APFS volumes; unmount the disk manually"
        );
        if remount {
            for mount in &self.mounts {
                mount.restorable_flags()?;
            }
        }
        Ok(true)
    }
    fn has_medium_identity(&self) -> bool {
        self.partition_uuids
            .iter()
            .chain(&self.volume_uuids)
            .any(|uuid| !uuid.is_empty() && uuid.bytes().any(|c| c != b'0' && c != b'-'))
    }

    // Passive observation may follow bare media at the same bridge after capture.
    pub fn matches_republication(&self, other: &Self) -> bool {
        self.size == other.size
            && self.media == other.media
            && self.serial == other.serial
            && self.revision == other.revision
            && self.volume_uuids == other.volume_uuids
            && self.partition_uuids == other.partition_uuids
            && (self.registry_id == other.registry_id
                || (self.location.is_some() && self.location == other.location))
    }
    fn matches_restoration(&self, candidate: &Device) -> bool {
        self.matches_republication(candidate)
            && (self.media_id == candidate.media_id || self.has_medium_identity())
    }

    fn restore_target(&self) -> Result<Device> {
        let devices = discover()?;
        let mut candidates = devices.iter().filter(|d| self.matches_restoration(d));
        let current = candidates
            .next()
            .context("could not identify the original target medium")?;
        ensure!(
            candidates.next().is_none(),
            "ambiguous target after USB release"
        );
        current.require_capture_topology(&devices)?;
        Ok(current.clone())
    }

    pub fn restore(&self) -> Result<()> {
        if self.mounts.is_empty() {
            let report = restore_whole(|| self.restore_target(), mount_whole)?;
            eprintln!("{report}");
            return Ok(());
        }
        wait_for_restore(|| self.restore_mounts(&self.restore_target()?))
    }

    fn restore_mounts(&self, current: &Device) -> Result<()> {
        let missing = missing_mounts(&self.mounts, &current.mounts)?;
        if missing.is_empty() {
            return Ok(());
        }
        for mount in missing {
            let uuid = mount
                .apfs_uuid
                .as_deref()
                .context("missing APFS volume UUID")?;
            let info: VolumeInfo = query(&["info", "-plist", uuid])?;
            ensure!(
                info.uuid == uuid
                    && matches!(info.stores.as_slice(),[store] if current.partitions.contains(&store.id) || current.disk==store.id),
                "APFS UUID or physical store changed"
            );
            if let Some(path) = info.mount.as_deref().filter(|p| !p.is_empty()) {
                ensure!(
                    path == mount.path,
                    "volume already mounted at {path}, expected {}",
                    mount.path
                );
                continue;
            }
            let path = std::path::Path::new(&mount.path);
            let explicit_path = path.is_dir();
            if !explicit_path {
                // Disk Arbitration normally removes /Volumes/<name> after unmounting.
                ensure!(
                    is_system_mount_path(path, &info.name),
                    "original mount directory {} is unavailable",
                    mount.path
                );
            }
            let args = mount.restore_args(uuid, explicit_path)?;
            diskutil(&args)?;
        }
        bail!("waiting for the original mounts to reappear")
    }

    fn whole_mount_report(&self) -> Result<String> {
        let remaining = self.unmounted_volumes.join(", ");
        ensure!(
            !self.mounts.is_empty(),
            "no mounted volumes on /dev/{} after mountDisk; unmounted volumes: {}",
            self.disk,
            if remaining.is_empty() {
                "none reported (disk may be unformatted)"
            } else {
                &remaining
            }
        );
        let paths = self
            .mounts
            .iter()
            .map(|mount| mount.path.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        if remaining.is_empty() {
            Ok(format!("Mounted on /dev/{}: {paths}", self.disk))
        } else {
            Ok(format!(
                "Mounted on /dev/{}: {paths}; volumes still unmounted: {remaining}",
                self.disk
            ))
        }
    }
}

fn wait_for_restore<T>(mut poll: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 1..30 {
        if let Ok(value) = poll() {
            return Ok(value);
        }
        thread::sleep(Duration::from_secs(1));
    }
    poll().context("could not verify restored mounts; inspect the disk in Disk Utility")
}

fn restore_whole(
    mut target: impl FnMut() -> Result<Device>,
    request: impl FnOnce(&str, u64) -> Result<()>,
) -> Result<String> {
    let before = wait_for_restore(&mut target)?;
    let result = request(&before.disk, before.media_id);
    let mut verify = || {
        let observed = target()?;
        ensure!(
            observed.media_id == before.media_id,
            "target changed after mountDisk"
        );
        observed.whole_mount_report()
    };
    if let Err(error) = result {
        // A failed mountDisk may still have mounted some volumes.
        let state = verify().unwrap_or_else(|observed| format!("{observed:#}"));
        return Err(error).context(state);
    }
    wait_for_restore(verify)
}

fn is_system_mount_path(path: &std::path::Path, volume_name: &str) -> bool {
    if path.parent() != Some(std::path::Path::new("/Volumes")) {
        return false;
    }
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    name == volume_name
        || name
            .strip_prefix(volume_name)
            .and_then(|s| s.strip_prefix(' '))
            .is_some_and(|suffix| {
                !suffix.is_empty()
                    && !suffix.starts_with('0')
                    && suffix.bytes().all(|b| b.is_ascii_digit())
            })
}
fn mount_flags(path: &str, bsd: &str) -> Result<u32> {
    use std::ffi::{CStr, CString};
    let path = CString::new(path)?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("read APFS mount flags");
    }
    // statfs writes both device and mount path as NUL-terminated names on success.
    let stat = unsafe { stat.assume_init() };
    let source = unsafe { CStr::from_ptr(stat.f_mntfromname.as_ptr()) };
    let mounted_at = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) };
    ensure!(
        source.to_bytes() == format!("/dev/{bsd}").as_bytes() && mounted_at == path.as_c_str(),
        "APFS mount changed while reading flags for {bsd}"
    );
    Ok(stat.f_flags)
}

const MOUNT_OPTIONS: &[(i32, &str)] = &[
    (libc::MNT_NOEXEC, "noexec"),
    (libc::MNT_NOSUID, "nosuid"),
    (libc::MNT_NODEV, "nodev"),
    (libc::MNT_DONTBROWSE, "nobrowse"),
    (libc::MNT_NOATIME, "noatime"),
];

impl Mount {
    fn restorable_flags(&self) -> Result<u32> {
        let flags = self.flags.context("unknown original APFS mount flags")?;
        // Darwin sys/mount.h identifies these as media/filesystem properties.
        // MNT_REMOVABLE is absent from the libc bindings.
        const MNT_REMOVABLE: i32 = 0x200;
        const PROPERTIES: i32 = libc::MNT_LOCAL
            | libc::MNT_JOURNALED
            | libc::MNT_DOVOLFS
            | libc::MNT_CPROTECT
            | libc::MNT_MULTILABEL
            | MNT_REMOVABLE;
        let mut supported = PROPERTIES | libc::MNT_RDONLY | libc::MNT_IGNORE_OWNERSHIP;
        for &(flag, _) in MOUNT_OPTIONS {
            supported |= flag;
        }
        let unknown = flags & !(supported as u32);
        ensure!(
            unknown == 0,
            "cannot restore APFS mount flags {unknown:#x} at {}",
            self.path
        );
        Ok(flags)
    }

    fn restore_args(&self, uuid: &str, explicit_path: bool) -> Result<Vec<String>> {
        let flags = self.restorable_flags()?;
        let mut args = vec!["mount".into()];
        if flags & libc::MNT_RDONLY as u32 != 0 {
            args.push("readOnly".into());
        }
        let mut options: Vec<_> = MOUNT_OPTIONS
            .iter()
            .filter(|(flag, _)| flags & *flag as u32 != 0)
            .map(|(_, name)| *name)
            .collect();
        options.push(if flags & libc::MNT_IGNORE_OWNERSHIP as u32 != 0 {
            "noowners"
        } else {
            "owners"
        });
        args.extend(["-mountOptions".into(), options.join(",")]);
        if explicit_path {
            args.extend(["-mountPoint".into(), self.path.clone()]);
        }
        args.push(uuid.into());
        Ok(args)
    }
}

fn missing_mounts<'a>(original: &'a [Mount], current: &[Mount]) -> Result<Vec<&'a Mount>> {
    for mount in current {
        ensure!(
            original.contains(mount),
            "unexpected mounted volume at {}",
            mount.path
        );
    }
    Ok(original.iter().filter(|m| !current.contains(m)).collect())
}

#[derive(Deserialize)]
struct VolumeInfo {
    #[serde(rename = "APFSPhysicalStores")]
    stores: Vec<Store>,
    #[serde(rename = "VolumeUUID")]
    uuid: String,
    #[serde(rename = "VolumeName")]
    name: String,
    #[serde(rename = "MountPoint")]
    mount: Option<String>,
}
#[derive(Deserialize)]
struct Store {
    #[serde(rename = "APFSPhysicalStore")]
    id: String,
}
pub fn require_idle() -> Result<()> {
    let o = Command::new("/usr/bin/tmutil").arg("status").output()?;
    let status = std::str::from_utf8(&o.stdout)?;
    ensure!(
        o.status.success()
            && status
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once('=')?;
                    (k.trim() == "Running").then(|| v.trim().trim_end_matches(';'))
                })
                .context("unknown Time Machine state")?
                == "0",
        "Time Machine must be idle"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restoration_needs_an_on_disk_id_after_republication() {
        let mut initial = crate::tests::device("disk8", Some("enclosure"));
        initial.partition_uuids.clear();
        initial.location = Some(8);
        let mut observed = initial.clone();
        observed.disk = "disk10".into();
        observed.media_id += 1;
        assert!(initial.matches_republication(&observed));
        assert!(!initial.matches_restoration(&observed));
        assert!(!initial.needs_unmount(false, false).unwrap());
        assert!(initial.needs_unmount(false, true).is_err());

        initial.partition_uuids.push("unique-partition".into());
        assert!(!initial.matches_restoration(&observed));
        observed
            .partition_uuids
            .clone_from(&initial.partition_uuids);
        observed.registry_id += 1;
        assert!(initial.matches_restoration(&observed));
        assert!(!initial.needs_unmount(false, true).unwrap());
    }

    #[test]
    fn whole_mount_request_runs_once_even_when_partially_mounted() -> Result<()> {
        let mut disk = crate::tests::device("disk8", None);
        disk.unmounted_volumes = vec!["disk8s1".into()];
        assert!(
            disk.whole_mount_report()
                .unwrap_err()
                .to_string()
                .contains("disk8s1")
        );
        disk.mounts.push(Mount {
            path: "/Volumes/Data".into(),
            apfs_uuid: None,
            flags: None,
        });
        let mut requests = 0;
        let mut inspections = 0;
        let report = restore_whole(
            || {
                inspections += 1;
                Ok(disk.clone())
            },
            |name, generation| {
                assert_eq!((name, generation), (disk.disk.as_str(), disk.media_id));
                requests += 1;
                Ok(())
            },
        )?;
        assert_eq!((requests, inspections), (1, 2));
        assert!(report.contains("/Volumes/Data") && report.contains("still unmounted: disk8s1"));
        let error =
            restore_whole(|| Ok(disk.clone()), |_, _| bail!("mount request failed")).unwrap_err();
        assert!(format!("{error:#}").contains("still unmounted: disk8s1"));
        assert!(format!("{error:#}").contains("mount request failed"));
        disk.unmounted_volumes.clear();
        assert!(!disk.whole_mount_report()?.contains("still unmounted"));
        Ok(())
    }

    #[test]
    fn diskutil_extracts_plist_and_plain_command_diagnostics() {
        let plist = br#"<plist version="1.0"><dict><key>ErrorMessage</key><string>No such disk</string></dict></plist>"#;
        assert_eq!(
            diskutil_failure(plist, b"warning").as_deref(),
            Some("No such disk")
        );
        assert_eq!(
            diskutil_failure(b"", b"volume busy\n").as_deref(),
            Some("volume busy")
        );
        assert_eq!(
            diskutil_failure(b"volume busy\n", b"").as_deref(),
            Some("volume busy")
        );
        assert_eq!(diskutil_failure(b"", b""), None);
    }
    #[test]
    fn diskutil_formats_target_and_plist_error_message() {
        let plist = br#"<plist version="1.0"><dict><key>ErrorMessage</key><string>Could not find disk: disk99999</string></dict></plist>"#;
        let error = format_diskutil_error(&["info", "-plist", "disk99999"], plist, b"", "exit 1");
        assert!(error.contains("info -plist disk99999"), "{error}");
        assert!(error.matches("disk99999").count() >= 2, "{error}");
    }

    #[test]
    #[ignore = "requires macOS DiskManagement framework via /usr/sbin/diskutil"]
    fn diskutil_reports_target_and_plist_error_message() {
        let error = diskutil(&["info", "-plist", "disk99999"])
            .unwrap_err()
            .to_string();
        assert!(error.contains("info -plist disk99999"), "{error}");
        assert!(error.matches("disk99999").count() >= 2, "{error}");
    }

    #[test]
    fn shared_apfs_container_is_rejected_before_mount_policy() -> Result<()> {
        let topology: Listing = plist::from_bytes(br#"<plist version="1.0"><dict>
          <key>AllDisksAndPartitions</key><array>
          <dict><key>DeviceIdentifier</key><string>disk8</string><key>Partitions</key><array>
          <dict><key>DeviceIdentifier</key><string>disk8s2</string></dict></array></dict>
          <dict><key>DeviceIdentifier</key><string>disk12</string><key>APFSPhysicalStores</key><array>
          <dict><key>DeviceIdentifier</key><string>disk7s2</string></dict>
          <dict><key>DeviceIdentifier</key><string>disk8s2</string></dict></array></dict>
          <dict><key>DeviceIdentifier</key><string>disk18</string></dict>
          </array></dict></plist>"#)?;
        let mut disk = crate::tests::device("disk8", None);
        disk.unsupported_member = topology.capture_blocker(&topology.all_disks_and_partitions[0]);
        let reason = disk
            .require_capture_topology(std::slice::from_ref(&disk))
            .unwrap_err()
            .to_string();
        for id in ["disk12", "disk7s2", "disk8s2"] {
            assert!(reason.contains(id));
        }
        assert!(
            topology
                .capture_blocker(&topology.all_disks_and_partitions[2])
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn mounted_logical_volume_is_unsafe_even_when_member_has_no_mount_point() -> Result<()> {
        for content in [
            "Apple_RAID",
            "Apple_RAID_Offline",
            "52414944-0000-11AA-AA11-00306543ECAC",
            "Apple_CoreStorage",
            "53746f72-6167-11aa-aa11-00306543ecac",
            "Apple_HFS",
        ] {
            let plist = format!(
                r#"<plist version="1.0"><dict><key>AllDisksAndPartitions</key><array>
                <dict><key>DeviceIdentifier</key><string>disk8</string><key>Partitions</key><array>
                <dict><key>DeviceIdentifier</key><string>disk8s1</string><key>Content</key><string>{content}</string></dict>
                </array></dict><dict><key>DeviceIdentifier</key><string>disk10</string>
                <key>MountPoint</key><string>/Volumes/Array</string></dict></array></dict></plist>"#
            );
            let listing: Listing = plist::from_bytes(plist.as_bytes())?;
            let mut disk = crate::tests::device("disk8", None);
            disk.unsupported_member = listing.all_disks_and_partitions[0].unsupported_member();
            let result = disk.require_capture_topology(std::slice::from_ref(&disk));
            if content == "Apple_HFS" {
                result?;
            } else if content == "Apple_CoreStorage" || content.starts_with("53746") {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("disk8s1 is a CoreStorage physical volume")
                );
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("disk8s1 is an AppleRAID member")
                );
            }
        }
        Ok(())
    }
    #[test]
    fn system_mount_paths_allow_numbered_name_collisions() {
        for (path, expected) in [
            ("/Volumes/Data", true),
            ("/Volumes/Data 1", true),
            ("/Volumes/Data 12", true),
            ("/Volumes/Data 01", false),
            ("/Volumes/Data 1x", false),
            ("/Volumes/Data Backup", false),
            ("/tmp/Data 1", false),
        ] {
            assert_eq!(
                is_system_mount_path(std::path::Path::new(path), "Data"),
                expected
            );
        }
    }

    #[test]
    fn mount_policy_is_preserved_or_rejected_before_unmount() {
        let mut device = crate::tests::device("disk8", None);
        device.volume_uuids.push("first".into());
        let mut mount = Mount {
            path: "/Volumes/Test".into(),
            apfs_uuid: Some("first".into()),
            flags: Some(
                (libc::MNT_RDONLY
                    | libc::MNT_DONTBROWSE
                    | libc::MNT_NOEXEC
                    | libc::MNT_NOSUID
                    | libc::MNT_NODEV
                    | libc::MNT_IGNORE_OWNERSHIP
                    | libc::MNT_NOATIME
                    | libc::MNT_LOCAL
                    | libc::MNT_JOURNALED
                    | libc::MNT_MULTILABEL) as u32,
            ),
        };
        assert_eq!(
            mount.restore_args("first", false).unwrap(),
            [
                "mount",
                "readOnly",
                "-mountOptions",
                "noexec,nosuid,nodev,nobrowse,noatime,noowners",
                "first"
            ]
        );
        device.mounts.push(mount.clone());
        assert!(device.needs_unmount(true, true).unwrap());
        mount.flags = Some(libc::MNT_QUARANTINE as u32);
        assert!(missing_mounts(&device.mounts, &[mount.clone()]).is_err());
        device.mounts = vec![mount];
        assert!(device.needs_unmount(true, false).unwrap());
        assert!(
            device
                .needs_unmount(true, true)
                .unwrap_err()
                .to_string()
                .contains("0x400")
        );
    }
    #[test]
    fn restoration_requires_the_original_volumes_paths_and_access_modes() {
        let first = Mount {
            path: "/custom/path".into(),
            apfs_uuid: Some("first".into()),
            flags: Some(libc::MNT_RDONLY as u32),
        };
        let other = Mount {
            path: "/Volumes/Other".into(),
            apfs_uuid: Some("other".into()),
            flags: Some(0),
        };
        let original = [first.clone()];
        let mut writable = first.clone();
        writable.flags = Some(0);
        assert!(missing_mounts(&original, std::slice::from_ref(&writable)).is_err());
        assert_eq!(
            first.restore_args("first", true).unwrap(),
            [
                "mount",
                "readOnly",
                "-mountOptions",
                "owners",
                "-mountPoint",
                "/custom/path",
                "first"
            ]
        );
        assert_eq!(
            first.restore_args("first", false).unwrap(),
            ["mount", "readOnly", "-mountOptions", "owners", "first"]
        );
        assert_eq!(
            writable.restore_args("first", false).unwrap(),
            ["mount", "-mountOptions", "owners", "first"]
        );
        writable.flags = None;
        assert!(writable.restore_args("first", true).is_err());
        let mut target = crate::tests::device("disk8", None);
        target.mounts.push(writable);
        assert!(target.needs_unmount(true, true).is_err());
        assert!(target.needs_unmount(true, false).unwrap());
        assert_eq!(missing_mounts(&original, &[]).unwrap(), vec![&first]);
        assert!(missing_mounts(&original, &original).unwrap().is_empty());
        assert!(missing_mounts(&original, &[first.clone(), other]).is_err());
        assert!(
            missing_mounts(
                &original,
                &[Mount {
                    path: "/Volumes/Default".into(),
                    ..first
                }]
            )
            .is_err()
        );
    }
}
