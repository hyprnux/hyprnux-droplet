use iced::widget::{column, row};
use iced::Element;

use hyprnux_ui::components;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;

use crate::app::Message;
use crate::types::AppData;

pub fn view<'a>(data: &'a AppData, theme: &'a HyprnuxTheme) -> Element<'a, Message> {
    let gpu_count = data
        .hardware
        .pci_devices
        .iter()
        .filter(|d| d.class.to_string().starts_with("03"))
        .count()
        .to_string();
    let active_count = data.active_droplets_count().to_string();
    let matching_count = data.matching_droplets_count().to_string();
    let available_count = data.available_droplets.len().to_string();
    let applied_text = format!(
        "{} droplets currently applied",
        data.state.applied_droplets.len()
    );

    let hardware_summary = components::section(
        "Hardware Summary",
        column![
            components::key_value("CPU", &data.hardware.cpu.model_name, theme),
            components::key_value("GPU Devices", &gpu_count, theme),
            components::key_value("System", &data.hardware.dmi.product_name, theme),
        ]
        .spacing(theme.spacing().xs),
        theme,
    );

    let stats = row![
        components::stat_card("ACTIVE", &active_count, "Droplets", theme),
        components::stat_card("MATCHING", &matching_count, "Droplets", theme),
        components::stat_card("AVAILABLE", &available_count, "Total", theme),
    ]
    .spacing(theme.spacing().md);

    let quick_actions = components::section(
        "Quick Actions",
        column![
            primitives::button(
                "Refresh Data",
                primitives::ButtonVariant::Secondary,
                Message::Refresh,
                theme
            ),
            primitives::button(
                "Install Droplets",
                primitives::ButtonVariant::Primary,
                Message::StartInstall,
                theme
            ),
        ]
        .spacing(theme.spacing().xs),
        theme,
    );

    let recent_activity = components::section(
        "Recent Activity",
        primitives::body(&applied_text, theme),
        theme,
    );

    components::page_with(
        "Dashboard",
        column![
            hardware_summary,
            stats,
            row![quick_actions, recent_activity].spacing(theme.spacing().md),
        ]
        .spacing(theme.spacing().lg),
        components::PageOptions {
            wide: true,
            ..Default::default()
        },
        theme,
    )
}
