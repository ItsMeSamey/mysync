// SPDX-License-Identifier: Apache-2.0
//! The ordinary desktop shell. The caller owns routing, keyboard focus,
//! command admission and the two independently measured responsive children.

use crate::{ButtonStyle, ReviewElement, setup::Command};
use iced_core::{Alignment, Color, Length, Theme, text::Wrapping, widget::Id};
use iced_widget::{Space, button, column, container, row, scrollable, text};

pub struct Header<'a, M> {
    pub logo: ReviewElement<'a, M>,
    pub name: &'a str,
    pub status: &'a str,
    pub color: Color,
    pub refresh: Command<'a, M>,
    pub sync: Command<'a, M>,
    pub add: Command<'a, M>,
    pub keep_refresh_focus: bool,
    pub keep_sync_focus: bool,
}

pub type Surface = fn(&Theme) -> container::Style;

pub fn header<'a, M: Clone + 'a>(
    h: Header<'a, M>,
    compact: bool,
    surface: Surface,
    add_style: ButtonStyle,
    mut decorate: impl FnMut(Id, Option<M>, bool, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let identity = row![
        row![h.logo, text(h.name).size(18)].spacing(10),
        Space::new().width(Length::Fill),
        text(h.status).size(12).color(h.color),
    ].align_y(Alignment::Center).spacing(12);
    let mut action = |cmd: Command<'a, M>, retain, style: ButtonStyle| {
        let b = button(text(cmd.caption).size(13)).style(style).on_press_maybe(cmd.message.clone());
        decorate(cmd.id, cmd.message, retain, b.into())
    };
    let actions = row![
        action(h.refresh, h.keep_refresh_focus, button::secondary),
        action(h.sync, h.keep_sync_focus, button::secondary),
        action(h.add, false, add_style),
    ].align_y(Alignment::Center).spacing(12);
    let toolbar: ReviewElement<'a, M> = if compact {
        column![identity, actions].spacing(12).into()
    } else {
        row![identity.width(Length::Fill), actions].spacing(12).align_y(Alignment::Center).into()
    };
    container(toolbar).padding([12, 16]).style(surface).into()
}

/// The pending strip stays outside the responsive toolbar. Changing it must
/// not remount the heading or the current page's viewport.
pub fn frame<'a, M: Clone + 'a>(
    toolbar: ReviewElement<'a, M>,
    pending: Option<Command<'a, M>>,
    body: ReviewElement<'a, M>,
    feedback: Option<ReviewElement<'a, M>>,
    inset: f32,
    canvas: Surface,
    mut decorate_pending: impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let banner: ReviewElement<'a, M> = match pending {
        None => Space::new().height(0).into(),
        Some(cmd) => {
            let b = button(text(cmd.caption).size(13))
                .width(Length::Fill).style(button::secondary).on_press_maybe(cmd.message.clone());
            decorate_pending(cmd.id, cmd.message, b.into())
        }
    };
    let top = column![toolbar, banner].spacing(8);
    let page = column![top, body].spacing(20).height(Length::Fill);
    let feedback_present = feedback.is_some();
    let slot = container(feedback.unwrap_or_else(|| Space::new().height(0).into()))
        .width(Length::Fill).height(Length::Shrink);
    container(column![page, slot].spacing(if feedback_present { 8 } else { 0 }).height(Length::Fill))
        .padding(inset).width(Length::Fill).height(Length::Fill).style(canvas).into()
}

pub struct Account<'a, M> {
    pub title: &'a str,
    pub warning: &'a str,
    pub folder: String,
    pub space: String,
    pub account: String,
    pub stale: &'a str,
    pub notice: &'a str,
    pub scroll: Id,
    pub cancel: Command<'a, M>,
    pub confirm: Command<'a, M>,
}

pub fn account<'a, M: Clone + 'a>(
    a: Account<'a, M>, primary: ButtonStyle, surface: Surface,
    mut decorate: impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let fields = column![
        text(a.title).size(24), text(a.warning).size(14),
        text(a.folder).wrapping(Wrapping::Glyph), text(a.space).wrapping(Wrapping::Glyph),
        text(a.account).wrapping(Wrapping::Glyph), text(a.stale).size(13),
        text(a.notice).size(13).wrapping(Wrapping::Glyph), container(Space::new().height(0)),
    ].spacing(16).width(Length::Fill);
    let mut action = |cmd: Command<'a, M>, style: ButtonStyle| {
        let b = button(text(cmd.caption)).style(style).width(Length::Fill).on_press_maybe(cmd.message.clone());
        decorate(cmd.id, cmd.message, b.into())
    };
    let controls = column![action(a.cancel, button::secondary), action(a.confirm, primary)]
        .spacing(8).width(Length::Fill);
    container(column![scrollable(fields).id(a.scroll).height(Length::Fill), controls]
        .spacing(16).height(Length::Fill).width(Length::Fill).max_width(620))
        .padding(24).width(Length::Fill).height(Length::Fill).style(surface).into()
}

pub mod feedback {
    use crate::{ReviewElement, setup::Command};
    use iced_core::{Color, Length, Size, Theme, text::{Fragment, Wrapping}, widget::Id};
    use iced_widget::{Row, Sensor, Space, button, column, container, scrollable, text};

    pub struct Banner<'a, M> {
        pub text: Fragment<'a>,
        pub color: Color,
        pub scroll: Id,
        pub up: Command<'a, M>,
        pub down: Command<'a, M>,
        pub dismiss: Command<'a, M>,
        pub surface: fn(&Theme) -> container::Style,
    }

    pub fn banner<'a, M: Clone + 'a>(
        page: Banner<'a, M>,
        content_resized: impl Fn(Size) -> M + 'a,
        viewport_resized: impl Fn(Size) -> M + 'a,
        scrolled: impl Fn(f32) -> M + 'a,
        mut decorate: impl FnMut(Id, Option<M>, bool, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
    ) -> ReviewElement<'a, M> {
        let label = text(page.text).size(12).width(Length::Fill)
            .wrapping(Wrapping::WordOrGlyph).color(page.color);
        let scroll = scrollable(Sensor::new(label).on_resize(content_resized))
            .id(page.scroll).width(Length::Fill).height(Length::Shrink)
            .on_scroll(move |viewport| scrolled(viewport.absolute_offset().y));
        let feedback = container(Sensor::new(scroll).on_resize(viewport_resized))
            .width(Length::Fill).max_height(48);

        let overflowing = page.up.message.is_some() || page.down.message.is_some();
        let mut control = |cmd: Command<'a, M>, pager: bool| {
            let child: ReviewElement<'a, M> = if pager && !overflowing {
                Space::new().width(0).height(0).into()
            } else {
                button(text(cmd.caption).size(12)).style(button::secondary)
                    .padding([3, 8]).on_press_maybe(cmd.message.clone()).into()
            };
            decorate(cmd.id, cmd.message, pager, child)
        };
        // Keep the pager owners and Dismiss at their original child indices.
        let paging = Row::from_vec(vec![control(page.up, true), control(page.down, true)])
            .spacing(8).width(160);
        let controls = Row::from_vec(vec![paging.into(), control(page.dismiss, false)]).spacing(8);
        container(column![feedback, controls].spacing(4).width(Length::Fill))
            .padding([4, 8]).style(page.surface).into()
    }
}
