use std::collections::{BTreeMap, HashSet};

use axum::http::StatusCode;
use serde_json::{json, Map, Value};

use super::ApiError;

pub enum Event {
    Chunk(Value),
    Done,
}

pub fn decode(data: &str) -> Result<Event, ApiError> {
    if data.trim() == "[DONE]" {
        return Ok(Event::Done);
    }
    let payload: Value = serde_json::from_str(data).map_err(|_| invalid_stream())?;
    check_chunk(&payload)?;
    Ok(Event::Chunk(payload))
}

pub fn check_chunk(payload: &Value) -> Result<(), ApiError> {
    if payload.get("error").is_some_and(|error| !error.is_null()) {
        return Err(ApiError::upstream(None, payload));
    }
    if let Some(code) = payload.get("code") {
        if !matches!(code.as_i64(), Some(0 | 200)) && !matches!(code.as_str(), Some("0" | "200")) {
            return Err(ApiError::upstream(None, payload));
        }
    }
    if payload.get("choices").and_then(Value::as_array).is_none() {
        return Err(invalid_stream());
    }
    Ok(())
}

pub fn normalize_completion(completion: &mut Value) {
    if let Some(choices) = completion["choices"].as_array_mut() {
        for choice in choices {
            // WorkBuddy emits an empty refusal placeholder even for a successful reply.
            if let Some(refusal) = choice["message"].get_mut("refusal") {
                if refusal.as_str() == Some("") {
                    *refusal = Value::Null;
                }
            }
        }
    }
}

pub fn invalid_stream() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "invalid_upstream_response",
        "Invalid or incomplete upstream chat stream",
    )
}

#[derive(Default)]
pub struct Completion {
    metadata: Map<String, Value>,
    choices: BTreeMap<u64, Choice>,
}

#[derive(Default)]
struct Choice {
    fields: Map<String, Value>,
    message: Map<String, Value>,
    calls: BTreeMap<u64, Map<String, Value>>,
}

fn append_field(target: &mut Map<String, Value>, key: &str, value: &Value) {
    match (target.get_mut(key), value) {
        (Some(Value::String(current)), Value::String(fragment)) => current.push_str(fragment),
        (Some(Value::Array(current)), Value::Array(parts)) => current.extend(parts.iter().cloned()),
        (_, value) if !value.is_null() => {
            target.insert(key.into(), value.clone());
        }
        _ => {}
    }
}

pub struct Finishes {
    expected: u64,
    indexes: HashSet<u64>,
}

impl Finishes {
    pub fn new(expected: u64) -> Self {
        Self {
            expected,
            indexes: HashSet::new(),
        }
    }

    pub fn observe(&mut self, chunk: &Value) -> Result<(), ApiError> {
        for choice in chunk["choices"].as_array().ok_or_else(invalid_stream)? {
            let index = choice["index"]
                .as_u64()
                .filter(|index| *index < self.expected)
                .ok_or_else(invalid_stream)?;
            if choice["finish_reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty())
            {
                self.indexes.insert(index);
            }
        }
        Ok(())
    }

    pub fn require_complete(&self) -> Result<(), ApiError> {
        if self.indexes.len() as u64 == self.expected {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "invalid_upstream_response",
                format!(
                    "WorkBuddy finished {} of {} requested choices",
                    self.indexes.len(),
                    self.expected
                ),
            ))
        }
    }
}

pub fn has_token(chunk: &Value) -> bool {
    chunk["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            let delta = &choice["delta"];
            ["content", "reasoning_content", "reasoning", "refusal"]
                .iter()
                .any(|key| {
                    delta[*key].as_str().is_some_and(|value| !value.is_empty())
                        || delta[*key]
                            .as_array()
                            .is_some_and(|value| !value.is_empty())
                })
                || delta["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                || !delta["function_call"].is_null()
        })
    })
}

impl Completion {
    pub fn push(&mut self, chunk: Value) -> Result<(), ApiError> {
        let Value::Object(mut chunk) = chunk else {
            return Err(invalid_stream());
        };
        let Some(Value::Array(choices)) = chunk.remove("choices") else {
            return Err(invalid_stream());
        };
        self.metadata
            .extend(chunk.into_iter().filter(|(_, value)| !value.is_null()));
        for value in choices {
            let index = value["index"].as_u64().ok_or_else(invalid_stream)?;
            let Value::Object(mut fields) = value else {
                return Err(invalid_stream());
            };
            let delta = fields.remove("delta").ok_or_else(invalid_stream)?;
            let choice = self.choices.entry(index).or_default();
            if let Some(entries) = fields.get_mut("logprobs").and_then(Value::as_object_mut) {
                let logprobs = choice.fields.entry("logprobs").or_insert_with(|| json!({}));
                for (key, value) in entries.iter() {
                    append_field(logprobs.as_object_mut().unwrap(), key, value);
                }
                fields.remove("logprobs");
            }
            choice
                .fields
                .extend(fields.into_iter().filter(|(_, value)| !value.is_null()));
            if let Some(delta) = delta.as_object() {
                choice.push(delta)?;
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Value, ApiError> {
        if self.choices.is_empty()
            || self
                .choices
                .values()
                .any(|choice| !choice.fields.contains_key("finish_reason"))
        {
            return Err(invalid_stream());
        }
        self.metadata
            .insert("object".into(), json!("chat.completion"));
        self.metadata.insert(
            "choices".into(),
            Value::Array(self.choices.into_values().map(Choice::finish).collect()),
        );
        Ok(Value::Object(self.metadata))
    }
}

impl Choice {
    fn push(&mut self, delta: &Map<String, Value>) -> Result<(), ApiError> {
        for (key, value) in delta {
            match key.as_str() {
                "tool_calls" if value.is_array() => {
                    for call in value.as_array().unwrap() {
                        let index = call["index"].as_u64().ok_or_else(invalid_stream)?;
                        let fields = self.calls.entry(index).or_default();
                        for (key, value) in call.as_object().ok_or_else(invalid_stream)? {
                            match key.as_str() {
                                "index" => {}
                                "function" => Self::push_function(fields, key, value)?,
                                "id" | "type" => {
                                    if !value.is_null() {
                                        fields.insert(key.clone(), value.clone());
                                    }
                                }
                                _ => append_field(fields, key, value),
                            }
                        }
                    }
                }
                "function_call" if value.is_object() => {
                    Self::push_function(&mut self.message, key, value)?
                }
                "role" => {
                    if !value.is_null() {
                        self.message.insert(key.clone(), value.clone());
                    }
                }
                _ => append_field(&mut self.message, key, value),
            }
        }
        Ok(())
    }

    fn push_function(
        target: &mut Map<String, Value>,
        name: &str,
        value: &Value,
    ) -> Result<(), ApiError> {
        let function = target.entry(name).or_insert_with(|| json!({}));
        let function = function.as_object_mut().ok_or_else(invalid_stream)?;
        for (key, value) in value.as_object().ok_or_else(invalid_stream)? {
            append_field(function, key, value);
        }
        Ok(())
    }

    fn finish(mut self) -> Value {
        self.message
            .entry("role")
            .or_insert_with(|| json!("assistant"));
        self.message.entry("content").or_insert(Value::Null);
        if !self.calls.is_empty() {
            self.message.insert(
                "tool_calls".into(),
                Value::Array(self.calls.into_values().map(Value::Object).collect()),
            );
        }
        self.fields.entry("logprobs").or_insert(Value::Null);
        self.fields
            .insert("message".into(), Value::Object(self.message));
        Value::Object(self.fields)
    }
}
