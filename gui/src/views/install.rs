use iced::widget::column;
use iced::Element;

use hyprnux_ui::components;
use hyprnux_ui::icons::IconName;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;

use crate::app::Message;
use crate::settings_link::{Access, DROPLETS_PAGE};
use crate::types::AppData;

pub fn view<'a>(
    data: &'a AppData,
    access: Access,
    theme: &'a HyprnuxTheme,
) -> Element<'a, Message> {
    let summary_text = format!("{} droplets will be applied", data.resolved_droplets.len());
    let summary = components::section(
        "What will be installed:",
        primitives::body(&summary_text, theme),
        theme,
    );

    let mut plan_list = column![].spacing(theme.spacing().sm);

    if data.resolved_droplets.is_empty() {
        plan_list = plan_list.push(components::empty_state(
            IconName::Package,
            "No droplets to install",
            "Your system is up to date or no matching droplets found.",
            None::<Element<'_, Message>>,
            theme,
        ));
    } else {
        for droplet in &data.resolved_droplets {
            let name_str = droplet.name.to_string();
            let mut details = column![
                primitives::heading(&name_str, primitives::HeadingLevel::Small, theme),
                primitives::caption(&droplet.description, theme),
            ]
            .spacing(theme.spacing().xxs);

            if !droplet.packages.install.is_empty() {
                let packages: Vec<&str> = droplet
                    .packages
                    .install
                    .iter()
                    .map(|p| p.as_str())
                    .collect();
                details = details.push(primitives::label_text(
                    &format!("Packages: {}", packages.join(", ")),
                    theme,
                ));
            }

            if !droplet.patches.is_empty() {
                details = details.push(primitives::label_text(
                    &format!("Patches: {} files", droplet.patches.len()),
                    theme,
                ));
            }

            let script_count = [
                droplet.scripts.pre_apply.as_ref(),
                droplet.scripts.post_apply.as_ref(),
                droplet.scripts.pre_remove.as_ref(),
                droplet.scripts.post_remove.as_ref(),
            ]
            .iter()
            .filter(|s| s.is_some())
            .count();

            if script_count > 0 {
                details = details.push(primitives::label_text(
                    &format!("Scripts: {} to run", script_count),
                    theme,
                ));
            }

            plan_list = plan_list.push(components::card(details, theme));
        }
    }

    let warning = components::alert(
        IconName::WarningCircle,
        access.install_text(),
        components::AlertVariant::Warning,
        None,
        theme,
    );

    let mut notice = column![warning].spacing(theme.spacing().sm);
    if let Some(label) = access.open_button() {
        notice = notice.push(primitives::button(
            label,
            primitives::ButtonVariant::Secondary,
            Message::OpenSettings(Some(DROPLETS_PAGE)),
            theme,
        ));
    }

    let install_button = primitives::button(
        "Start Installation (Preview Only)",
        primitives::ButtonVariant::Primary,
        Message::StartInstall,
        theme,
    );

    components::page(
        "Installation Plan",
        column![
            summary,
            components::themed_scrollable(plan_list, theme),
            notice,
            install_button,
        ]
        .spacing(theme.spacing().md),
        theme,
    )
}
