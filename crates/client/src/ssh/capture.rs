use super::{SshProcess, SshTransport, transfer};
use crate::{ClientError, Result, connection::SshEndpoint};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

pub(crate) struct ScriptOutput {
    pub(crate) status: i32,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

impl SshTransport {
    /// A machine-readable operation after SSH authentication. Capturing both
    /// streams keeps remote diagnostics out of the CLI's active progress line.
    pub(crate) async fn capture_script(
        &self,
        endpoint: &SshEndpoint,
        script: &str,
    ) -> Result<ScriptOutput> {
        let child = self.execute(endpoint, "sh -s").await?;
        tokio::time::timeout(
            Duration::from_secs(30),
            exchange(child, script.as_bytes(), |_| {}),
        )
        .await
        .map_err(|_| ClientError::Timeout)?
    }
}

pub(super) async fn exchange(
    mut process: SshProcess,
    source: impl AsyncRead + Unpin,
    progress: impl Fn(u64),
) -> Result<ScriptOutput> {
    let mut stdin = process.stdin.take().ok_or(ClientError::RemoteResponse)?;
    let stdout = process.stdout.take().ok_or(ClientError::RemoteResponse)?;
    let stderr = process.stderr.take().ok_or(ClientError::RemoteResponse)?;
    // Unix child stdin delivers EOF when the writer is dropped.
    let send = async move {
        transfer::copy_with_progress(source, &mut stdin, progress).await?;
        stdin.shutdown().await?;
        Result::Ok(())
    };
    let ((), stdout, stderr) = tokio::try_join!(send, bounded(stdout), bounded(stderr))?;
    Ok(ScriptOutput {
        status: process.wait().await?,
        stdout,
        stderr,
    })
}

async fn bounded(reader: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(1024 * 1024 + 1).read_to_end(&mut bytes).await?;
    if bytes.len() > 1024 * 1024 {
        return Err(std::io::Error::other("remote diagnostic exceeds limit").into());
    }
    Ok(bytes)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[tokio::test]
    async fn commands_that_read_to_eof_can_exit() -> Result<()> {
        let cases = [
            (
                &["-s"][..],
                &b"printf 'host probe\\n'\n"[..],
                &b"host probe\n"[..],
            ),
            (
                &["-c", "/bin/cat"][..],
                &b"upload data"[..],
                &b"upload data"[..],
            ),
        ];
        for (args, input, expected) in cases {
            let child = tokio::process::Command::new("/bin/sh")
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                exchange(SshProcess::from_child(child)?, input, |_| {}),
            )
            .await
            .map_err(|_| ClientError::Timeout)??;
            assert_eq!(result.status, 0);
            assert_eq!(result.stdout, expected);
        }
        Ok(())
    }
}
