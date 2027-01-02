//! This window only owns the presses it forwarded. An up outside the
//! picture finishes a drag; an up after a reset must not affect a new drag.
use super::*;

pub(super) enum Event<'a> {
    KeyDown(&'a Keystroke, bool),
    KeyUp(&'a Keystroke),
    Modifiers(Modifiers),
    Shortcuts,
    Move(Point<Pixels>),
    Down(Point<Pixels>, MouseButton),
    Up(Point<Pixels>, MouseButton),
    Scroll(Point<Pixels>, ScrollDelta),
}

#[derive(Default)]
pub(super) struct LocalInput {
    pub keyboard: Keyboard,
    pub(super) exclusion: Option<VideoRect>,
    pressed: input::MouseButtons,
}

impl LocalInput {
    pub(super) fn dragging(&self) -> bool {
        !self.pressed.is_empty()
    }

    pub(super) fn position(
        &self,
        rect: VideoRect,
        stream: u8,
        point: Point<Pixels>,
    ) -> Option<InputEvent> {
        if stream >= MAX_STREAMS
            || !rect.contains(point)
            || self.exclusion.is_some_and(|r| r.contains(point))
        {
            return None;
        }
        Some(rect.position(stream, point.x.as_f32(), point.y.as_f32()))
    }

    pub(super) fn release(&mut self) -> Vec<InputEvent> {
        let held = self.keyboard.pressed() || !self.pressed.is_empty();
        self.exclusion = None;
        self.pressed = Default::default();
        let events = self.keyboard.release();
        if held { events } else { vec![] }
    }

    pub(super) fn events(
        &mut self,
        event: Event<'_>,
        allowed: bool,
        rect: Option<VideoRect>,
        stream: u8,
        options: input::KeyOptions,
        drag: impl FnOnce(Point<Pixels>) -> Option<InputEvent>,
    ) -> Vec<InputEvent> {
        if !allowed {
            // The session handles revocations. Do not send even a release
            // from this view once the permission or target has changed.
            *self = Self::default();
            return Vec::new();
        }
        let Some(rect) = rect else {
            return self.release();
        };
        match event {
            Event::Move(point) => self
                .position(rect, stream, point)
                .or_else(|| if self.dragging() { drag(point) } else { None })
                .into_iter()
                .collect(),
            Event::Scroll(point, delta) => match self.position(rect, stream, point) {
                Some(at) => vec![at, input::wheel(delta)],
                None => Vec::new(),
            },
            Event::Down(point, button) => {
                if let Some(at) = self.position(rect, stream, point) {
                    if button == MouseButton::Left && self.keyboard.resume_shortcuts() {
                        // Do not claim this down, so its up is ignored too.
                        return Vec::new();
                    }
                    if let Some(down) = self.pressed.edge(button, true) {
                        self.keyboard.interrupt_hold();
                        return vec![at, down];
                    }
                }
                Vec::new()
            }
            Event::Up(point, button) => match self.pressed.edge(button, false) {
                Some(up) => self
                    .position(rect, stream, point)
                    .or_else(|| drag(point))
                    .into_iter()
                    .chain([up])
                    .collect(),
                None => Vec::new(),
            },
            Event::KeyDown(key, held) => self.keyboard.key_event(key, true, held, options),
            Event::KeyUp(key) => self.keyboard.key_event(key, false, false, options),
            Event::Modifiers(mods) => self.keyboard.modifiers_changed(mods, options),
            Event::Shortcuts => self.keyboard.shortcuts(options),
        }
    }
}
