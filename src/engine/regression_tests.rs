use super::*;
use rdev::EventType::{KeyPress, KeyRelease};

fn controller(capacity: usize) -> (Arc<Shared>, mpsc::Receiver<Wire>) {
    let shared = Shared::new(&Settings::default());
    let (tx, rx) = mpsc::sync_channel(capacity);
    *shared.out.lock().unwrap() = Some(tx);
    shared.ready.store(true, Ordering::SeqCst);
    (shared, rx)
}

#[test]
fn changing_modifiers_during_repeat_never_strands_a_remote_key() {
    let ctrl = Key::ControlLeft;
    let c = Key::KeyC;
    for events in [
        [
            KeyPress(ctrl),
            KeyPress(c),
            KeyRelease(ctrl),
            KeyPress(c),
            KeyRelease(c),
        ],
        [
            KeyPress(c),
            KeyPress(ctrl),
            KeyPress(c),
            KeyRelease(c),
            KeyRelease(ctrl),
        ],
    ] {
        let (shared, wire) = controller(10);
        shared.set_active(true);
        let mut input = ControllerInput::default();
        for event in events {
            assert!(input.route(&shared, Platform::Windows, event));
        }
        let mut held = HashSet::new();
        for message in wire.try_iter() {
            match message {
                Wire::Input(KeyPress(k)) => {
                    held.insert(k);
                }
                Wire::Input(KeyRelease(k)) => assert!(held.remove(&k)),
                Wire::Shortcut(_) => {}
                _ => panic!("unexpected packet {message:?}"),
            }
        }
        assert!(held.is_empty(), "stuck keys: {held:?}");
    }
}

#[test]
fn holding_emergency_return_does_not_leak_repeats_to_local_apps() {
    let (shared, wire) = controller(2);
    let mut input = ControllerInput {
        skip_f12: true,
        ..Default::default()
    };
    for event in [KeyPress(Key::F12), KeyRelease(Key::F12)] {
        assert!(input.route(&shared, Platform::Windows, event));
    }
    assert!(!input.route(&shared, Platform::Windows, KeyPress(Key::F12)));
    assert!(wire.try_recv().is_err());
}

#[test]
fn controller_listener_is_inert_after_switching_to_receiver() {
    let (shared, wire) = controller(10);
    shared.is_receiver.store(true, Ordering::SeqCst);
    shared.set_active(true);
    shared.add_native_motion(40, 20);
    {
        shared.add_native_button(rdev::Button::Left, true);
        shared.add_native_wheel(120, 0);
    }
    shared.send(Wire::Pong(3));
    assert!(matches!(wire.try_recv(), Ok(Wire::Pong(3))));
    assert_eq!(shared.native_motion_packets.load(Ordering::Relaxed), 0);
}

#[test]
fn dropped_release_or_motion_ends_session_so_receiver_can_release_input() {
    for motion in [false, true] {
        let (shared, _wire) = controller(1);
        shared.set_active(true);
        shared.send(Wire::Input(KeyPress(Key::KeyA)));
        if motion {
            shared.add_native_motion(1, 1);
            shared.flush_motion();
        } else {
            shared.send(Wire::Input(KeyRelease(Key::KeyA)));
        }
        assert!(!shared.ready.load(Ordering::SeqCst));
        assert!(!shared.active.load(Ordering::SeqCst));
    }
}

#[test]
fn controller_falls_back_after_monitors_are_unplugged() {
    let (shared, wire) = controller(5);
    shared.set_layout_targets(1, 2);
    shared.layout.lock().unwrap().offset = 2000;
    let mut input = ControllerInput::default();
    for _ in 0..2 {
        let event = EventType::MouseMove {
            x: 1919.0,
            y: 1079.0,
        };
        assert!(!input.route(&shared, Platform::Windows, event));
    }
    assert!(matches!(
        wire.try_recv(),
        Ok(Wire::Enter {
            x: 3,
            y: 23,
            remote_display: 0,
            ..
        })
    ));
    assert!(
        wire.try_recv().is_err(),
        "duplicate Enter while waiting for acknowledgement"
    );
}

