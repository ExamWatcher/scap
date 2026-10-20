use windows_capture::graphics_capture_api::GraphicsCaptureApi;

/// Windows exposes no per-process screen-capture grant to query.
///
/// A normal desktop application may always read the screen; the only gates are
/// enforced per window at capture time (DRM/protected content, elevated windows
/// via UIPI), so there is nothing a pre-flight check could observe.
pub fn has_permission() -> bool {
    true
}

/// Same reasoning as `has_permission`: there is no consent dialog to run, so
/// reporting `false` would only invent a failure the OS does not have.
pub fn request_permission() -> bool {
    true
}

pub fn is_supported() -> bool {
    // A capability *probe* must never be able to crash the host process: if
    // `GraphicsCaptureApi` cannot even answer the question, the honest reading is
    // "this Windows build cannot do it", not a panic at startup.
    GraphicsCaptureApi::is_supported().unwrap_or(false)
}
