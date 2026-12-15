use iced::widget::column;
use iced::Element;

use hyprnux_ui::components;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;

use crate::app::Message;
use crate::settings_link::Access;
use crate::types::AppData;

pub fn view<'a>(
    data: &'a AppData,
    access: Access,
    theme: &'a HyprnuxTheme,
) -> Element<'a, Message> {
    let mut repo_list = column![].spacing(theme.spacing().md);

    for dir in &data.config.local_dirs {
        let path = dir.display().to_string();
        let left = column![primitives::mono(&path, theme)];
        let right: Element<'_, Message> = column![].into();
        repo_list = repo_list.push(components::list_card(left, right, theme));
    }

    let intro = primitives::caption(
        "Repositories contain droplet definitions for hardware optimization.",
        theme,
    );
    let mut info_lines = column![intro].spacing(theme.spacing().xxs);
    if let Some(note) = access.sources_note() {
        info_lines = info_lines.push(primitives::body(note, theme));
    }
    if let Some(label) = access.open_button() {
        info_lines = info_lines.push(primitives::button(
            label,
            primitives::ButtonVariant::Secondary,
            Message::OpenSettings(None),
            theme,
        ));
    }

    let info = components::section("Repository Management", info_lines, theme);

    components::page_with(
        "Repositories",
        column![components::themed_scrollable(repo_list, theme), info,].spacing(theme.spacing().md),
        components::PageOptions::default(),
        theme,
    )
}
