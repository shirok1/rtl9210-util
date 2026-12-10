//! Decode the NVMe SMART/Health (02h) and Error Information (01h) log layouts.
use crate::{Pages, usb};
use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::fmt::{self, Write};

pub const ERROR_ENTRY_BYTES: u16 = 64;

pub fn supported_error_slots(elpe: u8) -> u16 {
    u16::from(elpe) + 1
}

#[derive(Serialize)]
struct Field {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit: Option<&'static str>,
}

#[derive(Default)]
struct Fields(Vec<(String, Field, Value)>);

impl Fields {
    fn add(
        &mut self,
        key: impl Into<String>,
        id: String,
        name: impl Into<String>,
        value: impl Into<Value>,
        unit: Option<&'static str>,
    ) {
        self.0.push((
            key.into(),
            Field {
                id,
                name: name.into(),
                unit,
            },
            value.into(),
        ));
    }
    fn json(&self) -> Value {
        let mut values = Map::new();
        let mut meta = Map::new();
        for (key, field, value) in &self.0 {
            values.insert(key.clone(), value.clone());
            meta.insert(key.clone(), json!(field));
        }
        values.insert("fields".into(), meta.into());
        values.into()
    }
    fn write(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (_, field, value) in &self.0 {
            write!(f, "[{}] {}: ", field.id, field.name)?;
            match value {
                Value::Null => f.write_str("not reported")?,
                Value::String(s) => f.write_str(s)?,
                v => write!(f, "{v}")?,
            }
            if !value.is_null()
                && let Some(unit) = field.unit
            {
                write!(f, " {unit}")?;
            }
            f.write_char('\n')?;
        }
        Ok(())
    }
}

// Offsets in IDs are absolute bytes from the start of the returned page.
// Each entry uses the same table to render both JSON and the text report.
struct Page<'a> {
    source: &'static str,
    base: usize,
    bytes: &'a [u8],
    fields: Fields,
}
impl<'a> Page<'a> {
    fn new(source: &'static str, base: usize, bytes: &'a [u8]) -> Self {
        Self {
            source,
            base,
            bytes,
            fields: Fields::default(),
        }
    }
    fn id(&self, offset: usize) -> String {
        format!("{}:0x{:03x}", self.source, self.base + offset)
    }
    fn field(
        &mut self,
        offset: usize,
        key: &str,
        name: &str,
        value: impl Into<Value>,
        unit: Option<&'static str>,
    ) {
        self.fields.add(key, self.id(offset), name, value, unit);
    }
    fn le<const N: usize>(&self, offset: usize) -> [u8; N] {
        self.bytes[offset..offset + N]
            .try_into()
            .expect("fixed offset within validated NVMe page")
    }
    fn temperature(&mut self, offset: usize, key: &str, name: &str) {
        let k = u16::from_le_bytes(self.le(offset));
        self.field(
            offset,
            key,
            name,
            (k != 0).then(|| (f64::from(k) * 100. - 27315.) / 100.),
            Some("°C"),
        );
    }
    fn code(&mut self, offset: usize, key: &str, name: &str, label: &str) {
        self.field(
            offset,
            key,
            name,
            format!("0x{:02x} ({label})", self.bytes[offset]),
            None,
        );
    }
    fn warnings(&mut self, offset: usize, key: &str, name: &str, bits: &[(u8, &str)]) {
        let raw = self.bytes[offset];
        self.field(offset, key, name, raw, None);
        for bit in 0..8 {
            if raw & (1 << bit) == 0 {
                continue;
            }
            let label = bits
                .iter()
                .find(|(b, _)| *b == bit)
                .map_or("Unrecognized warning bit", |(_, s)| *s);
            self.fields.add(
                format!("{key}_bit_{bit}"),
                format!("{}.bit{bit}", self.id(offset)),
                label,
                format!("0x{:02x}", 1u8 << bit),
                None,
            );
        }
    }
    fn unknown(&mut self, start: usize, end: usize) {
        let mut pos = start;
        while pos < end {
            if self.bytes[pos] == 0 {
                pos += 1;
                continue;
            }
            let begin = pos;
            while pos < end && self.bytes[pos] != 0 {
                pos += 1;
            }
            let hex = self.bytes[begin..pos]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            self.field(
                begin,
                &format!("unrecognized_{:03x}", self.base + begin),
                "Unrecognized data",
                hex,
                None,
            );
        }
    }
}

