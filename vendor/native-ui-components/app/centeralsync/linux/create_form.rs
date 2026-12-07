// SPDX-License-Identifier: Apache-2.0
//! An editable folder form with a scrolling field region and fixed actions.
//! The host owns the editor session, direction controls and command admission.

use super::{ButtonStyle, ReviewElement, setup::Command};
use iced_core::{Alignment, Color, Length, Theme, text::{Fragment, Wrapping}, widget::Id};
use iced_widget::{Column, Space, button, checkbox, column, container, row, scrollable, text};

pub struct Fields<'a, M> {
    pub title: &'a str,
    pub scroll: Id,
    pub name: (&'a str, ReviewElement<'a, M>),
    pub error: Option<(&'a str, Color)>,
    pub group_title: &'a str,
    pub group_explanation: &'a str,
    pub device: (&'a str, &'a str, Color),
    pub direction: ReviewElement<'a, M>,
    pub notice: Option<(&'a str, &'a str)>,
    pub attachment: Option<(Fragment<'a>, Color)>,
    pub identity: Fragment<'a>,
    pub path: Fragment<'a>,
}

pub struct Group<'a, F> {
    pub id: Id,
    pub caption: Fragment<'a>,
    pub selected: bool,
    pub toggle: Option<F>,
    pub hint: Option<(&'a str, Color)>,
}

pub struct Actions<'a, M> {
    pub cancel: Command<'a, M>,
    pub choose: Command<'a, M>,
    pub retain_choose_focus: bool,
    pub retry: Option<Command<'a, M>>,
}

pub struct Styles {
    pub primary: ButtonStyle,
    pub surface: fn(&Theme) -> container::Style,
    pub notice: fn(&Theme) -> container::Style,
}

/// Mount the real form in the caller's Iced tree. The checkbox's native callback
/// takes the new value; the keyboard requests the inverse of its displayed value.
pub fn form<'a, M: Clone + 'a, F: Fn(bool) -> M + 'a>(
    fields: Fields<'a, M>,
    choices: impl IntoIterator<Item = Group<'a, F>>,
    actions: Actions<'a, M>,
    styles: Styles,
    mut decorate: impl FnMut(Id, Option<M>, bool, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let mut name = column![text(fields.name.0).size(12), fields.name.1]
        .spacing(6).width(Length::Fill);
    if let Some((error, color)) = fields.error {
        name = name.push(text(error).size(12).width(Length::Fill)
            .wrapping(Wrapping::WordOrGlyph).color(color));
    }
    let (device, access, accent) = fields.device;
    let mut groups = column![
        text(fields.group_title).size(10),
        text(fields.group_explanation).size(12).width(Length::Fill),
        row![text(device).size(13), Space::new().width(Length::Fill), text(access).size(11).color(accent)]
            .align_y(Alignment::Center),
    ].spacing(8);
    for group in choices {
        let keyboard = group.toggle.as_ref().map(|toggle| toggle(!group.selected));
        let control = checkbox(group.selected).label(group.caption)
            .text_wrapping(Wrapping::Glyph).width(Length::Fill).on_toggle_maybe(group.toggle);
        groups = groups.push(decorate(group.id, keyboard, false, control.into()));
        if let Some((hint, color)) = group.hint {
            groups = groups.push(text(hint).size(12).width(Length::Fill).color(color));
        }
    }

    let notice: ReviewElement<'a, M> = match fields.notice {
        Some((title, message)) => container(
            column![text(title).size(10), text(message).size(12).width(Length::Fill).wrapping(Wrapping::Glyph)]
                .spacing(6).width(Length::Fill)
        ).padding([10, 12]).width(Length::Fill).style(styles.notice).into(),
        None => Space::new().height(0).into(),
    };
    let attachment: ReviewElement<'a, M> = match fields.attachment {
        Some((value, color)) => text(value).size(12).width(Length::Fill)
            .wrapping(Wrapping::Glyph).color(color).into(),
        None => Space::new().height(0).into(),
    };
    // Preserve the field indices around the live text editor across validation,
    // empty status, and arrival of an attachment identity.
    let body = column![
        name, groups, fields.direction, notice, container(Space::new().height(0)), attachment,
        text(fields.identity).size(12).width(Length::Fill).wrapping(Wrapping::WordOrGlyph),
        text(fields.path).size(12).width(Length::Fill).wrapping(Wrapping::Glyph),
    ].spacing(18).width(Length::Fill);
    let mut action = |cmd: Command<'a, M>, style: ButtonStyle, retain_focus| {
        let child = button(text(cmd.caption)).style(style).on_press_maybe(cmd.message.clone());
        decorate(cmd.id, cmd.message, retain_focus, child.into())
    };
    let choose_style: ButtonStyle = if actions.retry.is_none() { styles.primary } else { button::secondary };
    let footer = row![
        action(actions.cancel, button::text, false),
        Space::new().width(Length::Fill),
        action(actions.choose, choose_style, actions.retain_choose_focus),
    ];
    let retry = match actions.retry {
        Some(cmd) => action(cmd, styles.primary, false),
        None => Space::new().height(0).into(),
    };
    let content = Column::with_capacity(4)
        .push(text(fields.title).size(28))
        .push(scrollable(body).id(fields.scroll).spacing(4).height(Length::Fill))
        .push(footer).push(container(retry))
        .spacing(18).width(Length::Fill).height(Length::Fill).max_width(620);
    container(content).width(Length::Fill).height(Length::Fill).padding(32).style(styles.surface).into()
}
