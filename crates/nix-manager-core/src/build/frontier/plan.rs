use super::{execution, store_path, Native};
use anyhow::{ensure, Context, Result};
use std::collections::BTreeSet;
use std::io::{BufRead, Read};
use std::process::Stdio;

impl Native {
    pub(super) fn dry_run(&self, args: &[String], failure: &str) -> Result<BTreeSet<String>> {
        let mut command = self.timed_command(args, self.query_timeout_seconds)?;
        command.stdout(Stdio::null());
        execution::Worker::spawn(&mut command, execution::Stderr::Plan)?.finish(None, None, failure)
    }
}

// Larger than a Nix store path or plan heading. Discard longer diagnostic lines.
const LINE_BYTES: usize = 4096;

pub(super) fn parse(mut reader: impl BufRead) -> Result<BTreeSet<String>> {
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
            reader.skip_until(b'\n')?;
            continue;
        }
        let text = std::str::from_utf8(&line)
            .context("non-UTF8 Nix build plan")?
            .trim();
        if text == "this derivation will be built:"
            || text
                .strip_prefix("these ")
                .and_then(|text| text.strip_suffix(" derivations will be built:"))
                .is_some_and(|count| {
                    !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
                })
        {
            in_builds = true;
        } else if text.starts_with("this path will be fetched")
            || text.starts_with("these ") && text.contains(" paths will be fetched")
        {
            in_builds = false;
        } else if in_builds && text.starts_with("/nix/store/") {
            let path = store_path(text)?;
            ensure!(
                path.ends_with(".drv"),
                "unexpected item in Nix build plan: {path}"
            );
            builds.insert(path);
        }
    }
    Ok(builds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn oversized_diagnostics_do_not_enroll_paths_or_hide_real_plan_entries() {
        let a = "/nix/store/00000000000000000000000000000000-a.drv";
        let b = "/nix/store/00000000000000000000000000000000-b.drv";
        let ignored = "/nix/store/00000000000000000000000000000000-ignored.drv";
        let padding = "x".repeat(64 * 1024);
        let raw = format!(
            "warning: {padding} will be built:\n  {ignored}\n\
             these 2 derivations will be built:\n  {a}\nwarning: {padding}{ignored}\n  {b}\n\
             this path will be fetched (1 KiB download, 2 KiB unpacked):\n  {ignored}\n"
        );
        assert_eq!(
            parse(BufReader::with_capacity(29, raw.as_bytes())).unwrap(),
            BTreeSet::from([a.into(), b.into()]),
        );
    }
}
