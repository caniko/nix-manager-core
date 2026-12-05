use super::{fixed_output_path, store_path, Node, Output};
use anyhow::{ensure, Context, Result};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Read;

#[derive(Deserialize)]
struct Derivation {
    // Needed only to check compatibility for outputs that will be built.
    system: String,
    outputs: BTreeMap<String, Object<OutputSpec>>,
    #[serde(rename = "inputDrvs")]
    input_drvs: Option<Inputs>,
    inputs: Option<Object<V4Inputs>>,
}

type Inputs = BTreeMap<String, Input>;

#[derive(Deserialize)]
struct V4Inputs {
    drvs: Inputs,
}

#[derive(Deserialize)]
pub(super) struct OutputSpec {
    pub(super) path: Option<String>,
    pub(super) hash: Option<String>,
    pub(super) method: Option<String>,
}

// Derived struct deserializers also accept positional arrays. These parts of
// the Nix schema require named fields.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
            }
        }
        d.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
struct Selection {
    outputs: Vec<String>,
    #[serde(
        rename = "dynamicOutputs",
        default,
        deserialize_with = "empty_dynamic_outputs"
    )]
    _dynamic_outputs: (),
}

fn empty_dynamic_outputs<'de, D: de::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    struct Empty;
    impl<'de> Visitor<'de> for Empty {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an empty dynamicOutputs map")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
            if map.next_key::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom(
                    "dynamic derivation outputs require a different backend",
                ));
            }
            Ok(())
        }
    }
    d.deserialize_map(Empty)
}

// A legacy selection is an array; v4 wraps the array in a map. Dispatch on
// shape without Serde's untagged-enum buffering (including unknown fields).
struct InputSelection;
impl<'de> Visitor<'de> for InputSelection {
    type Value = Selection;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an input output selection")
    }

    fn visit_seq<S: SeqAccess<'de>>(self, seq: S) -> Result<Selection, S::Error> {
        Ok(Selection {
            outputs: Vec::deserialize(de::value::SeqAccessDeserializer::new(seq))?,
            _dynamic_outputs: (),
        })
    }

    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Selection, M::Error> {
        Selection::deserialize(de::value::MapAccessDeserializer::new(map))
    }
}

struct Input(Selection);

impl<'de> Deserialize<'de> for Input {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(InputSelection).map(Self)
    }
}

struct Graph<'a> {
    builds: &'a BTreeSet<String>,
    system: &'a str,
    graph: Vec<Node>,
    inputs: Option<&'a mut BTreeSet<String>>,
}

impl Graph<'_> {
    fn add(&mut self, path: &str, drv: Derivation) -> Result<()> {
        let derivation = store_path(path)?;
        ensure!(derivation.ends_with(".drv"), "non-derivation graph entry");
        let inputs = drv
            .input_drvs
            .or_else(|| drv.inputs.map(|Object(inputs)| inputs.drvs))
            .context("missing derivation inputs")?;
        let mut dependencies = BTreeSet::new();
        for (input, Input(selection)) in inputs {
            if selection.outputs.is_empty() && self.inputs.is_none() {
                continue;
            }
            let derivation = store_path(&input)?;
            for name in selection.outputs {
                let output = Output {
                    derivation: derivation.clone(),
                    name,
                };
                output.installable()?;
                dependencies.insert(output);
            }
            if let Some(inputs) = &mut self.inputs {
                ensure!(derivation.ends_with(".drv"), "non-derivation graph input");
                inputs.insert(derivation);
            }
        }
        let restore_only = !self.builds.contains(&derivation);
        if !drv.outputs.is_empty() {
            ensure!(
                restore_only || drv.system == self.system || drv.system == "builtin",
                "native build for incompatible system {}",
                drv.system
            );
        }
        let mut outputs = drv.outputs.into_iter().peekable();
        while let Some((name, Object(spec))) = outputs.next() {
            let path = match spec.path.as_deref() {
                Some(path) if !path.is_empty() => store_path(path)?,
                // Nix 2.34 omits the path for fixed-output outputs.
                _ => fixed_output_path(&derivation, &name, &spec)
                    .context("floating/content-addressed outputs require a different backend")?,
            };
            let output = Output {
                derivation: derivation.clone(),
                name,
            };
            output.installable()?;
            let dependencies = if outputs.peek().is_some() {
                dependencies.clone()
            } else {
                std::mem::take(&mut dependencies)
            };
            self.graph.push(Node {
                output,
                path,
                dependencies,
                restore_only,
            });
        }
        Ok(())
    }
}

// The same visitor consumes the top-level map and, for v4, the nested map.
// Derive deserializers skip unknown fields with IgnoredAny, without constructing
// their strings/arrays/maps or retaining a derivation after its nodes are emitted.
struct Derivations<'a, 'b> {
    graph: &'a mut Graph<'b>,
    top_level: bool,
}

impl<'de> DeserializeSeed<'de> for Derivations<'_, '_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Derivations<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Nix derivation map")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let mut envelope = false;
        let mut version = false;
        let mut legacy = false;
        let mut other = false;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "version" if self.top_level => {
                    if version || map.next_value::<u64>()? != 4 {
                        return Err(de::Error::custom("unsupported Nix derivation JSON version"));
                    }
                    version = true;
                }
                "derivations" if self.top_level => {
                    if envelope {
                        return Err(de::Error::duplicate_field("derivations"));
                    }
                    map.next_value_seed(Derivations {
                        graph: self.graph,
                        top_level: false,
                    })?;
                    envelope = true;
                }
                _ if !self.top_level || key.ends_with(".drv") => {
                    let Object(drv) = map.next_value()?;
                    self.graph.add(&key, drv).map_err(de::Error::custom)?;
                    legacy = true;
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    other = true;
                }
            }
        }
        if self.top_level && (envelope && legacy || !envelope && (version || other)) {
            return Err(de::Error::custom("invalid Nix derivation map"));
        }
        Ok(())
    }
}

pub(super) fn parse(
    reader: impl Read,
    builds: &BTreeSet<String>,
    system: &str,
) -> Result<Vec<Node>> {
    validate(parse_nodes(reader, builds, system, None)?)
}

pub(super) fn parse_nodes(
    reader: impl Read,
    builds: &BTreeSet<String>,
    system: &str,
    inputs: Option<&mut BTreeSet<String>>,
) -> Result<Vec<Node>> {
    let mut json = serde_json::Deserializer::from_reader(reader);
    let mut graph = Graph {
        builds,
        system,
        graph: Vec::new(),
        inputs,
    };
    Derivations {
        graph: &mut graph,
        top_level: true,
    }
    .deserialize(&mut json)?;
    json.end()?;
    Ok(graph.graph)
}

pub(super) fn validate(mut nodes: Vec<Node>) -> Result<Vec<Node>> {
    // Nix object order is immaterial, but parse_graph historically returned
    // derivations and their outputs in key order.
    nodes.sort_unstable_by(|a, b| a.output.cmp(&b.output));
    let outputs: BTreeSet<_> = nodes.iter().map(|node| &node.output).collect();
    ensure!(outputs.len() == nodes.len(), "duplicate derivation output");
    for node in &nodes {
        ensure!(
            node.dependencies.iter().all(|dep| outputs.contains(dep)),
            "incomplete output graph for {:?}",
            node.output
        );
    }
    Ok(nodes)
}
