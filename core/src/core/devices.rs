//! Hardware scan for the inventory: which devices of the machine belong to
//! one of the families the Settings pages talk about (camera, infrared,
//! fingerprint, graphics, wifi, audio), and which kernel driver holds them.
//!
//! Everything is read under a root folder (`root/sys/...`, `root/usr/...`)
//! so tests run on a hand-made tree, and nothing is ever written. Every read
//! is bounded: a device or a file can make its own row disappear, but it can
//! never make the scan hang or grow without limit. Text that comes from a
//! device is untrusted, so it is stripped of control characters and cut
//! before it reaches the inventory.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::discovery::MAX_DIR_ENTRIES;
use super::types::{PciClass, PciDeviceId, PciVendorId};
use crate::core::family::Family;

/// Longest numeric sysfs attribute (`vendor`, `idProduct`, `bInterfaceClass`)
/// read, in bytes. A longer attribute is ignored.
const ATTR_MAX: usize = 64;

/// Longest text sysfs attribute (`product`, `manufacturer`) read, in bytes.
const TEXT_ATTR_MAX: usize = 128;

/// Longest device text kept in a row, in bytes, after cleaning.
const TEXT_MAX: usize = 128;

/// Largest `pci.ids` accepted, in bytes. A larger file is treated as absent,
/// so names fall back to the numeric ids.
const PCI_IDS_MAX: u64 = 4 * 1024 * 1024;

/// Largest fingerprint reader list accepted, in bytes.
const HWDB_MAX: u64 = 1024 * 1024;

/// The driver name given to a fingerprint reader: it has no kernel driver
/// (it is reached through libusb), so the user-space library is named instead.
const FINGERPRINT_DRIVER: &str = "libfprint";

/// Where each file is read, relative to the scan root.
const PCI_DEVICES_DIR: &str = "sys/bus/pci/devices";
const USB_DEVICES_DIR: &str = "sys/bus/usb/devices";
const PCI_IDS_FILE: &str = "usr/share/hwdata/pci.ids";
const FINGERPRINT_HWDB_FILE: &str = "usr/lib/udev/hwdb.d/60-autosuspend-fingerprint-reader.hwdb";

/// Bus a device sits on. `scan` only finds `Pci` and `Usb` devices; `Acpi`
/// rows are added later by the inventory, from the ACPI nodes the droplets
/// ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Bus {
    Pci,
    Usb,
    Acpi,
}

impl Bus {
    /// The lowercase word used in the inventory.
    pub fn as_str(self) -> &'static str {
        match self {
            Bus::Pci => "pci",
            Bus::Usb => "usb",
            Bus::Acpi => "acpi",
        }
    }
}

/// The PCI identity of a scanned device, with the crate's newtypes, so the
/// inventory can check one droplet selector against this one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciIds {
    pub vendor: PciVendorId,
    pub device: PciDeviceId,
    pub class: PciClass,
}

/// One device found by the scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedDevice {
    /// `pci:<slot>` or `usb:<sysfs name of the device>`.
    pub id: String,
    pub bus: Bus,
    /// `vvvv:dddd`, lowercase hexadecimal.
    pub hw_id: String,
    /// Human name, already cleaned. Falls back to `hw_id` when nothing
    /// better is known.
    pub name: String,
    /// Last component of the kernel driver link (`libfprint` for a
    /// fingerprint reader), or `None` when no driver holds the device.
    pub driver: Option<String>,
    /// `None` for a PCI device outside the six families: the inventory keeps
    /// such a device only when a droplet links to it.
    pub class_family: Option<Family>,
    /// Set for PCI devices only.
    pub pci: Option<PciIds>,
}

/// The result of one scan, PCI devices first, each bus sorted by id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceScan {
    pub devices: Vec<ScannedDevice>,
}

/// Scans the PCI and USB devices under `root` (`/` on a real machine).
/// A missing folder or file means fewer rows, never an error.
pub fn scan(root: &Path) -> DeviceScan {
    let mut devices = scan_pci(root);
    devices.extend(scan_usb(root));
    DeviceScan { devices }
}

/// True when one USB device under `root` is listed in the fingerprint reader
/// file of systemd's hardware database. The same rule as the inventory rows:
/// a missing folder or file gives `false`, never an error.
pub fn has_fingerprint_reader(root: &Path) -> bool {
    scan_usb(root)
        .iter()
        .any(|d| d.class_family == Some(Family::Fingerprint))
}

/// One PCI device read from sysfs, before its name is looked up.
struct PciRow {
    slot: String,
    ids: PciIds,
    driver: Option<String>,
}

