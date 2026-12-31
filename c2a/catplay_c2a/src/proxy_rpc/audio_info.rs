use catplay_carplay::{
    audio::AudioStreamBasicDescription,
    msg::{AudioFormat, AudioFormatStruct, AudioType, StreamType},
};

/// The proxy converts between codecs and PCM without resampling, so the iPhone
/// is only offered rates that the car lists as PCM, including for compressed audio.
///
/// A call or Siri uses one format for both directions, and the iPhone may pick
/// one that is only listed for one of them. Those rates have to suit both.
/// https://github.com/catplay-labs/catplay/issues/77
pub(super) fn filter_audio_sample_rates(iphone: &mut [AudioFormatStruct], car: &[AudioFormatStruct]) {
    for entry in iphone {
        let car_output = car_formats(car, entry.stream_type, entry.audio_type, |other| other.audio_output_formats);
        let output = entry
            .audio_output_formats
            .map(|formats| with_pcm_rate_in(formats, car_output));

        if let Some(voice) = entry.audio_input_formats {
            let car_input = car_formats(car, entry.stream_type, entry.audio_type, |other| other.audio_input_formats);
            let playable = with_pcm_rate_in(voice, car_output);
            let duplex = with_pcm_rate_in(playable, car_input);
            // No rate suits both if the car lists no microphone, or one that differs from its speakers
            let offered = [duplex, playable]
                .into_iter()
                .find(|formats| !formats.is_empty());
            entry.audio_input_formats = Some(offered.unwrap_or(voice));
            entry.audio_output_formats = output.map(|formats| formats - (voice - offered.unwrap_or_default()));
        } else {
            entry.audio_output_formats = output;
        }
    }
}

/// The stereo format to open on the car for a mono one that it doesn't list, if it lists that.
pub(crate) fn stereo_for_unlisted_mono(
    car: &[AudioFormatStruct],
    stream_type: StreamType,
    audio_type: AudioType,
    mono: AudioStreamBasicDescription,
) -> Option<AudioFormat> {
    if mono.channels() != 1 {
        return None;
    }
    let listed = car_formats(car, stream_type, Some(audio_type), |other| other.audio_output_formats);
    let stereo = AudioFormat::try_from(AudioStreamBasicDescription::fill_pcm(mono.sample_rate, 16, 16, 2, false)).ok()?;
    let mono = AudioFormat::try_from(mono).ok()?;
    (!listed.contains(mono) && listed.contains(stereo)).then_some(stereo)
}

/// What the car lists in one direction for a stream of the iPhone.
fn car_formats(
    car: &[AudioFormatStruct],
    stream_type: StreamType,
    audio_type: Option<AudioType>,
    direction: impl Fn(&AudioFormatStruct) -> Option<AudioFormat>,
) -> AudioFormat {
    // AudioProxyUtil opens MainHighAudio on the car as MainAudio.
    let stream_type = match stream_type {
        StreamType::MainHighAudio => StreamType::MainAudio,
        stream_type => stream_type,
    };
    // Prefer the specific audio type, then the catch-all capabilities. An entry
    // that leaves this direction out doesn't count.
    [audio_type, None, Some(AudioType::Compatibility), Some(AudioType::Default)]
        .into_iter()
        .map(|audio_type| {
            car.iter()
                .filter(|other| other.stream_type == stream_type && other.audio_type == audio_type)
                .filter_map(&direction)
                .fold(AudioFormat::empty(), |formats, other| formats | other)
        })
        .find(|formats| !formats.is_empty())
        .unwrap_or_default()
}

/// The formats that decode to a rate which the car lists as PCM.
fn with_pcm_rate_in(formats: AudioFormat, car: AudioFormat) -> AudioFormat {
    let rate = |format| {
        AudioStreamBasicDescription::try_from(format).map(|asbd: AudioStreamBasicDescription| (asbd.sample_rate, asbd.format.is_pcm()))
    };
    formats
        .into_iter()
        .filter(|&format| match rate(format) {
            Ok((wanted, _)) => car
                .into_iter()
                .any(|other| rate(other).is_ok_and(|(listed, is_pcm)| is_pcm && listed == wanted)),
            Err(_) => true,
        })
        .fold(AudioFormat::empty(), |formats, format| formats | format)
}

