use crate::{Pages, registry::Entry};
use anyhow::{Context, Result, anyhow, ensure};
use objc2::{AnyThread, rc::Retained};
use objc2_foundation::{NSError, NSMutableData};
use objc2_io_usb_host::*;
use std::{
    ptr,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

pub struct Capture(Retained<IOUSBHostDevice>);
impl Drop for Capture {
    fn drop(&mut self) {
        unsafe { self.0.destroy() };
    }
}
struct Interface(Retained<IOUSBHostInterface>);
impl Drop for Interface {
    fn drop(&mut self) {
        unsafe { self.0.destroy() };
    }
}

fn usb_error(e: Retained<NSError>) -> anyhow::Error {
    anyhow!("{}", e.localizedDescription())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadCommand {
    Inquiry,
    Identify,
    Smart,
    Errors(u16),
}

impl ReadCommand {
    fn len(self) -> u16 {
        match self {
            Self::Inquiry => 36,
            Self::Identify => 4096,
            Self::Smart => 512,
            Self::Errors(len) => len,
        }
    }

    fn wrapper(self, tag: u32) -> [u8; 31] {
        let len = self.len();
        let mut header = [0; 31];
        header[..4].copy_from_slice(b"USBC");
        header[4..8].copy_from_slice(&tag.to_le_bytes());
        header[8..12].copy_from_slice(&u32::from(len).to_le_bytes());
        header[12] = 0x80;
        let command = match self {
            Self::Inquiry => {
                header[14] = 6;
                header[15..21].copy_from_slice(&[0x12, 0, 0, 0, len as u8, 0]);
                return header;
            }
            Self::Identify => [6, 1],
            Self::Smart => [2, 2],
            Self::Errors(_) => [2, 1],
        };
        header[14] = 16;
        header[15] = 0xe4;
        header[16..18].copy_from_slice(&len.to_le_bytes());
        header[18..20].copy_from_slice(&command);
        header
    }
}

struct Bot {
    input: Retained<IOUSBHostPipe>,
    output: Retained<IOUSBHostPipe>,
    tag: u32,
}
impl Bot {
    fn transfer(pipe: &IOUSBHostPipe, data: &NSMutableData) -> Result<()> {
        let mut n = 0;
        // Synchronous request. The owned buffer and count remain live until return.
        unsafe {
            pipe.sendIORequestWithData_bytesTransferred_completionTimeout_error(
                Some(data),
                &mut n,
                8.,
            )
        }
        .map_err(usb_error)?;
        ensure!(
            n == data.length(),
            "short USB transfer ({n}/{})",
            data.length()
        );
        Ok(())
    }
    fn read(&mut self, command: ReadCommand) -> Result<Vec<u8>> {
        self.tag += 1;
        let len = command.len();
        let header = command.wrapper(self.tag);
        Self::transfer(&self.output, &NSMutableData::with_bytes(&header))
            .context("BOT command wrapper")?;
        let data = NSMutableData::dataWithLength(len.into()).context("allocate USB data")?;
        Self::transfer(&self.input, &data).context("BOT data-in")?;
        let status = NSMutableData::dataWithLength(13).context("allocate BOT status")?;
        Self::transfer(&self.input, &status).context("BOT status transfer")?;
        validate_status(&status.to_vec(), self.tag)?;
        eprintln!("BOT tag {} completed, {} bytes", self.tag, len);
        Ok(data.to_vec())
    }
}
// Realtek Get Log Page may return stale bytes beyond 512 and cannot encode a log offset.
fn error_log_read_len(elpe: u8) -> u16 {
    (crate::health::supported_error_slots(elpe) * crate::health::ERROR_ENTRY_BYTES).min(512)
}

fn validate_status(bytes: &[u8], tag: u32) -> Result<()> {
    ensure!(
        bytes.len() == 13
            && &bytes[..4] == b"USBS"
            && bytes[4..8] == tag.to_le_bytes()
            && bytes[8..] == [0; 5],
        "invalid BOT status, tag, or residue"
    );
    Ok(())
}
pub fn field(bytes: &[u8]) -> Result<String> {
    let s = std::str::from_utf8(bytes)?.trim_matches([' ', '\0']);
    ensure!(
        !s.is_empty() && s.bytes().all(|c| c.is_ascii_graphic() || c == b' '),
        "invalid Identify Controller string"
    );
    Ok(s.into())
}

impl Capture {
    pub fn open(service: &Entry) -> Result<Self> {
        // The registry entries outlive initialization. nil queue selects the framework queue.
        let mut error = None;
        let device = unsafe {
            IOUSBHostDevice::initWithIOService_options_queue_error_interestHandler(
                IOUSBHostDevice::alloc(),
                service.as_raw(),
                IOUSBHostObjectInitOptions::DeviceCapture,
                None,
                Some(&mut error),
                ptr::null_mut(),
            )
        }
        .ok_or_else(|| {
            error
                .map(usb_error)
                .unwrap_or_else(|| anyhow!("IOUSBHost returned nil without NSError"))
        })
        .context("USB capture failed")?;
        Ok(Self(device))
    }

    // Consuming self releases the device before the caller waits for storage to return.
    pub fn read(self, expected_serial: Option<&str>, cancelled: &AtomicBool) -> Result<Pages> {
        check_cancelled(cancelled)?;
        // Device capture can replace the registry service supplied to init.
        let captured = Entry::retain(unsafe { self.0.ioService() })?;
        unsafe { self.0.configureWithValue_matchInterfaces_error(0, false) }
            .map_err(usb_error)
            .context("unconfigure USB device")?;
        captured.wait_quiet();
        unsafe { self.0.configureWithValue_matchInterfaces_error(1, false) }
            .map_err(usb_error)
            .context("configure USB device")?;
        let mut attempt = 0;
        let intf = loop {
            check_cancelled(cancelled)?;
            attempt += 1;
            captured.wait_quiet();
            check_cancelled(cancelled)?;
            let opened = captured.interface().and_then(|child| {
                let mut error = None;
                unsafe {
                    IOUSBHostInterface::initWithIOService_options_queue_error_interestHandler(
                        IOUSBHostInterface::alloc(),
                        child.as_raw(),
                        IOUSBHostObjectInitOptions::empty(),
                        None,
                        Some(&mut error),
                        ptr::null_mut(),
                    )
                }
                .ok_or_else(|| {
                    error.map(usb_error).unwrap_or_else(|| {
                        anyhow!("interface found but IOUSBHost returned nil without NSError")
                    })
                })
            });
            match opened {
                Ok(interface) => break Interface(interface),
                Err(e) if attempt == 10 => {
                    return Err(e.context("could not open interface 0 after 10 attempts"));
                }
                Err(e) => eprintln!("Opening interface 0 (attempt {attempt}/10): {e}"),
            }
            thread::sleep(Duration::from_millis(400));
        };
        check_cancelled(cancelled)?;
        unsafe { intf.0.selectAlternateSetting_error(0) }.map_err(usb_error)?;
        let desc = unsafe { intf.0.interfaceDescriptor().read() };
        ensure!(
            desc.bInterfaceClass == 8
                && desc.bInterfaceProtocol == 0x50
                && desc.bAlternateSetting == 0,
            "interface is not mass-storage BOT"
        );
        let mut bot = Bot {
            input: unsafe { intf.0.copyPipeWithAddress_error(0x81) }.map_err(usb_error)?,
            output: unsafe { intf.0.copyPipeWithAddress_error(0x02) }.map_err(usb_error)?,
            tag: 0,
        };
        for pipe in [&bot.input, &bot.output] {
            let descriptor = unsafe { pipe.descriptors().read().descriptor };
            ensure!(descriptor.bmAttributes & 3 == 2, "expected bulk endpoints");
        }
        read_pages(expected_serial, cancelled, |command| bot.read(command))
    }
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    ensure!(!cancelled.load(Ordering::Relaxed), "cancelled");
    Ok(())
}

fn read_pages(
    expected_serial: Option<&str>,
    cancelled: &AtomicBool,
    mut transfer: impl FnMut(ReadCommand) -> Result<Vec<u8>>,
) -> Result<Pages> {
    // Always finish an in-flight BOT command, including its status transfer.
    let mut read = |command| {
        check_cancelled(cancelled)?;
        transfer(command)
    };
    read(ReadCommand::Inquiry).context("SCSI inquiry")?;
    let identify = read(ReadCommand::Identify).context("Identify Controller")?;
    let serial = field(&identify[4..24])?;
    ensure!(
        expected_serial.is_none_or(|expected| expected == serial),
        "NVMe serial mismatch"
    );
    let error_len = error_log_read_len(identify[262]);
    Ok(Pages {
        identify,
        smart: read(ReadCommand::Smart).context("SMART log")?,
        errors: read(ReadCommand::Errors(error_len)).context("error information log")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn commands_match_outbound_bot_bytes() {
        for (command, expected) in [
            (
                ReadCommand::Inquiry,
                [
                    0x55, 0x53, 0x42, 0x43, 4, 3, 2, 1, 36, 0, 0, 0, 0x80, 0, 6, 0x12, 0, 0, 0, 36,
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            ),
            (
                ReadCommand::Identify,
                [
                    0x55, 0x53, 0x42, 0x43, 4, 3, 2, 1, 0, 16, 0, 0, 0x80, 0, 16, 0xe4, 0, 16, 6,
                    1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            ),
            (
                ReadCommand::Smart,
                [
                    0x55, 0x53, 0x42, 0x43, 4, 3, 2, 1, 0, 2, 0, 0, 0x80, 0, 16, 0xe4, 0, 2, 2, 2,
                    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            ),
            (
                ReadCommand::Errors(64),
                [
                    0x55, 0x53, 0x42, 0x43, 4, 3, 2, 1, 64, 0, 0, 0, 0x80, 0, 16, 0xe4, 64, 0, 2,
                    1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ],
            ),
        ] {
            assert_eq!(command.wrapper(0x01020304), expected, "{command:?}");
        }
    }

    #[test]
    fn cancellation_after_identify_skips_both_log_commands() {
        let cancelled = AtomicBool::new(false);
        let mut sent = Vec::new();
        let result = read_pages(None, &cancelled, |command| {
            sent.push(command);
            let mut data = vec![0; usize::from(command.len())];
            if command == ReadCommand::Identify {
                data[4] = b'S';
                cancelled.store(true, Ordering::Relaxed);
            }
            Ok(data)
        });
        assert!(
            result
                .err()
                .unwrap()
                .root_cause()
                .to_string()
                .contains("cancelled")
        );
        assert_eq!(sent, [ReadCommand::Inquiry, ReadCommand::Identify]);
    }

    #[test]
    fn realtek_error_log_request_respects_controller_and_bridge_limits() {
        for (elpe, len) in [(0, 64), (3, 256), (7, 512), (8, 512), (255, 512)] {
            assert_eq!(error_log_read_len(elpe), len);
        }
    }
    #[test]
    fn rejects_corrupt_status() {
        let mut csw = *b"USBS\x01\0\0\0\0\0\0\0\0";
        validate_status(&csw, 1).unwrap();
        for i in 0..13 {
            csw[i] ^= 1;
            assert!(validate_status(&csw, 1).is_err());
            csw[i] ^= 1;
        }
        assert!(validate_status(&csw[..12], 1).is_err());
    }
}