const COUNTERS: [(&str, &str, Option<&str>); 10] = [
    ("data_units_read", "Data Units Read", Some("× 512,000 B")),
    (
        "data_units_written",
        "Data Units Written",
        Some("× 512,000 B"),
    ),
    ("host_read_commands", "Host Read Commands", None),
    ("host_write_commands", "Host Write Commands", None),
    (
        "controller_busy_minutes",
        "Controller Busy Time",
        Some("min"),
    ),
    ("power_cycles", "Power Cycles", None),
    ("power_on_hours", "Power On Hours", Some("h")),
    ("unsafe_shutdowns", "Unsafe Shutdowns", None),
    (
        "media_integrity_errors",
        "Media and Data Integrity Errors",
        None,
    ),
    (
        "error_log_entries",
        "Number of Error Information Log Entries",
        None,
    ),
];

fn decode_smart(bytes: &[u8]) -> Fields {
    let mut p = Page::new("L02", 0, bytes);
    p.warnings(
        0,
        "critical_warning",
        "Critical Warning",
        &[
            (0, "Available spare below threshold"),
            (1, "Temperature threshold crossed"),
            (2, "NVM subsystem reliability degraded"),
            (3, "Media in read-only mode"),
            (4, "Volatile memory backup failed"),
            (5, "Persistent Memory Region read-only or unreliable"),
            (6, "Indeterminate personality state"),
        ],
    );
    p.temperature(1, "temperature_c", "Composite Temperature");
    for (offset, key, name) in [
        (3, "available_spare_percent", "Available Spare"),
        (
            4,
            "available_spare_threshold_percent",
            "Available Spare Threshold",
        ),
        (5, "percentage_used", "Percentage Used"),
    ] {
        p.field(offset, key, name, bytes[offset], Some("%"));
    }
    p.warnings(
        6,
        "endurance_group_critical_warning_summary",
        "Endurance Group Critical Warning Summary",
        &[
            (0, "Endurance group spare below threshold"),
            (2, "Endurance group reliability degraded"),
            (3, "Endurance group in read-only mode"),
        ],
    );
    p.warnings(
        7,
        "informative_warning",
        "Informative Warning",
        &[(0, "Voltage log threshold warning")],
    );
    p.unknown(8, 32);
    for (i, (key, name, unit)) in COUNTERS.iter().enumerate() {
        let offset = 32 + 16 * i;
        p.field(
            offset,
            key,
            name,
            u128::from_le_bytes(p.le(offset)).to_string(),
            *unit,
        );
    }
    for (offset, key, name) in [
        (
            192,
            "warning_temperature_minutes",
            "Warning Composite Temperature Time",
        ),
        (
            196,
            "critical_temperature_minutes",
            "Critical Composite Temperature Time",
        ),
    ] {
        p.field(
            offset,
            key,
            name,
            u32::from_le_bytes(p.le(offset)),
            Some("min"),
        );
    }
    for i in 0..8 {
        p.temperature(
            200 + 2 * i,
            &format!("temperature_sensor_{}_c", i + 1),
            &format!("Temperature Sensor {}", i + 1),
        );
    }
    for (offset, key, name, unit) in [
        (
            216,
            "thermal_management_t1_transitions",
            "Thermal Management Temperature 1 Transition Count",
            None,
        ),
        (
            220,
            "thermal_management_t2_transitions",
            "Thermal Management Temperature 2 Transition Count",
            None,
        ),
        (
            224,
            "thermal_management_t1_seconds",
            "Total Time For Thermal Management Temperature 1",
            Some("s"),
        ),
        (
            228,
            "thermal_management_t2_seconds",
            "Total Time For Thermal Management Temperature 2",
            Some("s"),
        ),
    ] {
        p.field(offset, key, name, u32::from_le_bytes(p.le(offset)), unit);
    }
    let energy = u64::from_le_bytes(p.le(232));
    p.field(
        232,
        "operational_lifetime_energy_wh",
        "Operational Lifetime Energy Consumed",
        (energy != 0).then(|| energy.to_string()),
        Some("Wh"),
    );
    let power = u32::from_le_bytes(p.le(240));
    p.field(
        240,
        "interval_power_measurement_raw",
        "Interval Power Measurement",
        (power != 0).then(|| format!("0x{power:08x}")),
        None,
    );
    p.unknown(244, 512);
    p.fields
}

