use std::{
    collections::VecDeque,
    ops::AddAssign,
    sync::{Arc, Mutex},
    thread::{sleep, spawn},
    time::Duration,
};
#[macro_use]
use std::{error::Error};

use kira::{
    AudioManager, AudioManagerSettings, DefaultBackend, Frame, StartTime,
    sound::static_sound::{StaticSoundData, StaticSoundSettings},
};
use rsmpeg::{
    avcodec::*,
    avformat::*,
    avutil::*,
    error::RsmpegError,
    ffi::{AV_CHANNEL_LAYOUT_STEREO, AV_ROUND_UP, AV_SAMPLE_FMT_FLTP},
    swresample::SwrContext,
};
use smol::block_on;

type SampleNumberType = f32;

fn main() -> Result<(), Box<dyn Error>> {
    let mut input = AVFormatContextInput::open(c"./ff-16b-1c-44100hz.m4a")?;
    let audio_stream = input
        .streams()
        .iter()
        .find(|c| c.codecpar().codec_type().is_audio())
        .unwrap();
    let audio_pts_per = audio_stream.time_base.num as f64 / audio_stream.time_base.den as f64;
    let audio_stream_index = audio_stream.index;

    let mut audio_ac =
        AVCodecContext::new(&AVCodec::find_decoder(audio_stream.codecpar().codec_id).unwrap());
    audio_ac.apply_codecpar(&audio_stream.codecpar())?;
    audio_ac.open(None)?;

    let sample_fmt = AV_SAMPLE_FMT_FLTP;
    let sample_rate = audio_ac.sample_rate;
    let layout = AV_CHANNEL_LAYOUT_STEREO;
    let mut swr_context = SwrContext::new(
        &layout,
        sample_fmt,
        sample_rate,
        &audio_ac.ch_layout(),
        audio_ac.sample_fmt,
        audio_ac.sample_rate,
    )?;
    swr_context.init()?;
    let mut manager = AudioManager::<DefaultBackend>::new(AudioManagerSettings::default())?;

    let play_datas = Arc::new(Mutex::new(VecDeque::<PlayData>::default()));
    let mut end_decode = Arc::new(false);
    let arg_play_datas = play_datas.clone();
    let arg_end_decode = end_decode.clone();
    let task = smol::spawn(async {
        if let Err(err) = play_audio_loop(arg_play_datas, arg_end_decode) {
            eprintln!("{}", err);
        }
    });
    println!("init output_audio_frame");
    while let Some(avpkt) = input.read_packet()? {
        if avpkt.stream_index == audio_stream_index {
            audio_ac.send_packet(Some(&avpkt))?;
            loop {
                let result = audio_ac.receive_frame();
                if let Ok(frame) = result {
                    let mut output_audio_frame = AVFrame::default();
                    output_audio_frame.set_sample_rate(sample_rate);
                    output_audio_frame.set_format(sample_fmt);
                    output_audio_frame.set_ch_layout(layout);
                    output_audio_frame.set_nb_samples(frame.nb_samples);
                    let dst_nb_samples = av_rescale_rnd(
                        swr_context.get_delay(frame.sample_rate as usize) as i64
                            + frame.ch_layout().nb_channels as i64,
                        output_audio_frame.sample_rate as i64,
                        frame.sample_rate as i64,
                        AV_ROUND_UP,
                    );
                    output_audio_frame.alloc_buffer()?;
                    let n = unsafe {
                        swr_context.convert(
                            output_audio_frame.extended_data,
                            output_audio_frame.nb_samples,
                            frame.extended_data as *const *const u8,
                            frame.nb_samples,
                        )
                    }?;
                    if n < 0 {
                        panic!("swr_convert");
                    }
                    let audio_pts_time_in_seconds = frame.pts as f64 * audio_pts_per;
                    let audio_duration_time_in_seconds = frame.duration as f64 * audio_pts_per;
                    let mut audio_data = Vec::<Frame>::default();
                    let duration =
                        Duration::from_millis((audio_duration_time_in_seconds * 1000.0) as _);
                    let bytes = get_bytes_per_sample(output_audio_frame.format).unwrap();
                    let actual = 0;
                    let line_size = output_audio_frame.linesize[0] as usize
                        / std::mem::size_of::<SampleNumberType>();
                    unsafe {
                        let input_channel0 = std::slice::from_raw_parts(
                            output_audio_frame.extended_data.add(0).read()
                                as *const SampleNumberType,
                            line_size,
                        );
                        let input_channel1 = std::slice::from_raw_parts(
                            output_audio_frame.extended_data.add(1).read()
                                as *const SampleNumberType,
                            line_size,
                        );
                        for i in 0..output_audio_frame.nb_samples as usize {
                            audio_data.push(Frame::new(input_channel0[i], input_channel1[i]));
                        }
                        let setting = StaticSoundSettings::new();
                        let static_data = StaticSoundData {
                            sample_rate: sample_rate as u32,
                            frames: Arc::from(audio_data),
                            settings: setting,
                            slice: None,
                        };
                        push_play_data(
                            play_datas.clone(),
                            PlayData {
                                data: static_data,
                                duration,
                            },
                        );
                    }
                } else if let Err(err) = result
                    && err != RsmpegError::DecoderFlushedError
                    && err != RsmpegError::DecoderDrainError
                {
                    Err(err)?;
                } else {
                    break;
                }
            }
        }
    }
    *Arc::make_mut(&mut end_decode) = true;
    block_on(task);
    Ok(())
}

struct PlayData {
    data: StaticSoundData,
    duration: Duration,
}

fn play_audio_loop(
    play_datas: Arc<Mutex<VecDeque<PlayData>>>,
    end_decode: Arc<bool>,
) -> Result<(), Box<dyn Error>> {
    let mut manager = AudioManager::<DefaultBackend>::new(AudioManagerSettings::default())?;
    loop {
        let mut adatas = vec![];
        while let Some(play_data) = pop_if_exists(play_datas.clone()) {
            adatas.push(play_data);
        }
        if !adatas.is_empty() {
            let mut frames = Vec::<Frame>::default();
            let mut duration = Duration::default();
            let sample_rate = adatas[0].data.sample_rate;
            for ad in adatas.into_iter() {
                frames.extend_from_slice(&ad.data.frames);
                duration.add_assign(ad.duration);
            }
            let setting = StaticSoundSettings::new();
            let static_data = StaticSoundData {
                sample_rate,
                frames: Arc::from(frames),
                settings: setting,
                slice: None,
            };
            manager.play(static_data)?;
            sleep(duration);
        }
        if *end_decode && !has_play_data(play_datas.clone()) {
            break;
        }
    }
    Ok(())
}

fn push_play_data(play_datas: Arc<Mutex<VecDeque<PlayData>>>, play_data: PlayData) {
    play_datas.lock().unwrap().push_back(play_data);
}

fn pop_if_exists(play_datas: Arc<Mutex<VecDeque<PlayData>>>) -> Option<PlayData> {
    play_datas.lock().unwrap().pop_front()
}

fn has_play_data(play_datas: Arc<Mutex<VecDeque<PlayData>>>) -> bool {
    !play_datas.lock().unwrap().is_empty()
}
