// SPDX-License-Identifier: Apache-2.0
//! Default desktop browse presentation. State, command identity, focus reconciliation
//! and viewport bookmarks belong to the application, not to this module.

use crate::{ButtonStyle, ReviewElement, setup::Command};
use iced_core::{Alignment, Color, Length, Theme, text::Wrapping, widget::Id};
use iced_widget::{Row, Space, button, column, container, row, scrollable, text};

/// Child one is always the current detail, even when no list should be mounted.
pub fn panes<'a, M: 'a>(
    compact: bool,
    list: Option<ReviewElement<'a, M>>,
    detail: ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let fill = Length::Fill;
    match list {
        None => Row::from_vec(vec![Space::new().width(0).into(), detail])
            .width(fill).height(fill).into(),
        Some(list) if compact => column![list, detail].spacing(16).width(fill).height(fill).into(),
        Some(list) => row![list, detail].spacing(24).width(fill).height(fill).into(),
    }
}

pub struct Empty<'a, M> {
    pub icon: &'a str,
    pub title: &'a str,
    pub description: &'a str,
    pub notice: &'a str,
    pub scroll: Id,
    pub accent: Color,
    pub muted: Color,
    pub primary: Command<'a, M>,
    pub secondary: Option<Command<'a, M>>,
    pub primary_style: ButtonStyle,
    pub surface: fn(&Theme) -> container::Style,
}

pub fn empty<'a, M: Clone + 'a>(
    page: Empty<'a, M>,
    mut decorate: impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let primary = page.primary;
    let child = button(text(primary.caption)).style(page.primary_style).on_press_maybe(primary.message.clone());
    let first = decorate(primary.id, primary.message, child.into());
    let second: ReviewElement<'a, M> = match page.secondary {
        Some(cmd) => {
            let child = button(text(cmd.caption).size(12)).style(button::secondary).on_press_maybe(cmd.message.clone());
            decorate(cmd.id, cmd.message, child.into())
        }
        None => Space::new().height(0).into(),
    };
    let fields = column![
        text(page.icon).size(42).color(page.accent),
        text(page.title).size(26),
        text(page.description).size(13).color(page.muted),
        text(page.notice).size(12).width(Length::Fill).wrapping(Wrapping::WordOrGlyph),
        container(Space::new().height(0)),
        first, container(second),
    ].align_x(Alignment::Center).spacing(13).max_width(460);
    let scroll = scrollable(container(fields).center_x(Length::Fill))
        .id(page.scroll).height(Length::Shrink);
    container(scroll)
        .padding(24).width(Length::Fill).height(Length::Fill)
        .center_x(Length::Fill).center_y(Length::Fill).style(page.surface).into()
}

pub mod list {
    //! Stock sidebar rows and viewport. The caller supplies commands and owns
    //! reconciliation of the direct list children between presentations.

    use crate::{ButtonStyle, ReviewElement};
    use iced_core::{Alignment, Color, Length, Theme, text::{Fragment, Wrapping}, widget::Id};
    use iced_widget::{Column, Space, button, container, row, scrollable, text};

