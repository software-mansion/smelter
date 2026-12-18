use crate::stats::{
    input::{audio_mixer::AudioMixerInputStatsState, media::InputMediaStatsState},
    input_reports::{
        EncodedDataInputAudioTrackStatsReport, EncodedDataInputStatsReport,
        EncodedDataInputVideoTrackStatsReport,
    },
};

#[derive(Debug)]
pub struct EncodedDataInputState {
    pub media: InputMediaStatsState,
    pub audio_mixer: AudioMixerInputStatsState,
}

impl EncodedDataInputState {
    pub fn new() -> Self {
        Self {
            media: InputMediaStatsState::new(),
            audio_mixer: AudioMixerInputStatsState::new(),
        }
    }

    pub fn report(&mut self) -> EncodedDataInputStatsReport {
        let has_audio = self.media.audio.received_any() || self.audio_mixer.received_any();
        EncodedDataInputStatsReport {
            video: self
                .media
                .video
                .received_any()
                .then(|| EncodedDataInputVideoTrackStatsReport {
                    bitrate_1_second: self.media.video.bitrate_1_second(),
                    bitrate_1_minute: self.media.video.bitrate_1_minute(),
                }),
            audio: has_audio.then(|| EncodedDataInputAudioTrackStatsReport {
                bitrate_1_second: self.media.audio.bitrate_1_second(),
                bitrate_1_minute: self.media.audio.bitrate_1_minute(),
                mixer: self.audio_mixer.report(),
            }),
        }
    }
}
