//! Centeral — P2P account creation, entry sync, and sharing over HyperDHT.
//!
//! Stack: Iced (GUI) + peeroxide (HyperDHT) + hypercore (syncable logs).

mod account;
mod app;
mod core;
mod engine;
mod net;
mod service;

fn main() -> iced::Result {
    iced::application(app::boot, app::update, app::view)
        .theme(app::theme)
        .subscription(app::subscription)
        .window(iced::window::Settings {
            size: iced::Size::new(720.0, 560.0),
            min_size: Some(iced::Size::new(500.0, 400.0)),
            ..iced::window::Settings::default()
        })
        .run()
}
