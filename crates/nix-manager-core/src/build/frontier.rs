//! Static, output-specific native Nix build graphs for dependency-frontier dispatch.
//!
//! Flake evaluation is a caller-owned, phase-local operation. This backend accepts
//! already evaluated derivations, supports legacy and Nix v4 JSON, and refuses
//! dynamic/floating outputs. A dry-run decides substitution before build-only
//! dependencies are enrolled. Restore goals always disable both local and remote
//! compilation; a disappearing substitute produces an error, never an expanded
//! uncoordinated build.

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::io::{self, BufReader};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod execution;
mod graph;
mod plan;
mod remote;

/// Exact input-addressed output identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Output {
    pub derivation: String,
    pub name: String,
}

impl Output {
    pub fn installable(&self) -> Result<String> {
        store_path(&self.derivation)?;
        ensure!(
            self.derivation.ends_with(".drv"),
            "goal must be a derivation"
        );
        ensure!(
            !self.name.is_empty()
                && self
                    .name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_+-".contains(&c)),
            "invalid output name"
        );
        Ok(format!("{}^{}", self.derivation, self.name))
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub output: Output,
    pub path: String,
    pub dependencies: BTreeSet<Output>,
    pub restore_only: bool,
}

/// Immutable execution policy, separate from frontend/cache publication policy.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Native {
    pub nix: PathBuf,
    pub timeout: PathBuf,
    pub timeout_seconds: u64,
    /// Store queries, dry-run, and the complete derivation walk each have a shorter budget.
    #[serde(default = "default_query_timeout")]
    pub query_timeout_seconds: u64,
    pub system: String,
    /// Direct GC root directory under the actual local store's gcroots tree.
    pub gc_roots: PathBuf,
    pub substitutes: bool,
}

fn default_query_timeout() -> u64 {
    60
}

fn derivation_batch_len(pending: &VecDeque<String>) -> usize {
    const MAX_COUNT: usize = 128;
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let mut remaining = MAX_BYTES;
    for (index, path) in pending.iter().take(MAX_COUNT).enumerate() {
        let Ok(metadata) = fs::metadata(path) else {
            // With no size bound, query this derivation on its own.
            return index.max(1);
        };
        let bytes = metadata.len();
        if index != 0 && bytes > remaining {
            return index;
        }
        // A derivation at or above the budget still gets its own query.
        remaining = remaining.saturating_sub(bytes);
        if remaining == 0 {
            return index + 1;
        }
    }
    pending.len().min(MAX_COUNT)
}

impl Native {
    fn timed_command(&self, arguments: &[String], seconds: u64) -> Result<Command> {
        ensure!(
            self.nix.is_absolute() && self.timeout.is_absolute(),
            "backend tools must be absolute paths"
        );
        ensure!(
            (1..=86_400).contains(&seconds),
            "backend timeout out of range"
        );
        let mut command = Command::new(&self.timeout);
        command
            .args(["--signal=TERM", "--kill-after=10s"])
            .arg(seconds.to_string())
            .arg(&self.nix)
            .args(arguments)
            .env("LC_ALL", "C")
            .env("NO_COLOR", "1");
        Ok(command)
    }

