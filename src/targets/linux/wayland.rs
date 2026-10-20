//! Wayland toplevel enumeration.
//!
//! On Wayland a client cannot see other applications' windows unless the
//! compositor advertises a protocol that exposes them. Two of those exist in the
//! wild, and everything here hangs off which one is advertised:
//!
//! - `ext-foreign-toplevel-list-v1` — the standardised, read-only one
//!   ([`Protocol::ForeignToplevelList`]).
//! - `zwlr-foreign-toplevel-management-v1` — the wlroots precursor
//!   ([`Protocol::WlrToplevel`]), shipped by sway, Hyprland, niri, labwc, ...
//!
//! Standard before legacy: [`get_all_targets`] binds the `ext` list whenever the
//! global is advertised and only falls back to the wlroots manager when it is
//! not, so a compositor offering both is enumerated through the standard one and
//! [`protocol`] reports it. For enumeration the two are interchangeable — both
//! hand out a handle per mapped toplevel and report the same two strings (title,
//! app id) — so preferring the standard one costs nothing and follows the
//! direction compositors are moving.
//!
//! Enumeration is metadata only. A desktop with neither protocol — KWin is one
//! at the time of writing — has *no* enumerable targets, and that is a state,
//! not a failure: capture still works, it just has to go through the portal
//! picker. Nothing in this module can panic, and every failure mode (no Wayland
//! socket, a compositor that hangs up mid-call, a protocol error) collapses into
//! `None` / an empty list.
//!
//! # Where the two protocols differ
//!
//! In exactly one place a caller can observe: the [`Target`] `id`.
//!
//! `ext-foreign-toplevel-list-v1` has an `identifier` event — an opaque
//! per-session string the compositor promises to keep unique and never reuse —
//! so the id is [`identifier_id`] of that string and an entry keeps the *same*
//! id when its title changes. A picker that tracks windows by id therefore works
//! across a terminal's retitled tab.
//!
//! `zwlr-foreign-toplevel-management-v1` has no identifier event at all, so the
//! wlroots path synthesises one from app id + title ([`derived_identifier`]) and
//! an entry gets a *new* id the moment its title changes. That is a limitation
//! of the older protocol, not a choice: there is nothing else to key on, and
//! hashing the title is the only way to keep two same-titled windows apart.
//!
//! Both protocols are bound through one [`Collector`] and mapped by one
//! [`targets_from`]; [`IdentifierSource`] is the single parameter that carries
//! the difference, so it is impossible for the two paths to drift apart
//! elsewhere.
//!
//! # Feature requirements
//!
//! Both bindings need features on `wayland-protocols`: `client`, plus `staging`
//! for `ext-foreign-toplevel-list-v1` — the protocol is standardised but its
//! Rust binding is still gated behind `staging` (see this crate's manifest).
//! With `wayland-enum` off, none of the Wayland crates are compiled and the
//! stubs at the bottom of this module answer `None` / empty.

use crate::targets::Target;
#[cfg(feature = "wayland-enum")]
use crate::targets::{LinuxBackend, Window};
#[cfg(feature = "wayland-enum")]
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::ObjectId,
    event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::wl_registry,
};
#[cfg(feature = "wayland-enum")]
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
#[cfg(feature = "wayland-enum")]
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

/// Which toplevel protocol was advertised by the compositor.
///
/// Part of the dispatcher's API, so the type and both variants exist in every
/// build. Without the `wayland-enum` feature nothing can produce a value (the
/// stubs below return `None`), which is all the dead-code allowance here means —
/// it is scoped to this enum, not to the module.
#[cfg_attr(not(feature = "wayland-enum"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// `ext-foreign-toplevel-list-v1`: standardised, read-only metadata.
    ForeignToplevelList,
    /// `zwlr-foreign-toplevel-management-v1`: the wlroots precursor.
    WlrToplevel,
}