    pub struct Headings<'a> {
        pub saved: &'a str,
        pub available: &'a str,
    }

    pub struct Labels<'a> {
        pub name: &'a str,
        pub account: Fragment<'a>,
        pub identity: Fragment<'a>,
    }

    pub struct Command<M> {
        pub id: Id,
        pub action: Option<M>,
        pub retain_focus: bool,
    }

    pub struct Saved<'a, M> {
        pub labels: Labels<'a>,
        pub initial: char,
        pub path: Fragment<'a>,
        pub indicator: &'a str,
        pub selected: bool,
        pub command: Command<M>,
    }

    pub struct Available<'a, M> {
        pub labels: Labels<'a>,
        pub glyph: &'a str,
        pub caption: &'a str,
        pub command: Command<M>,
    }

    pub struct Styles {
        pub muted: Color,
        pub selected_muted: Color,
        pub accent: Color,
        pub monogram: fn(&Theme, bool) -> container::Style,
        pub saved: fn(&Theme, button::Status, bool) -> button::Style,
        pub available: ButtonStyle,
    }

    /// Return the ordinary Column itself: one direct child per section marker
    /// and displayed row, suitable for the caller's child-tree remapping.
    pub fn rows<'a, M: Clone + 'a>(
        headings: Headings<'a>,
        styles: Styles,
        saved: impl ExactSizeIterator<Item = Saved<'a, M>>,
        available: impl ExactSizeIterator<Item = Available<'a, M>>,
        mut decorate: impl FnMut(Id, Option<M>, bool, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
    ) -> ReviewElement<'a, M> {
        let available_count = available.len();
        let section = if available_count == 0 { 0 } else { 2 };
        let mut list = Column::with_capacity(1 + saved.len() + section + available_count)
            .spacing(6)
            .push(text(headings.saved).size(10));

        let monogram_style = styles.monogram;
        let saved_style = styles.saved;
        for entry in saved {
            let selected = entry.selected;
            let muted = if selected { styles.selected_muted } else { styles.muted };
            let icon = container(text(entry.initial.to_string()).size(13))
                .width(32)
                .height(32)
                .center_x(32)
                .center_y(32)
                .style(move |theme| monogram_style(theme, selected));
            let labels = Column::with_capacity(4)
                .push(text(entry.labels.name).size(14).wrapping(Wrapping::WordOrGlyph))
                .push(text(entry.labels.account).size(11).width(Length::Fill)
                    .wrapping(Wrapping::Glyph).color(muted))
                .push(text(entry.path).size(11).color(muted))
                .push(text(entry.labels.identity).size(11).width(Length::Fill)
                    .wrapping(Wrapping::Glyph).color(muted))
                .spacing(2)
                .width(Length::Fill);
            let indicator = text(entry.indicator).color(styles.accent);
            let content = row![icon, labels, indicator].align_y(Alignment::Center).spacing(10);
            let command = entry.command;
            let control = button(content)
                .width(Length::Fill)
                .padding(9)
                .style(move |theme, status| saved_style(theme, status, selected))
                .on_press_maybe(command.action.clone());
            list = list.push(decorate(command.id, command.action, command.retain_focus, control.into()));
        }

        if available_count != 0 {
            list = list.push(Space::new().height(14)).push(text(headings.available).size(10));
        }
        for entry in available {
            let labels = Column::with_capacity(3)
                .push(text(entry.labels.name).size(13).wrapping(Wrapping::WordOrGlyph))
                .push(text(entry.labels.account).size(11).width(Length::Fill)
                    .wrapping(Wrapping::Glyph).color(styles.muted))
                .push(text(entry.labels.identity).size(11).width(Length::Fill)
                    .wrapping(Wrapping::Glyph).color(styles.muted))
                .spacing(3)
                .width(Length::Fill);
            let glyph = text(entry.glyph).color(styles.accent);
            let caption = text(entry.caption).size(11).color(styles.muted);
            let command = entry.command;
            let control = button(row![glyph, labels, caption].spacing(9))
                .padding(9)
                .width(Length::Fill)
                .style(styles.available)
                .on_press_maybe(command.action.clone());
            list = list.push(decorate(command.id, command.action, command.retain_focus, control.into()));
        }
        list.into()
    }

    /// Mount the caller's reconciled list directly inside the stock scroller.
    pub fn viewport<'a, M: 'a>(
        scope: Id,
        scroll: Id,
        compact: bool,
        rows: ReviewElement<'a, M>,
    ) -> ReviewElement<'a, M> {
        let (width, height) = if compact {
            (Length::Fill, Length::Fixed(120.0))
        } else {
            (Length::Fixed(300.0), Length::Fill)
        };
        container(scrollable(rows).id(scroll).height(Length::Fill))
            .id(scope)
            .width(width)
            .height(height)
            .padding([8, 4])
            .into()
    }
}

pub mod detail {
    use crate::ReviewElement;
    use iced_core::{
        Alignment, Color, Length, Theme,
        text::{Fragment, Wrapping},
        widget::Id,
    };
    use iced_widget::{Space, button, column, container, row, rule, scrollable, text};

    pub struct Labels<'a> {
        pub glyph: &'a str,
        pub title: &'a str,
        pub path: String,
        pub identity: String,
        pub account: Fragment<'a>,
        pub metrics: [(&'a str, String); 3],
        pub notice: Option<Fragment<'a>>,
        pub preserved: Fragment<'a>,
        pub guidance: &'a str,
    }

    pub enum AccountAction<'a, M> {
        None,
        Prompt(&'a str),
        Review(ReviewElement<'a, M>),
    }

    pub struct Parts<'a, M> {
        pub sync: ReviewElement<'a, M>,
        pub account_action: AccountAction<'a, M>,
        pub direction: ReviewElement<'a, M>,
        pub sharing: ReviewElement<'a, M>,
        pub open: ReviewElement<'a, M>,
        pub remove: ReviewElement<'a, M>,
    }

    pub struct Styles {
        pub accent: Color,
        pub muted: Color,
        pub notice_muted: Color,
        pub icon: fn(&Theme) -> container::Style,
        pub notice: fn(&Theme) -> container::Style,
        pub surface: fn(&Theme) -> container::Style,
    }

    /// The host decorates this stock button using the same admitted action.
    pub fn action<'a, M: Clone + 'a>(
        caption: &'a str,
        message: Option<M>,
        style: impl Fn(&Theme, button::Status) -> button::Style + 'a,
    ) -> ReviewElement<'a, M> {
        button(text(caption)).style(style).on_press_maybe(message).into()
    }