fn status_label(sct: u16, sc: u16) -> &'static str {
    match (sct, sc) {
        (0, 0) => "Successful Completion",
        (0, 1) => "Invalid Command Opcode",
        (0, 2) => "Invalid Field in Command",
        (0, 3) => "Command ID Conflict",
        (0, 4) => "Data Transfer Error",
        (0, 6) => "Internal Error",
        (0, 0xb) => "Invalid Namespace or Format",
        (0, 0x80) => "LBA Out of Range",
        (0, 0x81) => "Capacity Exceeded",
        (2, 0x80) => "Write Fault",
        (2, 0x81) => "Unrecovered Read Error",
        (2, 0x85) => "Compare Failure",
        (2, 0x86) => "Access Denied",
        _ => "Unrecognized status",
    }
}
fn decode_error(index: usize, bytes: &[u8; 64]) -> Fields {
    let mut p = Page::new("L01", 64 * index, bytes);
    let count = u64::from_le_bytes(p.le(0));
    p.field(0, "error_count", "Error Count", count.to_string(), None);
    if count == 0 {
        p.field(0, "valid", "Entry validity", false, None);
        // The specification makes the other fields invalid when Error Count is zero.
        p.unknown(8, 64);
        return p.fields;
    }
    for (offset, key, name) in [
        (8, "submission_queue_id", "Submission Queue ID"),
        (10, "command_id", "Command ID"),
        (12, "status_field", "Status Field"),
        (14, "parameter_error_location", "Parameter Error Location"),
    ] {
        p.field(offset, key, name, u16::from_le_bytes(p.le(offset)), None);
    }
    let status = u16::from_le_bytes(p.le(12));
    let (sct, sc) = ((status >> 9) & 7, (status >> 1) & 0xff);
    p.field(
        12,
        "status",
        "Status Code",
        format!("SCT=0x{sct:x} SC=0x{sc:02x} ({})", status_label(sct, sc)),
        None,
    );
    p.field(
        16,
        "lba",
        "LBA",
        u64::from_le_bytes(p.le(16)).to_string(),
        None,
    );
    p.field(
        24,
        "namespace_id",
        "Namespace",
        u32::from_le_bytes(p.le(24)),
        None,
    );
    p.code(
        28,
        "vendor_log_page",
        "Vendor Specific Information Available",
        match bytes[28] {
            0 => "None",
            0x80..=0xff => "Unrecognized vendor log page",
            _ => "Unrecognized log page",
        },
    );
    p.code(
        29,
        "transport_type",
        "Transport Type",
        match bytes[29] {
            0 => "Not transport related",
            1 => "RDMA",
            2 => "Fibre Channel",
            3 => "TCP",
            0xfe => "Intra-host transport",
            _ => "Unrecognized transport",
        },
    );
    if bytes[63] == 1 {
        p.code(
            30,
            "command_set_id",
            "Command Set Identifier",
            match bytes[30] {
                0 => "NVM",
                1 => "Key Value",
                2 => "Zoned Namespace",
                3 => "Subsystem Local Memory",
                4 => "Computational Programs",
                _ => "Unrecognized command set",
            },
        );
        let sqid = u16::from_le_bytes(p.le(8));
        let opcode = match (sqid, bytes[30], bytes[31]) {
            (0, _, 2) => "Get Log Page",
            (0, _, 6) => "Identify",
            (1..=0xfffe, 0, 0) => "Flush",
            (1..=0xfffe, 0, 1) => "Write",
            (1..=0xfffe, 0, 2) => "Read",
            _ => "Unrecognized opcode",
        };
        p.code(31, "opcode", "Opcode", opcode);
    } else {
        p.unknown(30, 32);
    }
    p.field(
        32,
        "command_specific",
        "Command Specific Information",
        format!("0x{:016x}", u64::from_le_bytes(p.le(32))),
        None,
    );
    p.field(
        40,
        "transport_specific",
        "Transport Type Specific Information",
        u16::from_le_bytes(p.le(40)),
        None,
    );
    p.unknown(42, 63);
    p.code(
        63,
        "log_page_version",
        "Log Page Version",
        match bytes[63] {
            0 => "Legacy",
            1 => "Version 1",
            _ => "Unrecognized version",
        },
    );
    p.fields
}

