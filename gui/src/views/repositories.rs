use iced::widget::column;
use iced::Element;

use hyprnux_ui::components;
use hyprnux_ui::icons::IconName;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;
use hyprnux_ui::tokens::colors::SemanticColor;

use crate::app::Message;
use crate::types::AppData;

pub fn view<'a>(data: &'a AppData, theme: &'a HyprnuxTheme) -> Element<'a, Message> {
    let sync_button = primitives::button_with_icon(
        IconName::ArrowsClockwise,
        "Sync All Repositories",
        primitives::ButtonVariant::Secondary,
        Message::SyncRepositories,
        theme,
    );

    let mut repo_list = column![].spacing(theme.spacing().md);

    for repo in &data.config.repos {
        let (badge_label, badge_color) = if repo.enabled {
            ("Enabled", SemanticColor::Success)
        } else {
            ("Disabled", SemanticColor::Accent)
        };

        let branch_text = repo.branch.as_deref().unwrap_or("main");
        let name_str = repo.name.to_string();
        let branch_label = format!("Branch: {}", branch_text);

        let left = column![
            primitives::heading(&name_str, primitives::HeadingLevel::Small, theme),
            primitives::mono(&repo.url, theme),
            primitives::label_text(&branch_label, theme),
        ]
        .spacing(theme.spacing().xxs);

        let right = column![
            components::badge(badge_label, badge_color, theme),
            primitives::button(
                "Remove",
                primitives::ButtonVariant::Danger,
                Message::RemoveRepository(repo.name.to_string()),
                theme
            ),
        ]
        .spacing(theme.spacing().xs);

        repo_list = repo_list.push(components::list_card(left, right, theme));
    }

    let info = components::section(
        "Repository Management",
        column![
            primitives::caption(
                "Repositories contain droplet definitions for hardware optimization.",
                theme
            ),
            primitives::mono("hyprnux-droplet repo add <name> <url>", theme),
        ]
        .spacing(theme.spacing().xxs),
        theme,
    );

    components::page_with(
        "Repositories",
        column![components::themed_scrollable(repo_list, theme), info,].spacing(theme.spacing().md),
        components::PageOptions {
            actions: Some(sync_button),
            ..Default::default()
        },
        theme,
    )
}
