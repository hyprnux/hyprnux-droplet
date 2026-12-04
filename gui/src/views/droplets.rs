use iced::widget::{column, row};
use iced::Element;

use hyprnux_ui::components;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;
use hyprnux_ui::tokens::colors::SemanticColor;

use crate::app::Message;
use crate::types::AppData;

pub fn view<'a>(data: &'a AppData, theme: &'a HyprnuxTheme) -> Element<'a, Message> {
    let total_text = format!("Total: {}", data.available_droplets.len());
    let active_text = format!("Active: {}", data.active_droplets_count());
    let matching_text = format!("Matching: {}", data.matching_droplets_count());

    let stats = row![
        primitives::body(&total_text, theme),
        primitives::body(&active_text, theme),
        primitives::body(&matching_text, theme),
    ]
    .spacing(theme.spacing().lg);

    let mut droplet_list = column![].spacing(theme.spacing().sm);

    for droplet_info in &data.available_droplets {
        let (badge_label, badge_color) = if droplet_info.is_active {
            ("ACTIVE", SemanticColor::Success)
        } else if droplet_info.is_matching {
            ("MATCH", SemanticColor::Info)
        } else {
            ("AVAILABLE", SemanticColor::Accent)
        };

        let name_str = droplet_info.droplet.name.to_string();
        // The source as `hyprnux-droplet list` prints it.
        let version_info = format!(
            "v{} · {}",
            droplet_info.droplet.version, droplet_info.source
        );

        let action = if droplet_info.is_active {
            primitives::button(
                "Disable",
                primitives::ButtonVariant::Secondary,
                Message::DisableDroplet(name_str.clone()),
                theme,
            )
        } else {
            primitives::button(
                "Enable",
                primitives::ButtonVariant::Primary,
                Message::EnableDroplet(name_str.clone()),
                theme,
            )
        };

        let left = column![
            row![
                primitives::heading(&name_str, primitives::HeadingLevel::Small, theme),
                components::badge(badge_label, badge_color, theme),
            ]
            .spacing(theme.spacing().sm)
            .align_y(iced::Alignment::Center),
            primitives::caption(&droplet_info.droplet.description, theme),
            primitives::label_text(&version_info, theme),
        ]
        .spacing(theme.spacing().xxs);

        droplet_list = droplet_list.push(components::list_card(left, action, theme));
    }

    // What `hyprnux-droplet list` prints on stderr, e.g. a system droplet
    // the local folder provides.
    for notice in &data.notices {
        droplet_list = droplet_list.push(primitives::caption(notice, theme));
    }

    components::page(
        "Available Droplets",
        column![stats, components::themed_scrollable(droplet_list, theme)]
            .spacing(theme.spacing().lg),
        theme,
    )
}