/// The toplevel protocol this compositor advertises, if any.
///
/// Standard over legacy when both are advertised, matching what
/// [`get_all_targets`] binds. `None` when the compositor advertises neither
/// *or* when it cannot be asked at all (no `WAYLAND_DISPLAY`, stale socket, pure
/// X11 session) — both cases mean the same thing to a caller.
#[cfg(feature = "wayland-enum")]
pub fn protocol() -> Option<Protocol> {
    // A fresh connection every call, on purpose: compositors add and drop
    // globals at runtime (an extension host restarting mid-session), and
    // enumeration runs a handful of times in a process at most, so a cached
    // answer would be both stale and worth more than the socket it saves.
    let (conn, globals, _queue) = connect()?;
    // Compared against the interfaces the bindings themselves declare, not
    // hand-copied strings: a rename in `wayland-protocols` would otherwise leave
    // this silently reporting "no protocol" for a compositor that has one.
    let (standard, wlroots) = globals.contents().with_list(|list| {
        let advertised = |name: &str| list.iter().any(|global| global.interface == name);
        (
            advertised(ExtForeignToplevelListV1::interface().name),
            advertised(ZwlrForeignToplevelManagerV1::interface().name),
        )
    });
    drop(conn);

    if standard {
        Some(Protocol::ForeignToplevelList)
    } else if wlroots {
        Some(Protocol::WlrToplevel)
    } else {
        None
    }
}

/// The toplevel protocol this compositor advertises, if any.
///
/// Always `None`: built without the `wayland-enum` feature, so the Wayland
/// crates are not compiled and no compositor can be asked. Reporting a protocol
/// this build cannot drive would be worse than reporting nothing — callers use
/// this to decide whether an empty target list is explainable.
#[cfg(not(feature = "wayland-enum"))]
pub fn protocol() -> Option<Protocol> {
    None
}

/// Wayland-native windows, as metadata-only targets.
///
/// Empty is the normal answer: no Wayland session, no toplevel protocol, or a
/// compositor that is advertising windows but has none open. Every target
/// returned carries [`LinuxBackend::Portal`] and a `raw_handle` of `0`, because
/// a Wayland toplevel is a protocol proxy, not an address that could be handed
/// to a capture backend.
#[cfg(feature = "wayland-enum")]
pub fn get_all_targets() -> Vec<Target> {
    let Some((conn, globals, mut queue)) = connect() else {
        return Vec::new();
    };
    let qhandle = queue.handle();

    // Standard first. `GlobalList::bind` fails when the global is absent, which
    // makes it both the availability test and the bind — no separate lookup that
    // could disagree with what is actually bindable.
    if let Ok(manager) = globals.bind::<ExtForeignToplevelListV1, Collector, ()>(
        &qhandle,
        EXT_VERSION..=EXT_VERSION,
        (),
    ) {
        return collect_ext(&conn, manager, &mut queue);
    }
    if let Ok(manager) =
        globals.bind::<ZwlrForeignToplevelManagerV1, Collector, ()>(&qhandle, 1..=3, ())
    {
        return collect_wlr(&conn, manager, &mut queue);
    }
    // Neither protocol: nothing enumerable on this compositor.
    Vec::new()
}

/// Wayland-native windows, as metadata-only targets.
///
/// Always empty: built without the `wayland-enum` feature, the Wayland crates
/// are not compiled, so there is no protocol to enumerate with. Callers must
/// treat an empty list as a state (see [`protocol`]); capture itself is
/// unaffected because it goes through the portal picker either way.
#[cfg(not(feature = "wayland-enum"))]
pub fn get_all_targets() -> Vec<Target> {
    Vec::new()
}

/// Round trips attempted before giving up on a slow compositor.
///
/// Two are normally enough (bind, then the metadata burst); the third is slack.
/// The bound exists so a compositor that never emits the protocol's completion
/// signal cannot turn enumeration into a hang.
#[cfg(feature = "wayland-enum")]
const MAX_ROUNDTRIPS: usize = 3;

/// Version requested for `ext_foreign_toplevel_list_v1`.
///
/// The standard protocol has exactly one version and always will until a new
/// major one appears, so the range is a single point rather than `1..=N`.
#[cfg(feature = "wayland-enum")]
const EXT_VERSION: u32 = 1;

