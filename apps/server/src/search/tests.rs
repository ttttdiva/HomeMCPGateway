use super::*;
use std::fs;

#[test]
fn defaults_never_disable_result_limits() -> Result<()> {
    let args = json!({"root":".", "query":"x", "timeout_sec":-1, "max_results":0});
    let q = Search::parse(&args)?;
    assert_eq!(q.max_files, None);
    assert_eq!(expand_root("./a/b/"), Path::new("a").join("b"));
    assert_eq!(expand_root(""), Path::new("."));
    assert_eq!(q.max_results, 10_000);
    assert!(q.deadline > Instant::now());
    assert_eq!(limit(&json!(-5)), 10_000);
    assert_eq!(limit(&json!(2_000_000)), 1_000_000);
    assert_eq!(rg_text(&json!({"bytes":"Yf8="})), "a�");
    Ok(())
}

#[tokio::test]
async fn excludes_only_descendants_and_matches_literal_arguments() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join(".local").join("検索 先");
    fs::create_dir_all(root.join(".local"))?;
    fs::write(root.join(".local").join("hidden.txt"), "--a+b")?;
    fs::write(root.join("ignored.md"), "--a+b")?;
    let file = root.join("visible file.txt");
    fs::write(&file, "first\r\n--A+B\r\n")?;
    for max in [Value::Null, json!(10)] {
        let result = search(&json!({
            "root": root, "query":"--a+b", "file_glob":"*.txt", "max_files":max
        }))
        .await?;
        assert_eq!(
            result["results"],
            json!([{"path":file,"line":2,"text":"--A+B"}])
        );
        assert_eq!(result["partial"], false);
        assert_eq!(result["scanned_files"], 1);
        if find_rg().is_ok() {
            assert_eq!(result["backend"], "ripgrep");
        }
    }
    Ok(())
}

#[tokio::test]
async fn fallback_stops_before_the_output_budget_is_exceeded() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("a.txt"), "result\n")?;
    let a = json!({"root":tmp.path(), "query":"result"});
    let mut out = Output {
        bytes: OUTPUT_BYTES - 1,
        ..Output::default()
    };
    fallback::scan(&Search::parse(&a)?, &mut out).await;
    assert!(out.truncated);
    assert!(out.results.is_empty());
    Ok(())
}

#[tokio::test]
async fn bounds_nonmatching_files_and_stops_at_first_match() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    for n in 0..5 {
        fs::write(tmp.path().join(format!("{n}.txt")), "needle\n".repeat(200))?;
    }
    let bounded = search(&json!({
        "root":tmp.path(), "query":"Needle", "case_sensitive":true, "max_files":2
    }))
    .await?;
    assert_eq!(bounded["results"], json!([]));
    assert_eq!(bounded["partial"], true);
    assert_eq!(bounded["scanned_files"], 2);
    let one = search(&json!({"root":tmp.path(), "query":"NEEDLE", "max_results":1})).await?;
    assert_eq!(one["results"][0]["line"], 1);
    assert!(one["results"][1].is_null());
    assert_eq!(one["truncated"], true);
    assert_eq!(one["partial"], true);
    assert_eq!(one["timed_out"], false);
    tmp.close()?;
    Ok(())
}

#[tokio::test]
async fn fallback_matches_over_utf8_boundary_without_unbounded_lines() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("s.txt");
    let mut body = "x".repeat(65_535);
    body.push_str("日Ab\r\n2\r日ab");
    fs::write(&file, body)?;
    let a = json!({"root":tmp.path(), "query":"日ab"});
    let mut out = Output::default();
    fallback::scan(&Search::parse(&a)?, &mut out).await;
    assert_eq!(out.results.len(), 2);
    assert_eq!(out.results[0]["text"], format!("{}日", "x".repeat(65_535)));
    assert_eq!(
        out.results[1],
        json!({"path":file, "line":3, "text":"日ab"})
    );
    Ok(())
}

#[tokio::test]
async fn expired_deadline_never_restarts_a_scan() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("x.txt"), "match")?;
    let output = search(&json!({"root":tmp.path(), "query":"match", "timeout_sec":1e-12})).await?;
    assert_eq!(output["timed_out"], true);
    assert_eq!(output["partial"], true);
    assert_eq!(output["results"], json!([]));
    Ok(())
}