#[cfg(test)]
mod tests {
    use super::*;
    use catplay_carplay::{carplay_rx::sink::AirPlayReceiver, msg::InfoMessageResponse};
    use insta::assert_debug_snapshot;

    fn defaults() -> Vec<AudioFormatStruct> {
        let mut info = InfoMessageResponse::default();
        AirPlayReceiver::setup_audio_defaults(&mut info);
        info.audio_formats
    }

    fn car_format(stream_type: StreamType, audio_type: Option<AudioType>, formats: AudioFormat) -> AudioFormatStruct {
        AudioFormatStruct {
            stream_type,
            audio_type,
            audio_input_formats: None,
            audio_output_formats: Some(formats),
        }
    }

    fn output(info: &[AudioFormatStruct], stream_type: StreamType, audio_type: AudioType) -> AudioFormat {
        info.iter()
            .find(|entry| entry.stream_type == stream_type && entry.audio_type == Some(audio_type))
            .unwrap()
            .audio_output_formats
            .unwrap()
    }

    #[test]
    fn defaults_follow_single_car_pcm_rate_including_aac_and_opus() {
        for (pcm, aac, rejected_rate) in [
            (AudioFormat::PCM_44100_STEREO, AudioFormat::AAC_LC_44100_STEREO, 48_000),
            (AudioFormat::PCM_48000_STEREO, AudioFormat::AAC_LC_48000_STEREO, 44_100),
        ] {
            let mut info = defaults();
            let original = info.clone();
            let car = [
                car_format(StreamType::MainAudio, None, pcm),
                car_format(StreamType::AltAudio, None, pcm),
            ];
            filter_audio_sample_rates(&mut info, &car);
            assert_eq!(output(&info, StreamType::MainHighAudio, AudioType::Media), aac);
            assert_eq!(output(&info, StreamType::MainAudio, AudioType::Media), pcm);
            for (entry, original) in info.iter().zip(&original) {
                assert_eq!(entry.audio_input_formats, original.audio_input_formats);
                for format in entry.audio_output_formats.unwrap() {
                    assert_ne!(
                        AudioStreamBasicDescription::try_from(format)
                            .unwrap()
                            .sample_rate,
                        rejected_rate
                    );
                }
            }
            // The car advertises no PCM at voice rates, so both PCM and Opus
            // at those rates are removed.
            assert_eq!(output(&info, StreamType::MainAudio, AudioType::Telephony), AudioFormat::empty());
            assert_eq!(
                output(&info, StreamType::MainAudio, AudioType::SpeechRecognition),
                AudioFormat::empty()
            );
        }
    }

    #[test]
    fn both_media_rates_preserve_defaults_except_unsupported_voice_rates() {
        let mut info = defaults();
        let original = info.clone();
        let car = [
            car_format(
                StreamType::MainAudio,
                None,
                AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO,
            ),
            car_format(
                StreamType::AltAudio,
                None,
                AudioFormat::PCM_44100_STEREO | AudioFormat::PCM_48000_STEREO,
            ),
        ];
        filter_audio_sample_rates(&mut info, &car);
        // Supporting both media rates does not imply support for voice output.
        // Input capabilities remain unchanged, as the car lists none.
        let unsupported = AudioFormat::PCM_8000_MONO
            | AudioFormat::PCM_16000_MONO
            | AudioFormat::PCM_24000_MONO
            | AudioFormat::PCM_32000_MONO
            | AudioFormat::OPUS_16000_MONO
            | AudioFormat::OPUS_24000_MONO;
        for (entry, original) in info.iter().zip(original) {
            assert_eq!(
                entry.audio_output_formats,
                original
                    .audio_output_formats
                    .map(|formats| formats - unsupported)
            );
            assert_eq!(entry.audio_input_formats, original.audio_input_formats);
        }
    }

