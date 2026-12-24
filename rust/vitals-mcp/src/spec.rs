//! Embedded MCP tool/resource/prompt manifest with indexed lookup and
//! cached `tools/list` payload.

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

const MANIFEST: &str = include_str!("assets/tools.json");

#[derive(Debug, Clone, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub module: Option<String>,
    #[serde(default)]
    pub module_file: Option<String>,
    pub annotations: Value,
    pub input_schema: Value,
    #[serde(default)]
    pub output_schema: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResourceSpec {
    pub uri: String,
    pub name: String,
    pub description: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PromptSpec {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub prompt_text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub instructions: Option<String>,
    pub server_name: String,
    pub tool_modules: HashMap<String, String>,
    pub tools: Vec<ToolSpec>,
    pub resources: Vec<ResourceSpec>,
    pub prompts: Vec<PromptSpec>,
}

struct CachedSpec {
    manifest: Manifest,
    tools_by_name: HashMap<String, usize>,
    list_payload: Vec<Value>,
}

fn cache() -> &'static CachedSpec {
    static CACHE: OnceLock<CachedSpec> = OnceLock::new();
    CACHE.get_or_init(|| {
        let manifest: Manifest =
            serde_json::from_str(MANIFEST).expect("embedded MCP tools.json must be valid JSON");
        let mut tools_by_name = HashMap::with_capacity(manifest.tools.len());
        let mut list_payload = Vec::with_capacity(manifest.tools.len());
        for (idx, t) in manifest.tools.iter().enumerate() {
            tools_by_name.insert(t.name.clone(), idx);
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), json!(t.name));
            obj.insert("title".into(), json!(title_case_name(&t.name)));
            obj.insert("description".into(), json!(t.description));
            obj.insert("inputSchema".into(), t.input_schema.clone());
            if let Some(os) = &t.output_schema {
                obj.insert("outputSchema".into(), os.clone());
            }
            obj.insert("annotations".into(), t.annotations.clone());
            list_payload.push(Value::Object(obj));
        }
        CachedSpec {
            manifest,
            tools_by_name,
            list_payload,
        }
    })
}

pub fn manifest() -> &'static Manifest {
    &cache().manifest
}

pub fn tool_spec(name: &str) -> Option<&'static ToolSpec> {
    let c = cache();
    c.tools_by_name.get(name).map(|&idx| &c.manifest.tools[idx])
}

fn title_case_name(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => {
                    let mut out = first.to_uppercase().collect::<String>();
                    out.push_str(&chars.as_str().to_lowercase());
                    out
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn list_tools_payload() -> &'static [Value] {
    &cache().list_payload
}

pub fn annotations_for(name: &str) -> Value {
    tool_spec(name)
        .map(|t| t.annotations.clone())
        .unwrap_or_else(|| json!({}))
}

pub fn tool_module(name: &str) -> Option<String> {
    let m = manifest();
    m.tool_modules
        .get(name)
        .cloned()
        .or_else(|| tool_spec(name).and_then(|t| t.module.clone()))
        .filter(|s| !s.is_empty())
}

pub fn is_read_only(name: &str) -> bool {
    tool_spec(name)
        .and_then(|t| t.annotations.get("readOnlyHint"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub fn wraps_result(name: &str) -> bool {
    tool_spec(name)
        .and_then(|t| t.output_schema.as_ref())
        .map(|s| s.get("properties").and_then(|p| p.get("result")).is_some())
        .unwrap_or(false)
}
