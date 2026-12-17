//! M3 Phase 0 spike (SPIKE-M3.md): SCTE-35 injection into `mpegtsmux` and forced IDR accuracy.
//!
//! Not shipped code. Builds a pipeline whose encoder/muxer settings mirror `program.rs`
//! (x264 CBR zerolatency, bframes=0, scenecut=0, mpegtsmux CBR 7-packet alignment) but is
//! fed by live `videotestsrc`/`audiotestsrc` so the example is self-contained and writes a TS file.
//!
//! ```text
//! cargo run -p playout-pipeline --example spike_m3 -- scte  out.ts [sit|raw] [null_interval_ticks] [pts_offset_90k]
//! cargo run -p playout-pipeline --example spike_m3 -- idr   out.ts [fku-up|fku-down|mux] [lead_ms]
//! ```
//!
//! stdout carries `EXPECT {json}` lines (timeline times / frame numbers); the analysis lives in
//! `SPIKE-M3.md` (ffprobe/tstables/tsp + the quality gate).
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_mpegts_sys as mpegts;
use gstreamer_video as gst_video;
use std::time::{Duration, Instant};

const FPS: u64 = 25;
const FRAME_NS: u64 = 1_000_000_000 / FPS;
const SCTE_PID: u32 = 500;

struct Rig {
    pipeline: gst::Pipeline,
    mux: gst::Element,
    venc: gst::Element,
    vpad: gst::Pad, // mux sink pad of the video stream
}

