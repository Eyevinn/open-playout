//! Link-header parsing (RFC 9725 `rel="ice-server"`), URL escaping for webrtcbin `turn://` URLs, client-side TLS shim (openssl s_client).
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct IceSrv {
    pub url: String,
    pub username: Option<String>,
    pub credential: Option<String>,
}

pub fn parse_links(values: &[&str]) -> Vec<IceSrv> {
    let mut out = Vec::new();
    for v in values {
        for item in split_link_items(v) {
            if let Some(s) = parse_item(&item) {
                out.push(s);
            }
        }
    }
    out
}

fn split_link_items(v: &str) -> Vec<String> {
    let (mut items, mut cur, mut inq, mut ina) = (Vec::new(), String::new(), false, false);
    let mut prev = ' ';
    for c in v.chars() {
        match c {
            '"' if prev != '\\' => inq = !inq,
            '<' if !inq => ina = true,
            '>' if !inq => ina = false,
            ',' if !inq && !ina => {
                items.push(std::mem::take(&mut cur));
                prev = c;
                continue;
            }
            _ => {}
        }
        cur.push(c);
        prev = c;
    }
    if !cur.trim().is_empty() {
        items.push(cur);
    }
    items
}

fn parse_item(item: &str) -> Option<IceSrv> {
    let item = item.trim();
    let end = item.find('>')?;
    let url = item.strip_prefix('<')?.get(..end - 1)?.to_string();
    let mut rel_ice = false;
    let (mut username, mut credential) = (None, None);
    let mut rest = &item[end + 1..];
    while let Some(i) = rest.find(';') {
        rest = &rest[i + 1..];
        let eq = rest.find('=')?;
        let key = rest[..eq].trim().to_ascii_lowercase();
        let after = &rest[eq + 1..];
        let (val, consumed) = if let Some(q) = after.strip_prefix('"') {
            let (mut v, mut esc, mut n) = (String::new(), false, 0);
            for (idx, c) in q.char_indices() {
                n = idx + 1;
                if esc {
                    v.push(c);
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == '"' {
                    break;
                } else {
                    v.push(c);
                }
            }
            (v, 1 + n)
        } else {
            let e = after.find(';').unwrap_or(after.len());
            (after[..e].trim().to_string(), e)
        };
        rest = &after[consumed.min(after.len())..];
        match key.as_str() {
            "rel" => rel_ice = val.split_whitespace().any(|r| r == "ice-server"),
            "username" => username = Some(val),
            "credential" => credential = Some(val),
            _ => {}
        }
    }
    rel_ice.then_some(IceSrv {
        url,
        username,
        credential,
    })
}

pub fn pct(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// `turn:host:port?transport=tcp` -> (scheme, host, port, query)
pub fn split_url(url: &str) -> Option<(String, String, u16, String)> {
    let (scheme, rest) = url.split_once(':')?;
    let (hp, q) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, port) = match hp.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h.to_string(), p.parse().ok()?),
        _ => (
            hp.to_string(),
            if scheme == "turns" || scheme == "stuns" {
                5349
            } else {
                3478
            },
        ),
    };
    Some((
        scheme.to_string(),
        host.trim_matches(|c| c == '[' || c == ']').to_string(),
        port,
        q.to_string(),
    ))
}

/// Loopback TCP listener that wraps every accepted connection in real TLS to `host:port` by spawning `openssl s_client` (verifies the chain
/// against `ca` and the host name / IP). libnice 0.1.24 speaks "ssltcp" pseudo-TLS for `turns:`, so a real-TLS client needs this hop (M4 D6).
pub struct TlsShim {
    pub port: u16,
    stop: Arc<AtomicBool>,
}

impl TlsShim {
    pub fn start(host: &str, port: u16, ca: Option<String>) -> Result<TlsShim, String> {
        let l = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        l.set_nonblocking(true).ok();
        let lp = l.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let host = host.to_string();
        std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                match l.accept() {
                    Ok((c, _)) => {
                        let _ = c.set_nonblocking(false); // BSD/macOS: accepted sockets inherit O_NONBLOCK
                        let (h, ca) = (host.clone(), ca.clone());
                        std::thread::spawn(move || {
                            let _ = pump(c, &h, port, ca);
                        });
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
        });
        Ok(TlsShim { port: lp, stop })
    }
}
impl Drop for TlsShim {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn pump(client: TcpStream, host: &str, port: u16, ca: Option<String>) -> std::io::Result<()> {
    let mut cmd = Command::new("openssl");
    cmd.args([
        "s_client",
        "-quiet",
        "-connect",
        &format!("{host}:{port}"),
        "-servername",
        host,
        "-verify_return_error",
    ]);
    if host.parse::<std::net::IpAddr>().is_ok() {
        cmd.args(["-verify_ip", host]);
    } else {
        cmd.args(["-verify_hostname", host]);
    }
    if let Some(ca) = &ca {
        cmd.args(["-CAfile", ca, "-no-CApath", "-no-CAstore"]);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut cin = child.stdin.take().unwrap();
    let mut cout = child.stdout.take().unwrap();
    let mut c2 = client.try_clone()?;
    let t = std::thread::spawn(move || {
        let mut b = [0u8; 16384];
        while let Ok(n) = cout.read(&mut b) {
            if n == 0 || c2.write_all(&b[..n]).is_err() {
                break;
            }
        }
        let _ = c2.shutdown(std::net::Shutdown::Both);
    });
    let mut c1 = client;
    let mut b = [0u8; 16384];
    while let Ok(n) = c1.read(&mut b) {
        if n == 0 || cin.write_all(&b[..n]).and_then(|_| cin.flush()).is_err() {
            break;
        }
    }
    drop(cin);
    let _ = child.kill();
    let _ = child.wait();
    let _ = t.join();
    Ok(())
}
