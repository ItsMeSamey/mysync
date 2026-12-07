// SPDX-License-Identifier: Apache-2.0
//! Pending setup and access review in the desktop application's existing window.
//! The caller provides ordered display values and already-admitted commands.
//! No folder, grant, keyboard policy or operation is owned by this module.

use super::{ButtonStyle, ReviewElement};
use iced_core::{Color, Length, Theme, text::{Fragment, Wrapping}, widget::Id};
use iced_widget::{Column, button, container, rule, scrollable, text};
use native_ui_iced::ReviewPanel;

/// The scroll identity belongs to the route, not to its current record.
pub struct Page<'a> {
    pub title: &'a str,
    pub scroll: Id,
    pub secondary: ButtonStyle,
    pub primary: ButtonStyle,
    pub surface: fn(&Theme) -> container::Style,
}

/// Absence of a message disables the real button; it does not hide the caption.
pub struct Command<'a, M> {
    pub id: Id,
    pub caption: Fragment<'a>,
    pub message: Option<M>,
}

impl<'a, M: Clone + 'a> Command<'a, M> {
    fn button(
        self,
        style: ButtonStyle,
        glyphs: bool,
        decorate: &mut impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
    ) -> ReviewElement<'a, M> {
        let caption = text(self.caption);
        let content = if glyphs { caption.wrapping(Wrapping::Glyph) } else { caption };
        let child = button(content).width(Length::Fill).style(style)
            .on_press_maybe(self.message.clone());
        decorate(self.id, self.message, child.into())
    }
}

impl<'a> Page<'a> {
    fn body<M: 'a>(&self, error: Option<Fragment<'a>>) -> Column<'a, M> {
        let title = Column::new().width(Length::Fill).spacing(16).push(text(self.title).size(24));
        match error {
            Some(value) => title.push(text(value).wrapping(Wrapping::WordOrGlyph)),
            None => title,
        }
    }

    fn finish<M: 'a>(self, body: Column<'a, M>, controls: Column<'a, M>) -> ReviewElement<'a, M> {
        let panel: ReviewPanel<ReviewElement<'a, M>> = ReviewPanel {
            body: scrollable(body).id(self.scroll).height(Length::Fill).into(),
            footer: controls.width(Length::Fill).spacing(8).into(),
        };
        container(panel.mount(12.0)).padding(20)
            .width(Length::Fill).height(Length::Fill).style(self.surface).into()
    }
}

/// One reviewed folder summary; long identities can break at glyph boundaries.
pub struct Folder<'a> {
    pub name: &'a str,
    pub identity: Fragment<'a>,
    pub groups: Fragment<'a>,
    pub recovery: &'a str,
}

impl<'a> Folder<'a> {
    fn details<M: 'a>(self) -> Column<'a, M> {
        Column::with_capacity(4).width(Length::Fill).spacing(12)
            .push(text(self.name).size(20))
            .push(text(self.identity).wrapping(Wrapping::Glyph))
            .push(text(self.groups).wrapping(Wrapping::Glyph))
            .push(text(self.recovery).size(13))
    }
}

/// A list row. Group actions follow the caller's exact ordering and identity.
pub struct Item<'a, M, G> {
    pub folder: Folder<'a>,
    pub sharing_hint: Option<&'a str>,
    pub groups: G,
    pub retry: Command<'a, M>,
    pub discard: Command<'a, M>,
    pub unavailable: Option<&'a str>,
}

/// Present all pending items; a read error may accompany previously read rows.
pub fn pending_list<'a, M: Clone + 'a, G: IntoIterator<Item = Command<'a, M>>>(
    page: Page<'a>, load_error: Option<Fragment<'a>>, empty: Option<&'a str>,
    rows: impl IntoIterator<Item = Item<'a, M, G>>, close: Command<'a, M>,
    mut decorate: impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let mut body = page.body(load_error);
    if let Some(empty) = empty { body = body.push(text(empty)); }
    let secondary = page.secondary;
    for row in rows {
        body = body.push(row.folder.details());
        if let Some(hint) = row.sharing_hint {
            body = body.push(text(hint).size(13));
            for group in row.groups {
                body = body.push(group.button(secondary, true, &mut decorate));
            }
        }
        body = body.push(row.retry.button(secondary, false, &mut decorate))
            .push(row.discard.button(secondary, false, &mut decorate));
        if let Some(hint) = row.unavailable { body = body.push(text(hint).size(12)); }
        body = body.push(rule::horizontal(1));
    }
    page.finish(body, Column::with_capacity(1).push(close.button(secondary, false, &mut decorate)))
}

