# rtl9210-util

Read NVMe SSD health data from Realtek RTL9210 USB enclosures (`0bda:9210`) on macOS. Built with Rust and [objc2-io-usb-host](https://docs.rs/objc2-io-usb-host/); the read-only USB BOT transport sequence is based on [rtl9210-health-monitor](https://github.com/RazeBerry/rtl9210-health-monitor).

> **macOS only.** This tool relies on macOS I/O Kit, Disk Arbitration, `IOUSBHostDevice`, `diskutil`, and `tmutil` to temporarily capture the USB device and restore storage mounts.

## Requirements

- **OS:** macOS (Apple Silicon or Intel)
- **Toolchain:** Rust 1.89 or newer (Rust 2024 edition) and Xcode Command Line Tools
- **Hardware:** A Realtek RTL9210 USB-to-NVMe enclosure (`idVendor=0x0bda`, `idProduct=0x9210`) exposing a USB Mass Storage BOT interface (`bInterfaceClass=8`, `bInterfaceProtocol=0x50`)
- **Privileges:** `list` and `info` run unprivileged; `health` runs as your normal user and elevates a short-lived helper via `sudo` to perform USB device capture

## Build & Install

```sh
cargo build --release --locked
./target/release/rtl9210-util list
./target/release/rtl9210-util info disk8
./target/release/rtl9210-util health disk8
```

Or install directly into Cargo's bin directory:

```sh
cargo install --path . --locked
```

## Commands

| Command | Description |
|---|---|
| `list` | Lists each attached `0bda:9210` enclosure that exposes an external physical disk, along with capacity, mount points, and a stable selector if available. |
| `info [DEVICE]` | Prints macOS-reported media info, USB bridge revision and serial number, partitions, and mount points. Does not require administrator privileges or unmounting. |
| `health [DEVICE]` | Reads NVMe Identify Controller, SMART/Health (`02h`), and Error Information (`01h`) log pages from an unmounted disk. Use `--unmount` to unmount before capture and `--remount` to remount afterward. |

All three commands accept `--json` for machine-readable output on `stdout`.

## Selecting a Device

`info` and `health` accept `diskN`, `/dev/diskN`, or `usb:SERIAL`. If only one RTL9210 disk is attached, the device argument may be omitted. When selecting by disk number or auto-selection, `rtl9210-util` prints a copyable command using the stable `usb:SERIAL` selector to `stderr`. If the USB serial is missing or duplicated across attached enclosures, it explains why and still allows explicit selection by disk number.

`usb:SERIAL` identifies the USB enclosure itself. To verify that a specific SSD is installed inside the enclosure before reading health logs, pass `--expect-nvme-serial SERIAL` to check the serial number returned by NVMe Identify Controller.

```sh
rtl9210-util list --json
rtl9210-util info usb:EXAMPLE
rtl9210-util health usb:EXAMPLE --json
rtl9210-util health usb:EXAMPLE --unmount --yes --json
rtl9210-util health disk8 --save ./snapshot
```

## Capture, Unmounting & Remounting

Run `health` as a normal user (do not invoke the CLI directly with `sudo`; it spawns an internal `capture-worker` via `/usr/bin/sudo` when needed, or prompts with an `osascript` dialog if `stdin` is not a terminal).

By default, `health` expects the target disk to already be unmounted: if any volumes are mounted, it lists the mount points along with the exact `diskutil unmountDisk` command and exits before requesting administrator privileges. Unmount manually while leaving the enclosure connected, then run `health` again—or pass `--unmount`.

| Flags | Before capture | After capture (including on USB read failure) |
|---|---|---|
| *(none)* | Must already be unmounted | Remains unmounted |
| `--unmount` | Unmounts after confirmation | Remains unmounted |
| `--remount` | Must already be unmounted | Requests whole-disk mount |
| `--unmount --remount` | Unmounts after confirmation | Restores originally mounted single-store APFS volumes; if already unmounted at start, requests whole-disk mount |

- `--yes` skips the interactive `HEALTH` confirmation prompt when `--unmount` needs to take volumes offline.
- During capture, the worker registers a targeted Disk Arbitration mount-approval veto matching only the target storage device path. After releasing USB capture, it waits for the disk and its volumes to republish before dropping the veto.
- When `--remount` is requested, it remounts after republication and verifies the original volumes, mount paths, and mount flags (including read-only, `noexec`, and ownership options). If verification times out, the command returns an error and you can inspect the actual state with `info`.
- **Safety checks before unmounting:** `health` refuses to proceed if Time Machine is running (`tmutil status`), if the disk contains AppleRAID members or CoreStorage physical volumes, if it belongs to a multi-store APFS container, if a single USB bridge exposes multiple whole disks, or if existing APFS mount flags cannot be faithfully restored.
- **Explicit remount requirements:** Remounting requires partition or filesystem UUIDs on the disk. When starting from an already-unmounted disk with `--remount`, a single whole-disk mount request is issued; the command fails if no volumes mount, and reports any remaining unmounted volumes (which may include hidden volumes).
- **Cancellation:** On `SIGINT`, `SIGTERM`, or `SIGHUP`, the worker stops issuing further USB transfers between commands/retries and still proceeds with device release and any requested remount.

## Output & Snapshots (`--save`)

- **JSON output (`--json`):** Emits structured JSON on `stdout`. 128-bit SMART counters are formatted as decimal strings; `data_units_read` and `data_units_written` are in units of 512,000 bytes. Unreported temperatures are `null`. Unrecognized warning bits, status codes, and non-zero bytes in undefined log regions are preserved with their byte offsets and raw values; all-zero error slots are omitted.
- **Snapshots (`--save DIRECTORY`):** Requires a non-existent directory path on a filesystem other than the target disk. Saves:
  - `identify_controller.bin`
  - `smart_health_log.bin`
  - `error_info_log.bin`
  - `probe.log` (USB worker log)
  - `summary.txt` (human-readable report, when decoding succeeds)
  - `SHA256SUMS`

Raw pages are written before decoding, so even if model or firmware strings fail to decode, the raw pages, log, and checksums remain available in the output directory.

> **Privacy note:** `identify_controller.bin` and `summary.txt` contain your SSD's serial number. Review or redact sensitive identifiers before sharing snapshots publicly.

## Field Names & IDs

Health reports use NVMe specification field names prefixed with a location tag:

- `[L02:0x001] Composite Temperature`: Log Page `0x02` (SMART/Health), byte offset `0x001`
- `L01`: Log Page `0x01` (Error Information), with offsets measured from the start of the log page
- `IDCTRL`: Identify Controller data
- `.bitN`: Individual bit flags (e.g., Critical Warning bits)

Derived status descriptions always include the raw hex code. JSON output preserves flat value keys alongside a `fields` metadata map containing `id`, `name`, and `unit`.

Error log slot count is determined from Identify Controller `ELPE` (`ELPE + 1`). Because the Realtek bridge caps single reads at 512 bytes (8 slots of 64 bytes) and cannot encode a log page offset, snapshots store only the bytes actually read, and both text and JSON outputs report supported slots, read slots, and truncation status.

## Safety & Disclaimer

Capturing a USB device via `IOUSBHostDevice` (`DeviceCapture`) temporarily detaches the macOS USB mass-storage driver. While `rtl9210-util` uses read-only SCSI/NVMe commands, mount vetoes, and pre-flight topology checks, interacting directly with storage hardware carries inherent risk. Always keep backups of important data. This software is provided "as is", without warranty of any kind; see [LICENSE](LICENSE).

## References

- [objc2-io-usb-host](https://docs.rs/objc2-io-usb-host/) — Rust bindings for Apple's `IOUSBHost` framework
- [rtl9210-health-monitor](https://github.com/RazeBerry/rtl9210-health-monitor) — Read-only Realtek RTL9210 USB BOT command sequence reference
- [libnvme (`nvme-types-base.h`)](https://github.com/linux-nvme/nvme-cli/blob/master/libnvme/src/nvme/nvme-types-base.h) — NVMe SMART and Error Information log layout definitions
- [smartmontools (`scsinvme.cpp`)](https://github.com/smartmontools/smartmontools/blob/master/smartmontools/scsinvme.cpp#L359-L373) — Realtek RTL9210 512-byte error log transfer limit reference

## License

Licensed under the [MIT License](LICENSE).
