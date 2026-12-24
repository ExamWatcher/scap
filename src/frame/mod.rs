mod audio;
// `pub(crate)` so the engine modules can reach the allocation-free
// `*_into` / `*_in_place` conversion helpers directly (`crate::frame::video::*`).
pub(crate) mod video;
mod video_simd;

pub use audio::*;
pub use video::*;

pub enum Frame {
    Audio(AudioFrame),
    Video(VideoFrame),
}