fn build(out: &str, scte_pid: u32, null_interval: u32, secs: u32) -> Rig {
    gst::init().unwrap();
    unsafe { mpegts::gst_mpegts_initialize() };
    let desc = format!(
        "videotestsrc is-live=true num-buffers={nv} pattern=ball ! video/x-raw,format=I420,width=1280,height=720,framerate=25/1 \
         ! x264enc name=venc bitrate=4000 pass=cbr tune=zerolatency speed-preset=veryfast key-int-max=50 bframes=0 byte-stream=true aud=true vbv-buf-capacity=1000 nal-hrd=cbr option-string=scenecut=0 \
         ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! mux. \
         audiotestsrc is-live=true samplesperbuffer=1920 num-buffers={na} ! audio/x-raw,format=F32LE,rate=48000,channels=2 \
         ! audioconvert ! avenc_aac bitrate=128000 ! aacparse ! audio/mpeg,mpegversion=4,stream-format=adts ! mux. \
         mpegtsmux name=mux bitrate=4600000 pcr-interval=3600 pat-interval=9000 pmt-interval=9000 alignment=7 latency=100000000 \
         ! queue max-size-time=1000000000 leaky=downstream ! {sink}",
        sink = std::env::var("SPIKE_SINK").unwrap_or_else(|_| format!("filesink location={out}")),
        nv = secs * 25,
        na = secs * 25
    );
    let pipeline = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let mux = pipeline.by_name("mux").unwrap();
    if scte_pid != 0 {
        mux.set_property("scte-35-pid", scte_pid);
        mux.set_property("scte-35-null-interval", null_interval);
    }
    if std::env::var("SPIKE_PROBE").is_ok() {
        mux.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
                if let Some(gst::PadProbeData::Event(ev)) = &info.data {
                    if let Some(s) = ev.structure() {
                        println!("MUX-SRC-EVENT {:?} {s}", ev.type_());
                    }
                }
                gst::PadProbeReturn::Ok
            });
    }
    // Mimic the engine's re-stamping: PTS exactly on the frame grid (n * 40 ms) instead of live-source jitter.
    for (src, name) in [("videotestsrc0", "v"), ("audiotestsrc0", "a")] {
        let n = std::sync::atomic::AtomicU64::new(0);
        let _ = name;
        pipeline
            .by_name(src)
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(b)) = &mut info.data {
                    let b = b.make_mut();
                    let i = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    b.set_pts(gst::ClockTime::from_nseconds(i * FRAME_NS));
                }
                gst::PadProbeReturn::Ok
            });
    }
    let venc = pipeline.by_name("venc").unwrap();
    let vpad = mux
        .sink_pads()
        .into_iter()
        .find(|p| {
            p.peer()
                .map(|q| {
                    q.parent()
                        .map(|e| e.name().starts_with("capsfilter"))
                        .unwrap_or(false)
                })
                .unwrap_or(false)
                && p.peer()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .downcast_ref::<gst::Element>()
                    .map(|e| {
                        e.static_pad("sink")
                            .and_then(|s| s.peer())
                            .and_then(|q| q.parent())
                            .map(|e| e.name().starts_with("h264parse"))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
        })
        .expect("video mux pad");
    Rig {
        pipeline,
        mux,
        venc,
        vpad,
    }
}

fn running_ns(p: &gst::Pipeline) -> u64 {
    let c = p.clock().unwrap();
    (c.time().unwrap() - p.base_time().unwrap()).nseconds()
}

fn sleep_until(p: &gst::Pipeline, t_ns: u64) {
    while running_ns(p) < t_ns {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Section built through libgstmpegts SIT API (splice times are RUNNING TIME, `is_running_time`;
/// the muxer converts to PTS and requests a keyframe upstream).
unsafe fn sit_section(sit: *mut mpegts::GstMpegtsSCTESIT) -> *mut mpegts::GstMpegtsSection {
    let s = mpegts::gst_mpegts_section_from_scte_sit(sit, SCTE_PID as u16);
    assert!(!s.is_null());
    s
}

unsafe fn send_section(pad: &gst::Pad, section: *mut mpegts::GstMpegtsSection) -> bool {
    // gst_event_new_mpegts_section takes a ref on the section; for SCTE sections the event is the
    // custom downstream event "scte-sit" (field "section").
    let ev = mpegts::gst_event_new_mpegts_section(section);
    assert!(!ev.is_null());
    let ev: gst::Event = glib_from_ptr(ev);
    pad.send_event(ev)
}

unsafe fn glib_from_ptr(ev: *mut gstreamer::ffi::GstEvent) -> gst::Event {
    use gst::glib::translate::from_glib_full;
    from_glib_full(ev)
}

/// Hand-built splice_info_section (bytes) with explicit pts_adjustment / pts_time, incl. CRC32/MPEG-2.
fn crc32_mpeg(d: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in d {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn raw_splice_insert(
    event_id: u32,
    out: bool,
    pts_time_90k: u64,
    adj_90k: u64,
    dur_90k: Option<u64>,
) -> Vec<u8> {
    let mut cmd = vec![];
    cmd.extend(event_id.to_be_bytes());
    cmd.push(0x7F); // cancel=0, reserved
    let dur = dur_90k.is_some();
    // out_of_network, program_splice, duration_flag, splice_immediate=0, reserved 4
    cmd.push(((out as u8) << 7) | 0x40 | ((dur as u8) << 5) | 0x0F);
    // splice_time: time_specified=1, reserved 6 bits, 33 bit pts
    cmd.push(0xFE | ((pts_time_90k >> 32) as u8 & 1));
    cmd.extend(((pts_time_90k & 0xFFFF_FFFF) as u32).to_be_bytes());
    if let Some(d) = dur_90k {
        // auto_return=1, reserved 6, 33 bit duration
        cmd.push(0x7E | 0x80 | ((d >> 32) as u8 & 1));
        cmd.extend(((d & 0xFFFF_FFFF) as u32).to_be_bytes());
    }
    cmd.extend(1u16.to_be_bytes()); // unique_program_id
    cmd.push(0); // avail_num
    cmd.push(0); // avails_expected
    let mut s = vec![0xFC];
    let body_len = 11 + cmd.len() + 2 + 4; // header after section_length (11) + cmd + desc loop len + crc
    s.push(0x30 | ((body_len >> 8) as u8 & 0x0F));
    s.push(body_len as u8);
    s.push(0); // protocol_version
    s.push(((adj_90k >> 32) as u8) & 1); // encrypted=0, algo=0, pts_adjustment bit 32
    s.extend(((adj_90k & 0xFFFF_FFFF) as u32).to_be_bytes());
    s.push(0xFF); // cw_index
    s.push(0xFF); // tier 12 bits + command length 12 bits: tier=0xFFF
    let cl = cmd.len() as u16;
    s.push(0xF0 | ((cl >> 8) as u8 & 0x0F));
    s.push(cl as u8);
    s.push(0x05);
    s.extend(&cmd);
    s.extend(0u16.to_be_bytes());
    let crc = crc32_mpeg(&s);
    s.extend(crc.to_be_bytes());
    s
}

unsafe fn raw_section(bytes: &[u8]) -> *mut mpegts::GstMpegtsSection {
    use gst::glib::ffi::g_malloc;
    let p = g_malloc(bytes.len()) as *mut u8;
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
    let s = mpegts::gst_mpegts_section_new(SCTE_PID as u16, p, bytes.len());
    assert!(!s.is_null());
    s
}

fn run_scte(out: &str, mode: &str, null_interval: u32, pts_off: u64) {
    let rig = build(out, SCTE_PID, null_interval, 16);
    rig.pipeline.set_state(gst::State::Playing).unwrap();
    // (event, send_at_running_ns, splice_running_ns)
    let preroll = 3_000_000_000u64;
    let plan: [(u32, &str, u64); 4] = [
        (1001, "out", 6_120_000_000),
        (1003, "time_signal", 8_200_000_000),
        (1002, "in", 10_360_000_000),
        (1004, "cancel", 0),
    ];
    for (id, kind, splice) in plan {
        let send_at = if kind == "cancel" {
            11_000_000_000
        } else {
            splice - preroll
        };
        sleep_until(&rig.pipeline, send_at);
        let sent_rt = running_ns(&rig.pipeline);
        if std::env::var("SPIKE_COALESCE").is_err() {
            // keep every section in its own aggregate cycle
        }
        unsafe {
            let section = if mode == "raw" {
                // pts_adjustment 0, pts_time = running time -> output PTS via the measured offset.
                let pts90 = splice * 90_000 / 1_000_000_000 + pts_off;
                let adj = std::env::var("SPIKE_ADJ")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                raw_section(&raw_splice_insert(
                    id,
                    kind == "out",
                    pts90,
                    adj,
                    if kind == "out" {
                        Some(30 * 90_000)
                    } else {
                        None
                    },
                ))
            } else {
                let sit = match kind {
                    "out" => mpegts::gst_mpegts_scte_splice_out_new(id, splice, 30_000_000_000),
                    "in" => mpegts::gst_mpegts_scte_splice_in_new(id, splice),
                    "cancel" => mpegts::gst_mpegts_scte_cancel_new(id),
                    _ => {
                        let sit = mpegts::gst_mpegts_scte_sit_new();
                        (*sit).splice_command_type = mpegts::GST_MTS_SCTE_SPLICE_COMMAND_TIME;
                        (*sit).splice_time_specified = 1;
                        (*sit).splice_time = splice;
                        (*sit).is_running_time = 1;
                        sit
                    }
                };
                sit_section(sit)
            };
            let ok = send_section(&rig.vpad, section);
            println!(
                "EXPECT {{\"kind\":\"{kind}\",\"event_id\":{id},\"mode\":\"{mode}\",\"sent_at_running_ns\":{sent_rt},\"splice_running_ns\":{splice},\"send_ok\":{ok}}}"
            );
        }
    }
    finish(&rig, 16);
}

/// Pitfall check: the muxer keeps ONE pending SCTE section; sections arriving in the same aggregate
/// cycle overwrite each other. Sends 6 splice_in sections `gap_ms` apart and reports on stdout.
fn run_burst(out: &str, gap_ms: u64) {
    let rig = build(out, SCTE_PID, 0, 8);
    rig.pipeline.set_state(gst::State::Playing).unwrap();
    sleep_until(&rig.pipeline, 2_000_000_000);
    for i in 0..6u32 {
        unsafe {
            let sit = mpegts::gst_mpegts_scte_splice_in_new(
                2000 + i,
                6_000_000_000 + i as u64 * 1_000_000_000,
            );
            send_section(&rig.vpad, sit_section(sit));
        }
        std::thread::sleep(Duration::from_millis(gap_ms));
    }
    finish(&rig, 8);
}

fn finish(rig: &Rig, secs: u32) {
    sleep_until(&rig.pipeline, secs as u64 * 1_000_000_000 + 500_000_000);
    let bus = rig.pipeline.bus().unwrap();
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if let Some(m) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) {
            match m.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(e) => {
                    eprintln!("ERROR {} {:?}", e.error(), e.debug());
                    break;
                }
                _ => {}
            }
        }
    }
    rig.pipeline.set_state(gst::State::Null).unwrap();
}

fn run_idr(out: &str, mode: &str, lead_ms: i64) {
    // No SCTE here: isolate the force-key-unit mechanism. Targets: frame k at k*40 ms, with offsets.
    let rig = build(out, if mode == "mux" { SCTE_PID } else { 0 }, 0, 20);
    rig.pipeline.set_state(gst::State::Playing).unwrap();
    // (target frame, request offset relative to the frame's PTS in ns; signed)
    let targets: [(u64, i64); 8] = [
        (103, 0),           // exactly the frame PTS
        (157, -1),          // 1 ns before
        (211, 1),           // 1 ns after (strictly after the frame PTS)
        (263, -20_000_000), // half a frame before
        (317, 20_000_000),  // half a frame after
        (371, -39_000_000), // just after the previous frame
        (419, 0),
        (463, 0),
    ];

    for (frame, off) in targets {
        let t = (frame * FRAME_NS) as i64 + off;
        let send_at = ((frame * FRAME_NS) as i64 - lead_ms * 1_000_000).max(0) as u64;
        sleep_until(&rig.pipeline, send_at);
        let now = running_ns(&rig.pipeline);
        let rt = gst::ClockTime::from_nseconds(t as u64);
        let ok = match mode {
            "fku-up" => {
                let ev = gst_video::UpstreamForceKeyUnitEvent::builder()
                    .running_time(rt)
                    .all_headers(true)
                    .count(frame as u32)
                    .build();
                rig.venc.static_pad("src").unwrap().send_event(ev)
            }
            "fku-down" => {
                // downstream FKU into the encoder sink pad (what an upstream element would push)
                let ev = gst_video::DownstreamForceKeyUnitEvent::builder()
                    .running_time(rt)
                    .all_headers(true)
                    .count(frame as u32)
                    .build();
                rig.venc.static_pad("sink").unwrap().send_event(ev)
            }
            _ => {
                // mux path: a SCTE splice_out at this running time makes the muxer request the keyframe itself
                unsafe {
                    let sit = mpegts::gst_mpegts_scte_splice_out_new(
                        frame as u32,
                        t as u64,
                        5_000_000_000,
                    );
                    send_section(&rig.vpad, sit_section(sit))
                }
            }
        };
        println!(
            "EXPECT {{\"target_frame\":{frame},\"request_offset_ns\":{off},\"lead_ms_actual\":{},\"mode\":\"{mode}\",\"send_ok\":{ok}}}",
            (t - now as i64) / 1_000_000
        );
    }
    let _ = &rig.mux;
    finish(&rig, 20);
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let out = a.get(2).expect("out.ts").clone();
    match a.get(1).map(String::as_str) {
        Some("scte") => run_scte(
            &out,
            a.get(3).map(String::as_str).unwrap_or("sit"),
            a.get(4).and_then(|s| s.parse().ok()).unwrap_or(0),
            a.get(5).and_then(|s| s.parse().ok()).unwrap_or(0),
        ),
        Some("burst") => run_burst(&out, a.get(3).and_then(|s| s.parse().ok()).unwrap_or(0)),
        Some("idr") => run_idr(
            &out,
            a.get(3).map(String::as_str).unwrap_or("fku-up"),
            a.get(4).and_then(|s| s.parse().ok()).unwrap_or(500),
        ),
        _ => eprintln!("usage: spike_m3 scte|idr out.ts ..."),
    }
}
