//! Reveal a selected integration's identity together with its return control.
use iced::advanced::widget::{
    Id, Operation, Tree,
    operation::{Focusable, Outcome, Scrollable},
};
use iced::widget::scrollable::AbsoluteOffset;
use iced::{Rectangle, Task, Vector};

pub(super) fn show_details<Message: Send + 'static>(region: Id, target: Id) -> Task<Message> {
    show_details_at(Id::new("dashboard-page"), region, target, false)
}

pub(super) fn show_details_in<Message: Send + 'static>(
    scroll: Id,
    region: Id,
    target: Id,
) -> Task<Message> {
    show_details_at(scroll, region, target, true)
}

/// Resolve an explicit return against the rebuilt page: a completion may remove
/// its origin between the reducer and this operation. The scope must still name
/// the same account/generation and must disappear while another form is open.
pub(super) fn return_to_control<Message: Send + 'static>(
    scroll: Id,
    scope: Id,
    preferred: Id,
    region: Option<Id>,
    fallback: Id,
) -> Task<Message> {
    iced::advanced::widget::operate(ReturnControl {
        scroll,
        scope,
        preferred,
        region,
        fallback,
        scope_present: false,
        preferred_present: false,
        region_present: false,
        fallback_present: false,
    })
}

struct ReturnControl {
    scroll: Id,
    scope: Id,
    preferred: Id,
    region: Option<Id>,
    fallback: Id,
    scope_present: bool,
    preferred_present: bool,
    region_present: bool,
    fallback_present: bool,
}

impl<Message: Send + 'static> Operation<Message> for ReturnControl {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        visit(self);
    }

    fn container(&mut self, id: Option<&Id>, _: Rectangle) {
        self.scope_present |= id == Some(&self.scope);
        self.region_present |= self
            .region
            .as_ref()
            .is_some_and(|region| id == Some(region));
    }

    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, _: &mut dyn Focusable) {
        self.preferred_present |= id == Some(&self.preferred);
        self.fallback_present |= id == Some(&self.fallback);
    }

    fn finish(&self) -> Outcome<Message> {
        if !self.scope_present {
            return Outcome::None;
        }
        if self.preferred_present && (self.region.is_none() || self.region_present) {
            if let Some(region) = &self.region {
                return Outcome::Chain(Box::new(Measure {
                    scroll: self.scroll.clone(),
                    region: region.clone(),
                    context: None,
                    target: Some(self.preferred.clone()),
                    bounds: None,
                    viewport: None,
                    target_bounds: None,
                    keep_target_visible: true,
                }));
            }
            return Outcome::Chain(Box::new(
                iced::advanced::widget::operation::focusable::focus(self.preferred.clone()),
            ));
        }
        if self.fallback_present {
            return Outcome::Chain(Box::new(
                iced::advanced::widget::operation::focusable::focus(self.fallback.clone()),
            ));
        }
        Outcome::None
    }
}

pub(super) fn reveal_region_in<Message: Send + 'static>(scroll: Id, region: Id) -> Task<Message> {
    reveal_region_with_context(scroll, region, None)
}

/// Keep the optional surrounding content in view when its full span fits.
pub(super) fn reveal_region_with_context<Message: Send + 'static>(
    scroll: Id,
    region: Id,
    context: Option<(Id, Id)>,
) -> Task<Message> {
    iced::advanced::widget::operate(Measure {
        scroll,
        region,
        context: context.map(|(start, end)| RevealContext {
            start,
            end,
            start_bounds: None,
            end_bounds: None,
        }),
        target: None,
        bounds: None,
        viewport: None,
        target_bounds: None,
        keep_target_visible: false,
    })
}

fn show_details_at<Message: Send + 'static>(
    scroll: Id,
    region: Id,
    target: Id,
    keep_target_visible: bool,
) -> Task<Message> {
    iced::advanced::widget::operate(Measure {
        scroll,
        region,
        target: Some(target),
        context: None,
        bounds: None,
        viewport: None,
        target_bounds: None,
        keep_target_visible,
    })
}
struct RevealContext {
    start: Id,
    end: Id,
    start_bounds: Option<Rectangle>,
    end_bounds: Option<Rectangle>,
}

