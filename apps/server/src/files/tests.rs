use super::*;

fn run(name: &str, a: &Value) -> Result<Value> {
    execute(name, a, &CancellationToken::new())
}

#[test]
fn cancelled_queued_write_never_opens_the_target() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let path = sandbox.path().join("target");
    let token = CancellationToken::new();
    token.cancel();
    let result = execute("write_text", &json!({"path":path,"text":"data"}), &token);
    assert!(result.is_err());
    assert!(!path.exists());
    Ok(())
}

#[tokio::test]
async fn text_newlines_bom_character_budget_and_append() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let path = sandbox.path().join("子").join("文字列.txt");
    let write = json!({"path":path,"text":"😀あ\n","encoding":"utf-8-sig"});
    let out = call("write_text", &write).await.context("write_text")??;
    assert_eq!(out["bytes"], fs::metadata(&path)?.len());
    let append = json!({"path":path,"text":"終","encoding":"utf-8-sig"});
    let size = run("append_text", &append)?["bytes"]
        .as_u64()
        .context("bytes")?;
    assert_eq!(size, if cfg!(windows) { 15 } else { 14 });
    let text = run("read_text", &append)?;
    assert_eq!(
        text,
        json!({"path":path,"text":"😀あ\n終","truncated":false})
    );
    let short = run(
        "read_text",
        &json!({"path":path,"max_chars":2,"encoding":"UTF-8-SIG"}),
    )?;
    assert_eq!(short, json!({"path":path,"text":"😀あ","truncated":true}));
    // 非対応文字コードの委譲は既存ファイルを開く前に決める。
    let alternate = json!({"path":path,"encoding":"cp932","text":"上書き禁止"});
    assert!(call("write_text", &alternate).await.is_none());
    assert_eq!(text, run("read_text", &append)?);
    Ok(())
}

#[test]
fn binary_hashes_and_file_metadata() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let path = sandbox.path().join("data.bin");
    let args = json!({"path":path,"base64_data":"YWJj\n"});
    assert_eq!(run("path_info", &args)?["exists"], false);
    assert_eq!(run("write_file_base64", &args)?["bytes"], 3);
    assert_eq!(
        run("read_file_base64", &args)?,
        json!({"path":path,"base64":"YWJj","size":3})
    );
    let hash = run("hash_file", &args)?;
    assert_eq!(hash["algorithm"], "sha256");
    assert_eq!(
        hash["digest"],
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let info = run("path_info", &args)?;
    assert_eq!(info["absolute"], path.to_string_lossy().as_ref());
    assert_eq!(info["size"], 3);
    assert_eq!(info["is_file"], true);
    assert_eq!(info["is_dir"], false);
    assert_eq!(info["is_symlink"], false);
    #[cfg(windows)]
    assert_eq!(info["mode"], 0o100666);
    Ok(())
}

#[test]
fn recursive_and_terminal_glob_hidden_paths_and_limits() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let root = sandbox.path();
    let nested = root.join("sub");
    let dir_args = json!({"path":nested,"exist_ok":false});
    run("make_directory", &dir_args)?;
    assert!(run("make_directory", &dir_args).is_err());
    fs::write(root.join(".hidden.txt"), "")?;
    fs::write(root.join("one.txt"), "")?;
    fs::write(nested.join("two.txt"), "")?;
    let pattern = root.join("**").join("*.txt");
    let all = run("glob_paths", &json!({"pattern":pattern}))?;
    assert_eq!(
        all["matches"],
        json!([nested.join("two.txt"), root.join("one.txt")])
    );
    assert_eq!(all["partial"], false);
    let limited = run("glob_paths", &json!({"pattern":pattern,"max_results":1}))?;
    assert_eq!(limited["matches"].as_array().map(Vec::len), Some(1));
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["partial"], true);
    let timed = run(
        "glob_paths",
        &json!({"pattern":pattern,"timeout_sec":1e-12}),
    )?;
    assert_eq!(timed["timed_out"], true);
    let tree = run("glob_paths", &json!({"pattern":root.join("**")}))?;
    assert_eq!(tree["matches"].as_array().map(Vec::len), Some(4));
    let listing = run("list_directory", &json!({"path":root,"recursive":true}))?;
    assert_eq!(listing["items"].as_array().map(Vec::len), Some(4));
    Ok(())
}

#[test]
fn copy_move_delete_and_hard_link_protection() -> Result<()> {
    let sandbox = tempfile::tempdir()?;
    let root = sandbox.path();
    let source = root.join("a");
    fs::create_dir(&source)?;
    fs::write(source.join("data"), "original")?;
    fs::hard_link(source.join("data"), root.join("alias"))?;
    assert!(
        run(
            "copy_path",
            &json!({"source":source.join("data"),"destination":root.join("alias")})
        )
        .is_err()
    );
    assert_eq!(fs::read_to_string(source.join("data"))?, "original");
    let copy = root.join("b");
    let args = json!({"source":source,"destination":copy,"overwrite":false});
    run("copy_path", &args)?;
    assert!(run("copy_path", &args).is_err());
    let target = root.join("destination");
    fs::create_dir(&target)?;
    let result = run("move_path", &json!({"source":copy,"destination":target}))?;
    assert_eq!(result["destination"], json!(target.join("b")));
    assert_eq!(
        fs::read_to_string(target.join("b").join("data"))?,
        "original"
    );
    assert!(run("delete_path", &json!({"path":target,"recursive":false})).is_err());
    assert!(run("delete_path", &json!({"path":target,"recursive":"false"})).is_err());
    assert!(target.is_dir());
    run("delete_path", &json!({"path":target}))?;
    assert!(!target.exists());
    Ok(())
}
