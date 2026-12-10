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

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Take, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use eyre::{Result, WrapErr, bail, eyre};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::{Archive, MAX_LINE_BYTES};

/// Cap every entity's `$expiresAt` in `archives` at `max`.
///
/// Returns each part that was rewritten, with how many of its lines were
/// capped, in archive order. On an error, returns the first failing part's
/// error in that order. Parts other workers had already finished stay
/// rewritten; running it again finishes the rest.
pub fn cap_expiry(archives: &[Archive], max: u64) -> Result<Vec<(PathBuf, usize)>> {
    let parts: Vec<&PathBuf> = archives.iter().flat_map(Archive::parts).collect();
    let results = on_every_core(&parts, |part| {
        cap_part(part, max).wrap_err_with(|| format!("cap {}", part.display()))
    });
    let mut capped = Vec::new();
    for (part, result) in parts.into_iter().zip(results) {
        match result {
            // Not started, because another part failed first.
            None => {}
            Some(Ok(0)) => {}
            Some(Ok(lines)) => capped.push((part.clone(), lines)),
            Some(Err(error)) => return Err(error),
        }
    }
    Ok(capped)
}

/// Run `work` on each of `items`, one worker thread per core, each taking the
/// next item not yet taken until none are left.
///
/// Returns one entry per item, in the items' order: its result, or `None` if
/// it was never started. After the first error no new item is started, so
/// every item after it that no worker had picked up yet is `None`.
fn on_every_core<T: Sync>(
    items: &[T],
    work: impl Fn(&T) -> Result<usize> + Sync,
) -> Vec<Option<Result<usize>>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len());
    let next = AtomicUsize::new(0);
    let results = Mutex::new(items.iter().map(|_| None).collect::<Vec<_>>());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let result = work(item);
                    let failed = result.is_err();
                    results.lock().expect("no worker panics holding it")[i] = Some(result);
                    if failed {
                        // Move the counter past the end: nothing new starts.
                        next.store(items.len(), Ordering::Relaxed);
                    }
                }
            });
        }
    });
    results.into_inner().expect("no worker panics holding it")
}

/// Cap the part file at `path`. Returns how many lines were capped.
///
/// The capped copy is written to a temporary file beside the part. If any line
/// changed, it is renamed over the part; otherwise, or on an error, it is
/// removed and the part is left as it was.
fn cap_part(path: &Path, max: u64) -> Result<usize> {
    let temporary = temporary_beside(path);
    let copied = copy_capped(path, &temporary, max);
    match copied {
        Ok(lines) if lines > 0 => {
            std::fs::rename(&temporary, path)?;
            Ok(lines)
        }
        _ => {
            let _ = std::fs::remove_file(&temporary);
            copied
        }
    }
}

/// The temporary file `cap_part` writes beside `path`: `path` with
/// `.cap-tmp` appended.
fn temporary_beside(path: &Path) -> PathBuf {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".cap-tmp");
    PathBuf::from(temporary)
}

/// Copy the part at `from` to `to` line by line, capping each line's
/// `$expiresAt` at `max`, and sync `to` to disk. Returns how many lines were
/// capped. An error names the line it is about.
fn copy_capped(from: &Path, to: &Path, max: u64) -> Result<usize> {
    let mut reader = BufReader::new(File::open(from)?).take(0);
    let mut writer = BufWriter::new(File::create(to)?);
    let mut buf = Vec::new();
    let (mut line, mut capped) = (0, 0);
    while read_line(&mut reader, &mut buf).wrap_err_with(|| format!("line {}", line + 1))? {
        line += 1;
        match cap_line(&buf, max).wrap_err_with(|| format!("line {line}"))? {
            Some(new) => {
                writer.write_all(new.as_bytes())?;
                capped += 1;
            }
            None => writer.write_all(&buf)?,
        }
    }
    writer.flush()?;
    writer.get_ref().sync_all()?;
    Ok(capped)
}

/// Read the next line from `reader` into `buf`, replacing what `buf` held,
/// with its line break if it has one. Returns `false` at the end of the file.
///
/// Reads at most [`MAX_LINE_BYTES`] + 1 bytes, line break included, and
/// refuses a longer line, so a part without line breaks is never read whole
/// into memory. The import reader refuses the same lines.
fn read_line(reader: &mut Take<BufReader<File>>, buf: &mut Vec<u8>) -> Result<bool> {
    buf.clear();
    reader.set_limit(MAX_LINE_BYTES as u64 + 1);
    if reader.read_until(b'\n', buf)? == 0 {
        return Ok(false);
    }
    if buf.len() > MAX_LINE_BYTES {
        bail!("longer than {MAX_LINE_BYTES} bytes");
    }
    Ok(true)
}

/// The line `raw` with its `$expiresAt` capped at `max`, or `None` if it needs
/// no change: a blank line, or an expiry at or below `max`.
///
/// Only the value's own text is replaced, so key order, spacing and the line
/// break stay as they were.
fn cap_line(raw: &[u8], max: u64) -> Result<Option<String>> {
    if raw.trim_ascii().is_empty() {
        return Ok(None);
    }
    let line = std::str::from_utf8(raw).map_err(|e| eyre!("not UTF-8: {e}"))?;
    let value = expires_at_text(line)?;
    Ok(capped_value(value, max)?.map(|capped| replace_span(line, value, &capped)))
}

/// The text of `line`'s `$expiresAt` value, exactly as written in it: a
/// slice of `line`, such as `1000000000` or `"2000000"` with its quotes.
///
/// The line is parsed as a whole, so a key written with escapes is still
/// found, and `$expiresAt` appearing inside another field's value is not
/// mistaken for it. With the field named twice, the last one counts, as on
/// import.
fn expires_at_text(line: &str) -> Result<&str> {
    // `RawValue` keeps each value as its unparsed text, borrowed from `line`.
    let fields: BTreeMap<String, &RawValue> =
        serde_json::from_str(line).map_err(|e| eyre!("not a JSON object: {e}"))?;
    let value = fields
        .get("$expiresAt")
        .ok_or_else(|| eyre!("missing field \"$expiresAt\""))?;
    Ok(value.get())
}

/// The text to write in place of the `$expiresAt` value `value`, or `None` if
/// it is at or below `max`. A string stays a string, a number a number.
fn capped_value(value: &str, max: u64) -> Result<Option<String>> {
    let (expires_at, as_string) = match serde_json::from_str(value)? {
        Value::String(s) => (s.parse::<u64>().ok(), true),
        Value::Number(n) => (n.as_u64(), false),
        _ => (None, false),
    };
    let Some(expires_at) = expires_at else {
        bail!("\"$expiresAt\" is not a number: {value}");
    };
    Ok(match (expires_at > max, as_string) {
        (false, _) => None,
        (true, true) => Some(format!("\"{max}\"")),
        (true, false) => Some(max.to_string()),
    })
}

/// `line` with `span`, a slice of `line` itself, replaced by `with`.
fn replace_span(line: &str, span: &str, with: &str) -> String {
    let start = span.as_ptr() as usize - line.as_ptr() as usize;
    let end = start + span.len();
    format!("{}{with}{}", &line[..start], &line[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Over the cap is capped, keeping string or number, key order and
    /// spacing; the rest, blank lines included, is kept byte for byte; an
    /// untouched part is not rewritten.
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
