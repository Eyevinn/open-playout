//! Document-level tests: inheritance, re-timing, clipping, 5 s split, empty fill, pruning,
//! malformed input, and the time-bounded regression tests for the work budget.

use std::time::{Duration, Instant};

use super::*;

const MS: i64 = 1_000_000;
const S: i64 = 1_000_000_000;

fn tt(head: &str, body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" xmlns:tts="http://www.w3.org/ns/ttml#styling" ttp:timeBase="media" xml:lang="sv"><head>{head}</head><body>{body}</body></tt>"#
    )
}

fn seg(start_s: i64, end_s: i64, ts_offset_s: i64, xml: &str) -> TtmlInput<'_> {
    TtmlInput {
        start_ns: start_s * S,
        end_ns: end_s * S,
        ts_offset_ns: ts_offset_s * S,
        object_range_ns: None,
        data: xml.as_bytes(),
    }
}

fn place(in_s: i64, out_s: i64, program_start_s: i64) -> ItemPlacement {
    ItemPlacement {
        in_ns: in_s * S,
        out_ns: out_s * S,
        program_start_ns: program_start_s * S,
    }
}

/// Invariants every result must hold: contiguous cover of `[lo, hi)`, each document at most
/// 5 s, fits one PES, and each non-empty document re-parses with body timing equal to its
/// interval.
fn check(out: &ItemSubtitles, lo: i64, hi: i64) {
    let docs = &out.documents;
    if lo == hi {
        assert!(docs.is_empty());
        return;
    }
    assert_eq!(
        docs.first().unwrap().begin_ns,
        lo,
        "starts at the item start"
    );
    assert_eq!(docs.last().unwrap().end_ns, hi, "ends at the item end");
    for w in docs.windows(2) {
        assert_eq!(w[0].end_ns, w[1].begin_ns, "contiguous");
    }
    for d in docs {
        assert!(d.begin_ns < d.end_ns);
        assert!(d.end_ns - d.begin_ns <= 5 * S, "at most 5 s");
        assert_eq!(d.begin_ns % MS, 0);
        let xml = d.xml();
        assert!(xml.len() <= MAX_TTML_DOCUMENT_BYTES);
        let f = d.pes_data_field().unwrap();
        assert_eq!(f[..6], (d.begin_ns as u64 / 100_000).to_be_bytes()[2..]);
        if d.is_empty() {
            assert_eq!(xml, EMPTY_DOCUMENT);
        } else {
            let p = TtmlDocument::parse(&xml).expect("output re-parses");
            let iv = p.intervals();
            assert_eq!(iv[0].0, "body");
            assert_eq!((iv[0].1, iv[0].2), (d.begin_ns, Some(d.end_ns)));
        }
    }
}

/// `(begin ms, end ms, text of every <p> joined by '|')`.
fn texts(out: &ItemSubtitles) -> Vec<(i64, i64, String)> {
    out.documents
        .iter()
        .map(|d| {
            let mut t = String::new();
            if !d.is_empty() {
                let xml = d.xml();
                let unprefixed = xml.replace("<tt:", "<").replace("</tt:", "</");
                let mut rest = unprefixed.as_str();
                while let Some(i) = rest.find("<p") {
                    let open_end = rest[i..].find('>').unwrap() + i + 1;
                    let close = rest[open_end..].find("</p>").unwrap() + open_end;
                    if !t.is_empty() {
                        t.push('|');
                    }
                    let mut depth = 0;
                    for c in rest[open_end..close].chars() {
                        match c {
                            '<' => depth += 1,
                            '>' => depth -= 1,
                            c if depth == 0 => t.push(c),
                            _ => {}
                        }
                    }
                    rest = &rest[close..];
                }
            }
            (d.begin_ns / MS, d.end_ns / MS, t)
        })
        .collect()
}

#[test]
fn timing_inheritance_and_clipping() {
    let x = tt(
        "",
        r#"<div begin="1s" xml:id="d"><p xml:id="a" begin="0.5s" end="2s">A<span xml:id="s" begin="0.2s" dur="300ms">x</span></p><p xml:id="b" begin="1s" dur="10s">B</p><p xml:id="c">C</p><p xml:id="e" begin="3s" end="2s">E</p></div><div xml:id="d2" begin="10s" end="12s"><p xml:id="f" end="5s">F</p><p xml:id="g" begin="1s" end="5s" dur="0.5s">G</p></div>"#,
    );
    let d = TtmlDocument::parse(&x).unwrap();
    let iv = d.intervals();
    let get = |id: &str| {
        let v = iv.iter().find(|v| v.0 == id).unwrap();
        (v.1, v.2)
    };
    assert_eq!(get("body"), (0, None));
    assert_eq!(get("d"), (S, None));
    assert_eq!(
        get("a"),
        (1500 * MS, Some(3 * S)),
        "relative to the parent begin"
    );
    assert_eq!(get("s"), (1700 * MS, Some(2 * S)), "dur from own begin");
    assert_eq!(get("b"), (2 * S, Some(12 * S)));
    assert_eq!(get("c"), (S, None), "inherits the open parent interval");
    assert_eq!(
        get("e"),
        (3 * S, Some(3 * S)),
        "end before begin: never active"
    );
    assert_eq!(get("d2"), (10 * S, Some(12 * S)));
    assert_eq!(
        get("f"),
        (10 * S, Some(12 * S)),
        "clipped to the parent end"
    );
    assert_eq!(get("g"), (11 * S, Some(11500 * MS)), "min(end, begin+dur)");
}

