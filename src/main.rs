#![forbid(unsafe_code)]

//! Centeral — P2P account creation, entry sync, and sharing over HyperDHT.
//!
//! Stack: Iced (GUI) + peeroxide (HyperDHT) + hypercore (syncable logs).

mod app;

fn main() -> iced::Result {
    application().run()
}

fn application() -> iced::Application<
    impl iced::Program<State = app::State, Message = app::Message, Theme = iced::Theme>,
> {
    iced::application(app::boot, app::update, app::view)
        .theme(app::theme)
        .subscription(app::subscription)
        // Iced already multiplies this by the compositor scale. Centeral uses
        // a deliberately roomier 1.5x application scale on top so controls
        // remain comfortably sized on high-density desktop displays.
        .scale_factor(|_| 1.5)
        .font(include_bytes!("../assets/SpaceGrotesk.ttf").as_slice())
        .default_font(iced::Font::with_name("Space Grotesk"))
        .window(iced::window::Settings {
            size: iced::Size::new(1080.0, 760.0),
            min_size: Some(iced::Size::new(520.0, 480.0)),
            exit_on_close_request: false,
            ..iced::window::Settings::default()
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn window_close_waits_for_sensitive_clipboard_cleanup() {
        let settings = iced::Program::window(&super::application()).unwrap();
        assert!(!settings.exit_on_close_request);
        assert_eq!(settings.min_size, Some(iced::Size::new(520.0, 480.0)));
    }
}