    /// Inspect exact static derivations without evaluating an installable/flake.
    pub fn plan(&self, roots: &[Output]) -> Result<Vec<Node>> {
        ensure!(!roots.is_empty(), "empty native root set");
        let mut dry_run = self.build_args(true, false);
        let mut seen = BTreeSet::new();
        let mut pending = VecDeque::new();
        for root in roots {
            dry_run.push(root.installable()?);
            let derivation = store_path(&root.derivation)?;
            if seen.insert(derivation.clone()) {
                pending.push_back(derivation);
            }
        }
        let builds = self.dry_run(&dry_run, "Nix build planning failed")?;
        let deadline = Instant::now() + Duration::from_secs(self.query_timeout_seconds);
        let mut graph = Vec::new();
        let mut show = ["derivation", "show", "--no-allow-import-from-derivation"]
            .map(String::from)
            .to_vec();
        while !pending.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "Nix derivation query deadline exceeded"
            );
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            show.truncate(3);
            let count = derivation_batch_len(&pending);
            show.extend(pending.drain(..count));
            let mut command = self.timed_command(&show, seconds)?;
            command.stdout(Stdio::piped());
            let mut worker = execution::Worker::spawn(&mut command, execution::Stderr::Tail)?;
            let mut stdout = BufReader::new(worker.stdout()?);
            let mut inputs = BTreeSet::new();
            let batch = std::thread::scope(|scope| {
                let reader = scope.spawn(|| {
                    let batch =
                        graph::parse_nodes(&mut stdout, &builds, &self.system, Some(&mut inputs));
                    if batch.is_err() {
                        // Preserve the command's status and stderr after a parse error.
                        let _ = io::copy(&mut stdout, &mut io::sink());
                    }
                    batch
                });
                worker.finish(None, Some(deadline), "Nix backend failed")?;
                reader.join().expect("derivation reader panicked")
            })?;
            graph.extend(batch);
            for input in inputs {
                if seen.insert(input.clone()) {
                    pending.push_back(input);
                }
            }
        }
        let graph = graph::validate(graph)?;
        for root in roots {
            ensure!(
                graph.iter().any(|node| &node.output == root),
                "missing root output {root:?}"
            );
        }
        Ok(graph)
    }

    fn build_args(&self, dry_run: bool, restore_only: bool) -> Vec<String> {
        let mut args = vec![
            "build".into(),
            "--no-allow-import-from-derivation".into(),
            "--no-link".into(),
            "--option".into(),
            "post-build-hook".into(),
            "".into(),
            "--option".into(),
            "builders".into(),
            "".into(),
            "--option".into(),
            "substitute".into(),
            self.substitutes.to_string(),
            "--option".into(),
            "max-jobs".into(),
            if restore_only { "0" } else { "1" }.into(),
        ];
        if dry_run {
            args.push("--dry-run".into());
        }
        args
    }

    pub fn valid(&self, path: &str) -> Result<bool> {
        store_path(path)?;
        self.valid_entry(path)
    }

    fn valid_entry(&self, path: &str) -> Result<bool> {
        // A symlink is itself an output, even when its target is absent. A
        // missing entry is a cache miss, and so is one the store database does
        // not register (a cancelled build's leftover): Nix replaces it when it
        // builds the output. Other inspection errors must fail closed.
        match fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect output entry {path}"));
            }
        }
        let mut command = self.timed_command(
            &[
                "path-info".into(),
                "--no-allow-import-from-derivation".into(),
                path.into(),
            ],
            self.query_timeout_seconds,
        )?;
        command.stdout(Stdio::null());
        execution::Worker::valid_path(&mut command, path)
    }

    pub fn realise(&self, node: &Node) -> Result<()> {
        let mut args = self.build_args(false, node.restore_only);
        args.push(node.output.installable()?);
        let mut command = self.timed_command(&args, self.timeout_seconds)?;
        command.stdout(Stdio::null());
        execution::Worker::spawn(&mut command, execution::Stderr::Tail)?.finish(
            None,
            None,
            "Nix realization failed",
        )?;
        ensure!(
            self.valid(&node.path)?,
            "Nix returned without the requested output {}",
            node.path
        );
        Ok(())
    }

    /// Root sources, derivations and output paths before any dispatch. These are
    /// direct roots, including outputs that will appear later; no realization is
    /// used to register a root. Roots are retained until explicit operator cleanup.
    pub fn retain(&self, source: &str, graph: &[Node]) -> Result<()> {
        let source = source.split_once('#').map_or(source, |(path, _)| path);
        let mut paths = BTreeSet::from([source.to_owned()]);
        for node in graph {
            paths.insert(node.output.derivation.clone());
            paths.insert(node.path.clone());
        }
        retain_paths(&self.gc_roots, &paths)
    }
}