/// Collects through the standardised protocol.
///
/// `ext_foreign_toplevel_list_v1` is metadata-only by design: no `state`,
/// no `output_enter`/`output_leave`, no `parent`. What it does carry —
/// `identifier`, `title`, `app_id`, `done`, `closed` — is exactly what a
/// [`Target`] needs, and it is the same set the wlroots path uses, so the shared
/// [`Collector`] handles both.
#[cfg(feature = "wayland-enum")]
fn collect_ext(
    conn: &Connection,
    manager: ExtForeignToplevelListV1,
    queue: &mut EventQueue<Collector>,
) -> Vec<Target> {
    let mut collector = Collector::default();
    pump(queue, &mut collector);

    // No derivation: `ext` sends an `identifier` for every handle, so the id
    // survives a title change (see the module note).
    let targets = targets_from(&collector.metas, IdentifierSource::Protocol);

    // Cleanup before the socket closes: handles first, then the manager. Dropping
    // a proxy tells the compositor nothing, so every object is destroyed
    // explicitly. `stop` is what makes the compositor stop creating handles; the
    // spec suggests waiting for `finished` between `stop` and `destroy`, but the
    // round-trip budget above is already spent and both objects die with the
    // connection, so the extra wait would only be an unbounded pause.
    destroy_handles(&mut collector);
    manager.stop();
    manager.destroy();
    // Flush so the destructor requests are actually on the wire before `drop`.
    let _ = conn.flush();

    targets
}

/// Collects through the wlroots precursor.
#[cfg(feature = "wayland-enum")]
fn collect_wlr(
    conn: &Connection,
    manager: ZwlrForeignToplevelManagerV1,
    queue: &mut EventQueue<Collector>,
) -> Vec<Target> {
    let mut collector = Collector::default();
    pump(queue, &mut collector);

    // wlroots sends no identifier, so one is derived from app id + title and the
    // id changes with the title (see the module note).
    let targets = targets_from(&collector.metas, IdentifierSource::Derived);

    // Same teardown as the standard path, minus `destroy`: this manager defines
    // no destructor request — `stop` is its whole shutdown path, after which the
    // compositor destroys the object itself and the local proxy dies with the
    // connection.
    destroy_handles(&mut collector);
    manager.stop();
    let _ = conn.flush();

    targets
}

/// Drives the event loop until the snapshot is complete.
///
/// Toplevel metadata arrives *after* the handle that represents it, so one round
/// trip only gets the handles created before our bind. `done` is the real
/// completion signal (a burst of title/app_id/identifier events per toplevel);
/// the fixed bound is what keeps a compositor that never sends it — or ignores
/// our sync — from hanging a library call. Each round trip is answered by the
/// compositor's sync callback, so this cannot block forever, and 3 is one more
/// than the 2 a slow compositor needs in practice.
#[cfg(feature = "wayland-enum")]
fn pump(queue: &mut EventQueue<Collector>, collector: &mut Collector) {
    for _ in 0..MAX_ROUNDTRIPS {
        if queue.roundtrip(collector).is_err() {
            break;
        }
        if collector.finished || collector.all_reporting_done() {
            break;
        }
    }
}

/// Destroys every handle collected so far.
///
/// Handles are kept separately from the metadata because they are not owned by
/// it, and both protocols require an explicit destructor request per handle
/// before the manager goes away.
#[cfg(feature = "wayland-enum")]
fn destroy_handles(collector: &mut Collector) {
    for handle in std::mem::take(&mut collector.handles) {
        handle.destroy();
    }
}

/// Offset basis of FNV-1a, so [`hash`] can be started and then continued.
#[cfg(feature = "wayland-enum")]
const FNV_OFFSET_BASIS: u32 = 0x811c_9dc5;

/// FNV-1a (32-bit), continuing from `state`.
///
/// The only thing this module needs is a deterministic id from a string, which
/// FNV-1a gives in four lines of wrapping arithmetic — worth far more than a new
/// dependency on a hashing crate. It is not cryptographic and must not be: the
/// id addresses nothing, it only correlates entries between two calls.
#[cfg(feature = "wayland-enum")]
fn hash(mut state: u32, bytes: &[u8]) -> u32 {
    for byte in bytes {
        state ^= u32::from(*byte);
        state = state.wrapping_mul(0x0100_0193);
    }
    state
}