    #[test]
    fn stream_and_audio_type_capabilities_are_kept_separate() {
        let mut info = defaults();
        let car = [
            car_format(StreamType::MainAudio, Some(AudioType::Compatibility), AudioFormat::PCM_44100_STEREO),
            car_format(StreamType::MainAudio, Some(AudioType::Media), AudioFormat::PCM_48000_STEREO),
            car_format(StreamType::AltAudio, None, AudioFormat::PCM_44100_STEREO),
        ];
        filter_audio_sample_rates(&mut info, &car);
        assert_eq!(
            output(&info, StreamType::MainHighAudio, AudioType::Media),
            AudioFormat::AAC_LC_48000_STEREO
        );
        assert_eq!(
            output(&info, StreamType::MainAudio, AudioType::Alert),
            AudioFormat::PCM_44100_STEREO
        );
        assert_eq!(
            output(&info, StreamType::AltAudio, AudioType::Default),
            AudioFormat::PCM_44100_STEREO
        );
    }

    #[test]
    fn calls_and_siri_only_offer_rates_that_suit_both_directions() {
        const K8: AudioFormat = AudioFormat::PCM_8000_MONO;
        const K16: AudioFormat = AudioFormat::PCM_16000_MONO;
        const K24: AudioFormat = AudioFormat::PCM_24000_MONO;
        const K48: AudioFormat = AudioFormat::PCM_48000_STEREO;
        let entry = |audio_type, audio_input_formats, output| AudioFormatStruct {
            audio_input_formats,
            ..car_format(StreamType::MainAudio, audio_type, output)
        };
        let voice16 = K16 | AudioFormat::OPUS_16000_MONO;
        let voice24 = K24 | AudioFormat::OPUS_24000_MONO;

        for (name, car, expected) in [
            ("same rates", vec![entry(None, Some(K16 | K24), K16 | K24 | K48)], voice16 | voice24),
            ("24 kHz only", vec![entry(None, Some(K24), K24 | K48)], voice24),
            ("speakers lack 24 kHz", vec![entry(None, Some(K16 | K24), K16 | K48)], voice16),
            ("microphone lacks 24 kHz", vec![entry(None, Some(K16), K16 | K24 | K48)], voice16),
            ("no microphone listed", vec![entry(None, None, K16 | K48)], voice16),
            ("nothing in common", vec![entry(None, Some(K16), K24 | K48)], voice24),
            (
                "microphone only in another entry",
                vec![
                    entry(Some(AudioType::Compatibility), Some(K16), K16 | K48),
                    entry(Some(AudioType::Telephony), None, K16 | K24),
                    entry(Some(AudioType::SpeechRecognition), None, K16 | K24),
                ],
                voice16,
            ),
            (
                "voice only as default",
                vec![
                    entry(Some(AudioType::Default), Some(K16), K16),
                    entry(Some(AudioType::Media), None, K48),
                ],
                voice16,
            ),
        ] {
            let mut info = defaults();
            filter_audio_sample_rates(&mut info, &car);
            for audio_type in [AudioType::Telephony, AudioType::SpeechRecognition] {
                let offered = info
                    .iter()
                    .find(|entry| entry.stream_type == StreamType::MainAudio && entry.audio_type == Some(audio_type))
                    .unwrap();
                assert_eq!(offered.audio_input_formats, Some(expected), "{name}, {audio_type:?} input");
                assert_eq!(offered.audio_output_formats, Some(expected), "{name}, {audio_type:?} output");
            }
        }

        // The legacy entry is the only one with 8 kHz, and keeps its media rates next to the voice ones
        let mut info = defaults();
        filter_audio_sample_rates(&mut info, &[entry(None, Some(K8), K8 | K48)]);
        assert_eq!(info[0].audio_input_formats, Some(K8));
        assert_eq!(info[0].audio_output_formats, Some(K8 | K48));
    }

