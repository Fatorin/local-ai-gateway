//! Workflow templates: `<name>.json` (ComfyUI API format) plus `<name>.toml` (what callers may set).
//! Files are read on every call, so new workflows need no restart.

use crate::error::ApiError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, path::Path};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub params: BTreeMap<String, Param>,
    pub lora: Option<LoraPoint>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    /// "<node id>.<input name>"
    pub target: String,
    #[serde(default)]
    pub required: bool,
    /// Pick a random integer when the caller leaves it out.
    #[serde(default)]
    pub random: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoraPoint {
    pub model: (String, u32),
    pub clip: Option<(String, u32)>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    #[serde(default)]
    pub params: Map<String, Value>,
    #[serde(default)]
    pub loras: Vec<Lora>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Lora {
    pub name: String,
    #[serde(default = "one")]
    pub strength: f64,
}

fn one() -> f64 {
    1.0
}

pub struct Workflow {
    pub manifest: Manifest,
    pub graph: Map<String, Value>,
}

pub fn list(dir: &Path) -> Result<Vec<String>, ApiError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| ApiError::internal(format!("cannot read {}: {e}", dir.display())))?;
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| Some(path.file_stem()?.to_str()?.to_owned()))
        .filter(|name| valid_name(name))
        .collect();
    names.sort();
    Ok(names)
}

/// Names become file names, so nothing that could leave the workflow folder is accepted.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
}

impl Workflow {
    pub fn load(dir: &Path, name: &str) -> Result<Self, ApiError> {
        let json_path = dir.join(format!("{name}.json"));
        if !valid_name(name) || !json_path.is_file() {
            return Err(ApiError::not_found(format!("no workflow named {name:?}")));
        }
        let broken = |what: &str, e: &dyn std::fmt::Display| {
            ApiError::internal(format!("workflow {name}: {what}: {e}"))
        };
        let text = std::fs::read_to_string(&json_path).map_err(|e| broken("json", &e))?;
        let graph: Map<String, Value> =
            serde_json::from_str(&text).map_err(|e| broken("json", &e))?;
        if graph.is_empty() || graph.values().any(|node| node.get("class_type").is_none()) {
            return Err(ApiError::internal(format!(
                "workflow {name}: not in API format; use \"Export (API)\" in ComfyUI"
            )));
        }
        let toml_path = dir.join(format!("{name}.toml"));
        let manifest = match std::fs::read_to_string(&toml_path) {
            Ok(text) => toml::from_str(&text).map_err(|e| broken("toml", &e))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Manifest {
                description: String::new(),
                params: BTreeMap::new(),
                lora: None,
            },
            Err(e) => return Err(broken("toml", &e)),
        };
        let mut workflow = Workflow { manifest, graph };
        let targets: Vec<String> = workflow
            .manifest
            .params
            .values()
            .map(|p| p.target.clone())
            .collect();
        for target in targets {
            if input_mut(&mut workflow.graph, &target).is_none() {
                return Err(ApiError::internal(format!(
                    "workflow {name}: target {target:?} does not exist in the json"
                )));
            }
        }
        Ok(workflow)
    }

    pub fn describe(&mut self, name: &str) -> Value {
        let mut params = Map::new();
        for (key, param) in &self.manifest.params {
            let default = input_mut(&mut self.graph, &param.target).map(|v| v.clone());
            params.insert(
                key.clone(),
                json!({ "default": default, "required": param.required, "random": param.random }),
            );
        }
        json!({
            "name": name,
            "description": self.manifest.description,
            "params": params,
            "supports_loras": self.manifest.lora.is_some(),
        })
    }

    /// Fills in the caller's values. Returns the values actually used (including random seeds).
    pub fn apply(&mut self, request: &RunRequest) -> Result<Map<String, Value>, ApiError> {
        for key in request.params.keys() {
            if !self.manifest.params.contains_key(key) {
                return Err(ApiError::bad_request(format!("unknown param {key:?}")));
            }
        }
        let mut used = Map::new();
        for (key, param) in &self.manifest.params {
            let Some(slot) = input_mut(&mut self.graph, &param.target) else {
                continue;
            };
            match request.params.get(key) {
                Some(value) => {
                    if !same_kind(slot, value) {
                        return Err(ApiError::bad_request(format!(
                            "param {key:?} must have the same type as its default {slot}"
                        )));
                    }
                    *slot = value.clone();
                }
                None if param.required => {
                    return Err(ApiError::bad_request(format!("param {key:?} is required")));
                }
                // Stay below 2^53 so JavaScript clients can read the seed back exactly.
                None if param.random => *slot = json!(rand::random_range(0..(1u64 << 53))),
                None => {}
            }
            used.insert(key.clone(), slot.clone());
        }
        self.add_loras(&request.loras)?;
        Ok(used)
    }

