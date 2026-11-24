//! Shared desktop application factory; neither entry duplicates window settings.
use crate::startup;

pub(crate) fn application() -> iced::Application<
    impl iced::Program<State = startup::State, Message = startup::Message, Theme = iced::Theme>,
> {
    iced::application(startup::boot, startup::update, startup::view)
        .title(startup::title)
        .theme(startup::theme)
        .subscription(startup::subscription)
        // Iced's default application scale retains automatic OS/compositor HiDPI scaling.
        .default_font(iced::Font::with_name("Space Grotesk"))
        .window(iced::window::Settings {
            // Leave room for window chrome on a 1280x800 logical desktop.
            size: iced::Size::new(1080.0, 720.0),
            min_size: Some(iced::Size::new(520.0, 480.0)),
            exit_on_close_request: false,
            #[cfg(target_os = "linux")]
            platform_specific: iced::window::settings::PlatformSpecific {
                application_id: "com.smallthingz.centeral".into(),
                ..Default::default()
            },
            ..iced::window::Settings::default()
        })
}