struct Measure {
    scroll: Id,
    region: Id,
    context: Option<RevealContext>,
    target: Option<Id>,
    bounds: Option<Rectangle>,
    viewport: Option<(Rectangle, Rectangle)>,
    target_bounds: Option<Rectangle>,
    keep_target_visible: bool,
}
impl<Message: Send + 'static> Operation<Message> for Measure {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        visit(self);
    }
    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if id == Some(&self.region) {
            self.bounds = Some(bounds);
        }
        if let Some(context) = &mut self.context {
            if id == Some(&context.start) {
                context.start_bounds = Some(bounds);
            } else if id == Some(&context.end) {
                context.end_bounds = Some(bounds);
            }
        }
    }
    fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, _: &mut dyn Focusable) {
        if self
            .target
            .as_ref()
            .is_some_and(|target| id == Some(target))
        {
            self.target_bounds = Some(bounds);
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content: Rectangle,
        _: Vector,
        _: &mut dyn Scrollable,
    ) {
        if id == Some(&self.scroll) {
            self.viewport = Some((bounds, content));
        }
    }
    fn finish(&self) -> Outcome<Message> {
        let (Some(region), Some((viewport, content))) = (self.bounds, self.viewport) else {
            return Outcome::None;
        };
        if self.target.is_some() && self.target_bounds.is_none() {
            return Outcome::None;
        }
        let margin = 4.0_f32.min(viewport.height / 4.0);
        // Container bounds are content coordinates; align the measured region's
        // top with its viewport, preserving enough room for the identity below.
        let maximum = (content.height - viewport.height).max(0.0);
        let start_y = match &self.context {
            Some(RevealContext {
                start_bounds: Some(start),
                end_bounds: Some(end),
                ..
            }) if start.y <= region.y
                && region.y + region.height <= end.y + 0.5
                && end.y + end.height - start.y <= viewport.height - 2.0 * margin =>
            {
                start.y
            }
            _ => region.y,
        };
        let mut y = (start_y - viewport.y - margin).clamp(0.0, maximum);
        if self.keep_target_visible
            && region.height > viewport.height - 2.0 * margin
            && let Some(target) = self.target_bounds
        {
            // An oversized row cannot show all context and its action at once.
            // Reveal as much preceding context as fits without hiding focus.
            let top = target.y - viewport.y - margin;
            let bottom = target.y + target.height - viewport.y - viewport.height + margin;
            y = if bottom <= top {
                y.clamp(bottom, top)
            } else {
                top
            }
            .clamp(0.0, maximum);
        }
        if !y.is_finite() {
            return Outcome::None;
        }
        // Iced executes this chain synchronously on the same UI tree. Missing
        // account/generation IDs above leave both focus and scroll untouched.
        Outcome::Chain(Box::new(Apply {
            scroll: self.scroll.clone(),
            target: self.target.clone(),
            y,
        }))
    }
}
struct Apply {
    scroll: Id,
    target: Option<Id>,
    y: f32,
}
impl<Message> Operation<Message> for Apply {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        visit(self);
    }
    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        if let Some(target) = &self.target {
            if id == Some(target) {
                state.focus();
            } else {
                state.unfocus();
            }
        }
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        state: &mut dyn Scrollable,
    ) {
        if id == Some(&self.scroll) {
            state.scroll_to(AbsoluteOffset {
                x: None,
                y: Some(self.y),
            });
        }
    }
}

// Responsive pane replacement can remove the focused control. Preserve any
// surviving focus (including navigation outside Apps); otherwise use a target
// within this exact account/generation page. No asynchronous geometry is retained.
pub(super) fn restore_missing_focus<Message: Send + 'static>(
    scope: Id,
    targets: Vec<Id>,
) -> Task<Message> {
    iced::advanced::widget::operate(MissingFocus {
        scope,
        targets,
        present: Vec::new(),
        scope_present: false,
        focused: false,
        reveal: None,
        prior_folder_focus: false,
        require_app_focus: false,
        prior_app_focus: false,
    })
}

#[derive(Default)]
pub(super) struct RemovedAppFocus {
    pub(super) scope: Option<Id>,
    pub(super) pending: bool,
}

