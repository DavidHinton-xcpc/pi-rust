use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_STEPS: usize = 32;
pub const MAX_DEFINITION_BYTES: usize = 64 * 1024;
pub const MAX_ARGUMENT_BYTES: usize = 64 * 1024;
const MAX_VALUE_DEPTH: usize = 32;

pub type Result<T> = std::result::Result<T, String>;
pub type Outputs = BTreeMap<String, Value>;

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Definition {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Step {
    pub id: String,
    pub tool: String,
    #[serde(default)]
    pub arguments: Map<String, Value>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Template {
    pub schema_version: u32,
    pub id: String,
    pub version: u32,
    pub definition: Definition,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TemplateOrigin {
    pub id: String,
    pub version: u32,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Revision {
    pub schema_version: u32,
    pub id: String,
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<TemplateOrigin>,
    pub definition: Definition,
}

pub fn valid_id(id: &str) -> bool {
    let mut chars = id.bytes();
    if !chars.next().is_some_and(|byte| byte.is_ascii_lowercase()) {
        return false;
    }
    id.len() <= 64
        && chars.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

pub fn validate_id(id: &str) -> Result<()> {
    if valid_id(id) {
        Ok(())
    } else {
        Err("ID must start with a lowercase ASCII letter and contain up to 64 letters, digits, or hyphens".into())
    }
}

fn valid_tool(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && name != crate::TOOL
}

impl TemplateOrigin {
    pub fn validate(&self) -> Result<()> {
        let id = self.id.split_once('/');
        if !id.is_some_and(|(namespace, name)| valid_id(namespace) && valid_id(name)) {
            return Err("template ID must be namespace/name".into());
        }
        if self.version == 0 {
            return Err("template version must be positive".into());
        }
        Ok(())
    }
}

impl Revision {
    pub fn validate(&self, id: &str, revision: u32) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION || self.id != id || self.revision != revision {
            return Err("stored workflow revision has the wrong identity or schema version".into());
        }
        if let Some(source) = &self.template {
            source.validate()?;
        }
        self.definition.validate()
    }
}

impl Definition {
    pub fn validate(&self) -> Result<()> {
        if self.description.len() > 2048 {
            return Err("workflow description exceeds 2048 UTF-8 bytes".into());
        }
        if !(1..=MAX_STEPS).contains(&self.steps.len()) {
            return Err(format!("workflow needs 1–{MAX_STEPS} steps"));
        }
        let mut previous = HashSet::new();
        for step in &self.steps {
            validate_id(&step.id).map_err(|err| format!("step {}: {err}", step.id))?;
            if !valid_tool(&step.tool) {
                return Err(format!("step {}: invalid or recursive tool name", step.id));
            }
            if previous.contains(step.id.as_str()) {
                return Err(format!("duplicate step ID {}", step.id));
            }
            if step.arguments.contains_key("__rpi")
                || step.arguments.contains_key("__rpiRuntimeKey")
            {
                return Err(format!("step {}: reserved host arguments", step.id));
            }
            step.resolve(&mut |reference| {
                if let Reference::Step { id, .. } = reference {
                    if !previous.contains(id) {
                        return Err(format!("step reference {id} must name an earlier step"));
                    }
                }
                Ok(Value::Null)
            })?;
            previous.insert(step.id.as_str());
        }
        bound(self, MAX_DEFINITION_BYTES, "workflow definition")
    }
}

impl Step {
    fn resolve(
        &self,
        visitor: &mut impl FnMut(Reference<'_>) -> Result<Value>,
    ) -> Result<Map<String, Value>> {
        self.arguments
            .iter()
            .map(|(key, value)| Ok((key.clone(), substitute(value, visitor, 0)?)))
            .collect::<Result<_>>()
            .map_err(|error| format!("step {}: {error}", self.id))
    }

    pub fn check_input(&self, input: Option<&Value>) -> Result<()> {
        self.resolve(&mut |reference| {
            if let (Some(input), Reference::Input(pointer)) = (input, reference) {
                lookup(input, pointer, "input")?;
            }
            Ok(Value::Null)
        })?;
        Ok(())
    }

    pub fn arguments(&self, input: &Value, outputs: &Outputs) -> Result<Map<String, Value>> {
        let mut remaining = MAX_ARGUMENT_BYTES;
        let args = self.resolve(&mut |reference| {
            let value = match reference {
                Reference::Input(pointer) => lookup(input, pointer, "input")?,
                Reference::Step { id, pointer } => {
                    let output = outputs
                        .get(id)
                        .ok_or_else(|| format!("missing output from {id}"))?;
                    lookup(output, pointer, id)?
                }
            };
            let size = serde_json::to_vec(value)
                .map_err(|error| error.to_string())?
                .len();
            remaining = remaining
                .checked_sub(size)
                .ok_or("resolved references exceed 64 KiB")?;
            Ok(value.clone())
        })?;
        bound(&args, MAX_ARGUMENT_BYTES, "resolved arguments")?;
        Ok(args)
    }
}

pub fn bound(value: &impl Serialize, max_bytes: usize, label: &str) -> Result<()> {
    let length = serde_json::to_vec(value)
        .map_err(|error| error.to_string())?
        .len();
    if length > max_bytes {
        return Err(format!("{label} exceeds {max_bytes} encoded bytes"));
    }
    Ok(())
}

enum Reference<'a> {
    Input(&'a str),
    Step { id: &'a str, pointer: &'a str },
}

fn pointer(value: &Value) -> Result<&str> {
    let pointer = value.as_str().ok_or("reference pointer must be a string")?;
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return Err("JSON Pointer must be empty or start with /".into());
    }
    let mut chars = pointer.bytes();
    while let Some(byte) = chars.next() {
        if byte == b'~' && !matches!(chars.next(), Some(b'0' | b'1')) {
            return Err("JSON Pointer escapes must be ~0 or ~1".into());
        }
    }
    Ok(pointer)
}

fn lookup<'a>(value: &'a Value, pointer: &str, source: &str) -> Result<&'a Value> {
    value
        .pointer(pointer)
        .ok_or_else(|| format!("{source} has no value at {pointer:?}"))
}

fn substitute(
    value: &Value,
    visitor: &mut impl FnMut(Reference<'_>) -> Result<Value>,
    depth: usize,
) -> Result<Value> {
    if depth > MAX_VALUE_DEPTH {
        return Err("workflow argument nesting exceeds 32 levels".into());
    }
    match value {
        Value::Object(object) if object.contains_key("$input") || object.contains_key("$step") => {
            if object.len() != 1 {
                return Err("reference objects must have exactly one key".into());
            }
            if let Some(value) = object.get("$input") {
                return visitor(Reference::Input(pointer(value)?));
            }
            let step = object["$step"]
                .as_object()
                .ok_or("$step must contain id and pointer")?;
            let id = step
                .get("id")
                .and_then(Value::as_str)
                .ok_or("$step needs an id")?;
            if step.len() != 2 || !step.contains_key("pointer") {
                return Err("$step must contain exactly id and pointer".into());
            }
            visitor(Reference::Step {
                id,
                pointer: pointer(&step["pointer"])?,
            })
        }
        Value::Object(object) => object
            .iter()
            .map(|(key, value)| Ok((key.clone(), substitute(value, visitor, depth + 1)?)))
            .collect::<Result<Map<_, _>>>()
            .map(Value::Object),
        Value::Array(values) => values
            .iter()
            .map(|value| substitute(value, visitor, depth + 1))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        _ => Ok(value.clone()),
    }
}
