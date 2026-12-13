use crate::{
    android, commands, fastsh, files, git, jobs, network, plan, processes, search, telemetry,
    worker, x_post,
};
use anyhow::Result;
use gateway_core::{CATALOG, Contracts};
use rmcp::{ErrorData, RoleServer, ServerHandler, model::*, service::RequestContext};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};

#[derive(Deserialize)]
struct Discovery {
    info: ServerConfig,
    tools: Vec<Tool>,
}

#[derive(Clone)]
pub struct Gateway {
    discovery: Arc<Discovery>,
    contracts: Arc<Contracts>,
    audit: Option<PathBuf>,
    started: f64,
}

fn failure(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text)])
}

fn structured(value: Value) -> Result<CallToolResult> {
    let mut result = CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string_pretty(&value)?,
    )]);
    result.structured_content = Some(value);
    result.is_error = Some(false);
    Ok(result)
}

pub async fn read_step(name: &str, a: &Value) -> Result<Value> {
    match name {
        "path_info" | "glob_paths" => {
            if let Some(result) = files::call(name, a).await {
                return result;
            }
        }
        "search_text" => {
            if let Some(result) = search::call(name, a).await {
                return result;
            }
        }
        "get_environment" => return crate::environment_tool(name, a),
        _ => anyhow::bail!("local_read_plan_invalid"),
    }
    let mut response = worker::call(name, a).await?;
    anyhow::ensure!(response["value"].is_object(), "read_step_failed");
    Ok(response["value"].take())
}

impl Gateway {
    pub fn load(audit: Option<PathBuf>) -> Result<Self> {
        Ok(Self {
            discovery: Arc::new(serde_json::from_str(CATALOG)?),
            contracts: Arc::new(Contracts::load()?),
            audit,
            started: jiff::Timestamp::now().as_millisecond() as f64 / 1000.0,
        })
    }

    async fn invoke(&self, name: &str, a: &Value) -> Result<CallToolResult> {
        match name {
            "get_environment" | "set_environment" => {
                return structured(crate::environment_tool(name, a)?);
            }
            "tool_log_info" => return structured(telemetry::info()),
            _ => {}
        }
        // None は未担当を表す。実行開始後のエラーを他の実装に再送しない。
        macro_rules! dispatch {
            ($($module:ident),+) => {$(
                if let Some(result)=$module::call(name,a).await {
                    return match result{
                        Ok(value) if matches!(name,"adb_screenshot"|"x_fetch_post")=>Ok(serde_json::from_value(value)?),
                        Ok(value)=>structured(value),
                        Err(e) if ["git_","adb_","fastsh_","job_","wait_"].iter().any(|p| name.starts_with(p))=>
                            Ok(failure(format!("Error executing tool {name}: {e}"))),
                        Err(e)=>Err(e)
                    }
                }
            )+};
        }
        dispatch!(
            x_post, plan, files, search, commands, processes, git, network, android, fastsh, jobs
        );
        let mut response = worker::call(name, a).await?;
        if let Some(message) = response["error"].as_str() {
            return Ok(failure(message));
        }
        if let Some(wire) = response.get_mut("wire") {
            return Ok(serde_json::from_value(wire.take())?);
        }
        let mut value = response["value"].take();
        if name == "start_process"
            && let Some(pid) = value["pid"].as_u64()
        {
            processes::remember_worker(pid as u32);
        }
        if name == "system_info" {
            value["gateway"]["pid"] = json!(std::process::id());
            value["gateway"]["started_at"] = json!(self.started);
            value["gateway"]["fastsh"] = fastsh::status().await;
        }
        structured(value)
    }
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        self.discovery.info.clone()
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(
            self.discovery.tools.clone(),
        ))
    }
    async fn call_tool(
        &self,
        req: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = req.name.as_ref();
        let known = self.contracts.contains(name);
        let mut record = telemetry::Record::begin(
            self.audit.as_deref(),
            if known { name } else { "unknown" },
            ctx.id.to_string(),
        )?;
        let result = match self
            .contracts
            .prepare(name, Value::Object(req.arguments.unwrap_or_default()))
        {
            Err(e) => failure(e.to_string()),
            Ok(args) => {
                record.start(&args);
                tokio::select! {
                    biased;
                    ()=ctx.ct.cancelled()=>return Err(ErrorData::internal_error("cancelled",None)),
                    result=self.invoke(name,&args)=>result.unwrap_or_else(|_|failure(format!("Error executing tool {name}")))
                }
            }
        };
        record.result(&result);
        record.finish(result.is_error.unwrap_or(false))?;
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_roundtrip() -> Result<()> {
        let gateway = Gateway::load(None)?;
        let raw: Value = serde_json::from_str(CATALOG)?;
        assert_eq!(json!(gateway.discovery.info), raw["info"]);
        for (index, tool) in gateway.discovery.tools.iter().enumerate() {
            assert_eq!(json!(tool), raw["tools"][index], "{}", tool.name);
        }
        Ok(())
    }
}