/// The confirmation retains the captured account and independent outcome/close notices.
pub struct Confirmation<'a, M> {
    pub folder: Folder<'a>,
    pub account: Option<Fragment<'a>>,
    pub question: &'a str,
    pub outcome: Option<(&'a str, Color)>,
    pub waiting: Option<&'a str>,
    pub back: Command<'a, M>,
    pub confirm: Command<'a, M>,
}

/// Present the confirmation for one pending setup, without deriving authority from its copy.
pub fn pending_confirmation<'a, M: Clone + 'a>(
    page: Page<'a>, load_error: Option<Fragment<'a>>, review: Confirmation<'a, M>,
    mut decorate: impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M> {
    let mut body = page.body(load_error).push(review.folder.details());
    if let Some(account) = review.account {
        body = body.push(text(account).wrapping(Wrapping::Glyph));
    }
    body = body.push(text(review.question).size(14).wrapping(Wrapping::WordOrGlyph));
    if let Some((message, color)) = review.outcome {
        body = body.push(text(message).color(color).wrapping(Wrapping::WordOrGlyph));
    }
    if let Some(waiting) = review.waiting { body = body.push(text(waiting)); }
    let footer = Column::with_capacity(2)
        .push(review.back.button(page.secondary, false, &mut decorate))
        .push(review.confirm.button(page.primary, false, &mut decorate));
    page.finish(body, footer)
}

/// Captions and ordered display values from a single sharing description.
pub struct Audience<'a, I, J, K> {
    pub folder: Fragment<'a>,
    pub group: Fragment<'a>,
    pub scope: &'a str,
    pub members: (&'a str, I),
    pub existing: (&'a str, J),
    pub bundle: (&'a str, K),
}

fn section<'a, M: 'a>(
    body: Column<'a, M>, (title, entries): (&'a str, impl IntoIterator<Item = Fragment<'a>>),
) -> Column<'a, M> {
    entries.into_iter().fold(body.push(text(title).size(16)), |rows, line| {
        rows.push(text(line).wrapping(Wrapping::Glyph))
    })
}

/// Present a single audience and its access scope; a description and an error
/// can coexist. The caller chooses both actions, including for nested reviews.
pub fn sharing_review<'a, M: Clone + 'a, I, J, K>(
    page: Page<'a>, description: Option<Audience<'a, I, J, K>>, error: Option<&'a str>,
    status: &'a str, dismiss: Command<'a, M>, confirm: Command<'a, M>,
    mut decorate: impl FnMut(Id, Option<M>, ReviewElement<'a, M>) -> ReviewElement<'a, M>,
) -> ReviewElement<'a, M>
where
    I: IntoIterator<Item = Fragment<'a>>,
    J: IntoIterator<Item = Fragment<'a>>,
    K: IntoIterator<Item = Fragment<'a>>,
{
    let mut body = page.body(None);
    if let Some(a) = description {
        let facts = Column::new().width(Length::Fill).spacing(12)
            .push(text(a.folder).wrapping(Wrapping::Glyph))
            .push(text(a.group).wrapping(Wrapping::Glyph))
            .push(text(a.scope).size(13));
        let facts = section(facts, a.members);
        let facts = section(facts, a.existing);
        body = body.push(section(facts, a.bundle));
    }
    if let Some(error) = error {
        body = body.push(text(error).size(14).wrapping(Wrapping::WordOrGlyph));
    }
    body = body.push(text(status).size(13).wrapping(Wrapping::WordOrGlyph));
    let footer = Column::with_capacity(2)
        .push(dismiss.button(page.secondary, false, &mut decorate))
        .push(confirm.button(page.primary, false, &mut decorate));
    page.finish(body, footer)
}
