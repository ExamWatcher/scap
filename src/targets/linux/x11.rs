//! X11 (XCB) target discovery.
//!
//! Windows are enumerated through EWMH when a window manager is running, and
//! through the ICCCM `WM_STATE` marker when there is none — which is exactly the
//! situation on XWayland, where X11 clients are mapped onto the root window
//! without a window manager. Monitors come from RandR 1.5 monitor objects.
//!
//! Why a connection per call and not one shared `static Mutex<Connection>`:
//! nothing here runs per frame. The target picker calls enumeration once, and
//! the two `*_dimensions` helpers run when a capture starts. A shared connection
//! would trade a unix-socket round trip for a process-wide lock plus the
//! reconnect problem when the X server goes away (session switch, XWayland
//! restart), so each call opens its own connection instead.
//!
//! Every failure degrades to "not listed" / `None`: one window that vanished
//! must not cost the caller the rest of the list, and these functions sit on a
//! library call path that cannot panic.

use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt, GetPropertyReply, MapState, Window as Xid,
};
use x11rb::rust_connection::RustConnection;

use crate::targets::{Display, LinuxBackend, Target, Window};

/// Windows accepted from one EWMH list property. A desktop with more than 1024
/// toplevels is pathological; a truncated list is still better than none.
const MAX_CLIENT_LIST: u32 = 1024;

/// Longest title read, in 32-bit units (16 KiB). Titles are never this long, and
/// the bound keeps a hostile client from making us allocate arbitrarily.
const MAX_TITLE_UNITS: u32 = 4096;

/// Depth cap for the `WM_STATE` tree walk. Root → frame → client is depth 2, so
/// 4 leaves room for one nested frame; the walk must not follow a tree that a
/// client has arranged to be arbitrarily deep.
const MAX_TREE_DEPTH: u8 = 4;

/// Total windows visited by the tree walk. XWayland's root tree is small, but
/// this is a library call: never let a pathological tree turn into a timeout.
const MAX_TREE_NODES: usize = 4096;

/// EWMH window types that are chrome rather than user-capturable content.
const EXCLUDED_TYPE_NAMES: [&str; 7] = [
    "_NET_WM_WINDOW_TYPE_DOCK",
    "_NET_WM_WINDOW_TYPE_DESKTOP",
    "_NET_WM_WINDOW_TYPE_TOOLTIP",
    "_NET_WM_WINDOW_TYPE_NOTIFICATION",
    "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
    "_NET_WM_WINDOW_TYPE_POPUP_MENU",
    "_NET_WM_WINDOW_TYPE_SPLASH",
];

/// Whether an X11 server can be reached through `$DISPLAY`.
///
/// This is the cheap probe: a connect/disconnect with no requests. It returns
/// `false` for an unset `$DISPLAY`, a stale one, and a server that refuses the
/// connection, and it never panics.
pub fn is_available() -> bool {
    connect().is_some()
}

/// Windows and monitors visible to the X server, best-effort.
///
/// Windows come first, then monitors. An empty list is a normal answer, not an
/// error (no X server, or a server with nothing capturable).
pub fn get_all_targets() -> Vec<Target> {
    let Some((conn, root)) = connect() else {
        return Vec::new();
    };
    let atoms = Atoms::intern(&conn);

    let mut windows = list_windows(&conn, root, &atoms);
    // Deterministic order: the server's tree order is arbitrary, and a picker UI
    // should not reshuffle between two identical calls.
    windows.sort_by(|a, b| a.title.cmp(&b.title).then(a.raw_handle.cmp(&b.raw_handle)));

    let mut targets: Vec<Target> = windows.into_iter().map(Target::Window).collect();
    // Monitors keep the server's order: it is stable, and `get_main_display`
    // relies on "first" meaning something the same way.
    targets.extend(list_monitors(&conn, root).into_iter().map(Target::Display));
    targets
}

