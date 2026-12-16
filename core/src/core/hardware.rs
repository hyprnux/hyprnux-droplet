use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use super::devices;
use super::types::{AcpiHid, PciClass, PciDeviceId, PciVendorId};
use crate::error::DropletError;

/// Longest ACPI sysfs attribute (`hid`, `status`) read, in bytes. Longer
/// content means the node is ignored.
const ACPI_ATTR_MAX: u64 = 64;

/// What vendors leave in a DMI text field they never filled in. Compared
/// trimmed and without case by `dmi_text`.
pub const DMI_PLACEHOLDERS: [&str; 10] = [
    "To Be Filled By O.E.M.",
    "Default string",
    "System Version",
    "System Product Name",
    "None",
    "Not Applicable",
    "N/A",
    "0123456789",
    "Type1ProductConfigId",
    "Not Specified",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hardware {
    pub pci_devices: Vec<PciDevice>,
    /// ACPI nodes read at detection time. Each command detects again; the
    /// `_STA` status is never stored in the state file.
    #[serde(default)]
    pub acpi_devices: Vec<AcpiDevice>,
    /// True when a USB device is listed in the fingerprint reader file of
    /// systemd's hardware database. Read again by each command, never stored
    /// in the state file; an older file without the key reads as `false`.
    #[serde(default)]
    pub fingerprint_reader: bool,
    pub dmi: DmiInfo,
    pub cpu: CpuInfo,
}

/// One node of `/sys/bus/acpi/devices`: only its `hid` and `status` files
/// are read, nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpiDevice {
    pub hid: AcpiHid,
    /// `_STA` value, or `None` when the node has no `status` file (no `_STA`).
    pub status: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PciDevice {
    pub slot: String,
    pub vendor: PciVendorId,
    pub device: PciDeviceId,
    pub class: PciClass,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DmiInfo {
    pub sys_vendor: String,
    pub product_name: String,
    /// The model name the maker prints on the box, for example a laptop
    /// range. World-readable like the fields above.
    #[serde(default)]
    pub product_version: String,
    /// The product line, when the firmware names one.
    #[serde(default)]
    pub product_family: String,
    pub bios_version: String,
}

/// A DMI text as something worth showing: `None` when it is empty or one of
/// the `DMI_PLACEHOLDERS` vendors leave behind, else the text trimmed.
/// Firmware fills these fields badly, and a title such as "Default string"
/// tells the user nothing.
pub fn dmi_text(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.is_empty()
        || DMI_PLACEHOLDERS
            .iter()
            .any(|placeholder| placeholder.eq_ignore_ascii_case(value))
    {
        return None;
    }
    Some(value)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpuInfo {
    pub vendor_id: String,
    pub family: u32,
    pub model: u32,
    pub model_name: String,
}

impl Hardware {
    pub fn detect() -> Result<Self, DropletError> {
        Self::detect_from(Path::new("/"))
    }

    /// Detects hardware under `root` instead of `/` (`root/sys/...`,
    /// `root/proc/...`), so tests run on a hand-made sysfs tree.
    pub fn detect_from(root: &Path) -> Result<Self, DropletError> {
        Ok(Self {
            pci_devices: detect_pci_devices(root)?,
            acpi_devices: detect_acpi_devices(root)?,
            fingerprint_reader: devices::has_fingerprint_reader(root),
            dmi: detect_dmi_info(root)?,
            cpu: detect_cpu_info(root)?,
        })
    }
}

fn detect_pci_devices(root: &Path) -> Result<Vec<PciDevice>, DropletError> {
    let pci_path = root.join("sys/bus/pci/devices");

    if !pci_path.exists() {
        return Ok(Vec::new());
    }

    let mut devices = Vec::new();

    for entry in fs::read_dir(&pci_path)? {
        let entry = entry?;
        let path = entry.path();
        let slot = entry.file_name().to_string_lossy().to_string();

        let vendor_str = match read_sysfs_hex(&path.join("vendor")) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let device_str = match read_sysfs_hex(&path.join("device")) {
            Ok(d) => d,
            Err(_) => continue,
        };

        let class_str = match read_sysfs_hex(&path.join("class")) {
            Ok(c) => c,
            Err(_) => continue,
        };

        let vendor = match PciVendorId::new(vendor_str) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let device = match PciDeviceId::new(device_str) {
            Ok(d) => d,
            Err(_) => continue,
        };

        let class = match PciClass::new(class_str) {
            Ok(c) => c,
            Err(_) => continue,
        };

        devices.push(PciDevice {
            slot,
            vendor,
            device,
            class,
        });
    }

    Ok(devices)
}

/// Reads `hid` and `status` of every node under `root/sys/bus/acpi/devices`.
/// Needs no root. A node without a valid `hid`, or whose `status` is
/// unreadable, too long or not a number, is skipped. A missing `status`
/// file is kept as `None`.
fn detect_acpi_devices(root: &Path) -> Result<Vec<AcpiDevice>, DropletError> {
    let acpi_path = root.join("sys/bus/acpi/devices");

    if !acpi_path.exists() {
        return Ok(Vec::new());
    }

    let mut devices = Vec::new();

    for entry in fs::read_dir(&acpi_path)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();

        let Ok(Some(hid)) = read_acpi_attr(&path.join("hid")) else {
            continue;
        };
        let Ok(hid) = AcpiHid::new(hid) else {
            continue;
        };

        let status = match read_acpi_attr(&path.join("status")) {
            Ok(None) => None,
            Ok(Some(value)) => match value.parse::<u32>() {
                Ok(v) => Some(v),
                Err(_) => continue,
            },
            Err(_) => continue,
        };

        devices.push(AcpiDevice { hid, status });
    }

    Ok(devices)
}

/// Reads one small ACPI sysfs attribute: `Ok(None)` when the file does not
/// exist, an error when it is unreadable, longer than `ACPI_ATTR_MAX` bytes
/// or not UTF-8.
fn read_acpi_attr(path: &Path) -> io::Result<Option<String>> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };

    let mut buf = Vec::new();
    file.take(ACPI_ATTR_MAX + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > ACPI_ATTR_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ACPI attribute too long",
        ));
    }

    let text = String::from_utf8(buf)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "ACPI attribute not UTF-8"))?;
    Ok(Some(text.trim().to_string()))
}

