use gpui::{
    point, px, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent,
    PlatformInput, ScrollDelta, ScrollWheelEvent,
};
use std::cell::Cell;
use tokio::sync::{mpsc::UnboundedSender, oneshot};

pub struct Event {
    pub input: PlatformInput,
    pub drag_reply: Option<oneshot::Sender<bool>>,
}

thread_local! {
    // Only the real GPUI title bar handler may turn a press into a move.
    static FORWARDING_POINTER: Cell<bool> = const { Cell::new(false) };
    static OVERLAY_PRESS: Cell<Option<bool>> = const { Cell::new(None) };
}

pub fn forwarding_pointer() -> bool {
    FORWARDING_POINTER.get()
}

pub fn request_drag() -> bool {
    if OVERLAY_PRESS.get().is_none() {
        return false;
    }
    OVERLAY_PRESS.set(Some(true));
    true
}

impl Event {
    pub fn dispatch(self, window: &mut gpui::Window, cx: &mut gpui::App) {
        // KWin only forwards this event while another full-screen window is
        // active. GPUI's cached activation can lag behind that transition.
        FORWARDING_POINTER.set(true);
        OVERLAY_PRESS.set(self.drag_reply.as_ref().map(|_| false));
        window.dispatch_overlay_event(self.input, cx);
        FORWARDING_POINTER.set(false);
        let requested = OVERLAY_PRESS.take().unwrap_or(false);
        if let Some(reply) = self.drag_reply {
            let _ = reply.send(requested);
        }
    }
}

pub struct Input {
    pub owner: String,
    pub runtime: tokio::runtime::Handle,
    pub events: UnboundedSender<Event>,
}

#[zbus::interface(name = "org.terrorlink.Overlay", spawn = false)]
impl Input {
    async fn pointer(
        &self,
        data: &str,
        serial: i32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> i32 {
        if header.sender().map(|sender| sender.as_str()) != Some(self.owner.as_str()) {
            return 0;
        }
        let Some(input) = parse(data) else {
            return 0;
        };
        if serial != 0
            && matches!(&input, PlatformInput::MouseDown(e) if e.button == MouseButton::Left)
        {
            let (tx, rx) = oneshot::channel();
            let _ = self.events.send(Event {
                input,
                drag_reply: Some(tx),
            });
            let reply = {
                let _guard = self.runtime.enter();
                tokio::time::timeout(std::time::Duration::from_millis(250), rx)
            };
            if matches!(reply.await, Ok(Ok(true))) {
                return serial;
            }
        } else {
            let _ = self.events.send(Event {
                input,
                drag_reply: None,
            });
        }
        0
    }
}

fn parse(data: &str) -> Option<PlatformInput> {
    let (kind, x, y, buttons, dx, dy): (&str, f32, f32, u32, f32, f32) =
        serde_json::from_str(data).ok()?;
    let position = point(px(x), px(y));
    let modifiers = Default::default();
    let pressed_button = match buttons {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Right),
        4 => Some(MouseButton::Middle),
        _ => None,
    };
    Some(match kind {
        "down" => PlatformInput::MouseDown(MouseDownEvent {
            position,
            modifiers,
            button: pressed_button?,
            click_count: 1,
            first_mouse: false,
        }),
        "up" => PlatformInput::MouseUp(MouseUpEvent {
            position,
            modifiers,
            button: pressed_button?,
            click_count: 1,
        }),
        "move" => PlatformInput::MouseMove(MouseMoveEvent {
            position,
            modifiers,
            pressed_button,
        }),
        "exit" => PlatformInput::MouseExited(MouseExitEvent {
            position,
            modifiers,
            pressed_button,
        }),
        "wheel" => PlatformInput::ScrollWheel(ScrollWheelEvent {
            position,
            modifiers,
            delta: ScrollDelta::Lines(point(dx / 120., dy / 120.)),
            touch_phase: Default::default(),
        }),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_pointer_events_preserve_local_coordinates() {
        let Some(PlatformInput::MouseDown(event)) = parse(r#"["down",24.5,28,1,0,0]"#) else {
            panic!()
        };
        assert_eq!(event.position, point(px(24.5), px(28.)));
        assert_eq!(event.button, MouseButton::Left);
        assert!(!event.first_mouse);
        assert!(matches!(
            parse(r#"["up",24,28,1,0,0]"#),
            Some(PlatformInput::MouseUp(_))
        ));
        assert!(matches!(
            parse(r#"["wheel",24,28,0,0,-120]"#),
            Some(PlatformInput::ScrollWheel(_))
        ));
        assert!(parse(r#"["down",24,28,0,0,0]"#).is_none());
    }
}