/// Every PCI device, whatever its class: the inventory decides which to
/// keep. A device whose `vendor`, `device` or `class` is missing, too long
/// or not valid is left out.
fn scan_pci(root: &Path) -> Vec<ScannedDevice> {
    let base = root.join(PCI_DEVICES_DIR);

    let mut rows = Vec::new();
    for slot in list_names(&base) {
        let dir = base.join(&slot);
        let vendor =
            read_attr(&dir.join("vendor"), ATTR_MAX).and_then(|s| PciVendorId::new(s).ok());
        let device =
            read_attr(&dir.join("device"), ATTR_MAX).and_then(|s| PciDeviceId::new(s).ok());
        let class = read_attr(&dir.join("class"), ATTR_MAX).and_then(|s| PciClass::new(s).ok());
        let (Some(vendor), Some(device), Some(class)) = (vendor, device, class) else {
            continue;
        };

        // A device handed to a VM or held by a placeholder has no real driver.
        let driver = driver_name(&dir).filter(|d| d != "vfio-pci" && d != "pci-stub");

        rows.push(PciRow {
            slot,
            ids: PciIds {
                vendor,
                device,
                class,
            },
            driver,
        });
    }

    let wanted: HashSet<(String, String)> = rows
        .iter()
        .map(|r| {
            (
                r.ids.vendor.as_str().to_string(),
                r.ids.device.as_str().to_string(),
            )
        })
        .collect();
    let names = lookup_pci_names(&root.join(PCI_IDS_FILE), &wanted);

    rows.into_iter()
        .map(|row| {
            let hw_id = format!("{}:{}", row.ids.vendor, row.ids.device);
            let key = (
                row.ids.vendor.as_str().to_string(),
                row.ids.device.as_str().to_string(),
            );
            let name = names
                .get(&key)
                .map(|n| clean_text(n))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| hw_id.clone());
            ScannedDevice {
                id: format!("pci:{}", row.slot),
                bus: Bus::Pci,
                hw_id,
                name,
                driver: row.driver,
                class_family: pci_family(&row.ids.class, &row.ids.vendor),
                pci: Some(row.ids),
            }
        })
        .collect()
}

/// The family of a PCI class. `PciClass` keeps four hexadecimal digits.
/// Other multimedia devices (`0480`) count as cameras for Intel only, the
/// same rule as the `camera-libcamera` droplet selector.
fn pci_family(class: &PciClass, vendor: &PciVendorId) -> Option<Family> {
    match class.as_str() {
        "0300" | "0302" | "0380" => Some(Family::Graphics),
        "0280" => Some(Family::Wifi),
        "0401" | "0403" => Some(Family::Audio),
        "0400" => Some(Family::Camera),
        "0480" if vendor.as_str() == "8086" => Some(Family::Camera),
        _ => None,
    }
}

/// Looks the wanted `(vendor, device)` pairs up in `pci.ids` and returns
/// `"<vendor name> <device name>"` for the pairs found under their vendor.
/// Only vendor lines (no indent) and device lines (one tab) are read:
/// subsystem lines (two tabs) and the class section (from the first line
/// starting `C `) are ignored. A missing, oversized or unreadable file gives
/// an empty map.
fn lookup_pci_names(
    path: &Path,
    wanted: &HashSet<(String, String)>,
) -> HashMap<(String, String), String> {
    let mut found = HashMap::new();
    if wanted.is_empty() {
        return found;
    }
    let Some(bytes) = read_bounded(path, PCI_IDS_MAX) else {
        return found;
    };
    let text = String::from_utf8_lossy(&bytes);
    let vendors: HashSet<&str> = wanted.iter().map(|(v, _)| v.as_str()).collect();

    // The wanted vendor whose block the loop is in, with its name.
    let mut current: Option<(String, &str)> = None;
    for line in text.lines() {
        if line.starts_with("C ") {
            break;
        }
        if line.starts_with('#') || line.trim().is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('\t') {
            if rest.starts_with('\t') {
                continue;
            }
            let Some((vendor, vendor_name)) = &current else {
                continue;
            };
            let Some((device, device_name)) = split_id_line(rest) else {
                continue;
            };
            let key = (vendor.clone(), device);
            if wanted.contains(&key) {
                found
                    .entry(key)
                    .or_insert_with(|| format!("{vendor_name} {device_name}"));
            }
        } else {
            current = match split_id_line(line) {
                Some((id, name)) if vendors.contains(id.as_str()) => Some((id, name)),
                _ => None,
            };
        }
    }

    found
}

/// Splits `"vvvv  Name"` into the lowercase four-digit id and the name.
fn split_id_line(line: &str) -> Option<(String, &str)> {
    let id = line.get(..4)?;
    if !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rest = line.get(4..)?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let name = rest.trim();
    if name.is_empty() {
        return None;
    }
    Some((id.to_ascii_lowercase(), name))
}

/// What the interfaces of one USB device say about it.
struct UsbCamera {
    /// Driver of the first UVC interface, `None` when it has none.
    driver: Option<String>,
}

