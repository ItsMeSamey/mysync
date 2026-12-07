// SPDX-License-Identifier: Apache-2.0
//! Test the public mount, not an imitation of a scrollable, button or app.
use iced_core::{
    Background, Clipboard, Element, Event, Layout, Length, Overlay, Point, Rectangle, Renderer,
    Shell, Size, Transformation, Vector, Widget, clipboard, image, layout, mouse, overlay,
    renderer, touch,
    widget::{Id, Operation, Tree, tree},
};
use native_ui_iced::ReviewPanel;

fn rect(x: f32, y: f32, width: f32, height: f32) -> Rectangle {
    Rectangle {
        x,
        y,
        width,
        height,
    }
}

// Observe actual layer push/paint/pop, without a GPU or pixel claim.
#[derive(Default)]
struct Layers {
    active: Option<Rectangle>,
    draws: Vec<(&'static str, Rectangle)>,
}

impl Renderer for Layers {
    fn start_layer(&mut self, clip: Rectangle) {
        assert!(self.active.replace(clip).is_none());
    }
    fn end_layer(&mut self) {
        assert!(self.active.take().is_some());
    }
    fn start_transformation(&mut self, _: Transformation) {
        unreachable!()
    }
    fn end_transformation(&mut self) {
        unreachable!()
    }
    fn fill_quad(&mut self, _: renderer::Quad, _: impl Into<Background>) {
        unreachable!()
    }
    fn reset(&mut self, _: Rectangle) {
        unreachable!()
    }
    fn allocate_image(
        &mut self,
        _: &image::Handle,
        _: impl FnOnce(Result<image::Allocation, image::Error>) + Send + 'static,
    ) {
        unreachable!()
    }
}

#[derive(Debug, PartialEq)]
struct Visit(&'static str, u8, mouse::Cursor, Rectangle, bool);
struct Child {
    name: &'static str,
    shifted: bool,
}
struct Visits(u8);

impl Widget<Visit, (), Layers> for Child {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<Visits>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(Visits(0))
    }
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }
    fn layout(&mut self, _: &mut Tree, _: &Layers, limits: &layout::Limits) -> layout::Node {
        let max = limits.max();
        let body = self.name == "body";
        let h = if body { max.height } else { 16.5 };
        // Offset+oversized body: inline geometry differs from the slot clip.
        if self.shifted && body {
            layout::Node::new(Size::new(max.width + 2., h + 7.)).move_to(Point::new(1.5, 2.))
        } else {
            layout::Node::new(Size::new(max.width, h))
        }
    }
    fn update(
        &mut self,
        t: &mut Tree,
        event: &Event,
        _: Layout<'_>,
        cursor: mouse::Cursor,
        _: &Layers,
        _: &mut dyn Clipboard,
        shell: &mut Shell<'_, Visit>,
        vp: &Rectangle,
    ) {
        let count = &mut t.state.downcast_mut::<Visits>().0;
        *count += if self.name == "body" { 1 } else { 2 };
        let lost = matches!(event,Event::Touch(touch::Event::FingerLost { id,position }) if *id==touch::Finger(42) && *position==Point::new(20.,80.));
        if lost && self.name == "body" {
            shell.capture_event();
        }
        shell.publish(Visit(self.name, *count, cursor, *vp, lost));
    }
    fn operate(&mut self, _: &mut Tree, l: Layout<'_>, _: &Layers, op: &mut dyn Operation) {
        op.container(Some(&Id::new(self.name)), l.bounds());
    }
    fn draw(
        &self,
        _: &Tree,
        r: &mut Layers,
        _: &(),
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
        vp: &Rectangle,
    ) {
        assert_eq!(r.active, Some(*vp));
        r.draws.push((self.name, *vp));
    }
    fn overlay<'a>(
        &'a mut self,
        _: &'a mut Tree,
        l: Layout<'a>,
        _: &Layers,
        vp: &Rectangle,
        tr: Vector,
    ) -> Option<overlay::Element<'a, Visit, (), Layers>> {
        Some(overlay::Element::new(Box::new(Popup {
            bounds: Rectangle::new(l.position() + tr, vp.size()),
            order: if self.name == "body" { 1. } else { 2. },
        })))
    }
}

