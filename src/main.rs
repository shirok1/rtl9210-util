mod automount;
mod disk;
mod health;
mod registry;
mod usb;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use disk::Device;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, IsTerminal, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Parser)]
#[command(
    version,
    about = "Read NVMe health from Realtek RTL9210 enclosures on macOS"
)]
struct Cli {
    /// Print structured output on stdout.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// List supported external disks and their stable selectors.
    List,
    /// Show the bridge, partitions, and mounted volumes without unmounting.
    Info {
        /// diskN, /dev/diskN or usb:SERIAL. Omit when exactly one disk matches.
        device: Option<String>,
    },
    /// Read NVMe health from an unmounted disk.
    Health {
        /// diskN, /dev/diskN or usb:SERIAL. Omit when exactly one disk matches.
        device: Option<String>,
        /// Unmount the disk if needed before capture.
        #[arg(long)]
        unmount: bool,
        /// Remount after capture, including failure. By default the disk stays unmounted.
        #[arg(long)]
        remount: bool,
        /// Skip confirmation when --unmount needs to take volumes offline.
        #[arg(long)]
        yes: bool,
        /// Save raw pages, summary, transport log and checksums in a new directory.
        #[arg(long, value_name = "DIRECTORY")]
        save: Option<PathBuf>,
        /// Require this SSD serial before reading its health logs.
        #[arg(long, value_name = "SERIAL")]
        expect_nvme_serial: Option<String>,
    },
    #[command(hide = true)]
    CaptureWorker,
}
#[derive(Serialize, Deserialize)]
struct Request {
    selector: Option<String>,
    target: Device,
    allow_unmount: bool,
    remount: bool,
    expected_serial: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Pages {
    #[serde(with = "serde_bytes")]
    identify: Vec<u8>,
    #[serde(with = "serde_bytes")]
    smart: Vec<u8>,
    #[serde(with = "serde_bytes")]
    errors: Vec<u8>,
}

fn stable(devices: &[Device], d: &Device) -> Option<String> {
    let serial = d.serial.as_ref()?;
    (devices
        .iter()
        .filter(|other| other.serial.as_ref() == Some(serial))
        .count()
        == 1)
        .then(|| format!("usb:{serial}"))
}
fn select<'a>(devices: &'a [Device], selector: Option<&str>) -> Result<&'a Device> {
    let candidates = devices
        .iter()
        .map(|d| d.disk.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    match selector {
        None => match devices {
            [d] => Ok(d),
            [] => bail!("no RTL9210 disk found"),
            _ => bail!("multiple RTL9210 disks; choose one: {candidates}"),
        },
        Some(s) if s.starts_with("usb:") => {
            let mut matches = devices
                .iter()
                .filter(|d| d.serial.as_deref() == Some(&s[4..]));
            let d = matches.next().context("no disk matches that USB serial")?;
            ensure!(
                matches.next().is_none(),
                "ambiguous USB serial; choose a disk from: {candidates}"
            );
            Ok(d)
        }
        Some(s) => {
            let id = s.strip_prefix("/dev/").unwrap_or(s);
            ensure!(
                id.strip_prefix("disk")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
                "expected diskN, /dev/diskN or usb:SERIAL"
            );
            devices
                .iter()
                .find(|d| d.disk == id)
                .context("selected disk is not an attached RTL9210 disk")
        }
    }
}
fn hint(devices: &[Device], d: &Device, selector: Option<&str>, cmd: &str) {
    if selector.is_some_and(|s| s.starts_with("usb:")) {
        return;
    }
    let reason = if selector.is_none() {
        "Automatically selected"
    } else {
        "Selected by disk number:"
    };
    if let Some(s) = stable(devices, d) {
        // Serial numbers can contain spaces or shell metacharacters.
        eprintln!(
            "{reason} /dev/{}. Next time, select the same enclosure with: rtl9210-util {cmd} {}",
            d.disk,
            shlex::try_quote(&s).expect("serial has no control characters")
        );
    } else {
        eprintln!(
            "{reason} /dev/{}. No unique USB serial available for a stable selector.",
            d.disk
        );
    }
}