pub(super) fn tree_has_app_focus(tree: &Tree) -> bool {
    fn editor_focused(tree: &Tree) -> bool {
        type Editor = iced::widget::text_input::State<
            <iced::Renderer as iced::advanced::text::Renderer>::Paragraph,
        >;
        (tree.tag == iced::advanced::widget::tree::Tag::of::<Editor>()
            && tree.state.downcast_ref::<Editor>().is_focused())
            || tree.children.iter().any(editor_focused)
    }
    super::keyboard::tree_contains_focused_control(tree) || editor_focused(tree)
}

pub(super) fn restore_removed_app_focus<Message: Send + 'static>(
    scope: Id,
    targets: Vec<Id>,
) -> Task<Message> {
    iced::advanced::widget::operate(MissingFocus {
        scope,
        targets,
        present: Vec::new(),
        scope_present: false,
        focused: false,
        reveal: None,
        prior_folder_focus: false,
        require_app_focus: true,
        prior_app_focus: false,
    })
}

pub(super) struct RemovedFolderFocus(pub(super) bool);

pub(super) fn discard_removed_folder_focus<Message: Send + 'static>() -> Task<Message> {
    struct Discard;
    impl<Message> Operation<Message> for Discard {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Message>)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(removed) = state.downcast_mut::<RemovedFolderFocus>() {
                removed.0 = false;
            }
        }
    }
    iced::advanced::widget::operate(Discard)
}

pub(super) fn restore_missing_focus_and_reveal<Message: Send + 'static>(
    scope: Id,
    region: Id,
    target: Id,
) -> Task<Message> {
    iced::advanced::widget::operate(MissingFocus {
        scope,
        targets: vec![target],
        present: Vec::new(),
        scope_present: false,
        focused: false,
        reveal: Some(region),
        prior_folder_focus: false,
        require_app_focus: false,
        prior_app_focus: false,
    })
}

struct MissingFocus {
    scope: Id,
    targets: Vec<Id>,
    present: Vec<Id>,
    scope_present: bool,
    focused: bool,
    reveal: Option<Id>,
    prior_folder_focus: bool,
    require_app_focus: bool,
    prior_app_focus: bool,
}

impl<Message: Send + 'static> Operation<Message> for MissingFocus {
    fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<Message>)) {
        visit(self);
    }
    fn container(&mut self, id: Option<&Id>, _: Rectangle) {
        self.scope_present |= id == Some(&self.scope);
    }
    fn scrollable(
        &mut self,
        id: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        _: Vector,
        _: &mut dyn Scrollable,
    ) {
        if self.reveal.is_some() {
            self.scope_present |= id == Some(&self.scope);
        }
    }
    fn focusable(&mut self, id: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        self.focused |= state.is_focused();
        if let Some(id) = id
            && self.targets.contains(id)
        {
            self.present.push(id.clone());
        }
    }
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if self.require_app_focus
            && let Some(removed) = state.downcast_mut::<RemovedAppFocus>()
            && removed.scope.as_ref() == Some(&self.scope)
        {
            self.prior_app_focus |= std::mem::take(&mut removed.pending);
        }
        if self.reveal.is_some()
            && let Some(removed) = state.downcast_mut::<RemovedFolderFocus>()
        {
            self.prior_folder_focus |= std::mem::take(&mut removed.0);
        }
    }
    fn finish(&self) -> Outcome<Message> {
        if self.scope_present
            && !self.focused
            && (!self.require_app_focus || self.prior_app_focus)
            && (self.reveal.is_none() || self.prior_folder_focus)
            && let Some(target) = self
                .targets
                .iter()
                .find(|target| self.present.contains(target))
        {
            if let Some(region) = &self.reveal {
                return Outcome::Chain(Box::new(Measure {
                    scroll: self.scope.clone(),
                    region: region.clone(),
                    context: None,
                    target: Some(target.clone()),
                    bounds: None,
                    viewport: None,
                    target_bounds: None,
                    keep_target_visible: true,
                }));
            }
            Outcome::Chain(Box::new(iced::advanced::widget::operation::scope(
                self.scope.clone(),
                iced::advanced::widget::operation::focusable::focus(target.clone()),
            )))
        } else {
            Outcome::None
        }
    }
}
