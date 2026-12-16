use serde::{Deserialize, Serialize};

use super::family::Family;
use super::hardware::Hardware;
use super::types::{AcpiHid, PciClass, PciDeviceId, PciVendorId};

/// `_STA` bits (ACPI specification, `ACPI_STA_DEVICE_*` in the kernel).
const ACPI_STA_PRESENT: u32 = 0x01;
const ACPI_STA_ENABLED: u32 = 0x02;
const ACPI_STA_FUNCTIONING: u32 = 0x08;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Selector {
    #[serde(rename = "pci")]
    Pci {
        vendor: PciVendorId,
        #[serde(skip_serializing_if = "Option::is_none")]
        device: Option<PciDeviceId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        class: Option<PciClass>,
        #[serde(default)]
        not: bool,
    },
    #[serde(rename = "dmi")]
    Dmi {
        #[serde(skip_serializing_if = "Option::is_none")]
        sys_vendor: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        product_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        bios_version: Option<String>,
    },
    #[serde(rename = "cpu")]
    Cpu {
        #[serde(skip_serializing_if = "Option::is_none")]
        vendor: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        family: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<u32>,
    },
    #[serde(rename = "or")]
    Or { or: Vec<Selector> },
    #[serde(rename = "acpi")]
    Acpi(AcpiSelector),
    #[serde(rename = "family")]
    Family(FamilySelector),
}

/// `type: family`: true when the machine has a device of this family that
/// the hardware scan can name. Unknown fields are refused, and `family` is
/// required.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FamilySelector {
    pub family: SelectorFamily,
}

/// The families the `family` rule accepts: one word, `fingerprint`. A
/// fingerprint reader is the only device the machine lists by its own table
/// of readers, so the rule takes no other family: `graphics` or `camera`
/// would select almost every machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelectorFamily {
    /// A USB fingerprint reader listed in the hardware database of systemd.
    Fingerprint,
}

impl SelectorFamily {
    /// The family of the inventory this word stands for.
    pub const fn family(self) -> Family {
        match self {
            SelectorFamily::Fingerprint => Family::Fingerprint,
        }
    }
}

impl FamilySelector {
    pub fn matches(&self, hardware: &Hardware) -> bool {
        match self.family {
            SelectorFamily::Fingerprint => hardware.fingerprint_reader,
        }
    }
}

/// `type: acpi`: true when one node of `/sys/bus/acpi/devices` has exactly
/// this `hid` and a status the rule accepts. Unknown fields are refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpiSelector {
    pub hid: AcpiHid,
    #[serde(default)]
    pub status: AcpiStatusRule,
}

/// Which `_STA` values count as a match. A node without `status` (no
/// `_STA`) always matches; a status of 0 never does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AcpiStatusRule {
    /// Bit 0x01 (present) set.
    #[default]
    Present,
    /// Bits 0x01, 0x02 and 0x08 (present, enabled, functioning) all set.
    Functional,
}

impl AcpiStatusRule {
    pub fn accepts(self, status: Option<u32>) -> bool {
        match status {
            None => true,
            Some(0) => false,
            Some(sta) => {
                let mask = match self {
                    AcpiStatusRule::Present => ACPI_STA_PRESENT,
                    AcpiStatusRule::Functional => {
                        ACPI_STA_PRESENT | ACPI_STA_ENABLED | ACPI_STA_FUNCTIONING
                    }
                };
                sta & mask == mask
            }
        }
    }
}

impl Selector {
    pub fn matches(&self, hardware: &Hardware) -> bool {
        match self {
            Selector::Pci {
                vendor,
                device,
                class,
                not,
            } => {
                let found = hardware.pci_devices.iter().any(|d| {
                    d.vendor == *vendor
                        && device.as_ref().is_none_or(|dev| d.device == *dev)
                        && class
                            .as_ref()
                            .is_none_or(|cls| d.class.starts_with(cls.as_str()))
                });
                if *not {
                    !found
                } else {
                    found
                }
            }
            Selector::Dmi {
                sys_vendor,
                product_name,
                bios_version,
            } => {
                sys_vendor
                    .as_ref()
                    .is_none_or(|v| hardware.dmi.sys_vendor.contains(v))
                    && product_name
                        .as_ref()
                        .is_none_or(|p| glob_match(p, &hardware.dmi.product_name))
                    && bios_version
                        .as_ref()
                        .is_none_or(|b| hardware.dmi.bios_version.contains(b))
            }
            Selector::Cpu {
                vendor,
                family,
                model,
            } => {
                vendor
                    .as_ref()
                    .is_none_or(|v| hardware.cpu.vendor_id.contains(v))
                    && family.is_none_or(|f| hardware.cpu.family == f)
                    && model.is_none_or(|m| hardware.cpu.model == m)
            }
            Selector::Or { or } => or.iter().any(|s| s.matches(hardware)),
            Selector::Acpi(acpi) => hardware
                .acpi_devices
                .iter()
                .any(|d| d.hid == acpi.hid && acpi.status.accepts(d.status)),
            Selector::Family(family) => family.matches(hardware),
        }
    }