/// The primary monitor, falling back to the first enumerated one.
pub fn get_main_display() -> Option<Display> {
    let (conn, root) = connect()?;
    let monitors = query_monitors(&conn, root)?;

    // An unusable primary (atom 0) must not hide the rest of the list, so try
    // the primary first and fall back to the first usable monitor.
    monitors
        .iter()
        .enumerate()
        .find(|(_, monitor)| monitor.primary)
        .and_then(|(index, monitor)| display_from_monitor(&conn, monitor, index))
        .or_else(|| {
            monitors
                .iter()
                .enumerate()
                .find_map(|(index, monitor)| display_from_monitor(&conn, monitor, index))
        })
}

/// Geometry of an X11 window, in physical pixels.
///
/// `None` on any error: a window that vanished between enumeration and capture
/// is normal, and every caller already treats "no size" as a state.
pub fn window_dimensions(window: u32) -> Option<(u64, u64)> {
    if window == 0 {
        return None;
    }
    let (conn, _root) = connect()?;
    let geometry = conn.get_geometry(window).ok()?.reply().ok()?;
    nonzero_size(geometry.width, geometry.height)
}

/// Geometry of a RandR monitor, in physical pixels.
///
/// Atom `0` means "the whole screen" to the dispatcher, so it reports the root
/// window's size instead of failing.
pub fn monitor_dimensions(monitor: u32) -> Option<(u64, u64)> {
    let (conn, root) = connect()?;
    if monitor == 0 {
        let geometry = conn.get_geometry(root).ok()?.reply().ok()?;
        return nonzero_size(geometry.width, geometry.height);
    }
    let monitors = query_monitors(&conn, root)?;
    let monitor = monitors
        .iter()
        .find(|candidate| candidate.name == monitor)?;
    nonzero_size(monitor.width, monitor.height)
}

/// Opens a fresh connection and resolves the root window of the default screen.
fn connect() -> Option<(RustConnection, Xid)> {
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    Some((conn, root))
}

/// Atoms used by every enumeration step, interned once per connection.
///
/// `0` means "interning failed"; the property is then treated as absent, which
/// degrades to a smaller target list instead of an error.
struct Atoms {
    net_client_list: Atom,
    net_client_list_stacking: Atom,
    net_wm_name: Atom,
    utf8_string: Atom,
    net_wm_window_type: Atom,
    wm_state: Atom,
    excluded_types: Vec<Atom>,
}

impl Atoms {
    fn intern(conn: &RustConnection) -> Self {
        let mut names = vec![
            "_NET_CLIENT_LIST",
            "_NET_CLIENT_LIST_STACKING",
            "_NET_WM_NAME",
            "UTF8_STRING",
            "_NET_WM_WINDOW_TYPE",
            "WM_STATE",
        ];
        names.extend_from_slice(&EXCLUDED_TYPE_NAMES);

        // All requests go out before the first reply is awaited; awaiting each
        // intern in turn would be one round trip per atom.
        let atoms = intern_all(conn, &names);
        let at = |index: usize| atoms.get(index).copied().unwrap_or(0);
        let mut excluded_types = atoms
            .get(names.len() - EXCLUDED_TYPE_NAMES.len()..)
            .unwrap_or_default()
            .to_vec();
        // An uninterned atom must never match a client-supplied type (which is
        // never 0), so dropping the failures is enough.
        excluded_types.retain(|atom| *atom != 0);

        Self {
            net_client_list: at(0),
            net_client_list_stacking: at(1),
            net_wm_name: at(2),
            utf8_string: at(3),
            net_wm_window_type: at(4),
            wm_state: at(5),
            excluded_types,
        }
    }
}

/// Interns all `names` on one round trip, returning `0` for any that failed.
fn intern_all(conn: &RustConnection, names: &[&str]) -> Vec<Atom> {
    let cookies: Vec<_> = names
        .iter()
        .map(|name| conn.intern_atom(false, name.as_bytes()))
        .collect();
    cookies
        .into_iter()
        .map(|cookie| {
            cookie
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map_or(0, |reply| reply.atom)
        })
        .collect()
}

