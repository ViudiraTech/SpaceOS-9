/*
 *
 *       user/spimed/src/xim.rs
 *       X11R6 XIM Protocol Server (`@im=spime`) using `x11rb`.
 *
 *       Follows the X11R6 X Input Method Protocol & X Transport (`@transport=X/`)
 *       specification verbatim: exact opcodes and `XimType_*` identifiers,
 *       `UTF8_STRING` / `COMPOUND_TEXT` encoding negotiation, synchronous
 *       `XIM_FORWARD_EVENT`, `XIM_COMMIT`, `XIM_RESET_IC`, `XIM_SYNC`,
 *       `XIM_ERROR`, `spotLocation`, and OnTheSpot `XIM_PREEDIT_*` callbacks.
 *
 *       2026/12/31 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

use spui_ui::x11::X;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClientMessageData, ClientMessageEvent,
    ConnectionExt, CreateWindowAux, EventMask, PropMode, SelectionNotifyEvent,
    SelectionRequestEvent, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as WrapperExt;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME};

// Standard X11R6 XIM major opcodes (XimProto.h).
const XIM_CONNECT: u8 = 1;
const XIM_CONNECT_REPLY: u8 = 2;
const XIM_DISCONNECT: u8 = 3;
const XIM_DISCONNECT_REPLY: u8 = 4;
const XIM_ERROR: u8 = 20;
const XIM_OPEN: u8 = 30;
const XIM_OPEN_REPLY: u8 = 31;
const XIM_CLOSE: u8 = 32;
const XIM_CLOSE_REPLY: u8 = 33;
const XIM_SET_EVENT_MASK: u8 = 37;
const XIM_ENCODING_NEGOTIATION: u8 = 38;
const XIM_ENCODING_NEGOTIATION_REPLY: u8 = 39;
const XIM_QUERY_EXTENSION: u8 = 40;
const XIM_QUERY_EXTENSION_REPLY: u8 = 41;
const XIM_SET_IM_VALUES: u8 = 42;
const XIM_SET_IM_VALUES_REPLY: u8 = 43;
const XIM_GET_IM_VALUES: u8 = 44;
const XIM_GET_IM_VALUES_REPLY: u8 = 45;
const XIM_CREATE_IC: u8 = 50;
const XIM_CREATE_IC_REPLY: u8 = 51;
const XIM_DESTROY_IC: u8 = 52;
const XIM_DESTROY_IC_REPLY: u8 = 53;
const XIM_SET_IC_VALUES: u8 = 54;
const XIM_SET_IC_VALUES_REPLY: u8 = 55;
const XIM_GET_IC_VALUES: u8 = 56;
const XIM_GET_IC_VALUES_REPLY: u8 = 57;
const XIM_SET_IC_FOCUS: u8 = 58;
const XIM_UNSET_IC_FOCUS: u8 = 59;
const XIM_FORWARD_EVENT: u8 = 60;
const XIM_SYNC: u8 = 61;
const XIM_SYNC_REPLY: u8 = 62;
const XIM_COMMIT: u8 = 63;
const XIM_RESET_IC: u8 = 64;
const XIM_RESET_IC_REPLY: u8 = 65;
const XIM_PREEDIT_START: u8 = 73;
const XIM_PREEDIT_START_REPLY: u8 = 74;
const XIM_PREEDIT_DRAW: u8 = 75;
const XIM_PREEDIT_CARET_REPLY: u8 = 77;
const XIM_PREEDIT_DONE: u8 = 78;

// XIM_COMMIT / XIM_FORWARD_EVENT bitmask flags (X11R6 XIM spec).
const XIM_FLAG_SYNCHRONOUS: u16 = 0x0001;
const XIM_FLAG_LOOKUP_CHARS: u16 = 0x0002;

// XIM_PREEDIT_DRAW status flags.
const XIM_NO_STRING: u32 = 0x0000_0001;
const XIM_NO_FEEDBACK: u32 = 0x0000_0002;

// XIMFeedback bitmasks.
const XIM_UNDERLINE: u32 = 0x0000_0002;

// XIM_ERROR codes and validity flags.
const XIM_ERR_FLAG_IM: u16 = 0x0001;
const XIM_ERR_FLAG_IC: u16 = 0x0002;
const XIM_ERR_BAD_PROTOCOL: u16 = 13;
const XIM_ERR_BAD_SOMETHING: u16 = 999;

// XIM input style bitmasks.
const XIM_PREEDIT_CALLBACKS: u32 = 0x0002;
const XIM_PREEDIT_POSITION: u32 = 0x0004;
const XIM_PREEDIT_NOTHING: u32 = 0x0008;
const XIM_STATUS_NOTHING: u32 = 0x0400;
const XIM_STATUS_NONE: u32 = 0x0800;

// X11R6 XIM attribute type IDs (XimProto.h).
const XIM_TYPE_SEPARATOR: u16 = 0;
const XIM_TYPE_CARD32: u16 = 3;
const XIM_TYPE_WINDOW: u16 = 5;
const XIM_TYPE_XIMSTYLES: u16 = 10;
const XIM_TYPE_XRECTANGLE: u16 = 11;
const XIM_TYPE_XPOINT: u16 = 12;
const XIM_TYPE_XFONTSET: u16 = 13;
const XIM_TYPE_NESTEDLIST: u16 = 0x7fff;

// IM attribute IDs advertised in XIM_OPEN_REPLY.
const IM_ATTR_QUERY_INPUT_STYLE: u16 = 0;

// IC attribute IDs advertised in XIM_OPEN_REPLY.
const ATTR_INPUT_STYLE: u16 = 0;
const ATTR_CLIENT_WINDOW: u16 = 1;
const ATTR_FOCUS_WINDOW: u16 = 2;
const ATTR_FILTER_EVENTS: u16 = 3;
const ATTR_PREEDIT_ATTRS: u16 = 4;
const ATTR_SPOT_LOCATION: u16 = 5;
const ATTR_AREA: u16 = 6;
const ATTR_FONT_SET: u16 = 7;
const ATTR_SEPARATOR: u16 = 8;
const ATTR_PREEDIT_STATE: u16 = 9;
const ATTR_RESET_STATE: u16 = 10;
const ATTR_STATUS_ATTRS: u16 = 11;

// KeyPressMask | KeyReleaseMask.
const XIM_KEY_EVENT_MASK: u32 = 0x0000_0003;

// XIMPreeditEnable / XIMPreeditDisable (for XNPreeditState).
const XIM_PREEDIT_ENABLE: u32 = 0x0001;
// XIMInitialState / XIMPreserveState (for XNResetState).
const XIM_INITIAL_STATE: u32 = 0x0001;

// Advertised locales covering standard UTF-8 and C variants so libX11 accepts
// connections from zh_CN.UTF-8, zh_CN.utf8, en_US.UTF-8, C.UTF-8, and C.
const SUPPORTED_LOCALES: &[u8] = b"@locale=zh_CN.UTF-8,zh_CN.utf8,zh_CN,zh_SG.UTF-8,zh_SG.utf8,\
zh_TW.UTF-8,zh_TW.utf8,zh_HK.UTF-8,zh_HK.utf8,en_US.UTF-8,en_US.utf8,en_GB.UTF-8,en_GB.utf8,\
ja_JP.UTF-8,ja_JP.utf8,ko_KR.UTF-8,ko_KR.utf8,C.UTF-8,C.utf8,C";

const SUPPORTED_STYLES: [u32; 6] = [
    XIM_PREEDIT_CALLBACKS | XIM_STATUS_NOTHING,
    XIM_PREEDIT_POSITION | XIM_STATUS_NOTHING,
    XIM_PREEDIT_NOTHING | XIM_STATUS_NOTHING,
    XIM_PREEDIT_CALLBACKS | XIM_STATUS_NONE,
    XIM_PREEDIT_POSITION | XIM_STATUS_NONE,
    XIM_PREEDIT_NOTHING | XIM_STATUS_NONE,
];

#[derive(Clone, Debug)]
pub struct XimIc {
    pub input_style: u32,
    pub client_window: Window,
    pub focus_window: Window,
    pub spot_x: i16,
    pub spot_y: i16,
    pub has_spot: bool,
    pub preedit_active: bool,
    pub preedit_chars: usize,
    pub preedit_denied: bool,
    pub reset_state: u32,
}

impl XimIc {
    fn new() -> Self {
        Self {
            input_style: XIM_PREEDIT_NOTHING | XIM_STATUS_NOTHING,
            client_window: 0,
            focus_window: 0,
            spot_x: 0,
            spot_y: 0,
            has_spot: false,
            preedit_active: false,
            preedit_chars: 0,
            preedit_denied: false,
            reset_state: XIM_INITIAL_STATE,
        }
    }

    pub fn uses_preedit_callbacks(&self) -> bool {
        (self.input_style & XIM_PREEDIT_CALLBACKS) != 0 && !self.preedit_denied
    }
}

#[derive(Clone, Debug)]
pub struct XimConn {
    pub client_comm: Window,
    pub little_endian: bool,
    pub im_id: u16,
    pub use_compound_text: bool,
    pub ics: HashMap<u16, XimIc>,
    next_ic: u16,
}

impl XimConn {
    fn new(client_comm: Window, im_id: u16) -> Self {
        Self {
            client_comm,
            little_endian: true,
            im_id,
            use_compound_text: true,
            ics: HashMap::new(),
            next_ic: 1,
        }
    }
}

/// Event emitted to `spimed` from XIM transport.
pub enum XimAction {
    FocusIn {
        conn_idx: Window,
        im_id: u16,
        ic_id: u16,
        spot: (i32, i32, i32),
    },
    FocusOut {
        conn_idx: Window,
        ic_id: u16,
    },
    SpotUpdated {
        conn_idx: Window,
        ic_id: u16,
        spot: (i32, i32, i32),
    },
    ForwardKey {
        conn_idx: Window,
        im_id: u16,
        ic_id: u16,
        sync_flag: u16,
        serial: u16,
        wire_event: [u8; 32],
        is_press: bool,
        keycode: u8,
        state: u16,
    },
    ResetIc {
        conn_idx: Window,
        im_id: u16,
        ic_id: u16,
    },
    IcDestroyed {
        conn_idx: Window,
        ic_id: u16,
    },
    ConnClosed {
        conn_idx: Window,
    },
}

#[derive(Default)]
struct EventFlow {
    awaiting_sync: bool,
    starting: Option<String>,
    queued: VecDeque<Vec<u8>>,
}

pub struct XimServer {
    flows: HashMap<(Window, u16), EventFlow>,
    pub owner: Window,
    atom_server: Atom,
    atom_targets: Atom,
    atom_locales: Atom,
    atom_transport: Atom,
    atom_xim_xconnect: Atom,
    atom_xim_protocol: Atom,
    atom_xim_moredata: Atom,
    data_atoms: [Atom; 64],
    next_data_atom: Cell<usize>,
    next_im_id: u16,
    pub conns: HashMap<Window, XimConn>,
    more_buf: HashMap<Window, Vec<u8>>,
    pending_props: HashMap<(Window, Atom), Vec<u8>>,
}

impl XimServer {
    pub fn start(x11: &X) -> Result<Self, Box<dyn std::error::Error>> {
        let intern = |name: &str| -> Result<Atom, Box<dyn std::error::Error>> {
            Ok(x11.conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let atom_server = intern("@server=spime")?;
        let atom_xim_servers = intern("XIM_SERVERS")?;
        let atom_targets = intern("TARGETS")?;
        let atom_locales = intern("LOCALES")?;
        let atom_transport = intern("TRANSPORT")?;
        let atom_xim_xconnect = intern("_XIM_XCONNECT")?;
        let atom_xim_protocol = intern("_XIM_PROTOCOL")?;
        let atom_xim_moredata = intern("_XIM_MOREDATA")?;
        let mut data_atoms = [0; 64];
        for (index, atom) in data_atoms.iter_mut().enumerate() {
            *atom = intern(&format!("_SPIME_XIM_DATA_{index}"))?;
        }

        let owner = x11.generate_id()?;
        x11.conn
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                owner,
                x11.root,
                -10,
                -10,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1).event_mask(
                    EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY,
                ),
            )?
            .check()?;

        x11.conn
            .set_selection_owner(owner, atom_server, CURRENT_TIME)?
            .check()?;

        // Register `@server=spime` inside `_XIM_SERVERS` on the root window.
        let mut servers: Vec<Atom> = x11
            .conn
            .get_property(false, x11.root, atom_xim_servers, AtomEnum::ATOM, 0, 64)?
            .reply()
            .ok()
            .and_then(|r| {
                if r.format == 32 {
                    Some(
                        r.value32()
                            .map(|iter| iter.collect())
                            .unwrap_or_default(),
                    )
                } else {
                    None
                }
            })
            .unwrap_or_default();
        servers.retain(|&a| a != atom_server);
        servers.insert(0, atom_server);
        x11.conn
            .change_property32(
                PropMode::REPLACE,
                x11.root,
                atom_xim_servers,
                AtomEnum::ATOM,
                &servers,
            )?
            .check()?;
        x11.flush()?;

        Ok(Self {
            owner,
            atom_server,
            atom_targets,
            atom_locales,
            atom_transport,
            atom_xim_xconnect,
            atom_xim_protocol,
            atom_xim_moredata,
            data_atoms,
            next_data_atom: Cell::new(0),
            next_im_id: 1,
            conns: HashMap::new(),
            more_buf: HashMap::new(),
            pending_props: HashMap::new(),
            flows: HashMap::new(),
        })
    }

    pub fn handle_event(&mut self, x11: &X, ev: &Event) -> Option<XimAction> {
        match ev {
            Event::SelectionRequest(req) => {
                self.handle_selection_request(x11, req);
                None
            }
            Event::DestroyNotify(dn) => {
                if self.conns.remove(&dn.window).is_some() {
                    self.drop_conn_buffers(dn.window);
                    return Some(XimAction::ConnClosed {
                        conn_idx: dn.window,
                    });
                }
                let dead = self
                    .conns
                    .iter()
                    .find(|(_, c)| c.client_comm == dn.window)
                    .map(|(&k, _)| k);
                if let Some(server_comm) = dead {
                    self.conns.remove(&server_comm);
                    self.drop_conn_buffers(server_comm);
                    return Some(XimAction::ConnClosed {
                        conn_idx: server_comm,
                    });
                }
                None
            }
            Event::ClientMessage(cm) => {
                if cm.window == self.owner && cm.type_ == self.atom_xim_xconnect && cm.format == 32 {
                    let client_comm = cm.data.as_data32()[0];
                    self.accept_xconnect(x11, client_comm);
                    return None;
                }
                if self.conns.contains_key(&cm.window) {
                    if cm.type_ == self.atom_xim_moredata && cm.format == 32 {
                        let d32 = cm.data.as_data32();
                        let len = d32[0] as usize;
                        let prop = d32[1];
                        if let Some(chunk) = self.read_prop_bytes(x11, cm.window, prop, len) {
                            self.more_buf
                                .entry(cm.window)
                                .or_default()
                                .extend_from_slice(&chunk);
                        }
                        return None;
                    }
                    if cm.type_ == self.atom_xim_protocol {
                        let pkt = if cm.format == 8 {
                            cm.data.as_data8().to_vec()
                        } else if cm.format == 32 {
                            let d32 = cm.data.as_data32();
                            let len = d32[0] as usize;
                            let prop = d32[1];
                            let tail = self.read_prop_bytes(x11, cm.window, prop, len)?;
                            if let Some(mut acc) = self.more_buf.remove(&cm.window) {
                                acc.extend_from_slice(&tail);
                                acc
                            } else {
                                tail
                            }
                        } else {
                            return None;
                        };
                        return self.dispatch_packet(x11, cm.window, &pkt);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn drop_conn_buffers(&mut self, server_comm: Window) {
        self.flows.retain(|&(w, _), _| w != server_comm);
        self.more_buf.remove(&server_comm);
        self.pending_props.retain(|&(w, _), _| w != server_comm);
    }

    fn read_prop_bytes(
        &mut self,
        x11: &X,
        window: Window,
        prop: Atom,
        expected_len: usize,
    ) -> Option<Vec<u8>> {
        if prop == 0 || expected_len == 0 {
            return None;
        }
        let key = (window, prop);
        let buf = self.pending_props.entry(key).or_default();
        if buf.len() < expected_len {
            let reply = x11
                .conn
                .get_property(true, window, prop, AtomEnum::ANY, 0, u32::MAX / 4)
                .ok()?
                .reply()
                .ok()?;
            buf.extend_from_slice(&reply.value);
        }
        if buf.is_empty() {
            self.pending_props.remove(&key);
            return None;
        }
        let take = expected_len.min(buf.len());
        let out: Vec<u8> = buf.drain(..take).collect();
        if buf.is_empty() {
            self.pending_props.remove(&key);
        }
        Some(out)
    }

    fn handle_selection_request(&self, x11: &X, req: &SelectionRequestEvent) {
        if req.selection != self.atom_server {
            return;
        }
        let prop = if req.property == 0 {
            req.target
        } else {
            req.property
        };
        let ok = if req.target == self.atom_targets {
            let targets = [self.atom_targets, self.atom_locales, self.atom_transport];
            x11.conn
                .change_property32(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    AtomEnum::ATOM,
                    &targets,
                )
                .is_ok()
        } else if req.target == self.atom_locales {
            x11.conn
                .change_property8(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    self.atom_locales,
                    SUPPORTED_LOCALES,
                )
                .is_ok()
        } else if req.target == self.atom_transport {
            x11.conn
                .change_property8(
                    PropMode::REPLACE,
                    req.requestor,
                    prop,
                    self.atom_transport,
                    b"@transport=X/",
                )
                .is_ok()
        } else {
            false
        };
        let reply = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property: if ok { prop } else { 0 },
        };
        let _ = x11
            .conn
            .send_event(false, req.requestor, EventMask::NO_EVENT, reply);
        let _ = x11.flush();
    }

    fn accept_xconnect(&mut self, x11: &X, client_comm: Window) {
        if client_comm == 0 {
            return;
        }
        let Ok(server_comm) = x11.generate_id() else {
            return;
        };
        if x11
            .conn
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                server_comm,
                x11.root,
                -10,
                -10,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1).event_mask(
                    EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY,
                ),
            )
            .is_err()
        {
            return;
        }
        let _ = x11.conn.change_window_attributes(
            client_comm,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        );
        let im_id = self.next_im_id.max(1);
        self.next_im_id = im_id.wrapping_add(1).max(1);
        self.conns
            .insert(server_comm, XimConn::new(client_comm, im_id));
        // X11R6 XIM Transport X spec: [server_comm, major=0, minor=2, boundary=20, 0]
        let cm = ClientMessageEvent {
            response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: client_comm,
            type_: self.atom_xim_xconnect,
            data: ClientMessageData::from([server_comm, 0, 2, 20, 0]),
        };
        let _ = x11
            .conn
            .send_event(false, client_comm, EventMask::NO_EVENT, cm);
        let _ = x11.flush();
    }

    fn send_packet(&self, x11: &X, server_comm: Window, major: u8, minor: u8, body: &[u8]) {
        let Some(conn) = self.conns.get(&server_comm) else {
            return;
        };
        let pkt = encode_xim_packet(major, minor, body, conn.little_endian);
        if pkt.len() <= 20 {
            let mut raw = [0u8; 20];
            raw[..pkt.len()].copy_from_slice(&pkt);
            let cm = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 8,
                sequence: 0,
                window: conn.client_comm,
                type_: self.atom_xim_protocol,
                data: ClientMessageData::from(raw),
            };
            let _ = x11
                .conn
                .send_event(false, conn.client_comm, EventMask::NO_EVENT, cm);
        } else {
            // Rotate properties like xcb-imdkit: Xlib may read, delete and
            // rewrite a property's tail while we send more protocol packets.
            let index = self.next_data_atom.get();
            let property = self.data_atoms[index];
            self.next_data_atom.set((index + 1) % self.data_atoms.len());
            let _ = x11.conn.change_property8(
                PropMode::APPEND,
                conn.client_comm,
                property,
                AtomEnum::STRING,
                &pkt,
            );
            let cm = ClientMessageEvent {
                response_type: x11rb::protocol::xproto::CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: conn.client_comm,
                type_: self.atom_xim_protocol,
                data: ClientMessageData::from([
                    pkt.len() as u32,
                    property,
                    0,
                    0,
                    0,
                ]),
            };
            let _ = x11
                .conn
                .send_event(false, conn.client_comm, EventMask::NO_EVENT, cm);
        }
        let _ = x11.flush();
    }

    fn send_error(&self, x11: &X, server_comm: Window, im_id: u16, ic_id: u16, code: u16, msg: &str) {
        let Some(conn) = self.conns.get(&server_comm) else {
            return;
        };
        let le = conn.little_endian;
        let mut flag = 0u16;
        if im_id != 0 {
            flag |= XIM_ERR_FLAG_IM;
        }
        if ic_id != 0 {
            flag |= XIM_ERR_FLAG_IC;
        }
        let bytes = msg.as_bytes();
        let mut body = Vec::with_capacity(12 + bytes.len() + 4);
        push_u16(&mut body, im_id, le);
        push_u16(&mut body, ic_id, le);
        push_u16(&mut body, flag, le);
        push_u16(&mut body, code, le);
        push_u16(&mut body, bytes.len() as u16, le);
        push_u16(&mut body, 0, le);
        body.extend_from_slice(bytes);
        while body.len() % 4 != 0 {
            body.push(0);
        }
        self.send_packet(x11, server_comm, XIM_ERROR, 0, &body);
    }

    fn dispatch_packet(&mut self, x11: &X, server_comm: Window, pkt: &[u8]) -> Option<XimAction> {
        if pkt.len() < 4 {
            return None;
        }
        let major = pkt[0];
        let mut conn = self.conns.get(&server_comm)?.clone();
        let le = if major == XIM_CONNECT && pkt.len() > 4 {
            pkt[4] != b'B'
        } else {
            conn.little_endian
        };
        let word_len = get_u16(pkt, 2, le).unwrap_or(0) as usize;
        let body_end = (4 + word_len * 4).min(pkt.len());
        let body = &pkt[4..body_end];

        let mut action = None;
        match major {
            XIM_CONNECT => {
                conn.little_endian = le;
                self.conns.insert(server_comm, conn);
                let mut rep = Vec::with_capacity(4);
                push_u16(&mut rep, 1, le);
                push_u16(&mut rep, 0, le);
                self.send_packet(x11, server_comm, XIM_CONNECT_REPLY, 0, &rep);
            }
            XIM_DISCONNECT => {
                self.send_packet(x11, server_comm, XIM_DISCONNECT_REPLY, 0, &[]);
                let _ = x11.conn.destroy_window(server_comm);
                self.conns.remove(&server_comm);
                self.drop_conn_buffers(server_comm);
                let _ = x11.flush();
                action = Some(XimAction::ConnClosed {
                    conn_idx: server_comm,
                });
            }
            XIM_OPEN => {
                let rep = build_open_reply(conn.im_id, le);
                self.send_packet(x11, server_comm, XIM_OPEN_REPLY, 0, &rep);
            }
            XIM_CLOSE => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let mut rep = Vec::with_capacity(4);
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, 0, le);
                self.send_packet(x11, server_comm, XIM_CLOSE_REPLY, 0, &rep);
                self.drop_conn_buffers(server_comm);
                conn.ics.clear();
                self.conns.insert(server_comm, conn);
                action = Some(XimAction::ConnClosed {
                    conn_idx: server_comm,
                });
            }
            XIM_QUERY_EXTENSION => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let mut rep = Vec::with_capacity(4);
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, 0, le);
                self.send_packet(x11, server_comm, XIM_QUERY_EXTENSION_REPLY, 0, &rep);
            }
            XIM_ENCODING_NEGOTIATION => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let list_len = get_u16(body, 2, le).unwrap_or(0) as usize;
                let enc_slice = body.get(4..4 + list_len).unwrap_or(&[]);
                let (chosen_idx, use_ct) = negotiate_encoding(enc_slice);
                conn.use_compound_text = use_ct;
                self.conns.insert(server_comm, conn);
                let mut rep = Vec::with_capacity(8);
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, 0, le); // category = name
                push_u16(&mut rep, chosen_idx as u16, le);
                push_u16(&mut rep, 0, le);
                self.send_packet(x11, server_comm, XIM_ENCODING_NEGOTIATION_REPLY, 0, &rep);
            }
            XIM_SET_IM_VALUES => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let mut rep = Vec::with_capacity(4);
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, 0, le);
                self.send_packet(x11, server_comm, XIM_SET_IM_VALUES_REPLY, 0, &rep);
            }
            XIM_GET_IM_VALUES => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let rep = build_get_im_values_reply(im_id, le);
                self.send_packet(x11, server_comm, XIM_GET_IM_VALUES_REPLY, 0, &rep);
            }
            XIM_CREATE_IC => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let attrs_len = get_u16(body, 2, le).unwrap_or(0) as usize;
                let ic_id = conn.next_ic.max(1);
                conn.next_ic = ic_id.wrapping_add(1).max(1);
                let mut ic = XimIc::new();
                if let Some(slice) = body.get(4..4 + attrs_len) {
                    apply_ic_attrs(slice, le, &mut ic);
                }
                conn.ics.insert(ic_id, ic);
                self.conns.insert(server_comm, conn);

                let mut rep = Vec::with_capacity(4);
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, ic_id, le);
                self.send_packet(x11, server_comm, XIM_CREATE_IC_REPLY, 0, &rep);

                // Asynchronous BackEnd flow (xcb-imdkit): callbacks can issue
                // nested SET_IC_VALUES without re-entering Xlib's sync wait.
                let mut mask_msg = Vec::with_capacity(12);
                push_u16(&mut mask_msg, im_id, le);
                push_u16(&mut mask_msg, ic_id, le);
                push_u32(&mut mask_msg, XIM_KEY_EVENT_MASK, le);
                push_u32(&mut mask_msg, !XIM_KEY_EVENT_MASK, le);
                self.send_packet(x11, server_comm, XIM_SET_EVENT_MASK, 0, &mask_msg);
            }
            XIM_DESTROY_IC => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                self.flows.remove(&(server_comm, ic_id));
                conn.ics.remove(&ic_id);
                self.conns.insert(server_comm, conn);
                let mut rep = Vec::with_capacity(4);
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, ic_id, le);
                self.send_packet(x11, server_comm, XIM_DESTROY_IC_REPLY, 0, &rep);
                action = Some(XimAction::IcDestroyed {
                    conn_idx: server_comm,
                    ic_id,
                });
            }
            XIM_SET_IC_VALUES => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                let attrs_len = get_u16(body, 4, le).unwrap_or(0) as usize;
                let Some(ic) = conn.ics.get_mut(&ic_id) else {
                    self.send_error(x11, server_comm, im_id, ic_id, XIM_ERR_BAD_SOMETHING, "unknown IC");
                    return None;
                };
                let prev = (ic.spot_x, ic.spot_y, ic.has_spot, ic.focus_window, ic.client_window);
                if let Some(slice) = body.get(8..8 + attrs_len) {
                    apply_ic_attrs(slice, le, ic);
                }
                let next = (ic.spot_x, ic.spot_y, ic.has_spot, ic.focus_window, ic.client_window);
                if next != prev {
                    let spot = resolve_ic_spot(x11, ic);
                    action = Some(XimAction::SpotUpdated {
                        conn_idx: server_comm,
                        ic_id,
                        spot,
                    });
                }
                self.conns.insert(server_comm, conn);
                let mut rep = Vec::with_capacity(4);
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, ic_id, le);
                self.send_packet(x11, server_comm, XIM_SET_IC_VALUES_REPLY, 0, &rep);
            }
            XIM_GET_IC_VALUES => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                let cnt = get_u16(body, 4, le).unwrap_or(0) as usize;
                let Some(ic) = conn.ics.get(&ic_id) else {
                    self.send_error(x11, server_comm, im_id, ic_id, XIM_ERR_BAD_SOMETHING, "unknown IC");
                    return None;
                };
                let mut attrs = Vec::new();
                for i in 0..cnt {
                    let Some(attr_id) = get_u16(body, 6 + i * 2, le) else {
                        break;
                    };
                    match attr_id {
                        ATTR_FILTER_EVENTS => {
                            push_u16(&mut attrs, ATTR_FILTER_EVENTS, le);
                            push_u16(&mut attrs, 4, le);
                            push_u32(&mut attrs, XIM_KEY_EVENT_MASK, le);
                        }
                        ATTR_INPUT_STYLE => {
                            push_u16(&mut attrs, ATTR_INPUT_STYLE, le);
                            push_u16(&mut attrs, 4, le);
                            push_u32(&mut attrs, ic.input_style, le);
                        }
                        ATTR_CLIENT_WINDOW => {
                            push_u16(&mut attrs, ATTR_CLIENT_WINDOW, le);
                            push_u16(&mut attrs, 4, le);
                            push_u32(&mut attrs, ic.client_window, le);
                        }
                        ATTR_FOCUS_WINDOW => {
                            push_u16(&mut attrs, ATTR_FOCUS_WINDOW, le);
                            push_u16(&mut attrs, 4, le);
                            push_u32(&mut attrs, ic.focus_window, le);
                        }
                        ATTR_SPOT_LOCATION => {
                            push_u16(&mut attrs, ATTR_SPOT_LOCATION, le);
                            push_u16(&mut attrs, 4, le);
                            push_u16(&mut attrs, ic.spot_x as u16, le);
                            push_u16(&mut attrs, ic.spot_y as u16, le);
                        }
                        ATTR_PREEDIT_STATE => {
                            push_u16(&mut attrs, ATTR_PREEDIT_STATE, le);
                            push_u16(&mut attrs, 4, le);
                            push_u32(&mut attrs, XIM_PREEDIT_ENABLE, le);
                        }
                        ATTR_RESET_STATE => {
                            push_u16(&mut attrs, ATTR_RESET_STATE, le);
                            push_u16(&mut attrs, 4, le);
                            push_u32(&mut attrs, ic.reset_state, le);
                        }
                        _ => {}
                    }
                }
                let mut rep = Vec::with_capacity(8 + attrs.len());
                push_u16(&mut rep, im_id, le);
                push_u16(&mut rep, ic_id, le);
                push_u16(&mut rep, attrs.len() as u16, le);
                push_u16(&mut rep, 0, le);
                rep.extend_from_slice(&attrs);
                self.send_packet(x11, server_comm, XIM_GET_IC_VALUES_REPLY, 0, &rep);
            }
            XIM_SET_IC_FOCUS => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                if let Some(ic) = conn.ics.get(&ic_id) {
                    let spot = resolve_ic_spot(x11, ic);
                    action = Some(XimAction::FocusIn {
                        conn_idx: server_comm,
                        im_id,
                        ic_id,
                        spot,
                    });
                }
            }
            XIM_UNSET_IC_FOCUS => {
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                action = Some(XimAction::FocusOut {
                    conn_idx: server_comm,
                    ic_id,
                });
            }
            XIM_RESET_IC => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                action = Some(XimAction::ResetIc {
                    conn_idx: server_comm,
                    im_id,
                    ic_id,
                });
            }
            XIM_FORWARD_EVENT => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                if im_id != conn.im_id || !conn.ics.contains_key(&ic_id) {
                    self.send_error(x11, server_comm, im_id, ic_id, XIM_ERR_BAD_PROTOCOL, "unknown IC");
                    return None;
                }
                // Only defer forwarded input. In particular, GTK can synchronously
                // set spotLocation from inside a preedit callback.
                let flow = self.flows.entry((server_comm, ic_id)).or_default();
                if flow.awaiting_sync || flow.starting.is_some() {
                    flow.queued.push_back(pkt.to_vec());
                    return None;
                }
                let flag = get_u16(body, 4, le).unwrap_or(0);
                let serial = get_u16(body, 6, le).unwrap_or(0);
                if let Some(ev_bytes) = body.get(8..40) {
                    let mut wire = [0u8; 32];
                    wire.copy_from_slice(ev_bytes);
                    let rtype = wire[0] & 0x7f;
                    let keycode = wire[1];
                    let state = get_u16(&wire, 28, le).unwrap_or(0);
                    if rtype == 2 || rtype == 3 {
                        action = Some(XimAction::ForwardKey {
                            conn_idx: server_comm,
                            im_id,
                            ic_id,
                            sync_flag: flag & XIM_FLAG_SYNCHRONOUS,
                            serial,
                            wire_event: wire,
                            is_press: rtype == 2,
                            keycode,
                            state,
                        });
                    } else {
                        self.forward_unconsumed(
                            x11,
                            server_comm,
                            im_id,
                            ic_id,
                            flag & XIM_FLAG_SYNCHRONOUS,
                            serial,
                            &wire,
                        );
                        if flag & XIM_FLAG_SYNCHRONOUS != 0 {
                            self.send_sync_reply(x11, server_comm, im_id, ic_id);
                        }
                    }
                } else {
                    self.send_error(
                        x11,
                        server_comm,
                        im_id,
                        ic_id,
                        XIM_ERR_BAD_PROTOCOL,
                        "truncated XIM_FORWARD_EVENT",
                    );
                }
            }
            XIM_ERROR => {
                // A failed callback has no success reply. Release only the
                // affected IC so queued forwarded events can make progress.
                let ic_id = get_u16(body, 2, le)?;
                if get_u16(body, 0, le)? == conn.im_id
                    && get_u16(body, 4, le)? & XIM_ERR_FLAG_IC != 0
                    && let Some(flow) = self.flows.get_mut(&(server_comm, ic_id))
                {
                    flow.awaiting_sync = false;
                    if flow.starting.take().is_some()
                        && let Some(ic) = conn.ics.get_mut(&ic_id)
                    {
                        ic.preedit_denied = true;
                        self.conns.insert(server_comm, conn);
                    }
                }
            }
            XIM_SYNC => {
                let im_id = get_u16(body, 0, le).unwrap_or(conn.im_id);
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                self.send_sync_reply(x11, server_comm, im_id, ic_id);
            }
            XIM_SYNC_REPLY => {
                let ic_id = get_u16(body, 2, le)?;
                if get_u16(body, 0, le)? == conn.im_id {
                    self.flows.get_mut(&(server_comm, ic_id))?.awaiting_sync = false;
                }
            }
            XIM_PREEDIT_CARET_REPLY => {}
            XIM_PREEDIT_START_REPLY => {
                let ic_id = get_u16(body, 2, le).unwrap_or(0);
                let ret = get_u32(body, 4, le).map(|v| v as i32).unwrap_or(-1);
                let text = self.flows.get_mut(&(server_comm, ic_id))?.starting.take()?;
                let ic = conn.ics.get_mut(&ic_id)?;
                ic.preedit_active = ret != 0;
                ic.preedit_denied = ret == 0;
                let im_id = conn.im_id;
                self.conns.insert(server_comm, conn);
                self.update_preedit(x11, server_comm, im_id, ic_id, &text);
            }
            _ => {}
        }
        action
    }

    pub fn next_ready(&mut self, x11: &X) -> Option<XimAction> {
        loop {
            let (window, pkt) = self.flows.iter_mut().find_map(|(&(win, _), flow)| {
                if flow.awaiting_sync || flow.starting.is_some() {
                    return None;
                }
                flow.queued.pop_front().map(|pkt| (win, pkt))
            })?;
            if let Some(action) = self.dispatch_packet(x11, window, &pkt) {
                return Some(action);
            }
        }
    }

    // In asynchronous BackEnd mode the server owns the synchronization
    // barrier. A synchronous client instead gets a trailing SYNC_REPLY.
    fn output_flag(&mut self, window: Window, ic_id: u16, incoming: u16) -> u16 {
        if incoming != 0 {
            return 0;
        }
        self.flows.entry((window, ic_id)).or_default().awaiting_sync = true;
        XIM_FLAG_SYNCHRONOUS
    }

    pub fn forward_unconsumed(
        &mut self,
        x11: &X,
        server_comm: Window,
        im_id: u16,
        ic_id: u16,
        incoming: u16,
        serial: u16,
        wire: &[u8; 32],
    ) {
        let Some(conn) = self.conns.get(&server_comm) else {
            return;
        };
        let le = conn.little_endian;
        let mut msg = Vec::with_capacity(40);
        push_u16(&mut msg, im_id, le);
        push_u16(&mut msg, ic_id, le);
        push_u16(&mut msg, self.output_flag(server_comm, ic_id, incoming), le);
        push_u16(&mut msg, serial, le);
        msg.extend_from_slice(wire);
        self.send_packet(x11, server_comm, XIM_FORWARD_EVENT, 0, &msg);
    }

    pub fn send_sync_reply(&self, x11: &X, server_comm: Window, im_id: u16, ic_id: u16) {
        let Some(conn) = self.conns.get(&server_comm) else {
            return;
        };
        let le = conn.little_endian;
        let mut rep = Vec::with_capacity(4);
        push_u16(&mut rep, im_id, le);
        push_u16(&mut rep, ic_id, le);
        self.send_packet(x11, server_comm, XIM_SYNC_REPLY, 0, &rep);
    }

    pub fn send_reset_reply(
        &mut self,
        x11: &X,
        server_comm: Window,
        im_id: u16,
        ic_id: u16,
        text: &str,
    ) {
        self.update_preedit(x11, server_comm, im_id, ic_id, "");
        let Some(conn) = self.conns.get(&server_comm) else {
            return;
        };
        let le = conn.little_endian;
        let encoded = if conn.use_compound_text {
            encode_compound_text_utf8(text)
        } else {
            text.as_bytes().to_vec()
        };
        let mut rep = Vec::with_capacity(6 + encoded.len() + 4);
        push_u16(&mut rep, im_id, le);
        push_u16(&mut rep, ic_id, le);
        push_u16(&mut rep, encoded.len() as u16, le);
        rep.extend_from_slice(&encoded);
        while rep.len() % 4 != 0 {
            rep.push(0);
        }
        self.send_packet(x11, server_comm, XIM_RESET_IC_REPLY, 0, &rep);
    }

    /// Drive OnTheSpot preedit callbacks for clients that negotiated `XIMPreeditCallbacks`.
    pub fn update_preedit(
        &mut self,
        x11: &X,
        server_comm: Window,
        im_id: u16,
        ic_id: u16,
        text: &str,
    ) {
        let Some((le, use_ct, uses_cb, active, old_chars)) =
            self.conns.get(&server_comm).and_then(|c| {
                let ic = c.ics.get(&ic_id)?;
                Some((
                    c.little_endian,
                    c.use_compound_text,
                    ic.uses_preedit_callbacks(),
                    ic.preedit_active,
                    ic.preedit_chars,
                ))
            })
        else {
            return;
        };
        if !uses_cb {
            return;
        }
        let flow = self.flows.entry((server_comm, ic_id)).or_default();
        if let Some(pending) = &mut flow.starting {
            pending.clear();
            pending.push_str(text);
            return;
        }
        if text.is_empty() {
            if !active {
                return;
            }
            if old_chars > 0 {
                let mut draw = Vec::with_capacity(28);
                push_u16(&mut draw, im_id, le);
                push_u16(&mut draw, ic_id, le);
                push_u32(&mut draw, 0, le); // caret
                push_u32(&mut draw, 0, le); // chg_first
                push_u32(&mut draw, old_chars as u32, le); // chg_length
                push_u32(&mut draw, XIM_NO_STRING | XIM_NO_FEEDBACK, le);
                push_u16(&mut draw, 0, le); // string len
                push_u16(&mut draw, 0, le); // pad
                push_u16(&mut draw, 0, le); // feedback byte len
                push_u16(&mut draw, 0, le); // unused
                self.send_packet(x11, server_comm, XIM_PREEDIT_DRAW, 0, &draw);
            }
            let mut done = Vec::with_capacity(4);
            push_u16(&mut done, im_id, le);
            push_u16(&mut done, ic_id, le);
            self.send_packet(x11, server_comm, XIM_PREEDIT_DONE, 0, &done);
            if let Some(ic) = self
                .conns
                .get_mut(&server_comm)
                .and_then(|c| c.ics.get_mut(&ic_id))
            {
                ic.preedit_active = false;
                ic.preedit_chars = 0;
            }
            return;
        }
        if !active {
            let mut start = Vec::with_capacity(4);
            push_u16(&mut start, im_id, le);
            push_u16(&mut start, ic_id, le);
            flow.starting = Some(text.to_owned());
            self.send_packet(x11, server_comm, XIM_PREEDIT_START, 0, &start);
            return;
        }
        let encoded = if use_ct {
            encode_compound_text_utf8(text)
        } else {
            text.as_bytes().to_vec()
        };
        let char_count = text.chars().count();
        let fb_bytes = char_count * 4;
        let mut draw = Vec::with_capacity(28 + encoded.len() + fb_bytes);
        push_u16(&mut draw, im_id, le);
        push_u16(&mut draw, ic_id, le);
        push_u32(&mut draw, char_count as u32, le); // caret at end
        push_u32(&mut draw, 0, le); // chg_first
        push_u32(&mut draw, old_chars as u32, le); // chg_length
        push_u32(&mut draw, 0, le); // status: string and feedback present
        push_u16(&mut draw, encoded.len() as u16, le);
        draw.extend_from_slice(&encoded);
        // Spec: Pad(2 + n) aligns the feedback length field to a 4-byte boundary.
        while (draw.len() - 20) % 4 != 0 {
            draw.push(0);
        }
        push_u16(&mut draw, fb_bytes as u16, le);
        push_u16(&mut draw, 0, le);
        for _ in 0..char_count {
            push_u32(&mut draw, XIM_UNDERLINE, le);
        }
        self.send_packet(x11, server_comm, XIM_PREEDIT_DRAW, 0, &draw);
        if let Some(ic) = self
            .conns
            .get_mut(&server_comm)
            .and_then(|c| c.ics.get_mut(&ic_id))
        {
            ic.preedit_active = true;
            ic.preedit_chars = char_count;
        }
    }

    pub fn commit_text(
        &mut self,
        incoming: u16,
        x11: &X,
        server_comm: Window,
        im_id: u16,
        ic_id: u16,
        text: &str,
    ) {
        let Some(conn) = self.conns.get(&server_comm) else {
            return;
        };
        let le = conn.little_endian;
        let encoded = if conn.use_compound_text {
            encode_compound_text_utf8(text)
        } else {
            text.as_bytes().to_vec()
        };
        // Like xcb-imdkit, request synchronization on asynchronous commits
        // without entering the forwarded-key barrier. Xlib can defer the
        // reply until it filters the synthetic KeyPress for the commit.
        let flag = XIM_FLAG_LOOKUP_CHARS
            | if incoming == 0 { XIM_FLAG_SYNCHRONOUS } else { 0 };
        let mut msg = Vec::with_capacity(8 + encoded.len() + 4);
        push_u16(&mut msg, im_id, le);
        push_u16(&mut msg, ic_id, le);
        push_u16(&mut msg, flag, le);
        push_u16(&mut msg, encoded.len() as u16, le);
        msg.extend_from_slice(&encoded);
        while msg.len() % 4 != 0 {
            msg.push(0);
        }
        self.send_packet(x11, server_comm, XIM_COMMIT, 0, &msg);
    }
}

fn resolve_ic_spot(x11: &X, ic: &XimIc) -> (i32, i32, i32) {
    let win = if ic.focus_window != 0 {
        ic.focus_window
    } else {
        ic.client_window
    };
    if win == 0 {
        return (120, i32::from(x11.height) - 140, 22);
    }
    let (wx, wy, _, wh, _, _, _) = x11
        .get_window_info(win)
        .unwrap_or((0, 0, 0, 0, 0, false, false));
    let trans = x11
        .conn
        .translate_coordinates(win, x11.root, 0, 0)
        .ok()
        .and_then(|c| c.reply().ok());
    let (rx, ry) = trans.map_or((i32::from(wx), i32::from(wy)), |t| {
        (i32::from(t.dst_x), i32::from(t.dst_y))
    });
    if ic.has_spot {
        (rx + i32::from(ic.spot_x), ry + i32::from(ic.spot_y), 20)
    } else {
        (rx + 24, (ry + i32::from(wh) - 42).max(ry + 36), 22)
    }
}

/// Encode UTF-8 string into ISO-2022 Compound Text UTF-8 designation (`ESC % G <utf8> ESC % @`).
pub fn encode_compound_text_utf8(s: &str) -> Vec<u8> {
    if s.is_ascii() {
        return s.as_bytes().to_vec();
    }
    let mut out = Vec::with_capacity(s.len() + 6);
    out.extend_from_slice(b"\x1b%G");
    out.extend_from_slice(s.as_bytes());
    out.extend_from_slice(b"\x1b%@");
    out
}

fn negotiate_encoding(raw: &[u8]) -> (i16, bool) {
    let mut pos = 0usize;
    let mut idx = 0i16;
    let mut compound_idx = None;
    let mut utf8_idx = None;
    let mut codeset_idx = None;
    while pos < raw.len() {
        let len = usize::from(raw[pos]);
        pos += 1;
        if pos + len > raw.len() {
            break;
        }
        if let Ok(name) = std::str::from_utf8(&raw[pos..pos + len]) {
            if name.eq_ignore_ascii_case("UTF8_STRING") {
                utf8_idx = Some(idx);
            } else if name.eq_ignore_ascii_case("UTF-8") {
                // libX11's _XimGetEncoding installs CT converters even when
                // the locale codeset is offered first. Prefer CT in that case.
                codeset_idx = Some(idx);
            } else if name.eq_ignore_ascii_case("COMPOUND_TEXT") {
                compound_idx = Some(idx);
            }
        }
        pos += len;
        idx += 1;
    }
    if let Some(i) = utf8_idx {
        (i, false)
    } else if let Some(i) = compound_idx {
        (i, true)
    } else if let Some(i) = codeset_idx {
        (i, false)
    } else {
        (-1, true)
    }
}

fn encode_xim_packet(major: u8, minor: u8, body: &[u8], le: bool) -> Vec<u8> {
    let padded = (body.len() + 3) & !3;
    let len_words = (padded / 4) as u16;
    let mut pkt = Vec::with_capacity(4 + padded);
    pkt.push(major);
    pkt.push(minor);
    push_u16(&mut pkt, len_words, le);
    pkt.extend_from_slice(body);
    pkt.resize(4 + padded, 0);
    pkt
}

fn encode_attr_desc(id: u16, kind: u16, name: &[u8], le: bool, out: &mut Vec<u8>) {
    push_u16(out, id, le);
    push_u16(out, kind, le);
    push_u16(out, name.len() as u16, le);
    out.extend_from_slice(name);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn build_open_reply(im_id: u16, le: bool) -> Vec<u8> {
    let mut im_attrs = Vec::new();
    encode_attr_desc(
        IM_ATTR_QUERY_INPUT_STYLE,
        XIM_TYPE_XIMSTYLES,
        b"queryInputStyle",
        le,
        &mut im_attrs,
    );

    let mut ic_attrs = Vec::new();
    encode_attr_desc(ATTR_INPUT_STYLE, XIM_TYPE_CARD32, b"inputStyle", le, &mut ic_attrs);
    encode_attr_desc(ATTR_CLIENT_WINDOW, XIM_TYPE_WINDOW, b"clientWindow", le, &mut ic_attrs);
    encode_attr_desc(ATTR_FOCUS_WINDOW, XIM_TYPE_WINDOW, b"focusWindow", le, &mut ic_attrs);
    encode_attr_desc(ATTR_FILTER_EVENTS, XIM_TYPE_CARD32, b"filterEvents", le, &mut ic_attrs);
    encode_attr_desc(
        ATTR_PREEDIT_ATTRS,
        XIM_TYPE_NESTEDLIST,
        b"preeditAttributes",
        le,
        &mut ic_attrs,
    );
    encode_attr_desc(ATTR_SPOT_LOCATION, XIM_TYPE_XPOINT, b"spotLocation", le, &mut ic_attrs);
    encode_attr_desc(ATTR_AREA, XIM_TYPE_XRECTANGLE, b"area", le, &mut ic_attrs);
    encode_attr_desc(ATTR_FONT_SET, XIM_TYPE_XFONTSET, b"fontSet", le, &mut ic_attrs);
    encode_attr_desc(
        ATTR_SEPARATOR,
        XIM_TYPE_SEPARATOR,
        b"separatorofNestedList",
        le,
        &mut ic_attrs,
    );
    encode_attr_desc(ATTR_PREEDIT_STATE, XIM_TYPE_CARD32, b"preeditState", le, &mut ic_attrs);
    encode_attr_desc(ATTR_RESET_STATE, XIM_TYPE_CARD32, b"resetState", le, &mut ic_attrs);
    encode_attr_desc(
        ATTR_STATUS_ATTRS,
        XIM_TYPE_NESTEDLIST,
        b"statusAttributes",
        le,
        &mut ic_attrs,
    );

    let mut out = Vec::with_capacity(8 + im_attrs.len() + ic_attrs.len());
    push_u16(&mut out, im_id, le);
    push_u16(&mut out, im_attrs.len() as u16, le);
    out.extend_from_slice(&im_attrs);
    push_u16(&mut out, ic_attrs.len() as u16, le);
    push_u16(&mut out, 0, le);
    out.extend_from_slice(&ic_attrs);
    out
}

fn build_get_im_values_reply(im_id: u16, le: bool) -> Vec<u8> {
    let mut style_val = Vec::with_capacity(4 + SUPPORTED_STYLES.len() * 4);
    push_u16(&mut style_val, SUPPORTED_STYLES.len() as u16, le);
    push_u16(&mut style_val, 0, le);
    for st in SUPPORTED_STYLES {
        push_u32(&mut style_val, st, le);
    }

    let mut attr_item = Vec::with_capacity(4 + style_val.len());
    push_u16(&mut attr_item, IM_ATTR_QUERY_INPUT_STYLE, le);
    push_u16(&mut attr_item, style_val.len() as u16, le);
    attr_item.extend_from_slice(&style_val);

    let mut out = Vec::with_capacity(4 + attr_item.len());
    push_u16(&mut out, im_id, le);
    push_u16(&mut out, attr_item.len() as u16, le);
    out.extend_from_slice(&attr_item);
    out
}

fn apply_ic_attrs(slice: &[u8], le: bool, ic: &mut XimIc) {
    let mut pos = 0usize;
    while pos + 4 <= slice.len() {
        let Some(attr_id) = get_u16(slice, pos, le) else {
            break;
        };
        let Some(vlen) = get_u16(slice, pos + 2, le).map(usize::from) else {
            break;
        };
        pos += 4;
        if pos + vlen > slice.len() {
            break;
        }
        let val = &slice[pos..pos + vlen];
        match attr_id {
            ATTR_INPUT_STYLE => {
                if let Some(style) = get_u32(val, 0, le) {
                    ic.input_style = style;
                }
            }
            ATTR_CLIENT_WINDOW => {
                if let Some(w) = get_u32(val, 0, le) {
                    ic.client_window = w;
                }
            }
            ATTR_FOCUS_WINDOW => {
                if let Some(w) = get_u32(val, 0, le) {
                    ic.focus_window = w;
                }
            }
            ATTR_SPOT_LOCATION => {
                if let (Some(sx), Some(sy)) = (get_u16(val, 0, le), get_u16(val, 2, le)) {
                    ic.spot_x = sx as i16;
                    ic.spot_y = sy as i16;
                    ic.has_spot = true;
                }
            }
            ATTR_RESET_STATE => {
                if let Some(st) = get_u32(val, 0, le) {
                    ic.reset_state = st;
                }
            }
            ATTR_PREEDIT_ATTRS => apply_ic_attrs(val, le, ic),
            _ => {}
        }
        let step = (vlen + 3) & !3;
        pos += step;
    }
}

#[inline]
fn push_u16(out: &mut Vec<u8>, v: u16, le: bool) {
    out.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
}

#[inline]
fn push_u32(out: &mut Vec<u8>, v: u32, le: bool) {
    out.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
}

#[inline]
fn get_u16(b: &[u8], off: usize, le: bool) -> Option<u16> {
    let s: [u8; 2] = b.get(off..off + 2)?.try_into().ok()?;
    Some(if le {
        u16::from_le_bytes(s)
    } else {
        u16::from_be_bytes(s)
    })
}

#[inline]
fn get_u32(b: &[u8], off: usize, le: bool) -> Option<u32> {
    let s: [u8; 4] = b.get(off..off + 4)?.try_into().ok()?;
    Some(if le {
        u32::from_le_bytes(s)
    } else {
        u32::from_be_bytes(s)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compound_text_wraps_utf8_cleanly() {
        assert_eq!(encode_compound_text_utf8("abc"), b"abc");
        let ct = encode_compound_text_utf8("你好");
        assert!(ct.starts_with(b"\x1b%G"));
        assert!(ct.ends_with(b"\x1b%@"));
        assert!(ct.windows(6).any(|w| w == "你好".as_bytes()));
    }

    #[test]
    fn xim_opcodes_and_types_match_x11r6_spec() {
        assert_eq!(XIM_ERROR, 20);
        assert_eq!(XIM_SET_EVENT_MASK, 37);
        assert_eq!(XIM_SYNC, 61);
        assert_eq!(XIM_SYNC_REPLY, 62);
        assert_eq!(XIM_COMMIT, 63);
        assert_eq!(XIM_RESET_IC, 64);
        assert_eq!(XIM_RESET_IC_REPLY, 65);
        assert_eq!(XIM_PREEDIT_START, 73);
        assert_eq!(XIM_PREEDIT_DRAW, 75);
        assert_eq!(XIM_PREEDIT_DONE, 78);
        assert_eq!(XIM_TYPE_SEPARATOR, 0);
        assert_eq!(XIM_TYPE_CARD32, 3);
        assert_eq!(XIM_TYPE_WINDOW, 5);
        assert_eq!(XIM_TYPE_XIMSTYLES, 10);
        assert_eq!(XIM_TYPE_XRECTANGLE, 11);
        assert_eq!(XIM_TYPE_XPOINT, 12);
        assert_eq!(XIM_TYPE_XFONTSET, 13);
        assert_eq!(XIM_TYPE_NESTEDLIST, 0x7fff);
    }

    #[test]
    fn xim_open_and_nested_spot_parse_cleanly() {
        let open = build_open_reply(7, true);
        assert_eq!(get_u16(&open, 0, true), Some(7));
        let im_len = get_u16(&open, 2, true).unwrap() as usize;
        assert!(im_len > 0 && im_len % 4 == 0);
        let ic_len = get_u16(&open, 4 + im_len, true).unwrap() as usize;
        assert!(ic_len > 0 && ic_len % 4 == 0);

        let mut inner = Vec::new();
        push_u16(&mut inner, ATTR_SPOT_LOCATION, true);
        push_u16(&mut inner, 4, true);
        push_u16(&mut inner, 120, true);
        push_u16(&mut inner, 340, true);

        let mut outer = Vec::new();
        push_u16(&mut outer, ATTR_INPUT_STYLE, true);
        push_u16(&mut outer, 4, true);
        push_u32(&mut outer, XIM_PREEDIT_CALLBACKS | XIM_STATUS_NOTHING, true);
        push_u16(&mut outer, ATTR_PREEDIT_ATTRS, true);
        push_u16(&mut outer, inner.len() as u16, true);
        outer.extend_from_slice(&inner);

        let mut ic = XimIc::new();
        apply_ic_attrs(&outer, true, &mut ic);
        assert!(ic.has_spot);
        assert!(ic.uses_preedit_callbacks());
        assert_eq!((ic.spot_x, ic.spot_y), (120, 340));
    }

    #[test]
    fn encoding_negotiation_prefers_utf8_string() {
        let mut raw = Vec::new();
        raw.push(13);
        raw.extend_from_slice(b"COMPOUND_TEXT");
        raw.push(11);
        raw.extend_from_slice(b"UTF8_STRING");
        assert_eq!(negotiate_encoding(&raw), (1, false));
        assert_eq!(negotiate_encoding(b"\x05UTF-8"), (0, false));
        assert_eq!(negotiate_encoding(b"\x05UTF-8\x0dCOMPOUND_TEXT"), (1, true));
        assert_eq!(negotiate_encoding(b""), (-1, true));
    }
}
