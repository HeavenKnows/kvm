//! Dock may accept only the first Control+arrow during a Spaces animation.
//! Pace desktop switches without blocking the network or holding the keyboard.
use super::{input::Chord, EventType, Key, Wire};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

static DESKTOP_CHANGES: AtomicU64 = AtomicU64::new(0);

/// Register once on the UI thread. The workspace notification center retains
/// the block for the process lifetime. It never accesses connection state.
pub(crate) fn watch_desktop_changes() {
    use objc2_app_kit::{NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification};
    let changed = block2::RcBlock::new(|_: std::ptr::NonNull<objc2_foundation::NSNotification>| {
        DESKTOP_CHANGES.fetch_add(1, Ordering::Relaxed);
    });
    // No object filter or operation queue. The block is thread safe and
    // captures no references into the application.
    unsafe {
        let _ = NSWorkspace::sharedWorkspace()
            .notificationCenter()
            .addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceActiveSpaceDidChangeNotification),
                None,
                None,
                &changed,
            );
    }
}

#[derive(Default)]
pub(super) struct Switches {
    started: Option<(Instant, u64)>,
    pending: Option<Chord>,
}

impl Switches {
    // At the first or last desktop, Dock sends no change notification.
    // Never retry the original keystroke: only deliver a separate user request.
    const TIMEOUT: Duration = Duration::from_millis(1450);
    const MIN_INTERVAL: Duration = Duration::from_millis(400);

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn defer(&mut self, msg: &Wire) -> bool {
        self.observe(msg, Instant::now(), DESKTOP_CHANGES.load(Ordering::Relaxed))
    }

    fn observe(&mut self, msg: &Wire, now: Instant, generation: u64) -> bool {
        match msg {
            Wire::Shortcut(chord)
                if chord.is_mac_system_control_arrow()
                    && matches!(chord.key, Key::LeftArrow | Key::RightArrow) =>
            {
                if self.started.is_some() {
                    // Bound auto-repeat. Keep only the most recent direction.
                    self.pending = Some(*chord);
                    return true;
                }
                self.started = Some((now, generation));
            }
            Wire::Back | Wire::Enter { .. } => self.clear(),
            Wire::Input(EventType::KeyPress(Key::ControlLeft | Key::ControlRight)) => {}
            Wire::Input(EventType::KeyPress(_) | EventType::ButtonPress(_))
            | Wire::Shortcut(_)
            | Wire::ClipboardBegin { .. } => self.pending = None,
            _ => {}
        }
        false
    }

    pub(super) fn take_ready(&mut self) -> Option<Chord> {
        self.ready(Instant::now(), DESKTOP_CHANGES.load(Ordering::Relaxed))
    }

    fn ready(&mut self, now: Instant, generation: u64) -> Option<Chord> {
        let (start, before) = self.started?;
        let elapsed = now.saturating_duration_since(start);
        if elapsed < Self::MIN_INTERVAL || (generation == before && elapsed < Self::TIMEOUT) {
            return None;
        }
        let pending = self.pending.take();
        self.started = pending.map(|_| (now, generation));
        pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_ctrl_and_repeat_send_only_one_followup() {
        let mut state = Switches::default();
        let start = Instant::now();
        let right = Chord::parse("Ctrl+Right").unwrap();
        assert!(!state.observe(&Wire::Shortcut(right), start, 0));
        for _ in 0..12 {
            assert!(state.observe(&Wire::Shortcut(right), start, 0));
        }
        state.observe(
            &Wire::Input(EventType::KeyRelease(Key::ControlRight)),
            start,
            0,
        );
        assert_eq!(state.ready(start + Duration::from_millis(200), 1), None);
        assert_eq!(state.ready(start + Duration::from_millis(600), 0), None);
        assert_eq!(
            state.ready(start + Duration::from_millis(700), 1),
            Some(right)
        );
        assert_eq!(state.ready(start + Duration::from_secs(4), 2), None);
    }

    #[test]
    fn boundary_timeout_allows_reversing_direction_without_retry() {
        let mut state = Switches::default();
        let start = Instant::now();
        let left = Chord::parse("Ctrl+Left").unwrap();
        let right = Chord::parse("Ctrl+Right").unwrap();
        assert!(!state.observe(&Wire::Shortcut(left), start, 0));
        assert!(state.observe(&Wire::Shortcut(left), start, 0));
        assert!(state.observe(&Wire::Shortcut(right), start, 0));
        assert_eq!(state.ready(start + Switches::TIMEOUT, 0), Some(right));
        assert_eq!(state.ready(start + Switches::TIMEOUT * 2, 0), None);
    }

    #[test]
    fn return_typing_click_or_other_shortcut_cancel_delayed_switch() {
        let start = Instant::now();
        for cancel in [
            Wire::Back,
            Wire::Input(EventType::KeyPress(Key::KeyA)),
            Wire::Input(EventType::ButtonPress(rdev::Button::Left)),
            Wire::Shortcut(Chord::parse("Ctrl+Up").unwrap()),
        ] {
            let mut state = Switches::default();
            let right = Wire::Shortcut(Chord::parse("Ctrl+Right").unwrap());
            assert!(!state.observe(&right, start, 0));
            assert!(state.observe(&right, start, 0));
            assert!(!state.observe(&cancel, start, 0));
            assert_eq!(state.ready(start + Duration::from_secs(2), 1), None);
        }
    }
}
