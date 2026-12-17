//! Integration tests built on videotestsrc / audiotestsrc. They run the real program
//! pipeline (x264 + AAC + mpegtsmux) with a file output instead of SRT.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use playout_pipeline::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FMT: &str = "320x180@25";

fn init() {
    gst::init().unwrap();
}

/// Generates a test clip (Matroska, H.264 + AAC) from videotestsrc/audiotestsrc.
fn make_clip(
    dir: &Path,
    name: &str,
    size: (u32, u32),
    fps: u32,
    secs: u32,
    audio: bool,
) -> PathBuf {
    init();
    let path = dir.join(name);
    let frames = secs * fps;
    let abufs = secs * 48000 / 1024;
    let mut desc = format!(
        "videotestsrc num-buffers={frames} pattern=ball ! video/x-raw,width={},height={},framerate={fps}/1,format=I420 \
         ! x264enc tune=zerolatency key-int-max=10 bframes=0 ! h264parse ! mux. ",
        size.0, size.1
    );
    if audio {
        desc += &format!(
            "audiotestsrc num-buffers={abufs} samplesperbuffer=1024 freq=440 ! audio/x-raw,rate=48000,channels=2 \
             ! audioconvert ! avenc_aac ! aacparse ! mux. "
        );
    }
    desc += &format!(
        "matroskamux name=mux ! filesink location={}",
        path.display()
    );
    let p = gst::parse::launch(&desc).unwrap();
    p.set_state(gst::State::Playing).unwrap();
    let bus = p.bus().unwrap();
    for m in bus.iter_timed(gst::ClockTime::from_seconds(30)) {
        match m.view() {
            gst::MessageView::Eos(_) => break,
            gst::MessageView::Error(e) => panic!("clip generation failed: {}", e.error()),
            _ => {}
        }
    }
    p.set_state(gst::State::Null).unwrap();
    path
}

struct TsInfo {
    video_pts: Vec<gst::ClockTime>,
    audio_pts: Vec<gst::ClockTime>,
}