    #[allow(dead_code)]
    pub fn count_matches(&self, hardware: &Hardware) -> usize {
        match self {
            Selector::Or { or } => or.iter().filter(|s| s.matches(hardware)).count(),
            _ => {
                if self.matches(hardware) {
                    1
                } else {
                    0
                }
            }
        }
    }

    pub fn has_dmi(&self) -> bool {
        matches!(self, Selector::Dmi { .. })
    }

    pub fn has_device_id(&self) -> bool {
        matches!(
            self,
            Selector::Pci {
                device: Some(_),
                ..
            }
        )
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    glob::Pattern::new(pattern).is_ok_and(|p| p.matches(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hardware::{CpuInfo, DmiInfo, PciDevice};

    fn mock_hardware() -> Hardware {
        Hardware {
            pci_devices: vec![
                PciDevice {
                    slot: "0000:01:00.0".to_string(),
                    vendor: PciVendorId::new("10de".to_string()).unwrap(),
                    device: PciDeviceId::new("2684".to_string()).unwrap(),
                    class: PciClass::new("0300".to_string()).unwrap(),
                },
                PciDevice {
                    slot: "0000:00:14.3".to_string(),
                    vendor: PciVendorId::new("8086".to_string()).unwrap(),
                    device: PciDeviceId::new("a0f0".to_string()).unwrap(),
                    class: PciClass::new("0280".to_string()).unwrap(),
                },
            ],
            acpi_devices: Vec::new(),
            fingerprint_reader: false,
            dmi: DmiInfo {
                sys_vendor: "Dell Inc.".to_string(),
                product_name: "Precision 7560".to_string(),
                product_version: String::new(),
                product_family: String::new(),
                bios_version: "1.2.3".to_string(),
            },
            cpu: CpuInfo {
                vendor_id: "GenuineIntel".to_string(),
                family: 6,
                model: 140,
                model_name: "11th Gen Intel(R) Core(TM) i7-11850H".to_string(),
            },
        }
    }

    #[test]
    fn test_pci_selector_vendor_only() {
        let hw = mock_hardware();
        let selector = Selector::Pci {
            vendor: PciVendorId::new("10de".to_string()).unwrap(),
            device: None,
            class: None,
            not: false,
        };
        assert!(selector.matches(&hw));
    }

    #[test]
    fn test_pci_selector_vendor_and_device() {
        let hw = mock_hardware();
        let selector = Selector::Pci {
            vendor: PciVendorId::new("10de".to_string()).unwrap(),
            device: Some(PciDeviceId::new("2684".to_string()).unwrap()),
            class: None,
            not: false,
        };
        assert!(selector.matches(&hw));
    }

    #[test]
    fn test_pci_selector_not() {
        let hw = mock_hardware();
        let selector = Selector::Pci {
            vendor: PciVendorId::new("1002".to_string()).unwrap(),
            device: None,
            class: None,
            not: true,
        };
        assert!(selector.matches(&hw));
    }

    #[test]
    fn test_dmi_selector_glob() {
        let hw = mock_hardware();
        let selector = Selector::Dmi {
            sys_vendor: None,
            product_name: Some("Precision 7*".to_string()),
            bios_version: None,
        };
        assert!(selector.matches(&hw));
    }

    #[test]
    fn test_or_selector() {
        let hw = mock_hardware();
        let selector = Selector::Or {
            or: vec![
                Selector::Pci {
                    vendor: PciVendorId::new("1002".to_string()).unwrap(),
                    device: None,
                    class: None,
                    not: false,
                },
                Selector::Pci {
                    vendor: PciVendorId::new("10de".to_string()).unwrap(),
                    device: None,
                    class: None,
                    not: false,
                },
            ],
        };
        assert!(selector.matches(&hw));
    }

    #[test]
    fn test_cpu_selector() {
        let hw = mock_hardware();
        let selector = Selector::Cpu {
            vendor: Some("GenuineIntel".to_string()),
            family: Some(6),
            model: None,
        };
        assert!(selector.matches(&hw));
    }
}

#[cfg(test)]
mod acpi_tests {
    use super::*;
    use crate::core::droplet::Droplet;
    use crate::core::hardware::AcpiDevice;
    use crate::core::resolver;
    use std::path::{Path, PathBuf};

    /// Hand-made sysfs tree with generic IDs only (no DMI, no CPU file).
    fn fixture_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/sysfs-ipu6")
    }

    fn fixture() -> Hardware {
        Hardware::detect_from(&fixture_root()).unwrap()
    }

    fn acpi(hid: &str, status: AcpiStatusRule) -> Selector {
        Selector::Acpi(AcpiSelector {
            hid: AcpiHid::new(hid.to_string()).unwrap(),
            status,
        })
    }

    fn node(hid: &str, status: Option<u32>) -> AcpiDevice {
        AcpiDevice {
            hid: AcpiHid::new(hid.to_string()).unwrap(),
            status,
        }
    }

    fn with_nodes(nodes: Vec<AcpiDevice>) -> Hardware {
        let mut hw = fixture();
        hw.acpi_devices = nodes;
        hw
    }

    #[test]
    fn test_acpi_present_node_matches() {
        assert!(acpi("OVTI08F4", AcpiStatusRule::Present).matches(&fixture()));
    }

    #[test]
    fn test_acpi_status_zero_never_matches() {
        let hw = fixture();
        assert!(!acpi("INT3472", AcpiStatusRule::Present).matches(&hw));
        assert!(!acpi("INT3472", AcpiStatusRule::Functional).matches(&hw));
    }

    #[test]
    fn test_acpi_one_instance_out_of_several_is_enough() {
        let hw = with_nodes(vec![node("INT3472", Some(0)), node("INT3472", Some(15))]);
        assert!(acpi("INT3472", AcpiStatusRule::Present).matches(&hw));
    }

    #[test]
    fn test_acpi_missing_status_counts_as_present() {
        let hw = fixture();
        for hid in ["INTC10B2", "INTC10B3"] {
            assert!(acpi(hid, AcpiStatusRule::Present).matches(&hw));
            assert!(acpi(hid, AcpiStatusRule::Functional).matches(&hw));
        }
    }

    #[test]
    fn test_acpi_unknown_hid_does_not_match() {
        assert!(!acpi("PNP0C02", AcpiStatusRule::Present).matches(&fixture()));
    }

    #[test]
    fn test_acpi_status_rules() {
        use AcpiStatusRule::{Functional, Present};
        assert!(!Present.accepts(Some(8)));
        assert!(Functional.accepts(Some(11)));
        assert!(!Functional.accepts(Some(3)));
        assert!(Present.accepts(Some(1)));
        assert!(Present.accepts(Some(15)));
        assert!(Functional.accepts(Some(15)));
        assert!(!Present.accepts(Some(0)));
        assert!(!Functional.accepts(Some(0)));
        assert!(Present.accepts(None));
        assert!(Functional.accepts(None));

        let hw = with_nodes(vec![node("PNP0C02", Some(8))]);
        assert!(!acpi("PNP0C02", Present).matches(&hw));
    }

    #[test]
    fn test_acpi_yaml_default_status_is_present() {
        let selector: Selector = serde_yaml::from_str("type: acpi\nhid: OVTI08F4\n").unwrap();
        assert_eq!(selector, acpi("OVTI08F4", AcpiStatusRule::Present));

        let selector: Selector =
            serde_yaml::from_str("type: acpi\nhid: OVTI08F4\nstatus: functional\n").unwrap();
        assert_eq!(selector, acpi("OVTI08F4", AcpiStatusRule::Functional));
    }

    #[test]
    fn test_acpi_yaml_round_trip() {
        let selector = acpi("OVTI08F4", AcpiStatusRule::Functional);
        let yaml = serde_yaml::to_string(&selector).unwrap();
        assert!(yaml.contains("type: acpi"));
        let back: Selector = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back, selector);
    }

    #[test]
    fn test_acpi_yaml_invalid_hid_refused() {
        for hid in ["ovti08f4", "OVTI08F", "\"OVTI*\""] {
            let yaml = format!("type: acpi\nhid: {hid}\n");
            assert!(
                serde_yaml::from_str::<Selector>(&yaml).is_err(),
                "{hid} should be refused"
            );
        }
    }

    // ACPI part; the DMI glob check is left for later.
    #[test]
    fn test_acpi_yaml_unknown_field_refused() {
        for extra in ["vendor: \"8086\"", "uid: \"0\"", "glob: true"] {
            let yaml = format!("type: acpi\nhid: OVTI08F4\n{extra}\n");
            assert!(
                serde_yaml::from_str::<Selector>(&yaml).is_err(),
                "{extra} should be refused"
            );
        }
        let yaml = "type: acpi\nhid: OVTI08F4\nstatus: enabled\n";
        assert!(serde_yaml::from_str::<Selector>(yaml).is_err());
    }

    #[test]
    fn test_pci_and_acpi_selectors_together() {
        let yaml = r#"
name: ipu6-test
version: 1
description: "Test"
selectors:
  - type: pci
    vendor: "8086"
    device: "7d19"
  - type: acpi
    hid: OVTI08F4
"#;
        let droplet: Droplet = serde_yaml::from_str(yaml).unwrap();
        droplet.validate().unwrap();
        let droplets = [droplet];

        let hw = fixture();
        let result =
            resolver::resolve(&droplets, &hw, crate::core::edition::Edition::Community).unwrap();
        assert_eq!(result.to_apply.len(), 1);

        let mut no_acpi = hw.clone();
        no_acpi.acpi_devices.clear();
        let result = resolver::resolve(
            &droplets,
            &no_acpi,
            crate::core::edition::Edition::Community,
        )
        .unwrap();
        assert!(result.to_apply.is_empty());

        let mut no_pci = hw;
        no_pci.pci_devices.clear();
        let result =
            resolver::resolve(&droplets, &no_pci, crate::core::edition::Edition::Community)
                .unwrap();
        assert!(result.to_apply.is_empty());
    }
}

#[cfg(test)]
mod family_tests {
    use super::*;
    use crate::core::droplet::Droplet;
    use crate::core::hardware::{CpuInfo, DmiInfo};
    use crate::core::resolver;

