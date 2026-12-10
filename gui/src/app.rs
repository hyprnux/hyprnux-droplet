use iced::widget::{column, container, row, Space};
use iced::{Element, Length, Subscription, Task, Theme};

use hyprnux_ui::appearance::{self, Appearance, ColorScheme};
use hyprnux_ui::chrome;
use hyprnux_ui::components::{self, NavStyle, ShellComposition};
use hyprnux_ui::icons::IconName;
use hyprnux_ui::primitives;
use hyprnux_ui::theme::HyprnuxTheme;

use crate::settings_link::{self, Access};
use crate::types::{AppData, DropletInfo};
use crate::views::{dashboard, droplets, hardware, install, repositories, settings};

/// The Wayland `app_id`, named after the launcher entry
/// (`hyprnux-droplet.desktop`) so the shell bar finds its name and icon.
const APP_ID: &str = "hyprnux-droplet";

// `DataLoaded`'s `AppData` payload makes this enum's largest variant
// meaningfully bigger than the rest; boxing it would touch every
// `Task::perform(load_data(), Message::DataLoaded)` call site for a
// memory-size lint with no correctness upside here, so it's allowed rather
// than restructured.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Message {
    ViewChanged(View),
    Refresh,
    DataLoaded(Result<AppData, String>),

    // Install actions
    StartInstall,
    InstallComplete(Result<(), String>),

    // Droplet actions
    EnableDroplet(String),
    DisableDroplet(String),
    DropletActionComplete(Result<(), String>),

    // Repository actions — mutation actions are not implemented in the
    // GUI (they show where to make the change), so some of these
    // variants have no dispatch site yet.
    SyncRepositories,
    #[allow(dead_code)]
    ShowAddRepositoryDialog,
    AddRepositoryNameChanged(String),
    AddRepositoryUrlChanged(String),
    ConfirmAddRepository,
    CancelAddRepository,
    #[allow(dead_code)]
    AddRepository(String, String),
    RemoveRepository(String),
    #[allow(dead_code)]
    ToggleRepository(String),
    RepositoryActionComplete(Result<(), String>),

    /// The button that opens Settings, on the page given or on its grid.
    OpenSettings(Option<&'static str>),

    // Window chrome — real state/dispatch controller, shared mechanism
    // with `hyprnux-ui`'s showcase and `hyprnux-settings`.
    Chrome(chrome::Msg),
    /// An edge/corner of `resize_frame` was pressed.
    ResizeWindow(iced::window::Direction),
    /// A window closed. `iced::daemon` never quits on its own, so the
    /// process exits here once its one window is gone.
    WindowClosed(iced::window::Id),

    // Theme
    ToggleTheme,
    ThemeSignaled,
    /// The `designSystem` cascade reloaded (initial load, or a live edit
    /// picked up by the inotify watcher) — see
    /// `hyprnux_ui::appearance::watch::subscription`.
    AppearanceChanged(Appearance),
    /// The desktop portal's dark/light preference changed — resolves
    /// `Appearance::theme: ThemeMode::System`.
    SystemColorSchemeChanged(ColorScheme),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Dashboard,
    Hardware,
    Droplets,
    Install,
    Repositories,
    Settings,
}

impl View {
    /// The composed shell's content-page header title (see `view()`) — no
    /// `ShellComposition` draws a separate window-wide title strip, so this
    /// is now the only place the current view's name renders (see
    /// the shell composition section of `hyprnux-ui`'s CONTRIBUTING.md).
    fn title(&self) -> &'static str {
        match self {
            View::Dashboard => "Dashboard",
            View::Hardware => "Hardware",
            View::Droplets => "Droplets",
            View::Install => "Install",
            View::Repositories => "Repositories",
            View::Settings => "Settings",
        }
    }
}

pub struct DropletApp {
    window_id: iced::window::Id,
    current_view: View,
    data: Option<AppData>,
    loading: bool,
    error_message: Option<String>,
    success_message: Option<String>,
    hyprnux_theme: HyprnuxTheme,
    controller: chrome::Controller,
    show_add_repo_dialog: bool,
    add_repo_name: String,
    add_repo_url: String,
    /// The last cascade-loaded (or live-reloaded) appearance — kept
    /// around so a `SystemColorSchemeChanged` on its own can re-resolve
    /// `ThemeMode::System` without needing to re-read the config files.
    appearance: Appearance,
    /// The desktop portal's last-known preference; `None` until the
    /// first `SystemColorSchemeChanged`/one-shot answer arrives.
    system_scheme: Option<ColorScheme>,
    /// The language and whether Settings is installed, read once at
    /// startup.
    access: Access,
}