/// Pin exact store evidence without realizing any derivation. Call inside the
/// caller's evaluation/root phase, before releasing its evaluation lease.
pub fn retain_paths(directory: &Path, paths: &BTreeSet<String>) -> Result<()> {
    ensure!(
        directory.is_absolute() && directory.starts_with("/nix/var/nix/gcroots"),
        "GC roots must be inside the local Nix gcroots tree"
    );
    let metadata = fs::symlink_metadata(directory)
        .context("GC root directory must be provisioned by deployment")?;
    ensure!(metadata.is_dir(), "GC root directory must not be a symlink");
    for path in paths {
        store_path(path)?;
        let name = Path::new(&path)
            .file_name()
            .context("store path has no basename")?;
        let root = directory.join(name);
        match fs::read_link(&root) {
            Ok(previous) => ensure!(previous == Path::new(&path), "GC root collision"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => symlink(path, &root)?,
            Err(error) => return Err(error.into()),
        }
    }
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

/// Nix's successful C-locale dry-run list. Only standalone, validated store paths
/// in the build section count. A warning mentioning a derivation cannot enroll it.
pub fn parse_build_plan(raw: &str) -> Result<BTreeSet<String>> {
    plan::parse(raw.as_bytes())
}

fn store_path(raw: &str) -> Result<String> {
    let path = if raw.starts_with("/nix/store/") {
        raw.to_owned()
    } else {
        format!("/nix/store/{raw}")
    };
    let basename = path
        .strip_prefix("/nix/store/")
        .context("not a local store path")?;
    let (hash, name) = basename.split_once('-').context("invalid store basename")?;
    ensure!(
        hash.len() == 32
            && hash
                .bytes()
                .all(|c| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&c)),
        "invalid store hash"
    );
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c)),
        "invalid store name"
    );
    Ok(path)
}

/// Store path of a fixed-output derivation output carrying only `hash` and
/// `method` (Nix's `makeFixedOutputPath`, no references). `None` for floating
/// outputs and for methods other than `nar`/`flat`.
fn fixed_output_path(derivation: &str, output: &str, spec: &graph::OutputSpec) -> Option<String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let hex = |b: &[u8]| {
        b.iter().fold(String::new(), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
    };
    let recursive = match spec.method.as_deref()? {
        "nar" => true,
        "flat" => false,
        _ => return None,
    };
    let (algo, b64) = spec.hash.as_deref()?.split_once('-')?;
    let digest = hex(&STANDARD.decode(b64).ok()?);
    let name = derivation
        .strip_prefix("/nix/store/")?
        .split_once('-')?
        .1
        .strip_suffix(".drv")?;
    // Fixed-output derivations only have the default output.
    (output == "out").then_some(())?;
    let fingerprint = if recursive && algo == "sha256" {
        format!("source:sha256:{digest}:/nix/store:{name}")
    } else {
        let inner = format!(
            "fixed:out:{}{algo}:{digest}:",
            if recursive { "r:" } else { "" }
        );
        let inner = hex(&Sha256::digest(inner));
        format!("output:out:sha256:{inner}:/nix/store:{name}")
    };
    let mut hash = [0u8; 20];
    for (i, b) in Sha256::digest(fingerprint).iter().enumerate() {
        hash[i % 20] ^= b;
    }
    const ALPHABET: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    let encoded: String = (0..32)
        .rev()
        .map(|n| {
            let (i, j) = (n * 5 / 8, n * 5 % 8);
            let hi = hash.get(i + 1).map_or(0, |b| u16::from(*b) << (8 - j));
            ALPHABET[usize::from((u16::from(hash[i]) >> j | hi) & 0x1f)] as char
        })
        .collect();
    Some(format!("/nix/store/{encoded}-{name}"))
}