/// Deterministic 32-bit id for a toplevel identifier.
///
/// Used verbatim for an `ext` identifier, and for the synthesized one on the
/// wlroots path — the id a caller sees is always a hash of whatever string
/// [`ToplevelMeta::identifier`] holds.
#[cfg(feature = "wayland-enum")]
fn identifier_id(identifier: &str) -> u32 {
    hash(FNV_OFFSET_BASIS, identifier.as_bytes())
}

/// Identifier synthesized for a toplevel the protocol gave none for.
///
/// `zwlr_foreign_toplevel_management_v1` has no identifier event, so the wlroots
/// path derives one from app id + title. The unit separator keeps
/// `("a", "bc")` and `("ab", "c")` apart, which plain concatenation would not.
#[cfg(feature = "wayland-enum")]
fn derived_identifier(app_id: &str, title: &str) -> String {
    format!("{app_id}\u{1f}{title}")
}

/// The title to report for a toplevel, falling back to its app id.
///
/// `None` when both are empty: an entry with neither a title nor an app id is
/// indistinguishable from every other nameless entry, so listing it would only
/// add an unpickable row to a picker.
#[cfg(feature = "wayland-enum")]
fn report_title(title: &str, app_id: &str) -> Option<String> {
    if !title.trim().is_empty() {
        return Some(title.to_owned());
    }
    if !app_id.trim().is_empty() {
        return Some(app_id.to_owned());
    }
    None
}

/// Metadata for one toplevel, as collected from protocol events.
///
/// Protocol-agnostic: both protocols report the same few strings and both mark a
/// burst of property events complete with `done`, so collection is shared and the
/// mapping to [`Target`] is a pure function of this struct — which is what makes
/// it testable without a compositor.
#[cfg(feature = "wayland-enum")]
#[derive(Debug, Default, Clone)]
struct ToplevelMeta {
    /// Stable per-session identifier: sent by `ext`, synthesized on wlroots
    /// (empty until [`ToplevelMeta::adopt_derived_identifier`] runs).
    identifier: String,
    title: String,
    app_id: String,
    /// The protocol's `done`: the initial property burst is complete.
    done: bool,
    /// The protocol's `closed`: the toplevel is gone.
    closed: bool,
}

#[cfg(feature = "wayland-enum")]
impl ToplevelMeta {
    /// Fills in an identifier for a protocol that does not supply one.
    fn adopt_derived_identifier(&mut self) {
        if self.identifier.is_empty() {
            self.identifier = derived_identifier(&self.app_id, &self.title);
        }
    }
}

/// Where a toplevel's identifier comes from, as decided by its protocol.
///
/// This is the only semantic difference between the two paths, so it is passed
/// to [`targets_from`] explicitly rather than inferred — the mapping is then one
/// function with one documented branch instead of two that can drift.
#[cfg(feature = "wayland-enum")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentifierSource {
    /// The protocol sent an `identifier` event; hash it as-is. Only
    /// `ext-foreign-toplevel-list-v1` does, and its contents are independent of
    /// the title, so the id survives a retitle.
    Protocol,
    /// The protocol has no identifier event (`zwlr-...`), so synthesize one from
    /// app id + title. A retitle yields a different id.
    Derived,
}

/// Maps collected metadata to targets.
///
/// Closed toplevels and nameless entries are dropped; the rest are sorted by
/// title (then id, so two windows with the same title keep a deterministic order
/// instead of the compositor's arrival order) so repeated calls agree.
///
/// `source` decides what the `id` is a function of, which is the one thing that
/// differs between the two protocols — see [`IdentifierSource`]. A conformant
/// `ext` compositor always sends an identifier, so [`IdentifierSource::Protocol`]
/// leaves it untouched even when it is empty; only [`IdentifierSource::Derived`]
/// writes one.
#[cfg(feature = "wayland-enum")]
fn targets_from(metas: &[ToplevelMeta], source: IdentifierSource) -> Vec<Target> {
    let mut metas = metas.to_vec();
    if matches!(source, IdentifierSource::Derived) {
        for meta in &mut metas {
            meta.adopt_derived_identifier();
        }
    }

    let mut windows: Vec<Window> = metas
        .iter()
        .filter(|meta| !meta.closed)
        .filter_map(|meta| {
            Some(Window {
                id: identifier_id(&meta.identifier),
                title: report_title(&meta.title, &meta.app_id)?,
                // A Wayland toplevel is a protocol proxy, not a handle: there is
                // nothing here a capture backend could be pointed at. Capture
                // means the portal picker, hence the portal backend and a null
                // handle that can never be mistaken for addressable.
                raw_handle: 0,
                backend: LinuxBackend::Portal,
            })
        })
        .collect();
    windows.sort_by(|a, b| a.title.cmp(&b.title).then(a.id.cmp(&b.id)));
    windows.into_iter().map(Target::Window).collect()
}