impl DropletApp {
    pub fn new(has_compositor_blur: bool) -> (Self, Task<Message>) {
        let (window_id, open_window) = iced::window::open(iced::window::Settings {
            size: iced::Size::new(1200.0, 800.0),
            min_size: Some(iced::Size::new(1000.0, 600.0)),
            decorations: false,
            transparent: true,
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: APP_ID.to_string(),
                ..Default::default()
            },
            ..Default::default()
        });

        let appearance = appearance::cascade::load();
        let mut hyprnux_theme = HyprnuxTheme::new(has_compositor_blur);
        hyprnux_theme.apply_appearance(&appearance, None);

        // Every task below that touches the window is chained on
        // `open_window` itself rather than batched alongside it as an
        // independent sibling: `iced_winit` only starts acting on
        // window-scoped requests once its `WindowManager` actually knows
        // about `window_id`, which isn't true until `open_window` resolves.
        // Mirrors the identical `.then(...)` chain of the `hyprnux-ui` showcase.
        // (The fonts come from `main.rs`'s builder `.font(..)`, loaded
        // before the first frame.) `hyprnux_ui::subsurface::attach` makes this
        // window's `glass_item`s (if this GUI ever grows one — see
        // `hyprnux-ui`'s `src/components/glass_item.rs`) capable of
        // real compositor glass; harmless to always run even though this
        // GUI has no `glass_item`/`glass_panel`/`glass_pill` user today,
        // and future-proofs the window for one.
        // The window's hyprglass preset, resolved from the glass
        // settings; it waits for the window to map on its own.
        let glass_preset = hyprnux_ui::hyprland::signal_app_glass_preset(&hyprnux_theme, |_| {
            Message::ThemeSignaled
        });
        let tasks = open_window.then(move |_id| {
            Task::batch(vec![
                hyprnux_ui::hyprland::signal_theme(true, |_| Message::ThemeSignaled),
                appearance::system_theme::one_shot(Message::SystemColorSchemeChanged),
                hyprnux_ui::subsurface::attach(window_id, move |is_wayland| {
                    if !is_wayland {
                        eprintln!(
                            "hyprnux-droplet-gui: window {window_id:?} is not a Wayland window \
                             — any glass_item in it would use the in-app fallback glass."
                        );
                    }
                    Message::ThemeSignaled
                }),
            ])
        });

        (
            Self {
                window_id,
                current_view: View::Dashboard,
                data: None,
                loading: true,
                error_message: None,
                success_message: None,
                hyprnux_theme,
                controller: chrome::Controller::new(window_id),
                show_add_repo_dialog: false,
                add_repo_name: String::new(),
                add_repo_url: String::new(),
                appearance,
                system_scheme: None,
                access: Access::detect(),
            },
            Task::batch(vec![
                tasks,
                glass_preset,
                Task::perform(load_data(), Message::DataLoaded),
            ]),
        )
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let dialog_escape = if self.show_add_repo_dialog {
            components::escape_pressed().map(|()| Message::CancelAddRepository)
        } else {
            Subscription::none()
        };