/// Parse both Nix's original derivation map and the v4 envelope with basename keys.
/// Definitions retain canonical dependencies even when restoration prunes them.
pub fn parse_graph(raw: &[u8], builds: &BTreeSet<String>, system: &str) -> Result<Vec<Node>> {
    graph::parse(raw, builds, system)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn path(name: &str) -> String {
        format!("/nix/store/00000000000000000000000000000000-{name}")
    }

    #[test]
    fn v4_graph_preserves_exact_multi_output_dependencies_and_substitution() {
        let raw = json!({"version": 4, "derivations": {
            "00000000000000000000000000000000-parent.drv": {
                "system": "x86_64-linux", "outputs": {"out": {"path": "00000000000000000000000000000000-parent"}},
                "inputs": {"drvs": {"00000000000000000000000000000000-dep.drv": {"outputs": ["dev"], "dynamicOutputs": {}}}}
            },
            "00000000000000000000000000000000-dep.drv": {
                "system": "x86_64-linux", "outputs": {"out": {"path": "00000000000000000000000000000000-dep"}, "dev": {"path": "00000000000000000000000000000000-dep-dev"}},
                "inputs": {"drvs": {}}
            }
        }});
        let graph = parse_graph(
            &serde_json::to_vec(&raw).unwrap(),
            &BTreeSet::from([path("parent.drv")]),
            "x86_64-linux",
        )
        .unwrap();
        let parent = graph
            .iter()
            .find(|n| n.output.derivation == path("parent.drv"))
            .unwrap();
        assert!(!parent.restore_only);
        assert_eq!(
            parent.dependencies,
            BTreeSet::from([Output {
                derivation: path("dep.drv"),
                name: "dev".into()
            }])
        );
        assert!(graph
            .iter()
            .filter(|n| n.output.derivation == path("dep.drv"))
            .all(|n| n.restore_only));
    }

    #[test]
    fn legacy_graph_and_unsupported_dynamic_or_floating_outputs() {
        let mut raw = json!({ path("one.drv"): {"system": "aarch64-linux", "outputs": {"out": {"path": path("one")}}, "inputDrvs": {}} });
        assert!(parse_graph(
            &serde_json::to_vec(&raw).unwrap(),
            &BTreeSet::new(),
            "x86_64-linux"
        )
        .is_ok());
        assert!(parse_graph(
            &serde_json::to_vec(&raw).unwrap(),
            &BTreeSet::from([path("one.drv")]),
            "x86_64-linux"
        )
        .is_err());
        raw[&path("one.drv")]["outputs"]["out"] = json!({});
        assert!(parse_graph(
            &serde_json::to_vec(&raw).unwrap(),
            &BTreeSet::new(),
            "x86_64-linux"
        )
        .is_err());
        raw[&path("one.drv")]["outputs"]["out"] = json!({"path": path("one")});
        raw[&path("one.drv")]["inputDrvs"] =
            json!({path("one.drv"): {"outputs": ["out"], "dynamicOutputs": {"out": {}}}});
        assert!(parse_graph(
            &serde_json::to_vec(&raw).unwrap(),
            &BTreeSet::new(),
            "x86_64-linux"
        )
        .is_err());
    }

    #[test]
    fn v4_fixed_output_paths_match_nix() {
        // (drv hash, name, SRI hash, method, output hash) taken from real Nix 2.34.
        let cases = [
            (
                "002g02l5xrrz4sdwhm33n7x5xbkb7y33",
                "source",
                "sha256-uIBVESebsH7rXnxWd/qlrZxcG7Y486PctHzcLz29HDk=",
                "nar",
                "rg63j369fylnzwn1k5pdjg3f35s874b2",
            ),
            (
                "002i084z04nkbwlf3357222bcll84kiv",
                "mordant-jvm-graal-ffi-jvm-3.0.1.module",
                "sha256-DYGba/u8pO6XszB4ZoEpaQdmr/lI/ByDF4j04DSFOsM=",
                "flat",
                "9lndc644cajy3qx1qka7njg6n9gl6k4x",
            ),
            (
                "004s4xf7v7sslzg5gay5xxxz0s47ahcj",
                "bundledoc.doc.r74306.tar.xz",
                "sha512-ZevnWLlWPFWUeV0mNgO7edJ85G+tHMWf5ViGiR9f5YRGFIDqY+t8HNs03GDhrgQPSXTduT6zCxj9+gQ7P8WMpA==",
                "flat",
                "rkc4v3rv0ys9rhrzrf5d3dp4m8g7akpq",
            ),
        ];
        let drv = |h: &str, n: &str| format!("/nix/store/{h}-{n}.drv");
        let mut drvs = serde_json::Map::new();
        for (h, n, hash, method, _) in cases {
            drvs.insert(
                drv(h, n),
                json!({"system": "x86_64-linux", "inputDrvs": {},
                    "outputs": {"out": {"hash": hash, "method": method}}}),
            );
        }
        let raw = serde_json::to_vec(&json!({"version": 4, "derivations": drvs})).unwrap();
        let graph = parse_graph(&raw, &BTreeSet::new(), "x86_64-linux").unwrap();
        for (h, n, _, _, out) in cases {
            let node = graph
                .iter()
                .find(|x| x.output.derivation == drv(h, n))
                .unwrap();
            assert_eq!(node.path, format!("/nix/store/{out}-{n}"));
        }
    }

    #[test]
    fn streaming_graph_skips_large_unneeded_fields() {
        use std::io::Read;

        let drv = path("one.drv");
        let out = path("one");
        let start = format!(r#"{{"{drv}":{{"env":{{"UNUSED":""#);
        let end = format!(
            r#""] ,"system":"builtin","outputs":{{"out":{{"path":"{out}"}}}},"inputDrvs":{{}}}}}}"#
        );
        let reader = start
            .as_bytes()
            .chain(io::repeat(b'e').take(2 * 1024 * 1024))
            .chain(br#""},"args":[""#.as_slice())
            .chain(io::repeat(b'a').take(2 * 1024 * 1024))
            .chain(end.as_bytes());
        let builds = BTreeSet::from([drv.clone()]);
        let graph = graph::parse(BufReader::new(reader), &builds, "x86_64-linux").unwrap();
        let [node] = graph.as_slice() else {
            panic!("expected exactly one output, got {graph:?}");
        };
        assert_eq!(
            node.output,
            Output {
                derivation: drv,
                name: "out".into()
            }
        );
        assert_eq!(node.path, out);
        assert!(node.dependencies.is_empty());
        assert!(!node.restore_only);
    }

    #[test]
    fn streaming_graph_rejects_malformed_and_invalid_documents() {
        let drv = path("one.drv");
        let out = path("one");
        for raw in [
            format!(r#"{{"{drv}":{{"env":{{"BAD":[1,]}}}}}}"#),
            format!(r#"{{"{drv}":{{"outputs":{{}},"inputDrvs":{{}}}}}}"#),
            format!(r#"{{"{drv}":{{"system":"builtin","outputs":[],"inputDrvs":{{}}}}}}"#),
            format!(
                r#"{{"{drv}":{{"system":"builtin","outputs":{{"out":{{"path":"{out}"}}}},"inputDrvs":false}}}}"#
            ),
            format!(
                r#"{{"{drv}":{{"system":"builtin","outputs":{{"out":{{"path":"{out}"}}}},"inputDrvs":{{"{drv}":[7]}}}}}}"#
            ),
            r#"{"derivations":{},"version":3}"#.into(),
            r#"{"derivations":{},"version":4} {}"#.into(),
        ] {
            assert!(
                graph::parse(
                    BufReader::new(raw.as_bytes()),
                    &BTreeSet::new(),
                    "x86_64-linux"
                )
                .is_err(),
                "{raw}"
            );
        }
    }

    #[test]
    fn build_plan_ignores_warning_paths_and_fetches() {
        let raw = format!(
            "warning: {} is not trusted\nthese 2 derivations will be built:\n  {}\n  {}\nthis path will be fetched:\n  {}\n",
            path("ignored.drv"),
            path("a.drv"),
            path("b.drv"),
            path("fetch.drv")
        );
        assert_eq!(
            parse_build_plan(&raw).unwrap(),
            BTreeSet::from([path("a.drv"), path("b.drv")])
        );
        assert!(
            parse_build_plan("this derivation will be built:\n /nix/store/../../../bad.drv")
                .is_err()
        );
    }

    #[test]
    fn restore_arguments_disable_all_compilation_and_ambient_publication() {
        let native = Native {
            nix: "/tools/nix".into(),
            timeout: "/tools/timeout".into(),
            timeout_seconds: 10,
            query_timeout_seconds: 1,
            system: "x86_64-linux".into(),
            gc_roots: "/nix/var/nix/gcroots/user/train".into(),
            substitutes: true,
        };
        let args = native.build_args(false, true);
        assert!(args.windows(3).any(|a| a == ["--option", "max-jobs", "0"]));
        assert!(args.windows(3).any(|a| a == ["--option", "builders", ""]));
        assert!(args
            .windows(3)
            .any(|a| a == ["--option", "post-build-hook", ""]));
        assert!(!args.iter().any(|a| a == "--dry-run"));
        assert!(Output {
            derivation: path("one.drv"),
            name: "out; touch /tmp/pwn".into()
        }
        .installable()
        .is_err());
    }

    #[test]
    fn path_info_distinguishes_noisy_cache_miss_from_query_failure() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let timeout = temp.path().join("timeout");
        let nix = temp.path().join("nix");
        fs::write(&timeout, "#!/bin/sh\nshift 3\nexec \"$@\"\n").unwrap();
        fs::write(
            &nix,
            "#!/bin/sh\n\
             test -c /dev/stdout || exit 99\n\
             case \"$3\" in\n\
               */unregistered) printf \"error: path '%s' is not valid\\n\" \"$3\" >&2 ;;\n\
               *) printf 'old diagnostic\\n' >&2 ;;\n\
             esac\n\
             printf '%070000d\\nlast diagnostic\\n' 0 >&2\n\
             exit 1\n",
        )
        .unwrap();
        for path in [&timeout, &nix] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let native = Native {
            nix,
            timeout,
            timeout_seconds: 10,
            query_timeout_seconds: 2,
            system: "x86_64-linux".into(),
            gc_roots: temp.path().join("roots"),
            substitutes: true,
        };
        // Exercise the query used by valid() without writing to /nix/store.
        let missing = temp.path().join("unregistered");
        fs::write(&missing, "").unwrap();
        assert!(!native.valid_entry(missing.to_str().unwrap()).unwrap());

        let broken = temp.path().join("broken");
        fs::write(&broken, "").unwrap();
        let error = native
            .valid_entry(broken.to_str().unwrap())
            .unwrap_err()
            .to_string();
        let tail = error.split_once("[earlier stderr truncated]\n").unwrap().1;
        assert_eq!(tail.len(), 64 * 1024);
        assert!(tail.ends_with("last diagnostic\n"));
        assert!(!error.contains("old diagnostic"));
    }

    #[test]
    fn dangling_output_requires_authoritative_store_evidence() {
        use std::os::unix::fs::PermissionsExt;
        let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|directory| directory.join("sh"))
            .find(|path| path.is_file())
            .expect("test environment must supply a POSIX shell")
            .canonicalize()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let timeout = temp.path().join("timeout");
        let nix = temp.path().join("nix");
        let queries = temp.path().join("queries");
        let rejected = temp.path().join("rejected");
        let unregistered = temp.path().join("unregistered");
        fs::write(
            &timeout,
            format!("#!{}\nshift 3\nexec \"$@\"\n", shell.display()),
        )
        .unwrap();
        fs::write(
            &nix,
            format!(
                "#!{}\nprintf '%s\\n' \"$1\" >> '{}'\nif [ -e '{}' ]; then echo \"error: path '$3' is not valid\" >&2; exit 1; fi\n[ ! -e '{}' ]\n",
                shell.display(),
                queries.display(),
                unregistered.display(),
                rejected.display()
            ),
        )
        .unwrap();
        for path in [&timeout, &nix] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let native = Native {
            nix,
            timeout,
            timeout_seconds: 10,
            query_timeout_seconds: 2,
            system: "x86_64-linux".into(),
            gc_roots: temp.path().join("roots"),
            substitutes: true,
        };
        let output = temp.path().join("output");
        symlink("intentionally-absent", &output).unwrap();
        // Use a fixture entry for filesystem/query behavior; the public method
        // separately enforces that callers supply an exact /nix/store path.
        assert!(native.valid_entry(output.to_str().unwrap()).unwrap());
        fs::write(&rejected, "invalid in the store database").unwrap();
        assert!(native.valid_entry(output.to_str().unwrap()).is_err());
        // An entry on disk that the database does not register is a miss.
        fs::write(&unregistered, "").unwrap();
        assert!(!native.valid_entry(output.to_str().unwrap()).unwrap());
        assert_eq!(
            fs::read_to_string(queries).unwrap(),
            "path-info\npath-info\npath-info\n"
        );
    }

    #[test]
    fn missing_output_is_distinct_from_filesystem_inspection_failure() {
        let temp = tempfile::tempdir().unwrap();
        let native = Native {
            nix: temp.path().join("must-not-run"),
            timeout: temp.path().join("must-not-run-either"),
            timeout_seconds: 10,
            query_timeout_seconds: 2,
            system: "x86_64-linux".into(),
            gc_roots: temp.path().join("roots"),
            substitutes: true,
        };
        assert!(!native
            .valid_entry(temp.path().join("missing").to_str().unwrap())
            .unwrap());
        let looping_parent = temp.path().join("loop");
        symlink("loop", &looping_parent).unwrap();
        let error = native
            .valid_entry(looping_parent.join("output").to_str().unwrap())
            .unwrap_err();
        assert!(
            error.to_string().contains("inspect output entry"),
            "{error:#}"
        );
    }

    #[test]
    fn planning_uses_short_query_budgets_and_realization_uses_worker_budget() {
        use std::os::unix::fs::PermissionsExt;
        let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|directory| directory.join("sh"))
            .find(|path| path.is_file())
            .expect("test environment must supply a POSIX shell")
            .canonicalize()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let timeout = temp.path().join("timeout");
        let nix = temp.path().join("nix");
        let log = temp.path().join("deadlines");
        let raw = temp.path().join("graph.json");
        let drv = path("one.drv");
        fs::write(
            &raw,
            serde_json::to_vec(&json!({ &drv: {
                "system": "x86_64-linux", "outputs": {"out": {"path": path("one")}}, "inputDrvs": {}
            }}))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            &timeout,
            format!(
                "#!{}\ncommand=$5\nif [ \"$5\" = derivation ]; then command=\"$5 $6\"; fi\nfor arg do if [ \"$arg\" = --dry-run ]; then command='build --dry-run'; fi; done\nprintf '%s %s\\n' \"$3\" \"$command\" >> '{}'\nshift 3\nexec \"$@\"\n",
                shell.display(),
                log.display()
            ),
        )
        .unwrap();
        fs::write(&nix, format!("#!{}\nif [ \"$1\" = derivation ]; then\n  [ \"$#\" = 4 ] && [ \"$3\" = --no-allow-import-from-derivation ] && [ \"$4\" = '{}' ] || exit 99\n  cat '{}'; exit\nfi\nfor arg do if [ \"$arg\" = --dry-run ]; then printf 'this derivation will be built:\\n  {}\\n' >&2; exit; fi; done\nexit 7\n", shell.display(), drv, raw.display(), drv)).unwrap();
        for path in [&timeout, &nix] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let native = Native {
            nix,
            timeout,
            timeout_seconds: 900,
            query_timeout_seconds: 2,
            system: "x86_64-linux".into(),
            gc_roots: "/nix/var/nix/gcroots/fixture".into(),
            substitutes: true,
        };
        let graph = native
            .plan(&[Output {
                derivation: drv,
                name: "out".into(),
            }])
            .unwrap();
        assert!(native.realise(&graph[0]).is_err());
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            "2 build --dry-run\n2 derivation show\n900 build\n"
        );
    }

    #[test]
    fn derivation_batches_split_by_bytes_and_admit_oversized_singletons() {
        let temp = tempfile::tempdir().unwrap();
        let mut pending = VecDeque::new();
        for (index, bytes) in [3 << 20, 3 << 20, 5 << 20, 1, 1, 4 << 20, 1]
            .into_iter()
            .enumerate()
        {
            let path = temp.path().join(format!("{index}.drv"));
            fs::File::create(&path).unwrap().set_len(bytes).unwrap();
            pending.push_back(path.into_os_string().into_string().unwrap());
        }
        for expected in [1, 1, 1, 2, 1, 1] {
            let count = derivation_batch_len(&pending);
            assert_eq!(count, expected);
            pending.drain(..count);
        }
        assert!(pending.is_empty());
    }

    #[test]
    fn derivation_batches_cap_known_counts_and_isolate_unknown_sizes() {
        let temp = tempfile::tempdir().unwrap();
        let mut pending = VecDeque::new();
        for index in 0..129 {
            let path = temp.path().join(format!("{index}.drv"));
            fs::write(&path, "x").unwrap();
            pending.push_back(path.into_os_string().into_string().unwrap());
        }
        symlink("unstatable.drv", temp.path().join("unstatable.drv")).unwrap();
        for name in ["missing.drv", "unstatable.drv"] {
            let path = temp.path().join(name);
            pending.push_back(path.into_os_string().into_string().unwrap());
        }
        for expected in [128, 1, 1, 1] {
            let count = derivation_batch_len(&pending);
            assert_eq!(count, expected);
            pending.drain(..count);
        }
        assert!(pending.is_empty());
    }

    #[test]
    fn planning_walks_unknown_size_singletons_and_deduplicates_shared_inputs() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let nix = temp.path().join("nix");
        let timeout = temp.path().join("timeout");
        let log = temp.path().join("batches");
        let slow = temp.path().join("slow");
        let root = path("root.drv");
        let leaf = path("shared.drv");
        let write_drv = |drv: &str, inputs| {
            let basename = drv.rsplit('/').next().unwrap();
            fs::write(
                temp.path().join(basename),
                format!(
                    "{}\n",
                    json!({
                        "system": "builtin",
                        "outputs": {"out": {"path": drv.trim_end_matches(".drv")}},
                        "inputDrvs": inputs,
                    })
                ),
            )
            .unwrap();
        };
        let mut inputs = serde_json::Map::new();
        for i in 0..130 {
            let drv = path(&format!("dep-{i:03}.drv"));
            write_drv(&drv, json!({ &leaf: ["out"] }));
            inputs.insert(drv, json!(["out"]));
        }
        write_drv(&root, json!(inputs));
        write_drv(&leaf, json!({}));
        fs::write(&timeout, "#!/bin/sh\nshift 3\nexec \"$@\"\n").unwrap();
        fs::write(
            &nix,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = build ]; then printf 'this derivation will be built:\\n  {root}\\n' >&2; exit; fi\n\
                 [ \"$1 $2 $3\" = 'derivation show --no-allow-import-from-derivation' ] || exit 99\n\
                 shift 3\n\
                 [ \"$#\" -le 128 ] || exit 99\n\
                 printf '%s\\n' \"$#\" >> '{log}'\n\
                 if [ -f '{slow}' ]; then sleep 0.65; fi\n\
                 printf '{{'\n\
                 sep=''\n\
                 for drv do\n\
                   IFS= read -r definition < '{fixtures}'/\"${{drv##*/}}\" || exit 99\n\
                   printf '%s\"%s\":%s' \"$sep\" \"$drv\" \"$definition\"\n\
                   sep=,\n\
                 done\n\
                 printf '}}'\n",
                log = log.display(),
                slow = slow.display(),
                fixtures = temp.path().display(),
            ),
        )
        .unwrap();
        for path in [&nix, &timeout] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let native = Native {
            nix,
            timeout,
            timeout_seconds: 900,
            query_timeout_seconds: 5,
            system: "x86_64-linux".into(),
            gc_roots: temp.path().join("roots"),
            substitutes: true,
        };
        let roots = [Output {
            derivation: root,
            name: "out".into(),
        }];
        let graph = native.plan(&roots).unwrap();
        // The fake store paths have no local metadata; each must be queried alone.
        assert_eq!(fs::read_to_string(&log).unwrap(), "1\n".repeat(132));
        assert_eq!(graph.len(), 132);
        let root = graph.iter().find(|node| node.output == roots[0]).unwrap();
        assert_eq!(root.dependencies.len(), 130);
        assert!(!root.restore_only);
        let leaf = Output {
            derivation: leaf,
            name: "out".into(),
        };
        assert!(graph
            .iter()
            .filter(|node| root.dependencies.contains(&node.output))
            .all(|node| node.restore_only && node.dependencies.contains(&leaf)));

        fs::write(&log, "").unwrap();
        fs::write(slow, "").unwrap();
        let native = Native {
            query_timeout_seconds: 1,
            ..native
        };
        let error = native.plan(&roots).unwrap_err();
        assert_eq!(error.to_string(), "Nix derivation query deadline exceeded");
        assert_eq!(fs::read_to_string(log).unwrap(), "1\n1\n");
    }
}
