#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod ui;
use ui::startup;

fn main() -> iced::Result {
    application().run()
}

fn application() -> iced::Application<
    impl iced::Program<State = startup::State, Message = startup::Message, Theme = iced::Theme>,
> {
    iced::application(startup::boot, startup::update, startup::view)
        .title(startup::title)
        .theme(startup::theme)
        .subscription(startup::subscription)
        .default_font(iced::Font::with_name("Space Grotesk"))
        .window(iced::window::Settings {
            size: iced::Size::new(1180.0, 760.0),
            min_size: Some(iced::Size::new(560.0, 480.0)),
            exit_on_close_request: false,
            #[cfg(target_os = "linux")]
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: centeralsync_core::APP_ID.into(),
                ..Default::default()
            },
            ..Default::default()
        })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[test]
    fn linux_window_uses_registered_app_id_and_preserves_settings() {
        let settings = iced::Program::window(&super::application()).unwrap();
        assert_eq!(settings.size, iced::Size::new(1180.0, 760.0));
        assert_eq!(settings.min_size, Some(iced::Size::new(560.0, 480.0)));
        assert!(!settings.exit_on_close_request);
        assert!(!settings.platform_specific.override_redirect);
        assert_eq!(
            settings.platform_specific.application_id,
            centeralsync_core::APP_ID,
        );
    }
}