/// USB cameras and fingerprint readers, one row per device (never per
/// interface). Devices of no family are left out.
fn scan_usb(root: &Path) -> Vec<ScannedDevice> {
    let base = root.join(USB_DEVICES_DIR);

    let mut device_names = Vec::new();
    // Parent device name -> its first UVC interface.
    let mut cameras: BTreeMap<String, UsbCamera> = BTreeMap::new();
    for name in list_names(&base) {
        // Interfaces are named `bus-port:config.interface`; their parent is
        // the part before the colon.
        let Some((parent, _)) = name.split_once(':') else {
            device_names.push(name);
            continue;
        };
        let dir = base.join(&name);
        let class = read_attr(&dir.join("bInterfaceClass"), ATTR_MAX);
        let subclass = read_attr(&dir.join("bInterfaceSubClass"), ATTR_MAX);
        let is_uvc = class.is_some_and(|c| c.eq_ignore_ascii_case("0e"))
            && subclass.is_some_and(|s| s == "01");
        if is_uvc {
            cameras
                .entry(parent.to_string())
                .or_insert_with(|| UsbCamera {
                    driver: driver_name(&dir),
                });
        }
    }

    if device_names.is_empty() {
        return Vec::new();
    }
    let readers = load_fingerprint_readers(&root.join(FINGERPRINT_HWDB_FILE));

    let mut rows = Vec::new();
    for name in device_names {
        let dir = base.join(&name);
        let (Some(vendor), Some(product_id)) = (
            read_hex4(&dir.join("idVendor")),
            read_hex4(&dir.join("idProduct")),
        ) else {
            continue;
        };
        let hw_id = format!("{vendor}:{product_id}");
        let product = read_text_attr(&dir.join("product"));

        let (family, driver) = if readers.contains(&hw_id) {
            (Family::Fingerprint, Some(FINGERPRINT_DRIVER.to_string()))
        } else if let Some(camera) = cameras.get(&name) {
            let family = if product.as_deref().is_some_and(is_infrared) {
                Family::Infrared
            } else {
                Family::Camera
            };
            (family, camera.driver.clone())
        } else {
            continue;
        };

        let manufacturer = read_text_attr(&dir.join("manufacturer"));
        rows.push(ScannedDevice {
            id: format!("usb:{name}"),
            bus: Bus::Usb,
            name: usb_name(manufacturer.as_deref(), product.as_deref(), &hw_id),
            hw_id,
            driver,
            class_family: Some(family),
            pci: None,
        });
    }

    rows
}

/// A UVC camera is infrared when its product text says so: it contains
/// `infrared`, or the whole word `IR`, in any case. This is a best-effort
/// guess, so a camera that says neither stays a plain camera.
fn is_infrared(product: &str) -> bool {
    product.to_lowercase().contains("infrared")
        || product
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.eq_ignore_ascii_case("ir"))
}

/// The display name of a USB device: manufacturer and product, without
/// repeating the manufacturer when the product already starts with it. A
/// device with no product text is named by its id.
fn usb_name(manufacturer: Option<&str>, product: Option<&str>, hw_id: &str) -> String {
    let joined = match (manufacturer, product) {
        (Some(m), Some(p)) if !p.to_lowercase().contains(&m.to_lowercase()) => {
            format!("{m} {p}")
        }
        (_, Some(p)) => p.to_string(),
        (_, None) => String::new(),
    };
    let name = clean_text(&joined);
    if name.is_empty() {
        hw_id.to_string()
    } else {
        name
    }
}

/// The `vvvv:pppp` pairs listed in the fingerprint reader hwdb file, as
/// lowercase text. Lines look like `usb:v06CBp00BD*`; anything else is
/// ignored. A missing or oversized file gives no reader at all.
fn load_fingerprint_readers(path: &Path) -> HashSet<String> {
    let Some(bytes) = read_bounded(path, HWDB_MAX) else {
        return HashSet::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(parse_hwdb_usb_line)
        .collect()
}

/// Parses one `usb:vXXXXpYYYY...` line into `xxxx:yyyy`.
fn parse_hwdb_usb_line(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("usb:v")?;
    let vendor = rest.get(..4)?;
    let rest = rest.get(4..)?.strip_prefix('p')?;
    let product = rest.get(..4)?;
    if !vendor
        .bytes()
        .chain(product.bytes())
        .all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(format!(
        "{}:{}",
        vendor.to_ascii_lowercase(),
        product.to_ascii_lowercase()
    ))
}

/// Names of the entries of `dir`, sorted, at most `MAX_DIR_ENTRIES` of them.
/// Only names made of ASCII letters, digits and `: . - _` are kept: they end
/// up in device ids, and a real sysfs name never needs anything else.
fn list_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .take(MAX_DIR_ENTRIES)
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'-' | b'_'))
        })
        .collect();
    names.sort();
    names
}

/// Last component of the `driver` symlink of a sysfs device, read with
/// `read_link` and never followed. `None` when the link is absent.
fn driver_name(device_dir: &Path) -> Option<String> {
    let target = fs::read_link(device_dir.join("driver")).ok()?;
    let name = clean_text(target.file_name()?.to_str()?);
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// Reads a file of at most `max` bytes. `None` when it is missing,
/// unreadable or longer than `max`: the read itself never goes past
/// `max + 1` bytes.
fn read_bounded(path: &Path, max: u64) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max {
        return None;
    }
    Some(buf)
}

/// Reads one small sysfs attribute, without its trailing newline. `None`
/// when the file is missing, longer than `max` bytes or not UTF-8: such an
/// attribute is ignored, not guessed.
fn read_attr(path: &Path, max: usize) -> Option<String> {
    let mut raw = read_bounded(path, max as u64 + 1)?;
    if raw.last() == Some(&b'\n') {
        raw.pop();
    }
    if raw.len() > max {
        return None;
    }
    String::from_utf8(raw).ok().map(|s| s.trim().to_string())
}

