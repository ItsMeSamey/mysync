// SPDX-License-Identifier: Apache-2.0
//! The desktop surface shown before normal content can use text. The caller
//! supplies its brand mark, close command and keyboard policy.
use crate::ReviewElement;
use iced_core::{Alignment, Border, Color, Length, Theme};
use iced_widget::{Column, Space, button, column, container, row};

pub fn waiting<'a, M: 'a>(mark: ReviewElement<'a, M>) -> ReviewElement<'a, M> {
    container(mark).center_x(Length::Fill).center_y(Length::Fill).into()
}

fn ink<'a, M: 'a>(color: Color, w: f32, h: f32) -> ReviewElement<'a, M> {
    container(Space::new()).width(w).height(h)
        .style(move |_| container::Style { background: Some(color.into()), ..Default::default() })
        .into()
}

fn cross<'a, M: 'a>(color: Color) -> ReviewElement<'a, M> {
    let mut glyph = Column::with_capacity(11);
    for inset in [0_u8, 2, 4, 6, 8, 10, 8, 6, 4, 2, 0].map(f32::from) {
        let width = 24.0 - 2.0 * inset;
        let strokes = if width > 8.0 {
            row![ink(color, 4.0, 2.0), Space::new().width(width - 8.0), ink(color, 4.0, 2.0)].into()
        } else {
            ink(color, width, 2.0)
        };
        glyph = glyph.push(row![Space::new().width(inset), strokes, Space::new().width(inset)]);
    }
    glyph.into()
}

pub fn failed<'a, M: Clone + 'a>(
    color: Color,
    action: M,
    decorate_close: impl FnOnce(M, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let symbol = container(column![ink(color, 6.0, 22.0), ink(color, 6.0, 6.0)].spacing(6))
        .center_x(64).center_y(64)
        .style(move |_| container::Style {
            border: Border { color, width: 3.0, radius: 12.into() },
            ..Default::default()
        });
    let glyph = container(cross(color)).center_x(Length::Fill).center_y(Length::Fill);
    let hit = button(glyph).on_press(action.clone()).padding(0).width(48).height(48)
        .style(move |theme: &Theme, status| button::Style {
            border: Border { color, width: 2.0, radius: 8.into() },
            background: Some(theme.palette().background.into()),
            ..button::secondary(theme, status)
        });
    let close = decorate_close(action, container(hit).padding(4).into());
    container(column![symbol, close].align_x(Alignment::Center).spacing(16))
        .center_x(Length::Fill).center_y(Length::Fill).into()
}
