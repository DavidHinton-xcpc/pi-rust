//! Stdio supervision for a separately installed local node owner.
use super::{wait_for_stdin_close, write_stdout, WorkerError};
use rpi_node_core::{MAX_READY_BYTES, PROTOCOL, VERSION};
use rpi_plugin_sdk::stdio::{InputLine, StdinLines};
use serde_json::json;
use std::{io::IsTerminal, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::watch,
    time::{sleep, timeout},
};

const EXECUTABLE_ENV: &str = "RPI_NODE_SERVICE_EXECUTABLE";
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(25);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(11);

pub(super) async fn run(stop: &mut watch::Receiver<bool>) -> Result<(), WorkerError> {
    let path = std::env::var_os(EXECUTABLE_ENV)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("--node=service requires an absolute RPI_NODE_SERVICE_EXECUTABLE path")?;
    if std::io::stdin().is_terminal() {
        return Err("--node=service requires a control pipe".into());
    }
    let handoff = tokio::select! {
        biased;
        _ = stop.changed() => return Ok(()),
        result = timeout(HANDOFF_TIMEOUT, read_handoff()) => {
            result.map_err(|_| "node service control handoff timed out")??
        }
    };
    let Some(handoff) = handoff else {
        return Ok(());
    };

    let mut command = Command::new(path);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = command
        .arg("--rpi-node-service")
        .env_remove(EXECUTABLE_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("cannot start node service executable: {error}"))?;
    let mut input = child.stdin.take().ok_or("node service stdin is missing")?;
    let mut output = BufReader::new(
        child
            .stdout
            .take()
            .ok_or("node service stdout is missing")?,
    );
    let mut output_stop = stop.clone();
    let result = tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        eof = wait_for_stdin_close() => eof,
        result = supervise(&mut child, &mut input, &mut output, handoff, &mut output_stop) => result,
    };
    drop(input);
    let shutdown = shutdown(&mut child, &mut output).await;
    result.and(shutdown)
}

async fn read_handoff() -> Result<Option<String>, WorkerError> {
    let mut input = StdinLines::default();
    loop {
        match input
            .poll_line()
            .map_err(|_| "cannot read node service control handoff")?
        {
            InputLine::Eof => return Ok(None),
            InputLine::Pending => sleep(Duration::from_millis(25)).await,
            InputLine::Line(mut line) => {
                if line.len() != 64 || !line.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err("invalid node service control handoff".into());
                }
                // StdinLines can yield a final fragment at EOF as a line.
                // Recheck the control pipe before starting a new process.
                if matches!(
                    input
                        .poll_line()
                        .map_err(|_| "cannot read node service control handoff")?,
                    InputLine::Eof
                ) {
                    return Ok(None);
                }
                line.push('\n');
                return Ok(Some(line));
            }
        }
    }
}

async fn supervise(
    child: &mut Child,
    input: &mut ChildStdin,
    output: &mut BufReader<ChildStdout>,
    handoff: String,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), WorkerError> {
    input.write_all(handoff.as_bytes()).await?;
    drop(handoff);
    let started = json!({"type":"node_service","protocol":PROTOCOL,"version":VERSION});
    write_stdout(&format!("{started}\n"), stop).await?;

    let mut line = Vec::new();
    timeout(
        READY_TIMEOUT,
        output
            .take(MAX_READY_BYTES as u64)
            .read_until(b'\n', &mut line),
    )
    .await
    .map_err(|_| "node service readiness timed out")??;
    if !line.ends_with(b"\n") {
        return Err("node service did not send a complete bounded readiness frame".into());
    }
    let ready = crate::decode_ready_line(std::str::from_utf8(&line)?)?;
    if let Some(status) = child.try_wait()? {
        return Err(format!("node service exited before forwarding readiness ({status})").into());
    }
    write_stdout(&crate::encode_ready_line(&ready)?, stop).await?;
    let status = wait_and_drain(child, output).await?;
    Err(format!("node service exited while its supervisor was active ({status})").into())
}

async fn wait_and_drain(
    child: &mut Child,
    output: &mut BufReader<ChildStdout>,
) -> io::Result<std::process::ExitStatus> {
    let mut sink = io::sink();
    tokio::select! {
        status = child.wait() => status,
        drained = io::copy(output, &mut sink) => {
            drained?;
            child.wait().await
        }
    }
}

async fn shutdown(
    child: &mut Child,
    output: &mut BufReader<ChildStdout>,
) -> Result<(), WorkerError> {
    if let Ok(status) = timeout(SHUTDOWN_TIMEOUT, wait_and_drain(child, output)).await {
        let status = status?;
        return if status.success() {
            Ok(())
        } else {
            Err(format!("node service shutdown failed ({status})").into())
        };
    }
    child.kill().await?;
    Err("node service shutdown timed out; child terminated".into())
}