    fn machine(fingerprint_reader: bool) -> Hardware {
        Hardware {
            pci_devices: Vec::new(),
            acpi_devices: Vec::new(),
            fingerprint_reader,
            dmi: DmiInfo {
                sys_vendor: String::new(),
                product_name: String::new(),
                product_version: String::new(),
                product_family: String::new(),
                bios_version: String::new(),
            },
            cpu: CpuInfo {
                vendor_id: String::new(),
                family: 0,
                model: 0,
                model_name: String::new(),
            },
        }
    }

    fn fingerprint() -> Selector {
        Selector::Family(FamilySelector {
            family: SelectorFamily::Fingerprint,
        })
    }

    #[test]
    fn test_family_yaml_is_read() {
        let selector: Selector =
            serde_yaml::from_str("type: family\nfamily: fingerprint\n").unwrap();
        assert_eq!(selector, fingerprint());
        assert_eq!(SelectorFamily::Fingerprint.family(), Family::Fingerprint);
    }

    #[test]
    fn test_family_yaml_round_trip() {
        let yaml = serde_yaml::to_string(&fingerprint()).unwrap();
        assert!(yaml.contains("type: family"), "{yaml}");
        assert!(yaml.contains("family: fingerprint"), "{yaml}");
        let back: Selector = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back, fingerprint());
    }