/// Reads a text attribute of a device (`product`, `manufacturer`), cleaned.
/// `None` when it is ignored or empty once cleaned.
fn read_text_attr(path: &Path) -> Option<String> {
    read_attr(path, TEXT_ATTR_MAX)
        .map(|s| clean_text(&s))
        .filter(|s| !s.is_empty())
}

/// Reads a four-digit hexadecimal USB id (`idVendor`, `idProduct`) as
/// lowercase text.
fn read_hex4(path: &Path) -> Option<String> {
    let value = read_attr(path, ATTR_MAX)?;
    if value.len() == 4 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(value.to_ascii_lowercase())
    } else {
        None
    }
}

/// Makes text that comes from a device, or from the firmware of the machine,
/// safe to show and to put in JSON: control characters and invisible format
/// characters (direction marks, which could reorder what the user reads, but
/// also soft hyphens, zero-width and joiner characters, invisible operators
/// and tags, which could hide text) are removed, the ends are trimmed, and
/// the result is cut to `TEXT_MAX` bytes on a character boundary.
pub(crate) fn clean_text(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '\u{00AD}'
                        | '\u{061C}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{2028}'..='\u{202E}'
                        | '\u{2060}'..='\u{2064}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                        | '\u{E0000}'..='\u{E007F}'
                )
        })
        .collect();

    let mut out = String::new();
    for c in filtered.trim().chars() {
        if out.len() + c.len_utf8() > TEXT_MAX {
            break;
        }
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    /// Writes `content` at `root/rel`, creating the folders.
    fn put(root: &Path, rel: &str, content: &[u8]) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Adds a PCI device with the usual sysfs file format (`0x` prefix and a
    /// trailing newline) and, when given, a `driver` symlink.
    fn add_pci(
        root: &Path,
        slot: &str,
        vendor: &str,
        device: &str,
        class: &str,
        driver: Option<&str>,
    ) {
        let dir = format!("sys/bus/pci/devices/{slot}");
        put(
            root,
            &format!("{dir}/vendor"),
            format!("0x{vendor}\n").as_bytes(),
        );
        put(
            root,
            &format!("{dir}/device"),
            format!("0x{device}\n").as_bytes(),
        );
        put(
            root,
            &format!("{dir}/class"),
            format!("0x{class}00\n").as_bytes(),
        );
        if let Some(driver) = driver {
            symlink(
                format!("../../../../bus/pci/drivers/{driver}"),
                root.join(&dir).join("driver"),
            )
            .unwrap();
        }
    }

    /// Adds a USB device with its text attributes.
    fn add_usb_device(
        root: &Path,
        name: &str,
        vendor: &str,
        product_id: &str,
        product: Option<&str>,
    ) {
        let dir = format!("sys/bus/usb/devices/{name}");
        put(
            root,
            &format!("{dir}/idVendor"),
            format!("{vendor}\n").as_bytes(),
        );
        put(
            root,
            &format!("{dir}/idProduct"),
            format!("{product_id}\n").as_bytes(),
        );
        if let Some(product) = product {
            put(
                root,
                &format!("{dir}/product"),
                format!("{product}\n").as_bytes(),
            );
        }
    }

    /// Adds a USB interface `<parent>:1.<index>` with its class, subclass and
    /// optional driver link.
    fn add_usb_interface(
        root: &Path,
        parent: &str,
        index: u32,
        class: &str,
        subclass: &str,
        driver: Option<&str>,
    ) {
        let dir = format!("sys/bus/usb/devices/{parent}:1.{index}");
        put(
            root,
            &format!("{dir}/bInterfaceClass"),
            format!("{class}\n").as_bytes(),
        );
        put(
            root,
            &format!("{dir}/bInterfaceSubClass"),
            format!("{subclass}\n").as_bytes(),
        );
        if let Some(driver) = driver {
            symlink(
                format!("../../../../../../bus/usb/drivers/{driver}"),
                root.join(&dir).join("driver"),
            )
            .unwrap();
        }
    }

    fn find<'a>(scan: &'a DeviceScan, id: &str) -> &'a ScannedDevice {
        scan.devices
            .iter()
            .find(|d| d.id == id)
            .unwrap_or_else(|| panic!("no device {id} in {:?}", scan.devices))
    }

    fn pci_ids_file() -> &'static str {
        "# comment line\n\
         8086  Intel Corporation\n\
         \t46a6  Alder Lake-P GT2 [Iris Xe Graphics]\n\
         \t\t1028 0a5c  Subsystem name that must be ignored\n\
         \t7d19  Core Ultra IPU\n\
         10de  NVIDIA Corporation\n\
         \t1234  Some GPU\n\
         C 00  Unclassified device\n\
         \t46a6  Class line that must be ignored\n"
    }

    #[test]
    fn test_empty_root_gives_no_device() {
        let tmp = TempDir::new().unwrap();
        assert!(scan(tmp.path()).devices.is_empty());
    }

    #[test]
    fn test_pci_graphics_without_driver() {
        let tmp = TempDir::new().unwrap();
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);

        let scan = scan(tmp.path());
        let dev = find(&scan, "pci:0000:00:02.0");
        assert_eq!(dev.bus, Bus::Pci);
        assert_eq!(dev.hw_id, "8086:46a6");
        assert_eq!(dev.class_family, Some(Family::Graphics));
        assert_eq!(dev.driver, None);
        let ids = dev.pci.as_ref().unwrap();
        assert_eq!(ids.vendor.as_str(), "8086");
        assert_eq!(ids.device.as_str(), "46a6");
        assert_eq!(ids.class.as_str(), "0300");
    }

    #[test]
    fn test_pci_graphics_with_driver() {
        let tmp = TempDir::new().unwrap();
        add_pci(
            tmp.path(),
            "0000:00:02.0",
            "8086",
            "46a6",
            "0300",
            Some("i915"),
        );

        let scan = scan(tmp.path());
        let dev = find(&scan, "pci:0000:00:02.0");
        assert_eq!(dev.driver.as_deref(), Some("i915"));
        assert_eq!(dev.class_family, Some(Family::Graphics));
    }

    #[test]
    fn test_pci_vfio_and_pci_stub_count_as_no_driver() {
        let tmp = TempDir::new().unwrap();
        add_pci(
            tmp.path(),
            "0000:01:00.0",
            "10de",
            "1234",
            "0300",
            Some("vfio-pci"),
        );
        add_pci(
            tmp.path(),
            "0000:02:00.0",
            "10de",
            "1234",
            "0300",
            Some("pci-stub"),
        );

        let scan = scan(tmp.path());
        assert_eq!(find(&scan, "pci:0000:01:00.0").driver, None);
        assert_eq!(find(&scan, "pci:0000:02:00.0").driver, None);
    }

    #[test]
    fn test_pci_class_table() {
        let tmp = TempDir::new().unwrap();
        let cases = [
            ("0000:00:01.0", "0300", Some(Family::Graphics)),
            ("0000:00:02.0", "0302", Some(Family::Graphics)),
            ("0000:00:03.0", "0380", Some(Family::Graphics)),
            ("0000:00:04.0", "0280", Some(Family::Wifi)),
            ("0000:00:05.0", "0401", Some(Family::Audio)),
            ("0000:00:06.0", "0403", Some(Family::Audio)),
            ("0000:00:07.0", "0400", Some(Family::Camera)),
            ("0000:00:08.0", "0200", None),
            ("0000:00:09.0", "0604", None),
        ];
        for (slot, class, _) in cases {
            add_pci(tmp.path(), slot, "1234", "5678", class, None);
        }

        let scan = scan(tmp.path());
        for (slot, class, family) in cases {
            assert_eq!(
                find(&scan, &format!("pci:{slot}")).class_family,
                family,
                "class {class}"
            );
        }
    }

    #[test]
    fn test_pci_every_device_is_returned_even_without_family() {
        let tmp = TempDir::new().unwrap();
        add_pci(
            tmp.path(),
            "0000:00:1f.6",
            "8086",
            "15fb",
            "0200",
            Some("e1000e"),
        );

        let scan = scan(tmp.path());
        assert_eq!(scan.devices.len(), 1);
        assert_eq!(scan.devices[0].class_family, None);
        assert_eq!(scan.devices[0].driver.as_deref(), Some("e1000e"));
    }

    #[test]
    fn test_pci_0480_is_camera_for_intel_only() {
        let tmp = TempDir::new().unwrap();
        add_pci(
            tmp.path(),
            "0000:00:05.0",
            "8086",
            "7d19",
            "0480",
            Some("intel-ipu6"),
        );
        add_pci(tmp.path(), "0000:00:06.0", "1234", "7d19", "0480", None);

        let scan = scan(tmp.path());
        assert_eq!(
            find(&scan, "pci:0000:00:05.0").class_family,
            Some(Family::Camera)
        );
        let other = find(&scan, "pci:0000:00:06.0");
        assert_eq!(other.class_family, None);
    }

    #[test]
    fn test_pci_device_with_unreadable_attribute_is_skipped() {
        let tmp = TempDir::new().unwrap();
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);
        // Vendor with a hundred bytes: ignored, so the device has no id.
        put(
            tmp.path(),
            "sys/bus/pci/devices/0000:00:02.0/vendor",
            "8".repeat(100).as_bytes(),
        );
        add_pci(tmp.path(), "0000:00:03.0", "8086", "46a6", "0300", None);
        put(
            tmp.path(),
            "sys/bus/pci/devices/0000:00:03.0/device",
            &[0xff, 0xfe, b'\n'],
        );
        add_pci(tmp.path(), "0000:00:04.0", "8086", "46a6", "0300", None);
        put(
            tmp.path(),
            "sys/bus/pci/devices/0000:00:04.0/class",
            b"zz\n",
        );

        assert!(scan(tmp.path()).devices.is_empty());
    }

    #[test]
    fn test_pci_ids_gives_names() {
        let tmp = TempDir::new().unwrap();
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);
        add_pci(tmp.path(), "0000:01:00.0", "10de", "1234", "0300", None);
        put(
            tmp.path(),
            "usr/share/hwdata/pci.ids",
            pci_ids_file().as_bytes(),
        );

        let scan = scan(tmp.path());
        assert_eq!(
            find(&scan, "pci:0000:00:02.0").name,
            "Intel Corporation Alder Lake-P GT2 [Iris Xe Graphics]"
        );
        assert_eq!(
            find(&scan, "pci:0000:01:00.0").name,
            "NVIDIA Corporation Some GPU"
        );
    }

    #[test]
    fn test_pci_name_falls_back_to_hw_id() {
        let tmp = TempDir::new().unwrap();
        // No pci.ids at all.
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);
        assert_eq!(
            find(&scan(tmp.path()), "pci:0000:00:02.0").name,
            "8086:46a6"
        );

        // A pci.ids that knows the vendor but not the device, and a device
        // that only appears in the class section.
        put(
            tmp.path(),
            "usr/share/hwdata/pci.ids",
            pci_ids_file().as_bytes(),
        );
        add_pci(tmp.path(), "0000:00:03.0", "8086", "9999", "0300", None);
        add_pci(tmp.path(), "0000:00:04.0", "7777", "46a6", "0300", None);

        let scan = scan(tmp.path());
        assert_eq!(find(&scan, "pci:0000:00:03.0").name, "8086:9999");
        assert_eq!(find(&scan, "pci:0000:00:04.0").name, "7777:46a6");
    }

    #[test]
    fn test_pci_ids_oversized_is_ignored() {
        let tmp = TempDir::new().unwrap();
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);
        let mut big = pci_ids_file().as_bytes().to_vec();
        big.resize(big.len() + PCI_IDS_MAX as usize, b'#');
        put(tmp.path(), "usr/share/hwdata/pci.ids", &big);

        assert_eq!(
            find(&scan(tmp.path()), "pci:0000:00:02.0").name,
            "8086:46a6"
        );
    }

    #[test]
    fn test_usb_uvc_camera() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "3-4", "0c45", "6a10", Some("Integrated Camera"));
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));
        add_usb_interface(tmp.path(), "3-4", 1, "0e", "02", Some("uvcvideo"));
        put(
            tmp.path(),
            "sys/bus/usb/devices/3-4/manufacturer",
            b"Example Optics\n",
        );

        let scan = scan(tmp.path());
        assert_eq!(scan.devices.len(), 1);
        let dev = find(&scan, "usb:3-4");
        assert_eq!(dev.bus, Bus::Usb);
        assert_eq!(dev.hw_id, "0c45:6a10");
        assert_eq!(dev.name, "Example Optics Integrated Camera");
        assert_eq!(dev.driver.as_deref(), Some("uvcvideo"));
        assert_eq!(dev.class_family, Some(Family::Camera));
        assert_eq!(dev.pci, None);
    }

    #[test]
    fn test_usb_manufacturer_not_repeated_in_name() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(
            tmp.path(),
            "3-4",
            "0c45",
            "6a10",
            Some("Example Optics Cam"),
        );
        put(
            tmp.path(),
            "sys/bus/usb/devices/3-4/manufacturer",
            b"Example Optics\n",
        );
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));

        assert_eq!(
            find(&scan(tmp.path()), "usb:3-4").name,
            "Example Optics Cam"
        );
    }

    #[test]
    fn test_usb_ir_camera_is_infrared() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "3-4", "0c45", "6a11", Some("IR Camera"));
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));
        add_usb_device(
            tmp.path(),
            "3-5",
            "0c45",
            "6a12",
            Some("Integrated Infrared Webcam"),
        );
        add_usb_interface(tmp.path(), "3-5", 0, "0e", "01", Some("uvcvideo"));
        add_usb_device(tmp.path(), "3-6", "0c45", "6a13", Some("Front camera: ir"));
        add_usb_interface(tmp.path(), "3-6", 0, "0e", "01", None);

        let scan = scan(tmp.path());
        assert_eq!(find(&scan, "usb:3-4").class_family, Some(Family::Infrared));
        assert_eq!(find(&scan, "usb:3-5").class_family, Some(Family::Infrared));
        let third = find(&scan, "usb:3-6");
        assert_eq!(third.class_family, Some(Family::Infrared));
        assert_eq!(third.driver, None);
    }

    #[test]
    fn test_usb_ir_inside_a_word_is_not_infrared() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(
            tmp.path(),
            "3-4",
            "0c45",
            "6a10",
            Some("Fire Camera Mirror"),
        );
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));
        add_usb_device(tmp.path(), "3-5", "0c45", "6a11", None);
        add_usb_interface(tmp.path(), "3-5", 0, "0e", "01", Some("uvcvideo"));

        let scan = scan(tmp.path());
        assert_eq!(find(&scan, "usb:3-4").class_family, Some(Family::Camera));
        let nameless = find(&scan, "usb:3-5");
        assert_eq!(nameless.class_family, Some(Family::Camera));
        assert_eq!(nameless.name, "0c45:6a11");
    }

    #[test]
    fn test_usb_fingerprint_reader_from_hwdb() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "1-3", "27c6", "5110", Some("Example Reader"));
        add_usb_interface(tmp.path(), "1-3", 0, "ff", "00", None);
        put(
            tmp.path(),
            "usr/lib/udev/hwdb.d/60-autosuspend-fingerprint-reader.hwdb",
            b"# Supported by libfprint\n\
              usb:v06CBp00BD*\n ID_AUTOSUSPEND=1\n\n\
              usb:v27C6p5110*\n ID_AUTOSUSPEND=1\n",
        );

        let scan = scan(tmp.path());
        assert_eq!(scan.devices.len(), 1);
        let dev = find(&scan, "usb:1-3");
        assert_eq!(dev.class_family, Some(Family::Fingerprint));
        assert_eq!(dev.driver.as_deref(), Some("libfprint"));
        assert_eq!(dev.hw_id, "27c6:5110");
        assert_eq!(dev.name, "Example Reader");
    }

    #[test]
    fn test_usb_vendor_alone_is_not_a_fingerprint_reader() {
        let tmp = TempDir::new().unwrap();
        // A CVS bridge of class ff from a vendor that also makes readers.
        add_usb_device(tmp.path(), "1-2", "06cb", "0701", Some("Bridge"));
        add_usb_interface(tmp.path(), "1-2", 0, "ff", "00", None);
        put(
            tmp.path(),
            "usr/lib/udev/hwdb.d/60-autosuspend-fingerprint-reader.hwdb",
            b"usb:v06CBp00BD*\n ID_AUTOSUSPEND=1\n",
        );

        assert!(scan(tmp.path()).devices.is_empty());
    }

    #[test]
    fn test_usb_without_hwdb_has_no_fingerprint_reader() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "1-3", "27c6", "5110", Some("Example Reader"));
        add_usb_interface(tmp.path(), "1-3", 0, "ff", "00", None);

        assert!(scan(tmp.path()).devices.is_empty());
    }

    #[test]
    fn test_usb_one_row_per_device_and_no_row_without_family() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "3-4", "0c45", "6a10", Some("Camera"));
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));
        add_usb_interface(tmp.path(), "3-4", 1, "0e", "01", Some("uvcvideo"));
        add_usb_interface(tmp.path(), "3-4", 2, "0e", "02", Some("uvcvideo"));
        // A hub and a keyboard.
        add_usb_device(
            tmp.path(),
            "usb1",
            "1d6b",
            "0002",
            Some("xHCI Host Controller"),
        );
        add_usb_interface(tmp.path(), "usb1", 0, "09", "00", Some("hub"));
        add_usb_device(tmp.path(), "3-1", "046d", "c31c", Some("Keyboard"));
        add_usb_interface(tmp.path(), "3-1", 0, "03", "01", Some("usbhid"));

        let scan = scan(tmp.path());
        assert_eq!(scan.devices.len(), 1);
        assert_eq!(scan.devices[0].id, "usb:3-4");
    }

    #[test]
    fn test_usb_device_with_bad_ids_is_skipped() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "3-4", "0c45", "6a10", Some("Camera"));
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));
        put(
            tmp.path(),
            "sys/bus/usb/devices/3-4/idVendor",
            "0".repeat(100).as_bytes(),
        );

        add_usb_device(tmp.path(), "3-5", "0c45", "6a10", Some("Camera"));
        add_usb_interface(tmp.path(), "3-5", 0, "0e", "01", Some("uvcvideo"));
        put(
            tmp.path(),
            "sys/bus/usb/devices/3-5/idProduct",
            &[0xff, 0xfe, b'\n'],
        );

        add_usb_device(tmp.path(), "3-6", "0c45", "6a10", Some("Camera"));
        add_usb_interface(tmp.path(), "3-6", 0, "0e", "01", Some("uvcvideo"));
        put(tmp.path(), "sys/bus/usb/devices/3-6/idProduct", b"12\n");

        assert!(scan(tmp.path()).devices.is_empty());
    }

    #[test]
    fn test_usb_product_too_long_or_not_utf8_is_ignored() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "3-4", "0c45", "6a10", None);
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));
        put(
            tmp.path(),
            "sys/bus/usb/devices/3-4/product",
            "IR ".repeat(100).as_bytes(),
        );

        add_usb_device(tmp.path(), "3-5", "0c45", "6a11", None);
        add_usb_interface(tmp.path(), "3-5", 0, "0e", "01", Some("uvcvideo"));
        put(
            tmp.path(),
            "sys/bus/usb/devices/3-5/product",
            &[b'I', b'R', 0xff, 0xfe],
        );

        let scan = scan(tmp.path());
        // The product text is ignored, so neither is taken for infrared and
        // both are named by their ids.
        let long = find(&scan, "usb:3-4");
        assert_eq!(long.class_family, Some(Family::Camera));
        assert_eq!(long.name, "0c45:6a10");
        let bad = find(&scan, "usb:3-5");
        assert_eq!(bad.class_family, Some(Family::Camera));
        assert_eq!(bad.name, "0c45:6a11");
    }

    #[test]
    fn test_usb_product_at_the_limit_is_kept() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(
            tmp.path(),
            "3-4",
            "0c45",
            "6a10",
            Some("a".repeat(TEXT_ATTR_MAX).as_str()),
        );
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));

        assert_eq!(
            find(&scan(tmp.path()), "usb:3-4").name,
            "a".repeat(TEXT_ATTR_MAX)
        );
    }

    #[test]
    fn test_usb_text_is_cleaned() {
        let tmp = TempDir::new().unwrap();
        add_usb_device(tmp.path(), "3-4", "0c45", "6a10", None);
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));
        put(
            tmp.path(),
            "sys/bus/usb/devices/3-4/product",
            b"Web\x00cam\x07 \x1b[0m\n",
        );

        assert_eq!(find(&scan(tmp.path()), "usb:3-4").name, "Webcam [0m");
    }

    #[test]
    fn test_clean_text_removes_controls_and_marks() {
        assert_eq!(clean_text("  A\tB\nC\u{7}D  "), "ABCD");
        assert_eq!(clean_text("evil\u{202E}name"), "evilname");
        assert_eq!(clean_text("\u{1b}\u{7f}"), "");
    }

    // Every invisible format character of the ranges named is dropped, the
    // visible text around it is kept, and a character next to a range stays.
    #[test]
    fn test_clean_text_drops_every_invisible_format_range() {
        let ranges = [
            (0x00AD, 0x00AD),
            (0x061C, 0x061C),
            (0x200B, 0x200F),
            (0x202A, 0x202E),
            (0x2060, 0x2064),
            (0x2066, 0x2069),
            (0xFEFF, 0xFEFF),
            (0xE0000, 0xE007F),
        ];
        for (first, last) in ranges {
            for code in first..=last {
                let c = char::from_u32(code).unwrap();
                assert_eq!(clean_text(&format!("A{c}B")), "AB", "U+{code:04X}");
            }
        }
        for code in [0xAC_u32, 0x61B, 0x200A, 0x2065, 0xE0080] {
            let raw = format!("A{}B", char::from_u32(code).unwrap());
            assert_eq!(clean_text(&raw), raw, "U+{code:04X}");
        }
        assert_eq!(clean_text("\u{2060}\u{FEFF}  "), "");
    }

    #[test]
    fn test_clean_text_cuts_on_a_char_boundary() {
        let long = format!("a{}", "\u{e9}".repeat(100));
        let cut = clean_text(&long);
        // 1 + 63 two-byte characters: the 64th would end at 129 bytes.
        assert_eq!(cut.len(), 127);
        assert!(cut.is_char_boundary(cut.len()));
        assert_eq!(clean_text(&"b".repeat(300)).len(), TEXT_MAX);
    }

    #[test]
    fn test_pci_name_from_pci_ids_is_cleaned() {
        let tmp = TempDir::new().unwrap();
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);
        put(
            tmp.path(),
            "usr/share/hwdata/pci.ids",
            b"8086  Intel\x07 Corporation\n\t46a6  GPU\x1b[0m\n",
        );

        assert_eq!(
            find(&scan(tmp.path()), "pci:0000:00:02.0").name,
            "Intel Corporation GPU[0m"
        );
    }

    #[test]
    fn test_driver_link_is_read_not_followed() {
        let tmp = TempDir::new().unwrap();
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);
        // The target does not exist: following it would fail.
        symlink(
            "/nonexistent/place/drivers/i915",
            tmp.path().join("sys/bus/pci/devices/0000:00:02.0/driver"),
        )
        .unwrap();

        assert_eq!(
            find(&scan(tmp.path()), "pci:0000:00:02.0")
                .driver
                .as_deref(),
            Some("i915")
        );
    }

    #[test]
    fn test_list_names_is_bounded_and_sorted() {
        let tmp = TempDir::new().unwrap();
        for i in 0..(MAX_DIR_ENTRIES + 10) {
            fs::create_dir(tmp.path().join(format!("d{i:05}"))).unwrap();
        }

        let names = list_names(tmp.path());
        assert_eq!(names.len(), MAX_DIR_ENTRIES);
        assert!(names.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn test_list_names_drops_odd_names() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("0000:00:02.0")).unwrap();
        fs::create_dir(tmp.path().join("bad name")).unwrap();
        fs::create_dir(tmp.path().join("bad\u{202E}name")).unwrap();

        assert_eq!(list_names(tmp.path()), vec!["0000:00:02.0".to_string()]);
    }

    #[test]
    fn test_pci_rows_come_before_usb_rows_sorted_by_id() {
        let tmp = TempDir::new().unwrap();
        add_pci(tmp.path(), "0000:00:05.0", "8086", "7d19", "0480", None);
        add_pci(tmp.path(), "0000:00:02.0", "8086", "46a6", "0300", None);
        add_usb_device(tmp.path(), "3-4", "0c45", "6a10", Some("Camera"));
        add_usb_interface(tmp.path(), "3-4", 0, "0e", "01", Some("uvcvideo"));

        let ids: Vec<String> = scan(tmp.path()).devices.into_iter().map(|d| d.id).collect();
        assert_eq!(ids, ["pci:0000:00:02.0", "pci:0000:00:05.0", "usb:3-4"]);
    }

    #[test]
    fn test_bus_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&Bus::Pci).unwrap(), "\"pci\"");
        assert_eq!(serde_json::to_string(&Bus::Usb).unwrap(), "\"usb\"");
        assert_eq!(serde_json::to_string(&Bus::Acpi).unwrap(), "\"acpi\"");
        assert_eq!(Bus::Acpi.as_str(), "acpi");
    }
}
