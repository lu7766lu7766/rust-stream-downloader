//! 簡易 HLS (m3u8) 播放清單解析器。
use anyhow::{bail, Result};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct Variant {
    pub bandwidth: u64,
    pub pixels: u64,
    pub uri: String,
    pub audio: Option<String>,
    pub resolution: String,
}

#[derive(Clone, Debug)]
pub struct Rendition {
    pub kind: String,
    pub group: String,
    pub uri: Option<String>,
    pub default: bool,
}

#[derive(Clone, Debug)]
pub struct Key {
    pub method: String,
    pub uri: Option<String>,
    pub iv: Option<[u8; 16]>,
    pub keyformat: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub struct ByteRange {
    pub len: u64,
    pub off: u64,
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub uri: String,
    pub seq: u64,
    pub key: Option<Key>,
    pub range: Option<ByteRange>,
}

#[derive(Clone, Debug, Default)]
pub struct MediaPlaylist {
    pub segments: Vec<Segment>,
    pub map: Option<(String, Option<ByteRange>)>,
    pub endlist: bool,
    pub target: f64,
}

pub enum Playlist {
    Master {
        variants: Vec<Variant>,
        renditions: Vec<Rendition>,
    },
    Media(MediaPlaylist),
}

pub fn resolve(base: &str, u: &str) -> String {
    match url::Url::parse(base).and_then(|b| b.join(u)) {
        Ok(x) => x.to_string(),
        Err(_) => u.to_string(),
    }
}

pub fn parse_attrs(s: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    let c: Vec<char> = s.chars().collect();
    let n = c.len();
    let mut i = 0;
    while i < n {
        let start = i;
        while i < n && c[i] != '=' && c[i] != ',' {
            i += 1;
        }
        let key: String = c[start..i].iter().collect::<String>().trim().to_uppercase();
        if i >= n || c[i] == ',' {
            i += 1;
            continue;
        }
        i += 1; // '='
        let val: String;
        if i < n && c[i] == '"' {
            i += 1;
            let vs = i;
            while i < n && c[i] != '"' {
                i += 1;
            }
            val = c[vs..i.min(n)].iter().collect();
            while i < n && c[i] != ',' {
                i += 1;
            }
            i += 1;
        } else {
            let vs = i;
            while i < n && c[i] != ',' {
                i += 1;
            }
            val = c[vs..i].iter().collect::<String>().trim().to_string();
            i += 1;
        }
        if !key.is_empty() {
            m.insert(key, val);
        }
    }
    m
}

fn parse_br(s: &str) -> Option<(u64, Option<u64>)> {
    let s = s.trim().trim_matches('"');
    match s.split_once('@') {
        Some((l, o)) => Some((l.trim().parse().ok()?, Some(o.trim().parse().ok()?))),
        None => Some((s.parse().ok()?, None)),
    }
}

fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let h = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    if h.len() > 32 || h.is_empty() {
        return None;
    }
    let h = format!("{:0>32}", h);
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

pub fn parse(text: &str, base: &str) -> Result<Playlist> {
    let text = text.trim_start_matches('\u{feff}');
    if !text.trim_start().starts_with("#EXTM3U") {
        bail!("不是有效的 m3u8 播放清單");
    }
    let lines: Vec<&str> = text.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();

    if lines.iter().any(|l| l.starts_with("#EXT-X-STREAM-INF")) {
        let mut variants = vec![];
        let mut renditions = vec![];
        let mut pending: Option<HashMap<String, String>> = None;
        for l in &lines {
            if let Some(rest) = l.strip_prefix("#EXT-X-STREAM-INF:") {
                pending = Some(parse_attrs(rest));
            } else if let Some(rest) = l.strip_prefix("#EXT-X-MEDIA:") {
                let a = parse_attrs(rest);
                renditions.push(Rendition {
                    kind: a.get("TYPE").cloned().unwrap_or_default(),
                    group: a.get("GROUP-ID").cloned().unwrap_or_default(),
                    uri: a.get("URI").map(|u| resolve(base, u)),
                    default: a
                        .get("DEFAULT")
                        .map(|d| d.eq_ignore_ascii_case("YES"))
                        .unwrap_or(false),
                });
            } else if !l.starts_with('#') {
                if let Some(a) = pending.take() {
                    let res = a.get("RESOLUTION").cloned().unwrap_or_default();
                    let pixels = res
                        .split_once(['x', 'X'])
                        .and_then(|(w, h)| Some(w.parse::<u64>().ok()? * h.parse::<u64>().ok()?))
                        .unwrap_or(0);
                    variants.push(Variant {
                        bandwidth: a.get("BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0),
                        pixels,
                        uri: resolve(base, l),
                        audio: a.get("AUDIO").cloned(),
                        resolution: res,
                    });
                }
            }
        }
        if variants.is_empty() {
            bail!("播放清單中沒有可用的畫質");
        }
        return Ok(Playlist::Master { variants, renditions });
    }

    let mut pl = MediaPlaylist {
        target: 6.0,
        ..Default::default()
    };
    let mut seq: u64 = 0;
    let mut key: Option<Key> = None;
    let mut range: Option<ByteRange> = None;
    let mut last_end: u64 = 0;
    for l in &lines {
        if let Some(r) = l.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = r.trim().parse().unwrap_or(0);
        } else if let Some(r) = l.strip_prefix("#EXT-X-TARGETDURATION:") {
            pl.target = r.trim().parse().unwrap_or(6.0);
        } else if let Some(r) = l.strip_prefix("#EXT-X-KEY:") {
            let a = parse_attrs(r);
            let method = a
                .get("METHOD")
                .cloned()
                .unwrap_or_else(|| "NONE".into())
                .to_uppercase();
            key = if method == "NONE" {
                None
            } else {
                Some(Key {
                    method,
                    uri: a.get("URI").map(|u| resolve(base, u)),
                    iv: a.get("IV").and_then(|v| parse_iv(v)),
                    keyformat: a.get("KEYFORMAT").cloned(),
                })
            };
        } else if let Some(r) = l.strip_prefix("#EXT-X-MAP:") {
            let a = parse_attrs(r);
            if let Some(u) = a.get("URI") {
                let br = a
                    .get("BYTERANGE")
                    .and_then(|b| parse_br(b))
                    .map(|(len, off)| ByteRange { len, off: off.unwrap_or(0) });
                pl.map = Some((resolve(base, u), br));
            }
        } else if let Some(r) = l.strip_prefix("#EXT-X-BYTERANGE:") {
            if let Some((len, off)) = parse_br(r) {
                let off = off.unwrap_or(last_end);
                range = Some(ByteRange { len, off });
                last_end = off + len;
            }
        } else if l.starts_with("#EXT-X-ENDLIST") {
            pl.endlist = true;
        } else if !l.starts_with('#') {
            pl.segments.push(Segment {
                uri: resolve(base, l),
                seq,
                key: key.clone(),
                range: range.take(),
            });
            seq += 1;
        }
    }
    Ok(Playlist::Media(pl))
}