fn list_windows(conn: &RustConnection, root: Xid, atoms: &Atoms) -> Vec<Window> {
    client_windows(conn, root, atoms)
        .into_iter()
        .filter_map(|xid| describe_window(conn, root, xid, atoms))
        .collect()
}

/// Candidate toplevel windows, EWMH first.
fn client_windows(conn: &RustConnection, root: Xid, atoms: &Atoms) -> Vec<Xid> {
    // `_NET_CLIENT_LIST` is authoritative when a window manager maintains it.
    // A present-but-empty property is a real answer (a WM with no clients), so
    // only a *missing* property triggers the next source.
    if let Some(list) = read_atom_list(
        conn,
        root,
        atoms.net_client_list,
        AtomEnum::WINDOW.into(),
        MAX_CLIENT_LIST,
    ) {
        return list;
    }
    if let Some(list) = read_atom_list(
        conn,
        root,
        atoms.net_client_list_stacking,
        AtomEnum::WINDOW.into(),
        MAX_CLIENT_LIST,
    ) {
        return list;
    }

    // No EWMH window manager. Walk the tree and keep windows carrying
    // `WM_STATE`, the ICCCM marker for a top-level client window.
    tree_windows(conn, root, atoms)
}

/// Iterative, depth- and node-capped walk for `WM_STATE` windows.
///
/// Iterative on purpose: the client controls tree shape, so recursion would be
/// an unbounded stack in a library call.
fn tree_windows(conn: &RustConnection, root: Xid, atoms: &Atoms) -> Vec<Xid> {
    if atoms.wm_state == 0 {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut pending = std::collections::VecDeque::from([(root, 0u8)]);
    let mut visited = 0usize;

    while let Some((xid, depth)) = pending.pop_front() {
        if visited >= MAX_TREE_NODES {
            break;
        }
        visited += 1;
        let Ok(cookie) = conn.query_tree(xid) else {
            continue;
        };
        let Ok(reply) = cookie.reply() else {
            continue;
        };
        for child in reply.children {
            if has_property(conn, child, atoms.wm_state) {
                found.push(child);
                // A client window's children are its own UI, not toplevels.
                continue;
            }
            if depth + 1 < MAX_TREE_DEPTH {
                pending.push_back((child, depth + 1));
            }
        }
    }
    found
}

/// `true` when `property` exists on `window`, whatever its type.
fn has_property(conn: &RustConnection, window: Xid, property: Atom) -> bool {
    if property == 0 {
        return false;
    }
    conn.get_property(false, window, property, AtomEnum::ANY, 0, 2)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|reply| reply.type_ != u32::from(AtomEnum::NONE))
}