pub struct HealthReport {
    fields: Fields,
    errors: Vec<(usize, Fields)>,
}
impl HealthReport {
    pub fn decode(p: &Pages) -> Result<Self> {
        ensure!(
            p.identify.len() == 4096 && p.smart.len() == 512,
            "invalid capture lengths"
        );
        let supported = supported_error_slots(p.identify[262]);
        let (slots, trailing) = p.errors.as_chunks::<{ ERROR_ENTRY_BYTES as usize }>();
        ensure!(
            !slots.is_empty() && trailing.is_empty() && slots.len() <= usize::from(supported),
            "invalid error information log length {} for {supported} slots",
            p.errors.len()
        );
        let mut fields = Fields::default();
        fields.add(
            "error_log_slots_supported",
            "IDCTRL:0x106".into(),
            "Error Information Log Slots Supported",
            supported,
            None,
        );
        fields.add(
            "error_log_slots_read",
            "L01".into(),
            "Error Information Log Slots Read",
            slots.len(),
            None,
        );
        fields.add(
            "error_log_truncated",
            "L01".into(),
            "Error Information Log Truncated",
            slots.len() < usize::from(supported),
            None,
        );
        fields.add(
            "model",
            "IDCTRL:0x018".into(),
            "Model Number",
            usb::field(&p.identify[24..64])?,
            None,
        );
        fields.add(
            "firmware",
            "IDCTRL:0x040".into(),
            "Firmware Revision",
            usb::field(&p.identify[64..72])?,
            None,
        );
        fields.0.extend(decode_smart(&p.smart).0);
        let errors: Vec<_> = slots
            .iter()
            .enumerate()
            .filter(|(_, e)| e.iter().any(|&b| b != 0))
            .map(|(i, e)| (i, decode_error(i, e)))
            .collect();
        fields.add(
            "error_log_nonzero",
            "L01".into(),
            "Retrieved Error Information Log Contains Nonzero Data",
            !errors.is_empty(),
            None,
        );
        Ok(Self { fields, errors })
    }
    pub fn json(&self) -> Value {
        let mut result = self.fields.json();
        result["error_information"] = Value::Array(
            self.errors
                .iter()
                .map(|(i, fields)| {
                    let mut v = fields.json();
                    v["slot"] = json!(i);
                    v
                })
                .collect(),
        );
        result
    }
}
impl fmt::Display for HealthReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fields.write(f)?;
        for (i, entry) in &self.errors {
            writeln!(f, "[L01] Error Information entry {i}")?;
            entry.write(f)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_offsets_units_and_unrecognized_values() {
        let mut raw = [0u8; 512];
        raw[0] = 0x81;
        raw[6] = 0x06;
        raw[7] = 0x01;
        raw[8..10].copy_from_slice(&[0xaa, 0xbb]);
        for i in 0..10 {
            let offset = 32 + 16 * i;
            raw[offset..offset + 16].copy_from_slice(&(u128::MAX - i as u128).to_le_bytes());
        }
        raw[192..200].copy_from_slice(&[12, 0, 0, 0, 33, 0, 0, 0]);
        raw[214..216].copy_from_slice(&315u16.to_le_bytes());
        raw[216..232].copy_from_slice(&[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0]);
        raw[232..240].copy_from_slice(&1500u64.to_le_bytes());
        raw[511] = 0xef;
        let fields = decode_smart(&raw);
        let v = fields.json();
        assert!(v["temperature_c"].is_null() && v["temperature_sensor_1_c"].is_null());
        assert_eq!(v["temperature_sensor_8_c"], 41.85);
        assert_eq!(v["warning_temperature_minutes"], 12);
        assert_eq!(v["critical_temperature_minutes"], 33);
        assert_eq!(v["thermal_management_t1_transitions"], 1);
        assert_eq!(v["thermal_management_t2_transitions"], 2);
        assert_eq!(v["thermal_management_t1_seconds"], 3);
        assert_eq!(v["thermal_management_t2_seconds"], 4);
        assert_eq!(v["operational_lifetime_energy_wh"], "1500");
        assert_eq!(v["error_log_entries"], (u128::MAX - 9).to_string());
        assert_eq!(v["fields"]["temperature_sensor_8_c"]["id"], "L02:0x0d6");
        assert_eq!(
            v["fields"]["critical_warning_bit_7"]["name"],
            "Unrecognized warning bit"
        );
        assert_eq!(v["unrecognized_008"], "aa bb");
        assert_eq!(v["unrecognized_1ff"], "ef");
    }

    #[test]
    fn error_log_coverage_uses_elpe_and_actual_slot_count() -> Result<()> {
        let mut p = Pages {
            identify: vec![0; 4096],
            smart: vec![0; 512],
            errors: vec![],
        };
        p.identify[24] = b'M';
        p.identify[64] = b'F';
        for (elpe, read, truncated) in [(0, 1, false), (7, 8, false), (63, 8, true), (255, 8, true)]
        {
            p.identify[262] = elpe;
            p.errors.resize(read * 64, 0);
            let report = HealthReport::decode(&p)?;
            let json = report.json();
            assert_eq!(json["error_log_slots_supported"], u16::from(elpe) + 1);
            assert_eq!(json["error_log_slots_read"], read);
            assert_eq!(json["error_log_truncated"], truncated);
            assert!(
                report
                    .to_string()
                    .contains(&format!("Error Information Log Truncated: {truncated}"))
            );
        }
        p.identify[262] = 0;
        for len in [0, 63, 65, 128] {
            p.errors.resize(len, 0);
            assert!(HealthReport::decode(&p).is_err());
        }
        Ok(())
    }

    #[test]
    fn error_slots_keep_raw_codes_and_absolute_offsets() -> Result<()> {
        let mut p = Pages {
            smart: vec![0; 512],
            identify: vec![b' '; 4096],
            errors: vec![0; 512],
        };
        p.identify[24] = b'M';
        p.identify[64] = b'F';
        // Invalid slot 0 has residual bytes; slot 7 contains a valid vendor status.
        p.errors[12] = 0xed;
        let slot = &mut p.errors[448..512];
        slot[0] = 5;
        slot[8] = 1;
        slot[12..14].copy_from_slice(&0x0ffeu16.to_le_bytes());
        slot[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        slot[24] = 7;
        slot[28] = 0xc1;
        slot[31] = 0xfa;
        slot[62] = 0xff;
        slot[63] = 1;
        let report = HealthReport::decode(&p)?;
        let json = report.json();
        let slots = json["error_information"].as_array().unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0]["valid"], false);
        assert_eq!(slots[0]["unrecognized_00c"], "ed");
        assert_eq!(slots[1]["slot"], 7);
        assert_eq!(slots[1]["lba"], u64::MAX.to_string());
        assert_eq!(slots[1]["status"], "SCT=0x7 SC=0xff (Unrecognized status)");
        assert_eq!(
            slots[1]["vendor_log_page"],
            "0xc1 (Unrecognized vendor log page)"
        );
        assert_eq!(slots[1]["fields"]["status_field"]["id"], "L01:0x1cc");
        assert!(
            report
                .to_string()
                .contains("[L01:0x1fe] Unrecognized data: ff")
        );
        Ok(())
    }
}
