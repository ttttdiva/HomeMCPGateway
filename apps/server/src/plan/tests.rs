use super::*;

#[test]
fn rejects_unbounded_reads_ambiguous_aliases_and_extra_arguments() {
    for invalid in [
        json!({"tool":"read_text","args":{"path":"x"}}),
        json!({"tool":"read_text","args":{"path":"x","max_chars":0}}),
        json!({"tool":"read_text","args":{"path":"x","max_chars":65_537}}),
        json!({"tool":"get_environment","args":{"name":""}}),
        json!({"tool":"get_environment","args":{"name":"a".repeat(257)}}),
        json!({"tool":"glob_paths","args":{"pattern":"*","max_results":2001}}),
        json!({"tool":"glob_paths","args":{"pattern":"*","timeout_sec":16}}),
        json!({"tool":"glob_paths","args":{"pattern":"*","recursive":"false"}}),
        json!({"tool":"search_text","args":{"root":".","query":"x","max_files":10001}}),
        json!({"tool":"search_text","args":{"root":".","query":"x","max_results":false}}),
        json!({"tool":"path_info","args":{"path":"x","write":true}}),
        json!({"tool":"path_info","args":{"path":"x"},"next":{}}),
        json!({"tool":"path_info","args":{"path":"x"},"arguments":{"path":"y"}}),
        json!({"tool":"path_info","operation":"read_text","args":{"path":"x"}}),
        json!({"tool":"write_text","args":{"path":"x","text":"forbidden"}}),
        json!({"tool":"local_read_plan","args":{"steps":[]}}),
        json!({"tool":"run_command","args":{"command":"secret"}}),
    ] {
        let args = json!({"steps":[{"operation":"path_info","args":{"path":"first"}}, invalid]});
        assert!(validate::parse(&args).is_err(), "{invalid}");
    }
}

#[test]
fn validates_plan_limits_and_supplies_native_defaults() -> Result<()> {
    let query = json!({"tool":"search_text","arguments":{"root":".","query":"q"}});
    let mut raw = json!({"steps":vec![query;16]});
    assert!(validate::parse(&raw).is_err());
    raw["max_steps"] = json!(16);
    let plan = validate::parse(&raw)?;
    assert_eq!(plan.steps.len(), 16);
    assert_eq!(plan.steps[0].args["max_results"], 1);
    assert_eq!(plan.steps[0].args["max_files"], 10_000);
    assert_eq!(plan.steps[0].args["timeout_sec"], 5.0);
    for (key, value) in [
        ("max_steps", 17),
        ("step_timeout_sec", 16),
        ("total_timeout_sec", 121),
        ("max_result_bytes", 511),
        ("max_result_bytes", 262_145),
    ] {
        let mut invalid = raw.clone();
        invalid[key] = json!(value);
        assert!(validate::parse(&invalid).is_err());
    }
    Ok(())
}

async fn run(raw: Value) -> Result<Value> {
    call("local_read_plan", &raw)
        .await
        .ok_or_else(|| anyhow::anyhow!("Rust での実行が必要です"))?
}

#[tokio::test]
async fn all_operations_run_in_order_with_native_limits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("sample.txt");
    std::fs::write(&path, "needle\nneedle\n")?;
    let result = run(json!({
        "step_timeout_sec": 15, "steps": [
            {"tool":"path_info","args":{"path":path}},
            {"tool":"read_text","args":{"path":path,"max_chars":64}},
            {"tool":"search_text","args":{"root":dir.path(),"query":"needle","timeout_sec":15}},
            {"tool":"glob_paths","args":{"pattern":dir.path().join("*.txt")}},
            {"tool":"get_environment","args":{"name":"GATEWAY_PLAN_TEST_UNUSED"}}
        ]
    }))
    .await?;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["steps_completed"], 5);
    assert_eq!(result["steps"][0]["result"]["exists"], true);
    assert_eq!(result["steps"][1]["result"]["truncated"], false);
    assert_eq!(result["steps"][2]["result"]["truncated"], true);
    assert_eq!(result["steps"][2]["result"]["results"][0]["line"], 1);
    assert_eq!(result["steps"][3]["result"]["matches"], json!([path]));
    assert_eq!(
        result["steps"][4]["result"]["name"],
        "GATEWAY_PLAN_TEST_UNUSED"
    );
    assert_eq!(result["output_bytes"], serde_json::to_vec(&result)?.len());
    dir.close()?;
    Ok(())
}

#[tokio::test]
async fn regular_file_read_tracks_characters_and_stops_on_first_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("read.txt");
    std::fs::write(&file, "\u{feff}あいう\r\nえお")?;
    let result = run(json!({"steps":[
        {"tool":"read_text","arguments":{"path":file,"encoding":"utf-8-sig","max_chars":4}},
        {"tool":"read_text","arguments":{"path":dir.path().join("secret_missing"),"max_chars":1}},
        {"tool":"get_environment","args":{"name":"NEVER_CALLED"}}
    ]}))
    .await?;
    assert_eq!(result["steps"][0]["result"]["text"], "あいう\n");
    assert_eq!(result["steps"][0]["result"]["truncated"], true);
    assert_eq!(result["steps_completed"], 1);
    assert_eq!(result["failed_step"], 2);
    assert_eq!(result["status"], "failed");
    assert_eq!(result["steps"][1]["error"], "step_failed");
    assert_eq!(result["steps"][1]["error_type"], "ValueError");
    assert!(result["steps"][2].is_null());
    assert!(!result.to_string().contains("secret_missing"));
    assert_eq!(result["output_bytes"], serde_json::to_vec(&result)?.len());
    Ok(())
}

#[tokio::test]
async fn limits_output_and_keeps_completed_prefix() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("test.txt");
    std::fs::write(&path, "💡".repeat(8000))?;
    let result = run(json!({"steps":[
        {"operation":"path_info","args":{"path":path}},
        {"operation":"read_text","args":{"path":path,"max_chars":8000}}
    ], "max_result_bytes":512}))
    .await?;
    let bytes = serde_json::to_vec(&result)?.len();
    assert!(bytes <= 512);
    assert_eq!(result["output_truncated"], true);
    assert_eq!(result["steps"][0]["operation"], "path_info");
    assert_eq!(result["output_bytes"], bytes);
    assert_eq!(
        result["steps_completed"],
        result["steps"].as_array().map_or(0, Vec::len)
    );
    Ok(())
}

#[tokio::test]
async fn deadlines_and_adapter_selection_precede_dispatch() -> Result<()> {
    let mut plan = json!({"steps":[{"tool":"get_environment","args":{"name":"PATH"}}]});
    plan["total_timeout_sec"] = json!(1e-12);
    let result = run(plan).await?;
    assert_eq!(result["failed_step"], 1);
    assert_eq!(result["reason"], "total_timeout");
    assert_eq!(result["steps"], json!([]));
    let mut args = json!({"steps":[
        {"operation":"read_text","args":{"path":"x","max_chars":1,"encoding":"cp932"}}
    ]});
    assert!(call("local_read_plan", &args).await.is_none());
    if let Some(steps) = args["steps"].as_array_mut() {
        steps.push(json!({"operation":"delete_path","args":{"path":"x"}}));
    }
    assert!(matches!(call("local_read_plan", &args).await, Some(Err(_))));
    Ok(())
}

#[test]
fn bounds_large_strings_before_serialization() {
    let (bounded, cut) = output::bounded(&json!({"text":"x".repeat(5_000_000)}), 512, 0);
    assert!(cut);
    assert_eq!(bounded["text"].as_str().map(str::len), Some(64));
}
