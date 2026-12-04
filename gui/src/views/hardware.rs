use iced::widget::column;
use iced::Element;

use hyprnux_ui::components;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;

use crate::app::Message;
use crate::types::AppData;

pub fn view<'a>(data: &'a AppData, theme: &'a HyprnuxTheme) -> Element<'a, Message> {
    let family = data.hardware.cpu.family.to_string();
    let model_id = data.hardware.cpu.model.to_string();

    let cpu_section = components::section(
        "CPU Information",
        column![
            components::key_value("Model", &data.hardware.cpu.model_name, theme),
            components::key_value("Vendor", &data.hardware.cpu.vendor_id, theme),
            components::key_value("Family", &family, theme),
            components::key_value("Model ID", &model_id, theme),
        ]
        .spacing(theme.spacing().xs),
        theme,
    );

    let dmi_section = components::section(
        "System Information (DMI)",
        column![
            components::key_value("Vendor", &data.hardware.dmi.sys_vendor, theme),
            components::key_value("Product", &data.hardware.dmi.product_name, theme),
            components::key_value("BIOS Version", &data.hardware.dmi.bios_version, theme),
        ]
        .spacing(theme.spacing().xs),
        theme,
    );

    let mut pci_items = column![].spacing(theme.spacing().xs);
    for device in &data.hardware.pci_devices {
        let class_str = device.class.to_string();
        let device_type = if class_str.starts_with("03") {
            "GPU"
        } else if class_str.starts_with("02") {
            "Network"
        } else if class_str.starts_with("01") {
            "Storage"
        } else if class_str.starts_with("04") {
            "Audio"
        } else {
            "Device"
        };

        let title = format!("{} {}", device_type, device.slot);
        let detail = format!(
            "Vendor: {} | Device: {} | Class: {}",
            device.vendor, device.device, device.class
        );

        pci_items = pci_items.push(components::list_card(
            column![
                primitives::body(&title, theme),
                primitives::caption(&detail, theme),
            ]
            .spacing(theme.spacing().xxs),
            primitives::label_text(&class_str, theme),
            theme,
        ));
    }

    let pci_section = components::section(
        "PCI Devices",
        components::themed_scrollable(pci_items, theme),
        theme,
    );

    let matching_text = format!(
        "{} droplets match your hardware configuration",
        data.matching_droplets_count()
    );
    let matching_info = components::section(
        "Matching Droplets",
        primitives::body(&matching_text, theme),
        theme,
    );

    components::page(
        "Hardware Detection",
        column![cpu_section, dmi_section, pci_section, matching_info].spacing(theme.spacing().md),
        theme,
    )
}
