//! Document-level tests: inheritance, re-timing, clipping, 5 s split, empty fill, pruning,
//! malformed input.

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
        xml,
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
        assert!(d.xml.len() <= MAX_TTML_DOCUMENT_BYTES);
        let f = d.pes_data_field().unwrap();
        assert_eq!(f[..6], (d.begin_ns as u64 / 100_000).to_be_bytes()[2..]);
        if d.empty {
            assert_eq!(d.xml, EMPTY_DOCUMENT);
        } else {
            let p = TtmlDocument::parse(&d.xml).expect("output re-parses");
            let iv = p.intervals();
            assert_eq!(iv[0].0, "body");
            assert_eq!((iv[0].1, iv[0].2), (d.begin_ns, Some(d.end_ns)));
        }
    }
}

fn texts(out: &ItemSubtitles) -> Vec<(i64, i64, String)> {
    out.documents
        .iter()
        .map(|d| {
            let mut t = String::new();
            if !d.empty {
                let unprefixed = d.xml.replace("<tt:", "<").replace("</tt:", "</");
                let mut rest = unprefixed.as_str();
                while let Some(i) = rest.find("<p") {
                    let open_end = rest[i..].find('>').unwrap() + i + 1;
                    let close = rest[open_end..].find("</p>").unwrap() + open_end;
                    if !t.is_empty() {
                        t.push('|');
                    }
                    let inner = &rest[open_end..close];
                    // strip tags
                    let mut depth = 0;
                    for c in inner.chars() {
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
    let bad_rate = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:frameRate="0"/>"#;
    assert!(TtmlDocument::parse(bad_rate).is_err());
    let two_bodies = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body/><body/></tt>"#;
    assert!(TtmlDocument::parse(two_bodies).is_err());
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
    let first = &out.documents[0].xml;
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
    // No segments at all: empty documents only.
    let out = item_documents(&[], &place(0, 11, 0)).unwrap();
    check(&out, 0, 11 * S);
    assert_eq!(out.documents.len(), 3);
    assert!(out.documents.iter().all(|d| d.empty));
}

#[test]
fn merges_intervals_with_identical_content() {
    // The untimed-text-free <p> creates change points that do not change what is shown.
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
fn keeps_referenced_styles_and_regions_only() {
    let head = r#"<styling><style xml:id="s1" style="s3" tts:color="white"/><style xml:id="s2" tts:color="red"/><style xml:id="s3" tts:fontSize="100%"/></styling><layout><region xml:id="r1" tts:origin="10% 80%"/><region xml:id="r2" style="s2"/></layout><metadata xmlns="http://www.w3.org/ns/ttml#metadata">m</metadata>"#;
    let x = tt(
        head,
        r#"<div><p begin="0s" end="1s" style="s1" region="r1">One</p><p begin="2s" end="3s" region="r2">Two &amp; <span style="s3">three</span></p></div>"#,
    );
    let out = item_documents(&[seg(0, 3, 0, &x)], &place(0, 3, 0)).unwrap();
    check(&out, 0, 3 * S);
    let one = &out.documents[0].xml;
    assert!(one.contains(r#"xml:id="s1""#) && one.contains(r#"xml:id="s3""#));
    assert!(!one.contains(r#"xml:id="s2""#) && !one.contains(r#"xml:id="r2""#));
    assert!(one.contains(r#"xml:id="r1""#));
    assert!(one.contains("<metadata"), "other head content kept");
    assert!(one.contains(r#"xmlns:tts="http://www.w3.org/ns/ttml#styling""#));
    let two = &out.documents[2].xml;
    assert!(two.contains(r#"xml:id="r2""#) && two.contains(r#"xml:id="s2""#));
    assert!(two.contains(r#"xml:id="s3""#) && !two.contains(r#"xml:id="s1""#));
    assert!(two.contains("Two &amp; <span style=\"s3\">three</span>"));
    assert!(out.documents[1].empty);

    // No region referenced: all regions stay (content would otherwise change region).
    let x = tt(head, r#"<div><p begin="0s" end="1s">Plain</p></div>"#);
    let out = item_documents(&[seg(0, 1, 0, &x)], &place(0, 1, 0)).unwrap();
    let d = &out.documents[0].xml;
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
    for p in [place(5, 5, 0), place(6, 5, 0), place(0, 5, -1)] {
        assert!(matches!(
            item_documents(&[], &p),
            Err(TtmlError::Placement(_))
        ));
    }
}

#[test]
fn empty_documents_cover_gaps() {
    let v = empty_documents(1500 * MS, 12 * S);
    assert_eq!(
        v.iter()
            .map(|d| (d.begin_ns / MS, d.end_ns / MS))
            .collect::<Vec<_>>(),
        vec![(1500, 6500), (6500, 11_500), (11_500, 12_000)]
    );
    assert!(v.iter().all(|d| d.empty && d.xml == EMPTY_DOCUMENT));
    assert!(empty_documents(5 * S, 5 * S).is_empty());
    assert!(empty_documents(6 * S, 5 * S).is_empty());
    assert_eq!(empty_documents(-S, S).len(), 1);
    // Rounding up to whole ms at the end of the i64 range does not overflow.
    assert_eq!(empty_documents(i64::MAX - 3 * S, i64::MAX).len(), 1);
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
    let d = &out.documents[1].xml;
    assert!(d.contains(r#"<tt:body style="def" begin="00:01:00.500" end="00:01:02.000">"#));
    assert!(d.contains("ebuttm:conformsToStandard"));
    assert!(d.contains(r#"xml:id="wb""#) && d.contains(r#"xml:id="bottom""#));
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
                    assert!(out.documents.iter().all(|d| d.empty));
                }
            }
        }
    }
    // Byte substitutions in the timing area.
    let x = samples[1].as_bytes();
    for i in 0..x.len() {
        for &rep in b"0:.sft-\"<" {
            let mut v = x.to_vec();
            v[i] = rep;
            if let Ok(s) = std::str::from_utf8(&v) {
                let out = item_documents(&[seg(0, 10, 0, s)], &place(0, 10, 0)).unwrap();
                check(&out, 0, 10 * S);
            }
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
            xml: &huge,
        },
        TtmlInput {
            start_ns: -5,
            end_ns: 5,
            ts_offset_ns: i64::MIN,
            object_range_ns: None,
            xml: &huge,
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

#[test]
fn too_many_cues_is_reported_not_slow() {
    let mut body = String::from("<div>");
    for i in 0..(MAX_CHANGE_POINTS / 2 + 1) {
        body.push_str(&format!(r#"<p begin="{i}ms" end="{}ms">x</p>"#, i + 1));
    }
    body.push_str("</div>");
    let x = tt("", &body);
    let out = item_documents(&[seg(0, 60, 0, &x)], &place(0, 60, 0)).unwrap();
    assert!(matches!(
        out.errors[..],
        [SegmentError {
            error: TtmlError::Unsupported(_),
            ..
        }]
    ));
    check(&out, 0, 60 * S);
}