        Subscription::batch([
            appearance::subscription().map(Message::AppearanceChanged),
            appearance::system_color_scheme_subscription().map(Message::SystemColorSchemeChanged),
            self.controller.subscription().map(Message::Chrome),
            iced::window::close_events().map(Message::WindowClosed),
            dialog_escape,
        ])
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ViewChanged(view) => {
                self.current_view = view;
                self.error_message = None;
                self.success_message = None;
                Task::none()
            }
            Message::Refresh => {
                self.loading = true;
                self.error_message = None;
                Task::perform(load_data(), Message::DataLoaded)
            }
            Message::DataLoaded(result) => {
                self.loading = false;
                match result {
                    Ok(data) => {
                        self.data = Some(data);
                        self.error_message = None;
                    }
                    Err(e) => {
                        self.error_message = Some(e);
                    }
                }
                Task::none()
            }
            Message::StartInstall => {
                self.loading = true;
                Task::perform(
                    install_droplets(self.access.install_text()),
                    Message::InstallComplete,
                )
            }
            Message::InstallComplete(result) => {
                self.loading = false;
                match result {
                    Ok(()) => {
                        self.success_message = Some("Droplets installed successfully".to_string());
                        Task::perform(load_data(), Message::DataLoaded)
                    }
                    Err(e) => {
                        self.error_message = Some(e);
                        Task::none()
                    }
                }
            }
            Message::EnableDroplet(name) => {
                self.loading = true;
                Task::perform(
                    enable_droplet(self.access.change_text(), name),
                    Message::DropletActionComplete,
                )
            }
            Message::DisableDroplet(name) => {
                self.loading = true;
                Task::perform(
                    disable_droplet(self.access.change_text(), name),
                    Message::DropletActionComplete,
                )
            }
            Message::DropletActionComplete(result) => {
                self.loading = false;
                match result {
                    Ok(()) => {
                        self.success_message = Some("Action completed successfully".to_string());
                        Task::perform(load_data(), Message::DataLoaded)
                    }
                    Err(e) => {
                        self.error_message = Some(e);
                        Task::none()
                    }
                }
            }
            Message::SyncRepositories => {
                self.loading = true;
                Task::perform(
                    sync_repositories(self.access.change_text()),
                    Message::RepositoryActionComplete,
                )
            }
            Message::AddRepository(name, url) => {
                self.loading = true;
                Task::perform(
                    add_repository(self.access.change_text(), name, url),
                    Message::RepositoryActionComplete,
                )
            }
            Message::RemoveRepository(name) => {
                self.loading = true;
                Task::perform(
                    remove_repository(self.access.change_text(), name),
                    Message::RepositoryActionComplete,
                )
            }
            Message::RepositoryActionComplete(result) => {
                self.loading = false;
                match result {
                    Ok(()) => {
                        self.success_message = Some("Repository action completed".to_string());
                        Task::perform(load_data(), Message::DataLoaded)
                    }
                    Err(e) => {
                        self.error_message = Some(e);
                        Task::none()
                    }
                }
            }
            Message::ShowAddRepositoryDialog => {
                self.show_add_repo_dialog = true;
                self.add_repo_name.clear();
                self.add_repo_url.clear();
                Task::none()
            }
            Message::AddRepositoryNameChanged(name) => {
                self.add_repo_name = name;
                Task::none()
            }
            Message::AddRepositoryUrlChanged(url) => {
                self.add_repo_url = url;
                Task::none()
            }
            Message::ConfirmAddRepository => {
                if !self.add_repo_name.is_empty() && !self.add_repo_url.is_empty() {
                    self.show_add_repo_dialog = false;
                    self.loading = true;
                    let name = self.add_repo_name.clone();
                    let url = self.add_repo_url.clone();
                    Task::perform(
                        add_repository(self.access.change_text(), name, url),
                        Message::RepositoryActionComplete,
                    )
                } else {
                    self.error_message = Some("Repository name and URL are required".to_string());
                    Task::none()
                }
            }
            Message::CancelAddRepository => {
                self.show_add_repo_dialog = false;
                self.add_repo_name.clear();
                self.add_repo_url.clear();
                Task::none()
            }
            Message::ToggleRepository(name) => {
                self.loading = true;
                Task::perform(
                    toggle_repository(self.access.change_text(), name),
                    Message::RepositoryActionComplete,
                )
            }
            Message::OpenSettings(page) => {
                if settings_link::launch(page).is_err() {
                    self.error_message = Some(self.access.missing_text().to_string());
                }
                Task::none()
            }
            Message::Chrome(msg) => {
                let task = self.controller.update(msg).map(Message::Chrome);
                self.controller.sync_theme(&mut self.hyprnux_theme);
                task
            }
            Message::ResizeWindow(direction) => {
                if self.controller.state().floating {
                    iced::window::drag_resize(self.window_id, direction)
                } else {
                    Task::none()
                }
            }
            Message::WindowClosed(id) if id == self.window_id => iced::exit(),
            Message::WindowClosed(_) => Task::none(),
            // The window's own theme over the desktop's, in memory only:
            // the desktop's stays Settings › Appearance, and an
            // `AppearanceChanged` reload keeps this one.
            Message::ToggleTheme => {
                let dark = self.hyprnux_theme.toggle_window_theme();
                hyprnux_ui::hyprland::signal_theme(dark, |_| Message::ThemeSignaled)
            }
            Message::ThemeSignaled => Task::none(),
            Message::AppearanceChanged(appearance) => {
                self.appearance = appearance;
                self.hyprnux_theme
                    .apply_appearance(&self.appearance, self.system_scheme);
                Task::batch([
                    hyprnux_ui::hyprland::signal_theme(self.hyprnux_theme.is_dark(), |_| {
                        Message::ThemeSignaled
                    }),
                    // Follow a glass preset change live.
                    hyprnux_ui::hyprland::signal_app_glass_preset(&self.hyprnux_theme, |_| {
                        Message::ThemeSignaled
                    }),
                ])
            }
            Message::SystemColorSchemeChanged(scheme) => {
                self.system_scheme = Some(scheme);
                self.hyprnux_theme
                    .apply_appearance(&self.appearance, self.system_scheme);
                hyprnux_ui::hyprland::signal_theme(self.hyprnux_theme.is_dark(), |_| {
                    Message::ThemeSignaled
                })
            }
        }
    }

    /// The 5 primary nav destinations (icon, label, view) — shared by both
    /// `NavStyle::{Sidebar,Rail}` builders below. `Settings` is a separate,
    /// bottom-pinned entry in both, matching the sidebar's original
    /// `bottom_items` placement.
    fn nav_entries() -> [(IconName, &'static str, View); 5] {
        [
            (IconName::House, "Dashboard", View::Dashboard),
            (IconName::Cpu, "Hardware", View::Hardware),
            (IconName::Package, "Droplets", View::Droplets),
            (IconName::Download, "Install", View::Install),
            (IconName::Database, "Repositories", View::Repositories),
        ]
    }

    pub fn view(&self, _window: iced::window::Id) -> Element<'_, Message> {
        let theme = &self.hyprnux_theme;
        let (nav_style, composition) = theme.shell_layout();
        let on_drag = Message::Chrome(chrome::Msg::Action(components::ChromeAction::Drag));

        // `Flush` keeps the sidebar/rail's own `RecessStyle::Tint` recess;
        // `Card`/`Panels` need a *bare* sidebar/rail (`None`) — see
        // the shell composition section of `hyprnux-ui`'s CONTRIBUTING.md.
        let background = match composition {
            ShellComposition::Flush => Some(components::RecessStyle::Tint),
            ShellComposition::Card | ShellComposition::Panels => None,
        };

        let sidebar_widget: Element<'_, Message> = match nav_style {
            NavStyle::Sidebar => {
                let nav_items = Self::nav_entries()
                    .into_iter()
                    .map(|(icon, label, view)| {
                        components::nav_item(
                            icon,
                            label,
                            self.current_view == view,
                            Message::ViewChanged(view),
                            theme,
                        )
                    })
                    .collect();
                let bottom_items = vec![
                    components::nav_item(
                        IconName::Gear,
                        "Settings",
                        self.current_view == View::Settings,
                        Message::ViewChanged(View::Settings),
                        theme,
                    ),
                    primitives::theme_toggle(theme.is_dark(), Message::ToggleTheme, theme),
                ];
                components::sidebar_draggable(
                    "Hyprnux Droplet",
                    None,
                    nav_items,
                    bottom_items,
                    background,
                    on_drag.clone(),
                    theme,
                )
            }
            NavStyle::Rail => {
                let nav_items = Self::nav_entries()
                    .into_iter()
                    .map(|(icon, label, view)| {
                        components::nav_item_rail(
                            icon,
                            label,
                            self.current_view == view,
                            Message::ViewChanged(view),
                            theme,
                        )
                    })
                    .collect();
                let bottom_items = vec![
                    components::nav_item_rail(
                        IconName::Gear,
                        "Settings",
                        self.current_view == View::Settings,
                        Message::ViewChanged(View::Settings),
                        theme,
                    ),
                    primitives::icon_button(
                        if theme.is_dark() {
                            IconName::SunDim
                        } else {
                            IconName::Moon
                        },
                        Message::ToggleTheme,
                        theme,
                    ),
                ];
                components::sidebar_rail(
                    IconName::Drop,
                    nav_items,
                    bottom_items,
                    background,
                    on_drag.clone(),
                    theme,
                )
            }
        };

        let inner_content: Element<'_, Message> = if self.loading {
            container(primitives::spinner(theme.sizing().icon_large, theme))
                .width(Length::Fill)
                .height(Length::Fill)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                .into()
        } else if let Some(data) = &self.data {
            let mut view_content = match self.current_view {
                View::Dashboard => dashboard::view(data, theme),
                View::Hardware => hardware::view(data, theme),
                View::Droplets => droplets::view(data, theme),
                View::Install => install::view(data, self.access, theme),
                View::Repositories => repositories::view(data, self.access, theme),
                View::Settings => settings::view(data, theme),
            };

            if let Some(error) = &self.error_message {
                view_content = column![
                    components::alert(
                        IconName::XCircle,
                        error,
                        components::AlertVariant::Danger,
                        Some(Message::Refresh),
                        theme,
                    ),
                    view_content,
                ]
                .spacing(theme.spacing().sm)
                .into();
            }

            if let Some(success) = &self.success_message {
                view_content = column![
                    components::alert(
                        IconName::CheckCircle,
                        success,
                        components::AlertVariant::Success,
                        None,
                        theme,
                    ),
                    view_content,
                ]
                .spacing(theme.spacing().sm)
                .into();
            }

            view_content
        } else {
            components::empty_state(
                IconName::Database,
                "No data available",
                "Could not load hardware and droplet information",
                Some(primitives::button(
                    "Retry",
                    primitives::ButtonVariant::Primary,
                    Message::Refresh,
                    theme,
                )),
                theme,
            )
        };

        // No `ShellComposition` draws a separate window-wide title strip
        // (see the shell composition section of `hyprnux-ui`'s CONTRIBUTING.md): the window controls
        // are one overlay layer `app_shell_composed` places at the top of
        // the window, the same `chrome::Controller::controls_overlay` every
        // Hyprnux app uses.
        let on_chrome_action = |action| Message::Chrome(chrome::Msg::Action(action));
        let controls_overlay = self.controller.controls_overlay(theme, on_chrome_action);
        let content = components::page_with(
            self.current_view.title(),
            inner_content,
            components::PageOptions {
                wide: true,
                actions: Some(iced::widget::Space::new().into()),
                on_drag: Some(on_drag),
                id: None,
            },
            theme,
        );

        let shell = components::app_shell_composed(
            composition,
            sidebar_widget,
            content,
            controls_overlay,
            theme,
        );

        // Always-present edge/corner resize grab strips while floating
        // — a tiled window is compositor-managed.
        // `resize_frame_when` keeps `shell` in the same tree either way, so
        // switching between floating and tiled keeps scroll and focus.
        let shell = components::resize_frame_when(
            shell,
            self.controller.state().floating,
            Message::ResizeWindow,
        );

        // `modal_overlay_maybe` keeps `shell` in the same tree whether the
        // dialog is open or not, so opening and closing it keeps the page's
        // scroll and focus. Escape and a click on the scrim cancel.
        let dialog = self.show_add_repo_dialog.then(|| {
            let dialog_content = column![
                primitives::heading("Add Repository", primitives::HeadingLevel::Small, theme),
                Space::new().height(theme.spacing().md),
                primitives::label_text("Repository Name:", theme),
                primitives::text_field(
                    "e.g., hyprnux-droplets",
                    &self.add_repo_name,
                    Message::AddRepositoryNameChanged,
                    theme
                ),
                Space::new().height(theme.spacing().sm),
                primitives::label_text("Repository URL:", theme),
                primitives::text_field(
                    "e.g., https://github.com/user/repo",
                    &self.add_repo_url,
                    Message::AddRepositoryUrlChanged,
                    theme
                ),
                Space::new().height(theme.spacing().md),
                row![
                    primitives::button(
                        "Cancel",
                        primitives::ButtonVariant::Secondary,
                        Message::CancelAddRepository,
                        theme
                    ),
                    primitives::button(
                        "Add Repository",
                        primitives::ButtonVariant::Primary,
                        Message::ConfirmAddRepository,
                        theme
                    ),
                ]
                .spacing(theme.spacing().sm),
            ]
            .spacing(theme.spacing().xs);

            components::dialog_panel(dialog_content, 500.0, theme)
        });
        components::modal_overlay_maybe(shell, dialog, Some(Message::CancelAddRepository), theme)
    }

    pub fn theme(&self, _window: iced::window::Id) -> Theme {
        self.hyprnux_theme.iced_theme()
    }
}

