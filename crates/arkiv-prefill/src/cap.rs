//! Capping prefilled expiries: rewriting the parts so no entity expires after
//! a given block.
//!
//! Prefilled entities live from block 0, so an entity's lifetime is its
//! `$expiresAt`. A line whose `$expiresAt` is above the cap gets the cap,
//! written as it was (number or string); every other line is kept byte for
//! byte. A part is rewritten only if one of its lines changed, beside itself
//! and renamed over itself, so a crash leaves the old part or the new one.
//!
//! Parts are capped in parallel, one per core at a time. A worker holds one
//! line, at most [`MAX_LINE_BYTES`], plus its reader's and writer's buffers, so
//! memory is bounded by the number of cores, not the size of the parts.
//!
//! A rewritten part changes its archive's hash, so the archives must then be
//! prefilled into an empty store, and block 0 comes out different.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use eyre::{Result, WrapErr, bail, eyre};
use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::value::RawValue;

use crate::{Archive, MAX_LINE_BYTES};

/// Cap every entity's `$expiresAt` in `archives` at `max`. Returns each part
/// that was rewritten, with how many of its lines were capped, in archive
/// order. On an error, the first failing part's in that order; parts other
/// workers finished may already be rewritten, and a rerun finishes the rest.
pub fn cap_expiry(archives: &[Archive], max: u64) -> Result<Vec<(PathBuf, usize)>> {
    let parts: Vec<&PathBuf> = archives.iter().flat_map(Archive::parts).collect();
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(parts.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<usize>>>> =
        Mutex::new(parts.iter().map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(part) = parts.get(i) else { break };
                    let result =
                        cap_part(part, max).wrap_err_with(|| format!("cap {}", part.display()));
                    let failed = result.is_err();
                    results.lock().expect("no worker panics holding it")[i] = Some(result);
                    if failed {
                        // Stop handing out parts: nothing new starts after an error.
                        next.store(parts.len(), Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let mut capped = Vec::new();
    for (part, result) in parts
        .into_iter()
        .zip(results.into_inner().expect("no panics"))
    {
        match result {
            Some(Ok(0)) | None => {}
            Some(Ok(n)) => capped.push((part.clone(), n)),
            Some(Err(error)) => return Err(error),
        }
    }
    Ok(capped)
}

fn cap_part(path: &Path, max: u64) -> Result<usize> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".cap-tmp");
    let temporary = PathBuf::from(temporary);
    let mut reader = BufReader::new(File::open(path)?).take(0);
    let mut writer = BufWriter::new(File::create(&temporary)?);
    let (mut buf, mut line, mut capped) = (Vec::new(), 0, 0);
    let result = (|| -> Result<()> {
        loop {
            // A line may hold at most MAX_LINE_BYTES, so one without its line
            // break cannot be read whole into memory.
            reader.set_limit(MAX_LINE_BYTES as u64 + 1);
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            line += 1;
            if buf.len() > MAX_LINE_BYTES {
                bail!("line {line}: longer than {MAX_LINE_BYTES} bytes");
            }
            match cap_line(&buf, max).map_err(|e| eyre!("line {line}: {e}"))? {
                Some(new) => {
                    writer.write_all(new.as_bytes())?;
                    capped += 1;
                }
                None => writer.write_all(&buf)?,
            }
            buf.clear();
        }
        writer.flush()?;
        writer.get_ref().sync_all()?;
        Ok(())
    })();
    if result.is_err() || capped == 0 {
        let _ = std::fs::remove_file(&temporary);
        return result.map(|()| 0);
    }
    std::fs::rename(&temporary, path)?;
    Ok(capped)
}

/// The line `raw` with its `$expiresAt` capped at `max`, or `None` if it
/// needs no change (a blank line, or an expiry at or below `max`). Only the
/// value's own text is replaced: key order, spacing and the line break stay.
fn cap_line(raw: &[u8], max: u64) -> Result<Option<String>> {
    if raw.trim_ascii().is_empty() {
        return Ok(None);
    }
    let line = std::str::from_utf8(raw).map_err(|e| eyre!("not UTF-8: {e}"))?;
    let fields: BTreeMap<String, &RawValue> =
        serde_json::from_str(line).map_err(|e| eyre!("not a JSON object: {e}"))?;
    let value = fields
        .get("$expiresAt")
        .ok_or_else(|| eyre!("missing field \"$expiresAt\""))?
        .get();
    let capped = match serde_json::from_str(value)? {
        Value::String(s) => match s.parse::<u64>() {
            Ok(at) if at > max => format!("\"{max}\""),
            Ok(_) => return Ok(None),
            Err(_) => bail!("\"$expiresAt\" is not a number: {s:?}"),
        },
        Value::Number(n) => match n.as_u64() {
            Some(at) if at > max => max.to_string(),
            Some(_) => return Ok(None),
            None => bail!("\"$expiresAt\" is not a number: {n}"),
        },
        v => bail!("\"$expiresAt\" is not a number: {v}"),
    };
    // `value` borrows from `line`: its exact span in it.
    let at = value.as_ptr() as usize - line.as_ptr() as usize;
    Ok(Some(format!(
        "{}{capped}{}",
        &line[..at],
        &line[at + value.len()..]
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Over the cap is capped, keeping string or number, key order and
    /// spacing; the rest, blank lines included, is kept byte for byte; an untouched part is not
    /// rewritten.
    #[test]
    fn caps_only_what_is_over() {
        let dir = tempfile::tempdir().unwrap();
        let over = "{\"kind\":\"str:a\", \"$expiresAt\" : \"900\",\"z\":\"str:$expiresAt\"}\n\n{ \"$expiresAt\": 10 }\n{\"$expiresAt\":901}";
        let under = "{\"$expiresAt\": 5}\n";
        std::fs::write(dir.path().join("a.jsonl"), over).unwrap();
        std::fs::write(dir.path().join("b.jsonl"), under).unwrap();
        std::fs::write(
            dir.path().join("index.json"),
            r#"{"version":1,"parts":["a.jsonl","b.jsonl"]}"#,
        )
        .unwrap();
        let archive = Archive::open(dir.path().join("index.json")).unwrap();

        let capped = cap_expiry(std::slice::from_ref(&archive), 100).unwrap();
        assert_eq!(capped, vec![(dir.path().join("a.jsonl"), 2)]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.jsonl")).unwrap(),
            "{\"kind\":\"str:a\", \"$expiresAt\" : \"100\",\"z\":\"str:$expiresAt\"}\n\n{ \"$expiresAt\": 10 }\n{\"$expiresAt\":100}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.jsonl")).unwrap(),
            under
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
        // A second pass has nothing to do.
        assert!(cap_expiry(&[archive], 100).unwrap().is_empty());
    }

    #[test]
    fn a_bad_line_is_refused_and_the_part_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let body = "{\"$expiresAt\":900}\n{\"$expiresAt\":\"soon\"}\n";
        std::fs::write(dir.path().join("a.jsonl"), body).unwrap();
        std::fs::write(
            dir.path().join("index.json"),
            r#"{"version":1,"parts":["a.jsonl"]}"#,
        )
        .unwrap();
        let archive = Archive::open(dir.path().join("index.json")).unwrap();
        let error = format!("{:#}", cap_expiry(&[archive], 100).unwrap_err());
        assert!(
            error.contains("line 2: \"$expiresAt\" is not a number"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.jsonl")).unwrap(),
            body
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// A part without line breaks is refused at the line limit, not read whole.
    #[test]
    fn an_overlong_line_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.jsonl"), "x".repeat(MAX_LINE_BYTES + 10)).unwrap();
        std::fs::write(
            dir.path().join("index.json"),
            r#"{"version":1,"parts":["a.jsonl"]}"#,
        )
        .unwrap();
        let archive = Archive::open(dir.path().join("index.json")).unwrap();
        let error = format!("{:#}", cap_expiry(&[archive], 100).unwrap_err());
        assert!(
            error.contains(&format!("line 1: longer than {MAX_LINE_BYTES} bytes")),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