/// Resolves one candidate into a capturable [`Window`], or drops it.
fn describe_window(conn: &RustConnection, root: Xid, xid: Xid, atoms: &Atoms) -> Option<Window> {
    let attributes = conn.get_window_attributes(xid).ok()?.reply().ok()?;
    // Override-redirect windows (menus, tooltips, XWayland's own helpers) are
    // not user content, and an unmapped window has nothing to capture.
    if attributes.override_redirect || attributes.map_state != MapState::VIEWABLE {
        return None;
    }
    if is_excluded_type(conn, xid, atoms) {
        return None;
    }
    let title = window_title(conn, xid, atoms)?;

    let geometry = conn.get_geometry(xid).ok()?.reply().ok()?;
    if geometry.width == 0 || geometry.height == 0 {
        return None;
    }
    // Root-relative position: the capture backend needs it to place the window
    // in the frame, and a window that cannot be translated (it vanished between
    // requests) must not be listed as capturable.
    conn.translate_coordinates(xid, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;

    Some(Window {
        id: xid,
        title,
        raw_handle: xid,
        backend: LinuxBackend::X11,
    })
}

/// Whether `_NET_WM_WINDOW_TYPE` marks this window as chrome rather than content.
fn is_excluded_type(conn: &RustConnection, xid: Xid, atoms: &Atoms) -> bool {
    if atoms.net_wm_window_type == 0 || atoms.excluded_types.is_empty() {
        return false;
    }
    let Some(types) = read_atom_list(
        conn,
        xid,
        atoms.net_wm_window_type,
        AtomEnum::ATOM.into(),
        32,
    ) else {
        // No type property at all: ICCCM says a normal window.
        return false;
    };
    type_is_excluded(&types, &atoms.excluded_types)
}

/// The window title, `_NET_WM_NAME` first and `WM_NAME` as the ICCCM fallback.
fn window_title(conn: &RustConnection, xid: Xid, atoms: &Atoms) -> Option<String> {
    if let Some(reply) = read_property_bytes(conn, xid, atoms.net_wm_name) {
        // `_NET_WM_NAME` is specified as UTF-8; a client that set another type
        // gets the conservative decoding rather than a dropped window.
        let title = decode_title(&reply.value, encoding_of(reply.type_, atoms));
        if has_usable_title(&title) {
            return Some(title);
        }
    }
    let reply = read_property_bytes(conn, xid, AtomEnum::WM_NAME.into())?;
    let title = decode_title(&reply.value, encoding_of(reply.type_, atoms));
    has_usable_title(&title).then_some(title)
}

fn encoding_of(property_type: Atom, atoms: &Atoms) -> TitleEncoding {
    if atoms.utf8_string != 0 && property_type == atoms.utf8_string {
        TitleEncoding::Utf8
    } else {
        TitleEncoding::Latin1
    }
}

/// Reads a whole property as bytes; `None` when it is absent or unreadable.
fn read_property_bytes(
    conn: &RustConnection,
    window: Xid,
    property: Atom,
) -> Option<GetPropertyReply> {
    if property == 0 {
        return None;
    }
    let reply = conn
        .get_property(false, window, property, AtomEnum::ANY, 0, MAX_TITLE_UNITS)
        .ok()?
        .reply()
        .ok()?;
    // Atom 0 in the reply type is X's "no such property".
    (reply.type_ != u32::from(AtomEnum::NONE)).then_some(reply)
}

/// Reads a 32-bit list property (window ids or atoms).
///
/// `Some(empty)` means the property exists but holds nothing; `None` means it is
/// absent, which is a different signal for the EWMH fallback chain.
fn read_atom_list(
    conn: &RustConnection,
    window: Xid,
    property: Atom,
    type_: Atom,
    max_units: u32,
) -> Option<Vec<Atom>> {
    if property == 0 {
        return None;
    }
    let reply = conn
        .get_property(false, window, property, type_, 0, max_units)
        .ok()?
        .reply()
        .ok()?;
    if reply.type_ == u32::from(AtomEnum::NONE) {
        return None;
    }
    // A non-32-bit format is not a list of ids; treat it as unusable.
    Some(reply.value32()?.collect())
}

/// Monitors from RandR 1.5, in server order.
fn list_monitors(conn: &RustConnection, root: Xid) -> Vec<Display> {
    let Some(monitors) = query_monitors(conn, root) else {
        return Vec::new();
    };
    monitors
        .iter()
        .enumerate()
        .filter_map(|(index, monitor)| display_from_monitor(conn, monitor, index))
        .collect()
}

/// RandR monitor objects, or `None` when the extension or its 1.5 generation is
/// unavailable (asking an older server for monitors is a guaranteed error).
fn query_monitors(conn: &RustConnection, root: Xid) -> Option<Vec<randr::MonitorInfo>> {
    let version = randr::query_version(conn, 1, 5).ok()?.reply().ok()?;
    if version.major_version < 1 || (version.major_version == 1 && version.minor_version < 5) {
        return None;
    }
    let reply = randr::get_monitors(conn, root, true).ok()?.reply().ok()?;
    Some(reply.monitors)
}

/// The RandR monitor id is the monitor *name atom*.
///
/// The server interns that atom for the lifetime of the connection and RandR 1.5
/// has no other stable monitor identifier, so it is what the capture backend
/// re-resolves into a rect via [`monitor_dimensions`]. Atom `0` is the
/// "whole screen" pseudo-monitor, not a real screen, so it is skipped here —
/// otherwise a `Display` would carry a handle the capture path reads as "root".
fn display_from_monitor(
    conn: &RustConnection,
    monitor: &randr::MonitorInfo,
    index: usize,
) -> Option<Display> {
    if monitor.name == 0 {
        return None;
    }
    let name = atom_name(conn, monitor.name);
    Some(Display {
        id: monitor.name,
        title: monitor_title(name.as_deref(), index),
        raw_handle: monitor.name,
        backend: LinuxBackend::X11,
    })
}

/// Resolves a monitor name atom to a string, `None` when it has no usable name.
fn atom_name(conn: &RustConnection, atom: Atom) -> Option<String> {
    if atom == 0 {
        return None;
    }
    let reply = conn.get_atom_name(atom).ok()?.reply().ok()?;
    let name = String::from_utf8_lossy(&reply.name).trim().to_string();
    has_usable_title(&name).then_some(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TitleEncoding {
    /// EWMH `_NET_WM_NAME` / `UTF8_STRING`.
    Utf8,
    /// ICCCM `WM_NAME` / `STRING`, nominally Latin-1.
    Latin1,
}

/// Decodes a title property value.
///
/// Both encodings go through `from_utf8_lossy`: a Latin-1 high byte becomes
/// U+FFFD instead of the correct U+00xx, which is a deliberate simplification
/// (titles are ASCII or UTF-8 in practice) — a replacement character in a picker
/// label beats dropping a capturable window.
fn decode_title(bytes: &[u8], encoding: TitleEncoding) -> String {
    // X properties are length-delimited, but some clients NUL-terminate anyway.
    let bytes = bytes.split(|byte| *byte == 0).next().unwrap_or(bytes);
    let decoded = match encoding {
        TitleEncoding::Utf8 => String::from_utf8_lossy(bytes),
        // Some clients put UTF-8 in `WM_NAME` despite its `STRING` type; keeping
        // valid UTF-8 intact preserves those titles.
        TitleEncoding::Latin1 => match std::str::from_utf8(bytes) {
            Ok(text) => std::borrow::Cow::Borrowed(text),
            Err(_) => String::from_utf8_lossy(bytes),
        },
    };
    decoded.trim().to_string()
}

/// A window without a label is not something a user can pick, so it is skipped.
fn has_usable_title(title: &str) -> bool {
    !title.trim().is_empty()
}

/// Whether any advertised window type is one of the non-content types.
fn type_is_excluded(window_types: &[Atom], excluded: &[Atom]) -> bool {
    excluded
        .iter()
        .any(|excluded| window_types.contains(excluded))
}

/// Label for a monitor: its atom name, else a positional stand-in.
fn monitor_title(name: Option<&str>, index: usize) -> String {
    match name {
        Some(name) if has_usable_title(name) => name.trim().to_string(),
        _ => format!("Monitor {index}"),
    }
}

/// `(width, height)` as `u64`, or `None` when either side is zero (nothing to
/// capture, and the dispatcher uses `(0, 0)` as its "no size" signal).
fn nonzero_size(width: u16, height: u16) -> Option<(u64, u64)> {
    (width != 0 && height != 0).then(|| (u64::from(width), u64::from(height)))
}

#[cfg(test)]
mod tests {
    use super::{TitleEncoding, decode_title, has_usable_title, monitor_title, type_is_excluded};

    /// Atoms are opaque ids, so the filter decision can be tested without a
    /// server: only *membership* of the excluded set matters.
    #[test]
    fn window_type_filtering() {
        let excluded = [10u32, 11, 12];

        // No type property, or a normal type, is capturable content.
        assert!(!type_is_excluded(&[], &excluded));
        assert!(!type_is_excluded(&[99], &excluded));
        // A single excluded type is enough, at any position in the list.
        assert!(type_is_excluded(&[10], &excluded));
        assert!(type_is_excluded(&[99, 11], &excluded));
        // A zero atom (failed intern) must not match a real client type.
        assert!(!type_is_excluded(&[99], &[0]));
    }

    #[test]
    fn title_decoding() {
        assert_eq!(decode_title(b"Firefox", TitleEncoding::Utf8), "Firefox");
        assert_eq!(decode_title("café".as_bytes(), TitleEncoding::Utf8), "café");
        // Padding and NUL terminators are trimmed away.
        assert_eq!(decode_title(b"  Term  \0\0", TitleEncoding::Utf8), "Term");
        // Latin-1 bytes that are valid UTF-8 (e.g. written as UTF-8 by a client)
        // survive intact; genuinely Latin-1 high bytes degrade to U+FFFD.
        assert_eq!(
            decode_title("café".as_bytes(), TitleEncoding::Latin1),
            "café"
        );
        assert_eq!(
            decode_title(b"caf\xe9", TitleEncoding::Latin1),
            "caf\u{fffd}"
        );
        // Undecodable UTF-8 is replaced, never dropped.
        assert_eq!(decode_title(b"a\xffb", TitleEncoding::Utf8), "a\u{fffd}b");
        assert_eq!(decode_title(b"", TitleEncoding::Utf8), "");
    }

    /// The "no title → skip" rule: absent, empty and whitespace-only labels are
    /// all unusable, which is what makes `window_title` return `None`.
    #[test]
    fn blank_titles_are_unusable() {
        assert!(!has_usable_title(""));
        assert!(!has_usable_title("   "));
        assert!(!has_usable_title("\t\n "));
        assert!(has_usable_title("x"));
        assert!(has_usable_title(" x "));
    }

    #[test]
    fn monitor_titles_fall_back_to_position() {
        assert_eq!(monitor_title(Some("eDP-1"), 2), "eDP-1");
        assert_eq!(monitor_title(Some("  "), 2), "Monitor 2");
        assert_eq!(monitor_title(None, 0), "Monitor 0");
    }

    /// Exercises the real X server on `$DISPLAY`.
    ///
    /// XWayland on the dev box has no window manager, so `_NET_CLIENT_LIST` is
    /// present but empty: this prints no windows and at least one monitor. Run
    /// it with any `xev`/`zenity` window open to exercise the window path too.
    #[test]
    #[ignore = "needs a live X server"]
    fn enumerate_live() {
        println!("DISPLAY = {:?}", std::env::var("DISPLAY"));
        let targets = super::get_all_targets();
        println!("{} target(s)", targets.len());
        for target in &targets {
            match target {
                crate::targets::Target::Window(window) => {
                    println!(
                        "  window  raw_handle={} id={} title={:?} size={:?}",
                        window.raw_handle,
                        window.id,
                        window.title,
                        super::window_dimensions(window.raw_handle)
                    )
                }
                crate::targets::Target::Display(display) => {
                    println!(
                        "  display raw_handle={} id={} title={:?}",
                        display.raw_handle, display.id, display.title
                    )
                }
            }
        }
        match super::get_main_display() {
            Some(display) => println!(
                "main display: raw_handle={} title={:?} size={:?}",
                display.raw_handle,
                display.title,
                super::monitor_dimensions(display.raw_handle)
            ),
            None => println!("main display: none"),
        }
        println!(
            "root (atom 0) size: {:?}, window (0) size: {:?}",
            super::monitor_dimensions(0),
            super::window_dimensions(0)
        );
    }
}