/// Connects to the session's compositor and reads its global list.
///
/// `None` for every way this can fail — unset or stale `WAYLAND_DISPLAY`, a
/// compositor that refuses the connection, a protocol error while reading the
/// globals. Under a pure X11 session that is the expected answer, not an error.
#[cfg(feature = "wayland-enum")]
fn connect() -> Option<(Connection, GlobalList, EventQueue<Collector>)> {
    let conn = Connection::connect_to_env().ok()?;
    let (globals, queue) = registry_queue_init::<Collector>(&conn).ok()?;
    Some((conn, globals, queue))
}

/// A toplevel handle proxy, whichever protocol it came from.
///
/// Both protocols hand out a handle object per mapped toplevel and both define
/// `destroy` on it; wrapping them lets [`Collector`] keep a single ordered list
/// of handles alongside a single list of metadata, so neither dispatch
/// implementation needs to know about the other.
#[cfg(feature = "wayland-enum")]
enum Handle {
    /// `ext_foreign_toplevel_handle_v1`.
    Ext(ExtForeignToplevelHandleV1),
    /// `zwlr_foreign_toplevel_handle_v1`.
    Wlr(ZwlrForeignToplevelHandleV1),
}

#[cfg(feature = "wayland-enum")]
impl Handle {
    /// The object id, used to find the metadata slot for an incoming event.
    fn object_id(&self) -> ObjectId {
        match self {
            Handle::Ext(handle) => handle.id(),
            Handle::Wlr(handle) => handle.id(),
        }
    }

    /// Asks the compositor to destroy the object; dropping the proxy would not.
    /// Both interfaces spell this request `destroy`, with no arguments.
    fn destroy(&self) {
        match self {
            Handle::Ext(handle) => handle.destroy(),
            Handle::Wlr(handle) => handle.destroy(),
        }
    }
}

/// Event-loop state for one enumeration call.
#[cfg(feature = "wayland-enum")]
#[derive(Default)]
struct Collector {
    /// Handle proxies in arrival order, kept so they can be destroyed after
    /// collection (they are not owned by the metadata).
    handles: Vec<Handle>,
    /// Metadata for the handle at the same index.
    metas: Vec<ToplevelMeta>,
    /// The manager reported `finished`: there is nothing more to wait for.
    finished: bool,
}

#[cfg(feature = "wayland-enum")]
impl Collector {
    /// Records a newly created toplevel handle.
    ///
    /// Metadata follows in later events for this handle; the slot exists now so
    /// those events have somewhere to land even if they are already queued behind
    /// this one.
    fn push(&mut self, handle: Handle) {
        self.handles.push(handle);
        self.metas.push(ToplevelMeta::default());
    }

    /// Whether every known toplevel has completed its initial property burst.
    ///
    /// Vacuously true with no toplevels, which is the correct stop condition:
    /// the round trip that produced zero handles already proves the desktop has
    /// none (the compositor answers after the bind, in order).
    fn all_reporting_done(&self) -> bool {
        self.metas.iter().all(|meta| meta.done)
    }

    /// Metadata for the handle with this object id.
    ///
    /// Matched by id rather than by index because the user data handed to
    /// [`Dispatch::event_created_child`] is fixed per interface — it cannot know
    /// which slot the next handle will occupy — and a list of a few dozen
    /// toplevels makes the linear scan free. Ids are unique across the whole
    /// connection, so one list serves both protocols.
    fn meta_mut(&mut self, proxy_id: ObjectId) -> Option<&mut ToplevelMeta> {
        let index = self
            .handles
            .iter()
            .position(|handle| handle.object_id() == proxy_id)?;
        self.metas.get_mut(index)
    }
}

