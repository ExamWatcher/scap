mod audio;
// `pub(crate)` so the engine modules can reach the allocation-free
// `*_into` conversion helpers directly (`crate::frame::video::*`).
pub(crate) mod video;

pub use audio::*;
pub use video::*;

pub enum Frame {
    Audio(AudioFrame),
    Video(VideoFrame),
}