fn detect_dmi_info(root: &Path) -> Result<DmiInfo, DropletError> {
    let base = root.join("sys/class/dmi/id");

    Ok(DmiInfo {
        sys_vendor: read_sysfs_string(&base.join("sys_vendor")).unwrap_or_default(),
        product_name: read_sysfs_string(&base.join("product_name")).unwrap_or_default(),
        product_version: read_sysfs_string(&base.join("product_version")).unwrap_or_default(),
        product_family: read_sysfs_string(&base.join("product_family")).unwrap_or_default(),
        bios_version: read_sysfs_string(&base.join("bios_version")).unwrap_or_default(),
    })
}

fn detect_cpu_info(root: &Path) -> Result<CpuInfo, DropletError> {
    let cpuinfo_path = root.join("proc/cpuinfo");

    if !cpuinfo_path.exists() {
        return Ok(CpuInfo {
            vendor_id: String::new(),
            family: 0,
            model: 0,
            model_name: String::new(),
        });
    }

    let content = fs::read_to_string(cpuinfo_path)?;

    let mut vendor_id = String::new();
    let mut family = 0u32;
    let mut model = 0u32;
    let mut model_name = String::new();

    for line in content.lines() {
        if let Some(value) = line.strip_prefix("vendor_id\t: ") {
            vendor_id = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("cpu family\t: ") {
            family = value.trim().parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("model\t\t: ") {
            model = value.trim().parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("model name\t: ") {
            model_name = value.trim().to_string();
        }

        if !vendor_id.is_empty() && family > 0 && !model_name.is_empty() {
            break;
        }
    }

    Ok(CpuInfo {
        vendor_id,
        family,
        model,
        model_name,
    })
}

fn read_sysfs_hex(path: &Path) -> Result<String, DropletError> {
    let content = fs::read_to_string(path).map_err(|e| {
        DropletError::HardwareDetection(format!("Failed to read {}: {}", path.display(), e))
    })?;

    let trimmed = content.trim();
    let normalized = trimmed.trim_start_matches("0x").to_string();

    Ok(normalized)
}

fn read_sysfs_string(path: &Path) -> Result<String, DropletError> {
    let content = fs::read_to_string(path).map_err(|e| {
        DropletError::HardwareDetection(format!("Failed to read {}: {}", path.display(), e))
    })?;

    Ok(content.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn create_mock_sysfs(temp_dir: &Path) -> std::io::Result<()> {
        let pci_dir = temp_dir.join("sys/bus/pci/devices/0000:01:00.0");
        fs::create_dir_all(&pci_dir)?;

        fs::write(pci_dir.join("vendor"), "0x10de\n")?;
        fs::write(pci_dir.join("device"), "0x2684\n")?;
        fs::write(pci_dir.join("class"), "0x030000\n")?;

        let dmi_dir = temp_dir.join("sys/class/dmi/id");
        fs::create_dir_all(&dmi_dir)?;

        fs::write(dmi_dir.join("sys_vendor"), "Dell Inc.\n")?;
        fs::write(dmi_dir.join("product_name"), "Precision 7560\n")?;
        fs::write(dmi_dir.join("product_version"), "Example Laptop 1\n")?;
        fs::write(dmi_dir.join("product_family"), "Example Family\n")?;
        // Root-only files: never read.
        fs::write(dmi_dir.join("product_serial"), "SERIAL-NEVER-READ\n")?;
        fs::write(dmi_dir.join("product_uuid"), "UUID-NEVER-READ\n")?;
        fs::write(dmi_dir.join("bios_version"), "1.2.3\n")?;

        let proc_dir = temp_dir.join("proc");
        fs::create_dir_all(&proc_dir)?;

        let mut cpuinfo = fs::File::create(proc_dir.join("cpuinfo"))?;
        writeln!(cpuinfo, "processor\t: 0")?;
        writeln!(cpuinfo, "vendor_id\t: GenuineIntel")?;
        writeln!(cpuinfo, "cpu family\t: 6")?;
        writeln!(cpuinfo, "model\t\t: 140")?;
        writeln!(
            cpuinfo,
            "model name\t: 11th Gen Intel(R) Core(TM) i7-11850H @ 2.50GHz"
        )?;

        Ok(())
    }

    #[test]
    fn test_read_sysfs_hex() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test");
        fs::write(&test_file, "0x10de\n").unwrap();

        let result = read_sysfs_hex(&test_file).unwrap();
        assert_eq!(result, "10de");
    }

    #[test]
    fn test_read_sysfs_string() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test");
        fs::write(&test_file, "Dell Inc.\n").unwrap();

        let result = read_sysfs_string(&test_file).unwrap();
        assert_eq!(result, "Dell Inc.");
    }

    // The model fields are read from the 0444 files only: the serial
    // number and the UUID never reach the struct.
    #[test]
    fn test_detect_dmi_reads_model_never_serial() {
        let temp_dir = TempDir::new().unwrap();
        create_mock_sysfs(temp_dir.path()).unwrap();

        let dmi = detect_dmi_info(temp_dir.path()).unwrap();
        assert_eq!(dmi.sys_vendor, "Dell Inc.");
        assert_eq!(dmi.product_name, "Precision 7560");
        assert_eq!(dmi.product_version, "Example Laptop 1");
        assert_eq!(dmi.product_family, "Example Family");
        let flat = serde_json::to_string(&dmi).unwrap();
        assert!(!flat.contains("NEVER-READ"), "{flat}");
    }

    // A missing file gives an empty text, not an error.
    #[test]
    fn test_detect_dmi_missing_model_files_are_empty() {
        let temp_dir = TempDir::new().unwrap();
        let dmi_dir = temp_dir.path().join("sys/class/dmi/id");
        fs::create_dir_all(&dmi_dir).unwrap();
        fs::write(dmi_dir.join("sys_vendor"), "Dell Inc.\n").unwrap();

        let dmi = detect_dmi_info(temp_dir.path()).unwrap();
        assert_eq!(dmi.sys_vendor, "Dell Inc.");
        assert!(dmi.product_version.is_empty());
        assert!(dmi.product_family.is_empty());
    }

    // An old state or JSON without the new keys still loads.
    #[test]
    fn test_dmi_without_model_keys_deserializes() {
        let dmi: DmiInfo = serde_json::from_str(
            r#"{"sys_vendor":"Dell Inc.","product_name":"P","bios_version":"1"}"#,
        )
        .unwrap();
        assert!(dmi.product_version.is_empty());
        assert!(dmi.product_family.is_empty());
    }

    #[test]
    fn test_dmi_text_drops_empty_and_placeholders() {
        assert_eq!(dmi_text("Example Laptop 1"), Some("Example Laptop 1"));
        assert_eq!(dmi_text("  Example Laptop 1\n"), Some("Example Laptop 1"));
        assert_eq!(dmi_text(""), None);
        assert_eq!(dmi_text("   \n"), None);
        for placeholder in DMI_PLACEHOLDERS {
            assert_eq!(dmi_text(placeholder), None, "{placeholder}");
            assert_eq!(dmi_text(&placeholder.to_uppercase()), None, "{placeholder}");
            assert_eq!(
                dmi_text(&format!("  {}\n", placeholder.to_lowercase())),
                None
            );
        }
        // A placeholder inside a longer text is a real text.
        assert_eq!(
            dmi_text("None of your business"),
            Some("None of your business")
        );
    }

    #[test]
    fn test_detect_cpu_info_from_mock() {
        let temp_dir = TempDir::new().unwrap();
        create_mock_sysfs(temp_dir.path()).unwrap();

        let cpuinfo_path = temp_dir.path().join("proc/cpuinfo");
        let content = fs::read_to_string(&cpuinfo_path).unwrap();

        assert!(content.contains("GenuineIntel"));
        assert!(content.contains("cpu family\t: 6"));
    }
}

#[cfg(test)]
mod acpi_tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// Hand-made sysfs tree with generic IDs only (no DMI, no CPU file).
    fn fixture_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/sysfs-ipu6")
    }

    fn acpi_node(root: &Path, name: &str, hid: &str, status: Option<&str>) -> PathBuf {
        let dir = root.join("sys/bus/acpi/devices").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("hid"), format!("{hid}\n")).unwrap();
        if let Some(status) = status {
            fs::write(dir.join("status"), status).unwrap();
        }
        dir
    }

    fn statuses(hw: &Hardware, hid: &str) -> Vec<Option<u32>> {
        hw.acpi_devices
            .iter()
            .filter(|d| d.hid.as_str() == hid)
            .map(|d| d.status)
            .collect()
    }

    #[test]
    fn test_detect_from_fixture() {
        let hw = Hardware::detect_from(&fixture_root()).unwrap();

        assert_eq!(hw.acpi_devices.len(), 4);
        assert_eq!(statuses(&hw, "OVTI08F4"), vec![Some(15)]);
        assert_eq!(statuses(&hw, "INTC10B2"), vec![None]);
        assert_eq!(statuses(&hw, "INTC10B3"), vec![None]);
        assert_eq!(statuses(&hw, "INT3472"), vec![Some(0)]);

        assert_eq!(hw.pci_devices.len(), 1);
        assert_eq!(hw.pci_devices[0].vendor.as_str(), "8086");
        assert_eq!(hw.pci_devices[0].device.as_str(), "7d19");

        // Paths are relative to the root: nothing is read from the host.
        assert!(hw.dmi.sys_vendor.is_empty());
        assert!(hw.dmi.product_name.is_empty());
        assert!(hw.dmi.product_version.is_empty());
        assert!(hw.dmi.product_family.is_empty());
        assert!(hw.dmi.bios_version.is_empty());
        assert!(hw.cpu.vendor_id.is_empty());
        assert!(hw.cpu.model_name.is_empty());
    }

    #[test]
    fn test_acpi_missing_directory_is_empty() {
        let tmp = TempDir::new().unwrap();
        let hw = Hardware::detect_from(tmp.path()).unwrap();
        assert!(hw.acpi_devices.is_empty());
    }

    #[test]
    fn test_acpi_bad_nodes_are_skipped() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        acpi_node(root, "OVTI08F4:00", "OVTI08F4", Some("15\n"));
        acpi_node(root, "INT3472:00", "INT3472", Some(&"1".repeat(65)));
        acpi_node(root, "INT3472:01", "INT3472", Some("x\n"));
        let unreadable = acpi_node(root, "INT3472:02", "INT3472", None);
        fs::create_dir(unreadable.join("status")).unwrap();
        let not_utf8 = acpi_node(root, "INT3472:03", "INT3472", None);
        fs::write(not_utf8.join("status"), [0xff_u8, 0xfe, b'\n']).unwrap();
        acpi_node(root, "PNP0C02:00", &"P".repeat(70), Some("15\n"));
        acpi_node(root, "LNXSYSTM:00", "LNXSYSTM", Some("15\n"));
        acpi_node(root, "PNP0C02:01", "pnp0c02", Some("15\n"));
        let no_hid = root.join("sys/bus/acpi/devices/device:00");
        fs::create_dir_all(&no_hid).unwrap();
        fs::write(no_hid.join("status"), "15\n").unwrap();

        let hw = Hardware::detect_from(root).unwrap();
        assert_eq!(
            hw.acpi_devices,
            vec![AcpiDevice {
                hid: AcpiHid::new("OVTI08F4".to_string()).unwrap(),
                status: Some(15),
            }]
        );
    }

    #[test]
    fn test_acpi_status_read_again_on_each_detection() {
        let tmp = TempDir::new().unwrap();
        let dir = acpi_node(tmp.path(), "OVTI08F4:00", "OVTI08F4", Some("15\n"));

        let first = Hardware::detect_from(tmp.path()).unwrap();
        assert_eq!(statuses(&first, "OVTI08F4"), vec![Some(15)]);

        fs::write(dir.join("status"), "0\n").unwrap();
        let second = Hardware::detect_from(tmp.path()).unwrap();
        assert_eq!(statuses(&second, "OVTI08F4"), vec![Some(0)]);
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;
    use tempfile::TempDir;

    const HWDB: &str = "usr/lib/udev/hwdb.d/60-autosuspend-fingerprint-reader.hwdb";

    fn usb_device(root: &Path, name: &str, vendor: &str, product: &str) {
        let dir = root.join("sys/bus/usb/devices").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("idVendor"), format!("{vendor}\n")).unwrap();
        fs::write(dir.join("idProduct"), format!("{product}\n")).unwrap();
    }

    fn hwdb(root: &Path, text: &str) {
        let path = root.join(HWDB);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn test_listed_usb_device_is_a_reader() {
        let tmp = TempDir::new().unwrap();
        usb_device(tmp.path(), "1-3", "27c6", "634c");
        hwdb(
            tmp.path(),
            "# Supported by libfprint\nusb:v06CBp00BD*\n ID_AUTOSUSPEND=1\n\n\
             usb:v27C6p634C*\n ID_AUTOSUSPEND=1\n",
        );

        let hw = Hardware::detect_from(tmp.path()).unwrap();
        assert!(hw.fingerprint_reader);
    }

    #[test]
    fn test_unlisted_usb_device_is_not_a_reader() {
        let tmp = TempDir::new().unwrap();
        usb_device(tmp.path(), "1-4", "1234", "abcd");
        hwdb(tmp.path(), "usb:v27C6p634C*\n ID_AUTOSUSPEND=1\n");

        let hw = Hardware::detect_from(tmp.path()).unwrap();
        assert!(!hw.fingerprint_reader);
    }

    #[test]
    fn test_listed_reader_that_is_not_plugged_in_is_not_found() {
        let tmp = TempDir::new().unwrap();
        hwdb(tmp.path(), "usb:v27C6p634C*\n ID_AUTOSUSPEND=1\n");

        let hw = Hardware::detect_from(tmp.path()).unwrap();
        assert!(!hw.fingerprint_reader);
    }

    #[test]
    fn test_missing_hwdb_or_sysfs_is_no_reader_and_no_error() {
        let tmp = TempDir::new().unwrap();
        usb_device(tmp.path(), "1-3", "27c6", "634c");
        let hw = Hardware::detect_from(tmp.path()).unwrap();
        assert!(!hw.fingerprint_reader);

        let empty = TempDir::new().unwrap();
        let hw = Hardware::detect_from(empty.path()).unwrap();
        assert!(!hw.fingerprint_reader);
    }

    // A hardware record written before the key existed still loads.
    #[test]
    fn test_hardware_without_the_key_deserializes() {
        let tmp = TempDir::new().unwrap();
        let hw = Hardware::detect_from(tmp.path()).unwrap();
        let mut value = serde_json::to_value(&hw).unwrap();
        value.as_object_mut().unwrap().remove("fingerprint_reader");
        let back: Hardware = serde_json::from_value(value).unwrap();
        assert!(!back.fingerprint_reader);
    }
}
