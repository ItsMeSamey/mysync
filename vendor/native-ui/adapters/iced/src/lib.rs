// SPDX-License-Identifier: Apache-2.0
//! In-process Iced mounts for library-owned presentation layouts.
#![forbid(unsafe_code)]

use iced_core::{
    Clipboard, Element, Event, Layout, Length, Point, Rectangle, Shell, Size, Vector, Widget,
    layout, mouse, overlay, renderer,
    widget::{Operation, Tree},
};
use native_ui_panel_layout::{BodyExtent, Part, Slot, measure};

/// A bounded, full-height review panel with two real Iced children.
/// The body supplies its own scrolling and identity. The footer supplies its
/// controls in traversal order. No actions, focus state or scroll offsets are
/// held here; rebuilding the panel diffs the same two child trees.
pub struct ReviewPanel<E> {
    /// Scrolling content above the actions.
    pub body: E,
    /// Fixed actions below the body.
    pub footer: E,
}

impl<'a, M: 'a, T: 'a, R: iced_core::Renderer + 'a> ReviewPanel<Element<'a, M, T, R>> {
    /// Mount within finite parent width and height in Iced logical units.
    /// The gap is taken from the body budget before measuring the footer.
    pub fn mount(self, gap: f32) -> Element<'a, M, T, R> {
        Element::new(Mount {
            slots: [self.body, self.footer],
            gap: gap.max(0.0),
        })
    }
}

struct Mount<E> {
    slots: [E; 2],
    gap: f32,
}

// Most children honor the exact frame offered by the solver. Only when a
// child returns other bounds do we keep the two separate clip rectangles.
// All nodes share ONE Vec; the trailing rects have no widget state/children.
fn placed(
    size: Size,
    body: Slot<f32, layout::Node>,
    footer: Slot<f32, layout::Node>,
) -> layout::Node {
    let fits = |slot: &Slot<f32, layout::Node>| {
        let b = slot.child.bounds();
        b.x == 0.0 && b.y == 0.0 && b.width == size.width && b.height == slot.extent
    };
    let extra = !(fits(&body) && fits(&footer));
    let mut nodes = Vec::with_capacity(if extra { 4 } else { 2 });
    let frame = |slot: &Slot<f32, layout::Node>| {
        layout::Node::new(Size::new(size.width, slot.extent)).move_to(Point::new(0.0, slot.offset))
    };
    let clips = extra.then(|| [frame(&body), frame(&footer)]);
    nodes.push(body.child.translate(Vector::new(0.0, body.offset)));
    nodes.push(footer.child.translate(Vector::new(0.0, footer.offset)));
    if let Some(clips) = clips {
        nodes.extend(clips);
    }
    layout::Node::with_children(size, nodes)
}

fn slots(layout: Layout<'_>) -> [(Layout<'_>, Rectangle); 2] {
    let mut it = layout.children();
    let b = it.next().expect("body");
    let f = it.next().expect("footer");
    [
        (b, it.next().unwrap_or(b).bounds()),
        (f, it.next().unwrap_or(f).bounds()),
    ]
}

// Preserve coordinates of captured drags. Scrollable deliberately calls
// land() for an already-grabbed thumb; ordinary hover/new hits use position().
fn slot_cursor(cursor: mouse::Cursor, clip: Rectangle) -> mouse::Cursor {
    if cursor.is_over(clip) {
        cursor
    } else {
        cursor.levitate()
    }
}

impl<M, T, R: iced_core::Renderer> Widget<M, T, R> for Mount<Element<'_, M, T, R>> {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn children(&self) -> Vec<Tree> {
        self.slots.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.slots);
    }

    fn layout(&mut self, tree: &mut Tree, renderer: &R, limits: &layout::Limits) -> layout::Node {
        // A full-height panel cannot infer a viewport from an unbounded parent.
        // An unbounded axis contributes only its finite minimum, never infinity.
        let bound = |max: f32, min: f32| {
            if max.is_finite() {
                max.max(0.0)
            } else if min.is_finite() {
                min.max(0.0)
            } else {
                0.0
            }
        };
        let size = Size::new(
            bound(limits.max().width, limits.min().width),
            bound(limits.max().height, limits.min().height),
        );
        let gap = self.gap.min(size.height);
        let p = measure(
            size.height,
            gap,
            size.height - gap,
            BodyExtent::Fill,
            |n| n,
            |part, cap| {
                let (index, min_height) = match part {
                    Part::Body => (0, cap),
                    Part::Footer => (1, 0.0),
                };
                let limits = layout::Limits::new(
                    Size::new(size.width, min_height),
                    Size::new(size.width, cap),
                );
                let node = self.slots[index].as_widget_mut().layout(
                    &mut tree.children[index],
                    renderer,
                    &limits,
                );
                let height = node.size().height;
                (node, height)
            },
        );
        placed(size, p.body, p.footer)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &R,
        op: &mut dyn Operation,
    ) {
        op.container(None, layout.bounds());
        op.traverse(&mut |op| {
            for ((element, state), slot) in self
                .slots
                .iter_mut()
                .zip(&mut tree.children)
                .zip(layout.children())
            {
                element.as_widget_mut().operate(state, slot, renderer, op);
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &R,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        for ((element, state), (slot, frame)) in self
            .slots
            .iter_mut()
            .zip(&mut tree.children)
            .zip(slots(layout))
        {
            let clip = frame.intersection(viewport).unwrap_or_default();
            let cursor = slot_cursor(cursor, clip);
            // Always forward blur, releases and non-pointer events, even when a slot is clipped.
            element.as_widget_mut().update(
                state, event, slot, cursor, renderer, clipboard, shell, &clip,
            );
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &R,
    ) -> mouse::Interaction {
        self.slots
            .iter()
            .zip(&tree.children)
            .zip(slots(layout))
            .map(|((element, state), (slot, frame))| {
                let clip = frame.intersection(viewport).unwrap_or_default();
                element.as_widget().mouse_interaction(
                    state,
                    slot,
                    slot_cursor(cursor, clip),
                    &clip,
                    renderer,
                )
            })
            .max()
            .unwrap_or_default()
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut R,
        theme: &T,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        for ((element, state), (slot, frame)) in
            self.slots.iter().zip(&tree.children).zip(slots(layout))
        {
            if let Some(clip) = frame.intersection(viewport) {
                renderer.with_layer(clip, |renderer| {
                    element.as_widget().draw(
                        state,
                        renderer,
                        theme,
                        style,
                        slot,
                        slot_cursor(cursor, clip),
                        &clip,
                    );
                });
            }
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &R,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, M, T, R>> {
        // Like Iced's stock compound widgets, popups belong to the outer viewport,
        // not the inline clip. Pass window translation and child layout once.
        overlay::from_children(
            &mut self.slots,
            tree,
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}
