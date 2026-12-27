//! Keeps a mouse drag alive when it leaves the display.
//!
//! When the mouse crosses to another display macOS says it left the window, and egui then drops
//! the widget being dragged: the selection stops following the mouse, and a release out there can
//! get lost. macOS does keep sending the drag to the window it started in, though. So while a
//! button is down [`DragGuard`] hides the "pointer gone" event from egui until the drag is over.

use eframe::egui::{Event, Modifiers, PointerButton, Pos2, Rect};

#[derive(Default)]
pub struct DragGuard {
    /// The button being held and where the pointer was last seen.
    held: Option<(PointerButton, Pos2)>,
    /// The pointer left the display during this drag.
    outside: bool,
    /// We already ended a drag with this button; its own release event may still come in.
    ended: Option<PointerButton>,
}

impl DragGuard {
    /// Dragging on another display. Its release may never be reported, so keep repainting (which
    /// calls [`Self::filter`]) while this is true.
    pub fn outside(&self) -> bool {
        self.held.is_some() && self.outside
    }

    /// Fix up one frame's events before egui sees them. `is_down` asks the system whether a
    /// button is still physically held.
    pub fn filter(&mut self, events: &mut Vec<Event>, screen: Rect, is_down: impl Fn(PointerButton) -> bool) {
        let mut out = Vec::with_capacity(events.len() + 2);
        for event in events.drain(..) {
            match event {
                Event::PointerButton { pos, button, pressed: true, .. } => {
                    self.ended = None;
                    if self.held.is_none_or(|(held, _)| held == button) {
                        self.held = Some((button, pos));
                        self.outside = false;
                    }
                    out.push(event);
                }
                Event::PointerButton { button, pressed: false, .. } => {
                    if self.ended.take_if(|b| *b == button).is_some() {
                        continue;
                    }
                    out.push(event);
                    if self.held.is_some_and(|(held, _)| held == button) {
                        self.held = None;
                        if self.outside {
                            out.push(Event::PointerGone); // held back until now
                        }
                    }
                }
                Event::PointerMoved(pos) => {
                    if let Some((_, last)) = &mut self.held {
                        *last = pos;
                        self.outside = !screen.contains(pos);
                    }
                    out.push(event);
                }
                Event::PointerGone if self.held.is_some() => self.outside = true,
                _ => out.push(event),
            }
        }
        if self.outside
            && let Some((button, pos)) = self.held
            && !is_down(button)
        {
            out.push(Event::PointerButton { pos, button, pressed: false, modifiers: Modifiers::default() });
            out.push(Event::PointerGone);
            self.held = None;
            self.ended = Some(button);
        }
        *events = out;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::pos2;

    const LEFT: PointerButton = PointerButton::Primary;

    fn button(pressed: bool, x: f32) -> Event {
        Event::PointerButton { pos: pos2(x, 50.0), button: LEFT, pressed, modifiers: Modifiers::default() }
    }
    fn moved(x: f32) -> Event {
        Event::PointerMoved(pos2(x, 50.0))
    }
    fn run(guard: &mut DragGuard, mut events: Vec<Event>, down: bool) -> Vec<Event> {
        guard.filter(&mut events, Rect::from_min_max(Pos2::ZERO, pos2(100.0, 100.0)), |_| down);
        events
    }

    #[test]
    fn leaving_mid_drag_is_hidden_until_the_release() {
        let mut g = DragGuard::default();
        assert_eq!(run(&mut g, vec![button(true, 10.0), moved(90.0), Event::PointerGone], true), [button(true, 10.0), moved(90.0)]);
        assert!(g.outside());
        assert_eq!(run(&mut g, vec![moved(150.0)], true), [moved(150.0)]);
        assert_eq!(run(&mut g, vec![button(false, 160.0)], false), [button(false, 160.0), Event::PointerGone]);
        assert!(!g.outside());
    }

    #[test]
    fn a_release_that_never_arrives_is_made_up_once() {
        let mut g = DragGuard::default();
        run(&mut g, vec![button(true, 10.0), moved(120.0), Event::PointerGone], true);
        assert_eq!(run(&mut g, vec![], false), [button(false, 120.0), Event::PointerGone]);
        assert!(run(&mut g, vec![button(false, 130.0)], false).is_empty(), "the late real one is dropped");
        assert_eq!(run(&mut g, vec![button(true, 10.0), button(false, 10.0)], false).len(), 2, "the next click works");
    }

    #[test]
    fn without_a_drag_nothing_changes() {
        let mut g = DragGuard::default();
        let events = vec![moved(10.0), Event::PointerGone];
        assert_eq!(run(&mut g, events.clone(), false), events);
        // Back on the display before the release: the pointer isn't gone.
        run(&mut g, vec![button(true, 10.0), Event::PointerGone, moved(20.0)], true);
        assert_eq!(run(&mut g, vec![button(false, 20.0)], false), [button(false, 20.0)]);
    }
}
