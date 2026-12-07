// SPDX-License-Identifier: Apache-2.0

//! Two bounded viewports. Measure the footer first at its own cap, then offer
//! the remaining room to the body. The resulting order on screen is reversed.
#![no_std]
#![forbid(unsafe_code)]

use core::ops::{Add, Sub};

/// A naturally sized dialog stops after its contents. A full-height panel
/// reserves the whole body viewport even when its contents are short.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BodyExtent {
    /// Cap the measured body at its available height.
    Wrap,
    /// Pin the footer below the entire available body viewport.
    Fill,
}

/// Which child the host is asked to measure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Part {
    /// Scrolling content.
    Body,
    /// Actions or other fixed content.
    Footer,
}

/// A viewport and the backend-owned measurement made at its actual constraints.
#[derive(Debug)]
pub struct Slot<S, V> {
    /// Offset along the layout axis, relative to the body origin.
    pub offset: S,
    /// Visible extent, possibly less than the intrinsic child extent.
    pub extent: S,
    /// Original measurement for placement without remeasuring.
    pub child: V,
}

/// The body and footer in paint and traversal order.
#[derive(Debug)]
pub struct Panel<S, V> {
    /// Scrollable content.
    pub body: Slot<S, V>,
    /// Actions or other content below the scrollable body.
    pub footer: Slot<S, V>,
}

fn smaller<S: Copy + PartialOrd>(a: S, b: S) -> S {
    if a < b { a } else { b }
}

fn remaining<S: Copy + PartialOrd + Default + Sub<Output = S>>(room: S, used: S) -> S {
    if room > used {
        room - used
    } else {
        S::default()
    }
}

/// Allocate the slots in the caller's own units (integer device pixels or
/// floating-point logical units). Supply finite nonnegative extents, with
/// `S::default()` equal to zero. The callback runs once per child (footer before body)
/// and returns the reusable measurement and its natural height.
///
/// `footer_cap` is the footer's effective constraint, already resolved by
/// the backend; e.g. an Android packed spec, or the Iced height less the
/// inter-slot gap. `body_constraint` converts the remaining budget to
/// the maximum representable by the host before body measurement; it may shrink
/// but never expand the offered space.
pub fn measure<S, V>(
    room: S,
    spacing: S,
    footer_cap: S,
    policy: BodyExtent,
    body_constraint: impl FnOnce(S) -> S,
    mut measure_child: impl FnMut(Part, S) -> (V, S),
) -> Panel<S, V>
where
    S: Copy + PartialOrd + Default + Sub<Output = S> + Add<Output = S>,
{
    let gap = smaller(spacing, room);
    let (footer, wanted_footer) = measure_child(Part::Footer, footer_cap);
    let footer_extent = smaller(wanted_footer, footer_cap);
    let budget = remaining(remaining(room, gap), footer_extent);
    let cap = smaller(body_constraint(budget), budget);
    let (body, wanted_body) = measure_child(Part::Body, cap);
    let body_extent = match policy {
        BodyExtent::Wrap => smaller(wanted_body, cap),
        BodyExtent::Fill => cap,
    };
    Panel {
        body: Slot {
            offset: S::default(),
            extent: body_extent,
            child: body,
        },
        footer: Slot {
            offset: body_extent + gap,
            extent: footer_extent,
            child: footer,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{BodyExtent, Part, measure};

    #[test]
    fn footer_first_but_body_placed_first() {
        for (policy, expected) in [(BodyExtent::Fill, 48.5_f32), (BodyExtent::Wrap, 4.5)] {
            let mut order = 0;
            let panel = measure(
                80.5,
                3.25,
                76.0,
                policy,
                |n| n,
                |part, cap| {
                    order += 1;
                    match part {
                        Part::Footer => {
                            assert_eq!((order, cap), (1, 76.0));
                            ('f', 28.75)
                        }
                        Part::Body => {
                            assert_eq!((order, cap), (2, 48.5));
                            ('b', 4.5)
                        }
                    }
                },
            );
            assert_eq!(
                (panel.body.offset, panel.body.extent, panel.body.child),
                (0.0, expected, 'b')
            );
            assert_eq!(
                (panel.footer.offset, panel.footer.extent, panel.footer.child),
                (expected + 3.25, 28.75, 'f')
            );
        }
    }

    #[test]
    fn capped_viewports_use_the_actual_body_constraint() {
        let panel = measure(
            80_i32,
            0,
            36,
            BodyExtent::Wrap,
            |n| n & 31,
            |part, cap| match part {
                Part::Footer => ((), 90),
                Part::Body => {
                    assert_eq!(cap, 12);
                    ((), 20)
                }
            },
        );
        assert_eq!(
            (panel.body.extent, panel.footer.offset, panel.footer.extent),
            (12, 12, 36)
        );
        // A constraint adapter cannot invent space or overflow offset + gap.
        let p = measure(255_u8, 8, 10, BodyExtent::Fill, |_| 255, |_, _| ((), 4));
        assert_eq!((p.body.extent, p.footer.offset), (243, 251));
        let empty = measure(0_u32, 8, 0, BodyExtent::Fill, |n| n, |_, _| ((), 80));
        assert_eq!(
            (empty.body.extent, empty.footer.offset, empty.footer.extent),
            (0, 0, 0)
        );
    }
}
