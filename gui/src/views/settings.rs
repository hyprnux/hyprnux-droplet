use iced::widget::column;
use iced::Element;

use hyprnux_droplet_core::core::discovery::Trust;
use hyprnux_droplet_core::core::edition::Edition;
use hyprnux_ui::components;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;

use crate::app::Message;
use crate::types::AppData;

pub fn view<'a>(data: &'a AppData, theme: &'a HyprnuxTheme) -> Element<'a, Message> {
    let appearance = components::section(
        "Appearance",
        column![
            primitives::button(
                "Toggle Dark/Light Theme",
                primitives::ButtonVariant::Secondary,
                Message::ToggleTheme,
                theme
            ),
            primitives::caption(
                "Current theme will switch between dark and light modes",
                theme
            ),
        ]
        .spacing(theme.spacing().xs),
        theme,
    );

    let cache_path = data.config.cache_dir.display().to_string();
    let cache_info = components::section(
        "Cache Directory",
        primitives::mono(&cache_path, theme),
        theme,
    );

    let applied_count = data.state.applied_droplets.len().to_string();
    let history_count = data.state.history.len().to_string();
    let state_info = components::section(
        "State Information",
        column![
            components::key_value("Applied droplets", &applied_count, theme),
            components::key_value("History entries", &history_count, theme),
        ]
        .spacing(theme.spacing().xs),
        theme,
    );

    let edition = match Edition::for_reading(std::path::Path::new("/"), &Trust::root_only()) {
        Ok(edition) => edition.to_string(),
        Err(error) => format!("unknown ({error})"),
    };
    let edition_info = components::section("Edition", primitives::body(&edition, theme), theme);

    let about = components::section(
        "About Hyprnux Droplet",
        column![
            components::key_value("Version", "0.1.0", theme),
            primitives::caption("Hardware optimization droplets for Hyprnux", theme),
            primitives::divider(theme),
            primitives::label_text("Configuration files:", theme),
            primitives::mono("/etc/hyprnux/droplets/repos.yaml", theme),
            primitives::mono("/etc/hyprnux/droplets/state.yaml", theme),
        ]
        .spacing(theme.spacing().xs),
        theme,
    );

    components::page(
        "Settings",
        column![appearance, cache_info, state_info, edition_info, about]
            .spacing(theme.spacing().md),
        theme,
    )
}
