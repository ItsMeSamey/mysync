// SPDX-License-Identifier: Apache-2.0
//! A scrolling choice review with two persistent actions in the same window.
#![forbid(unsafe_code)]

pub mod browse;
pub mod create_form;
pub mod desktop_shell;
pub mod setup;
pub mod startup_surface;

use iced_core::{
    Color, Element, Length, Theme,
    text::{Fragment, Wrapping},
    widget::Id,
};
use iced_widget::{Column, Renderer, Text, button, container, scrollable, text};
use native_ui_iced::ReviewPanel;

pub type ReviewElement<'a, M> = Element<'a, M, Theme, Renderer>;
pub type ButtonStyle = fn(&Theme, button::Status) -> button::Style;

pub struct Labels<'a> {
    pub title: &'a str,
    pub facts: Fragment<'a>,
    pub current: Fragment<'a>,
    pub choices: [Fragment<'a>; 3],
    pub explanation: &'a str,
    pub compatibility: &'a str,
    pub policy: &'a str,
    pub outcome: Option<&'a str>,
    pub error: Option<&'a str>,
    pub status: &'a str,
    pub cancel: &'a str,
    pub confirm: &'a str,
}

pub struct Styles {
    pub secondary: ButtonStyle,
    pub primary: ButtonStyle,
    pub surface: fn(&Theme) -> container::Style,
    pub danger: Color,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    First,
    Second,
    Third,
    Cancel,
    Confirm,
}

/// The host supplies stable identity and admission, and decorates each stock
/// button for its own keyboard policy. The button and decorator receive the
/// same action; disabled controls remain visible. No control state lives here.
pub fn review<'a, M: Clone + 'a>(
    labels: Labels<'a>,
    styles: Styles,
    scroll: Id,
    mut command: impl FnMut(Control) -> (Id, Option<M>),
    mut decorate: impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let mut control = |role, caption: Text<'a>, style: ButtonStyle| {
        let (id, action) = command(role);
        let child = button(caption)
            .width(Length::Fill)
            .style(style)
            .on_press_maybe(action.clone());
        decorate(id, action, child.into())
    };

    let rows = 10 + labels.outcome.is_some() as usize + labels.error.is_some() as usize;
    let mut details = Column::with_capacity(rows)
        .width(Length::Fill)
        .spacing(12)
        .push(text(labels.title).size(24))
        .push(text(labels.facts).wrapping(Wrapping::Glyph))
        .push(text(labels.current).size(14));
    for (slot, caption) in [Control::First, Control::Second, Control::Third]
        .into_iter()
        .zip(labels.choices)
    {
        details = details.push(control(slot, text(caption).size(14), styles.secondary));
    }
    for caption in [labels.explanation, labels.compatibility] {
        details = details.push(text(caption).size(13).wrapping(Wrapping::WordOrGlyph));
    }
    details = details.push(text(labels.policy).size(13));
    if let Some(outcome) = labels.outcome {
        details = details.push(text(outcome).wrapping(Wrapping::WordOrGlyph));
    }
    if let Some(error) = labels.error {
        details = details.push(
            text(error)
                .wrapping(Wrapping::WordOrGlyph)
                .color(styles.danger),
        );
    }
    let details = details.push(text(labels.status).size(13));
    let footer = Column::with_capacity(2)
        .width(Length::Fill)
        .spacing(8)
        .push(control(
            Control::Cancel,
            text(labels.cancel),
            styles.secondary,
        ))
        .push(control(
            Control::Confirm,
            text(labels.confirm),
            styles.primary,
        ));
    let panel: ReviewPanel<ReviewElement<'a, M>> = ReviewPanel {
        body: scrollable(details).id(scroll).height(Length::Fill).into(),
        footer: footer.into(),
    };
    container(panel.mount(12.0))
        .padding(20)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(styles.surface)
        .into()
}