struct Popup {
    bounds: Rectangle,
    order: f32,
}
impl Overlay<Visit, (), Layers> for Popup {
    fn index(&self) -> f32 {
        self.order
    }
    fn layout(&mut self, _: &Layers, _: Size) -> layout::Node {
        layout::Node::new(self.bounds.size()).move_to(self.bounds.position())
    }
    fn draw(&self, _: &mut Layers, _: &(), _: &renderer::Style, _: Layout<'_>, _: mouse::Cursor) {}
}

#[derive(Default)]
struct Stops(Vec<(Id, Rectangle)>);
impl Operation for Stops {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
        visit(self);
    }
    fn container(&mut self, id: Option<&Id>, b: Rectangle) {
        if let Some(id) = id {
            self.0.push((id.clone(), b));
        }
    }
}

fn panel(shifted: bool) -> Element<'static, Visit, (), Layers> {
    ReviewPanel {
        body: Element::new(Child {
            name: "body",
            shifted,
        }),
        footer: Element::new(Child {
            name: "footer",
            shifted,
        }),
    }
    .mount(3.25)
}

#[test]
fn rebuilt_panel_keeps_both_child_states_and_routes_through_their_real_layouts() {
    let mut r = Layers::default();
    let mut root = panel(false);
    let mut state = Tree::new(&root);
    let size = Size::new(64.5, 80.5);
    let limits = layout::Limits::new(Size::ZERO, size);
    let vp = rect(6., 10., 52., 76.);
    let p = Point::new(20., 80.);
    let clips = [rect(6., 10., 52., 58.75), rect(6., 72., 52., 14.)];
    for shifted in [false, true] {
        if shifted {
            root = panel(true);
            state.diff(&root);
        }
        let w = root.as_widget_mut();
        let node = w.layout(&mut state, &r, &limits);
        let l = Layout::with_offset(Vector::new(4., 8.), &node);
        let body = if shifted {
            rect(5.5, 10., 66.5, 67.75)
        } else {
            rect(4., 8., 64.5, 60.75)
        };
        let footer = rect(4., 72., 64.5, 16.5);
        let mut stops = Stops::default();
        w.operate(&mut state, l, &r, &mut stops);
        assert_eq!(
            stops.0,
            [(Id::new("body"), body), (Id::new("footer"), footer)]
        );

        let (event, cursor) = if shifted {
            (
                Event::Touch(touch::Event::FingerLost {
                    id: touch::Finger(42),
                    position: p,
                }),
                mouse::Cursor::Levitating(p),
            )
        } else {
            (
                Event::Mouse(mouse::Event::CursorMoved { position: p }),
                mouse::Cursor::Available(p),
            )
        };
        let mut messages = Vec::new();
        {
            let mut shell = Shell::new(&mut messages);
            w.update(
                &mut state,
                &event,
                l,
                cursor,
                &r,
                &mut clipboard::Null,
                &mut shell,
                &vp,
            );
            assert_eq!(shell.is_event_captured(), shifted);
        }
        let pass = if shifted { 2 } else { 1 };
        assert_eq!(
            messages,
            [
                Visit(
                    "body",
                    pass,
                    mouse::Cursor::Levitating(p),
                    clips[0],
                    shifted
                ),
                Visit("footer", 2 * pass, cursor, clips[1], shifted)
            ]
        );

        w.draw(
            &state,
            &mut r,
            &(),
            &renderer::Style::default(),
            l,
            cursor,
            &vp,
        );
        assert!(r.active.is_none());
        assert_eq!(r.draws, [("body", clips[0]), ("footer", clips[1])]);
        r.draws.clear();

        let tr = Vector::new(3., 6.);
        let mut overlay = w
            .overlay(&mut state, l, &r, &vp, tr)
            .expect("child overlays");
        let pop = overlay.as_overlay_mut().layout(&r, Size::new(200., 150.));
        let positions: Vec<_> = Layout::new(&pop).children().map(|x| x.bounds()).collect();
        assert_eq!(
            positions,
            [body, footer].map(|b| Rectangle::new(b.position() + tr, vp.size()))
        );
    }
}