#[test]
fn coalesced_motion_precedes_key_down_and_does_not_repeat() {
    let (shared, wire) = controller(5);
    shared.set_active(true);
    shared.set_mouse_speed(0.5);
    shared.add_native_motion(3, -1);
    shared.add_native_motion(1, -1);
    shared.send(Wire::Input(KeyPress(Key::KeyA)));
    shared.flush_motion();
    assert!(matches!(
        wire.try_recv(),
        Ok(Wire::MoveBy { dx: 2, dy: -1 })
    ));
    assert!(matches!(
        wire.try_recv(),
        Ok(Wire::Input(KeyPress(Key::KeyA)))
    ));
    assert!(wire.try_recv().is_err());
}

#[test]
fn return_stays_on_the_entry_monitor_for_every_side() {
    use model::Side::*;
    let shared = Shared::new(&Settings::default());
    shared.local_desktop.lock().unwrap().displays = vec![
        Display {
            x: 500,
            y: 300,
            w: 800,
            h: 600,
        },
        Display {
            x: 0,
            y: 0,
            w: 500,
            h: 300,
        },
        Display {
            x: 1300,
            y: 900,
            w: 900,
            h: 700,
        },
    ];
    for (side, entry, expected) in [
        (Right, (1299, 400), (1225, 400)),
        (Left, (500, 400), (575, 400)),
        (Top, (550, 300), (550, 375)),
        (Bottom, (550, 899), (550, 825)),
    ] {
        shared.layout.lock().unwrap().side = side;
        *shared.entry_local.lock().unwrap() = entry;
        assert_eq!(shared.return_point(), expected);
    }
}

#[test]
fn negative_monitor_origin_maps_to_the_selected_remote_display() {
    let (shared, wire) = controller(4);
    *shared.local_desktop.lock().unwrap() = display::Desktop {
        origin_x: -1000,
        origin_y: -200,
        displays: vec![Display {
            x: 0,
            y: 0,
            w: 1000,
            h: 800,
        }],
    };
    shared.remote_displays.lock().unwrap().push(Display {
        x: 1920,
        y: 100,
        w: 800,
        h: 600,
    });
    shared.set_layout_targets(0, 1);
    let mut input = ControllerInput::default();
    input.route(
        &shared,
        Platform::Windows,
        EventType::MouseMove { x: -1.0, y: 0.0 },
    );
    assert!(matches!(
        wire.try_recv(),
        Ok(Wire::Enter {
            x: 1923,
            y: 300,
            remote_display: 1,
            ..
        })
    ));
}

#[test]
fn manual_tray_disconnect_only_keeps_receiver_running() {
    for receiver in [true, false] {
        let (shared, _wire) = controller(2);
        shared.is_receiver.store(receiver, Ordering::SeqCst);
        shared.disconnect_session();
        assert!(!shared.ready.load(Ordering::SeqCst));
        assert_eq!(shared.stop_requested.load(Ordering::SeqCst), !receiver);
    }
}

#[test]
fn reconnect_clears_hook_activity_and_session_counters() {
    let (shared, _wire) = controller(4);
    let mut input = ControllerInput::default();
    input.route(
        &shared,
        Platform::Mac,
        EventType::MouseMove { x: 20.0, y: 20.0 },
    );
    shared.set_active(true);
    input.route(&shared, Platform::Mac, KeyPress(Key::KeyA));
    shared.add_native_motion(2, 3);
    assert!(shared.hook_mouse_idle_ms().is_some());
    assert_eq!(shared.keyboard_sent.load(Ordering::Relaxed), 1);
    shared.close();
    assert_eq!(shared.hook_mouse_idle_ms(), None);
    shared.session_ready();
    assert_eq!(shared.keyboard_sent.load(Ordering::Relaxed), 0);
    assert_eq!(shared.pending_dx.load(Ordering::Relaxed), 0);
    assert_eq!(shared.native_motion_packets.load(Ordering::Relaxed), 0);
}

