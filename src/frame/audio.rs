use std::time::SystemTime;

pub struct AudioFrame {
    format: AudioFormat,
    channels: u16,
    is_planar: bool,
    data: Vec<u8>,
    sample_count: usize,
    rate: u32,
    timestamp: SystemTime,
}

impl AudioFrame {
    // Constructed only by the Windows (WASAPI/cpal) and macOS (ScreenCaptureKit)
    // audio paths; on Linux nothing produces an AudioFrame yet, so the whole
    // constructor is dead code there rather than a portability bug.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub(crate) fn new(
        format: AudioFormat,
        channels: u16,
        is_planar: bool,
        data: Vec<u8>,
        sample_count: usize,
        rate: u32,
        timestamp: SystemTime,
    ) -> Self {
        assert!(data.len() >= sample_count * format.sample_size() * channels as usize);

        Self {
            format,
            channels,
            is_planar,
            data,
            sample_count,
            rate,
            timestamp,
        }
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn planes(&self) -> u16 {
        if self.is_planar { self.channels } else { 1 }
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn is_planar(&self) -> bool {
        self.is_planar
    }

    pub fn raw_data(&self) -> &[u8] {
        &self.data
    }

    pub fn sample_count(&self) -> usize {
        self.sample_count
    }

    pub fn time(&self) -> SystemTime {
        self.timestamp
    }

    pub fn plane_data(&self, plane: usize) -> &[u8] {
        if !self.is_planar {
            &self.data
        } else {
            let plane_size = self.sample_count * self.format.sample_size();
            let base = plane * plane_size;
            &self.data[base..base + plane_size]
        }
    }
}

#[non_exhaustive]
#[derive(Debug, Clone, Copy)]
pub enum AudioFormat {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F32,
    F64,
}

impl AudioFormat {
    pub fn sample_size(&self) -> usize {
        match self {
            Self::I8 => std::mem::size_of::<i8>(),
            Self::I16 => std::mem::size_of::<i16>(),
            Self::I32 => std::mem::size_of::<i32>(),
            Self::I64 => std::mem::size_of::<i64>(),
            Self::U8 => std::mem::size_of::<u8>(),
            Self::U16 => std::mem::size_of::<u16>(),
            Self::U32 => std::mem::size_of::<u32>(),
            Self::U64 => std::mem::size_of::<u64>(),
            Self::F32 => std::mem::size_of::<f32>(),
            Self::F64 => std::mem::size_of::<f64>(),
            // v => panic!("Sample format {v:?} not supported"),
        }
    }
}

#[cfg(windows)]
impl From<cpal::SampleFormat> for AudioFormat {
    fn from(value: cpal::SampleFormat) -> Self {
        match value {
            cpal::SampleFormat::F32 => Self::F32,
            cpal::SampleFormat::F64 => Self::F64,
            cpal::SampleFormat::I8 => Self::I8,
            cpal::SampleFormat::I16 => Self::I16,
            cpal::SampleFormat::I32 => Self::I32,
            cpal::SampleFormat::I64 => Self::I64,
            cpal::SampleFormat::U8 => Self::U8,
            cpal::SampleFormat::U16 => Self::U16,
            cpal::SampleFormat::U32 => Self::U32,
            cpal::SampleFormat::U64 => Self::U64,
            _ => panic!("sample format {value:?} not supported"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(format: AudioFormat, channels: u16, planar: bool, samples: usize) -> AudioFrame {
        let len = samples * format.sample_size() * channels as usize;
        let data = (0..len).map(|byte| byte as u8).collect();
        AudioFrame::new(
            format,
            channels,
            planar,
            data,
            samples,
            48_000,
            SystemTime::UNIX_EPOCH,
        )
    }

    #[test]
    fn each_format_has_its_own_sample_size() {
        let sizes = [
            (AudioFormat::I8, 1),
            (AudioFormat::U8, 1),
            (AudioFormat::I16, 2),
            (AudioFormat::U16, 2),
            (AudioFormat::I32, 4),
            (AudioFormat::U32, 4),
            (AudioFormat::F32, 4),
            (AudioFormat::I64, 8),
            (AudioFormat::U64, 8),
            (AudioFormat::F64, 8),
        ];
        for (format, size) in sizes {
            assert_eq!(format.sample_size(), size, "{format:?}");
        }
    }

    #[test]
    fn a_frame_reports_what_it_was_built_with() {
        let audio = frame(AudioFormat::I16, 2, false, 3);
        assert_eq!(audio.channels(), 2);
        assert_eq!(audio.rate(), 48_000);
        assert!(!audio.is_planar());
        assert_eq!(audio.sample_count(), 3);
        assert_eq!(audio.raw_data(), (0..12).collect::<Vec<u8>>().as_slice());
        assert_eq!(audio.time(), SystemTime::UNIX_EPOCH);
    }

    #[test]
    fn interleaved_audio_is_one_plane_holding_everything() {
        let audio = frame(AudioFormat::I16, 2, false, 3);
        assert_eq!(audio.planes(), 1);
        assert_eq!(audio.plane_data(0), audio.raw_data());
    }

    #[test]
    fn planar_audio_has_one_plane_per_channel() {
        let audio = frame(AudioFormat::I16, 3, true, 3);
        assert!(audio.is_planar());
        assert_eq!(audio.planes(), 3);
        // Each plane is sample_count * sample_size = 6 bytes, back to back.
        assert_eq!(audio.plane_data(0), &[0, 1, 2, 3, 4, 5]);
        assert_eq!(audio.plane_data(1), &[6, 7, 8, 9, 10, 11]);
        assert_eq!(audio.plane_data(2), &[12, 13, 14, 15, 16, 17]);
    }

    #[test]
    #[should_panic(expected = "data.len() >=")]
    fn data_shorter_than_the_declared_samples_is_rejected() {
        AudioFrame::new(
            AudioFormat::I16,
            2,
            false,
            vec![0; 11],
            3,
            48_000,
            SystemTime::UNIX_EPOCH,
        );
    }
}
