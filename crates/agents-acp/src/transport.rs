//! 逐行 NDJSON 的读写半层。
//!
//! 这里刻意不引入 `AsyncBufReadExt::lines()`：它没有单行上限，一行坏数据就能把
//! 内存打满（一个 Agent 输出 2 GB 不带换行也是可能的）。所以自己用
//! `fill_buf` / `consume` 实现，超限时**丢弃到行尾再报错** —— 和
//! `agents-protocol::FrameReader` 的策略一致：一行脏数据不能让后面所有帧错位。
//!
//! 读写都接受 `Box<dyn AsyncRead/AsyncWrite + Send + Unpin>`，这样：
//! - 生产路径塞子进程的 stdout/stdin；
//! - 测试路径塞 `tokio::io::duplex` 的一端，让 Mock Agent 跑在同一进程里，
//!   不需要额外二进制、不依赖 `CARGO_BIN_EXE_*`。

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::error::{AcpError, AcpResult};

/// 单行上限：ACP 的 `session/update` 里可能带整段 diff 或大块工具输出，
/// 1 MiB 与宿主侧 `MAX_LINE_BYTES` 对齐；再多就说明对端没做分块。
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// 半关闭时读到的「行」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameLine {
    /// 一整行（已去掉行尾 `\n` / `\r\n`）。
    Line(String),
    /// 对端关闭了写端（EOF）。
    Eof,
}

/// 逐行读取器。
pub struct LineReader {
    reader: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    limit: usize,
}

impl LineReader {
    /// 用任意异步读端构造。
    pub fn new(reader: Box<dyn AsyncRead + Send + Unpin>) -> Self {
        Self {
            reader: BufReader::new(reader),
            limit: MAX_LINE_BYTES,
        }
    }

    /// 调整单行上限（测试里用很小的值验证「超限丢到行尾」）。
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.max(16);
        self
    }

    /// 读一行。EOF 返回 [`FrameLine::Eof`]。
    pub async fn read_line(&mut self) -> AcpResult<FrameLine> {
        let mut line = Vec::new();
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                if line.is_empty() {
                    return Ok(FrameLine::Eof);
                }
                return Ok(FrameLine::Line(trim_line(&line)));
            }
            if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
                // 本段里就遇到换行：连同换行一起消费掉。
                line.extend_from_slice(&available[..position]);
                let consumed = position + 1;
                self.reader.consume(consumed);
                // 超限也要把这一行读完再报错，保证下一帧不错位。
                if line.len() > self.limit {
                    return Err(AcpError::protocol(format!(
                        "单行超过上限 {} 字节，已丢弃该行剩余内容",
                        self.limit
                    )));
                }
                return Ok(FrameLine::Line(trim_line(&line)));
            }
            // 整段都没有换行：全部吃下，继续读。
            let length = available.len();
            line.extend_from_slice(available);
            self.reader.consume(length);
            if line.len() > self.limit {
                // 已经超限，丢掉这一行的剩余部分（读到下一个换行或 EOF），再报错。
                self.discard_until_newline().await?;
                return Err(AcpError::protocol(format!(
                    "单行超过上限 {} 字节，已丢弃该行剩余内容",
                    self.limit
                )));
            }
        }
    }

    /// 超限后把当前行的剩余字节丢到行尾。
    async fn discard_until_newline(&mut self) -> AcpResult<()> {
        loop {
            let available = self.reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(());
            }
            if let Some(position) = available.iter().position(|byte| *byte == b'\n') {
                let consumed = position + 1;
                self.reader.consume(consumed);
                return Ok(());
            }
            let length = available.len();
            self.reader.consume(length);
        }
    }
}

/// 逐行写入器（一行一帧 + 立即 flush）。
pub struct LineWriter {
    writer: Box<dyn AsyncWrite + Send + Unpin>,
}

impl LineWriter {
    /// 用任意异步写端构造。
    pub fn new(writer: Box<dyn AsyncWrite + Send + Unpin>) -> Self {
        Self { writer }
    }

    /// 写一行（自动补 `\n` 并 flush）。行内出现裸换行直接拒绝。
    pub async fn write_line(&mut self, line: &str) -> AcpResult<()> {
        if line.contains('\n') || line.contains('\r') {
            return Err(AcpError::protocol("要写入的帧包含裸换行"));
        }
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;
        Ok(())
    }

    /// 关闭写端（让对端读到 EOF）。
    pub async fn close(&mut self) -> AcpResult<()> {
        self.writer.shutdown().await?;
        Ok(())
    }
}

fn trim_line(bytes: &[u8]) -> String {
    let mut end = bytes.len();
    if end > 0 && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// 一对内存双工端（`tokio::io::duplex` 的包装）。
///
/// 客户端拿一端、Mock Agent 拿另一端，双方都看不到真实进程。测试因此不需要
/// 单独的可执行文件，也不会因为 `cargo test` 的路径/权限问题变成 flaky。
pub fn memory_duplex(buffer: usize) -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
    tokio::io::duplex(buffer)
}

/// 用超时包一层读（Agent 卡死时不让调用方永远挂着）。
pub async fn read_line_with_timeout(
    reader: &mut LineReader,
    timeout: Duration,
) -> AcpResult<FrameLine> {
    match tokio::time::timeout(timeout, reader.read_line()).await {
        Ok(result) => result,
        Err(_) => Err(AcpError::Timeout {
            operation: "读取 Agent 输出",
            seconds: timeout.as_secs().max(1),
        }),
    }
}

/// 把任意读端读成字符串（`terminal/output` 之外的诊断用）。
pub async fn read_available(reader: &mut (impl AsyncRead + Unpin)) -> AcpResult<Vec<u8>> {
    let mut buffer = Vec::new();
    reader.read_to_end(&mut buffer).await?;
    Ok(buffer)
}
