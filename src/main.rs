use chrono::{DateTime, Local};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::*,
    tool, tool_handler, tool_router,
    transport::stdio,
    ErrorData as McpError, ServerHandler, ServiceExt,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::info;

const MAX_HISTORY_SIZE: usize = 50;
const MAX_FILE_SIZE: u64 = 10 * 1024 * 1024; // 10 MB
const MAX_OUTPUT_SIZE: usize = 10 * 1024 * 1024; // 10 MB
const DANGEROUS_COMMANDS: &[&str] = &["rm -rf /", "rm -rf /*", "mkfs", ":(){:|:&};:"];

// ============================================================================
// Request/Response Types
// ============================================================================

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecuteCommandRequest {
    /// The command to execute
    pub command: String,
    /// Timeout in seconds (default: 300)
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// Working directory for the command. Relative paths are resolved against
    /// the server's current directory. Defaults to the server's current directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

fn default_timeout() -> u64 {
    300
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetCommandHistoryRequest {
    /// Number of history entries to retrieve (default: 10, max: 50)
    #[serde(default = "default_history_count")]
    pub count: usize,
}

fn default_history_count() -> usize {
    10
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChangeDirectoryRequest {
    /// The path to change to
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDirectoryRequest {
    /// The path to list (defaults to current directory)
    pub path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileRequest {
    /// Path to the file to read
    pub path: String,
    /// Starting row (0-based, optional)
    pub start_row: Option<usize>,
    /// Ending row (0-based, inclusive, optional)
    pub end_row: Option<usize>,
    /// Parse content as JSON and pretty-print
    #[serde(default)]
    pub as_json: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileRequest {
    /// Path to the file to write
    pub path: String,
    /// Content to write
    pub content: String,
    /// Write mode: "overwrite" or "append" (default: "overwrite")
    #[serde(default = "default_write_mode")]
    pub mode: String,
}

fn default_write_mode() -> String {
    "overwrite".to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InsertFileContentRequest {
    /// Path to the file
    pub path: String,
    /// Content to insert
    pub content: String,
    /// Single row number to insert at (0-based)
    pub row: Option<usize>,
    /// Multiple row numbers to insert at (0-based)
    pub rows: Option<Vec<usize>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteFileContentRequest {
    /// Path to the file
    pub path: String,
    /// Single row number to delete (0-based)
    pub row: Option<usize>,
    /// Multiple row numbers to delete (0-based)
    pub rows: Option<Vec<usize>>,
    /// Substring to delete within the specified rows
    pub substring: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateFileContentRequest {
    /// Path to the file
    pub path: String,
    /// New content to replace with
    pub content: String,
    /// Single row number to update (0-based)
    pub row: Option<usize>,
    /// Multiple row numbers to update (0-based)
    pub rows: Option<Vec<usize>>,
    /// Substring to replace within the specified rows
    pub substring: Option<String>,
}

// ============================================================================
// Command History Entry
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct CommandHistoryEntry {
    pub timestamp: DateTime<Local>,
    pub command: String,
    pub success: bool,
    pub return_code: Option<i32>,
    pub duration_ms: u128,
}

// ============================================================================
// RustTerm MCP Server
// ============================================================================

#[derive(Clone)]
pub struct RustTermServer {
    current_dir: Arc<Mutex<PathBuf>>,
    command_history: Arc<Mutex<VecDeque<CommandHistoryEntry>>>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl RustTermServer {
    pub fn new() -> Self {
        let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        Self {
            current_dir: Arc::new(Mutex::new(current_dir)),
            command_history: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_HISTORY_SIZE))),
            tool_router: Self::tool_router(),
        }
    }

    /// Check if a command is potentially dangerous
    fn is_dangerous_command(command: &str) -> bool {
        let normalized = command.to_lowercase();
        DANGEROUS_COMMANDS.iter().any(|&dangerous| normalized.contains(dangerous))
    }

    /// Add an entry to command history
    async fn add_to_history(&self, entry: CommandHistoryEntry) {
        let mut history = self.command_history.lock().await;
        if history.len() >= MAX_HISTORY_SIZE {
            history.pop_front();
        }
        history.push_back(entry);
    }

    /// Read a pipe to its end, keeping at most MAX_OUTPUT_SIZE bytes in
    /// `buf` and returning how many bytes beyond that were discarded. The
    /// pipe is drained either way, so a child that keeps writing never
    /// blocks on a full pipe.
    async fn read_bounded(
        mut pipe: impl tokio::io::AsyncRead + Unpin,
        buf: &mut Vec<u8>,
    ) -> std::io::Result<u64> {
        let mut chunk = vec![0u8; 64 * 1024];
        let mut discarded: u64 = 0;
        loop {
            let n = pipe.read(&mut chunk).await?;
            if n == 0 {
                return Ok(discarded);
            }
            let keep = (MAX_OUTPUT_SIZE - buf.len()).min(n);
            buf.extend_from_slice(&chunk[..keep]);
            discarded += (n - keep) as u64;
        }
    }

    /// Render one stream's part of the result text: the kept text, or
    /// `(empty)` when the stream produced nothing, with a last-line note
    /// when bytes past MAX_OUTPUT_SIZE were discarded.
    fn stream_section(text: &str, dropped: u64, stream: &str) -> String {
        if text.is_empty() {
            return "(empty)".to_string();
        }
        if dropped > 0 {
            return format!(
                "{}\n[truncated: {} more bytes of {} were discarded \
                 (limit 10 MB per stream)]",
                text, dropped, stream
            );
        }
        text.to_string()
    }

    // ========================================================================
    // Command Execution Tools
    // ========================================================================

    #[tool(description = "Execute a terminal command with optional timeout and working directory. Returns stdout, stderr, return code, and execution duration.")]
    async fn execute_command(
        &self,
        Parameters(req): Parameters<ExecuteCommandRequest>,
    ) -> Result<CallToolResult, McpError> {
        // Security check
        if Self::is_dangerous_command(&req.command) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "Error: This command has been blocked for safety reasons.",
            )]));
        }

        let start = Instant::now();
        let server_dir = self.current_dir.lock().await.clone();

        // The optional cwd applies to this call only and never changes the
        // server's current directory. It is resolved and validated exactly
        // like change_directory does, and a rejected path fails the call
        // before anything is spawned.
        let current_dir = match req.cwd.as_deref() {
            Some(cwd) => {
                let path = PathBuf::from(cwd);
                let absolute_path = if path.is_absolute() {
                    path
                } else {
                    server_dir.join(&path)
                };
                match absolute_path.canonicalize() {
                    Ok(canonical_path) if canonical_path.is_dir() => canonical_path,
                    Ok(_) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(
                            format!("Error: '{}' is not a directory", cwd),
                        )]));
                    }
                    Err(e) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(
                            format!("Error: Cannot access '{}': {}", cwd, e),
                        )]));
                    }
                }
            }
            None => server_dir,
        };

        // Console tools write their output in the OEM code page (cp866 on
        // a Russian system), which the UTF-8 decoding below would turn
        // into U+FFFD. cmd converts its own output with the code page it
        // started with, so the console has to be switched before the
        // command's own cmd starts, and that cannot be done by wrapping
        // the command in an outer cmd that runs `chcp` first: cmd pairs
        // the quotes of the whole line, so the wrapper's opening quote
        // would pair with the first quote inside the command and every
        // operator the command had quoted would become unquoted. The code
        // page belongs to the console the server shares with every child
        // it starts and carries over from one child to the next, so a
        // separate short-lived `chcp` process reaches the command's cmd
        // without touching the command line. Its result is ignored: on
        // failure the output is simply not UTF-8, as before.
        #[cfg(target_os = "windows")]
        {
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                Command::new("cmd")
                    .arg("/C")
                    .raw_arg("chcp 65001 >nul")
                    .stdin(std::process::Stdio::null())
                    .output(),
            )
            .await;
        }

        // On Windows the command must reach cmd verbatim. Passing it as an
        // ordinary argument makes Rust quote it CRT-style, rewriting every
        // embedded `"` as `\"`, which cmd does not treat as an escape. The
        // quotes are instead added here and the command is appended with
        // `raw_arg` (no quoting or escaping), and `/S` makes cmd strip
        // exactly that outer quote pair, so the command runs as if typed
        // in a cmd window.
        #[cfg(target_os = "windows")]
        let mut command = {
            let mut command = Command::new("cmd");
            command.arg("/S").arg("/C");
            command.raw_arg(format!("\"{}\"", req.command));
            command
        };

        #[cfg(not(target_os = "windows"))]
        let mut command = {
            let mut command = Command::new("/bin/bash");
            command.arg("-c").arg(&req.command);
            // Run the command in its own process group so that on a timeout
            // the whole tree can be taken down with a single kill to the
            // group.
            command.process_group(0);
            command
        };

        // The child is parked in this slot so that it survives the timeout:
        // dropping it when the deadline fires would kill only the direct
        // child, while the tree kill below needs the direct child alive to
        // reach the processes it started.
        let mut child_slot: Option<tokio::process::Child> = None;
        let mut child_pid: Option<u32> = None;
        // Bytes each stream wrote past MAX_OUTPUT_SIZE, for the truncation
        // note in the result text.
        let mut stdout_truncated: u64 = 0;
        let mut stderr_truncated: u64 = 0;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(req.timeout),
            async {
                let mut child = command
                    .current_dir(&current_dir)
                    // The server's own stdin is the JSON-RPC transport. A child that
                    // inherits it and reads stdin swallows every request sent after
                    // it, silencing the server until the child exits.
                    .stdin(std::process::Stdio::null())
                    // Both pipes are captured so the output can be collected
                    // manually below.
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    // Safety net for every drop path other than the timeout
                    // handler below.
                    .kill_on_drop(true)
                    .spawn()?;

                child_pid = child.id();

                let stdout_pipe = child.stdout.take().expect("stdout was piped");
                let stderr_pipe = child.stderr.take().expect("stderr was piped");
                child_slot.replace(child);

                let mut stdout = Vec::new();
                let mut stderr = Vec::new();

                // Read both pipes to end before waiting for the exit status,
                // exactly as Command::output() does; the two reads run
                // concurrently so a full pipe cannot deadlock the child. Each
                // stream keeps at most MAX_OUTPUT_SIZE bytes; whatever it
                // writes beyond that is counted and dropped.
                let (stdout_res, stderr_res) = tokio::join!(
                    Self::read_bounded(stdout_pipe, &mut stdout),
                    Self::read_bounded(stderr_pipe, &mut stderr),
                );
                stdout_truncated = stdout_res?;
                stderr_truncated = stderr_res?;

                let status = child_slot
                    .as_mut()
                    .expect("child parked above")
                    .wait()
                    .await?;

                Ok::<std::process::Output, std::io::Error>(std::process::Output {
                    status,
                    stdout,
                    stderr,
                })
            },
        )
        .await;

        let duration = start.elapsed();
        let duration_ms = duration.as_millis();

        match result {
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let return_code = output.status.code();
                let success = output.status.success();

                // Add to history
                self.add_to_history(CommandHistoryEntry {
                    timestamp: Local::now(),
                    command: req.command.clone(),
                    success,
                    return_code,
                    duration_ms,
                })
                .await;

                let response = format!(
                    "Command: {}\n\
                     Status: {}\n\
                     Return Code: {}\n\
                     Duration: {:.2}s\n\n\
                     --- STDOUT ---\n{}\n\
                     --- STDERR ---\n{}",
                    req.command,
                    if success { "Success" } else { "Failed" },
                    return_code.map_or("N/A".to_string(), |c| c.to_string()),
                    duration.as_secs_f64(),
                    Self::stream_section(&stdout, stdout_truncated, "stdout"),
                    Self::stream_section(&stderr, stderr_truncated, "stderr"),
                );

                // The process ran and exited, so the tool call itself
                // succeeded however it exited: a non-zero exit code is
                // often the answer rather than a failure, and it stays
                // visible in the text above ("Status: Failed",
                // "Return Code: N").
                Ok(CallToolResult::success(vec![ContentBlock::text(response)]))
            }
            Ok(Err(e)) => {
                self.add_to_history(CommandHistoryEntry {
                    timestamp: Local::now(),
                    command: req.command.clone(),
                    success: false,
                    return_code: None,
                    duration_ms,
                })
                .await;

                Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Failed to execute command: {}",
                    e
                ))]))
            }
            Err(_) => {
                // The direct child is still alive in the slot, so the tree it
                // spawned is still intact. Terminate the whole tree first,
                // then reap the direct child; both may already be gone, so
                // every error along the way is ignored.
                #[cfg(target_os = "windows")]
                if let Some(pid) = child_pid {
                    // /T walks the tree rooted at the direct child.
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(10),
                        Command::new("taskkill")
                            .args(["/F", "/T", "/PID"])
                            .arg(pid.to_string())
                            .stdin(std::process::Stdio::null())
                            .output(),
                    )
                    .await;
                }

                #[cfg(not(target_os = "windows"))]
                if let Some(pid) = child_pid {
                    // The command runs in its own process group, so killing
                    // the group takes down the whole tree at once.
                    let _ = Command::new("kill")
                        .arg("-9")
                        .arg("--")
                        .arg(format!("-{}", pid))
                        .stdin(std::process::Stdio::null())
                        .output()
                        .await;
                }

                if let Some(child) = child_slot.as_mut() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }

                self.add_to_history(CommandHistoryEntry {
                    timestamp: Local::now(),
                    command: req.command.clone(),
                    success: false,
                    return_code: None,
                    duration_ms,
                })
                .await;

                Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Command timed out after {} seconds",
                    req.timeout
                ))]))
            }
        }
    }

    #[tool(description = "Get recent command execution history with timestamps, commands, and success status.")]
    async fn get_command_history(
        &self,
        Parameters(req): Parameters<GetCommandHistoryRequest>,
    ) -> Result<CallToolResult, McpError> {
        let count = req.count.min(MAX_HISTORY_SIZE);
        let history = self.command_history.lock().await;

        if history.is_empty() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "No command history available.",
            )]));
        }

        let entries: Vec<_> = history.iter().rev().take(count).collect();
        let mut output = String::from("Command History:\n");
        output.push_str(&"=".repeat(60));
        output.push('\n');

        for (i, entry) in entries.iter().enumerate() {
            output.push_str(&format!(
                "{}. [{}] {}\n   Status: {} | Return Code: {} | Duration: {}ms\n\n",
                i + 1,
                entry.timestamp.format("%Y-%m-%d %H:%M:%S"),
                entry.command,
                if entry.success { "Success" } else { "Failed" },
                entry.return_code.map_or("N/A".to_string(), |c| c.to_string()),
                entry.duration_ms,
            ));
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    // ========================================================================
    // Directory Navigation Tools
    // ========================================================================

    #[tool(description = "Get the current working directory.")]
    async fn get_current_directory(&self) -> Result<CallToolResult, McpError> {
        let current_dir = self.current_dir.lock().await;
        Ok(CallToolResult::success(vec![ContentBlock::text(
            current_dir.display().to_string(),
        )]))
    }

    #[tool(description = "Change the current working directory.")]
    async fn change_directory(
        &self,
        Parameters(req): Parameters<ChangeDirectoryRequest>,
    ) -> Result<CallToolResult, McpError> {
        let path = PathBuf::from(&req.path);

        // Resolve relative paths
        let absolute_path = if path.is_absolute() {
            path
        } else {
            let current = self.current_dir.lock().await;
            current.join(&path)
        };

        // Canonicalize to resolve .. and symlinks
        match absolute_path.canonicalize() {
            Ok(canonical_path) => {
                if canonical_path.is_dir() {
                    let mut current_dir = self.current_dir.lock().await;
                    *current_dir = canonical_path.clone();
                    Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "Changed directory to: {}",
                        canonical_path.display()
                    ))]))
                } else {
                    Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "Error: '{}' is not a directory",
                        req.path
                    ))]))
                }
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error: Cannot access '{}': {}",
                req.path, e
            ))])),
        }
    }

    #[tool(description = "List files and directories in the specified path (or current directory if not specified).")]
    async fn list_directory(
        &self,
        Parameters(req): Parameters<ListDirectoryRequest>,
    ) -> Result<CallToolResult, McpError> {
        let target_path = match &req.path {
            Some(p) => PathBuf::from(p),
            None => self.current_dir.lock().await.clone(),
        };

        // Resolve relative paths
        let absolute_path = if target_path.is_absolute() {
            target_path
        } else {
            let current = self.current_dir.lock().await;
            current.join(&target_path)
        };

        match std::fs::read_dir(&absolute_path) {
            Ok(entries) => {
                let mut dirs: Vec<String> = Vec::new();
                let mut files: Vec<String> = Vec::new();

                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if entry.path().is_dir() {
                        dirs.push(name);
                    } else {
                        files.push(name);
                    }
                }

                dirs.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
                files.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));

                let mut output = format!("Contents of {}:\n\n", absolute_path.display());

                if !dirs.is_empty() {
                    output.push_str("Directories:\n");
                    for dir in &dirs {
                        output.push_str(&format!("  [dir] {}/\n", dir));
                    }
                    output.push('\n');
                }

                if !files.is_empty() {
                    output.push_str("Files:\n");
                    for file in &files {
                        output.push_str(&format!("  [file] {}\n", file));
                    }
                }

                if dirs.is_empty() && files.is_empty() {
                    output.push_str("(empty directory)");
                }

                Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error listing directory '{}': {}",
                absolute_path.display(),
                e
            ))])),
        }
    }

    // ========================================================================
    // File Operation Tools
    // ========================================================================

    #[tool(description = "Read the contents of a file. Optionally specify start_row and end_row for partial reading, or as_json to parse and pretty-print JSON.")]
    async fn read_file(
        &self,
        Parameters(req): Parameters<ReadFileRequest>,
    ) -> Result<CallToolResult, McpError> {
        let path = self.resolve_path(&req.path).await;

        // Check if file exists
        if !path.exists() {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error: File '{}' not found",
                req.path
            ))]));
        }

        // Check if it's a file
        if !path.is_file() {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error: '{}' is not a file",
                req.path
            ))]));
        }

        // Check file size
        match std::fs::metadata(&path) {
            Ok(metadata) => {
                if metadata.len() > MAX_FILE_SIZE {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "Error: File size ({} bytes) exceeds maximum allowed size ({} bytes)",
                        metadata.len(),
                        MAX_FILE_SIZE
                    ))]));
                }
            }
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Error reading file metadata: {}",
                    e
                ))]));
            }
        }

        // Read file content
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                let lines: Vec<&str> = content.lines().collect();

                // Apply row selection if specified
                let selected_content = match (req.start_row, req.end_row) {
                    (Some(start), Some(end)) => {
                        let start = start.min(lines.len());
                        let end = (end + 1).min(lines.len());
                        lines[start..end].join("\n")
                    }
                    (Some(start), None) => {
                        let start = start.min(lines.len());
                        lines[start..].join("\n")
                    }
                    (None, Some(end)) => {
                        let end = (end + 1).min(lines.len());
                        lines[..end].join("\n")
                    }
                    (None, None) => content.clone(),
                };

                // Parse as JSON if requested
                let final_content = if req.as_json {
                    match serde_json::from_str::<serde_json::Value>(&selected_content) {
                        Ok(json) => serde_json::to_string_pretty(&json).unwrap_or(selected_content),
                        Err(e) => {
                            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                                "Error parsing JSON: {}",
                                e
                            ))]));
                        }
                    }
                } else {
                    selected_content
                };

                Ok(CallToolResult::success(vec![ContentBlock::text(final_content)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error reading file: {}",
                e
            ))])),
        }
    }

    #[tool(description = "Write content to a file. Use mode 'overwrite' to replace or 'append' to add to existing content.")]
    async fn write_file(
        &self,
        Parameters(req): Parameters<WriteFileRequest>,
    ) -> Result<CallToolResult, McpError> {
        let path = self.resolve_path(&req.path).await;

        // Create parent directories if they don't exist
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "Error creating directory '{}': {}",
                        parent.display(),
                        e
                    ))]));
                }
            }
        }

        // Normalize newlines
        let content = req.content.replace("\r\n", "\n");

        let result = match req.mode.as_str() {
            "append" => {
                use std::fs::OpenOptions;
                use std::io::Write;

                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .and_then(|mut file| file.write_all(content.as_bytes()))
            }
            _ => std::fs::write(&path, &content),
        };

        match result {
            Ok(()) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Successfully wrote {} bytes to '{}'",
                content.len(),
                path.display()
            ))])),
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error writing file: {}",
                e
            ))])),
        }
    }

    #[tool(description = "Insert content at specific row(s) in a file. Specify either 'row' for a single row or 'rows' for multiple rows.")]
    async fn insert_file_content(
        &self,
        Parameters(req): Parameters<InsertFileContentRequest>,
    ) -> Result<CallToolResult, McpError> {
        let path = self.resolve_path(&req.path).await;

        // Determine target rows
        let target_rows: Vec<usize> = match (req.row, req.rows) {
            (Some(row), _) => vec![row],
            (_, Some(rows)) => rows,
            (None, None) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "Error: Must specify either 'row' or 'rows' parameter",
                )]));
            }
        };

        // Read existing content or create empty
        let mut lines: Vec<String> = if path.exists() {
            std::fs::read_to_string(&path)
                .map_err(|e| format!("Error reading file: {}", e))
                .map(|content| content.lines().map(String::from).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        // Insert content at specified rows (process in reverse to maintain indices)
        let mut sorted_rows = target_rows.clone();
        sorted_rows.sort_by(|a, b| b.cmp(a));

        for row in &sorted_rows {
            let insert_index = (*row).min(lines.len());
            lines.insert(insert_index, req.content.clone());
        }

        // Write back
        if let Err(e) = std::fs::write(&path, lines.join("\n")) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error writing file: {}",
                e
            ))]));
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Successfully inserted content at row(s): {:?}",
            target_rows
        ))]))
    }

    #[tool(description = "Delete content from specific row(s) in a file. Optionally specify 'substring' to delete only that substring within the rows.")]
    async fn delete_file_content(
        &self,
        Parameters(req): Parameters<DeleteFileContentRequest>,
    ) -> Result<CallToolResult, McpError> {
        let path = self.resolve_path(&req.path).await;

        if !path.exists() {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error: File '{}' not found",
                req.path
            ))]));
        }

        // Determine target rows
        let target_rows: Vec<usize> = match (req.row, req.rows) {
            (Some(row), _) => vec![row],
            (_, Some(rows)) => rows,
            (None, None) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "Error: Must specify either 'row' or 'rows' parameter",
                )]));
            }
        };

        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Error reading file: {}",
                    e
                ))]));
            }
        };

        let mut lines: Vec<String> = content.lines().map(String::from).collect();

        match &req.substring {
            Some(substring) => {
                // Delete substring within specified rows
                for &row in &target_rows {
                    if row < lines.len() {
                        lines[row] = lines[row].replace(substring, "");
                    }
                }
            }
            None => {
                // Delete entire rows (process in reverse to maintain indices)
                let mut sorted_rows = target_rows.clone();
                sorted_rows.sort_by(|a, b| b.cmp(a));
                for row in sorted_rows {
                    if row < lines.len() {
                        lines.remove(row);
                    }
                }
            }
        }

        if let Err(e) = std::fs::write(&path, lines.join("\n")) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error writing file: {}",
                e
            ))]));
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Successfully deleted content at row(s): {:?}",
            target_rows
        ))]))
    }

    #[tool(description = "Update content at specific row(s) in a file. Optionally specify 'substring' to replace only that substring within the rows.")]
    async fn update_file_content(
        &self,
        Parameters(req): Parameters<UpdateFileContentRequest>,
    ) -> Result<CallToolResult, McpError> {
        let path = self.resolve_path(&req.path).await;

        if !path.exists() {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error: File '{}' not found",
                req.path
            ))]));
        }

        // Determine target rows
        let target_rows: Vec<usize> = match (req.row, req.rows) {
            (Some(row), _) => vec![row],
            (_, Some(rows)) => rows,
            (None, None) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    "Error: Must specify either 'row' or 'rows' parameter",
                )]));
            }
        };

        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Error reading file: {}",
                    e
                ))]));
            }
        };

        let mut lines: Vec<String> = content.lines().map(String::from).collect();

        match &req.substring {
            Some(substring) => {
                // Replace substring within specified rows
                for &row in &target_rows {
                    if row < lines.len() {
                        lines[row] = lines[row].replace(substring, &req.content);
                    }
                }
            }
            None => {
                // Replace entire rows
                for &row in &target_rows {
                    if row < lines.len() {
                        lines[row] = req.content.clone();
                    }
                }
            }
        }

        if let Err(e) = std::fs::write(&path, lines.join("\n")) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Error writing file: {}",
                e
            ))]));
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "Successfully updated content at row(s): {:?}",
            target_rows
        ))]))
    }

    // ========================================================================
    // Helper Methods
    // ========================================================================

    async fn resolve_path(&self, path: &str) -> PathBuf {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            let current = self.current_dir.lock().await;
            current.join(path)
        }
    }
}

// ============================================================================
// Server Handler Implementation
// ============================================================================

#[tool_handler(router = self.tool_router)]
impl ServerHandler for RustTermServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST)
            .with_instructions(
                "RustTerm MCP Server - Execute terminal commands and manage files. \
                 Available tools: execute_command, get_command_history, get_current_directory, \
                 change_directory, list_directory, read_file, write_file, insert_file_content, \
                 delete_file_content, update_file_content.",
            )
    }
}

// ============================================================================
// Main Entry Point
// ============================================================================

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize tracing
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("rustterm_mcp=info".parse()?),
        )
        .with_writer(std::io::stderr)
        .init();

    info!("Starting RustTerm MCP Server v{}", env!("CARGO_PKG_VERSION"));

    // Create and run the server with stdio transport
    let service = RustTermServer::new()
        .serve(stdio())
        .await
        .inspect_err(|e| {
            eprintln!("Error starting server: {}", e);
        })?;

    service.waiting().await?;

    Ok(())
}
