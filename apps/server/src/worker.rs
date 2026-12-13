//! 1 つの子プロセスで観測と操作の状態を共有する。パイプ断で未確定になった
//! 操作は再送しない。次の新規呼び出しから新しい子を使用する。
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{Mutex, mpsc, oneshot},
};

type Reply = oneshot::Sender<Value>;
enum Message {
    Call(u64, Vec<u8>, Reply),
    Cancel(u64),
    Stop(oneshot::Sender<()>),
}
type Pipe = mpsc::UnboundedSender<Message>;
static PIPE: Mutex<Option<Pipe>> = Mutex::const_new(None);
static NEXT: AtomicU64 = AtomicU64::new(1);

struct Pending(Option<(u64, Pipe)>);
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some((id, pipe)) = self.0.take() {
            let _ = pipe.send(Message::Cancel(id));
        }
    }
}

async fn connect() -> Result<Pipe> {
    let mut current = PIPE.lock().await;
    if let Some(pipe) = current.as_ref().filter(|p| !p.is_closed()) {
        return Ok(pipe.clone());
    }
    let mut cmd = Command::new(crate::python());
    cmd.args(["-B", "-u", "-m", "home_mcp_gateway.native_worker"])
        .current_dir(crate::root())
        .env_clear()
        .envs(crate::environment())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let child = cmd.spawn()?;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(serve(child, rx));
    *current = Some(tx.clone());
    Ok(tx)
}

async fn serve(mut child: Child, mut requests: mpsc::UnboundedReceiver<Message>) {
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return;
    };
    let mut lines = BufReader::new(stdout).lines();
    // 大きな画像応答中にも別要求を送信できるよう、両パイプを独立に排出する。
    let (send, mut output) = mpsc::unbounded_channel::<Vec<u8>>();
    let mut writer = tokio::spawn(async move {
        while let Some(frame) = output.recv().await {
            if stdin.write_all(&frame).await.is_err() {
                break;
            }
        }
    });
    let mut active: HashMap<u64, Reply> = HashMap::new();
    let mut stopped = None;
    loop {
        tokio::select! {
            _=&mut writer=>break,
            line=lines.next_line()=>{
                let Ok(Some(line))=line else{break};
                let Ok(response)=serde_json::from_str::<Value>(&line) else{break};
                let Some(id)=response["id"].as_u64() else{break};
                if let Some(reply)=active.remove(&id){let _=reply.send(response);}
            }
            request=requests.recv()=>{
                let bytes=match request{
                    Some(Message::Call(id,bytes,reply))=>{
                        if reply.is_closed(){continue}
                        active.insert(id,reply);
                        bytes
                    },
                    Some(Message::Cancel(id))=>{
                        if active.remove(&id).is_none(){continue}
                        format!("{{\"id\":{id},\"cancel\":true}}\n").into_bytes()
                    },
                    Some(Message::Stop(ack))=>{stopped=Some(ack);break}
                    None=>break
                };
                if send.send(bytes).is_err(){break}
            }
        }
    }
    requests.close();
    drop(active);
    drop(send);
    writer.abort();
    if tokio::time::timeout(Duration::from_secs(4), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
    if let Some(ack) = stopped {
        let _ = ack.send(());
    }
}

pub async fn call(name: &str, args: &Value) -> Result<Value> {
    static LIMIT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(64);
    let _slot = LIMIT.acquire().await?;
    let pipe = connect().await?;
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut bytes =
        serde_json::to_vec(&json!({"id":id,"name":name,"args":args,"changes":crate::changes()}))?;
    bytes.push(b'\n');
    let (tx, rx) = oneshot::channel();
    pipe.send(Message::Call(id, bytes, tx))
        .ok()
        .context("worker_unavailable")?;
    let mut pending = Pending(Some((id, pipe)));
    let response = rx.await.context("worker_disconnected")?;
    pending.0 = None;
    Ok(response)
}

pub async fn shutdown() {
    if let Some(pipe) = PIPE.lock().await.take() {
        let (tx, rx) = oneshot::channel();
        if pipe.send(Message::Stop(tx)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(5), rx).await;
        }
    }
}
