//! Centeral — P2P account creation, entry sync, and sharing over HyperDHT.
//!
//! Stack: Iced (GUI) + peeroxide (HyperDHT) + hypercore (syncable logs).

mod app;

fn main() -> iced::Result {
    iced::application(app::boot, app::update, app::view)
        .theme(app::theme)
        .subscription(app::subscription)
        .exit_on_close_request(false)
        // Iced already multiplies this by the compositor scale. Centeral uses
        // a deliberately roomier 1.5x application scale on top so controls
        // remain comfortably sized on high-density desktop displays.
        .scale_factor(|_| 1.5)
        .font(include_bytes!("../assets/SpaceGrotesk.ttf").as_slice())
        .default_font(iced::Font::with_name("Space Grotesk"))
        .window(iced::window::Settings {
            size: iced::Size::new(1080.0, 760.0),
            min_size: Some(iced::Size::new(520.0, 480.0)),
            ..iced::window::Settings::default()
        })
        .run()
}
