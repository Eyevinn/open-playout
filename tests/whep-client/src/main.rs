//! whep-client: headless WHEP viewer for Open Playout M4 QA (webrtcbin recvonly, JSON report), plus `mock-server` (a tiny WHEP server used to
//! self-test this client and the TURN harness without the product).
//!
//! Usage: whep-client view --url http://127.0.0.1:8080 [flags]      (alias: no subcommand)
//!   --token T            Authorization: Bearer (also WHEP_CLIENT_TOKEN env)
//!   --policy all|relay|auto   ICE transport policy (auto = server's X-Ice-Transport-Policy; default auto)
//!   --hold SECS          media time after connect (default 10)
//!   --turns-ca FILE      CA for turns: URLs (client-side real-TLS shim through `openssl s_client`)
//!   --trickle            send the offer without candidates, deliver them via PATCH (TURN credentials may come from the POST response)
//!   --ice-restart-after S  ICE restart via PATCH after S seconds of media
//!   --no-delete          drop abruptly (no DELETE)
//!   --churn N            N sessions in a row (connect, hold, delete); report is {"sessions":[...]}
//!   --loopback           add 127.0.0.1 host candidate (pair with server WHEP_ICE_LOOPBACK=1)
//!   --ignore-link        do not apply ice servers from Link headers (host candidates only)
//!   --epoch-ms MS [--ref-fps 25]  unix ms at which the program frame counter was 0 -> latency = arrival - (epoch + counter/fps)
//!   --expect-size WxH  --expect-pair relay  --min-frames N  --offer-file F  --connect-timeout S  --gather-timeout S
//!   --report FILE        write the JSON report there (always also printed to stdout)
//! Exit: 0 session(s) ok, 1 not ok (see "errors"/"stage" in the report), 2 usage.
//!   whep-client offer            print a recvonly H.264(PT102)+Opus(PT109) offer SDP (no network) for raw-HTTP tests
//!   whep-client mock-server --port 18080 [--turn-url URL [--link-url URL] [--hide-server-urls] --turn-user U --turn-cred C --policy relay --token T]
#![allow(clippy::type_complexity, clippy::unit_arg)] // test-only tool
mod barcode;
mod http;
mod ice;
mod mock;
mod session;

use serde_json::json;

fn usage(msg: &str) -> ! {
    eprintln!("whep-client: {msg}\n(see the header of tests/whep-client/src/main.rs)");
    std::process::exit(2)
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let sub = if args.first().map(|a| !a.starts_with("--")).unwrap_or(false) {
        args.remove(0)
    } else {
        "view".into()
    };
    let mut it = args.into_iter();
    let mut kv: Vec<(String, String)> = vec![];
    let mut flags: Vec<String> = vec![];
    while let Some(a) = it.next() {
        let k = a.trim_start_matches("--").to_string();
        if [
            "trickle",
            "no-delete",
            "ignore-link",
            "hide-server-urls",
            "loopback",
        ]
        .contains(&k.as_str())
        {
            flags.push(k);
        } else {
            let v = it
                .next()
                .unwrap_or_else(|| usage(&format!("missing value for {a}")));
            kv.push((k, v));
        }
    }
    let get = |k: &str| {
        kv.iter()
            .rev()
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.clone())
    };
    let num = |k: &str, d: f64| {
        get(k)
            .map(|v| {
                v.parse::<f64>()
                    .unwrap_or_else(|_| usage(&format!("bad number for --{k}")))
            })
            .unwrap_or(d)
    };
    if sub == "mock-server" {
        let port = get("port").and_then(|p| p.parse().ok()).unwrap_or(18080);
        let mut all = kv.clone();
        all.extend(flags.iter().map(|f| (f.clone(), String::new())));
        mock::run(&all, port);
        return;
    }
    if sub == "restart-probe" {
        println!("{}", session::restart_probe());
        return;
    }
    if sub == "offer" {
        match session::make_offer() {
            Ok(t) => print!("{t}"),
            Err(e) => {
                eprintln!("offer: {e}");
                std::process::exit(1)
            }
        }
        return;
    }
    if sub != "view" {
        usage(&format!("unknown subcommand {sub}"));
    }
    let size = get("expect-size").map(|s| {
        let (w, h) = s
            .split_once('x')
            .unwrap_or_else(|| usage("--expect-size WxH"));
        (w.parse().unwrap_or(0), h.parse().unwrap_or(0))
    });
    let cfg = session::Cfg {
        url: get("url").unwrap_or_else(|| usage("--url required")),
        token: get("token").or_else(|| std::env::var("WHEP_CLIENT_TOKEN").ok()),
        policy: get("policy").unwrap_or_else(|| "auto".into()),
        hold: num("hold", 10.0),
        turns_ca: get("turns-ca"),
        trickle: flags.iter().any(|f| f == "trickle"),
        ice_restart_after: get("ice-restart-after").map(|v| {
            v.parse()
                .unwrap_or_else(|_| usage("bad --ice-restart-after"))
        }),
        no_delete: flags.iter().any(|f| f == "no-delete"),
        ignore_link: flags.iter().any(|f| f == "ignore-link"),
        connect_timeout: num("connect-timeout", 20.0),
        gather_timeout: num("gather-timeout", 8.0),
        epoch_ms: get("epoch-ms").map(|v| v.parse().unwrap_or_else(|_| usage("bad --epoch-ms"))),
        ref_fps: num("ref-fps", 25.0),
        expect_size: size,
        min_frames: num("min-frames", 1.0) as u64,
        expect_pair: get("expect-pair"),
        offer_file: get("offer-file"),
        loopback: flags.iter().any(|f| f == "loopback"),
    };
    let churn = num("churn", 0.0) as u32;
    let (report, ok) = if churn > 0 {
        let mut v = vec![];
        let mut all = true;
        for i in 0..churn {
            let r = session::run(&cfg);
            all &= r["ok"].as_bool().unwrap_or(false);
            eprintln!("churn {}/{}: ok={}", i + 1, churn, r["ok"]);
            v.push(r);
        }
        (json!({"ok": all, "churn": churn, "sessions": v}), all)
    } else {
        let r = session::run(&cfg);
        let ok = r["ok"].as_bool().unwrap_or(false);
        (r, ok)
    };
    let text = serde_json::to_string_pretty(&report).unwrap();
    if let Some(f) = get("report") {
        std::fs::write(f, &text).ok();
    }
    println!("{text}");
    std::process::exit(if ok { 0 } else { 1 });
}
