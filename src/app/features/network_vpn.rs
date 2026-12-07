//! Internet routing belongs to the Provider lifecycle, including while its page is hidden.
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
#[path = "network_vpn_supported.rs"]
mod supported;
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
pub use supported::*;

#[cfg(all(windows, feature = "linux-vpn"))]
#[path = "network_vpn_windows.rs"]
mod windows;
#[cfg(all(windows, feature = "linux-vpn"))]
pub use windows::*;

#[cfg(not(all(any(target_os = "linux", windows), feature = "linux-vpn")))]
mod unavailable {
    use super::super::Context;
    use crate::app::semantics::Accessibility;
    use iced::widget::{column, text};
    use iced::{Element, Subscription, Task};
    #[derive(Default)]
    pub struct State;
    #[derive(Clone, Debug)]
    pub enum Message {}
    #[derive(Clone)]
    pub enum SemanticTarget {}
    pub fn set_context(_: &mut State, _: Option<Context>) -> Task<Message> {
        Task::none()
    }
    pub fn set_picker_visible(_: &mut State, _: bool) {}
    pub fn suspend_context(_: &mut State) -> Task<Message> {
        Task::none()
    }
    pub fn retry_shutdown(_: &mut State) -> Task<Message> {
        Task::none()
    }
    pub fn is_quiescent(_: &State) -> bool {
        true
    }
    pub fn shutdown_error(_: &State) -> Option<&str> {
        None
    }
    pub fn semantic_revision(_: &State) -> u64 {
        0
    }
    pub fn review_open(_: &State) -> bool {
        false
    }
    pub fn keyboard_focus_scope(_: &State) -> Option<iced::widget::Id> {
        None
    }
    pub fn dismiss_review(_: &mut State) -> Task<Message> {
        Task::none()
    }
    pub fn resolve_semantic(_: &State, target: SemanticTarget) -> Option<Message> {
        match target {}
    }
    pub fn is_user_action(message: &Message) -> bool {
        match *message {}
    }
    pub fn opens_devices(_: &State, message: &Message) -> bool {
        match *message {}
    }
    pub fn update(_: &mut State, message: Message) -> Task<Message> {
        match message {}
    }
    pub fn subscription(_: &State) -> Subscription<Message> {
        Subscription::none()
    }
    pub fn view<'a>(_: &'a State, _: &'a Accessibility) -> Element<'a, Message> {
        column![text("Internet connection").size(24), text("Internet routing is not included in this build. You can still use tunnels to connect applications between your devices.")].spacing(12).into()
    }
}
#[cfg(not(all(any(target_os = "linux", windows), feature = "linux-vpn")))]
pub use unavailable::*;
