use cidre::{arc, cm, sc};
use std::sync::mpsc;

use crate::capturer::RawCapturer;

impl RawCapturer<'_> {
    pub fn get_next_sample_buffer(
        &self,
    ) -> Result<(arc::R<cm::SampleBuf>, sc::stream::OutputType), mpsc::RecvError> {
        use std::time::Duration;

        let capturer = &self.capturer;

        loop {
            if !capturer.running.load(std::sync::atomic::Ordering::Acquire)
                || capturer.engine.has_stopped_with_error()
            {
                return Err(mpsc::RecvError);
            }

            return match capturer.rx.recv_timeout(Duration::from_millis(10)) {
                Ok(v) => Ok(v),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(mpsc::RecvError),
            };
        }
    }
}