/// The registry: only needed so the global list can be built and questioned.
#[cfg(feature = "wayland-enum")]
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Collector {
    fn event(
        _state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        // A global appearing or disappearing mid-call is ignored: this call is a
        // snapshot, and a protocol that only shows up now is picked up by the
        // next call (nothing is cached between calls) rather than by rebinding
        // from inside an event handler.
    }
}

#[cfg(feature = "wayland-enum")]
impl Dispatch<ExtForeignToplevelListV1, ()> for Collector {
    fn event(
        state: &mut Self,
        _proxy: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                state.push(Handle::Ext(toplevel));
            }
            // The compositor is done sending `toplevel` events; whatever arrived
            // is the whole list.
            ext_foreign_toplevel_list_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(Collector, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

#[cfg(feature = "wayland-enum")]
impl Dispatch<ExtForeignToplevelHandleV1, ()> for Collector {
    fn event(
        state: &mut Self,
        proxy: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            // Sent once, right after the handle is created, and never again: it
            // is the stable name the `Target` id is built from.
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.identifier = identifier;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.title = title;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.app_id = app_id;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Done => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.done = true;
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.closed = true;
                    // Nothing else can arrive for a closed toplevel; treat it as
                    // complete so a vanished window does not cost a round trip.
                    meta.done = true;
                }
            }
            // The interface has no other events today; the arm keeps a future
            // protocol version from breaking the build.
            _ => {}
        }
    }
}

#[cfg(feature = "wayland-enum")]
impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Collector {
    fn event(
        state: &mut Self,
        _proxy: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } => {
                state.push(Handle::Wlr(toplevel));
            }
            zwlr_foreign_toplevel_manager_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    event_created_child!(Collector, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

#[cfg(feature = "wayland-enum")]
impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Collector {
    fn event(
        state: &mut Self,
        proxy: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.title = title;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.app_id = app_id;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.done = true;
                }
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                if let Some(meta) = state.meta_mut(proxy.id()) {
                    meta.closed = true;
                    // Nothing else can arrive for a closed toplevel; treat it as
                    // complete so a vanished window does not cost a round trip.
                    meta.done = true;
                }
            }
            // `state`, `output_enter`/`output_leave` and `parent` describe
            // geometry and stacking, none of which a `Target` carries.
            _ => {}
        }
    }
}

#[cfg(all(test, feature = "wayland-enum"))]
mod tests {
    use super::*;

    /// Metadata with no events applied yet.
    fn meta(identifier: &str, title: &str, app_id: &str) -> ToplevelMeta {
        ToplevelMeta {
            identifier: identifier.to_owned(),
            title: title.to_owned(),
            app_id: app_id.to_owned(),
            ..ToplevelMeta::default()
        }
    }

    fn titles(targets: &[Target]) -> Vec<String> {
        targets
            .iter()
            .map(|target| match target {
                Target::Window(window) => window.title.clone(),
                Target::Display(display) => display.title.clone(),
            })
            .collect()
    }

    fn ids(targets: &[Target]) -> Vec<u32> {
        targets
            .iter()
            .filter_map(|target| match target {
                Target::Window(window) => Some(window.id),
                Target::Display(_) => None,
            })
            .collect()
    }

    /// The id exists only to correlate entries between calls, so it has to be
    /// reproducible — a random or address-derived value would defeat it.
    #[test]
    fn identifier_hash_is_deterministic_and_distinguishing() {
        assert_eq!(
            identifier_id("org.mozilla.firefox"),
            identifier_id("org.mozilla.firefox")
        );
        assert_ne!(
            identifier_id("org.mozilla.firefox"),
            identifier_id("org.mozilla.firefox2")
        );
        assert_ne!(identifier_id(""), identifier_id("a"));
        // FNV-1a's published vectors, so a refactor cannot quietly swap the
        // hash for something with different distribution.
        assert_eq!(identifier_id(""), 0x811c_9dc5);
        assert_eq!(identifier_id("a"), 0xe40c_292c);
        assert_eq!(identifier_id("foobar"), 0xbf9c_f968);
    }

