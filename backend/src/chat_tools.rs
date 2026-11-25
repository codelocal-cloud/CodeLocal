//! Bounded tool proposals only. Provider output is untrusted data.
//! No dispatcher, credentials, workspace contents or permission grants.
use crate::provider_transport::ProbeError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
const MAX_ARGS: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "name", content = "arguments")]
pub(crate) enum Action {
    #[serde(rename = "workspace_list")]
    List(Empty),
    #[serde(rename = "workspace_info")]
    Info(Info),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Empty {}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Info {
    pub(crate) workspace_key: String,
}
impl Action {
    pub(crate) fn parse(name: &str, args: &str) -> Result<Self, ProbeError> {
        if args.len() > MAX_ARGS || !args.trim_start().starts_with('{') {
            return Err(ProbeError::Response);
        }
        match name {
            "workspace_list" => serde_json::from_str::<Empty>(args)
                .map(Self::List)
                .map_err(|_| ProbeError::Response),
            "workspace_info" => {
                let value: Info = serde_json::from_str(args).map_err(|_| ProbeError::Response)?;
                let (device, workspace) = value
                    .workspace_key
                    .rsplit_once("::")
                    .ok_or(ProbeError::Response)?;
                if value.workspace_key.len() > 512
                    || device.is_empty()
                    || device.chars().any(char::is_control)
                    || !crate::runtime::valid_workspace_id(workspace)
                {
                    return Err(ProbeError::Response);
                }
                Ok(Self::Info(value))
            }
            _ => Err(ProbeError::Response),
        }
    }
}
pub(crate) fn schema(protocol: &str) -> Result<Value, ProbeError> {
    let definitions = [
        (
            "workspace_list",
            "Propose listing registered workspace metadata. Does not execute.",
            json!({"type":"object","properties":{},"required":[],"additionalProperties":false}),
        ),
        (
            "workspace_info",
            "Propose inspecting registered workspace metadata by exact key. Does not execute.",
            json!({"type":"object","properties":{"workspaceKey":{"type":"string","minLength":1,"maxLength":512}},"required":["workspaceKey"],"additionalProperties":false}),
        ),
    ];
    let mut tools = Vec::new();
    for (name, description, parameters) in definitions {
        tools.push(match protocol{
            "chat_completions"=>json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}}),
            "responses"=>json!({"type":"function","name":name,"description":description,"parameters":parameters,"strict":true}),
            "anthropic_messages"=>json!({"name":name,"description":description,"input_schema":parameters}),
            _=>return Err(ProbeError::Response)
        });
    }
    Ok(json!(tools))
}
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Proposal {
    pub call_id: String,
    #[serde(flatten)]
    pub action: Action,
}
#[derive(Default)]
pub(crate) struct Collector {
    call: Option<Pending>,
}
struct Pending {
    index: u64,
    id: String,
    item_id: Option<String>,
    name: String,
    args: String,
    closed: bool,
    args_done: bool,
}
pub(crate) fn safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn string(v: &Value) -> Result<&str, ProbeError> {
    v.as_str().ok_or(ProbeError::Response)
}
fn index(v: &Value) -> Result<u64, ProbeError> {
    v.as_u64().filter(|n| *n <= 31).ok_or(ProbeError::Response)
}
impl Collector {
    pub fn has_call(&self) -> bool {
        self.call.is_some()
    }
    fn start(
        &mut self,
        index: u64,
        id: &str,
        item: Option<&str>,
        name: &str,
    ) -> Result<(), ProbeError> {
        if self.call.is_some()
            || !safe_id(id)
            || item.is_some_and(|s| !safe_id(s))
            || !matches!(name, "workspace_list" | "workspace_info")
        {
            return Err(ProbeError::Response);
        }
        self.call = Some(Pending {
            index,
            id: id.into(),
            item_id: item.map(str::to_owned),
            name: name.into(),
            args: String::new(),
            closed: false,
            args_done: false,
        });
        Ok(())
    }
    fn pending(&mut self, index: u64, item: Option<&str>) -> Result<&mut Pending, ProbeError> {
        self.call
            .as_mut()
            .filter(|p| p.index == index && p.item_id.as_deref() == item && !p.closed)
            .ok_or(ProbeError::Response)
    }
    fn append(&mut self, index: u64, item: Option<&str>, fragment: &str) -> Result<(), ProbeError> {
        let p = self.pending(index, item)?;
        if p.args_done || p.args.len() + fragment.len() > MAX_ARGS {
            return Err(ProbeError::Response);
        }
        p.args.push_str(fragment);
        Ok(())
    }
    fn close(&mut self, index: u64, item: Option<&str>) -> Result<(), ProbeError> {
        let p = self.pending(index, item)?;
        Action::parse(&p.name, &p.args)?;
        p.closed = true;
        Ok(())
    }
    pub fn chat_chunk(&mut self, v: &Value) -> Result<(), ProbeError> {
        let calls = v
            .as_array()
            .filter(|a| a.len() == 1)
            .ok_or(ProbeError::Response)?;
        let c = &calls[0];
        let i = index(&c["index"])?;
        if i != 0 {
            return Err(ProbeError::Response);
        }
        let f = c["function"].as_object().ok_or(ProbeError::Response)?;
        if self.call.is_none() {
            if c["type"] != "function" {
                return Err(ProbeError::Response);
            }
            self.start(i, string(&c["id"])?, None, string(&c["function"]["name"])?)?;
        } else {
            let p = self.pending(i, None)?;
            if c.get("id").is_some_and(|v| v.as_str() != Some(&p.id))
                || c.get("type").is_some_and(|v| v != "function")
                || f.get("name").is_some_and(|v| v.as_str() != Some(&p.name))
            {
                return Err(ProbeError::Response);
            }
        }
        if let Some(a) = f.get("arguments") {
            self.append(i, None, string(a)?)?;
        }
        Ok(())
    }
    pub fn chat_finish(&mut self) -> Result<(), ProbeError> {
        self.close(0, None)
    }
    pub fn responses(&mut self, kind: &str, v: &Value) -> Result<bool, ProbeError> {
        match kind {
            "response.output_item.added" if v["item"]["type"] == "function_call" => {
                let item = &v["item"];
                if item["arguments"].as_str() != Some("") {
                    return Err(ProbeError::Response);
                }
                self.start(
                    index(&v["output_index"])?,
                    string(&item["call_id"])?,
                    Some(string(&item["id"])?),
                    string(&item["name"])?,
                )?;
            }
            "response.function_call_arguments.delta" => self.append(
                index(&v["output_index"])?,
                Some(string(&v["item_id"])?),
                string(&v["delta"])?,
            )?,
            "response.function_call_arguments.done" => {
                let p = self.pending(index(&v["output_index"])?, Some(string(&v["item_id"])?))?;
                if p.args_done
                    || string(&v["arguments"])? != p.args
                    || v.get("name").is_some_and(|n| n.as_str() != Some(&p.name))
                {
                    return Err(ProbeError::Response);
                }
                p.args_done = true;
            }
            "response.output_item.done" if v["item"]["type"] == "function_call" => {
                let item = &v["item"];
                let i = index(&v["output_index"])?;
                let item_id = string(&item["id"])?;
                let p = self.pending(i, Some(item_id))?;
                if !p.args_done
                    || item["status"] != "completed"
                    || string(&item["call_id"])? != p.id
                    || string(&item["name"])? != p.name
                    || string(&item["arguments"])? != p.args
                {
                    return Err(ProbeError::Response);
                }
                self.close(i, Some(item_id))?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    pub fn responses_finish(&self, v: &Value) -> Result<(), ProbeError> {
        let Some(p) = &self.call else {
            // Reject a hidden terminal function call, even if no deltas arrived.
            if v.as_array()
                .is_some_and(|a| a.iter().any(|x| x["type"] == "function_call"))
            {
                return Err(ProbeError::Response);
            }
            return Ok(());
        };
        let output = v.as_array().ok_or(ProbeError::Response)?;
        let mut calls = output
            .iter()
            .enumerate()
            .filter(|(_, x)| x["type"] == "function_call");
        let (i, c) = calls.next().ok_or(ProbeError::Response)?;
        if calls.next().is_some()
            || !p.closed
            || i as u64 != p.index
            || c["status"] != "completed"
            || c["id"].as_str() != p.item_id.as_deref()
            || c["call_id"].as_str() != Some(&p.id)
            || c["name"].as_str() != Some(&p.name)
            || c["arguments"].as_str() != Some(&p.args)
        {
            return Err(ProbeError::Response);
        }
        Ok(())
    }
    pub fn anthropic(&mut self, kind: &str, v: &Value) -> Result<bool, ProbeError> {
        match kind {
            "content_block_start" if v["content_block"]["type"] == "tool_use" => {
                let c = &v["content_block"];
                if !c["input"].as_object().is_some_and(|o| o.is_empty()) {
                    return Err(ProbeError::Response);
                }
                self.start(
                    index(&v["index"])?,
                    string(&c["id"])?,
                    None,
                    string(&c["name"])?,
                )?;
            }
            "content_block_delta" if v["delta"]["type"] == "input_json_delta" => self.append(
                index(&v["index"])?,
                None,
                string(&v["delta"]["partial_json"])?,
            )?,
            "content_block_stop"
                if self
                    .call
                    .as_ref()
                    .is_some_and(|p| v["index"].as_u64() == Some(p.index)) =>
            {
                let i = index(&v["index"])?;
                let p = self.pending(i, None)?;
                if p.args.is_empty() {
                    p.args = "{}".into();
                }
                self.close(i, None)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    pub(crate) fn native_call(&self) -> Option<crate::chat_native::Call> {
        let p = self.call.as_ref()?;
        if !p.closed || p.index != 0 {
            return None;
        }
        Some(crate::chat_native::Call {
            call_id: p.id.clone(),
            item_id: p.item_id.clone(),
            name: p.name.clone(),
            arguments: p.args.clone(),
        })
    }
    pub fn proposal(&self) -> Result<Option<Proposal>, ProbeError> {
        let Some(p) = &self.call else {
            return Ok(None);
        };
        if !p.closed {
            return Err(ProbeError::Response);
        }
        Ok(Some(Proposal {
            call_id: p.id.clone(),
            action: Action::parse(&p.name, &p.args)?,
        }))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_schema_and_args() {
        for proto in ["chat_completions", "responses", "anthropic_messages"] {
            assert_eq!(schema(proto).unwrap().as_array().unwrap().len(), 2);
        }
        assert!(Action::parse("workspace_list", "{}").is_ok());
        assert!(Action::parse("workspace_info", r#"{"workspaceKey":"device::workspace"}"#).is_ok());
        for (n, a) in [
            ("terminal", "{}"),
            ("workspace_list", r#"{"command":"x"}"#),
            (
                "workspace_info",
                r#"{"workspaceKey":"device::workspace","workspaceKey":"other::workspace"}"#,
            ),
            ("workspace_info", r#"{"workspaceKey":"bad"}"#),
        ] {
            assert!(Action::parse(n, a).is_err());
        }
    }
}
