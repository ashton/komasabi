//! Swipe-to-scroll for the bottom panel's strip of thumbnails.
//!
//! The strip shows a window of pages rather than scrolling pixels, so
//! [`swipe`] turns horizontal gestures over it into whole-page steps: a finger
//! or mouse dragged sideways moves it a page for every `step` pixels it
//! travels, following along as it goes, and a flick on release throws it
//! [`FLICK_PAGES`] further. A mouse wheel or a touchpad's sideways swipe
//! scrolls it too.
//!
//! The thumbnails are buttons, and a button takes every press it gets. So the
//! content sees each press as usual, and a tap still clicks; once the press
//! moves past [`DRAG_THRESHOLD`] it becomes a drag, the content gets a
//! `FingerLost` (which cancels the pressed button without clicking it, whether
//! a finger or the mouse pressed it), and the rest of the gesture is ours.

use std::time::{Duration, Instant};

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget, overlay, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, mouse, touch};

/// How far (in logical pixels) a press moves sideways before it's a drag.
const DRAG_THRESHOLD: f32 = 10.0;
/// How fast (pixels per second) a drag must be moving when it's released to
/// count as a flick.
const FLICK_SPEED: f32 = 800.0;
/// How many pages a flick throws the strip on by.
pub const FLICK_PAGES: isize = 4;
/// Movements older than this when the drag is released don't count towards
/// its speed: a finger that stopped before lifting doesn't flick.
const VELOCITY_WINDOW: Duration = Duration::from_millis(100);
/// Pixels of a pixel-precise wheel (a touchpad) per wheel "line".
const PIXELS_PER_LINE: f32 = 40.0;

/// Wraps `content` so horizontal gestures over it report how many pages to
/// scroll by, through `on_scroll`: positive towards the end of the entry. A
/// page is `step` pixels of a drag.
pub fn swipe<'a, Message, Theme, Renderer>(
    content: impl Into<Element<'a, Message, Theme, Renderer>>,
    step: f32,
    on_scroll: impl Fn(isize) -> Message + 'a,
) -> Swipe<'a, Message, Theme, Renderer> {
    Swipe {
        content: content.into(),
        step,
        on_scroll: Box::new(on_scroll),
    }
}

pub struct Swipe<'a, Message, Theme, Renderer> {
    content: Element<'a, Message, Theme, Renderer>,
    step: f32,
    on_scroll: Box<dyn Fn(isize) -> Message + 'a>,
}

/// What's pressing on the strip.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pointer {
    Mouse,
    Finger(touch::Finger),
}

#[derive(Debug, Default)]
struct State {
    gesture: Gesture,
    /// Wheel movement not yet worth a whole page, in lines.
    wheel: f32,
}

#[derive(Debug, Default)]
enum Gesture {
    #[default]
    Idle,
    /// Pressed, but not moved far enough to be a drag: the content has seen
    /// the press and may still take it as a click.
    Pressed { by: Pointer, origin: f32 },
    /// Dragging the strip.
    Dragging {
        by: Pointer,
        origin: f32,
        /// Pages already reported for this drag.
        reported: isize,
        /// Recent positions, for the flick speed on release.
        samples: Vec<(Instant, f32)>,
    },
}

/// The part of a [`Swipe`] that turns gestures into page steps: borrowed
/// apart from its content, which the gesture may need to cancel a press on.
struct Pager<'a, Message> {
    step: f32,
    on_scroll: &'a dyn Fn(isize) -> Message,
}

