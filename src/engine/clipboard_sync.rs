//! One worker per connection owns native clipboard access and paste replay.
//! The hook and network loop only update routing state or queue bounded work.
use super::*;

#[derive(Clone, Copy)]
enum Direction { Sending, Installing }
use Direction::{Sending, Installing};

const MAX_PENDING: usize = 4;

enum Job {
    Send(u64),
    Install(u64, Vec<u8>),
}

pub(super) struct ClipboardState {
    enabled: bool,
    owner: Owner,
    epoch: u64,
    session: u64,
    requests: VecDeque<Instant>,
    count: Option<u64>,
    jobs: Option<SyncSender<Job>>,
}

impl ClipboardState {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled, owner: Owner::Local, epoch: 0, session: 0,
            requests: VecDeque::new(), count: None, jobs: None,
        }
    }

    fn cancel(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.requests.clear();
    }

    pub(super) fn disconnect(&mut self) {
        self.cancel();
        self.jobs = None;
        self.session = self.session.wrapping_add(1);
        self.owner = Owner::Local;
        self.count = None;
    }

    fn copied(&mut self, owner: Owner) {
        if self.enabled {
            self.cancel();
            self.owner = owner;
        }
    }

    // First observation is a baseline, including after reconnect or enable.
    // Never echo an installation as a new copy on the other computer.
    fn observe(&mut self, count: Option<u64>, receiver: bool, active: bool) -> bool {
        let Some(count) = count else { return false };
        let previous = self.count.replace(count);
        if !self.enabled || previous.is_none() || previous == Some(count) {
            return false;
        }
        // Cancel pending installs, but keep a send queued by a shortcut
        // that arrived before the native change poll for this same copy.
        if active == receiver || self.owner != Owner::Local {
            self.copied(Owner::Local);
        }
        receiver
    }

    fn installed(&mut self, epoch: u64, count: Option<u64>) {
        // Record our own write as the new baseline. A newer copy shortcut
        // during OS I/O still wins, even when we wrote successfully.
        self.count = count;
        if self.epoch == epoch { self.owner = Owner::Local; }
    }

    fn expire_requests(&mut self) {
        self.requests.retain(|t| t.elapsed() < Duration::from_secs(15));
    }

    fn incoming(&mut self, receiver: bool) -> Option<u64> {
        if !self.enabled { return None; }
        // Only a receiver accepts pushes. A controller needs an outstanding
        // request, and each request can authorize only one transfer.
        if !receiver {
            self.expire_requests();
            self.requests.pop_front()?;
        }
        Some(self.epoch)
    }

    fn enqueue(&self, job: Job) -> bool {
        self.jobs.as_ref().is_some_and(|tx| tx.try_send(job).is_ok())
    }
}

impl Shared {
    pub fn set_clipboard_enabled(&self, enabled: bool) {
        let mut state = self.clipboard.lock().unwrap();
        if state.enabled != enabled {
            state.cancel();
            state.enabled = enabled;
            state.owner = Owner::Local;
            state.count = None;
        }
    }

    pub(super) fn set_active(&self, active: bool) -> bool {
        let mut state = self.clipboard.lock().unwrap();
        let previous = self.active.swap(active, Ordering::SeqCst);
        if previous != active { state.cancel(); }
        previous
    }

    pub(super) fn clipboard_copy(&self, remote: bool) {
        self.clipboard.lock().unwrap().copied(if remote { Owner::Remote } else { Owner::Local });
    }

    // Return true only when the native key must be swallowed.
    pub(super) fn clipboard_paste(&self, remote: bool) -> bool {
        let mut state = self.clipboard.lock().unwrap();
        match paste_action(remote, state.owner, state.enabled) {
            PasteAction::Native => return false,
            PasteAction::SendLocalClipboard => {
                if !state.enqueue(Job::Send(state.epoch)) {
                    drop(state);
                    self.info(UiStatus::ClipboardBusy);
                }
            }
            PasteAction::RequestRemoteClipboard => {
                state.expire_requests();
                if state.requests.len() >= MAX_PENDING {
                    drop(state);
                    self.info(UiStatus::ClipboardBusy);
                    return true;
                }
                state.requests.push_back(Instant::now());
                drop(state);
                self.send(Wire::ClipboardRequest);
            }
        }
        true
    }
}