// Async data loading functions
async fn load_data() -> Result<AppData, String> {
    use hyprnux_droplet_core::catalog::overlay::lay_over_system;
    use hyprnux_droplet_core::core::discovery::{self, Trust};
    use hyprnux_droplet_core::core::droplet::Droplet;
    use hyprnux_droplet_core::core::edition::Edition;
    use hyprnux_droplet_core::core::hardware::Hardware;
    use hyprnux_droplet_core::core::resolver;
    use hyprnux_droplet_core::core::system::SystemFacts;
    use hyprnux_droplet_core::engine::state::State;
    use hyprnux_droplet_core::repo::config::{RepoConfig, CONFIG_FILE};
    use std::path::Path;

    // The same reads as `hyprnux-droplet list`, `status` and
    // `plan` at `/`: the repository config checked from `/` (its
    // `local_apply` and `local_owners` kept only when root owns it), the
    // core's read sources (local folders, system folder, git caches, in
    // their rank) and the state file. Never the git caches alone.
    let root = Path::new("/");
    let trust = Trust::root_only();
    let hardware = Hardware::detect().map_err(|e| e.to_string())?;
    let state = State::load().map_err(|e| e.to_string())?;
    let (config, config_warning) = RepoConfig::load_trusted(Path::new(CONFIG_FILE), root, &trust)
        .map_err(|e| e.to_string())?;
    let (specs, _) = discovery::read_sources(
        &config,
        root,
        trust.clone(),
        false,
        discovery::running_as_root(),
    );
    // Never a default edition: unreadable, nothing is resolved and the
    // catalogue, which only offers the droplets of an edition, is not read.
    let edition = Edition::for_reading(root, &trust).ok();
    let found = discovery::discover(&specs);
    // The catalogue of the machine goes over what the sources found, as for
    // the commands, so that the window lists and resolves the same droplets.
    // A catalogue that cannot be used leaves the droplets of the package.
    let found = match edition {
        Some(edition) => lay_over_system(found, edition, &state.applied_droplets).discovery,
        None => found,
    };

    let mut notices: Vec<String> = config_warning.into_iter().collect();
    notices.extend(found.issues.iter().map(|issue| issue.to_string()));
    let available_droplets = DropletInfo::rows(&found, &state, &hardware);

    // The plan of `hyprnux-droplet plan`: system facts, non-system droplets
    // excluded. Each droplet is the copy the resolution kept, which is the
    // package's when the catalogue copy did not fit.
    let system = SystemFacts::read(root);
    let resolved_droplets: Vec<Droplet> = edition
        .and_then(|edition| {
            resolver::resolve_discovered(&found, &hardware, Some(&system), edition).ok()
        })
        .map(|result| {
            result
                .copies_in_force(&found)
                .map(|copy| copy.droplet.clone())
                .filter(|d| result.to_apply.contains(&d.name))
                .collect()
        })
        .unwrap_or_default();

    Ok(AppData {
        hardware,
        state,
        config,
        available_droplets,
        resolved_droplets,
        notices,
    })
}

// The actions the window does not make itself: each one answers with
// the text that says where to make the change.
async fn install_droplets(notice: &'static str) -> Result<(), String> {
    Err(notice.to_string())
}

async fn enable_droplet(notice: &'static str, _name: String) -> Result<(), String> {
    Err(notice.to_string())
}

async fn disable_droplet(notice: &'static str, _name: String) -> Result<(), String> {
    Err(notice.to_string())
}

async fn sync_repositories(notice: &'static str) -> Result<(), String> {
    Err(notice.to_string())
}

async fn add_repository(notice: &'static str, _name: String, _url: String) -> Result<(), String> {
    Err(notice.to_string())
}

async fn remove_repository(notice: &'static str, _name: String) -> Result<(), String> {
    Err(notice.to_string())
}

async fn toggle_repository(notice: &'static str, _name: String) -> Result<(), String> {
    Err(notice.to_string())
}