fn finish_capture<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    match (result, cleanup) {
        (Err(e), Err(cleanup)) => Err(e.context(format!("disk cleanup also failed: {cleanup:#}"))),
        (Ok(_), Err(cleanup)) => Err(cleanup),
        (result, Ok(())) => result,
    }
}

fn worker() -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "USB capture requires administrator privileges"
    );
    let r: Request = plist::from_reader_xml(io::stdin().lock())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open("/var/run/rtl9210-util.lock")?;
    lock.try_lock()
        .context("another health capture is active")?;
    let cancelled = Arc::new(AtomicBool::new(false));
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        signal_hook::flag::register(sig, cancelled.clone())?;
    }
    disk::require_idle()?;
    let current = disk::discover()?;
    ensure!(
        select(&current, r.selector.as_deref())? == &r.target,
        "selected device or mounts changed before capture"
    );
    r.target.require_capture_topology(&current)?;
    let needs_unmount = r.target.needs_unmount(r.allow_unmount, r.remount)?;
    let bridge = registry::bridge_for_disk(&r.target.disk)?.context("USB bridge disappeared")?;
    ensure!(
        bridge.id()? == r.target.registry_id,
        "selected USB device changed"
    );
    ensure!(!cancelled.load(Ordering::Relaxed), "cancelled");
    let capture = (|| {
        if needs_unmount {
            automount::unmount_whole(&r.target.disk, r.target.media_id)?;
        }
        // Hold the same veto in both modes: only explicit restoration may mount volumes.
        let mut guard = automount::MountGuard::start(&r.target)?;
        ensure!(!cancelled.load(Ordering::Relaxed), "cancelled");
        let device = usb::Capture::open(&bridge)?;
        let read = device.read(r.expected_serial.as_deref(), &cancelled);
        let settled = guard.wait_for_republication(&r.target);
        finish_capture(read, settled)
    })();
    let restored = if r.remount {
        r.target.restore()
    } else {
        Ok(())
    };
    let pages = finish_capture(capture, restored)?;
    ensure!(!cancelled.load(Ordering::Relaxed), "cancelled");
    plist::to_writer_binary(io::stdout().lock(), &pages)?;
    Ok(())
}

fn capture(r: Request, log: Option<File>) -> Result<Pages> {
    let mut sudo = Command::new("/usr/bin/sudo");
    let askpass;
    if !io::stdin().is_terminal() {
        askpass = tempfile::tempdir()?;
        let script = askpass.path().join("askpass");
        fs::write(
            &script,
            "#!/usr/bin/osascript\ntext returned of (display dialog \"Allow RTL9210 to access the selected USB enclosure and read NVMe health?\" with title \"Administrator password\" default answer \"\" with hidden answer)\n",
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
        sudo.arg("-A").env("SUDO_ASKPASS", script);
    }
    let mut child = sudo
        .arg("--")
        .arg(std::env::current_exe()?)
        .arg("capture-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(match log {
            Some(file) => Stdio::from(file),
            None => Stdio::inherit(),
        })
        .spawn()?;
    let sent = plist::to_writer_xml(child.stdin.take().context("worker stdin")?, &r);
    let result = child.wait_with_output()?;
    ensure!(result.status.success(), "health capture failed");
    sent?;
    Ok(plist::from_reader(io::Cursor::new(result.stdout))?)
}
fn save_destination(dir: &Path, target: &Device) -> Result<PathBuf> {
    let name = dir.file_name().context("--save requires a new directory")?;
    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent)
        .with_context(|| format!("resolve --save parent {}", parent.display()))?;
    let filesystem = fs::metadata(&parent)?.dev();
    for mount in &target.mounts {
        let mounted = fs::metadata(&mount.path)
            .with_context(|| format!("check target mount {}", mount.path))?;
        ensure!(
            filesystem != mounted.dev(),
            "--save directory is on the target disk at {}; choose another filesystem",
            mount.path
        );
    }
    Ok(parent.join(name))
}

