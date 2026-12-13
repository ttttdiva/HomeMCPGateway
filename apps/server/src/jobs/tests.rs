use super::*;

fn reserve(runtime: &Path) -> Result<(String, PathBuf)> {
    let id = Uuid::new_v4().to_string();
    let dir = runtime.join("jobs").join(&id);
    fs::create_dir_all(&dir)?;
    Ok((id, dir))
}

#[tokio::test]
async fn incomplete_and_invalid_reservations() -> Result<()> {
    let runtime = tempfile::tempdir()?;
    let (id, _) = reserve(runtime.path())?;
    let args = json!({"job_id":id, "runtime_dir":runtime.path()});
    let result = query("job_tail", &args).await?;
    assert_eq!(result["error_code"], "reservation_incomplete");
    assert_eq!(result["stdout"], "");
    assert_eq!(result["stderr_truncated"], false);
    assert!(status("../jobs", runtime.path().to_str()).await.is_err());
    assert!(
        query(
            "job_wait",
            &json!({"timeout_sec":-1,"job_id":id,"runtime_dir":runtime.path()})
        )
        .await
        .is_err()
    );
    assert!(
        query(
            "job_tail",
            &json!({"max_bytes":-1,"job_id":id,"runtime_dir":runtime.path()})
        )
        .await
        .is_err()
    );
    assert!(call("job_stop", &args).await.is_none());
    Ok(())
}

#[tokio::test]
async fn pending_stop_times_out_and_terminal_logs_remain_readable() -> Result<()> {
    let runtime = tempfile::tempdir()?;
    let (id, dir) = reserve(runtime.path())?;
    let mut args = json!({"job_id": id, "runtime_dir": runtime.path(), "timeout_sec": 0});
    let path = dir.join("metadata.json");
    let mut raw = json!({"job_id": id, "status":"stopping", "_stop_targets":{"42": 123.5},
                         "started_at":1, "stdout_path":dir.join("out"),"stderr_path":dir.join("err")});
    fs::write(dir.join("out"), "x".repeat(5000))?;
    fs::write(&path, raw.to_string())?;
    let pending = query("job_wait", &args).await?;
    assert_eq!(pending["timed_out"], true);
    assert_eq!(pending["status"], "stopping");
    assert!(pending.get("_stop_targets").is_none());
    assert_eq!(pending["last_output"], "x".repeat(4000));
    assert_eq!(fs::read_to_string(&path)?, raw.to_string());
    raw["status"] = json!("stopped");
    raw["finished_at"] = json!(3.25);
    fs::write(&path, raw.to_string())?;
    fs::write(dir.join("err"), "abcdef")?;
    let terminal = query("job_wait", &args).await?;
    assert_eq!(terminal["timed_out"], false);
    assert_eq!(terminal["elapsed_sec"], 2.25);
    assert!(terminal.get("last_output").is_none());
    args["max_bytes"] = json!(4);
    let limited = query("job_tail", &args).await?;
    assert_eq!(limited["stdout"], "xxxx");
    assert_eq!(limited["stderr"], "cdef");
    assert_eq!(limited["stderr_truncated"], true);
    args["max_bytes"] = json!(0);
    let full = query("job_tail", &args).await?;
    assert_eq!(full["stdout"], "x".repeat(5000));
    assert_eq!(full["stderr_truncated"], false);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_wait_leaves_the_job_reconnectable() -> Result<()> {
    let runtime = tempfile::tempdir()?;
    let (id, dir) = reserve(runtime.path())?;
    let path = dir.join("metadata.json");
    let args = json!({"job_id":id,"runtime_dir":runtime.path(),"timeout_sec":30});
    let original = json!({"job_id":id,"status":"stopping","_stop_targets":{"123":1.0}}).to_string();
    fs::write(&path, &original)?;
    let (cancelled, current) = tokio::join!(
        tokio::time::timeout(Duration::from_millis(40), query("job_wait", &args)),
        query("job_status", &args),
    );
    assert!(cancelled.is_err());
    assert_eq!(current?["status"], "stopping");
    assert_eq!(fs::read_to_string(&path)?, original);
    fs::write(
        &path,
        json!({"job_id":id,"status":"stopped","exit_code":7}).to_string(),
    )?;
    let result = query("job_wait", &args).await?;
    assert_eq!(result["exit_code"], 7);
    assert_eq!(result["timed_out"], false);
    Ok(())
}

#[tokio::test]
async fn missing_worker_observes_only_safe_diagnostics() -> Result<()> {
    let runtime = tempfile::tempdir()?;
    let (id, dir) = reserve(runtime.path())?;
    let args = json!({"job_id": id,"runtime_dir":runtime.path()});
    fs::write(
        dir.join("metadata.json"),
        json!({"job_id":id, "status":"starting", "started_at":0}).to_string(),
    )?;
    assert_eq!(query("job_status", &args).await?["status"], "lost");
    fs::write(
        dir.join("worker.failure.json"),
        json!({
            "schema":1,"stage":"worker_pid_metadata_save","exception_type":"PermissionError",
            "message":"private","winerror":32,"at_utc":"private","command":"private"
        })
        .to_string(),
    )?;
    let unknown = query("job_status", &args).await?;
    assert_eq!(unknown["error_code"], "worker_metadata_save_failed");
    assert_eq!(unknown["error_detail"]["winerror"], 32);
    assert!(!unknown.to_string().contains("private"));
    Ok(())
}

#[test]
fn list_filters_orders_and_limits_the_response() -> Result<()> {
    let runtime = tempfile::tempdir()?;
    let root = runtime.path().join("jobs");
    for i in 1..=140 {
        let (id, dir) = reserve(runtime.path())?;
        fs::write(
            dir.join("metadata.json"),
            json!({"job_id":id, "status":"exited",
            "started_at":i, "finished_at":i, "summary":"x".repeat(4000)})
            .to_string(),
        )?;
    }
    let (_, bad) = reserve(runtime.path())?;
    fs::write(bad.join("metadata.json"), "{")?;
    let all = list(&root, false)?;
    assert_eq!(all["errors"][0]["path"], json!(bad.join("metadata.json")));
    assert_eq!(all["jobs"][0]["started_at"], 140);
    let count = all["jobs"].as_array().context("missing jobs")?.len();
    assert!(count < 140);
    assert_eq!(all["jobs_omitted"], 140 - count);
    let active = list(&root, true)?;
    assert_eq!(active["jobs"], json!([]));
    assert_eq!(active["errors"], all["errors"]);
    Ok(())
}