/// Demuxes the produced TS and collects elementary stream timestamps.
fn analyze_ts(path: &Path) -> TsInfo {
    let desc = format!(
        "filesrc location={} ! tsdemux name=d \
         d. ! queue ! h264parse ! appsink name=v sync=false \
         d. ! queue ! aacparse ! appsink name=a sync=false",
        path.display()
    );
    let p = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let vals: Arc<Mutex<(Vec<gst::ClockTime>, Vec<gst::ClockTime>)>> = Default::default();
    for (name, is_video) in [("v", true), ("a", false)] {
        let sink = p
            .by_name(name)
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let vals = vals.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(pts) = sample.buffer().and_then(|b| b.pts()) {
                        let mut v = vals.lock().unwrap();
                        if is_video {
                            v.0.push(pts)
                        } else {
                            v.1.push(pts)
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    p.set_state(gst::State::Playing).unwrap();
    for m in p
        .bus()
        .unwrap()
        .iter_timed(gst::ClockTime::from_seconds(30))
    {
        match m.view() {
            gst::MessageView::Eos(_) => break,
            gst::MessageView::Error(e) => panic!("ts analysis failed: {}", e.error()),
            _ => {}
        }
    }
    p.set_state(gst::State::Null).unwrap();
    let v = vals.lock().unwrap();
    TsInfo {
        video_pts: v.0.clone(),
        audio_pts: v.1.clone(),
    }
}

fn cfg(out: &Path, fmt: &str) -> PlayoutConfig {
    let format: ProgramFormat = fmt.parse().unwrap();
    let mut p = ProgramConfig::new(format, Output::File(out.to_path_buf()));
    p.video_bitrate_kbps = 1000;
    let mut c = PlayoutConfig::new(p);
    c.failure_fill = Duration::from_millis(500);
    c
}

fn wait_finished(p: &Playout, secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !p.is_finished() {
        assert!(
            Instant::now() < end,
            "playout did not finish in {secs}s: {:?}",
            p.status()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Video timestamps are strictly increasing with exactly one frame period between frames.
fn assert_frame_grid(ts: &TsInfo, frame: gst::ClockTime) {
    // Demuxed order is decode order; with no B-frames it equals presentation order.
    for w in ts.video_pts.windows(2) {
        assert_eq!(
            w[1] - w[0],
            frame,
            "video pts not on the frame grid: {:?} -> {:?}",
            w[0],
            w[1]
        );
    }
    for w in ts.audio_pts.windows(2) {
        assert!(w[1] > w[0], "audio pts not increasing");
    }
}

#[test]
fn plays_clip_to_ts_with_exact_format() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let clip = make_clip(dir.path(), "c.mkv", (320, 180), 25, 2, true);
    let out = dir.path().join("out.ts");
    let p = Playout::start(
        cfg(&out, FMT),
        SingleFile::new(ClipSpec::from_path(&clip).unwrap(), false),
    )
    .unwrap();
    wait_finished(&p, 30);
    let st = p.wait();
    assert_eq!(st.clips_completed, 1, "{st:?}");
    assert_eq!(st.clips_failed, 0);
    assert_eq!(st.state, PlayState::Finished);

    let info = probe(
        gst::glib::filename_to_uri(&out, None).unwrap().as_str(),
        Duration::from_secs(10),
    )
    .unwrap();
    let v = info.video.expect("video in output");
    assert_eq!((v.width, v.height, v.fps_num, v.fps_den), (320, 180, 25, 1));
    let a = info.audio.expect("audio in output");
    assert_eq!((a.sample_rate, a.channels), (48000, 2));

    let ts = analyze_ts(&out);
    assert_frame_grid(&ts, gst::ClockTime::from_mseconds(40));
    // 2 s clip -> about 50 frames (allow a frame or two of A/V truncation).
    assert!(
        (48..=51).contains(&ts.video_pts.len()),
        "frames: {} st={st:?} first={:?} last={:?} audio={} last_audio={:?}",
        ts.video_pts.len(),
        ts.video_pts.first(),
        ts.video_pts.last(),
        ts.audio_pts.len(),
        ts.audio_pts.last()
    );
    assert_eq!(
        st.fill_video_frames, 0,
        "no fill expected for a healthy clip: {st:?}"
    );
}

#[test]
fn loop_keeps_timestamps_monotonic_across_iterations() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let clip = make_clip(dir.path(), "c.mkv", (320, 180), 25, 1, true);
    let out = dir.path().join("out.ts");
    let p = Playout::start(
        cfg(&out, FMT),
        SingleFile::new(ClipSpec::from_path(&clip).unwrap(), true),
    )
    .unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while p.status().clips_completed < 3 {
        assert!(
            Instant::now() < end,
            "loop did not progress: {:?}",
            p.status()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    p.stop();
    let st = p.wait();
    assert!(st.clips_started >= 3 && st.clips_failed == 0, "{st:?}");
    let ts = analyze_ts(&out);
    assert_frame_grid(&ts, gst::ClockTime::from_mseconds(40));
    assert!(ts.video_pts.len() >= 70, "frames: {}", ts.video_pts.len());
    // Gapless: loop transitions must not have needed fill beyond the very start.
    assert!(
        st.fill_video_frames <= 3,
        "unexpected fill at loop points: {st:?}"
    );
}

#[test]
fn failed_clip_is_filled_and_output_continues() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let missing = ClipSpec::from_uri("file:///definitely/not/here.mkv");
    let p = Playout::start(cfg(&out, FMT), SingleFile::new(missing, true)).unwrap();
    std::thread::sleep(Duration::from_millis(3500));
    let live = p.status();
    assert!(live.clips_failed >= 1, "{live:?}");
    assert!(live.last_error.is_some());
    assert!(
        !p.is_finished(),
        "engine must keep running through clip failures"
    );
    p.stop();
    let st = p.wait();
    assert!(st.fill_video_frames >= 50, "expected black fill: {st:?}");
    assert!(st.fill_audio_chunks >= 100, "expected silence fill: {st:?}");
    let ts = analyze_ts(&out);
    assert_frame_grid(&ts, gst::ClockTime::from_mseconds(40));
    assert!(ts.video_pts.len() >= 70 && !ts.audio_pts.is_empty());
}

#[test]
fn format_mismatch_is_rejected_with_clear_error_and_filled() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let clip = make_clip(dir.path(), "c.mkv", (320, 180), 25, 1, true);
    let spec = ClipSpec::from_path(&clip).unwrap();

    let fmt: ProgramFormat = "640x360@25".parse().unwrap();
    let err = ClipDecoder::open(spec.clone(), &fmt, QueueSizes::default())
        .err()
        .unwrap();
    assert!(matches!(err, ClipError::FormatMismatch { .. }), "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("320x180") && msg.contains("640x360") && msg.contains("no scaling"),
        "{msg}"
    );

    let fmt: ProgramFormat = "320x180@30".parse().unwrap();
    let err = ClipDecoder::open(spec.clone(), &fmt, QueueSizes::default())
        .err()
        .unwrap();
    assert!(err.to_string().contains("frame rate"), "{err}");

    // Through the engine: clip fails, program is black/silence, process keeps going.
    let out = dir.path().join("out.ts");
    let p = Playout::start(cfg(&out, "640x360@25"), SingleFile::new(spec, false)).unwrap();
    wait_finished(&p, 30);
    let st = p.wait();
    assert_eq!(st.clips_failed, 1, "{st:?}");
    assert!(st.fill_video_frames > 0);
    assert!(st.last_error.unwrap().contains("format mismatch"));
}

#[test]
fn trim_is_frame_exact() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let clip = make_clip(dir.path(), "c.mkv", (320, 180), 25, 3, false);
    let mut spec = ClipSpec::from_path(&clip).unwrap();
    spec.trim_start = Some(gst::ClockTime::from_mseconds(1000));
    spec.duration = Some(gst::ClockTime::from_mseconds(1000));
    let fmt: ProgramFormat = FMT.parse().unwrap();
    let dec = ClipDecoder::open(spec, &fmt, QueueSizes::default()).unwrap();
    let q = dec.video.as_ref().unwrap();
    let mut n = 0;
    let end = Instant::now() + Duration::from_secs(10);
    while !q.is_drained() {
        assert!(Instant::now() < end);
        if q.pop().is_some() {
            n += 1;
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(n, 25, "1 s trim at 25 fps must yield exactly 25 frames");
}

#[test]
fn video_only_clip_gets_silence_and_status_reports_item() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let clip = make_clip(dir.path(), "v.mkv", (320, 180), 25, 3, false);
    let out = dir.path().join("out.ts");
    let p = Playout::start(
        cfg(&out, FMT),
        SingleFile::new(ClipSpec::from_path(&clip).unwrap(), false),
    )
    .unwrap();
    // Status while on air.
    let end = Instant::now() + Duration::from_secs(10);
    let mut seen = None;
    while Instant::now() < end {
        let s = p.status();
        if let Some(c) = s.current.clone() {
            if c.position > gst::ClockTime::from_mseconds(400) {
                seen = Some((s.state, c));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (state, cur) = seen.expect("status should report the clip on air");
    assert_eq!(state, PlayState::Playing);
    assert!(cur.uri.ends_with("v.mkv"));
    wait_finished(&p, 30);
    let st = p.wait();
    assert_eq!(st.clips_completed, 1, "{st:?}");
    assert_eq!(
        st.fill_audio_chunks, 0,
        "silence for audio-less clip is not fill"
    );
    let ts = analyze_ts(&out);
    assert!(!ts.audio_pts.is_empty(), "output must carry audio");
    assert!(ts.video_pts.len() >= 72, "frames: {}", ts.video_pts.len());
}

#[test]
fn unreachable_srt_peer_does_not_stop_engine_and_stop_is_prompt() {
    init();
    // Nothing listens on this port: the supervisor must keep retrying, not exit or panic.
    let srt = SrtConfig::parse("srt://127.0.0.1:1?streamid=t&latency=50").unwrap();
    let mut p = ProgramConfig::new("320x180@25".parse().unwrap(), Output::Srt(srt));
    p.reconnect_delay = Duration::from_millis(200);
    let dir = tempfile::tempdir().unwrap();
    let clip = make_clip(dir.path(), "c.mkv", (320, 180), 25, 1, true);
    let pl = Playout::start(
        PlayoutConfig::new(p),
        SingleFile::new(ClipSpec::from_path(&clip).unwrap(), true),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!pl.is_finished());
    // srtsink (caller) retries the connection itself; the engine must keep running and
    // the input backlog must stay bounded because the output queue is leaky.
    assert!(pl.status().last_error.is_none(), "{:?}", pl.status());
    let t = Instant::now();
    pl.stop();
    let _ = pl.wait();
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "stop took {:?}",
        t.elapsed()
    );
}
