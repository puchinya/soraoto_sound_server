//! Gets a file that an instrument offers. The place, the size and the hash come from the instrument, never from a site.
use crate::shelf::{Answer, Shelf, hex, invalid, now};
use protocol::{Failure, Value, status};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// The user agreed to the terms, whose texts `read` gives by their file. `share` tells how much is there.
pub fn get(shelf: &Shelf, slot: &str, name: &str, read: impl Fn(&str) -> Option<String>, stop: &AtomicBool, share: impl Fn(f64)) -> Answer {
    let offer = shelf.offer(slot, name)?;
    let text = |key| offer.get(key).text().unwrap_or_default();
    if let Some(reason) = offer.get("unavailable").text() {
        return Err(invalid(reason));
    }
    let terms = offer.get("terms").list();
    let texts: Vec<_> = terms.iter().filter_map(|t| read(t.get("file").text()?).filter(|t| !t.trim().is_empty())).collect();
    if terms.is_empty() || texts.len() != terms.len() {
        return Err(invalid(format!("{name}: its terms are missing")));
    }
    let (path, size, url) = (format!("{slot}/{name}"), offer.get("size").int().unwrap_or(0) as u64, text("url"));
    let safe = url.starts_with("https://") || url.starts_with("http://127.0.0.1:");
    if !safe {
        return Err(invalid(format!("{url} is not safe")));
    }
    shelf.may(&path, size)?;
    let part = shelf.part(text("sha256"));
    // One that stopped before goes on where it was.
    let (mut hash, mut have) = (Sha256::new(), 0);
    if let Ok(mut f) = fs::File::open(&part) {
        have = io::copy(&mut f, &mut hash)?;
    }
    if have < size {
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_connect(Some(Duration::from_secs(20))).timeout_recv_response(Some(Duration::from_secs(60))).build().into();
        let mut ask = agent.get(url).header("user-agent", "sound-server");
        if have > 0 {
            ask = ask.header("range", format!("bytes={have}-"));
        }
        let answer = ask.call().map_err(|e| Failure::new(status::INTERNAL, format!("{name}: {e}")))?;
        let mut file = if have > 0 && answer.status() == 206 {
            fs::File::options().append(true).open(&part)?
        } else {
            (hash, have) = (Sha256::new(), 0);
            fs::File::create(&part)?
        };
        let (mut body, mut buffer) = (answer.into_body().into_reader(), vec![0; 256 << 10]);
        loop {
            if stop.load(Ordering::Relaxed) {
                // The user does not want it. Nothing of it stays.
                drop(file);
                fs::remove_file(&part)?;
                return Err(Failure::new(status::CANCELLED, "not needed any more"));
            }
            let n = body.read(&mut buffer).map_err(|e| Failure::new(status::INTERNAL, format!("{name}: {e}")))?;
            if n == 0 {
                break;
            }
            have += n as u64;
            if have > size {
                break;
            }
            file.write_all(&buffer[..n])?;
            hash.update(&buffer[..n]);
            share(have as f64 / size as f64);
        }
    }
    let sha256 = hex(&hash.finalize());
    if have < size {
        return Err(Failure::new(status::INTERNAL, format!("{name}: only {have} of {size} bytes came")));
    }
    if have > size || sha256 != text("sha256") {
        fs::remove_file(&part)?;
        return Err(Failure::new(status::INTERNAL, format!("{name}: the file is not the one that was expected")));
    }
    let agreed: Vec<Json> = terms.iter().zip(&texts).map(|(t, text)| json!({ "title": t.get("title").text(), "url": t.get("url").text(), "text": text })).collect();
    let credits: Vec<_> = offer.get("credits").list().iter().filter_map(Value::text).collect();
    let consent = json!({ "at": now(), "url": url, "sha256": sha256, "terms": agreed, "credits": credits });
    match offer.get("entry").text() {
        None => shelf.put(&path, &part, sha256, Some(consent)),
        // One file of a tar.gz.
        Some(entry) => {
            let whole = shelf.part(&format!("{sha256}.entry"));
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(&part)?));
            let mut found = None;
            for e in archive.entries()? {
                let mut e = e?;
                if e.path()?.to_str() == Some(entry) && e.header().entry_type().is_file() {
                    let mut out = fs::File::create(&whole)?;
                    io::copy(&mut e, &mut out)?;
                    found = Some(crate::shelf::hash_file(&whole)?);
                    break;
                }
            }
            let done = shelf.put(&path, &whole, found.ok_or_else(|| invalid(format!("{name}: {entry} is not in it")))?, Some(consent));
            fs::remove_file(&part)?;
            done
        }
    }
}