    /// The wlroots path has no identifier of its own, so its derived one must at
    /// least not conflate the two strings it is built from.
    #[test]
    fn derived_identifier_keeps_its_parts_apart() {
        assert_ne!(
            identifier_id(&derived_identifier("a", "bc")),
            identifier_id(&derived_identifier("ab", "c")),
        );
        assert_eq!(
            identifier_id(&derived_identifier("kitty", "~")),
            identifier_id(&derived_identifier("kitty", "~")),
        );
        let mut empty = ToplevelMeta::default();
        empty.adopt_derived_identifier();
        // An entry the protocol said nothing about still gets a usable id; it is
        // the title/app_id filter that keeps it out of the list, not the id.
        assert_eq!(empty.identifier, derived_identifier("", ""));
        // A protocol-supplied identifier is never overwritten.
        let mut supplied = meta("ext-42", "Terminal", "kitty");
        supplied.adopt_derived_identifier();
        assert_eq!(supplied.identifier, "ext-42");
    }

    /// The one observable difference between the two protocols: an `ext`
    /// identifier is independent of the title, a wlroots one is derived from it.
    /// A caller tracking an entry by `id` therefore survives a retitle on `ext`
    /// and does not on wlroots.
    #[test]
    fn only_wlr_ids_change_when_a_title_does() {
        let before = [meta("ext-7", "Terminal", "kitty")];
        let after = [meta("ext-7", "Terminal — make", "kitty")];
        assert_eq!(
            ids(&targets_from(&before, IdentifierSource::Protocol)),
            ids(&targets_from(&after, IdentifierSource::Protocol)),
            "an ext identifier must not depend on the title"
        );
        // Same id means the title really did change and the entry is still the
        // same one, rather than both being dropped.
        assert_eq!(
            titles(&targets_from(&after, IdentifierSource::Protocol)),
            ["Terminal — make"]
        );

        // wlroots passes no identifier (empty), so the id comes from
        // app_id + title and moves with the title.
        let before = [meta("", "Terminal", "kitty")];
        let after = [meta("", "Terminal — make", "kitty")];
        let wlr_before = ids(&targets_from(&before, IdentifierSource::Derived));
        let wlr_after = ids(&targets_from(&after, IdentifierSource::Derived));
        assert_eq!(wlr_before.len(), 1);
        assert_eq!(wlr_after.len(), 1);
        assert_ne!(
            wlr_before, wlr_after,
            "a title-derived id has to move with the title"
        );
        // ...and the derived id is exactly the hash of the parts, so the wlroots
        // path is not silently falling back to the ext behaviour.
        assert_eq!(
            wlr_before,
            [identifier_id(&derived_identifier("kitty", "Terminal"))]
        );
        assert_eq!(
            wlr_after,
            [identifier_id(&derived_identifier(
                "kitty",
                "Terminal — make"
            ))]
        );

        // A retitle that leaves app_id + title identical (only possible if the
        // compositor re-sends the same values) keeps the id on both paths.
        assert_eq!(
            ids(&targets_from(&before, IdentifierSource::Derived)),
            ids(&targets_from(&before, IdentifierSource::Derived))
        );
    }

    /// `ext` never derives: an identifier that is already set is hashed as-is,
    /// and a title-only difference must not enter the id.
    #[test]
    fn protocol_source_ignores_title_and_app_id() {
        let metas = [meta("ext-1", "A", "app-a"), meta("ext-1", "B", "app-b")];
        // Two entries sharing an identifier share an id: identical by contract,
        // and the sort breaks the tie deterministically.
        let ids = ids(&targets_from(&metas, IdentifierSource::Protocol));
        assert_eq!(ids, [identifier_id("ext-1"), identifier_id("ext-1")]);
        assert_ne!(
            identifier_id("ext-1"),
            identifier_id(&derived_identifier("app-a", "A"))
        );
    }

    /// A title is what a picker shows; the app id is only a stand-in for it.
    #[test]
    fn title_falls_back_to_app_id() {
        assert_eq!(
            report_title("Terminal", "kitty").as_deref(),
            Some("Terminal")
        );
        assert_eq!(report_title("", "kitty").as_deref(), Some("kitty"));
        // Whitespace-only is as useless as absent.
        assert_eq!(report_title("   ", "kitty").as_deref(), Some("kitty"));
        assert_eq!(report_title("", ""), None);
        assert_eq!(report_title(" \t ", " "), None);
    }

