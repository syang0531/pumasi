//! Talking to a running VMM (1.24): QEMU's monitor (QMP), Firecracker's
//! API and the vz helper's balloon file. Warm guests use it to give their
//! idle memory back through a balloon device, and snapshots to save a
//! booted guest and restore it.
//!
//! The sockets live under a short directory in the system's temporary
//! directory, since a Unix socket's path may not be longer than about 100
//! bytes and the VM directories often are.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::vmm::Backend;

/// How long a VMM has to open its control socket after it starts.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one command may take (saving a large guest's memory takes
/// longest).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// A short, unique path for a control socket of the VM in `dir`.
pub fn sock_path(dir: &Path, name: &str) -> PathBuf {
    let base = std::env::temp_dir().join("pumasi-vm");
    let _ = std::fs::create_dir_all(&base);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700));
    }
    let id = blake3::hash(format!("{}\0{name}", dir.display()).as_bytes()).to_hex();
    base.join(format!("{}.sock", &id[..20]))
}

/// Removes a control socket when the VM is gone.
#[derive(Debug)]
pub struct SockFile(pub PathBuf);

impl Drop for SockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// How the agent reaches one running VMM.
#[derive(Debug, Clone)]
pub enum VmCtl {
    /// QEMU's QMP socket.
    Qmp(PathBuf),
    /// Firecracker's API socket.
    Firecracker(PathBuf),
    /// The file the vz helper reads its balloon target from.
    Vz(PathBuf),
}

impl VmCtl {
    /// The control channel of a VM started by `backend` in `dir` with a
    /// control socket at `sock`.
    pub fn new(backend: Backend, dir: &Path, sock: PathBuf) -> Self {
        match backend {
            Backend::Qemu => VmCtl::Qmp(sock),
            Backend::Firecracker => VmCtl::Firecracker(sock),
            Backend::Vz => VmCtl::Vz(dir.join(super::vz::BALLOON_FILE)),
        }
    }

    /// Asks the guest to leave itself `target_mib` of its `mem_mib`: the
    /// balloon takes the rest back to the host. `target_mib == mem_mib`
    /// gives it all back to the guest.
    pub async fn set_guest_memory(&self, target_mib: u64, mem_mib: u64) -> Result<()> {
        let target = target_mib.min(mem_mib);
        match self {
            VmCtl::Qmp(sock) => {
                qmp(sock, "balloon", json!({ "value": target << 20 })).await?;
            }
            VmCtl::Firecracker(sock) => {
                let body = json!({ "amount_mib": mem_mib - target });
                firecracker(sock, "PATCH", "/balloon", Some(&body)).await?;
            }
            VmCtl::Vz(file) => {
                let tmp = file.with_extension("tmp");
                tokio::fs::write(&tmp, format!("{target}\n")).await?;
                tokio::fs::rename(&tmp, file).await?;
            }
        }
        Ok(())
    }

    /// How much of `mem_mib` the balloon holds now, where the VMM says
    /// (`None` for vz, which does not).
    pub async fn balloon_mib(&self, mem_mib: u64) -> Result<Option<u64>> {
        match self {
            VmCtl::Qmp(sock) => {
                let r = qmp(sock, "query-balloon", json!({})).await?;
                let actual = r["actual"].as_u64().context("no balloon size")?;
                Ok(Some(mem_mib.saturating_sub(actual >> 20)))
            }
            VmCtl::Firecracker(sock) => {
                let (_, body) = firecracker(sock, "GET", "/balloon/statistics", None).await?;
                let v: Value = serde_json::from_str(&body).context("balloon statistics")?;
                Ok(Some(v["actual_mib"].as_u64().context("no balloon size")?))
            }
            VmCtl::Vz(_) => Ok(None),
        }
    }
}