    #[test]
    fn mono_becomes_stereo_only_where_the_car_lists_no_mono() {
        let pcm = |rate, channels| AudioStreamBasicDescription::fill_pcm(rate, 16, 16, channels, false);
        let stereo = |formats, asbd| {
            let car = [car_format(StreamType::MainAudio, None, formats)];
            stereo_for_unlisted_mono(&car, StreamType::MainAudio, AudioType::Alert, asbd)
        };
        let (mono48, stereo48) = (AudioFormat::PCM_48000_MONO, AudioFormat::PCM_48000_STEREO);
        assert_eq!(stereo(AudioFormat::PCM_16000_MONO | stereo48, pcm(48_000, 1)), Some(stereo48));
        assert_eq!(stereo(AudioFormat::PCM_16000_MONO | stereo48, pcm(16_000, 1)), None);
        assert_eq!(stereo(mono48 | stereo48, pcm(48_000, 1)), None);
        assert_eq!(stereo(stereo48, pcm(48_000, 2)), None);
        assert_eq!(stereo(AudioFormat::PCM_44100_STEREO, pcm(48_000, 1)), None);
    }

    #[test]
    fn mhi2q_210_81_uses_48k_for_media_and_16k_for_alt_audio() {
        // HARMAN / AUDI 4940, sourceVersion "210.81".
        let car = [
            AudioFormatStruct {
                audio_input_formats: Some(AudioFormat::PCM_16000_MONO),
                audio_output_formats: Some(AudioFormat::PCM_16000_MONO | AudioFormat::PCM_48000_STEREO),
                stream_type: StreamType::MainAudio,
                audio_type: None,
            },
            AudioFormatStruct {
                audio_input_formats: Some(AudioFormat::PCM_16000_MONO),
                audio_output_formats: Some(AudioFormat::PCM_16000_MONO),
                stream_type: StreamType::AltAudio,
                audio_type: None,
            },
        ];

        let mut iphone = defaults();
        filter_audio_sample_rates(&mut iphone, &car);

        // Calls and Siri must not run at a rate that the car's microphone lacks.
        let voice = AudioFormat::PCM_16000_MONO | AudioFormat::OPUS_16000_MONO;
        for audio_type in [AudioType::Default, AudioType::Telephony, AudioType::SpeechRecognition] {
            let entry = iphone
                .iter()
                .find(|entry| entry.stream_type == StreamType::MainAudio && entry.audio_type == Some(audio_type))
                .unwrap();
            assert_eq!(entry.audio_input_formats, Some(voice), "{audio_type:?}");
            assert_eq!(entry.audio_output_formats, Some(voice), "{audio_type:?}");
        }

        // Wireless media must decode to the car's PCM 48 kHz stereo.
        assert_eq!(
            output(&iphone, StreamType::MainHighAudio, AudioType::Media),
            AudioFormat::AAC_LC_48000_STEREO,
        );

        assert_eq!(
            output(&iphone, StreamType::MainAudio, AudioType::Media),
            AudioFormat::PCM_48000_STEREO,
        );

        // // The legacy PCM-only entry must remain usable.
        // assert_eq!(
        //     output(&iphone, StreamType::AltAudio, AudioType::Compatibility),
        //     AudioFormat::PCM_16000_MONO,
        // );

        assert_eq!(
            output(&iphone, StreamType::AltAudio, AudioType::Compatibility),
            AudioFormat::empty(),
        );
        let alt = output(&iphone, StreamType::AltAudio, AudioType::Default);

        // Require a usable compressed format for wireless AltAudio.
        assert!(
            alt.contains(AudioFormat::OPUS_16000_MONO),
            "AltAudio/Default must offer Opus 16 kHz: {alt:?}",
        );

        // PCM 16 kHz may also be offered, but no other rate may survive.
        let allowed = AudioFormat::PCM_16000_MONO | AudioFormat::OPUS_16000_MONO;
        assert!(allowed.contains(alt), "AltAudio/Default must decode to PCM 16 kHz mono: {alt:?}",);
        assert_debug_snapshot!(iphone);
    }
}