pub(super) struct ClipboardLink {
    receiver: bool,
    incoming: clipboard::Incoming,
}

impl ClipboardLink {
    pub(super) fn start(shared: &Arc<Shared>, out: SyncSender<Wire>, keys: Option<Arc<Mutex<HashSet<Key>>>>) -> Self {
        let (jobs, rx) = mpsc::sync_channel(MAX_PENDING);
        let session = {
            let mut state = shared.clipboard.lock().unwrap();
            state.disconnect();
            state.jobs = Some(jobs);
            state.session
        };
        let receiver = keys.is_some();
        let worker = Worker {
            shared: shared.clone(), session, keys,
            // Never look up a replacement connection midway through a send.
            out,
        };
        std::thread::spawn(move || worker.run(rx));
        Self { receiver, incoming: clipboard::Incoming::default() }
    }

    pub(super) fn handle(&mut self, shared: &Shared, msg: Wire) {
        match msg {
            Wire::ClipboardChanged if !self.receiver => {
                let mut state = shared.clipboard.lock().unwrap();
                // A late native confirmation of a keyboard copy must not
                // cancel an already issued request for that same copy.
                if shared.ready.load(Ordering::SeqCst) && state.owner != Owner::Remote {
                    state.copied(Owner::Remote);
                }
            }
            Wire::ClipboardRequest if self.receiver => {
                let state = shared.clipboard.lock().unwrap();
                if clipboard_allowed(state.enabled, shared.ready.load(Ordering::SeqCst),
                    shared.active.load(Ordering::SeqCst), false)
                    && !state.enqueue(Job::Send(state.epoch)) {
                    drop(state);
                    shared.info(UiStatus::ClipboardBusy);
                }
            }
            Wire::ClipboardBegin { bytes } => {
                let epoch = {
                    let mut state = shared.clipboard.lock().unwrap();
                    if clipboard_allowed(state.enabled, shared.ready.load(Ordering::SeqCst),
                        shared.active.load(Ordering::SeqCst), self.receiver) {
                        state.incoming(self.receiver)
                    } else { None }
                };
                self.incoming.begin(epoch, bytes);
                if bytes == 0 && epoch.is_some() { shared.info(UiStatus::ClipboardRemoteEmpty); }
            }
            Wire::ClipboardChunk(bytes) => self.incoming.chunk(&bytes),
            Wire::ClipboardEnd => {
                if let Some((epoch, data)) = self.incoming.finish() {
                    let state = shared.clipboard.lock().unwrap();
                    if state.epoch == epoch && !state.enqueue(Job::Install(epoch, data)) {
                        drop(state);
                        shared.info(UiStatus::ClipboardBusy);
                    }
                }
            }
            _ => {}
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    session: u64,
    keys: Option<Arc<Mutex<HashSet<Key>>>>,
    out: SyncSender<Wire>,
}

impl Worker {
    fn run(self, rx: mpsc::Receiver<Job>) {
        loop {
            let enabled = {
                let state = self.shared.clipboard.lock().unwrap();
                if state.session != self.session { return; }
                state.enabled
            };
            if enabled { self.poll(); }
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(Job::Send(epoch)) => self.send(epoch),
                Ok(Job::Install(epoch, data)) => self.install(epoch, data),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn poll(&self) {
        let count = clipboard::on_platform_thread(clipboard::change_count);
        self.observe(count);
    }

    fn observe(&self, count: Option<u64>) {
        let mut state = self.shared.clipboard.lock().unwrap();
        let active = self.shared.active.load(Ordering::SeqCst);
        if state.session == self.session && self.shared.ready.load(Ordering::SeqCst)
            && state.observe(count, self.keys.is_some(), active) {
            drop(state);
            if self.out.try_send(Wire::ClipboardChanged).is_err() {
                self.shared.info(UiStatus::ClipboardBusy);
            }
        }
    }

    fn valid(&self, epoch: u64, direction: Direction) -> bool {
        let state = self.shared.clipboard.lock().unwrap();
        let receiver = self.keys.is_some();
        let active = self.shared.active.load(Ordering::SeqCst);
        let ready = self.shared.ready.load(Ordering::SeqCst);
        state.session == self.session && state.epoch == epoch &&
            clipboard_allowed(state.enabled, ready, active, match direction { Installing => receiver, Sending => !receiver })
    }

    fn packet(&self, epoch: u64, mut msg: Wire) -> bool {
        for _ in 0..100 {
            if !self.valid(epoch, Sending) { return false; }
            match self.out.try_send(msg) {
                Ok(()) => return true,
                Err(mpsc::TrySendError::Full(value)) => {
                    msg = value;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        self.shared.info(UiStatus::ClipboardBusy);
        false
    }

    fn send(&self, epoch: u64) {
        if !self.valid(epoch, Sending) { return; }
        let result = clipboard::on_platform_thread(|| {
            if !self.valid(epoch, Sending) { return None; }
            // A quick keyboard paste can arrive before the first change poll.
            // The peer already knows about the requested snapshot. Announcing
            // that same copy after End could cancel its pending replay.
            let count = clipboard::change_count();
            let snapshot = clipboard::read();
            if snapshot.is_ok() {
                let mut state = self.shared.clipboard.lock().unwrap();
                if state.session == self.session && state.epoch == epoch {
                    state.count = count;
                }
            }
            Some(snapshot)
        }).map(|result| result.and_then(clipboard::Native::encode));
        let bytes = match result {
            Some(Ok(data)) => data,
            Some(Err(_)) => {
                self.shared.info(UiStatus::ClipboardUnavailable);
                // A zero-length Begin cannot install anything on legacy peers.
                self.packet(epoch, Wire::ClipboardBegin { bytes: 0 });
                self.packet(epoch, Wire::ClipboardEnd);
                return;
            }
            None => return,
        };
        self.send_bytes(epoch, &bytes);
    }

    fn send_bytes(&self, epoch: u64, bytes: &[u8]) {
        if !self.packet(epoch, Wire::ClipboardBegin { bytes: bytes.len() as u32 }) { return; }
        for chunk in bytes.chunks(clipboard::CHUNK_SIZE) {
            if !self.packet(epoch, Wire::ClipboardChunk(chunk.to_vec())) { return; }
            // Leave bandwidth for real-time cursor input.
            std::thread::sleep(Duration::from_millis(4));
        }
        self.packet(epoch, Wire::ClipboardEnd);
    }

    fn install(&self, epoch: u64, data: Vec<u8>) {
        if !self.valid(epoch, Installing) { return; }
        let Ok(content) = clipboard::prepare(&data) else {
            self.shared.info(UiStatus::ClipboardInvalid);
            return;
        };
        drop(data);
        let result = clipboard::on_platform_thread(|| {
            // A menu/browser copy may have happened since the last poll.
            self.observe(clipboard::change_count());
            if !self.valid(epoch, Installing) { return None; }
            let result = content.install();
            let count = clipboard::change_count();
            let mut state = self.shared.clipboard.lock().unwrap();
            if result.is_ok() && state.session == self.session {
                state.installed(epoch, count);
            }
            Some(result.map(|_| count))
        });
        let installed = match result {
            Some(Ok(count)) => count,
            Some(Err(_)) => { self.shared.info(UiStatus::ClipboardInvalid); return; }
            None => return,
        };
        // Give Finder/Explorer time to observe the new clipboard formats.
        std::thread::sleep(Duration::from_millis(30));
        let current = clipboard::on_platform_thread(clipboard::change_count);
        self.observe(current);
        if installed != current || !self.valid(epoch, Installing) { return; }
        let result = if let Some(keys) = &self.keys {
            // Serialize with the receiver's key-up handling. In particular,
            // lift Windows/Command before sending Ctrl+V on Windows.
            let held = keys.lock().unwrap();
            if !self.valid(epoch, Installing) { return; }
            perform_shortcut(input::Chord::paste(Platform::local()), &held)
        } else {
            paste_hotkey()
        };
        if let Err(error) = result { self.shared.info(UiStatus::InputHookFailed(error)); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Use real hook routing, queues, frame assembly and worker guards without
    // reading or replacing the developer's system clipboard.
    struct Peer {
        shared: Arc<Shared>,
        worker: Worker,
        link: ClipboardLink,
        jobs: mpsc::Receiver<Job>,
        wire: mpsc::Receiver<Wire>,
    }

    impl Peer {
        fn new(receiver: bool) -> Self {
            let shared = Shared::new(&Settings::default());
            let (out, wire) = mpsc::sync_channel(32);
            let (tx, jobs) = mpsc::sync_channel(MAX_PENDING);
            shared.clipboard.lock().unwrap().jobs = Some(tx);
            *shared.out.lock().unwrap() = Some(out.clone());
            shared.ready.store(true, Ordering::SeqCst);
            let worker = Worker {
                shared: shared.clone(), session: 0, out,
                keys: receiver.then(|| Arc::new(Mutex::new(HashSet::new()))),
            };
            let link = ClipboardLink { receiver, incoming: Default::default() };
            Self { shared, worker, link, jobs, wire }
        }

        fn receive(&mut self, msg: Wire) {
            let bytes = rmp_serde::to_vec(&msg).unwrap();
            self.link.handle(&self.shared, rmp_serde::from_slice(&bytes).unwrap());
        }

        fn send_text(&self, target: &mut Self, text: &str) {
            let Job::Send(epoch) = self.jobs.try_recv().unwrap() else { panic!() };
            let bytes = clipboard::Native::Text(text.into()).encode().unwrap();
            self.worker.send_bytes(epoch, &bytes);
            for msg in self.wire.try_iter() { target.receive(msg); }
            let Job::Install(epoch, data) = target.jobs.try_recv().unwrap() else { panic!() };
            assert!(target.worker.valid(epoch, Installing));
            let clipboard::Native::Text(actual) = clipboard::prepare(&data).unwrap() else { panic!() };
            assert_eq!(actual, text);
            target.shared.clipboard.lock().unwrap().installed(epoch, Some(30));
            target.worker.observe(Some(30));
            assert!(target.wire.try_recv().is_err(), "echoed our own write");
        }
    }

    #[test]
    fn windows_win_v_to_mac_swallows_both_edges_and_keeps_typing() {
        use EventType::{KeyPress,KeyRelease};
        for vk in [0x5b,0x5c,0xa2,0xa3] {
            let controller=Peer::new(false);
            let mut receiver=Peer::new(true);
            let mut input=ControllerInput::default();
            let win=windows_input::key(vk,0,true);
            let v=windows_input::key(0x56,0,false);
            let a=windows_input::key(0x41,0,false);
            assert_eq!(v,Key::KeyV);
            assert_eq!(a,Key::KeyA);
            let route=|input:&mut ControllerInput,et| input.route(&controller.shared,Platform::Windows,et);
            // Windows owns local Win+V (clipboard history).
            for event in [KeyPress(win),KeyPress(v),KeyRelease(v),KeyRelease(win)] {
                assert!(!route(&mut input,event));
            }
            assert!(controller.jobs.try_recv().is_err());
            controller.shared.set_active(true);
            receiver.shared.set_active(true);
            assert!(route(&mut input,KeyPress(win)));
            assert!(matches!(controller.wire.try_recv(),Ok(Wire::Input(KeyPress(k))) if k==win));
            assert!(route(&mut input,KeyPress(v)));
            assert!(route(&mut input,KeyRelease(v)));
            assert!(controller.wire.try_recv().is_err());
            controller.send_text(&mut receiver,"Windows → Mac");
            assert!(route(&mut input,KeyRelease(win)));
            assert!(matches!(controller.wire.try_recv(),Ok(Wire::Input(KeyRelease(k))) if k==win));
            assert!(input.held.is_empty() && input.suppressed.is_empty());
            for event in [KeyPress(a),KeyRelease(a)] {
                assert!(route(&mut input,event));
                let packet=controller.wire.try_recv().unwrap();
                let encoded=rmp_serde::to_vec(&packet).unwrap();
                assert!(matches!(rmp_serde::from_slice::<Wire>(&encoded), Ok(Wire::Input(received)) if received==event));
            }
        }
    }

    #[test]
    fn locally_pressed_modifier_gets_local_release_after_crossing() {
        let controller=Peer::new(false);
        let mut input=ControllerInput::default();
        let ctrl=windows_input::key(0x11,0,true);
        assert_eq!(ctrl,Key::ControlRight);
        assert!(!input.route(&controller.shared,Platform::Windows,EventType::KeyPress(ctrl)));
        controller.shared.set_active(true);
        assert!(!input.route(&controller.shared,Platform::Windows,EventType::KeyRelease(ctrl)));
        assert!(input.held.is_empty());
        controller.shared.is_receiver.store(true,Ordering::SeqCst);
        assert!(!input.route(&controller.shared,Platform::Windows,EventType::KeyPress(Key::KeyA)));
    }

    #[test]
    fn browser_copy_on_either_peer_routes_multichunk_text_on_demand() {
        let mut controller = Peer::new(false);
        let mut receiver = Peer::new(true);
        controller.worker.observe(Some(10));
        receiver.worker.observe(Some(20));
        receiver.worker.observe(Some(20));
        assert!(receiver.wire.try_recv().is_err());

        receiver.worker.observe(Some(21));
        controller.receive(receiver.wire.try_recv().unwrap());
        assert!(receiver.jobs.try_recv().is_err());
        assert!(controller.shared.clipboard_paste(false));
        receiver.receive(controller.wire.try_recv().unwrap());
        receiver.send_text(&mut controller, &"网页复制".repeat(2000));

        assert!(!controller.shared.clipboard_paste(false));
        controller.receive(Wire::ClipboardChanged);
        controller.worker.observe(Some(31));
        assert!(!controller.shared.clipboard_paste(false));
        assert!(controller.wire.try_recv().is_err());
        controller.shared.set_active(true);
        receiver.shared.set_active(true);
        assert!(controller.shared.clipboard_paste(true));
        controller.send_text(&mut receiver, "从控制端菜单复制");
    }

    #[test]
    fn controller_accepts_one_response_per_paste_and_ignores_unsolicited_pushes() {
        let mut peer = Peer::new(false);
        peer.shared.clipboard_copy(true);
        for _ in 0..2 { assert!(peer.shared.clipboard_paste(false)); }
        peer.receive(Wire::ClipboardChanged);
        for _ in 0..3 {
            peer.receive(Wire::ClipboardBegin { bytes: 1 });
            peer.receive(Wire::ClipboardChunk(vec![7]));
            peer.receive(Wire::ClipboardEnd);
        }
        assert_eq!(peer.jobs.try_iter().count(), 2);
        assert!(peer.shared.clipboard_paste(false));
        peer.shared.clipboard_copy(false);
        peer.receive(Wire::ClipboardBegin { bytes: 1 });
        peer.receive(Wire::ClipboardChunk(vec![8]));
        peer.receive(Wire::ClipboardEnd);
        assert!(peer.jobs.try_recv().is_err());
    }

    #[test]
    fn paste_requests_are_bounded_and_expired_slots_can_be_reused() {
        let peer = Peer::new(false);
        peer.shared.clipboard_copy(true);
        for _ in 0..5 { assert!(peer.shared.clipboard_paste(false)); }
        assert_eq!(peer.wire.try_iter().count(), 4);
        {
            let mut state = peer.shared.clipboard.lock().unwrap();
            state.requests[0] = Instant::now() - Duration::from_secs(20);
        }
        assert!(peer.shared.clipboard_paste(false));
        assert!(matches!(peer.wire.try_recv(), Ok(Wire::ClipboardRequest)));
        assert_eq!(peer.shared.clipboard.lock().unwrap().requests.len(), 4);
    }

    #[test]
    fn receiver_ignores_requests_while_remote_control_is_active_or_disconnected() {
        let mut peer = Peer::new(true);
        peer.shared.set_active(true);
        peer.receive(Wire::ClipboardRequest);
        peer.shared.set_active(false);
        peer.shared.ready.store(false, Ordering::SeqCst);
        peer.receive(Wire::ClipboardRequest);
        assert!(peer.jobs.try_recv().is_err());
    }

    #[test]
    fn remote_change_is_metadata_only_and_requires_enabled_ready_receiver() {
        let peer = Peer::new(true);
        peer.worker.observe(None);
        peer.worker.observe(Some(4));
        peer.worker.observe(Some(5));
        assert!(matches!(peer.wire.try_recv(), Ok(Wire::ClipboardChanged)));
        peer.shared.ready.store(false, Ordering::SeqCst);
        peer.worker.observe(Some(6));
        peer.worker.observe(Some(7));
        assert!(peer.wire.try_recv().is_err());
        assert!(peer.jobs.try_recv().is_err());
    }

    #[test]
    fn screen_round_trip_toggle_and_new_copy_cancel_inflight_pastes() {
        let mut peer = Peer::new(true);
        peer.shared.set_active(true);
        peer.worker.observe(Some(3));
        for action in 0..3 {
            peer.receive(Wire::ClipboardBegin { bytes: 1 });
            peer.receive(Wire::ClipboardChunk(vec![1]));
            match action {
                0 => { peer.shared.set_active(false); peer.shared.set_active(true); }
                1 => { peer.shared.set_clipboard_enabled(false); peer.shared.set_clipboard_enabled(true); }
                _ => { peer.worker.observe(Some(4)); peer.worker.observe(Some(5)); }
            }
            peer.receive(Wire::ClipboardEnd);
            assert!(peer.jobs.try_recv().is_err());
        }
    }

    #[test]
    fn disabled_or_replaced_connection_cannot_read_send_or_announce() {
        let mut peer = Peer::new(true);
        peer.receive(Wire::ClipboardRequest);
        let Job::Send(epoch) = peer.jobs.try_recv().unwrap() else { panic!() };
        assert!(peer.worker.valid(epoch, Sending));
        peer.shared.set_clipboard_enabled(false);
        peer.receive(Wire::ClipboardRequest);
        peer.worker.observe(Some(1));
        peer.worker.observe(Some(2));
        assert!(peer.jobs.try_recv().is_err());
        peer.shared.set_clipboard_enabled(true);
        assert!(!peer.worker.packet(epoch, Wire::ClipboardEnd));
        peer.shared.shutdown_peer();
        peer.shared.ready.store(true, Ordering::SeqCst);
        let new_epoch = peer.shared.clipboard.lock().unwrap().epoch;
        assert!(!peer.worker.packet(new_epoch, Wire::ClipboardEnd));
        peer.worker.observe(Some(3));
        peer.worker.observe(Some(4));
        assert!(peer.wire.try_recv().is_err());
    }
}