    #[test]
    fn test_family_yaml_refuses_unknown_field_and_missing_family() {
        for yaml in [
            "type: family\nfamily: fingerprint\nvendor: \"27c6\"\n",
            "type: family\nfamily: fingerprint\nnot: true\n",
            "type: family\n",
            "type: family\nvendor: \"27c6\"\n",
        ] {
            assert!(
                serde_yaml::from_str::<Selector>(yaml).is_err(),
                "{yaml:?} should be refused"
            );
        }
    }

    #[test]
    fn test_family_yaml_accepts_only_fingerprint() {
        for word in ["camera", "infrared", "graphics", "wifi", "audio", "scanner"] {
            let yaml = format!("type: family\nfamily: {word}\n");
            assert!(
                serde_yaml::from_str::<Selector>(&yaml).is_err(),
                "family: {word} should be refused"
            );
        }
        for word in ["Fingerprint", "\"\"", "[fingerprint]"] {
            let yaml = format!("type: family\nfamily: {word}\n");
            assert!(
                serde_yaml::from_str::<Selector>(&yaml).is_err(),
                "family: {word} should be refused"
            );
        }
    }

    #[test]
    fn test_family_matches_only_with_a_reader() {
        assert!(fingerprint().matches(&machine(true)));
        assert!(!fingerprint().matches(&machine(false)));
    }

    #[test]
    fn test_family_inside_or() {
        let yaml = r#"
type: or
or:
  - type: pci
    vendor: "10de"
  - type: family
    family: fingerprint
"#;
        let selector: Selector = serde_yaml::from_str(yaml).unwrap();
        assert!(selector.matches(&machine(true)));
        assert!(!selector.matches(&machine(false)));
    }

    #[test]
    fn test_family_in_a_droplet_file_loads() {
        let yaml = r#"
name: reader-test
version: 1
description: "Test"
selectors:
  - type: family
    family: fingerprint
"#;
        let droplet: Droplet = serde_yaml::from_str(yaml).unwrap();
        droplet.validate().unwrap();
        let droplets = [droplet];
        let edition = crate::core::edition::Edition::Community;

        let result = resolver::resolve(&droplets, &machine(true), edition).unwrap();
        assert_eq!(result.to_apply.len(), 1);
        let result = resolver::resolve(&droplets, &machine(false), edition).unwrap();
        assert!(result.to_apply.is_empty());
    }
}