    /// Unit activation lets the host capture a borrowed snapshot without cloning it at mount.
    pub fn remove_button<'a>(
        caption: String,
        path: String,
        message: Option<()>,
        style: crate::ButtonStyle,
    ) -> ReviewElement<'a, ()> {
        let label = column![
            text(caption)
                .size(12)
                .width(Length::Fill)
                .wrapping(Wrapping::WordOrGlyph),
            text(path)
                .size(11)
                .width(Length::Fill)
                .wrapping(Wrapping::Glyph),
        ]
        .spacing(4)
        .width(Length::Fill);
        button(label)
            .width(Length::Fill)
            .style(style)
            .on_press_maybe(message)
            .into()
    }

    fn metric<'a, M: 'a>((caption, value): (&'a str, String)) -> ReviewElement<'a, M> {
        column![text(caption).size(10), text(value).size(14)]
            .spacing(5)
            .into()
    }

    /// One document owns the whole scroll range, including the last row of controls.
    pub fn view<'a, M: 'a>(
        labels: Labels<'a>,
        parts: Parts<'a, M>,
        styles: Styles,
        scroll: Id,
        compact: bool,
    ) -> ReviewElement<'a, M> {
        let badge = container(text(labels.glyph).size(28).color(styles.accent))
            .width(60)
            .height(60)
            .center_x(60)
            .center_y(60)
            .style(styles.icon);
        let identity = column![
            text(labels.title).size(28).wrapping(Wrapping::WordOrGlyph),
            text(labels.path)
                .size(12)
                .width(Length::Fill)
                .wrapping(Wrapping::WordOrGlyph)
                .color(styles.muted),
            text(labels.identity)
                .size(12)
                .width(Length::Fill)
                .wrapping(Wrapping::Glyph)
                .color(styles.muted),
        ]
        .spacing(5)
        .width(Length::Fill);
        let heading = row![badge, identity]
            .align_y(Alignment::Center)
            .spacing(16)
            .width(Length::Fill);
        let hero: ReviewElement<'a, M> = if compact {
            column![heading, parts.sync].spacing(16).width(Length::Fill).into()
        } else {
            row![heading, parts.sync]
                .align_y(Alignment::Center)
                .spacing(16)
                .width(Length::Fill)
                .into()
        };

        let account = column![
            text(labels.account)
                .size(12)
                .width(Length::Fill)
                .wrapping(Wrapping::Glyph)
        ]
        .spacing(10);
        let account = match parts.account_action {
            AccountAction::None => account,
            AccountAction::Prompt(caption) => account.push(text(caption).size(12)),
            AccountAction::Review(control) => account.push(control),
        }
        .width(Length::Fill);

        let [first, second, third] = labels.metrics.map(metric::<M>);
        let metrics: ReviewElement<'a, M> = if compact {
            column![first, second, third].spacing(16).into()
        } else {
            row![first, second, third].spacing(36).into()
        };

        let notice: ReviewElement<'a, M> = match labels.notice {
            Some(value) => container(
                text(value)
                    .size(12)
                    .width(Length::Fill)
                    .wrapping(Wrapping::WordOrGlyph)
                    .color(styles.notice_muted),
            )
            .padding([10, 12])
            .style(styles.notice)
            .into(),
            None => Space::new().height(0).into(),
        };
        let guidance = text(labels.guidance)
            .size(11)
            .color(styles.muted)
            .width(Length::Fill);
        let footer: ReviewElement<'a, M> = if compact {
            column![guidance, parts.remove].spacing(12).width(Length::Fill).into()
        } else {
            row![guidance, parts.remove]
                .align_y(Alignment::Center)
                .spacing(12)
                .width(Length::Fill)
                .into()
        };

        let document = column![
            hero,
            account,
            Space::new().height(18),
            rule::horizontal(1),
            Space::new().height(18),
            metrics,
            parts.direction,
            parts.sharing,
            Space::new().height(22),
            notice,
            container(Space::new().height(0)),
            text(labels.preserved).size(12),
            parts.open,
            Space::new().height(18),
            footer,
        ]
        .spacing(8)
        .width(Length::Fill);
        container(scrollable(document).id(scroll).spacing(0))
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(28)
            .style(styles.surface)
            .into()
    }
}