fn save_pages(dir: &Path, p: &Pages) -> Result<health::HealthReport> {
    let mut sums = String::new();
    for (name, data) in [
        ("identify_controller.bin", p.identify.as_slice()),
        ("smart_health_log.bin", &p.smart),
        ("error_info_log.bin", &p.errors),
    ] {
        fs::write(dir.join(name), data)?;
        sums.push_str(&format!("{:x}  {name}\n", Sha256::digest(data)));
    }
    sums.push_str(&format!(
        "{:x}  probe.log\n",
        Sha256::digest(fs::read(dir.join("probe.log"))?)
    ));
    let report = health::HealthReport::decode(p).with_context(|| {
        format!(
            "could not decode capture; raw pages saved to {}",
            dir.display()
        )
    });
    if let Ok(data) = &report {
        let summary = data.to_string();
        fs::write(dir.join("summary.txt"), &summary)?;
        sums.push_str(&format!(
            "{:x}  summary.txt\n",
            Sha256::digest(summary.as_bytes())
        ));
    }
    fs::write(dir.join("SHA256SUMS"), sums)?;
    report
}
fn main() -> Result<()> {
    unsafe { libc::umask(0o077) };
    let cli = Cli::parse();
    if matches!(cli.command, Action::CaptureWorker) {
        return worker();
    }
    let devices = disk::discover()?;
    match cli.command {
        Action::List => {
            if cli.json {
                let rows: Vec<_> = devices
                    .iter()
                    .map(|d| device_info(d, stable(&devices, d)))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if devices.is_empty() {
                println!("No RTL9210 disks found.");
            } else {
                for d in &devices {
                    println!(
                        "/dev/{}  {}  {} bytes  {}  {}",
                        d.disk,
                        d.media,
                        d.size,
                        stable(&devices, d)
                            .as_deref()
                            .unwrap_or("(no unique serial)"),
                        d.mounts
                            .iter()
                            .map(|m| m.path.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
        }
        Action::Info { device } => {
            let d = select(&devices, device.as_deref())?;
            hint(&devices, d, device.as_deref(), "info");
            let info = device_info(d, stable(&devices, d));
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("{}", text_report(&info));
            }
        }
        Action::Health {
            device,
            unmount,
            remount,
            yes,
            save,
            expect_nvme_serial,
        } => {
            let d = select(&devices, device.as_deref())?;
            hint(&devices, d, device.as_deref(), "health");
            ensure!(
                unsafe { libc::geteuid() } != 0,
                "start as the normal user; health requests sudo"
            );
            d.require_capture_topology(&devices)?;
            let needs_unmount = d.needs_unmount(unmount, remount)?;
            let save = save
                .as_deref()
                .map(|dir| save_destination(dir, d))
                .transpose()?;
            disk::require_idle()?;
            if needs_unmount {
                eprintln!("Will unmount /dev/{} and these volumes:", d.disk);
                for m in &d.mounts {
                    eprintln!("  {}", m.path);
                }
                if !yes {
                    ensure!(
                        io::stdin().is_terminal(),
                        "use --yes for non-interactive capture"
                    );
                    eprint!("Type HEALTH to continue: ");
                    io::stderr().flush()?;
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    ensure!(line.trim_end() == "HEALTH", "cancelled");
                }
            }
            let log = if let Some(dir) = &save {
                fs::create_dir(dir).context("--save requires a new directory")?;
                eprintln!("Capture log: {}", dir.join("probe.log").display());
                Some(File::create(dir.join("probe.log"))?)
            } else {
                None
            };
            let p = capture(
                Request {
                    selector: device,
                    target: d.clone(),
                    allow_unmount: unmount,
                    remount,
                    expected_serial: expect_nvme_serial,
                },
                log,
            )?;
            let data = match save {
                Some(dir) => save_pages(&dir, &p)?,
                None => health::HealthReport::decode(&p)?,
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&data.json())?);
            } else {
                print!("{data}");
            }
        }
        Action::CaptureWorker => unreachable!(),
    }
    Ok(())
}
fn device_info(d: &Device, selector: Option<String>) -> Value {
    json!({"disk":format!("/dev/{}",d.disk),"media":d.media,"size_bytes":d.size,"usb_id":"0bda:9210","usb_revision":d.revision.map(|x|format!("0x{x:04x}")),"usb_serial":d.serial,"stable_selector":selector,"partitions":d.partitions,"mounts":d.mounts.iter().map(|m|&m.path).collect::<Vec<_>>()})
}
fn text_report(data: &Value) -> String {
    let mut s = String::new();
    for (key, value) in data.as_object().expect("report is an object") {
        let display = match value {
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            Value::Null => "unavailable".into(),
            v => v.to_string(),
        };
        s.push_str(&format!("{}: {}\n", key.replace('_', " "), display));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn device(disk: &str, serial: Option<&str>) -> Device {
        Device {
            disk: disk.into(),
            media: "USB SSD".into(),
            size: 1,
            revision: Some(1),
            serial: serial.map(str::to_owned),
            registry_id: 42,
            media_id: 442,
            location: None,
            unsupported_member: None,
            partitions: vec![],
            apfs_volumes: vec![],
            volume_uuids: vec![],
            partition_uuids: vec!["fixture-partition".into()],
            unmounted_volumes: vec![],
            mounts: vec![],
        }
    }
    #[test]
    fn save_rejects_target_filesystem_through_an_alias_before_creating_output() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mount = temp.path().join("volume");
        fs::create_dir(&mount)?;
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&mount, &alias)?;
        let requested = alias.join("snapshot");
        let mut d = device("disk42", None);
        assert_eq!(
            save_destination(&requested, &d)?,
            mount.canonicalize()?.join("snapshot")
        );
        d.mounts.push(disk::Mount {
            path: mount.to_str().unwrap().into(),
            apfs_uuid: None,
            flags: None,
        });
        assert!(
            save_destination(&requested, &d)
                .unwrap_err()
                .to_string()
                .contains("on the target disk")
        );
        assert!(!requested.exists());
        Ok(())
    }

    #[test]
    fn only_explicit_unmount_can_take_mounted_volumes_offline() -> Result<()> {
        let mut d = device("disk42", None);
        for flags in [
            vec![],
            vec!["--yes"],
            vec!["--unmount"],
            vec!["--unmount", "--yes"],
        ] {
            let cli = Cli::try_parse_from(
                ["rtl9210-util", "health"]
                    .into_iter()
                    .chain(flags.iter().copied()),
            )?;
            let Action::Health { unmount, .. } = cli.command else {
                unreachable!()
            };
            d.mounts.clear();
            assert!(!d.needs_unmount(unmount, false)?);
            d.mounts.push(disk::Mount {
                path: "/Volumes/Test".into(),
                apfs_uuid: Some("test-uuid".into()),
                flags: Some(0),
            });
            if flags.contains(&"--unmount") {
                assert!(d.needs_unmount(unmount, false)?);
            } else {
                let error = d.needs_unmount(unmount, false).unwrap_err().to_string();
                assert!(
                    error.contains("/Volumes/Test")
                        && error.contains("diskutil unmountDisk /dev/disk42")
                );
            }
            d.mounts[0].apfs_uuid = None;
            assert!(d.needs_unmount(unmount, true).is_err());
        }
        Ok(())
    }
    #[test]
    fn remount_requires_its_own_flag() -> Result<()> {
        for (flags, expected) in [
            (vec![], (false, false)),
            (vec!["--unmount", "--yes"], (true, false)),
            (vec!["--remount"], (false, true)),
            (vec!["--unmount", "--remount"], (true, true)),
        ] {
            let cli = Cli::try_parse_from(["rtl9210-util", "health"].into_iter().chain(flags))?;
            let Action::Health {
                unmount, remount, ..
            } = cli.command
            else {
                unreachable!()
            };
            assert_eq!((unmount, remount), expected);
        }
        Ok(())
    }
    #[test]
    fn capture_rejects_two_whole_disks_on_one_bridge() {
        let mut devices = [device("disk8", None), device("disk9", None)];
        for disk in &devices {
            let message = disk
                .require_capture_topology(&devices)
                .unwrap_err()
                .to_string();
            assert!(message.contains("disk8, disk9"));
        }
        devices[1].registry_id += 1;
        assert!(
            devices
                .iter()
                .all(|d| d.require_capture_topology(&devices).is_ok())
        );
    }
    #[test]
    fn selectors_identify_the_same_disk() {
        let one = [device("disk8", Some("example A"))];
        let unique = stable(&one, &one[0]).unwrap();
        for input in [
            None,
            Some("disk8"),
            Some("/dev/disk8"),
            Some(unique.as_str()),
        ] {
            assert_eq!(select(&one, input).unwrap(), &one[0]);
        }
        assert!(select(&one, Some("disk8s1")).is_err());
        let two = [one[0].clone(), device("disk18", Some("example B"))];
        assert!(select(&two, None).is_err());
        assert_eq!(select(&two, Some("usb:example B")).unwrap(), &two[1]);
        assert!(select(&[], None).is_err());
    }
    #[test]
    fn duplicate_and_missing_serials_offer_no_stable_selector() {
        let devices = [
            device("disk8", Some("shared")),
            device("disk18", Some("shared")),
            device("disk2", None),
        ];
        assert!(devices.iter().all(|d| stable(&devices, d).is_none()));
        assert!(select(&devices, Some("usb:shared")).is_err());
        assert_eq!(select(&devices, Some("disk18")).unwrap(), &devices[1]);
    }
    #[test]
    fn snapshot_retains_raw_pages_when_identify_cannot_be_decoded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = Pages {
            identify: vec![0; 4096],
            smart: vec![1; 512],
            errors: vec![2; 64],
        };
        fs::write(dir.path().join("probe.log"), "test")?;
        let error = save_pages(dir.path(), &p)
            .err()
            .expect("blank model must fail")
            .to_string();
        assert!(error.contains(dir.path().to_str().unwrap()));
        for (name, data) in [
            ("identify_controller.bin", p.identify),
            ("smart_health_log.bin", p.smart),
            ("error_info_log.bin", p.errors),
        ] {
            assert_eq!(fs::read(dir.path().join(name))?, data);
        }
        assert!(!dir.path().join("summary.txt").exists());
        assert_eq!(
            fs::read_to_string(dir.path().join("SHA256SUMS"))?
                .lines()
                .count(),
            4
        );
        Ok(())
    }
    #[test]
    fn snapshot_has_full_width_counters_and_valid_hashes() -> Result<()> {
        let mut pages = Pages {
            identify: vec![0; 4096],
            smart: vec![0; 512],
            errors: vec![0; 512],
        };
        pages.identify[262] = 7;
        pages.identify[24..29].copy_from_slice(b"Model");
        pages.identify[64..66].copy_from_slice(b"FW");
        pages.smart[32..48].copy_from_slice(&u128::MAX.to_le_bytes());
        let mut frame = Vec::new();
        plist::to_writer_binary(&mut frame, &pages)?;
        let wire = plist::Value::from_reader(io::Cursor::new(&frame))?;
        assert_eq!(
            wire.as_dictionary().unwrap()["identify"].as_data(),
            Some(pages.identify.as_slice())
        );
        let pages: Pages = plist::from_reader(io::Cursor::new(frame))?;
        let data = health::HealthReport::decode(&pages)?;
        assert_eq!(data.json()["data_units_read"], u128::MAX.to_string());
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("probe.log"), "test")?;
        save_pages(dir.path(), &pages)?;
        let sums = fs::read_to_string(dir.path().join("SHA256SUMS"))?;
        assert_eq!(sums.lines().count(), 5);
        for line in sums.lines() {
            let (hash, name) = line.split_once("  ").unwrap();
            assert_eq!(
                hash,
                format!("{:x}", Sha256::digest(fs::read(dir.path().join(name))?))
            );
        }
        Ok(())
    }
}
