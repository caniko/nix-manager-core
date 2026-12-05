use super::{execution, store_path, Native};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Seek};
use std::process::Stdio;

impl Native {
    pub(super) fn dry_run(&self, args: &[String], failure: &str) -> Result<BTreeSet<String>> {
        let mut stderr = tempfile::tempfile()?;
        let status = self
            .timed_command(args, self.query_timeout_seconds)?
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr.try_clone()?)
            .status()
            .context("run Nix dry-run")?;
        execution::check_status(status, &stderr, failure)?;
        stderr.rewind()?;
        parse(BufReader::new(stderr), "non-UTF8 Nix dry-run")
    }
}

const BUILT: &str = "will be built:";
const FETCHED: &str = "will be fetched";
const STORE: &str = "/nix/store/";
// Longer than any real Nix store path; long diagnostic lines use a scanner.
const LINE_BYTES: usize = 4096;

pub(super) fn parse(
    mut reader: impl BufRead,
    utf8_error: &'static str,
) -> Result<BTreeSet<String>> {
    let mut builds = BTreeSet::new();
    let mut in_builds = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader
            .by_ref()
            .take(LINE_BYTES as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.len() == LINE_BYTES && !line.ends_with(b"\n") {
            let (built, fetched, path, too_long) =
                long_line(line.as_slice().chain(&mut reader), utf8_error)?;
            if built {
                in_builds = true;
            } else if fetched {
                in_builds = false;
            } else if in_builds && path.starts_with(STORE) {
                ensure!(!too_long, "oversized store path in Nix build plan");
                insert(&mut builds, &path)?;
            }
        } else {
            let text = std::str::from_utf8(&line).context(utf8_error)?.trim();
            if text.ends_with(BUILT) {
                in_builds = true;
            } else if text.contains(FETCHED) {
                in_builds = false;
            } else if in_builds && text.starts_with(STORE) {
                insert(&mut builds, text)?;
            }
        }
    }
    Ok(builds)
}

fn insert(builds: &mut BTreeSet<String>, path: &str) -> Result<()> {
    let path = store_path(path)?;
    ensure!(
        path.ends_with(".drv"),
        "unexpected item in Nix build plan: {path}"
    );
    builds.insert(path);
    Ok(())
}

// Keep the same section-marker and trim rules on an arbitrarily long line,
// including a marker or a UTF-8 character crossing the bounded-read boundary.
fn long_line(
    mut reader: impl BufRead,
    utf8_error: &'static str,
) -> Result<(bool, bool, String, bool)> {
    let (mut built_prefix, mut fetched_prefix) = (0, 0);
    let (mut built, mut fetched) = (false, false);
    let mut prefix = String::new();
    let (mut len, mut trimmed_len) = (0usize, 0usize);
    while let Some(byte) = reader.by_ref().bytes().next().transpose()? {
        if byte == b'\n' {
            break;
        }
        let width = match byte {
            0..=0x7f => 1,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => anyhow::bail!("{utf8_error}"),
        };
        let mut bytes = [byte; 4];
        reader
            .read_exact(&mut bytes[1..width])
            .context(utf8_error)?;
        let text = std::str::from_utf8(&bytes[..width]).context(utf8_error)?;
        let whitespace = text.trim().is_empty();
        if !whitespace || len != 0 {
            if len + width <= LINE_BYTES {
                prefix.push_str(text);
            }
            len += width;
            if !whitespace {
                trimmed_len = len;
            }
        }
        let ends_built = advance(BUILT.as_bytes(), &mut built_prefix, byte);
        if !whitespace {
            built = ends_built;
        }
        fetched |= advance(FETCHED.as_bytes(), &mut fetched_prefix, byte);
    }
    prefix.truncate(trimmed_len.min(prefix.len()));
    Ok((built, fetched, prefix, trimmed_len > LINE_BYTES))
}

fn advance(pattern: &[u8], matched: &mut usize, byte: u8) -> bool {
    // Both markers start with 'w' and contain no other 'w'.
    if byte == pattern[*matched] {
        *matched += 1;
        if *matched == pattern.len() {
            *matched = 0;
            return true;
        }
    } else {
        *matched = usize::from(byte == pattern[0]);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_lines_do_not_lose_plan_entries_or_section_boundaries() {
        let a = "/nix/store/00000000000000000000000000000000-a.drv";
        let b = "/nix/store/00000000000000000000000000000000-b.drv";
        let fetched = "/nix/store/00000000000000000000000000000000-fetched.drv";
        let padding = "x".repeat(LINE_BYTES - 1);
        let raw = format!(
            "{padding}é {BUILT}  \n  {a}\nwarning: {padding}{a}\n{padding} {FETCHED}:\n  {fetched}\n\
             these derivations {BUILT}\n{}{b}{}\n",
            " ".repeat(LINE_BYTES), "\u{2003}".repeat(LINE_BYTES),
        );
        assert_eq!(
            parse(BufReader::with_capacity(29, raw.as_bytes()), "UTF-8").unwrap(),
            BTreeSet::from([a.into(), b.into()]),
        );
    }
}