/// Connects to a Unix socket a VMM is about to open.
#[cfg(unix)]
async fn connect(sock: &Path) -> Result<tokio::net::UnixStream> {
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        match tokio::net::UnixStream::connect(sock).await {
            Ok(s) => return Ok(s),
            Err(e) if tokio::time::Instant::now() >= deadline => {
                return Err(e).with_context(|| format!("connect to {}", sock.display()));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

/// Runs one QMP command and returns its `return` value.
pub async fn qmp(sock: &Path, command: &str, arguments: Value) -> Result<Value> {
    #[cfg(unix)]
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let run = async {
            let stream = connect(sock).await?;
            let (rd, mut wr) = stream.into_split();
            let mut lines = BufReader::new(rd).lines();
            // The greeting, then capabilities negotiation, then the command.
            let mut answer = async || -> Result<Value> {
                loop {
                    let line = lines
                        .next_line()
                        .await?
                        .context("QEMU closed its monitor")?;
                    let v: Value = serde_json::from_str(&line)
                        .with_context(|| format!("QMP said {line:?}"))?;
                    if v.get("event").is_some() || v.get("QMP").is_some() {
                        continue;
                    }
                    if let Some(e) = v.get("error") {
                        bail!("QEMU refused: {}", e["desc"].as_str().unwrap_or("?"));
                    }
                    return Ok(v["return"].clone());
                }
            };
            let caps = json!({ "execute": "qmp_capabilities" });
            wr.write_all(format!("{caps}\n").as_bytes()).await?;
            answer().await?;
            let cmd = if arguments.as_object().is_some_and(|o| o.is_empty()) {
                json!({ "execute": command })
            } else {
                json!({ "execute": command, "arguments": arguments })
            };
            wr.write_all(format!("{cmd}\n").as_bytes()).await?;
            answer().await
        };
        tokio::time::timeout(COMMAND_TIMEOUT, run)
            .await
            .with_context(|| format!("QMP {command} took too long"))?
            .with_context(|| format!("QMP {command}"))
    }
    #[cfg(not(unix))]
    {
        let _ = (sock, arguments);
        bail!("QMP {command}: no monitor socket on this OS")
    }
}

/// One request to Firecracker's API; returns the status and body. Errors
/// on a status of 300 or more.
pub async fn firecracker(
    sock: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<(u16, String)> {
    #[cfg(unix)]
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let run = async {
            let mut s = connect(sock).await?;
            let body = body.map(|b| b.to_string()).unwrap_or_default();
            let mut req = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\n"
            );
            if !body.is_empty() {
                req.push_str(&format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\n",
                    body.len()
                ));
            }
            req.push_str("\r\n");
            req.push_str(&body);
            s.write_all(req.as_bytes()).await?;
            // Read the head, then as much body as it announces.
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                let n = s.read(&mut chunk).await?;
                if n == 0 {
                    bail!("Firecracker closed the connection");
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = find(&buf, b"\r\n\r\n") {
                    break i + 4;
                }
                if buf.len() > 64 * 1024 {
                    bail!("an answer head over 64 KiB");
                }
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let status: u16 = head
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse().ok())
                .context("no status in Firecracker's answer")?;
            let len = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            while buf.len() < head_end + len {
                let n = s.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let end = (head_end + len).min(buf.len());
            let body = String::from_utf8_lossy(&buf[head_end..end]).into_owned();
            if status >= 300 {
                bail!("Firecracker answered {status}: {}", body.trim());
            }
            Ok((status, body))
        };
        tokio::time::timeout(COMMAND_TIMEOUT, run)
            .await
            .with_context(|| format!("{method} {path} took too long"))?
            .with_context(|| format!("{method} {path}"))
    }
    #[cfg(not(unix))]
    {
        let _ = (sock, body);
        bail!("{method} {path}: Firecracker runs only on Linux")
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn qmp_and_firecracker_talk() {
        let dir = crate::tempdir::TempDir::new("ctl").unwrap();
        // A monitor that greets, takes the capabilities and answers a
        // balloon query after an event.
        let qsock = sock_path(dir.path(), "qmp");
        let _ = std::fs::remove_file(&qsock);
        let l = tokio::net::UnixListener::bind(&qsock).unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let (rd, mut wr) = s.into_split();
                let mut lines = BufReader::new(rd).lines();
                wr.write_all(b"{\"QMP\": {\"version\": {}}}\n")
                    .await
                    .unwrap();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    let reply = match v["execute"].as_str().unwrap() {
                        "qmp_capabilities" => json!({"return": {}}),
                        "query-balloon" => {
                            wr.write_all(b"{\"event\": \"BALLOON_CHANGE\"}\n")
                                .await
                                .unwrap();
                            json!({"return": {"actual": 128u64 << 20}})
                        }
                        "balloon" => {
                            assert_eq!(v["arguments"]["value"], json!(96u64 << 20));
                            json!({"return": {}})
                        }
                        _ => json!({"error": {"class": "x", "desc": "no such command"}}),
                    };
                    wr.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                }
            }
        });
        let q = VmCtl::Qmp(qsock.clone());
        q.set_guest_memory(96, 512).await.unwrap();
        assert_eq!(q.balloon_mib(512).await.unwrap(), Some(384));
        let e = qmp(&qsock, "nope", json!({})).await.unwrap_err();
        assert!(format!("{e:#}").contains("no such command"), "{e:#}");

        // Firecracker's API: the balloon in MiB taken, and its statistics.
        let fsock = sock_path(dir.path(), "fc");
        let _ = std::fs::remove_file(&fsock);
        let l = tokio::net::UnixListener::bind(&fsock).unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let answer = if req.starts_with("PATCH /balloon ") {
                    assert!(req.ends_with("{\"amount_mib\":416}"), "{req}");
                    "HTTP/1.1 204 No Content\r\n\r\n".to_string()
                } else if req.starts_with("GET /balloon/statistics ") {
                    let b = r#"{"target_mib":416,"actual_mib":400}"#;
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{b}", b.len())
                } else {
                    let b = r#"{"fault_message":"bad"}"#;
                    format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\n\r\n{b}",
                        b.len()
                    )
                };
                s.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let f = VmCtl::Firecracker(fsock.clone());
        f.set_guest_memory(96, 512).await.unwrap();
        assert_eq!(f.balloon_mib(512).await.unwrap(), Some(400));
        let e = firecracker(&fsock, "PUT", "/x", None).await.unwrap_err();
        assert!(format!("{e:#}").contains("400"), "{e:#}");

        // vz: a file the helper reads.
        let v = VmCtl::new(Backend::Vz, dir.path(), PathBuf::new());
        v.set_guest_memory(96, 512).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(super::super::vz::BALLOON_FILE)).unwrap(),
            "96\n"
        );
        assert_eq!(v.balloon_mib(512).await.unwrap(), None);
        let _ = std::fs::remove_file(qsock);
        let _ = std::fs::remove_file(fsock);
    }
}
