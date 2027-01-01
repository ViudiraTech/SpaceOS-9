//! Run against an isolated X server with SPUI as its window manager.
use std::{process::Command, thread, time::Duration};
use x11rb::{
    connection::Connection,
    properties::WmSizeHints,
    protocol::xproto::{
        Atom, AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode,
        Window, WindowClass,
    },
    wrapper::ConnectionExt as _,
};

#[track_caller]
fn eventually(mut predicate: impl FnMut() -> bool) {
    for _ in 0..100 {
        if predicate() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("window manager did not apply the requested change");
}

#[test]
#[ignore = "requires an isolated X server running SPUI and xdotool"]
fn ewmh_geometry_and_drag() {
    let (conn, screen_index) = x11rb::connect(None).unwrap();
    let screen = &conn.setup().roots[screen_index];
    let root = screen.root;
    let atom = |name: &str| -> Atom {
        conn.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let state = atom("_NET_WM_STATE");
    let horz = atom("_NET_WM_STATE_MAXIMIZED_HORZ");
    let vert = atom("_NET_WM_STATE_MAXIMIZED_VERT");
    let full = atom("_NET_WM_STATE_FULLSCREEN");
    let hidden = atom("_NET_WM_STATE_HIDDEN");
    let state_for = |window| -> Vec<Atom> {
        conn.get_property(false, window, state, AtomEnum::ATOM, 0, 32)
            .unwrap()
            .reply()
            .unwrap()
            .value32()
            .into_iter()
            .flatten()
            .collect()
    };
    let send = |window, kind, data: [u32; 5]| {
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            ClientMessageEvent::new(32, window, kind, data),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.flush().unwrap();
    };
    let geometry = |window| {
        let g = conn.get_geometry(window).unwrap().reply().unwrap();
        (g.x, g.y, g.width, g.height)
    };
    let create = |client_decorated: bool, initial: &[Atom]| -> Window {
        let id = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            id,
            root,
            160,
            170,
            400,
            300,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(screen.white_pixel),
        )
        .unwrap()
        .check()
        .unwrap();
        if client_decorated {
            conn.change_property32(
                PropMode::REPLACE,
                id,
                atom("_GTK_FRAME_EXTENTS"),
                AtomEnum::CARDINAL,
                &[1; 4],
            )
            .unwrap();
        }
        if !initial.is_empty() {
            conn.change_property32(PropMode::REPLACE, id, state, AtomEnum::ATOM, initial)
                .unwrap();
        }
        WmSizeHints {
            min_size: Some((100, 100)),
            max_size: Some((500, 400)),
            base_size: Some((0, 0)),
            size_increment: Some((20, 10)),
            ..Default::default()
        }
        .set_normal_hints(&conn, id)
        .unwrap();
        conn.map_window(id).unwrap();
        conn.flush().unwrap();
        eventually(|| {
            conn.get_window_attributes(id)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
                == x11rb::protocol::xproto::MapState::VIEWABLE
        });
        id
    };
    let frame = create(false, &[]);
    let normal = geometry(frame);
    send(frame, state, [1, horz, 0, 1, 0]);
    eventually(|| state_for(frame) == [horz]);
    let horizontal = geometry(frame);
    assert_eq!(horizontal.1, normal.1);
    assert_eq!(horizontal.3, normal.3);
    assert!(horizontal.2 > normal.2);
    send(frame, state, [1, vert, 0, 1, 0]);
    eventually(|| state_for(frame) == [horz, vert]);
    let maximized = geometry(frame);
    assert_eq!(maximized.2, screen.width_in_pixels);
    assert!(maximized.3 < screen.height_in_pixels);
    send(frame, state, [1, full, 0, 1, 0]);
    eventually(|| state_for(frame).contains(&full));
    assert_eq!(
        geometry(frame),
        (0, 0, screen.width_in_pixels, screen.height_in_pixels)
    );
    send(frame, state, [0, full, 0, 1, 0]);
    eventually(|| geometry(frame) == maximized);
    send(frame, state, [0, horz, vert, 1, 0]);
    eventually(|| geometry(frame) == normal && state_for(frame).is_empty());

    let csd = create(true, &[full]);
    eventually(|| geometry(csd) == (0, 0, screen.width_in_pixels, screen.height_in_pixels));
    send(csd, state, [0, full, 0, 1, 0]);
    eventually(|| geometry(csd).2 == 400);
    send(csd, atom("WM_CHANGE_STATE"), [3, 0, 0, 0, 0]);
    eventually(|| state_for(csd).contains(&hidden));
    send(frame, atom("_NET_ACTIVE_WINDOW"), [1, 0, 0, 0, 0]);

    let mouse = |args: &[&str]| {
        assert!(
            Command::new("xdotool")
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    let (x, y, w, h) = geometry(frame);
    mouse(&[
        "mousemove",
        &(x + 100).to_string(),
        &(y - 10).to_string(),
        "mousedown",
        "1",
    ]);
    thread::sleep(Duration::from_millis(100));
    mouse(&["mousemove_relative", "--", "50", "60", "mouseup", "1"]);
    eventually(|| geometry(frame) == (x + 50, y + 60, w, h));

    let (x, y, w, h) = geometry(frame);
    mouse(&[
        "mousemove",
        &(i32::from(x) + i32::from(w) + 1).to_string(),
        &(i32::from(y) + i32::from(h) / 2).to_string(),
        "mousedown",
        "1",
    ]);
    thread::sleep(Duration::from_millis(100));
    mouse(&["mousemove_relative", "--", "57", "0", "mouseup", "1"]);
    eventually(|| geometry(frame) == (x, y, 440, h));

    // A client-side titlebar can hand a held pointer button to the WM.
    let (x, y, w, h) = geometry(frame);
    let (rx, ry) = (x + 100, y + 100);
    mouse(&[
        "mousemove",
        &rx.to_string(),
        &ry.to_string(),
        "mousedown",
        "1",
    ]);
    send(
        frame,
        atom("_NET_WM_MOVERESIZE"),
        [rx as u32, ry as u32, 8, 0, 1],
    );
    thread::sleep(Duration::from_millis(100));
    mouse(&["mousemove_relative", "--", "25", "35", "mouseup", "1"]);
    eventually(|| geometry(frame) == (x + 25, y + 35, w, h));
    let before_maximize = geometry(frame);
    send(frame, state, [1, horz, vert, 1, 0]);
    eventually(|| state_for(frame) == [horz, vert]);
    let (_, y, _, _) = geometry(frame);
    mouse(&["mousemove", "350", &(y - 10).to_string(), "mousedown", "1"]);
    thread::sleep(Duration::from_millis(100));
    mouse(&["mousemove_relative", "--", "50", "90"]);
    eventually(|| geometry(frame).2 == before_maximize.2 && state_for(frame).is_empty());
    mouse(&["key", "Escape", "mouseup", "1"]);
    eventually(|| geometry(frame) == maximized && state_for(frame) == [horz, vert]);
    send(frame, state, [0, horz, vert, 1, 0]);
    eventually(|| geometry(frame) == before_maximize);
}