    /// Unnameable and closed entries would be unpickable rows, and `Portal`
    /// entries must never look addressable.
    #[test]
    fn mapping_filters_and_marks_targets() {
        let metas = [
            meta("id-1", "Terminal", "kitty"),
            meta("id-2", "", ""),
            meta("id-3", "Editor", "code"),
            ToplevelMeta {
                closed: true,
                ..meta("id-4", "Closed", "gone")
            },
        ];
        let targets = targets_from(&metas, IdentifierSource::Protocol);
        assert_eq!(titles(&targets), ["Editor", "Terminal"]);
        for target in &targets {
            match target {
                Target::Window(window) => {
                    assert_eq!(window.raw_handle, 0);
                    assert_eq!(window.backend, LinuxBackend::Portal);
                }
                // Display enumeration is X11-only: Wayland has no portable
                // monitor list either.
                Target::Display(_) => panic!("Wayland enumeration produced a display"),
            }
        }
        // A closed toplevel is not reported even when it has a title.
        assert!(!titles(&targets).iter().any(|title| title == "Closed"));
        // Filters behave the same on the wlroots path.
        assert_eq!(
            titles(&targets_from(&metas, IdentifierSource::Derived)),
            ["Editor", "Terminal"]
        );
    }

    /// Two calls against an unchanged desktop must produce the same list, in the
    /// same order — the compositor's arrival order is not that order.
    #[test]
    fn sorting_is_stable_and_title_major() {
        let forwards = [
            meta("id-1", "b", "app"),
            meta("id-2", "a", "app"),
            meta("id-3", "B", "app"),
            meta("id-4", "a", "app"),
        ];
        let backwards: Vec<ToplevelMeta> = forwards.iter().rev().cloned().collect();

        let first = targets_from(&forwards, IdentifierSource::Protocol);
        assert_eq!(titles(&first), ["B", "a", "a", "b"]);
        assert_eq!(
            titles(&targets_from(&backwards, IdentifierSource::Protocol)),
            titles(&first)
        );

        // Same-title entries are ordered by id, so their order cannot depend on
        // the compositor happened to emit first.
        assert_eq!(
            ids(&targets_from(&backwards, IdentifierSource::Protocol)),
            ids(&first)
        );
    }

    /// The one test that needs a real compositor: prints what this session
    /// offers, and pins the contract that no protocol means no targets.
    #[test]
    #[ignore = "needs a Wayland compositor advertising a toplevel protocol"]
    fn enumerate_live() {
        let protocol = protocol();
        // Named after the interface, because that is what a session log is read
        // for: whether the standard protocol, the wlroots one, or neither is in
        // play decides how the empty/non-empty target list is to be read.
        let label = match protocol {
            Some(Protocol::ForeignToplevelList) => "ext",
            Some(Protocol::WlrToplevel) => "wlr",
            None => "none",
        };
        println!("protocol: {label}");

        let targets = get_all_targets();
        println!("wayland targets: {}", targets.len());
        for target in &targets {
            println!("  {target:?}");
        }

        let enumeration = crate::targets::enumeration();
        println!("enumeration: {enumeration:?}");

        // Which protocol was reported decides which collection path ran, so the
        // reported protocol and the reported list cannot disagree.
        match protocol {
            Some(Protocol::ForeignToplevelList) => {
                println!("collection: ext-foreign-toplevel-list-v1")
            }
            Some(Protocol::WlrToplevel) => {
                println!("collection: zwlr-foreign-toplevel-management-v1")
            }
            None => println!("collection: none available"),
        }

        if protocol.is_none() {
            // No protocol to drive: the list must be empty rather than stale,
            // and the session must be reported as portal-only or X11-only.
            assert!(
                targets.is_empty(),
                "targets without a protocol: {targets:?}"
            );
        }
        for target in &targets {
            match target {
                Target::Window(window) => {
                    assert_eq!(window.raw_handle, 0);
                    assert_eq!(window.backend, LinuxBackend::Portal);
                }
                Target::Display(_) => panic!("Wayland enumeration produced a display"),
            }
        }
    }
}