    /// Inserts a chain of LoRA loader nodes and points every consumer at the end of it.
    fn add_loras(&mut self, loras: &[Lora]) -> Result<(), ApiError> {
        if loras.is_empty() {
            return Ok(());
        }
        let Some(point) = &self.manifest.lora else {
            return Err(ApiError::bad_request("this workflow does not accept loras"));
        };
        let model_source = json!([point.model.0, point.model.1]);
        let clip_source = point.clip.as_ref().map(|c| json!([c.0, c.1]));
        let mut model = model_source.clone();
        let mut clip = clip_source.clone();
        let mut nodes = Vec::new();
        for (index, lora) in loras.iter().enumerate() {
            let id = format!("gateway_lora_{index}");
            let node = match &clip {
                Some(clip) => json!({ "class_type": "LoraLoader", "inputs": {
                    "model": model, "clip": clip, "lora_name": lora.name,
                    "strength_model": lora.strength, "strength_clip": lora.strength } }),
                None => json!({ "class_type": "LoraLoaderModelOnly", "inputs": {
                    "model": model, "lora_name": lora.name, "strength_model": lora.strength } }),
            };
            model = json!([id, 0]);
            clip = clip.map(|_| json!([id, 1]));
            nodes.push((id, node));
        }
        for node in self.graph.values_mut() {
            let Some(inputs) = node.get_mut("inputs").and_then(Value::as_object_mut) else {
                continue;
            };
            for input in inputs.values_mut() {
                if *input == model_source {
                    *input = model.clone();
                } else if clip_source.as_ref() == Some(input) {
                    *input = clip.clone().unwrap_or_default();
                }
            }
        }
        self.graph.extend(nodes);
        Ok(())
    }
}

fn input_mut<'a>(graph: &'a mut Map<String, Value>, target: &str) -> Option<&'a mut Value> {
    let (node, input) = target.split_once('.')?;
    graph.get_mut(node)?.get_mut("inputs")?.get_mut(input)
}

fn same_kind(default: &Value, value: &Value) -> bool {
    match default {
        Value::Number(n) if n.is_f64() => value.is_number(),
        Value::Number(_) => value.is_i64() || value.is_u64(),
        Value::String(_) => value.is_string(),
        Value::Bool(_) => value.is_boolean(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str) -> Workflow {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("workflows");
        Workflow::load(&dir, name).map_err(|e| e.message).unwrap()
    }

    fn request(value: Value) -> RunRequest {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn every_bundled_workflow_loads() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("workflows");
        let names = list(&dir).map_err(|e| e.message).unwrap();
        assert!(!names.is_empty());
        names.iter().for_each(|name| drop(load(name)));
    }

    #[test]
    fn fills_params_and_randomises_the_seed() {
        let mut workflow = load("z-image");
        let used = workflow
            .apply(&request(json!({"params": {"prompt": "貓", "width": 512}})))
            .map_err(|e| e.message)
            .unwrap();
        assert_eq!(workflow.graph["5"]["inputs"]["text"], "貓");
        assert_eq!(workflow.graph["7"]["inputs"]["width"], 512);
        assert_eq!(workflow.graph["8"]["inputs"]["seed"], used["seed"]);
        assert_ne!(used["seed"], 0);
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            json!({"params": {}}),
            json!({"params": {"prompt": 5}}),
            json!({"params": {"prompt": "x", "width": "512"}}),
            json!({"params": {"prompt": "x", "nope": 1}}),
        ] {
            assert!(load("z-image").apply(&request(bad)).is_err());
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("workflows");
        assert!(Workflow::load(&dir, "../workflows/z-image").is_err());
    }

    #[test]
    fn chains_loras_through_model_and_clip() {
        let mut workflow = load("sdxl-turbo");
        workflow
            .apply(&request(json!({
                "params": {"prompt": "x"},
                "loras": [{"name": "a.safetensors"}, {"name": "b.safetensors", "strength": 0.5}]
            })))
            .map_err(|e| e.message)
            .unwrap();
        let graph = &workflow.graph;
        assert_eq!(graph["gateway_lora_0"]["inputs"]["model"], json!(["1", 0]));
        assert_eq!(
            graph["gateway_lora_1"]["inputs"]["model"],
            json!(["gateway_lora_0", 0])
        );
        assert_eq!(graph["7"]["inputs"]["model"], json!(["gateway_lora_1", 0]));
        assert_eq!(graph["2"]["inputs"]["clip"], json!(["gateway_lora_1", 1]));
        // The VAE still comes straight from the checkpoint.
        assert_eq!(graph["8"]["inputs"]["vae"], json!(["1", 2]));
    }
}