#[test]
fn frame_and_tick_based_documents() {
    let x = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:frameRate="30" ttp:frameRateMultiplier="1000 1001" ttp:tickRate="10000000"><body><div><p begin="00:00:01:00" end="00:00:02:15">A</p><p begin="25000000t" end="30000000t">B</p><p begin="45f" end="00:00:04.000">C</p></div></body></tt>"#;
    let d = TtmlDocument::parse(x).unwrap();
    let iv = d.intervals();
    // Media time base: clock seconds are real seconds, frames add `n / 29.97` s.
    assert_eq!((iv[2].1, iv[2].2), (S, Some(2_500_500_000)));
    assert_eq!((iv[3].1, iv[3].2), (2500 * MS, Some(3 * S)));
    assert_eq!((iv[4].1, iv[4].2), (1_501_500_000, Some(4 * S)));
    // Default tick rate with a frame rate: effective frame rate x sub-frame rate.
    let x = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:frameRate="25" ttp:subFrameRate="2"><body><div><p begin="50t" end="00:00:01:10.1">A</p></div></body></tt>"#;
    let iv = TtmlDocument::parse(x).unwrap().intervals();
    assert_eq!((iv[2].1, iv[2].2), (S, Some(1_420_000_000)));
}

#[test]
fn rejects_unsupported_and_non_ttml() {
    let seq = tt("", r#"<div timeContainer="seq"><p>A</p></div>"#);
    assert!(matches!(
        TtmlDocument::parse(&seq),
        Err(TtmlError::Unsupported(_))
    ));
    let smpte = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:timeBase="smpte"/>"#;
    assert!(matches!(
        TtmlDocument::parse(smpte),
        Err(TtmlError::Unsupported(_))
    ));
    assert!(matches!(
        TtmlDocument::parse("<tt/>"),
        Err(TtmlError::NotTtml(_))
    ));
    assert!(matches!(
        TtmlDocument::parse(r#"<x:tt xmlns:x="urn:other"/>"#),
        Err(TtmlError::NotTtml(_))
    ));
    let bad_time = tt("", r#"<div><p begin="soon">A</p></div>"#);
    assert!(matches!(
        TtmlDocument::parse(&bad_time),
        Err(TtmlError::Time { .. })
    ));
    // Timing errors surface even in content that is dropped (no text).
    let bad_time = tt("", r#"<div><p begin="soon"/></div>"#);
    assert!(matches!(
        TtmlDocument::parse(&bad_time),
        Err(TtmlError::Time { .. })
    ));
    let bad_rate = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:frameRate="0"/>"#;
    assert!(TtmlDocument::parse(bad_rate).is_err());
    let two_bodies = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body/><body/></tt>"#;
    assert!(TtmlDocument::parse(two_bodies).is_err());
    let doctype = r#"<!DOCTYPE tt [<!ENTITY a "aaaaaaaaaa">]><tt xmlns="http://www.w3.org/ns/ttml"><body><div><p>&a;</p></div></body></tt>"#;
    assert!(matches!(
        TtmlDocument::parse(doctype),
        Err(TtmlError::Xml { .. })
    ));
    // Begin offsets that overflow i64 ns are an error, not a wrap.
    let x = tt(
        "",
        r#"<div begin="2562047h"><p begin="2562047h">A</p></div>"#,
    );
    assert!(matches!(
        TtmlDocument::parse(&x),
        Err(TtmlError::Time { .. })
    ));
    // A document without body is valid (no text).
    assert!(TtmlDocument::parse(r#"<tt xmlns="http://www.w3.org/ns/ttml"/>"#).is_ok());
    assert!(TtmlDocument::parse(EMPTY_DOCUMENT).is_ok());
}

#[test]
fn retimes_and_clips_at_item_in_and_out() {
    let x = tt(
        "",
        r#"<div><p begin="00:00:01.000" end="00:00:03.000">A</p><p begin="00:00:04.000" end="00:00:05.000">B</p><p begin="00:00:07.500" end="00:00:09.000">C</p></div>"#,
    );
    // Flow time = object + 1000 s; item plays flow [1002 s, 1008 s) at program 100 s.
    let segs = [seg(1000, 1010, 1000, &x)];
    let out = item_documents(&segs, &place(1002, 1008, 100)).unwrap();
    assert!(out.errors.is_empty());
    check(&out, 100 * S, 106 * S);
    assert_eq!(
        texts(&out),
        vec![
            (100_000, 101_000, "A".into()),
            (101_000, 102_000, String::new()),
            (102_000, 103_000, "B".into()),
            (103_000, 105_500, String::new()),
            (105_500, 106_000, "C".into()),
        ]
    );
    let first = out.documents[0].xml();
    assert!(first.contains(r#"<body begin="00:01:40.000" end="00:01:41.000">"#));
    assert!(first.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?><tt "));
    assert!(!first.contains("00:00:01.000"), "source timing removed");
}

#[test]
fn clips_across_segment_boundaries_and_ts_offset() {
    // Two 6 s segments; the cue "L" spans the boundary and each segment repeats it (clipped
    // to its own timerange). Object time starts at 0 in each segment (ts_offset = start).
    let a = tt(
        "",
        r#"<div><p begin="1s" end="3s">K</p><p begin="4s" end="8s">L</p></div>"#,
    );
    let b = tt(
        "",
        r#"<div><p begin="-0s" end="1s">L</p><p begin="2s" end="9s">M</p></div>"#,
    );
    // "-0s" is not a valid expression: segment b fails and falls back to empty documents.
    let segs = [seg(10, 16, 10, &a), seg(16, 22, 16, &b)];
    let out = item_documents(&segs, &place(12, 21, 0)).unwrap();
    assert_eq!(out.errors.len(), 1);
    assert_eq!(out.errors[0].index, 1);
    check(&out, 0, 9 * S);
    assert_eq!(
        texts(&out),
        vec![
            (0, 1000, "K".into()),
            (1000, 2000, String::new()),
            (2000, 4000, "L".into()),
            (4000, 9000, String::new()),
        ]
    );

    let b = b.replace("-0s", "0s");
    let segs = [seg(16, 22, 16, &b), seg(10, 16, 10, &a)]; // order does not matter
    let out = item_documents(&segs, &place(12, 21, 0)).unwrap();
    assert!(out.errors.is_empty());
    check(&out, 0, 9 * S);
    assert_eq!(
        texts(&out),
        vec![
            (0, 1000, "K".into()),
            (1000, 2000, String::new()),
            // The repeated cue is identical in both segments: one document.
            (2000, 5000, "L".into()),
            (5000, 6000, String::new()),
            (6000, 9000, "M".into()),
        ]
    );
}

#[test]
fn object_range_and_overlap_clip() {
    let x = tt("", r#"<div><p begin="0s" end="10s">A</p></div>"#);
    let y = tt("", r#"<div><p begin="0s" end="10s">B</p></div>"#);
    let mut s0 = seg(0, 10, 0, &x);
    s0.object_range_ns = Some((2 * S, 6 * S));
    // Overlaps s0's timerange from 5 s: s0 (earlier) wins up to its (object-range) end 6 s.
    let s1 = seg(5, 10, 0, &y);
    let out = item_documents(&[s0, s1], &place(0, 10, 0)).unwrap();
    check(&out, 0, 10 * S);
    assert_eq!(
        texts(&out),
        vec![
            (0, 2000, String::new()),
            (2000, 6000, "A".into()),
            (6000, 10_000, "B".into()),
        ]
    );
}

#[test]
fn splits_at_five_seconds_and_fills_empty() {
    let x = tt("", r#"<div><p begin="0s" end="12s">Long</p></div>"#);
    let out = item_documents(&[seg(0, 30, 0, &x)], &place(0, 23, 7)).unwrap();
    check(&out, 7 * S, 30 * S);
    assert_eq!(
        texts(&out),
        vec![
            (7000, 12_000, "Long".into()),
            (12_000, 17_000, "Long".into()),
            (17_000, 19_000, "Long".into()),
            (19_000, 24_000, String::new()),
            (24_000, 29_000, String::new()),
            (29_000, 30_000, String::new()),
        ]
    );
    // The chunks of one run share their content.
    assert_eq!(out.documents[0].xml().len(), out.documents[1].xml().len());
    // No segments at all: empty documents only.
    let out = item_documents(&[], &place(0, 11, 0)).unwrap();
    check(&out, 0, 11 * S);
    assert_eq!(out.documents.len(), 3);
    assert!(out.documents.iter().all(|d| d.is_empty()));
}

#[test]
fn merges_intervals_with_identical_content() {
    // Text-free paragraphs create no change points; a span without text does not change
    // what is shown either.
    let x = tt(
        "",
        r#"<div><p begin="0s" end="3s">A</p><p begin="1s" end="2s"> </p><p begin="1s" end="2s"><span begin="0s" end="1s"/></p></div>"#,
    );
    let out = item_documents(&[seg(0, 4, 0, &x)], &place(0, 4, 0)).unwrap();
    check(&out, 0, 4 * S);
    assert_eq!(
        texts(&out),
        vec![(0, 3000, "A".into()), (3000, 4000, String::new())]
    );
}

#[test]
fn whitespace_collapses_unless_preserved() {
    let x = tt(
        "",
        "<div>\n  <p begin=\"0s\" end=\"1s\">Hej\n   d\u{e5}  <span>x</span>\t</p>\n  <p begin=\"1s\" end=\"2s\" xml:space=\"preserve\">a  b\n c</p>\n</div>",
    );
    let out = item_documents(&[seg(0, 2, 0, &x)], &place(0, 2, 0)).unwrap();
    check(&out, 0, 2 * S);
    assert_eq!(
        texts(&out),
        vec![
            (0, 1000, "Hej d\u{e5} x ".into()),
            (1000, 2000, "a  b\n c".into())
        ]
    );
    assert!(
        !out.documents[0].xml().contains("\n  <p"),
        "blank block text dropped"
    );
}

#[test]
fn keeps_referenced_styles_and_regions_only() {
    let head = r#"<styling><style xml:id="s1" style="s3" tts:color="white"/><style xml:id="s2" tts:color="red"/><style xml:id="s3" tts:fontSize="100%"/></styling><layout><region xml:id="r1" tts:origin="10% 80%" begin="5s" end="6s"><set begin="1s" tts:color="red"/></region><region xml:id="r2" style="s2"/></layout><metadata xmlns="http://www.w3.org/ns/ttml#metadata">m</metadata>"#;
    let x = tt(
        head,
        r#"<div><p begin="0s" end="1s" style="s1" region="r1">One</p><p begin="2s" end="3s" region="r2">Two &amp; <span style="s3">three</span></p></div>"#,
    );
    let out = item_documents(&[seg(0, 3, 0, &x)], &place(0, 3, 0)).unwrap();
    check(&out, 0, 3 * S);
    let one = out.documents[0].xml();
    assert!(one.contains(r#"xml:id="s1""#) && one.contains(r#"xml:id="s3""#));
    assert!(!one.contains(r#"xml:id="s2""#) && !one.contains(r#"xml:id="r2""#));
    assert!(
        one.contains(r#"<region xml:id="r1" tts:origin="10% 80%"><set tts:color="red"/></region>"#),
        "{one}"
    );
    assert!(!one.contains("<metadata"), "head metadata is not carried");
    assert!(one.contains(r#"xmlns:tts="http://www.w3.org/ns/ttml#styling""#));
    let two = out.documents[2].xml();
    assert!(two.contains(r#"xml:id="r2""#) && two.contains(r#"xml:id="s2""#));
    assert!(two.contains(r#"xml:id="s3""#) && !two.contains(r#"xml:id="s1""#));
    assert!(two.contains("Two &amp; <span style=\"s3\">three</span>"));
    assert!(out.documents[1].is_empty());

    // No region referenced: all regions stay (content would otherwise change region).
    let x = tt(head, r#"<div><p begin="0s" end="1s">Plain</p></div>"#);
    let out = item_documents(&[seg(0, 1, 0, &x)], &place(0, 1, 0)).unwrap();
    let d = out.documents[0].xml();
    assert!(d.contains(r#"xml:id="r1""#) && d.contains(r#"xml:id="r2""#));
    assert!(
        d.contains(r#"xml:id="s2""#),
        "style referenced by a kept region"
    );
    assert!(!d.contains(r#"xml:id="s1""#));
}

#[test]
fn oversized_document_falls_back_to_empty() {
    let big = "x".repeat(MAX_TTML_DOCUMENT_BYTES);
    let x = tt(
        "",
        &format!(r#"<div><p begin="1s" end="2s">{big}</p></div>"#),
    );
    let ok = tt("", r#"<div><p begin="0s" end="1s">ok</p></div>"#);
    let segs = [seg(0, 3, 0, &x), seg(3, 4, 3, &ok)];
    let out = item_documents(&segs, &place(0, 4, 0)).unwrap();
    check(&out, 0, 4 * S);
    assert!(matches!(
        out.errors[..],
        [SegmentError {
            index: 0,
            error: TtmlError::DocumentTooLarge { .. }
        }]
    ));
    assert_eq!(
        texts(&out),
        vec![(0, 3000, String::new()), (3000, 4000, "ok".into())]
    );

    // A document just at the limit is accepted (the timing slot is reserved at its maximum).
    let probe = tt("", r#"<div><p begin="0s" end="1s">X</p></div>"#);
    let out = item_documents(&[seg(0, 1, 0, &probe)], &place(0, 1, 0)).unwrap();
    let base = out.documents[0].xml().len() - 1;
    let slot_slack = 64 - r#" begin="00:00:00.000" end="00:00:01.000""#.len();
    let fill = "y".repeat(MAX_TTML_DOCUMENT_BYTES - base - slot_slack);
    let x = tt(
        "",
        &format!(r#"<div><p begin="0s" end="1s">{fill}</p></div>"#),
    );
    let out = item_documents(&[seg(0, 1, 0, &x)], &place(0, 1, 0)).unwrap();
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 0, S);
    let x = tt(
        "",
        &format!(r#"<div><p begin="0s" end="1s">{fill}y</p></div>"#),
    );
    let out = item_documents(&[seg(0, 1, 0, &x)], &place(0, 1, 0)).unwrap();
    assert_eq!(out.errors.len(), 1);
}

#[test]
fn broken_segments_are_reported_and_filled() {
    let ok = tt("", r#"<div><p begin="0s" end="1s">ok</p></div>"#);
    let bad_utf8: &[u8] =
        b"<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p>\xff</p></div></body></tt>";
    let big = vec![b' '; xml::MAX_INPUT_BYTES + 1];
    let segs = [
        TtmlInput {
            data: bad_utf8,
            ..seg(0, 1, 0, "")
        },
        TtmlInput {
            data: &big,
            ..seg(1, 2, 1, "")
        },
        seg(2, 3, 2, "<tt xmlns='http://www.w3.org/ns/ttml'><body>"),
        seg(3, 4, 3, &ok),
    ];
    let out = item_documents(&segs, &place(0, 4, 0)).unwrap();
    check(&out, 0, 4 * S);
    assert_eq!(
        out.errors.iter().map(|e| e.index).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert!(matches!(out.errors[1].error, TtmlError::TooLarge { .. }));
    assert_eq!(
        texts(&out),
        vec![(0, 3000, String::new()), (3000, 4000, "ok".into())]
    );
}

#[test]
fn rounds_to_ms_and_rejects_bad_placement() {
    let x = tt("", r#"<div><p begin="0.0004s" end="1.0006s">A</p></div>"#);
    let p = ItemPlacement {
        in_ns: 0,
        out_ns: 2 * S,
        program_start_ns: 40_000_400, // 40.0004 ms -> 40 ms
    };
    let out = item_documents(&[seg(0, 2, 0, &x)], &p).unwrap();
    check(&out, 40 * MS, 2040 * MS);
    assert_eq!(texts(&out)[0], (40, 1041, "A".into()));
    for p in [
        place(5, 5, 0),
        place(6, 5, 0),
        place(0, 5, -1),
        place(0, 7 * 24 * 3600 + 1, 0),
    ] {
        assert!(matches!(
            item_documents(&[], &p),
            Err(TtmlError::Placement(_))
        ));
    }
    let p = ItemPlacement {
        in_ns: 0,
        out_ns: S,
        program_start_ns: i64::MAX - S / 2,
    };
    assert!(matches!(
        item_documents(&[], &p),
        Err(TtmlError::Placement(_))
    ));
}

#[test]
fn empty_documents_cover_gaps() {
    let v: Vec<_> = empty_documents(1500 * MS, 12 * S).collect();
    assert_eq!(
        v.iter()
            .map(|d| (d.begin_ns / MS, d.end_ns / MS))
            .collect::<Vec<_>>(),
        vec![(1500, 6500), (6500, 11_500), (11_500, 12_000)]
    );
    assert!(v.iter().all(|d| d.is_empty() && d.xml() == EMPTY_DOCUMENT));
    assert_eq!(empty_documents(5 * S, 5 * S).count(), 0);
    assert_eq!(empty_documents(6 * S, 5 * S).count(), 0);
    assert_eq!(empty_documents(-S, S).count(), 1);
    // The end of the i64 range: clamped, no overflow.
    let last: Vec<_> = empty_documents(i64::MAX - 3 * S, i64::MAX).collect();
    assert_eq!(last.len(), 1);
    assert!(last[0].begin_ns < last[0].end_ns);
    assert_eq!(last[0].end_ns, i64::MAX / MS * MS);
    // Lazy: a huge stretch costs nothing until iterated.
    assert!(empty_documents(0, i64::MAX).next().is_some());
    let f = v[0].pes_data_field().unwrap();
    assert_eq!(
        f,
        pes_data_field(15_000, EMPTY_DOCUMENT.as_bytes()).unwrap()
    );
}

#[test]
fn clock_time_format() {
    assert_eq!(clock_time(0), "00:00:00.000");
    assert_eq!(clock_time(3_723_004), "01:02:03.004");
    assert_eq!(clock_time(360_000_000), "100:00:00.000");
    assert!(clock_time(i64::MAX).len() <= 28);
}

const EBU_TT_D: &str = r##"<?xml version="1.0" encoding="UTF-8"?>
<tt:tt xmlns:tt="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" xmlns:tts="http://www.w3.org/ns/ttml#styling" xmlns:ebuttm="urn:ebu:tt:metadata" ttp:timeBase="media" ttp:cellResolution="50 30" xml:lang="sv">
  <tt:head>
    <tt:metadata><ebuttm:documentMetadata><ebuttm:conformsToStandard>urn:ebu:tt:distribution:2018-04</ebuttm:conformsToStandard></ebuttm:documentMetadata></tt:metadata>
    <tt:styling>
      <tt:style xml:id="def" tts:fontFamily="proportionalSansSerif" tts:fontSize="100%"/>
      <tt:style xml:id="wb" tts:color="#ffffff" tts:backgroundColor="#000000c2"/>
    </tt:styling>
    <tt:layout><tt:region xml:id="bottom" tts:origin="10% 70%" tts:extent="80% 20%" tts:displayAlign="after"/></tt:layout>
  </tt:head>
  <tt:body style="def">
    <tt:div>
      <tt:p xml:id="sub1" region="bottom" begin="00:00:00.500" end="00:00:02.000"><tt:span style="wb">Hej &amp; välkommen</tt:span></tt:p>
      <tt:p xml:id="sub2" region="bottom" begin="00:00:02.500" end="00:00:08.250"><tt:span style="wb">Rad ett</tt:span><tt:br/><tt:span style="wb">rad två</tt:span></tt:p>
    </tt:div>
  </tt:body>
</tt:tt>"##;

#[test]
fn ebu_tt_d_sample_round_trip() {
    let out = item_documents(&[seg(0, 10, 0, EBU_TT_D)], &place(0, 10, 60)).unwrap();
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 60 * S, 70 * S);
    let t = texts(&out);
    assert_eq!(t[0], (60_000, 60_500, String::new()));
    assert_eq!(t[1], (60_500, 62_000, "Hej &amp; välkommen".into()));
    assert_eq!(t[3], (62_500, 67_500, "Rad ettrad två".into()));
    assert_eq!(t[4], (67_500, 68_250, "Rad ettrad två".into()));
    let d = out.documents[1].xml();
    assert!(d.contains(r#"<tt:body style="def" begin="00:01:00.500" end="00:01:02.000">"#));
    assert!(
        d.contains(r#"xml:id="wb""#)
            && d.contains(r#"xml:id="bottom""#)
            && d.contains(r#"xml:id="def""#)
    );
    assert!(d.contains(r#"<tt:span style="wb">Rad"#) || t[1].2.contains("Hej"));
    assert!(out.documents[3].xml().contains("<tt:br/>"));
    assert!(d.ends_with("</tt:body></tt:tt>"));
}

#[test]
fn hostile_and_truncated_inputs_never_panic() {
    let samples = [
        EBU_TT_D.to_string(),
        tt(
            "",
            r#"<div begin="1s"><p dur="2s">A<span end="1s">b</span></p></div>"#,
        ),
    ];
    for x in &samples {
        for i in 0..=x.len() {
            if !x.is_char_boundary(i) {
                continue;
            }
            for part in [&x[..i], &x[i..]] {
                let out = item_documents(&[seg(0, 10, 0, part)], &place(1, 9, 0)).unwrap();
                check(&out, 0, 8 * S);
                if !out.errors.is_empty() {
                    assert!(out.documents.iter().all(|d| d.is_empty()));
                }
            }
        }
    }
    // Byte substitutions in the timing area.
    let x = samples[1].as_bytes();
    for i in 0..x.len() {
        for &rep in b"0:.sft-\"<9" {
            let mut v = x.to_vec();
            v[i] = rep;
            let out = item_documents(
                &[TtmlInput {
                    data: &v,
                    ..seg(0, 10, 0, "")
                }],
                &place(0, 10, 0),
            )
            .unwrap();
            check(&out, 0, 10 * S);
        }
    }
    // Extreme times and offsets do not overflow.
    let huge = tt(
        "",
        r#"<div><p begin="2562047h" end="2562047.7h">A</p></div>"#,
    );
    let segs = [
        TtmlInput {
            start_ns: i64::MIN,
            end_ns: i64::MAX,
            ts_offset_ns: i64::MAX,
            object_range_ns: Some((i64::MIN, i64::MAX)),
            data: huge.as_bytes(),
        },
        TtmlInput {
            start_ns: -5,
            end_ns: 5,
            ts_offset_ns: i64::MIN,
            object_range_ns: None,
            data: huge.as_bytes(),
        },
    ];
    let out = item_documents(&segs, &place(0, 10, 0)).unwrap();
    check(&out, 0, 10 * S);
    let p = ItemPlacement {
        in_ns: i64::MIN,
        out_ns: i64::MAX,
        program_start_ns: i64::MAX,
    };
    assert!(matches!(
        item_documents(&segs[..1], &p),
        Err(TtmlError::Placement(_))
    ));
}

// ---------------------------------------------------------------------------------------
// Time-bounded regression tests (reviews of PR #43). The bound holds in a debug build; run
// `cargo test --release` as well. Each prints its wall-clock time.

const BOUND: Duration = Duration::from_secs(2);

fn timed(segs: &[TtmlInput], p: &ItemPlacement) -> (ItemSubtitles, Duration) {
    let t0 = Instant::now();
    let out = item_documents(segs, p).unwrap();
    let took = t0.elapsed();
    eprintln!("item_documents took {took:?}, errors {:?}", out.errors);
    (out, took)
}

fn timed_parse(x: &str) -> Duration {
    let t0 = Instant::now();
    let _ = TtmlDocument::parse(x);
    t0.elapsed()
}

#[test]
fn review1a_frame_time_near_i128_max_does_not_overflow() {
    // The rounding add in `to_ns` overflowed i128 for this in-limit input.
    let x = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:frameRate="100000000" ttp:frameRateMultiplier="100000000 100000000"><body><div><p begin="170141183460469.2317316f">A</p></div></body></tt>"#;
    let d = TtmlDocument::parse(x).unwrap();
    let iv = d.intervals();
    assert_eq!(iv[2].1, 1_701_411_834_604_692);
    let out = item_documents(&[seg(0, 10, 0, x)], &place(0, 10, 0)).unwrap();
    assert!(out.errors.is_empty());
    check(&out, 0, 10 * S);
}

fn reverse_chain_head(n: usize) -> String {
    let mut head = String::from("<styling>");
    for i in (0..n).rev() {
        head.push_str(&format!(r#"<style xml:id="a{i}" style="a{}"/>"#, i + 1));
    }
    head.push_str(r#"<style xml:id="b0" style="b1"/><style xml:id="b1" style="b0"/></styling>"#);
    head
}

#[test]
fn review1b_reverse_style_chain_is_linear() {
    // A style chain defined in reverse order made head pruning O(n^3) per document
    // (2000 styles: 6.1 s). Cues alternate between the chain and a small cycle, so the head
    // cache misses on every document.
    let mut body = String::from("<div>");
    for i in 0..200 {
        let style = if i % 2 == 0 { "a0" } else { "b0" };
        body.push_str(&format!(
            r#"<p begin="{}ms" end="{}ms" style="{style}">x</p>"#,
            i * 50,
            i * 50 + 40
        ));
    }
    body.push_str("</div>");

    // 1500 styles fit one PES: every chain document carries the whole chain.
    let x = tt(&reverse_chain_head(1500), &body);
    let (out, took) = timed(&[seg(0, 10, 0, &x)], &place(0, 10, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 0, 10 * S);
    let d = out.documents[0].xml();
    assert!(d.contains(r#"xml:id="a0""#) && d.contains(r#"xml:id="a1499""#));
    assert!(!d.contains(r#"xml:id="b0""#));
    let d = out.documents[2].xml();
    assert!(
        d.contains(r#"xml:id="b0""#)
            && d.contains(r#"xml:id="b1""#)
            && !d.contains(r#"xml:id="a0""#)
    );

    // The reviewer's 2000: over one PES, reported at once.
    let x = tt(&reverse_chain_head(2000), &body);
    let (out, took) = timed(&[seg(0, 10, 0, &x)], &place(0, 10, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(matches!(
        out.errors[..],
        [SegmentError {
            error: TtmlError::DocumentTooLarge { .. },
            ..
        }]
    ));
    check(&out, 0, 10 * S);
    assert!(out.documents.iter().all(|d| d.is_empty()));
}

/// Body with one `<p>` active over the whole segment containing `always`, plus `cues` short
/// cues (two change points each) at 1 ms spacing.
fn always_active_plus_cues(p_attrs: &str, always: &str, cues: usize) -> String {
    let mut body = format!(r#"<div><p begin="0s" end="60s"{p_attrs}>{always}</p>"#);
    for i in 0..cues {
        body.push_str(&format!(
            r#"<p begin="{}ms" end="{}ms">c</p>"#,
            2 * i,
            2 * i + 1
        ));
    }
    body.push_str("</div>");
    tt("", &body)
}

#[test]
fn review1c_large_always_active_content_stops_the_segment() {
    // 40k `<br/>a` in one always-active `<p>` plus 9k cues (~570 kB, within every input
    // limit) was re-extracted and re-serialised for each of ~18k intervals (> 110 s).
    let x = always_active_plus_cues("", &"<br/>a".repeat(40_000), 9_000);
    assert!(x.len() < xml::MAX_INPUT_BYTES);
    let ok = tt("", r#"<div><p begin="0s" end="1s">ok</p></div>"#);
    let segs = [seg(0, 30, 0, &x), seg(30, 31, 30, &ok)];
    let (out, took) = timed(&segs, &place(0, 31, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(matches!(
        out.errors[..],
        [SegmentError {
            index: 0,
            error: TtmlError::DocumentTooLarge { .. }
        }]
    ));
    check(&out, 0, 31 * S);
    let t = texts(&out);
    assert!(t[..t.len() - 1].iter().all(|d| d.2.is_empty()));
    assert_eq!(t[t.len() - 1], (30_000, 31_000, "ok".into()));
}

#[test]
fn work_budget_bounds_active_content_times_intervals() {
    // Content that fits one PES but costs many bytes and nodes per document, times ~18k
    // documents: the budget stops it, the documents before that point are kept.
    let x = always_active_plus_cues("", &"a<br/>".repeat(6_000), 9_000);
    let (out, took) = timed(&[seg(0, 60, 0, &x)], &place(0, 60, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(
        matches!(
            out.errors[..],
            [SegmentError {
                index: 0,
                error: TtmlError::WorkBudget { .. }
            }]
        ),
        "{:?}",
        out.errors
    );
    check(&out, 0, 60 * S);
    assert!(!out.documents[0].is_empty());
    assert!(out.documents.last().unwrap().is_empty());

    // Text-free always-active content is dropped once at parse time: no per-interval cost.
    let x = always_active_plus_cues("", &"<br/>".repeat(40_000), 9_000);
    let (out, took) = timed(&[seg(0, 60, 0, &x)], &place(0, 60, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 0, 60 * S);
}

#[test]
fn review2_blank_text_is_free_and_bytes_are_metered() {
    // A blank `<p>` of 760000 spaces plus 7000 text-free timed divs: 11.6 s in release with
    // 0 errors, because the work budget counted text nodes, not bytes.
    let mut body = format!("<div><p>{}</p></div>", " ".repeat(760_000));
    for k in 0..7000 {
        body.push_str(&format!(
            r#"<div begin="{}ms" end="{}ms"/>"#,
            2 * k + 1,
            2 * k + 2
        ));
    }
    let x =
        format!(r#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="sv"><body>{body}</body></tt>"#);
    assert!(x.len() < xml::MAX_INPUT_BYTES);
    let (out, took) = timed(&[seg(0, 60, 0, &x)], &place(0, 60, 0));
    assert!(took < BOUND, "took {took:?}");
    // Nothing visible anywhere: no errors, only empty documents.
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 0, 60 * S);
    assert!(out.documents.iter().all(|d| d.is_empty()));
    assert_eq!(out.documents.len(), 12);

    // The same with visible text and 7000 visible cues: collapsed to "a ", within budget.
    let mut body = format!("<div><p>a{}</p>", " ".repeat(760_000));
    for k in 0..7000 {
        body.push_str(&format!(
            r#"<p begin="{}ms" end="{}ms">c</p>"#,
            2 * k + 1,
            2 * k + 2
        ));
    }
    body.push_str("</div>");
    let x =
        format!(r#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="sv"><body>{body}</body></tt>"#);
    let (out, took) = timed(&[seg(0, 60, 0, &x)], &place(0, 60, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 0, 60 * S);

    // Preserved whitespace is real content: 60000 bytes per document x 14000 documents is
    // metered in bytes and stopped by the budget.
    let mut body = format!(
        r#"<div><p xml:space="preserve">a{}</p>"#,
        " ".repeat(60_000)
    );
    for k in 0..7000 {
        body.push_str(&format!(
            r#"<p begin="{}ms" end="{}ms">c</p>"#,
            2 * k + 1,
            2 * k + 2
        ));
    }
    body.push_str("</div>");
    let x =
        format!(r#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="sv"><body>{body}</body></tt>"#);
    let (out, took) = timed(&[seg(0, 60, 0, &x)], &place(0, 60, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(
        matches!(
            out.errors[..],
            [SegmentError {
                error: TtmlError::WorkBudget { .. },
                ..
            }]
        ),
        "{:?}",
        out.errors
    );
    check(&out, 0, 60 * S);
}

#[test]
fn many_short_cues_and_many_segments_stay_linear() {
    // 25000 1 ms cues in one segment: 50000 intervals of small documents.
    let mut body = String::from("<div>");
    for i in 0..25_000 {
        body.push_str(&format!(
            r#"<p begin="{}ms" end="{}ms">x</p>"#,
            2 * i,
            2 * i + 1
        ));
    }
    body.push_str("</div>");
    let x = tt("", &body);
    assert!(x.len() < xml::MAX_INPUT_BYTES);
    let (out, took) = timed(&[seg(0, 60, 0, &x)], &place(0, 60, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 0, 60 * S);

    // 3600 one-second segments (no per-interval search over segments).
    let docs: Vec<String> = (0..3600)
        .map(|i| {
            tt(
                "",
                &format!(r#"<div><p begin="0.1s" end="0.9s">n{i}</p></div>"#),
            )
        })
        .collect();
    let segs: Vec<TtmlInput> = docs
        .iter()
        .enumerate()
        .map(|(i, d)| seg(i as i64, i as i64 + 1, i as i64, d))
        .rev()
        .collect();
    let (out, took) = timed(&segs, &place(0, 3600, 0));
    assert!(took < BOUND * 2, "took {took:?}");
    assert!(out.errors.is_empty());
    check(&out, 0, 3600 * S);
    // Empty gaps merge across segment boundaries: [0, 0.1), then text/empty per second.
    assert_eq!(out.documents.len(), 2 * 3600 + 1);
}

#[test]
fn deep_nesting_and_namespaces_parse_fast() {
    // Maximum depth with in-scope namespace bindings at every level, repeated to fill the
    // input: prefix lookups are bounded by the in-scope cap.
    let mut unit = String::new();
    for i in 0..(xml::MAX_NS_IN_SCOPE - 4) {
        unit.push_str(&format!(r#"<span xmlns:n{i}="urn:{i}" n{i}:a="1">"#));
    }
    unit.push('x');
    for _ in 0..(xml::MAX_NS_IN_SCOPE - 4) {
        unit.push_str("</span>");
    }
    let mut body = String::from(r#"<div><p begin="0s" end="1s">"#);
    while body.len() + unit.len() < 900_000 {
        body.push_str(&unit);
    }
    body.push_str("</p></div>");
    let x = tt("", &body);
    let took = timed_parse(&x);
    assert!(took < BOUND, "took {took:?}");
    let (out, took) = timed(&[seg(0, 2, 0, &x)], &place(0, 2, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(matches!(
        out.errors[..],
        [SegmentError {
            error: TtmlError::DocumentTooLarge { .. },
            ..
        }]
    ));
}

#[test]
fn hour_long_programme_in_one_segment_is_within_budget() {
    // ~3000 pretty-printed cues over an hour with a realistic head: no budget error.
    let mut head = String::from("\n<styling>\n");
    for i in 0..50 {
        head.push_str(&format!(
            "  <style xml:id=\"s{i}\" tts:color=\"#ffffff\" tts:fontSize=\"100%\" tts:fontFamily=\"proportionalSansSerif\"/>\n"
        ));
    }
    head.push_str("</styling>\n<layout>\n");
    for i in 0..10 {
        head.push_str(&format!(
            "  <region xml:id=\"r{i}\" tts:origin=\"10% 80%\" tts:extent=\"80% 20%\" tts:displayAlign=\"after\"/>\n"
        ));
    }
    head.push_str("</layout>\n");
    let mut body = String::from("\n<div>\n");
    for i in 0..3000 {
        body.push_str(&format!(
            "  <p begin=\"{}ms\" end=\"{}ms\" region=\"r{}\"><span style=\"s{}\">Line {i} with some dialogue</span><br/><span style=\"s{}\">and a second line of text here</span></p>\n",
            i * 1200,
            i * 1200 + 1000,
            i % 10,
            i % 50,
            (i + 1) % 50
        ));
    }
    body.push_str("</div>\n");
    let x = tt(&head, &body);
    let (out, took) = timed(&[seg(0, 3600, 0, &x)], &place(0, 3600, 0));
    assert!(took < BOUND, "took {took:?}");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    check(&out, 0, 3600 * S);
    let t = texts(&out);
    assert_eq!(t[1], (1000, 1200, String::new()));
    assert_eq!(
        t[2],
        (
            1200,
            2200,
            "Line 1 with some dialogueand a second line of text here".into()
        )
    );
    let used = render::work_used(&[seg(0, 3600, 0, &x)], &place(0, 3600, 0));
    eprintln!("hour-long programme: {used} of {MAX_SEGMENT_WORK} work units");
    assert!(used < MAX_SEGMENT_WORK / 4, "{used}");
}