#[test]
fn same_os_keyboard_and_live_mapping_edits() {
    let (shared, wire) = controller(12);
    shared.set_active(true);
    let mut input = ControllerInput::default();
    for (target, mapped) in [
        (Platform::Windows, false),
        (Platform::Mac, true),
        (Platform::Mac, false),
    ] {
        *shared.target.lock().unwrap() = target;
        for event in [
            KeyPress(Key::ControlRight),
            KeyPress(Key::KeyS),
            KeyRelease(Key::KeyS),
            KeyRelease(Key::ControlRight),
        ] {
            assert!(input.route(&shared, Platform::Windows, event));
        }
        let packets: Vec<_> = wire.try_iter().collect();
        if mapped {
            assert!(
                matches!(packets.as_slice(), [Wire::Input(KeyPress(Key::ControlRight)), Wire::Shortcut(chord),
                Wire::Input(KeyRelease(Key::ControlRight))] if *chord == input::Chord::parse("Cmd+S").unwrap())
            );
            shared.set_shortcuts(&[]);
        } else {
            assert!(matches!(
                packets.as_slice(),
                [
                    Wire::Input(KeyPress(Key::ControlRight)),
                    Wire::Input(KeyPress(Key::KeyS)),
                    Wire::Input(KeyRelease(Key::KeyS)),
                    Wire::Input(KeyRelease(Key::ControlRight))
                ]
            ));
        }
    }
}

#[test]
fn reconnect_without_intervening_input_forgets_previous_modifiers() {
    let (shared, wire) = controller(8);
    let mut input = ControllerInput::default();
    shared.set_active(true);
    input.route(&shared, Platform::Windows, KeyPress(Key::ControlLeft));
    assert!(matches!(
        wire.try_recv(),
        Ok(Wire::Input(KeyPress(Key::ControlLeft)))
    ));
    shared.shutdown_peer();
    shared.session_ready();
    shared.set_active(true);
    input.route(&shared, Platform::Windows, KeyPress(Key::KeyC));
    assert!(matches!(
        wire.try_recv(),
        Ok(Wire::Input(KeyPress(Key::KeyC)))
    ));
}

#[test]
fn controller_sends_high_resolution_wheel_and_side_buttons_once() {
    let (shared, wire) = controller(4);
    shared.set_active(true);
    shared.set_scroll_speed(1.0);
    shared.add_native_wheel(15, -15);
    shared.add_native_wheel(15, -15);
    let back = rdev::Button::Unknown(3);
    shared.add_native_button(back, true);
    shared.add_native_button(back, false);
    assert!(matches!(
        wire.try_recv(),
        Ok(Wire::Scroll { dx: 1, dy: -1 })
    ));
    assert!(matches!(wire.try_recv(), Ok(Wire::Input(EventType::ButtonPress(b))) if b==back));
    assert!(matches!(wire.try_recv(), Ok(Wire::Input(EventType::ButtonRelease(b))) if b==back));
    assert!(wire.try_recv().is_err());
    assert_eq!(shared.side_button_packets.load(Ordering::Relaxed), 2);
}

#[test]
fn invalid_peer_display_is_rejected_before_starting_native_hooks() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let settings = Settings {
        address: listener.local_addr().unwrap().to_string(),
        secret: "ABCD1234".into(),
        ..Settings::default()
    };
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let (tx, _rx, _socket, _fault) = wire::connect(stream, "abcd1234", false).unwrap();
        tx.send(Wire::Hello {
            os: Platform::Mac,
            screen: Screen::new(800, 600),
            displays: vec![Display {
                x: 0,
                y: 0,
                w: 0,
                h: 600,
            }],
        })
        .unwrap();
    });
    let shared = Shared::new(&settings);
    let result = client_session(&shared, settings);
    shared.close();
    server.join().unwrap();
    assert!(matches!(result, Err(UiStatus::InvalidHandshake)));
    assert!(!shared.native_started.load(Ordering::SeqCst));
    assert!(!shared.capture_started.load(Ordering::SeqCst));
}