impl<Message> Pager<'_, Message> {
    /// Handles a gesture event. Returns whether it was the gesture's own, and
    /// so mustn't reach the content.
    fn gesture(
        &self,
        state: &mut State,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
        cancel_press: &mut dyn FnMut(&mut Shell<'_, Message>),
    ) -> bool {
        let (by, x, phase) = match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                match cursor.position_over(bounds) {
                    Some(position) => (Pointer::Mouse, position.x, Phase::Press),
                    None => return false,
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                (Pointer::Mouse, position.x, Phase::Move)
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => (
                Pointer::Mouse,
                cursor.position().map_or(0.0, |p| p.x),
                Phase::Release,
            ),
            Event::Touch(touch::Event::FingerPressed { id, position })
                if bounds.contains(*position) =>
            {
                (Pointer::Finger(*id), position.x, Phase::Press)
            }
            Event::Touch(touch::Event::FingerMoved { id, position }) => {
                (Pointer::Finger(*id), position.x, Phase::Move)
            }
            Event::Touch(
                touch::Event::FingerLifted { id, position }
                | touch::Event::FingerLost { id, position },
            ) => (Pointer::Finger(*id), position.x, Phase::Release),
            Event::Mouse(mouse::Event::WheelScrolled { delta }) if cursor.is_over(bounds) => {
                self.wheel(state, *delta, shell);
                return true;
            }
            _ => return false,
        };

        match (phase, &mut state.gesture) {
            (Phase::Press, Gesture::Idle) => {
                state.gesture = Gesture::Pressed { by, origin: x };
                false
            }
            (
                Phase::Move,
                Gesture::Pressed {
                    by: pressing,
                    origin,
                },
            ) if *pressing == by => {
                if (x - *origin).abs() < DRAG_THRESHOLD {
                    return false;
                }
                let origin = *origin;
                cancel_press(shell);
                state.gesture = Gesture::Dragging {
                    by,
                    origin,
                    reported: 0,
                    samples: Vec::new(),
                };
                self.drag_to(state, x, shell);
                true
            }
            (Phase::Move, Gesture::Dragging { by: dragging, .. }) if *dragging == by => {
                self.drag_to(state, x, shell);
                true
            }
            (Phase::Release, Gesture::Pressed { by: pressing, .. }) if *pressing == by => {
                state.gesture = Gesture::Idle;
                false
            }
            (Phase::Release, Gesture::Dragging { by: dragging, .. }) if *dragging == by => {
                let Gesture::Dragging { samples, .. } = std::mem::take(&mut state.gesture) else {
                    unreachable!("matched as dragging")
                };
                let speed = flick_speed(&samples, Instant::now());
                if speed.abs() >= FLICK_SPEED {
                    // Moving left brings later pages in.
                    shell.publish((self.on_scroll)(-speed.signum() as isize * FLICK_PAGES));
                }
                true
            }
            _ => false,
        }
    }

    /// Moves a drag to `x`, reporting each whole `step` it has travelled since
    /// the last report.
    fn drag_to(&self, state: &mut State, x: f32, shell: &mut Shell<'_, Message>) {
        let Gesture::Dragging {
            origin,
            reported,
            samples,
            ..
        } = &mut state.gesture
        else {
            return;
        };

        let now = Instant::now();
        samples.retain(|(at, _)| now.saturating_duration_since(*at) <= VELOCITY_WINDOW);
        samples.push((now, x));

        // Dragged left (towards smaller x) is towards the end of the entry.
        let pages = ((*origin - x) / self.step).trunc() as isize;
        if pages != *reported {
            shell.publish((self.on_scroll)(pages - *reported));
            *reported = pages;
        }
    }

    /// Scrolls by a wheel `delta`, a page a line, either axis: a wheel turned
    /// down or a touchpad swiped left moves towards the end of the entry.
    fn wheel(&self, state: &mut State, delta: mouse::ScrollDelta, shell: &mut Shell<'_, Message>) {
        let lines = match delta {
            mouse::ScrollDelta::Lines { x, y } => x + y,
            mouse::ScrollDelta::Pixels { x, y } => (x + y) / PIXELS_PER_LINE,
        };
        // A wheel turned the other way drops what the last way built up.
        if lines.signum() != state.wheel.signum() {
            state.wheel = 0.0;
        }
        state.wheel += lines;
        let pages = state.wheel.trunc();
        if pages != 0.0 {
            state.wheel -= pages;
            shell.publish((self.on_scroll)(-pages as isize));
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Phase {
    Press,
    Move,
    Release,
}

/// The pointer's sideways speed (pixels per second) over the positions still
/// inside [`VELOCITY_WINDOW`] at `now`.
fn flick_speed(samples: &[(Instant, f32)], now: Instant) -> f32 {
    let recent: Vec<_> = samples
        .iter()
        .filter(|(at, _)| now.saturating_duration_since(*at) <= VELOCITY_WINDOW)
        .collect();
    let (Some((first_at, first_x)), Some((_, last_x))) = (recent.first(), recent.last()) else {
        return 0.0;
    };
    // At least a frame's worth, so a single quick sample isn't infinitely fast.
    let elapsed = now
        .saturating_duration_since(*first_at)
        .max(Duration::from_millis(16))
        .as_secs_f32();
    (last_x - first_x) / elapsed
}

impl<Message, Theme, Renderer> Widget<Message, Theme, Renderer>
    for Swipe<'_, Message, Theme, Renderer>
where
    Renderer: iced::advanced::Renderer,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let (state, children) = (tree.state.downcast_mut::<State>(), &mut tree.children);
        let Swipe {
            content,
            step,
            on_scroll,
        } = self;
        let pager = Pager {
            step: *step,
            on_scroll: &**on_scroll,
        };
        let mut cancel_press = |shell: &mut Shell<'_, Message>| {
            let lost = Event::Touch(touch::Event::FingerLost {
                id: touch::Finger(0),
                position: Point::ORIGIN,
            });
            content.as_widget_mut().update(
                &mut children[0],
                &lost,
                layout,
                mouse::Cursor::Unavailable,
                renderer,
                clipboard,
                shell,
                viewport,
            );
        };

        if pager.gesture(
            state,
            event,
            layout.bounds(),
            cursor,
            shell,
            &mut cancel_press,
        ) {
            shell.capture_event();
            return;
        }

        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        if matches!(
            tree.state.downcast_ref::<State>().gesture,
            Gesture::Dragging { .. }
        ) {
            return mouse::Interaction::Grabbing;
        }
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message, Theme, Renderer> From<Swipe<'a, Message, Theme, Renderer>>
    for Element<'a, Message, Theme, Renderer>
where
    Message: 'a,
    Theme: 'a,
    Renderer: iced::advanced::Renderer + 'a,
{
    fn from(widget: Swipe<'a, Message, Theme, Renderer>) -> Self {
        Element::new(widget)
    }
}
