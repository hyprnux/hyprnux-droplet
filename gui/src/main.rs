mod app;
mod settings_link;
mod types;
mod views;

fn main() -> iced::Result {
    hyprnux_ui::allow_compositor();
    // Safety: called before any threads are spawned
    unsafe { std::env::set_var("WAYLAND_APP_ID", "hyprnux-droplet") };

    let has_hyprland_blur = hyprnux_ui::hyprland::has_compositor_blur();

    // `iced::daemon`, never `iced::application`: `DropletApp::new` opens the
    // one window itself (borderless, transparent, with its app id), and
    // `iced::application` would open a default window of its own beside it,
    // so every launch showed two windows.
    iced::daemon(
        move || app::DropletApp::new(has_hyprland_blur),
        app::DropletApp::update,
        app::DropletApp::view,
    )
    .title("Hyprnux Droplet Manager")
    .theme(app::DropletApp::theme)
    .subscription(app::DropletApp::subscription)
    // Before the first frame: a `font::load` task lands a few frames in,
    // and an icon drawn before it stays the wrong glyph while on screen.
    .font(hyprnux_ui::icons::PHOSPHOR_FONT_BYTES)
    .font(hyprnux_ui::fonts::DM_SANS_REGULAR)
    .font(hyprnux_ui::fonts::DM_SANS_MEDIUM)
    .font(hyprnux_ui::fonts::DM_SANS_SEMIBOLD)
    .font(hyprnux_ui::fonts::JETBRAINS_MONO_REGULAR)
    // MUST stay `false`: `iced_wgpu` 0.14.0's MSAA resolve path drops all
    // but a trailing subset of `canvas`-produced mesh geometry whenever
    // more than one canvas-backed widget paints in the same frame — the
    // composed shell's window-controls cluster draws every chrome glyph as
    // vector canvas geometry (see `hyprnux-ui`'s CONTRIBUTING.md "Window chrome"
    // section), so this must match the showcase of `hyprnux-ui`, which has its own
    // `examples/showcase/main.rs` setting.
    .antialiasing(false)
    .run()
}

#[cfg(test)]
mod tests {
    /// One launch, one window: the program opens none of its own and the
    /// app opens exactly one. The names are split so this test does not
    /// match itself.
    #[test]
    fn one_launch_opens_one_window() {
        let main = include_str!("main.rs");
        let app = include_str!("app.rs");
        assert!(main.contains(concat!("iced::", "daemon(")));
        assert!(!main.contains(concat!("iced::", "application(")));
        assert_eq!(app.matches(concat!("window::", "open(")).count(), 1);
    }
}
