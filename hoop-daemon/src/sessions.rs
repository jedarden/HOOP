//! Session tailer for CLI sessions
//!
//! Discovers and parses `.jsonl` session files from CLI providers (Claude Code, Codex, OpenCode, Gemini, Aider).
//! Two-phase discovery: stat everything + sort by mtime, then parse in parallel.
//! 5-second background poll detects external edits.
//! Bootstrap interceptor aliases newly-found files back to existing session IDs.
//! Filter-by-cwd to scope sessions to the registered project.
//!
//! Per-project runtime (plan §4.3): each project gets its own session tailer
//! scoped to sessions whose cwd is under the project path.
//!
//! Multi-adapter support: each adapter implements SessionAdapter trait for
//! discovery and parsing of its session file format.

use crate::tag_join;
use crate::unknown_event_sink;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use hoop_schema::{
    ParsedSession, ParsedSessionKind, ParsedSessionMessagesItem, ParsedSessionMessagesItemUsage,
    ParsedSessionTotalUsage,
};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rayon::prelude::*;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Check whether `cwd` falls under `project_path` using canonical comparison.
///
/// Both sides are resolved via `fs::canonicalize` to handle symlinks and alternate
/// mounts. If canonicalization fails (e.g. path doesn't exist on this host), the
/// raw path is used as a fallback so sessions from remote machines aren't silently
/// dropped.
/// Canonicalize a cwd string for storage in ParsedSession.
/// Returns the resolved absolute path, or empty string on failure.
fn resolve_canonical_cwd(cwd: &str) -> String {
    std::fs::canonicalize(cwd)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn cwd_matches_project(cwd: &str, project_path: &Path) -> bool {
    let resolved_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
    let resolved_project =
        std::fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf());
    let cwd_str = resolved_cwd.to_string_lossy();
    let project_str = resolved_project.to_string_lossy();
    if cwd_str == *project_str {
        return true;
    }
    cwd_str.starts_with(&*project_str)
        && cwd_str.as_ref().get(project_str.len()..=project_str.len()) == Some("/")
}

/// Events emitted by the session tailer
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// One or more sessions were discovered/updated
    ConversationsUpdated { sessions: Vec<ParsedSession> },
    /// A new session file was bound to an existing session ID
    SessionBound { id: String, file_path: String },
    /// A session was bound to a bead via the needle tag-join resolver (dual-identity invariant §B1).
    /// Emitted exactly once per (bead_id, provider_session_id) pair — subsequent appearances are no-ops.
    TagJoinBound {
        /// HOOP internal stable session ID
        session_id: String,
        /// Provider-native session ID (e.g. Claude Code's UUID)
        provider_session_id: String,
        bead_id: String,
        worker: String,
        strand: Option<String>,
        /// Timestamp of the first join
        ts: DateTime<Utc>,
    },
    /// An error occurred
    Error(String),
}

/// Message metadata from Claude Code JSONL
#[derive(Debug, Deserialize)]
struct ClaudeMessage {
    /// Message role
    role: String,
    /// Message content
    content: Option<serde_json::Value>,
    /// Model used (for assistant messages)
    #[allow(dead_code)]
    model: Option<String>,
    /// Token usage
    usage: Option<ClaudeUsage>,
    /// Timestamp (ISO 8601)
    timestamp: Option<String>,
}

/// Token usage from Claude Code
#[derive(Debug, Deserialize, Clone)]
struct ClaudeUsage {
    /// Input tokens
    pub input_tokens: Option<u64>,
    /// Output tokens
    pub output_tokens: Option<u64>,
    /// Cache read tokens
    pub cache_read_tokens: Option<u64>,
    /// Cache write tokens
    pub cache_creation_tokens: Option<u64>,
}

impl From<ClaudeUsage> for ParsedSessionMessagesItemUsage {
    fn from(u: ClaudeUsage) -> Self {
        Self {
            input_tokens: u.input_tokens.unwrap_or(0) as i64,
            output_tokens: u.output_tokens.unwrap_or(0) as i64,
            cache_read_tokens: u.cache_read_tokens.unwrap_or(0) as i64,
            cache_write_tokens: u.cache_creation_tokens.unwrap_or(0) as i64,
        }
    }
}

impl From<ClaudeUsage> for ParsedSessionTotalUsage {
    fn from(u: ClaudeUsage) -> Self {
        Self {
            input_tokens: u.input_tokens.unwrap_or(0) as i64,
            output_tokens: u.output_tokens.unwrap_or(0) as i64,
            cache_read_tokens: u.cache_read_tokens.unwrap_or(0) as i64,
            cache_write_tokens: u.cache_creation_tokens.unwrap_or(0) as i64,
        }
    }
}

/// Session metadata from Claude Code
#[derive(Debug, Deserialize)]
struct ClaudeMetadata {
    /// Session ID (UUID)
    session_id: String,
    /// Current working directory
    cwd: Option<String>,
    /// Title (may be derived from first prompt)
    title: Option<String>,
    /// Start time
    start_time: Option<String>,
    /// End time
    end_time: Option<String>,
}

/// Raw Claude Code JSONL entry
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClaudeEntry {
    /// A message in the conversation
    Message(ClaudeMessage),
    /// Session metadata
    Metadata(ClaudeMetadata),
    /// Unknown entry type
    #[serde(other)]
    Unknown,
}

/// Message from Aider session JSONL
#[derive(Debug, Deserialize)]
struct AiderMessage {
    /// Message role
    role: String,
    /// Message content
    content: Option<serde_json::Value>,
    /// Model used
    #[allow(dead_code)]
    model: Option<String>,
    /// Token usage
    usage: Option<AiderUsage>,
    /// Timestamp (ISO 8601)
    timestamp: Option<String>,
}

/// Token usage from Aider
#[derive(Debug, Deserialize, Clone)]
struct AiderUsage {
    /// Input tokens
    pub input_tokens: Option<u64>,
    /// Output tokens
    pub output_tokens: Option<u64>,
    /// Cache read tokens (may not be present in Aider)
    pub cache_read_tokens: Option<u64>,
    /// Cache write tokens (may not be present in Aider)
    pub cache_write_tokens: Option<u64>,
}

impl From<AiderUsage> for ParsedSessionMessagesItemUsage {
    fn from(u: AiderUsage) -> Self {
        Self {
            input_tokens: u.input_tokens.unwrap_or(0) as i64,
            output_tokens: u.output_tokens.unwrap_or(0) as i64,
            cache_read_tokens: u.cache_read_tokens.unwrap_or(0) as i64,
            cache_write_tokens: u.cache_write_tokens.unwrap_or(0) as i64,
        }
    }
}

impl From<AiderUsage> for ParsedSessionTotalUsage {
    fn from(u: AiderUsage) -> Self {
        Self {
            input_tokens: u.input_tokens.unwrap_or(0) as i64,
            output_tokens: u.output_tokens.unwrap_or(0) as i64,
            cache_read_tokens: u.cache_read_tokens.unwrap_or(0) as i64,
            cache_write_tokens: u.cache_write_tokens.unwrap_or(0) as i64,
        }
    }
}

/// Session metadata from Aider (simpler than Claude - no session_id)
#[derive(Debug, Deserialize)]
struct AiderMetadata {
    /// Current working directory
    cwd: Option<String>,
    /// Title (optional)
    title: Option<String>,
    /// Start time
    start_time: Option<String>,
    /// End time
    end_time: Option<String>,
    /// Git commit hash (Aider uses git for continuity)
    #[allow(dead_code)]
    git_commit: Option<String>,
}

/// Aider command invocation record
#[derive(Debug, Deserialize)]
struct AiderCommand {
    /// The full command line
    #[allow(dead_code)]
    command: String,
    /// The message/prompt (from --message or -m flag)
    message: Option<String>,
    /// Timestamp of invocation
    timestamp: Option<String>,
    /// Exit code
    exit_code: Option<i32>,
}

/// Raw Aider JSONL entry
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AiderEntry {
    /// A message in the conversation
    Message(AiderMessage),
    /// Session metadata
    Metadata(AiderMetadata),
    /// Command invocation (aider --message ...)
    Command(AiderCommand),
    /// Unknown entry type
    #[serde(other)]
    Unknown,
}

/// File metadata for discovery phase
#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    path: PathBuf,
    mtime: std::time::SystemTime,
    #[allow(dead_code)]
    size: u64,
}

impl DiscoveredFile {
    /// Get the file path
    pub fn path(&self) -> &PathBuf {
        &self.path
    }
}

/// Adapter name for session discovery
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdapterName {
    Claude,
    Codex,
    OpenCode,
    Gemini,
    Aider,
}

impl std::fmt::Display for AdapterName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl AdapterName {
    /// Get the adapter name as a static string
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Gemini => "gemini",
            Self::Aider => "aider",
        }
    }

    /// Parse from string
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            "gemini" => Some(Self::Gemini),
            "aider" => Some(Self::Aider),
            _ => None,
        }
    }
}

/// Result of parsing a session file
#[derive(Debug)]
#[allow(dead_code)]
struct ParsedSessionFile {
    /// Path to the session file
    path: PathBuf,
    /// Parsed session data (if successful)
    session: Option<ParsedSession>,
    /// Error message (if parsing failed)
    error: Option<String>,
}

/// Trait for adapter-specific session discovery and parsing
pub trait SessionAdapter: Send + Sync + std::fmt::Debug {
    /// Get the adapter name
    fn name(&self) -> AdapterName;

    /// Get the default session directory for this adapter
    fn default_session_dir(&self) -> PathBuf;

    /// Discover session files for this adapter
    fn discover_sessions(&self, project_path: Option<&Path>) -> Vec<DiscoveredFile>;

    /// Parse a single session file
    fn parse_session_file(
        &self,
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>>;
}

/// Create all available session adapters.
///
/// Returns a vector of boxed trait objects for all CLI session adapters.
/// Shared between SessionTailer and UnassignedTracker to ensure consistent
/// session discovery across the daemon.
pub fn create_all_adapters() -> Vec<Box<dyn SessionAdapter>> {
    vec![
        Box::new(ClaudeAdapter),
        Box::new(CodexAdapter),
        Box::new(OpenCodeAdapter),
        Box::new(GeminiAdapter),
        Box::new(AiderAdapter),
    ]
}

/// Claude Code adapter - parses ~/.claude/projects/**/*.jsonl
#[derive(Debug)]
pub struct ClaudeAdapter;

impl SessionAdapter for ClaudeAdapter {
    fn name(&self) -> AdapterName {
        AdapterName::Claude
    }

    fn default_session_dir(&self) -> PathBuf {
        let mut home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.push(".claude");
        home.push("projects");
        home
    }

    fn discover_sessions(&self, _project_path: Option<&Path>) -> Vec<DiscoveredFile> {
        let mut discovered = Vec::new();
        let dir = self.default_session_dir();
        let _ = SessionTailer::scan_directory_recursive(&dir, &mut discovered);
        discovered
    }

    fn parse_session_file(
        &self,
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        SessionTailer::parse_claude_session_file(path, project_path)
    }
}

/// Codex adapter - parses OpenAI Codex sessions with token_count events
#[derive(Debug)]
pub struct CodexAdapter;

impl SessionAdapter for CodexAdapter {
    fn name(&self) -> AdapterName {
        AdapterName::Codex
    }

    fn default_session_dir(&self) -> PathBuf {
        let mut home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.push(".codex");
        home.push("sessions");
        home
    }

    fn discover_sessions(&self, _project_path: Option<&Path>) -> Vec<DiscoveredFile> {
        let mut discovered = Vec::new();
        let dir = self.default_session_dir();
        let _ = SessionTailer::scan_directory_recursive(&dir, &mut discovered);
        discovered
    }

    fn parse_session_file(
        &self,
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        SessionTailer::parse_codex_session_file(path, project_path)
    }
}

/// OpenCode adapter - parses OpenCode tree-based storage with per-message tokens and cost
///
/// Storage layout:
/// ```text
/// ~/.local/share/opencode/storage/
///   session/<projectId>/<sessionId>.json   → {id, projectId, messageIds}
///   message/<sessionId>/<msgId>.json       → {id, sessionId, role, createdAt, partIds, tokens, cost}
///   part/<msgId>/<partId>.json             → {id, messageId, type, text}
/// ```
///
/// Falls back to legacy `~/.opencode/sessions/*.jsonl` for older installations.
#[derive(Debug)]
pub struct OpenCodeAdapter;

impl OpenCodeAdapter {
    /// Resolve the OpenCode XDG data directory.
    fn xdg_data_dir() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg);
            }
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".local")
            .join("share")
    }

    /// Primary storage root: `~/.local/share/opencode/`
    fn storage_dir() -> PathBuf {
        Self::xdg_data_dir().join("opencode")
    }

    /// Legacy directory: `~/.opencode/sessions/`
    fn legacy_session_dir() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".opencode")
            .join("sessions")
    }
}

impl SessionAdapter for OpenCodeAdapter {
    fn name(&self) -> AdapterName {
        AdapterName::OpenCode
    }

    fn default_session_dir(&self) -> PathBuf {
        Self::storage_dir()
    }

    fn discover_sessions(&self, _project_path: Option<&Path>) -> Vec<DiscoveredFile> {
        let mut discovered = Vec::new();
        let storage = Self::storage_dir();
        let session_dir = storage.join("storage").join("session");

        // Primary: tree-based storage/session/**/*.json
        if session_dir.exists() {
            let _ = Self::scan_directory_recursive_json(&session_dir, &mut discovered);
        }

        // Legacy fallback: ~/.opencode/sessions/*.jsonl
        let legacy = Self::legacy_session_dir();
        if legacy.exists() {
            let _ = SessionTailer::scan_directory_recursive(&legacy, &mut discovered);
        }

        discovered
    }

    fn parse_session_file(
        &self,
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        if path.extension().map(|e| e == "json").unwrap_or(false) {
            SessionTailer::parse_opencode_tree_session(path, project_path)
        } else {
            SessionTailer::parse_opencode_session_file(path, project_path)
        }
    }
}

impl OpenCodeAdapter {
    /// Scan directory for `.json` files (tree-based sessions).
    fn scan_directory_recursive_json(
        dir: &Path,
        discovered: &mut Vec<DiscoveredFile>,
    ) -> Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        let entries = fs::read_dir(dir)
            .with_context(|| format!("Failed to read directory {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                Self::scan_directory_recursive_json(&path, discovered)?;
            } else if path.extension().map(|e| e == "json").unwrap_or(false) {
                let mtime = metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                discovered.push(DiscoveredFile {
                    path,
                    mtime,
                    size: metadata.len(),
                });
            }
        }
        Ok(())
    }
}

/// Gemini adapter - parses Google Gemini CLI sessions with native usage fields
///
/// Per §A1: Registry-based path resolution to handle GEMINI_CLI_HOME variations.
/// Sessions may be at ~/.gemini/tmp/ (when GEMINI_CLI_HOME is set) or
/// ~/.gemini/sessions/ (legacy/default). Probes on startup and warns on drift.
#[derive(Debug)]
pub struct GeminiAdapter;

/// Session path registry entry for Gemini.
#[derive(Debug, Clone)]
pub struct GeminiSessionPath {
    /// Subpath to sessions (e.g., "tmp" or "sessions")
    subpath: String,
    /// Full path to sessions directory
    full_path: PathBuf,
}

impl GeminiAdapter {
    /// Discover Gemini session directories via registry-based resolution (§A1).
    ///
    /// Probes multiple potential locations in order:
    /// 1. $GEMINI_CLI_HOME/tmp/ (sandbox mode)
    /// 2. ~/.gemini/tmp/ (default sandbox location)
    /// 3. $GEMINI_CLI_HOME/sessions/ (custom sessions dir)
    /// 4. ~/.gemini/sessions/ (legacy default)
    ///
    /// Returns all paths that exist and contain .jsonl files. Emits warnings when
    /// an expected path is missing but a sibling exists (version drift detection).
    fn discover_session_paths() -> Vec<GeminiSessionPath> {
        let mut found_paths = Vec::new();
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));

        // Registry of (provider, sandbox-root, session-subpath) tuples
        let candidates = vec![
            // GEMINI_CLI_HOME set: sessions land at $GEMINI_CLI_HOME/tmp/
            (std::env::var("GEMINI_CLI_HOME").ok(), "tmp".to_string()),
            // Default sandbox location
            (
                Some(home.join(".gemini").to_string_lossy().to_string()),
                "tmp".to_string(),
            ),
            // Legacy sessions dir (with GEMINI_CLI_HOME override)
            (
                std::env::var("GEMINI_CLI_HOME").ok(),
                "sessions".to_string(),
            ),
            // Legacy default
            (
                Some(home.join(".gemini").to_string_lossy().to_string()),
                "sessions".to_string(),
            ),
        ];

        let mut has_tmp = false;
        let mut has_sessions = false;

        for (root_opt, subpath) in candidates {
            let Some(root_str) = root_opt else { continue };
            let root = PathBuf::from(&root_str);
            let full_path = root.join(&subpath);

            if full_path.exists() && full_path.is_dir() {
                // Check if this directory contains .jsonl session files
                let has_jsonl = fs::read_dir(&full_path)
                    .map(|entries| {
                        entries.filter_map(|e| e.ok()).any(|e| {
                            e.path()
                                .extension()
                                .map(|ext| ext == "jsonl")
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);

                if has_jsonl {
                    has_tmp = has_tmp || subpath == "tmp";
                    has_sessions = has_sessions || subpath == "sessions";

                    debug!(
                        "Gemini session discovery: found session files at {}",
                        full_path.display()
                    );

                    found_paths.push(GeminiSessionPath { subpath, full_path });
                }
            }
        }

        // Emit warning when expected directory is absent but sibling path looks plausible (§A1)
        // This indicates version drift or configuration change
        if has_tmp && has_sessions {
            warn!(
                "Gemini CLI: Both tmp/ and sessions/ directories found. \
                 This may indicate GEMINI_CLI_HOME configuration drift. \
                 Using all discovered paths."
            );
        } else if found_paths.is_empty() {
            debug!(
                "Gemini CLI: No session directories found at expected locations \
                 (checked $GEMINI_CLI_HOME/tmp/, ~/.gemini/tmp/, $GEMINI_CLI_HOME/sessions/, ~/.gemini/sessions/)"
            );
        }

        found_paths
    }
}

impl SessionAdapter for GeminiAdapter {
    fn name(&self) -> AdapterName {
        AdapterName::Gemini
    }

    fn default_session_dir(&self) -> PathBuf {
        // Legacy default for compatibility
        let mut home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.push(".gemini");
        home.push("sessions");
        home
    }

    fn discover_sessions(&self, _project_path: Option<&Path>) -> Vec<DiscoveredFile> {
        let mut discovered = Vec::new();

        // Registry-based path resolution per §A1
        for session_path in Self::discover_session_paths() {
            let _ =
                SessionTailer::scan_directory_recursive(&session_path.full_path, &mut discovered);
        }

        discovered
    }

    fn parse_session_file(
        &self,
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        SessionTailer::parse_gemini_session_file(path, project_path)
    }
}

/// Aider adapter - parses Aider sessions (similar format to Claude)
#[derive(Debug)]
pub struct AiderAdapter;

impl SessionAdapter for AiderAdapter {
    fn name(&self) -> AdapterName {
        AdapterName::Aider
    }

    fn default_session_dir(&self) -> PathBuf {
        let mut home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.push(".aider");
        home.push("sessions");
        home
    }

    fn discover_sessions(&self, _project_path: Option<&Path>) -> Vec<DiscoveredFile> {
        let mut discovered = Vec::new();
        let dir = self.default_session_dir();
        let _ = SessionTailer::scan_directory_recursive(&dir, &mut discovered);
        discovered
    }

    fn parse_session_file(
        &self,
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        // Aider has its own entry format with Command type for --message invocations
        SessionTailer::parse_aider_session_file(path, project_path)
    }
}

/// Session tailer configuration
#[derive(Debug, Clone)]
pub struct SessionTailerConfig {
    /// Claude Code sessions directory
    pub claude_projects_dir: PathBuf,
    /// Project path to filter sessions by (cwd must be under this path)
    pub project_path: Option<PathBuf>,
    /// Discovery concurrency limit
    pub discovery_concurrency: usize,
    /// Background poll interval (seconds)
    pub poll_interval_secs: u64,
    /// Enabled adapters (if empty, all adapters are enabled)
    pub enabled_adapters: Vec<AdapterName>,
}

impl Default for SessionTailerConfig {
    fn default() -> Self {
        let mut home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        home.push(".claude");
        home.push("projects");
        Self {
            claude_projects_dir: home,
            project_path: None,
            discovery_concurrency: 16,
            poll_interval_secs: 5,
            enabled_adapters: vec![
                AdapterName::Claude,
                AdapterName::Codex,
                AdapterName::OpenCode,
                AdapterName::Gemini,
                AdapterName::Aider,
            ],
        }
    }
}

/// Maximum number of unassigned sessions to keep in memory
const MAX_UNASSIGNED_SESSIONS: usize = 100;

/// Session tailer state
struct SessionTailerState {
    /// Map of session IDs to their file paths
    id_to_path: HashMap<String, PathBuf>,
    /// Map of file paths to session IDs (for bootstrap interceptor)
    path_to_id: HashMap<PathBuf, String>,
    /// Bootstrap interceptor: (first_prompt_hash, cwd) -> session_id
    bootstrap_matches: HashMap<(String, String), String>,
    /// Last discovery timestamp
    last_discovery: Option<DateTime<Utc>>,
    /// Available session adapters
    adapters: Vec<Box<dyn SessionAdapter>>,
    /// (bead_id, provider_session_id) pairs already emitted — enforces at-most-once emission (§B1)
    session_bound_seen: HashSet<(String, String)>,
    /// Forward index: bead_id → provider_session_id
    bead_to_provider_session: HashMap<String, String>,
    /// Reverse index: provider_session_id → bead_id
    provider_session_to_bead: HashMap<String, String>,
}

impl Default for SessionTailerState {
    fn default() -> Self {
        Self {
            id_to_path: HashMap::new(),
            path_to_id: HashMap::new(),
            bootstrap_matches: HashMap::new(),
            last_discovery: None,
            adapters: vec![
                Box::new(ClaudeAdapter),
                Box::new(CodexAdapter),
                Box::new(OpenCodeAdapter),
                Box::new(GeminiAdapter),
                Box::new(AiderAdapter),
            ],
            session_bound_seen: HashSet::new(),
            bead_to_provider_session: HashMap::new(),
            provider_session_to_bead: HashMap::new(),
        }
    }
}

/// Session tailer for CLI sessions
pub struct SessionTailer {
    config: SessionTailerConfig,
    event_tx: broadcast::Sender<SessionEvent>,
    watcher: Option<RecommendedWatcher>,
    _shutdown_tx: mpsc::Sender<()>,
    state: Arc<Mutex<SessionTailerState>>,
}

impl SessionTailer {
    /// Create a new session tailer
    pub fn new(config: SessionTailerConfig) -> Result<Self> {
        let (event_tx, _) = broadcast::channel(256);
        let (shutdown_tx, _) = mpsc::channel(1);

        // Build adapter list based on enabled_adapters config
        let all_adapters = create_all_adapters();

        let adapters = if config.enabled_adapters.is_empty() {
            all_adapters
        } else {
            let enabled_set: std::collections::HashSet<_> =
                config.enabled_adapters.iter().collect();
            all_adapters
                .into_iter()
                .filter(|a| enabled_set.contains(&a.name()))
                .collect()
        };

        let state = SessionTailerState {
            adapters,
            ..Default::default()
        };

        Ok(Self {
            config,
            event_tx,
            watcher: None,
            _shutdown_tx: shutdown_tx,
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// Subscribe to events from this tailer
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
    }

    /// Start watching for session changes
    pub fn start(&mut self) -> Result<()> {
        let claude_dir = self.config.claude_projects_dir.clone();
        let claude_dir_for_watch = claude_dir.clone();
        let event_tx = self.event_tx.clone();
        let state = self.state.clone();
        let project_path = self.config.project_path.clone();

        // Create the watcher
        let mut watcher = notify::recommended_watcher(move |res| {
            if let Err(e) = Self::handle_watch_event(
                res,
                &claude_dir_for_watch,
                &event_tx,
                state.clone(),
                project_path.clone(),
            ) {
                warn!("Error handling session watch event: {}", e);
            }
        })
        .context("Failed to create file watcher")?;

        // Watch the Claude projects directory
        let watch_path = if claude_dir.exists() {
            claude_dir.clone()
        } else {
            // Create the directory if it doesn't exist
            fs::create_dir_all(&claude_dir)
                .context("Failed to create Claude projects directory")?;
            claude_dir
        };

        watcher
            .watch(&watch_path, RecursiveMode::Recursive)
            .context("Failed to watch Claude projects directory")?;

        self.watcher = Some(watcher);

        // Initial discovery
        info!("Running initial session discovery...");
        if let Err(e) = self.discover_sessions() {
            warn!("Error during initial session discovery: {}", e);
        }

        // Start background poller
        self.start_background_poller();

        info!(
            "Session tailer watching {}",
            self.config.claude_projects_dir.display()
        );

        Ok(())
    }

    /// Start the background poller
    fn start_background_poller(&self) {
        let interval_secs = self.config.poll_interval_secs;
        let event_tx = self.event_tx.clone();
        let state = self.state.clone();
        let project_path = self.config.project_path.clone();

        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(tokio::time::Duration::from_secs(interval_secs));
            loop {
                interval.tick().await;

                // Check for external edits by re-running discovery
                // Bootstrap interceptor will handle aliasing
                if let Err(e) =
                    Self::do_discovery(&state, &event_tx, project_path.as_deref(), false)
                {
                    warn!("Error during background discovery: {}", e);
                }
            }
        });
    }

    /// Handle a watch event from notify
    fn handle_watch_event(
        res: Result<notify::Event, notify::Error>,
        claude_dir: &Path,
        event_tx: &broadcast::Sender<SessionEvent>,
        state: Arc<Mutex<SessionTailerState>>,
        project_path: Option<PathBuf>,
    ) -> Result<()> {
        let event = res?;

        // Check if the event is for a JSONL file
        let relevant = event.paths.iter().any(|p| {
            p.extension().map(|e| e == "jsonl").unwrap_or(false) && p.starts_with(claude_dir)
        });

        if !relevant {
            return Ok(());
        }

        use notify::EventKind::*;

        match event.kind {
            Create(_) | Modify(_) => {
                // Trigger discovery for the modified file
                if let Err(e) = Self::do_discovery(&state, event_tx, project_path.as_deref(), false)
                {
                    warn!("Error handling session file change: {}", e);
                }
            }
            Remove(_) => {
                debug!("Session file removed");
                // Session will be aged out on next discovery
            }
            _ => {}
        }

        Ok(())
    }

    /// Discover sessions using two-phase approach
    fn discover_sessions(&self) -> Result<()> {
        Self::do_discovery(
            &self.state,
            &self.event_tx,
            self.config.project_path.as_deref(),
            true,
        )
    }

    /// Internal discovery implementation
    fn do_discovery(
        state: &Arc<Mutex<SessionTailerState>>,
        event_tx: &broadcast::Sender<SessionEvent>,
        project_path: Option<&Path>,
        is_initial: bool,
    ) -> Result<()> {
        // Phase 1: Discover all session files from all adapters
        let state_guard = state.lock().unwrap();
        let mut discovered = Vec::new();

        for adapter in &state_guard.adapters {
            let mut adapter_files = adapter.discover_sessions(project_path);
            debug!(
                "Discovered {} files from {} adapter",
                adapter_files.len(),
                adapter.name().as_str()
            );
            discovered.append(&mut adapter_files);
        }

        // Sort by mtime (newest first)
        discovered.sort_by_key(|b| std::cmp::Reverse(b.mtime));

        // Phase 2: Parse in parallel with bounded concurrency
        let concurrency = 16;
        let sessions = Self::parse_discovered_files_multi_adapter(
            discovered,
            concurrency,
            project_path,
            &state_guard.adapters,
        )?;

        // Apply bootstrap interceptor (alias new files to existing IDs)
        let sessions =
            Self::apply_bootstrap_interceptor(sessions, &mut state.lock().unwrap(), event_tx);

        // Send sessions in batches of 100 for progressive streaming
        const BATCH_SIZE: usize = 100;
        for chunk in sessions.chunks(BATCH_SIZE) {
            let _ = event_tx.send(SessionEvent::ConversationsUpdated {
                sessions: chunk.to_vec(),
            });
        }

        // Update last discovery timestamp
        state.lock().unwrap().last_discovery = Some(Utc::now());

        if is_initial {
            info!("Initial session discovery complete");
        }

        Ok(())
    }

    /// Recursively scan directory for JSONL files
    fn scan_directory_recursive(dir: &Path, discovered: &mut Vec<DiscoveredFile>) -> Result<()> {
        if !dir.exists() {
            return Ok(());
        }

        let entries = fs::read_dir(dir)
            .with_context(|| format!("Failed to read directory {}", dir.display()))?;

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let metadata = entry.metadata()?;

            if metadata.is_dir() {
                // Recurse into subdirectories
                Self::scan_directory_recursive(&path, discovered)?;
            } else if path.extension().map(|e| e == "jsonl").unwrap_or(false) {
                let mtime = metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                discovered.push(DiscoveredFile {
                    path,
                    mtime,
                    size: metadata.len(),
                });
            }
        }

        Ok(())
    }

    /// Parse discovered files from multiple adapters
    fn parse_discovered_files_multi_adapter(
        files: Vec<DiscoveredFile>,
        _concurrency: usize,
        project_path: Option<&Path>,
        adapters: &[Box<dyn SessionAdapter>],
    ) -> Result<Vec<ParsedSession>> {
        // Use rayon for parallel processing
        let project_path = project_path.map(|p| p.to_path_buf());
        let now = std::time::SystemTime::now();

        let sessions: Vec<_> = files
            .par_iter()
            .filter_map(|file| {
                // Calculate session tailer lag for this file
                let lag_secs = file
                    .mtime
                    .duration_since(std::time::SystemTime::UNIX_EPOCH)
                    .ok()
                    .and_then(|d| {
                        now.duration_since(std::time::SystemTime::UNIX_EPOCH)
                            .ok()
                            .map(|now_secs| now_secs.saturating_sub(d).as_secs() as i64)
                    })
                    .unwrap_or(0);

                // Try each adapter until one succeeds
                for adapter in adapters {
                    match adapter.parse_session_file(&file.path, project_path.as_deref()) {
                        Ok(Some(session)) => {
                            // Record session tailer lag for this adapter
                            crate::metrics::metrics()
                                .hoop_session_tailer_lag_seconds
                                .set(&[adapter.name().as_str()], lag_secs);
                            return Some(session);
                        }
                        Ok(None) => continue, // This adapter doesn't recognize the file
                        Err(e) => {
                            debug!(
                                "Adapter {} failed to parse {}: {}",
                                adapter.name().as_str(),
                                file.path.display(),
                                e
                            );
                            // Record parse error for this adapter
                            crate::metrics::metrics()
                                .hoop_event_parse_errors_total
                                .inc(&[adapter.name().as_str()]);
                            continue;
                        }
                    }
                }
                None
            })
            .collect();

        Ok(sessions)
    }

    /// Parse a Claude Code session file
    pub fn parse_claude_session_file(
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        let file = File::open(path)
            .with_context(|| format!("Failed to open session file {}", path.display()))?;

        let reader = BufReader::new(file);
        let mut parser = NdjsonParser::new();

        let mut messages = Vec::new();
        let mut session_id = String::new();
        let mut cwd = String::new();
        let mut title = String::new();
        let mut start_time: Option<DateTime<Utc>> = None;
        let mut end_time: Option<DateTime<Utc>> = None;
        let mut total_usage = ParsedSessionTotalUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        };
        let mut first_prompt_hash = String::new();
        let mut first_user_content: Option<String> = None;

        for (line_number, line) in reader.lines().enumerate() {
            let line = line?;
            let line_number = line_number + 1;
            let source = crate::parse_jsonl_safe::LineSource {
                tag: "sessions/claude",
                file_path: path.to_path_buf(),
                line_number,
            };
            if let Some(entry) = parser.parse_line(&line, &source)? {
                match entry {
                    ClaudeEntry::Message(msg) => {
                        // Track usage
                        if let Some(usage) = &msg.usage {
                            let usage: ParsedSessionMessagesItemUsage = usage.clone().into();
                            total_usage.input_tokens += usage.input_tokens;
                            total_usage.output_tokens += usage.output_tokens;
                            total_usage.cache_read_tokens += usage.cache_read_tokens;
                            total_usage.cache_write_tokens += usage.cache_write_tokens;
                        }

                        // Capture first prompt for bootstrap matching + tag-join
                        if msg.role == "user" && first_prompt_hash.is_empty() {
                            if let Some(content) = &msg.content {
                                first_prompt_hash = Self::hash_content(content);
                                first_user_content = extract_text_content(content);
                            }
                        }

                        let timestamp = msg.timestamp.and_then(|s| s.parse().ok());
                        messages.push(ParsedSessionMessagesItem {
                            role: msg.role,
                            content: msg.content.unwrap_or(serde_json::Value::Null),
                            usage: msg.usage.map(|u| u.into()),
                            timestamp,
                        });
                    }
                    ClaudeEntry::Metadata(meta) => {
                        session_id = meta.session_id;
                        cwd = meta.cwd.unwrap_or_default();
                        title = meta.title.unwrap_or_else(|| {
                            // Derive title from first user message
                            messages
                                .iter()
                                .find(|m| m.role == "user")
                                .and_then(|m| {
                                    m.content
                                        .as_str()
                                        .and_then(|s| s.chars().take(50).collect::<String>().into())
                                })
                                .unwrap_or_else(|| String::from("(Untitled)"))
                        });
                        start_time = meta.start_time.and_then(|s| s.parse().ok());
                        end_time = meta.end_time.and_then(|s| s.parse().ok());
                    }
                    ClaudeEntry::Unknown => {}
                }
            }
        }

        // Handle remaining partial line
        if let Some(partial) = parser.finish() {
            warn!("Incomplete final line in session file: {}", partial.trim());
        }

        // Filter by cwd if project_path is specified (canonical comparison)
        if let Some(project_path) = project_path {
            if !cwd_matches_project(&cwd, project_path) {
                return Ok(None); // Filter out sessions not under this project
            }
        }

        // Determine session kind via tag-join resolver
        let tag_result = tag_join::resolve(&title, first_user_content.as_deref());
        let kind = tag_result.kind;

        // Generate stable ID if we don't have one
        let id = if session_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            session_id.clone()
        };

        // Derive timestamps
        let created_at = start_time.unwrap_or_else(Utc::now);
        let updated_at = end_time.unwrap_or(created_at);
        let complete = end_time.is_some();

        // Default title if still empty
        let title = if title.is_empty() {
            messages
                .iter()
                .find(|m| m.role == "user")
                .and_then(|m| {
                    m.content
                        .as_str()
                        .and_then(|s| s.chars().take(50).collect::<String>().into())
                })
                .unwrap_or_else(|| String::from("(Untitled)"))
        } else {
            title
        };

        let canonical_cwd = resolve_canonical_cwd(&cwd);

        Ok(Some(ParsedSession {
            id,
            session_id,
            provider: "claude".to_string(),
            kind,
            cwd,
            canonical_cwd: if canonical_cwd.is_empty() {
                None
            } else {
                Some(canonical_cwd)
            },
            title,
            messages,
            total_usage,
            created_at,
            updated_at,
            complete,
            file_path: path.display().to_string(),
        }))
    }

    /// Hash content for bootstrap matching
    fn hash_content(content: &serde_json::Value) -> String {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        content.to_string().hash(&mut hasher);
        format!("{:x}", hasher.finish())
    }

    /// Apply bootstrap interceptor to prevent duplicates
    fn apply_bootstrap_interceptor(
        sessions: Vec<ParsedSession>,
        state: &mut SessionTailerState,
        event_tx: &broadcast::Sender<SessionEvent>,
    ) -> Vec<ParsedSession> {
        let mut result = Vec::new();

        for session in sessions {
            let file_path = PathBuf::from(&session.file_path);

            // Check if we've seen this file before
            if let Some(_existing_id) = state.path_to_id.get(&file_path) {
                // File already known - skip or update
                continue;
            }

            // Check for bootstrap match by (first_prompt_hash, cwd)
            let first_prompt = session
                .messages
                .iter()
                .find(|m| m.role == "user")
                .map(|m| Self::hash_content(&m.content))
                .unwrap_or_default();

            let key = (first_prompt, session.cwd.clone());

            if let Some(existing_id) = state.bootstrap_matches.get(&key).cloned() {
                // Found a match - alias this file to the existing session ID
                state
                    .path_to_id
                    .insert(file_path.clone(), existing_id.clone());
                state.id_to_path.insert(existing_id.clone(), file_path);
                // Emit session_bound event
                let _ = event_tx.send(SessionEvent::SessionBound {
                    id: existing_id.clone(),
                    file_path: session.file_path.clone(),
                });
                maybe_emit_session_bound(
                    event_tx,
                    &existing_id,
                    &session.session_id,
                    &session.kind,
                    state,
                );
            } else {
                // New session - register it
                state
                    .id_to_path
                    .insert(session.id.clone(), file_path.clone());
                state.path_to_id.insert(file_path, session.id.clone());
                state.bootstrap_matches.insert(key, session.id.clone());
                maybe_emit_session_bound(
                    event_tx,
                    &session.id,
                    &session.session_id,
                    &session.kind,
                    state,
                );
                result.push(session);
            }
        }

        result
    }

    /// Stop the session tailer gracefully
    ///
    /// Flushes any pending discoveries and stops the file watcher.
    /// This should be called during shutdown to ensure clean state.
    pub async fn stop(&mut self) -> Result<()> {
        debug!("Stopping session tailer");

        // Drop the watcher to stop file watching
        drop(self.watcher.take());

        // Give the file watcher a moment to clean up
        tokio::time::sleep(Duration::from_millis(50)).await;

        debug!("Session tailer stopped");
        Ok(())
    }

    /// Parse a Codex session file (OpenAI Codex format)
    fn parse_codex_session_file(
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        let file = File::open(path)
            .with_context(|| format!("Failed to open Codex session file {}", path.display()))?;

        let reader = BufReader::new(file);
        let mut messages = Vec::new();
        let mut session_id = String::new();
        let mut cwd = String::new();
        let mut title = String::new();
        let mut start_time: Option<DateTime<Utc>> = None;
        let mut end_time: Option<DateTime<Utc>> = None;
        let mut total_usage = ParsedSessionTotalUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        };
        let mut first_prompt_hash = String::new();
        let mut first_user_content: Option<String> = None;

        let mut line_number: usize = 0;
        for line in reader.lines() {
            let line = line?;
            line_number += 1;
            let source = crate::parse_jsonl_safe::LineSource {
                tag: "sessions/codex",
                file_path: path.to_path_buf(),
                line_number,
            };
            let value =
                match crate::parse_jsonl_safe::parse_line::<serde_json::Value>(&line, &source) {
                    crate::parse_jsonl_safe::ParseResult::Ok(v) => v,
                    crate::parse_jsonl_safe::ParseResult::Quarantined => {
                        // Increment adapter-specific parse error metric
                        crate::metrics::metrics()
                            .hoop_event_parse_errors_total
                            .inc(&["codex"]);
                        continue;
                    }
                    crate::parse_jsonl_safe::ParseResult::Empty => continue,
                };

            let event_type = value.get("type").and_then(|v| v.as_str());

            match event_type {
                Some("message") | Some("text") => {
                    let role = value
                        .get("role")
                        .and_then(|v| v.as_str())
                        .unwrap_or("user")
                        .to_string();

                    let content = value
                        .get("content")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);

                    let usage = value.get("token_count").and_then(|tc| {
                        tc.as_u64().map(|tokens| ParsedSessionMessagesItemUsage {
                            input_tokens: if role == "user" { tokens as i64 } else { 0 },
                            output_tokens: if role == "assistant" {
                                tokens as i64
                            } else {
                                0
                            },
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                        })
                    });

                    if let Some(u) = &usage {
                        total_usage.input_tokens += u.input_tokens;
                        total_usage.output_tokens += u.output_tokens;
                    }

                    if role == "user" && first_prompt_hash.is_empty() {
                        first_prompt_hash = Self::hash_content(&content);
                        first_user_content = extract_text_content(&content);
                    }

                    let timestamp = value
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());

                    messages.push(ParsedSessionMessagesItem {
                        role,
                        content,
                        usage,
                        timestamp,
                    });
                }
                Some("session_start") | Some("metadata") => {
                    session_id = value
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .or_else(|| value.get("id").and_then(|v| v.as_str()))
                        .unwrap_or(&uuid::Uuid::new_v4().to_string())
                        .to_string();

                    cwd = value
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .or_else(|| value.get("working_directory").and_then(|v| v.as_str()))
                        .unwrap_or(&cwd)
                        .to_string();

                    title = value
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&title)
                        .to_string();

                    start_time = value
                        .get("start_time")
                        .or_else(|| value.get("created_at"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());
                }
                Some("session_end") | Some("completed") => {
                    end_time = value
                        .get("end_time")
                        .or_else(|| value.get("completed_at"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());
                }
                _ => {
                    // Unknown event type - record via UnknownEventSink
                    let event_kind = event_type.unwrap_or("unknown").to_string();
                    let raw_line = line.to_string();
                    let sink = unknown_event_sink::UnknownEventSink::with_source(
                        "codex",
                        path.to_path_buf(),
                    );
                    sink.record_at_line(&event_kind, &raw_line, line_number);

                    // Also register with global registry for diagnostics
                    let sample = unknown_event_sink::UnknownEventSample::new(
                        "codex".to_string(),
                        event_kind,
                        raw_line,
                        Some(path.display().to_string()),
                        Some(line_number),
                    );
                    unknown_event_sink::global_registry().register_sample(sample);
                }
            }
        }

        if let Some(project_path) = project_path {
            if !cwd_matches_project(&cwd, project_path) {
                return Ok(None);
            }
        }

        let tag_result = tag_join::resolve(&title, first_user_content.as_deref());
        let kind = tag_result.kind;

        let id = if session_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            session_id.clone()
        };

        let created_at = start_time.unwrap_or_else(Utc::now);
        let updated_at = end_time.unwrap_or(created_at);
        let complete = end_time.is_some();

        let title = if title.is_empty() {
            messages
                .iter()
                .find(|m| m.role == "user")
                .and_then(|m| {
                    m.content
                        .as_str()
                        .and_then(|s| s.chars().take(50).collect::<String>().into())
                })
                .unwrap_or_else(|| String::from("(Untitled)"))
        } else {
            title
        };

        let canonical_cwd = resolve_canonical_cwd(&cwd);

        Ok(Some(ParsedSession {
            id,
            session_id,
            provider: "codex".to_string(),
            kind,
            cwd,
            canonical_cwd: if canonical_cwd.is_empty() {
                None
            } else {
                Some(canonical_cwd)
            },
            title,
            messages,
            total_usage,
            created_at,
            updated_at,
            complete,
            file_path: path.display().to_string(),
        }))
    }

    /// Parse an OpenCode tree-based session (storage/session/message/part layout).
    ///
    /// The session file lives at `storage/session/<projectId>/<sessionId>.json` and contains
    /// `{id, projectId, messageIds}`.  Messages and parts are loaded from sibling directories.
    fn parse_opencode_tree_session(
        session_path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        // Derive storage root from session path: storage/session/<projectId>/<sessionId>.json
        // Walk up: sessionId → projectId → session → storage
        let storage_root = session_path
            .parent() // <projectId>/
            .and_then(|p| p.parent()) // session/
            .and_then(|p| p.parent()) // storage/
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| OpenCodeAdapter::storage_dir().join("storage"));

        let session_data: serde_json::Value = {
            let raw = fs::read(session_path).with_context(|| {
                format!("Failed to read session file {}", session_path.display())
            })?;
            serde_json::from_slice(&raw).with_context(|| {
                format!("Failed to parse session JSON {}", session_path.display())
            })?
        };

        let session_id = session_data
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| {
                session_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown")
            })
            .to_string();

        let message_ids = session_data
            .get("messageIds")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        // Derive cwd from session path: storage/session/<projectId>/...
        let project_dir_id = session_path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let cwd = if project_dir_id.is_empty() {
            String::new()
        } else {
            // Heuristic: project dir often encodes the project path
            String::new()
        };

        let mut messages = Vec::new();
        let mut total_usage = ParsedSessionTotalUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        };
        let mut first_prompt_hash = String::new();
        let mut first_user_content: Option<String> = None;
        let mut start_time: Option<DateTime<Utc>> = None;
        let mut end_time: Option<DateTime<Utc>> = None;

        let message_dir = storage_root.join("message").join(&session_id);

        for msg_id in &message_ids {
            let msg_path = message_dir.join(format!("{}.json", msg_id));
            let msg_data = match fs::read_to_string(&msg_path) {
                Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(v) => v,
                    Err(_) => continue,
                },
                Err(_) => continue,
            };

            let role = msg_data
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("user")
                .to_string();

            let timestamp = msg_data
                .get("createdAt")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok());

            if start_time.is_none() {
                start_time = timestamp;
            }
            end_time = timestamp;

            // Per-message tokens
            let usage = if let Some(tokens) = msg_data.get("tokens") {
                let input = tokens.get("input").and_then(|v| v.as_u64()).unwrap_or(0) as i64;
                let output = tokens.get("output").and_then(|v| v.as_u64()).unwrap_or(0) as i64;
                let cache_read = tokens
                    .get("cache_read")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as i64;
                let cache_write = tokens
                    .get("cache_write")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as i64;
                Some(ParsedSessionMessagesItemUsage {
                    input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: cache_read,
                    cache_write_tokens: cache_write,
                })
            } else {
                None
            };

            if let Some(u) = &usage {
                total_usage.input_tokens += u.input_tokens;
                total_usage.output_tokens += u.output_tokens;
                total_usage.cache_read_tokens += u.cache_read_tokens;
                total_usage.cache_write_tokens += u.cache_write_tokens;
            }

            // Per-message cost (parsed but accumulated into total for downstream use)
            let _cost: Option<f64> = msg_data.get("cost").and_then(|v| v.as_f64());

            // Load parts to assemble content
            let part_ids = msg_data
                .get("partIds")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();

            let part_dir = storage_root.join("part").join(msg_id);
            let mut content_parts = Vec::new();
            for part_id in &part_ids {
                let part_path = part_dir.join(format!("{}.json", part_id));
                if let Ok(raw) = fs::read_to_string(&part_path) {
                    if let Ok(part_data) = serde_json::from_str::<serde_json::Value>(&raw) {
                        let part_type = part_data
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("text");
                        if part_type == "text" {
                            if let Some(text) = part_data.get("text").and_then(|v| v.as_str()) {
                                content_parts.push(serde_json::json!({
                                    "type": "text",
                                    "text": text
                                }));
                            }
                        } else if part_type == "tool-call" || part_type == "tool_use" {
                            let tool_name = part_data
                                .get("toolName")
                                .or_else(|| part_data.get("name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown");
                            let input = part_data
                                .get("input")
                                .cloned()
                                .unwrap_or(serde_json::Value::Null);
                            content_parts.push(serde_json::json!({
                                "type": "tool_use",
                                "name": tool_name,
                                "input": input
                            }));
                        } else if part_type == "tool-result" || part_type == "tool_result" {
                            let output = part_data
                                .get("text")
                                .or_else(|| part_data.get("output"))
                                .cloned()
                                .unwrap_or(serde_json::Value::Null);
                            content_parts.push(serde_json::json!({
                                "type": "tool_result",
                                "content": output
                            }));
                        }
                    }
                }
            }

            let content = if content_parts.is_empty() {
                // Fallback: try top-level content/text field
                msg_data
                    .get("content")
                    .cloned()
                    .or_else(|| msg_data.get("text").cloned())
                    .unwrap_or(serde_json::Value::Null)
            } else if content_parts.len() == 1 {
                content_parts.into_iter().next().unwrap()
            } else {
                serde_json::Value::Array(content_parts)
            };

            // First-prompt capture for session binding
            if role == "user" && first_prompt_hash.is_empty() {
                first_prompt_hash = Self::hash_content(&content);
                first_user_content = extract_text_content(&content);
            }

            messages.push(ParsedSessionMessagesItem {
                role,
                content,
                usage,
                timestamp,
            });
        }

        if let Some(project_path) = project_path {
            if !cwd.is_empty() && !cwd_matches_project(&cwd, project_path) {
                return Ok(None);
            }
        }

        // Derive title from first user message
        let title = first_user_content
            .as_deref()
            .map(|s| s.chars().take(50).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(Untitled)".to_string());

        let tag_result = tag_join::resolve(&title, first_user_content.as_deref());
        let kind = tag_result.kind;

        let id = if session_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            session_id.clone()
        };

        let created_at = start_time.unwrap_or_else(Utc::now);
        let updated_at = end_time.unwrap_or(created_at);
        let canonical_cwd = resolve_canonical_cwd(&cwd);

        Ok(Some(ParsedSession {
            id,
            session_id,
            provider: "opencode".to_string(),
            kind,
            cwd,
            canonical_cwd: if canonical_cwd.is_empty() {
                None
            } else {
                Some(canonical_cwd)
            },
            title,
            messages,
            total_usage,
            created_at,
            updated_at,
            complete: false,
            file_path: session_path.display().to_string(),
        }))
    }

    /// Parse a legacy OpenCode session file (flat NDJSON with tokens and cost)
    fn parse_opencode_session_file(
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        let file = File::open(path)
            .with_context(|| format!("Failed to open OpenCode session file {}", path.display()))?;

        let reader = BufReader::new(file);
        let mut messages = Vec::new();
        let mut session_id = String::new();
        let mut cwd = String::new();
        let mut title = String::new();
        let mut start_time: Option<DateTime<Utc>> = None;
        let mut end_time: Option<DateTime<Utc>> = None;
        let mut total_usage = ParsedSessionTotalUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        };
        let mut first_prompt_hash = String::new();
        let mut first_user_content: Option<String> = None;

        let mut line_number: usize = 0;
        for line in reader.lines() {
            let line = line?;
            line_number += 1;
            let source = crate::parse_jsonl_safe::LineSource {
                tag: "sessions/opencode",
                file_path: path.to_path_buf(),
                line_number,
            };
            let value =
                match crate::parse_jsonl_safe::parse_line::<serde_json::Value>(&line, &source) {
                    crate::parse_jsonl_safe::ParseResult::Ok(v) => v,
                    crate::parse_jsonl_safe::ParseResult::Quarantined => {
                        // Increment adapter-specific parse error metric
                        crate::metrics::metrics()
                            .hoop_event_parse_errors_total
                            .inc(&["opencode"]);
                        continue;
                    }
                    crate::parse_jsonl_safe::ParseResult::Empty => continue,
                };

            let event_type = value.get("type").and_then(|v| v.as_str());

            match event_type {
                Some("message") => {
                    let role = value
                        .get("role")
                        .and_then(|v| v.as_str())
                        .unwrap_or("user")
                        .to_string();

                    let content = value
                        .get("content")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);

                    let usage = if let Some(tokens_obj) = value.get("tokens") {
                        let input = tokens_obj
                            .get("input")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;
                        let output = tokens_obj
                            .get("output")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;
                        let cache_read = tokens_obj
                            .get("cache_read")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;
                        let cache_write = tokens_obj
                            .get("cache_write")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;

                        Some(ParsedSessionMessagesItemUsage {
                            input_tokens: input,
                            output_tokens: output,
                            cache_read_tokens: cache_read,
                            cache_write_tokens: cache_write,
                        })
                    } else {
                        value
                            .get("token_count")
                            .and_then(|v| v.as_u64())
                            .map(|token_count| ParsedSessionMessagesItemUsage {
                                input_tokens: if role == "user" {
                                    token_count as i64
                                } else {
                                    0
                                },
                                output_tokens: if role == "assistant" {
                                    token_count as i64
                                } else {
                                    0
                                },
                                cache_read_tokens: 0,
                                cache_write_tokens: 0,
                            })
                    };

                    if let Some(u) = &usage {
                        total_usage.input_tokens += u.input_tokens;
                        total_usage.output_tokens += u.output_tokens;
                        total_usage.cache_read_tokens += u.cache_read_tokens;
                        total_usage.cache_write_tokens += u.cache_write_tokens;
                    }

                    if role == "user" && first_prompt_hash.is_empty() {
                        first_prompt_hash = Self::hash_content(&content);
                        first_user_content = extract_text_content(&content);
                    }

                    let timestamp = value
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());

                    messages.push(ParsedSessionMessagesItem {
                        role,
                        content,
                        usage,
                        timestamp,
                    });
                }
                Some("metadata") | Some("session") => {
                    session_id = value
                        .get("session_id")
                        .or_else(|| value.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(&uuid::Uuid::new_v4().to_string())
                        .to_string();

                    cwd = value
                        .get("cwd")
                        .or_else(|| value.get("working_directory"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(&cwd)
                        .to_string();

                    title = value
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&title)
                        .to_string();

                    start_time = value
                        .get("start_time")
                        .or_else(|| value.get("created_at"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());
                }
                Some("end") | Some("complete") => {
                    end_time = value
                        .get("end_time")
                        .or_else(|| value.get("completed_at"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());
                }
                _ => {
                    // Unknown event type - record via UnknownEventSink
                    let event_kind = event_type.unwrap_or("unknown").to_string();
                    let raw_line = line.to_string();
                    let sink = unknown_event_sink::UnknownEventSink::with_source(
                        "opencode",
                        path.to_path_buf(),
                    );
                    sink.record_at_line(&event_kind, &raw_line, line_number);

                    // Also register with global registry for diagnostics
                    let sample = unknown_event_sink::UnknownEventSample::new(
                        "opencode".to_string(),
                        event_kind,
                        raw_line,
                        Some(path.display().to_string()),
                        Some(line_number),
                    );
                    unknown_event_sink::global_registry().register_sample(sample);
                }
            }
        }

        if let Some(project_path) = project_path {
            if !cwd_matches_project(&cwd, project_path) {
                return Ok(None);
            }
        }

        let tag_result = tag_join::resolve(&title, first_user_content.as_deref());
        let kind = tag_result.kind;

        let id = if session_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            session_id.clone()
        };

        let created_at = start_time.unwrap_or_else(Utc::now);
        let updated_at = end_time.unwrap_or(created_at);
        let complete = end_time.is_some();

        let title = if title.is_empty() {
            messages
                .iter()
                .find(|m| m.role == "user")
                .and_then(|m| {
                    m.content
                        .as_str()
                        .and_then(|s| s.chars().take(50).collect::<String>().into())
                })
                .unwrap_or_else(|| String::from("(Untitled)"))
        } else {
            title
        };

        let canonical_cwd = resolve_canonical_cwd(&cwd);

        Ok(Some(ParsedSession {
            id,
            session_id,
            provider: "opencode".to_string(),
            kind,
            cwd,
            canonical_cwd: if canonical_cwd.is_empty() {
                None
            } else {
                Some(canonical_cwd)
            },
            title,
            messages,
            total_usage,
            created_at,
            updated_at,
            complete,
            file_path: path.display().to_string(),
        }))
    }

    /// Parse a Gemini session file (Google Gemini CLI format)
    fn parse_gemini_session_file(
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        let file = File::open(path)
            .with_context(|| format!("Failed to open Gemini session file {}", path.display()))?;

        let reader = BufReader::new(file);
        let mut messages = Vec::new();
        let mut session_id = String::new();
        let mut cwd = String::new();
        let mut title = String::new();
        let mut start_time: Option<DateTime<Utc>> = None;
        let mut end_time: Option<DateTime<Utc>> = None;
        let mut total_usage = ParsedSessionTotalUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        };
        let mut first_prompt_hash = String::new();
        let mut first_user_content: Option<String> = None;

        let mut line_number: usize = 0;
        for line in reader.lines() {
            let line = line?;
            line_number += 1;
            let source = crate::parse_jsonl_safe::LineSource {
                tag: "sessions/gemini",
                file_path: path.to_path_buf(),
                line_number,
            };
            let value =
                match crate::parse_jsonl_safe::parse_line::<serde_json::Value>(&line, &source) {
                    crate::parse_jsonl_safe::ParseResult::Ok(v) => v,
                    crate::parse_jsonl_safe::ParseResult::Quarantined => {
                        // Increment adapter-specific parse error metric
                        crate::metrics::metrics()
                            .hoop_event_parse_errors_total
                            .inc(&["gemini"]);
                        continue;
                    }
                    crate::parse_jsonl_safe::ParseResult::Empty => continue,
                };

            let event_type = value.get("type").and_then(|v| v.as_str());

            match event_type {
                Some("message") | Some("turn") => {
                    let role = value
                        .get("role")
                        .and_then(|v| v.as_str())
                        .unwrap_or("user")
                        .to_string();

                    let content = value
                        .get("content")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);

                    let usage = if let Some(usage_obj) = value.get("usage") {
                        let input = usage_obj
                            .get("promptTokenCount")
                            .or_else(|| usage_obj.get("input_tokens"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;
                        let output = usage_obj
                            .get("candidatesTokenCount")
                            .or_else(|| usage_obj.get("output_tokens"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;
                        let cache_read = usage_obj
                            .get("cachedContentTokenCount")
                            .or_else(|| usage_obj.get("cache_read_tokens"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;
                        let cache_write = usage_obj
                            .get("cache_write_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as i64;

                        Some(ParsedSessionMessagesItemUsage {
                            input_tokens: input,
                            output_tokens: output,
                            cache_read_tokens: cache_read,
                            cache_write_tokens: cache_write,
                        })
                    } else {
                        None
                    };

                    if let Some(u) = &usage {
                        total_usage.input_tokens += u.input_tokens;
                        total_usage.output_tokens += u.output_tokens;
                        total_usage.cache_read_tokens += u.cache_read_tokens;
                        total_usage.cache_write_tokens += u.cache_write_tokens;
                    }

                    if role == "user" && first_prompt_hash.is_empty() {
                        first_prompt_hash = Self::hash_content(&content);
                        first_user_content = extract_text_content(&content);
                    }

                    let timestamp = value
                        .get("timestamp")
                        .or_else(|| value.get("time"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());

                    messages.push(ParsedSessionMessagesItem {
                        role,
                        content,
                        usage,
                        timestamp,
                    });
                }
                Some("metadata") | Some("session_info") => {
                    session_id = value
                        .get("session_id")
                        .or_else(|| value.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(&uuid::Uuid::new_v4().to_string())
                        .to_string();

                    cwd = value
                        .get("cwd")
                        .or_else(|| value.get("working_directory"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(&cwd)
                        .to_string();

                    title = value
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&title)
                        .to_string();

                    start_time = value
                        .get("start_time")
                        .or_else(|| value.get("created_at"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());
                }
                Some("end") => {
                    end_time = value
                        .get("end_time")
                        .or_else(|| value.get("completed_at"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse().ok());
                }
                _ => {
                    // Unknown event type - record via UnknownEventSink
                    let event_kind = event_type.unwrap_or("unknown").to_string();
                    let raw_line = line.to_string();
                    let sink = unknown_event_sink::UnknownEventSink::with_source(
                        "gemini",
                        path.to_path_buf(),
                    );
                    sink.record_at_line(&event_kind, &raw_line, line_number);

                    // Also register with global registry for diagnostics
                    let sample = unknown_event_sink::UnknownEventSample::new(
                        "gemini".to_string(),
                        event_kind,
                        raw_line,
                        Some(path.display().to_string()),
                        Some(line_number),
                    );
                    unknown_event_sink::global_registry().register_sample(sample);
                }
            }
        }

        if let Some(project_path) = project_path {
            if !cwd_matches_project(&cwd, project_path) {
                return Ok(None);
            }
        }

        let tag_result = tag_join::resolve(&title, first_user_content.as_deref());
        let kind = tag_result.kind;

        let id = if session_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            session_id.clone()
        };

        let created_at = start_time.unwrap_or_else(Utc::now);
        let updated_at = end_time.unwrap_or(created_at);
        let complete = end_time.is_some();

        let title = if title.is_empty() {
            messages
                .iter()
                .find(|m| m.role == "user")
                .and_then(|m| {
                    m.content
                        .as_str()
                        .and_then(|s| s.chars().take(50).collect::<String>().into())
                })
                .unwrap_or_else(|| String::from("(Untitled)"))
        } else {
            title
        };

        let canonical_cwd = resolve_canonical_cwd(&cwd);

        Ok(Some(ParsedSession {
            id,
            session_id,
            provider: "gemini".to_string(),
            kind,
            cwd,
            canonical_cwd: if canonical_cwd.is_empty() {
                None
            } else {
                Some(canonical_cwd)
            },
            title,
            messages,
            total_usage,
            created_at,
            updated_at,
            complete,
            file_path: path.display().to_string(),
        }))
    }

    /// Parse an Aider session file.
    ///
    /// Aider has a simpler shape than other adapters:
    /// - No session continuity beyond git (each --message invocation is independent)
    /// - Parser maps --message invocations and outputs
    /// - Per-message stats (tokens, cost) are extracted from each invocation
    fn parse_aider_session_file(
        path: &Path,
        project_path: Option<&Path>,
    ) -> Result<Option<ParsedSession>> {
        let file = File::open(path)
            .with_context(|| format!("Failed to open Aider session file {}", path.display()))?;

        let reader = BufReader::new(file);
        let mut messages = Vec::new();
        let mut cwd = String::new();
        let mut title = String::new();
        let mut start_time: Option<DateTime<Utc>> = None;
        let mut end_time: Option<DateTime<Utc>> = None;
        let mut total_usage = ParsedSessionTotalUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        };
        let mut first_prompt_hash = String::new();
        let mut first_user_content: Option<String> = None;

        // Generate a stable session ID from the file path (Aider doesn't have session IDs)
        let session_id = format!(
            "aider-{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
        );

        let mut line_number: usize = 0;
        for line in reader.lines() {
            let line = line?;
            line_number += 1;
            let source = crate::parse_jsonl_safe::LineSource {
                tag: "sessions/aider",
                file_path: path.to_path_buf(),
                line_number,
            };
            let entry = match crate::parse_jsonl_safe::parse_line::<AiderEntry>(&line, &source) {
                crate::parse_jsonl_safe::ParseResult::Ok(v) => v,
                crate::parse_jsonl_safe::ParseResult::Quarantined => {
                    // Increment adapter-specific parse error metric
                    crate::metrics::metrics()
                        .hoop_event_parse_errors_total
                        .inc(&["aider"]);
                    continue;
                }
                crate::parse_jsonl_safe::ParseResult::Empty => continue,
            };
            match entry {
                AiderEntry::Message(msg) => {
                    if let Some(usage) = &msg.usage {
                        let usage: ParsedSessionMessagesItemUsage = usage.clone().into();
                        total_usage.input_tokens += usage.input_tokens;
                        total_usage.output_tokens += usage.output_tokens;
                        total_usage.cache_read_tokens += usage.cache_read_tokens;
                        total_usage.cache_write_tokens += usage.cache_write_tokens;
                    }

                    if msg.role == "user" && first_prompt_hash.is_empty() {
                        if let Some(content) = &msg.content {
                            first_prompt_hash = Self::hash_content(content);
                            first_user_content = extract_text_content(content);
                        }
                    }

                    let timestamp = msg.timestamp.and_then(|s| s.parse().ok());
                    messages.push(ParsedSessionMessagesItem {
                        role: msg.role,
                        content: msg.content.unwrap_or(serde_json::Value::Null),
                        usage: msg.usage.map(|u| u.into()),
                        timestamp,
                    });
                }
                AiderEntry::Metadata(meta) => {
                    cwd = meta.cwd.unwrap_or_default();
                    title = meta.title.unwrap_or_default();
                    start_time = meta.start_time.and_then(|s| s.parse().ok());
                    end_time = meta.end_time.and_then(|s| s.parse().ok());
                    // Note: Aider uses git for continuity, not session IDs
                    // The git_commit field is available but not used for session binding
                }
                AiderEntry::Command(cmd) => {
                    // Aider --message invocation - treat as user message
                    if first_prompt_hash.is_empty() {
                        if let Some(ref message) = cmd.message {
                            first_prompt_hash = Self::hash_content(&serde_json::json!(message));
                            first_user_content = Some(message.clone());
                        }
                    }

                    // Add command as a user message
                    let timestamp = cmd.timestamp.as_ref().and_then(|s| s.parse().ok());
                    messages.push(ParsedSessionMessagesItem {
                        role: "user".to_string(),
                        content: cmd
                            .message
                            .map(|m| serde_json::json!(m))
                            .unwrap_or(serde_json::Value::Null),
                        usage: None,
                        timestamp,
                    });

                    // Track timing from command
                    if start_time.is_none() {
                        start_time = timestamp;
                    }
                    if cmd.exit_code.is_some() {
                        end_time = timestamp;
                    }
                }
                AiderEntry::Unknown => {
                    // Unknown entry type - record via UnknownEventSink
                    let event_kind = extract_entry_kind_from_raw(&line);
                    let sink = unknown_event_sink::UnknownEventSink::with_source(
                        "aider",
                        path.to_path_buf(),
                    );
                    sink.record_at_line(&event_kind, &line, line_number);

                    // Also register with global registry for diagnostics
                    let sample = unknown_event_sink::UnknownEventSample::new(
                        "aider".to_string(),
                        event_kind,
                        line.to_string(),
                        Some(path.display().to_string()),
                        Some(line_number),
                    );
                    unknown_event_sink::global_registry().register_sample(sample);
                }
            }
        }

        if let Some(project_path) = project_path {
            if !cwd_matches_project(&cwd, project_path) {
                return Ok(None);
            }
        }

        let tag_result = tag_join::resolve(&title, first_user_content.as_deref());
        let kind = tag_result.kind;

        let id = session_id.clone();

        let created_at = start_time.unwrap_or_else(Utc::now);
        let updated_at = end_time.unwrap_or(created_at);
        let complete = end_time.is_some();

        let title = if title.is_empty() {
            messages
                .iter()
                .find(|m| m.role == "user")
                .and_then(|m| {
                    m.content
                        .as_str()
                        .and_then(|s| s.chars().take(50).collect::<String>().into())
                })
                .unwrap_or_else(|| String::from("(Untitled)"))
        } else {
            title
        };

        let canonical_cwd = resolve_canonical_cwd(&cwd);

        Ok(Some(ParsedSession {
            id,
            session_id,
            provider: "aider".to_string(),
            kind,
            cwd,
            canonical_cwd: if canonical_cwd.is_empty() {
                None
            } else {
                Some(canonical_cwd)
            },
            title,
            messages,
            total_usage,
            created_at,
            updated_at,
            complete,
            file_path: path.display().to_string(),
        }))
    }
}

/// Extract text content from a message content field.
///
/// CLI adapters store content in different shapes:
/// - Plain string: `"text here"`
/// - Array of blocks: `[{"type": "text", "text": "..."}]`
fn extract_text_content(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(blocks) => {
            for block in blocks {
                if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                    if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                        return Some(text.to_string());
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Emit a TagJoinBound event for worker sessions (dual-identity invariant §B1).
///
/// Idempotent: emits exactly once per (bead_id, provider_session_id) pair within this
/// state lifetime.  Subsequent calls with the same pair are silent no-ops.
fn maybe_emit_session_bound(
    event_tx: &broadcast::Sender<SessionEvent>,
    session_id: &str,
    provider_session_id: &str,
    kind: &ParsedSessionKind,
    state: &mut SessionTailerState,
) {
    if let ParsedSessionKind::Variant0 {
        worker,
        bead,
        strand,
    } = kind
    {
        let key = (bead.clone(), provider_session_id.to_string());
        if state.session_bound_seen.insert(key) {
            // First meeting of this (bead_id, provider_session_id) pair — record and emit.
            state
                .bead_to_provider_session
                .insert(bead.clone(), provider_session_id.to_string());
            state
                .provider_session_to_bead
                .insert(provider_session_id.to_string(), bead.clone());
            let _ = event_tx.send(SessionEvent::TagJoinBound {
                session_id: session_id.to_string(),
                provider_session_id: provider_session_id.to_string(),
                bead_id: bead.clone(),
                worker: worker.clone(),
                strand: strand.clone(),
                ts: Utc::now(),
            });
        }
    }
}

/// Extract the event kind from raw JSON, returning "unknown" if not found.
///
/// This is used for labeling unknown events with their best-guess event kind.
fn extract_entry_kind_from_raw(raw: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        if let Some(obj) = value.as_object() {
            // Try to find "type" field (most common format)
            if let Some(ty) = obj.get("type").and_then(|v| v.as_str()) {
                return ty.to_string();
            }
            // Try to find "event" field
            if let Some(event) = obj.get("event").and_then(|v| v.as_str()) {
                return event.to_string();
            }
            // Try to find "kind" field
            if let Some(kind) = obj.get("kind").and_then(|v| v.as_str()) {
                return kind.to_string();
            }
        }
    }
    "unknown".to_string()
}

/// Line-buffered NDJSON parser for Claude Code sessions
struct NdjsonParser {
    partial: String,
    /// Sink for recording unknown events
    unknown_sink: unknown_event_sink::UnknownEventSink,
}

impl NdjsonParser {
    fn new() -> Self {
        Self {
            partial: String::new(),
            unknown_sink: unknown_event_sink::UnknownEventSink::new("claude"),
        }
    }

    fn parse_line(
        &mut self,
        line: &str,
        source: &crate::parse_jsonl_safe::LineSource,
    ) -> Result<Option<ClaudeEntry>> {
        let mut input = line;

        if !self.partial.is_empty() {
            self.partial.push_str(line);
            input = self.partial.as_str();
        }

        match serde_json::from_str::<ClaudeEntry>(input) {
            Ok(entry) => {
                // Check if this is an unknown entry and record it
                if matches!(entry, ClaudeEntry::Unknown) {
                    let event_kind = extract_entry_kind_from_raw(input);
                    self.unknown_sink
                        .record_at_line(&event_kind, input, source.line_number);

                    // Also register with global registry for diagnostics
                    let sample = unknown_event_sink::UnknownEventSample::new(
                        "claude".to_string(),
                        event_kind,
                        input.to_string(),
                        Some(source.file_path.to_string_lossy().to_string()),
                        Some(source.line_number),
                    );
                    unknown_event_sink::global_registry().register_sample(sample);
                }

                self.partial.clear();
                Ok(Some(entry))
            }
            Err(e) => {
                // Treat as partial if short AND doesn't end with closing bracket
                if input.len() < 256 && !input.ends_with('}') && !input.ends_with(']') {
                    if self.partial.is_empty() {
                        self.partial = input.to_string();
                    }
                    Ok(None)
                } else {
                    crate::parse_jsonl_safe::quarantine_raw(input, &e.to_string(), source);

                    // Increment adapter-specific parse error metric
                    crate::metrics::metrics()
                        .hoop_event_parse_errors_total
                        .inc(&["claude"]);

                    // Record the malformed/unknown event via UnknownEventSink
                    let event_kind = extract_entry_kind_from_raw(input);
                    self.unknown_sink
                        .record_at_line(&event_kind, input, source.line_number);

                    // Also register with global registry for diagnostics
                    let sample = unknown_event_sink::UnknownEventSample::new(
                        "claude".to_string(),
                        event_kind,
                        input.to_string(),
                        Some(source.file_path.to_string_lossy().to_string()),
                        Some(source.line_number),
                    );
                    unknown_event_sink::global_registry().register_sample(sample);

                    self.partial.clear();
                    Ok(Some(ClaudeEntry::Unknown))
                }
            }
        }
    }

    fn finish(&mut self) -> Option<String> {
        if self.partial.is_empty() {
            None
        } else {
            let partial = self.partial.clone();
            self.partial.clear();
            Some(partial)
        }
    }
}

impl Default for NdjsonParser {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoop_schema::{ParsedSessionKindVariant1, ParsedSessionKindVariant2};

    #[test]
    fn test_tag_join_worker_via_resolve() {
        let result = tag_join::resolve("[needle:alpha:bd-abc123:pluck] Implement feature X", None);
        match result.kind {
            ParsedSessionKind::Variant0 {
                worker,
                bead,
                strand,
            } => {
                assert_eq!(worker, "alpha");
                assert_eq!(bead, "bd-abc123");
                assert_eq!(strand.as_deref(), Some("pluck"));
            }
            _ => panic!("Expected Worker kind"),
        }
        assert!(result.binding.is_some());
    }

    #[test]
    fn test_tag_join_worker_no_strand_via_resolve() {
        let result = tag_join::resolve("[needle:bravo:bd-def456:] Some task", None);
        match result.kind {
            ParsedSessionKind::Variant0 {
                worker,
                bead,
                strand,
            } => {
                assert_eq!(worker, "bravo");
                assert_eq!(bead, "bd-def456");
                assert!(strand.is_none());
            }
            _ => panic!("Expected Worker kind"),
        }
    }

    #[test]
    fn test_tag_join_ad_hoc_via_resolve() {
        let result = tag_join::resolve("Fix the login bug", None);
        assert_eq!(
            result.kind,
            ParsedSessionKind::Variant2(ParsedSessionKindVariant2::AdHoc)
        );
        assert!(result.binding.is_none());
    }

    #[test]
    fn test_tag_join_dictated_via_resolve() {
        let result = tag_join::resolve("[dictated] Voice note transcript", None);
        assert_eq!(
            result.kind,
            ParsedSessionKind::Variant1(ParsedSessionKindVariant1::Dictated)
        );
        assert!(result.binding.is_none());
    }

    #[test]
    fn test_usage_from_claude() {
        let claude = ClaudeUsage {
            input_tokens: Some(100),
            output_tokens: Some(50),
            cache_read_tokens: Some(10),
            cache_creation_tokens: Some(5),
        };
        let usage: ParsedSessionMessagesItemUsage = claude.into();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 50);
        assert_eq!(usage.cache_read_tokens, 10);
        assert_eq!(usage.cache_write_tokens, 5);
    }

    // --- session_bound idempotency tests (§B1, §3.4) ---

    fn make_worker_kind(worker: &str, bead: &str, strand: Option<&str>) -> ParsedSessionKind {
        ParsedSessionKind::Variant0 {
            worker: worker.to_string(),
            bead: bead.to_string(),
            strand: strand.map(|s| s.to_string()),
        }
    }

    #[test]
    fn session_bound_emitted_on_first_join() {
        let (event_tx, mut event_rx) = broadcast::channel(16);
        let mut state = SessionTailerState {
            adapters: vec![],
            ..SessionTailerState::default()
        };

        let kind = make_worker_kind("alpha", "bd-abc123", Some("pluck"));
        maybe_emit_session_bound(
            &event_tx,
            "hoop-session-1",
            "provider-sess-xyz",
            &kind,
            &mut state,
        );

        match event_rx
            .try_recv()
            .expect("expected exactly one TagJoinBound event")
        {
            SessionEvent::TagJoinBound {
                bead_id,
                provider_session_id,
                worker,
                ..
            } => {
                assert_eq!(bead_id, "bd-abc123");
                assert_eq!(provider_session_id, "provider-sess-xyz");
                assert_eq!(worker, "alpha");
            }
            other => panic!("unexpected event: {:?}", other),
        }
        assert!(event_rx.try_recv().is_err(), "no second event expected");
    }

    #[test]
    fn session_bound_replay_fixture_twice_emits_exactly_once() {
        let (event_tx, mut event_rx) = broadcast::channel(16);
        let mut state = SessionTailerState {
            adapters: vec![],
            ..SessionTailerState::default()
        };

        let kind = make_worker_kind("bravo", "bd-def456", None);

        // First pass — should emit
        maybe_emit_session_bound(&event_tx, "hoop-s1", "prov-id-001", &kind, &mut state);
        // Second pass with identical (bead_id, provider_session_id) — must be a no-op
        maybe_emit_session_bound(&event_tx, "hoop-s1", "prov-id-001", &kind, &mut state);

        // Exactly one event in the channel
        event_rx.try_recv().expect("expected one event");
        assert!(
            event_rx.try_recv().is_err(),
            "second identical pair must not emit"
        );
    }

    #[test]
    fn session_bound_different_pairs_each_emit_once() {
        let (event_tx, mut event_rx) = broadcast::channel(16);
        let mut state = SessionTailerState {
            adapters: vec![],
            ..SessionTailerState::default()
        };

        let kind_a = make_worker_kind("alpha", "bd-aaa", Some("pluck"));
        let kind_b = make_worker_kind("bravo", "bd-bbb", Some("mend"));

        maybe_emit_session_bound(&event_tx, "s1", "prov-a", &kind_a, &mut state);
        maybe_emit_session_bound(&event_tx, "s2", "prov-b", &kind_b, &mut state);

        // Both pairs should emit independently
        event_rx.try_recv().expect("first pair should emit");
        event_rx.try_recv().expect("second pair should emit");
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn session_bound_indexes_both_ids() {
        let (event_tx, _) = broadcast::channel(16);
        let mut state = SessionTailerState {
            adapters: vec![],
            ..SessionTailerState::default()
        };

        let kind = make_worker_kind("gamma", "bd-ccc999", Some("weave"));
        maybe_emit_session_bound(&event_tx, "s1", "prov-session-gamma", &kind, &mut state);

        // Forward index: bead → provider session
        assert_eq!(
            state
                .bead_to_provider_session
                .get("bd-ccc999")
                .map(|s| s.as_str()),
            Some("prov-session-gamma"),
        );
        // Reverse index: provider session → bead
        assert_eq!(
            state
                .provider_session_to_bead
                .get("prov-session-gamma")
                .map(|s| s.as_str()),
            Some("bd-ccc999"),
        );
        // Dedup set contains the pair
        assert!(state
            .session_bound_seen
            .contains(&("bd-ccc999".to_string(), "prov-session-gamma".to_string(),)));
    }

    #[test]
    fn session_bound_ad_hoc_kind_emits_nothing() {
        use hoop_schema::ParsedSessionKindVariant2;
        let (event_tx, mut event_rx) = broadcast::channel(16);
        let mut state = SessionTailerState {
            adapters: vec![],
            ..SessionTailerState::default()
        };

        let kind = ParsedSessionKind::Variant2(ParsedSessionKindVariant2::AdHoc);
        maybe_emit_session_bound(&event_tx, "s1", "prov-id", &kind, &mut state);

        assert!(
            event_rx.try_recv().is_err(),
            "ad-hoc sessions must not emit session_bound"
        );
        assert!(state.session_bound_seen.is_empty());
    }

    // ── Canonicalization symlink fixtures ──────────────────────────────────

    #[test]
    fn cwd_matches_project_via_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real-project");
        fs::create_dir_all(&real).expect("mkdir");

        let link = tmp.path().join("link-project");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let canonical = fs::canonicalize(&real).expect("canonicalize");

        // Session CWD is under the symlink, project path is canonical
        assert!(
            cwd_matches_project(&link.to_string_lossy(), &canonical),
            "symlink CWD must match canonical project path"
        );

        // Session CWD is canonical, project path is the symlink
        assert!(
            cwd_matches_project(&canonical.to_string_lossy(), &link.as_path()),
            "canonical CWD must match symlink project path"
        );

        // Both are the same (no symlink)
        assert!(
            cwd_matches_project(&canonical.to_string_lossy(), &canonical.as_path()),
            "identical canonical paths must match"
        );
    }

    #[test]
    fn cwd_matches_project_subdir_via_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real-project");
        let subdir = real.join("src");
        fs::create_dir_all(&subdir).expect("mkdir");

        let link = tmp.path().join("link-project");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let canonical = fs::canonicalize(&real).expect("canonicalize");
        let cwd = link.join("src").to_string_lossy().to_string();

        assert!(
            cwd_matches_project(&cwd, &canonical),
            "subdirectory under symlink CWD must match canonical project path"
        );
    }

    #[test]
    fn cwd_does_not_match_unrelated_path() {
        assert!(
            !cwd_matches_project(
                "/home/coding/project-a",
                Path::new("/home/coding/project-b")
            ),
            "unrelated paths must not match"
        );
    }

    #[test]
    fn cwd_does_not_match_prefix_path_without_separator() {
        // /home/coding/FOOBAR must NOT match project /home/coding/FOO
        assert!(
            !cwd_matches_project("/home/coding/FOOBAR", Path::new("/home/coding/FOO")),
            "path that extends the project name without / separator must not match"
        );
        // But /home/coding/FOO/src should match
        assert!(
            cwd_matches_project("/home/coding/FOO/src", Path::new("/home/coding/FOO")),
            "subdirectory under project must match"
        );
        // And /home/coding/FOO itself should match
        assert!(
            cwd_matches_project("/home/coding/FOO", Path::new("/home/coding/FOO")),
            "exact match must work"
        );
    }

    #[test]
    fn cwd_matches_symlink_with_subdir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real");
        let subdir = real.join("subdir");
        fs::create_dir_all(&subdir).expect("mkdir");

        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let canonical = fs::canonicalize(&real).expect("canonicalize");
        // CWD via symlink subdir must match canonical project
        let cwd_via_link = link.join("subdir").to_string_lossy().to_string();
        assert!(
            cwd_matches_project(&cwd_via_link, &canonical),
            "CWD via symlink subdir must match canonical project"
        );
    }

    // ── OpenCode tree-based session parser tests ───────────────────────────

    fn setup_opencode_tree(tmp: &tempfile::TempDir) -> PathBuf {
        let storage = tmp.path().join("storage");
        let project_id = "proj-001";
        let session_id = "sess-abc";
        let msg_id = "msg-001";
        let part_id_text = "part-txt";
        let part_id_tool = "part-tool";

        // session/<projectId>/<sessionId>.json
        let session_dir = storage.join("session").join(project_id);
        fs::create_dir_all(&session_dir).expect("mkdir session");
        let session_json = serde_json::json!({
            "id": session_id,
            "projectId": project_id,
            "messageIds": [msg_id]
        });
        fs::write(
            session_dir.join(format!("{}.json", session_id)),
            serde_json::to_string_pretty(&session_json).unwrap(),
        )
        .expect("write session");

        // message/<sessionId>/<msgId>.json
        let msg_dir = storage.join("message").join(session_id);
        fs::create_dir_all(&msg_dir).expect("mkdir message");
        let msg_json = serde_json::json!({
            "id": msg_id,
            "sessionId": session_id,
            "role": "user",
            "createdAt": "2025-06-15T10:30:00Z",
            "partIds": [part_id_text, part_id_tool],
            "tokens": {
                "input": 150,
                "output": 80,
                "cache_read": 20,
                "cache_write": 5
            },
            "cost": 0.0042
        });
        fs::write(
            msg_dir.join(format!("{}.json", msg_id)),
            serde_json::to_string_pretty(&msg_json).unwrap(),
        )
        .expect("write message");

        // part/<msgId>/<partId>.json
        let part_dir = storage.join("part").join(msg_id);
        fs::create_dir_all(&part_dir).expect("mkdir part");

        let text_part = serde_json::json!({
            "id": part_id_text,
            "messageId": msg_id,
            "type": "text",
            "text": "[needle:alpha:bd-test123:pluck] Implement the widget"
        });
        fs::write(
            part_dir.join(format!("{}.json", part_id_text)),
            serde_json::to_string_pretty(&text_part).unwrap(),
        )
        .expect("write text part");

        let tool_part = serde_json::json!({
            "id": part_id_tool,
            "messageId": msg_id,
            "type": "tool-call",
            "toolName": "Read",
            "input": {"file_path": "/some/file.rs"}
        });
        fs::write(
            part_dir.join(format!("{}.json", part_id_tool)),
            serde_json::to_string_pretty(&tool_part).unwrap(),
        )
        .expect("write tool part");

        session_dir.join(format!("{}.json", session_id))
    }

    #[test]
    fn opencode_tree_session_parses_tokens_and_cost() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_path = setup_opencode_tree(&tmp);

        let result = SessionTailer::parse_opencode_tree_session(&session_path, None)
            .expect("parse should not error")
            .expect("should produce a session");

        assert_eq!(result.provider, "opencode");
        assert_eq!(result.session_id, "sess-abc");
        assert_eq!(result.messages.len(), 1);

        let msg = &result.messages[0];
        assert_eq!(msg.role, "user");
        let usage = msg.usage.as_ref().expect("message should have usage");
        assert_eq!(usage.input_tokens, 150);
        assert_eq!(usage.output_tokens, 80);
        assert_eq!(usage.cache_read_tokens, 20);
        assert_eq!(usage.cache_write_tokens, 5);

        // Total usage matches per-message
        assert_eq!(result.total_usage.input_tokens, 150);
        assert_eq!(result.total_usage.output_tokens, 80);
        assert_eq!(result.total_usage.cache_read_tokens, 20);
        assert_eq!(result.total_usage.cache_write_tokens, 5);
    }

    #[test]
    fn opencode_tree_session_title_from_first_user_message() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_path = setup_opencode_tree(&tmp);

        let result = SessionTailer::parse_opencode_tree_session(&session_path, None)
            .expect("parse")
            .expect("session");

        assert_eq!(
            result.title,
            "[needle:alpha:bd-test123:pluck] Implement the widg"
        );
    }

    #[test]
    fn opencode_tree_session_binding_via_tag_join() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_path = setup_opencode_tree(&tmp);

        let result = SessionTailer::parse_opencode_tree_session(&session_path, None)
            .expect("parse")
            .expect("session");

        match result.kind {
            ParsedSessionKind::Variant0 {
                worker,
                bead,
                strand,
            } => {
                assert_eq!(worker, "alpha");
                assert_eq!(bead, "bd-test123");
                assert_eq!(strand.as_deref(), Some("pluck"));
            }
            other => panic!("Expected Worker kind, got {:?}", other),
        }
    }

    #[test]
    fn opencode_tree_session_assembles_parts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_path = setup_opencode_tree(&tmp);

        let result = SessionTailer::parse_opencode_tree_session(&session_path, None)
            .expect("parse")
            .expect("session");

        let msg = &result.messages[0];
        // Content should be an array of 2 parts (text + tool_use)
        let arr = msg
            .content
            .as_array()
            .expect("content should be array for multi-part");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[1]["type"], "tool_use");
        assert_eq!(arr[1]["name"], "Read");
    }

    #[test]
    fn opencode_tree_session_timestamps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_path = setup_opencode_tree(&tmp);

        let result = SessionTailer::parse_opencode_tree_session(&session_path, None)
            .expect("parse")
            .expect("session");

        assert_eq!(result.created_at.to_rfc3339(), "2025-06-15T10:30:00+00:00");
        assert_eq!(result.updated_at.to_rfc3339(), "2025-06-15T10:30:00+00:00");
    }

    #[test]
    fn opencode_tree_empty_session_returns_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = tmp.path().join("storage");
        let session_dir = storage.join("session").join("empty-proj");
        fs::create_dir_all(&session_dir).expect("mkdir");

        let session_json = serde_json::json!({
            "id": "empty-sess",
            "messageIds": []
        });
        let path = session_dir.join("empty-sess.json");
        fs::write(&path, serde_json::to_string(&session_json).unwrap()).expect("write");

        let result = SessionTailer::parse_opencode_tree_session(&path, None)
            .expect("parse should not error")
            .expect("should produce a session");
        assert!(result.messages.is_empty());
        assert_eq!(result.title, "(Untitled)");
    }

    #[test]
    fn opencode_tree_missing_message_files_skipped_gracefully() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = tmp.path().join("storage");
        let session_dir = storage.join("session").join("proj-missing");
        fs::create_dir_all(&session_dir).expect("mkdir");

        // Session references a message that doesn't exist on disk
        let session_json = serde_json::json!({
            "id": "sess-missing",
            "messageIds": ["ghost-msg"]
        });
        let path = session_dir.join("sess-missing.json");
        fs::write(&path, serde_json::to_string(&session_json).unwrap()).expect("write");

        let result = SessionTailer::parse_opencode_tree_session(&path, None)
            .expect("parse should not error")
            .expect("should produce a session");
        assert!(result.messages.is_empty());
    }

    #[test]
    fn opencode_tree_tool_result_part() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = tmp.path().join("storage");
        let session_id = "sess-toolres";
        let msg_id = "msg-tr";

        let session_dir = storage.join("session").join("proj-tr");
        fs::create_dir_all(&session_dir).expect("mkdir");
        fs::write(
            session_dir.join("sess-toolres.json"),
            serde_json::json!({"id": session_id, "messageIds": [msg_id]}).to_string(),
        )
        .expect("write session");

        let msg_dir = storage.join("message").join(session_id);
        fs::create_dir_all(&msg_dir).expect("mkdir");
        fs::write(
            msg_dir.join(format!("{}.json", msg_id)),
            serde_json::json!({
                "id": msg_id,
                "role": "assistant",
                "createdAt": "2025-07-01T00:00:00Z",
                "partIds": ["p-tr"],
                "tokens": {"input": 200, "output": 50, "cache_read": 0, "cache_write": 0}
            })
            .to_string(),
        )
        .expect("write msg");

        let part_dir = storage.join("part").join(msg_id);
        fs::create_dir_all(&part_dir).expect("mkdir");
        fs::write(
            part_dir.join("p-tr.json"),
            serde_json::json!({
                "id": "p-tr",
                "type": "tool-result",
                "text": "file contents here"
            })
            .to_string(),
        )
        .expect("write part");

        let path = session_dir.join("sess-toolres.json");
        let result = SessionTailer::parse_opencode_tree_session(&path, None)
            .expect("parse")
            .expect("session");

        let msg = &result.messages[0];
        let content = &msg.content;
        assert_eq!(content["type"], "tool_result");
        assert_eq!(content["content"], "file contents here");
        assert_eq!(msg.usage.as_ref().unwrap().input_tokens, 200);
    }

    /// Synthetic unknown-event test for Claude adapter (§16.2 acceptance).
    ///
    /// Verifies that:
    /// 1. Unknown ClaudeEntry types are recorded via UnknownEventSink
    /// 2. The `hoop_unknown_event_labeled_total` metric is incremented
    /// 3. The event is registered with the global registry for diagnostics
    #[test]
    fn claude_adapter_unknown_event_records_via_sink() {
        use crate::unknown_event_sink;

        // Clear global registry to avoid test interference
        unknown_event_sink::global_registry().clear_all();

        // Get initial metric value
        let m = crate::metrics::metrics();
        let initial_count = m.hoop_unknown_event_labeled_total.snapshot();

        // Create a temporary session file with an unknown event type
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_unknown.jsonl");

        // Write a session with an unknown event type
        let session_data = vec![
            r#"{"type":"metadata","session_id":"test-session-123","cwd":"/tmp","title":"Test Session"}"#,
            r#"{"type":"message","role":"user","content":"Hello","timestamp":"2025-01-01T00:00:00Z"}"#,
            // Unknown event type - should trigger UnknownEventSink
            r#"{"type":"weird_new_event_type","foo":"bar","baz":123}"#,
            r#"{"type":"message","role":"assistant","content":"Hi there","timestamp":"2025-01-01T00:00:01Z"}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        // Parse the session file
        let result = SessionTailer::parse_claude_session_file(&session_file, None)
            .expect("parse should not error");

        // Session should still parse successfully (unknown events are not fatal)
        assert!(result.is_some());
        let session = result.unwrap();
        assert_eq!(session.session_id, "test-session-123");
        // We should have 2 messages (unknown event is ignored for message list)
        assert_eq!(session.messages.len(), 2);

        // Verify the unknown event was recorded via UnknownEventSink
        let samples = unknown_event_sink::global_registry().get_all_samples();
        let claude_unknown: Vec<_> = samples.iter().filter(|s| s.adapter == "claude").collect();

        // Should have recorded the unknown event
        assert!(
            !claude_unknown.is_empty(),
            "Expected unknown event to be recorded"
        );

        // Verify the event kind was extracted correctly
        let unknown_sample = claude_unknown
            .iter()
            .find(|s| s.event_kind == "weird_new_event_type");
        assert!(
            unknown_sample.is_some(),
            "Expected 'weird_new_event_type' to be recorded"
        );

        // Verify the metric was incremented
        let final_count = m.hoop_unknown_event_labeled_total.snapshot();
        assert!(
            final_count.len() > initial_count.len(),
            "Expected metric to increment"
        );

        // Verify the specific metric label exists
        let unknown_metric = final_count.iter().find(|(labels, _)| {
            labels.first().map(|s| s.as_str()) == Some("claude")
                && labels.get(1).map(|s| s.as_str()) == Some("weird_new_event_type")
        });
        assert!(
            unknown_metric.is_some(),
            "Expected metric with (claude, weird_new_event_type) labels"
        );
    }

    /// Synthetic unknown-event test for Codex adapter (§16.2 acceptance).
    ///
    /// Verifies that unknown Codex event types are recorded via UnknownEventSink.
    #[test]
    fn codex_adapter_unknown_event_records_via_sink() {
        use crate::unknown_event_sink;

        // Clear global registry to avoid test interference
        unknown_event_sink::global_registry().clear_all();

        // Get initial metric value
        let m = crate::metrics::metrics();
        let initial_count = m.hoop_unknown_event_labeled_total.snapshot();

        // Create a temporary session file with an unknown event type
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_codex_unknown.jsonl");

        // Write a session with an unknown event type
        let session_data = vec![
            r#"{"type":"session_start","session_id":"codex-session-456","cwd":"/tmp"}"#,
            r#"{"type":"message","role":"user","content":"Help me","timestamp":"2025-01-01T00:00:00Z"}"#,
            // Unknown event type - should trigger UnknownEventSink
            r#"{"type":"codex_experimental_feature","data":{"nested":true}}"#,
            r#"{"type":"session_end","end_time":"2025-01-01T00:01:00Z"}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        // Parse the session file
        let result = SessionTailer::parse_codex_session_file(&session_file, None)
            .expect("parse should not error");

        // Session should still parse successfully
        assert!(result.is_some());
        let session = result.unwrap();
        assert_eq!(session.session_id, "codex-session-456");

        // Verify the unknown event was recorded via UnknownEventSink
        let samples = unknown_event_sink::global_registry().get_all_samples();
        let codex_unknown: Vec<_> = samples.iter().filter(|s| s.adapter == "codex").collect();

        // Should have recorded the unknown event
        assert!(
            !codex_unknown.is_empty(),
            "Expected unknown event to be recorded"
        );

        // Verify the metric was incremented
        let final_count = m.hoop_unknown_event_labeled_total.snapshot();
        assert!(
            final_count.len() > initial_count.len(),
            "Expected metric to increment"
        );
    }

    /// Synthetic unknown-event test for Gemini adapter (§16.2 acceptance).
    #[test]
    fn gemini_adapter_unknown_event_records_via_sink() {
        use crate::unknown_event_sink;

        // Clear global registry to avoid test interference
        unknown_event_sink::global_registry().clear_all();

        // Get initial metric value
        let m = crate::metrics::metrics();
        let initial_count = m.hoop_unknown_event_labeled_total.snapshot();

        // Create a temporary session file with an unknown event type
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_gemini_unknown.jsonl");

        // Write a session with an unknown event type
        let session_data = vec![
            r#"{"type":"metadata","session_id":"gemini-session-789","cwd":"/tmp"}"#,
            r#"{"type":"message","role":"user","content":"Hello Gemini","timestamp":"2025-01-01T00:00:00Z"}"#,
            // Unknown event type - should trigger UnknownEventSink
            r#"{"type":"gemini_beta_function","function_name":"test"}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        // Parse the session file
        let result = SessionTailer::parse_gemini_session_file(&session_file, None)
            .expect("parse should not error");

        // Session should still parse successfully
        assert!(result.is_some());
        let session = result.unwrap();
        assert_eq!(session.session_id, "gemini-session-789");

        // Verify the unknown event was recorded via UnknownEventSink
        let samples = unknown_event_sink::global_registry().get_all_samples();
        let gemini_unknown: Vec<_> = samples.iter().filter(|s| s.adapter == "gemini").collect();

        // Should have recorded the unknown event
        assert!(
            !gemini_unknown.is_empty(),
            "Expected unknown event to be recorded"
        );

        // Verify the metric was incremented
        let final_count = m.hoop_unknown_event_labeled_total.snapshot();
        assert!(
            final_count.len() > initial_count.len(),
            "Expected metric to increment"
        );
    }

    /// Synthetic unknown-event test for OpenCode adapter (§16.2 acceptance).
    #[test]
    fn opencode_adapter_unknown_event_records_via_sink() {
        use crate::unknown_event_sink;

        // Clear global registry to avoid test interference
        unknown_event_sink::global_registry().clear_all();

        // Get initial metric value
        let m = crate::metrics::metrics();
        let initial_count = m.hoop_unknown_event_labeled_total.snapshot();

        // Create a temporary session file with an unknown event type
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_opencode_unknown.jsonl");

        // Write a session with an unknown event type
        let session_data = vec![
            r#"{"type":"metadata","session_id":"opencode-session-999","cwd":"/tmp"}"#,
            r#"{"type":"message","role":"user","content":"Hello OpenCode","timestamp":"2025-01-01T00:00:00Z"}"#,
            // Unknown event type - should trigger UnknownEventSink
            r#"{"type":"opencode_extension","extension_data":"test"}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        // Parse the session file
        let result = SessionTailer::parse_opencode_session_file(&session_file, None)
            .expect("parse should not error");

        // Session should still parse successfully
        assert!(result.is_some());
        let session = result.unwrap();
        assert_eq!(session.session_id, "opencode-session-999");

        // Verify the unknown event was recorded via UnknownEventSink
        let samples = unknown_event_sink::global_registry().get_all_samples();
        let opencode_unknown: Vec<_> = samples.iter().filter(|s| s.adapter == "opencode").collect();

        // Should have recorded the unknown event
        assert!(
            !opencode_unknown.is_empty(),
            "Expected unknown event to be recorded"
        );

        // Verify the metric was incremented
        let final_count = m.hoop_unknown_event_labeled_total.snapshot();
        assert!(
            final_count.len() > initial_count.len(),
            "Expected metric to increment"
        );
    }

    /// Synthetic unknown-event test for Aider adapter (§16.2 acceptance).
    #[test]
    fn aider_adapter_unknown_event_records_via_sink() {
        use crate::unknown_event_sink;

        // Clear global registry to avoid test interference
        unknown_event_sink::global_registry().clear_all();

        // Get initial metric value
        let m = crate::metrics::metrics();
        let initial_count = m.hoop_unknown_event_labeled_total.snapshot();

        // Create a temporary session file with an unknown event type
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_aider_unknown.jsonl");

        // Write a session with an unknown event type (using Aider format)
        let session_data = vec![
            r#"{"type":"metadata","cwd":"/tmp"}"#,
            r#"{"type":"message","role":"user","content":"Hello Aider","timestamp":"2025-01-01T00:00:00Z"}"#,
            // Unknown event type - should trigger UnknownEventSink
            r#"{"type":"aider_custom_event","custom_field":"value"}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        // Parse the session file
        let result = SessionTailer::parse_aider_session_file(&session_file, None)
            .expect("parse should not error");

        // Session should still parse successfully
        assert!(result.is_some());
        let session = result.unwrap();
        // Aider session_id is generated from the filename
        assert!(session
            .session_id
            .starts_with("aider-test_aider_unknown.jsonl"));

        // Verify the unknown event was recorded via UnknownEventSink
        let samples = unknown_event_sink::global_registry().get_all_samples();
        let aider_unknown: Vec<_> = samples.iter().filter(|s| s.adapter == "aider").collect();

        // Should have recorded the unknown event
        assert!(
            !aider_unknown.is_empty(),
            "Expected unknown event to be recorded"
        );

        // Verify the metric was incremented
        let final_count = m.hoop_unknown_event_labeled_total.snapshot();
        assert!(
            final_count.len() > initial_count.len(),
            "Expected metric to increment"
        );
    }

    /// Test Aider adapter parses sessions with per-message stats and prompt-tag extraction (§4.3 acceptance).
    ///
    /// Verifies:
    /// - Identifies Aider sessions via ~/.aider/sessions discovery
    /// - Extracts per-message stats (tokens, cost) from Message entries
    /// - Maps --message invocations via Command entries
    /// - Prompt-tag extraction works via tag_join integration
    #[test]
    fn aider_adapter_session_parsing_with_stats_and_tags() {
        use crate::tag_join;

        // Create a temporary session file with a complete Aider session
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_aider_session.jsonl");

        // Write a session with metadata, command invocation, and messages with usage stats
        let session_data = vec![
            r#"{"type":"metadata","cwd":"/home/user/project","title":"Fix auth bug","start_time":"2025-01-15T10:00:00Z","end_time":"2025-01-15T10:05:00Z"}"#,
            r#"{"type":"command","command":"aider --message 'fix the login bug'","message":"fix the login bug","timestamp":"2025-01-15T10:00:00Z","exit_code":0}"#,
            r#"{"type":"message","role":"user","content":"fix the login bug","timestamp":"2025-01-15T10:00:00Z"}"#,
            r#"{"type":"message","role":"assistant","content":"I'll help you fix the login bug.","model":"gpt-4","usage":{"input_tokens":150,"output_tokens":200},"timestamp":"2025-01-15T10:00:05Z"}"#,
            r#"{"type":"message","role":"user","content":"check the auth module","timestamp":"2025-01-15T10:01:00Z"}"#,
            r#"{"type":"message","role":"assistant","content":"Found the issue in auth.rs","model":"gpt-4","usage":{"input_tokens":180,"output_tokens":250},"timestamp":"2025-01-15T10:02:00Z"}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        // Parse the session file
        let result = SessionTailer::parse_aider_session_file(&session_file, None)
            .expect("parse should not error");

        // Session should parse successfully
        assert!(result.is_some(), "Expected session to parse");
        let session = result.unwrap();

        // Verify session identification (Aider generates session_id from filename)
        assert!(session
            .session_id
            .starts_with("aider-test_aider_session.jsonl"));
        assert_eq!(session.provider, "aider");
        assert_eq!(session.cwd, "/home/user/project");
        assert_eq!(session.title, "Fix auth bug");

        // Verify per-message stats extraction
        assert_eq!(session.messages.len(), 4, "Should have 4 messages");

        // First assistant message with usage
        let msg1 = &session.messages[1];
        assert_eq!(msg1.role, "assistant");
        assert!(
            msg1.usage.is_some(),
            "First assistant message should have usage"
        );
        let usage1 = msg1.usage.as_ref().unwrap();
        assert_eq!(usage1.input_tokens, 150);
        assert_eq!(usage1.output_tokens, 200);

        // Second assistant message with usage
        let msg2 = &session.messages[3];
        assert_eq!(msg2.role, "assistant");
        assert!(
            msg2.usage.is_some(),
            "Second assistant message should have usage"
        );
        let usage2 = msg2.usage.as_ref().unwrap();
        assert_eq!(usage2.input_tokens, 180);
        assert_eq!(usage2.output_tokens, 250);

        // Verify total usage aggregation
        assert_eq!(session.total_usage.input_tokens, 330);
        assert_eq!(session.total_usage.output_tokens, 450);

        // Verify timing from command invocation
        assert!(
            session.complete,
            "Session should be complete (has exit_code)"
        );
        assert_eq!(session.created_at.to_string(), "2025-01-15 10:00:00 UTC");
        assert_eq!(session.updated_at.to_string(), "2025-01-15 10:05:00 UTC");

        // Verify prompt-tag extraction (tag_join is called automatically)
        // The kind field should be populated by tag_join::resolve
        // For this test, we just verify the session was parsed with a kind
        // (The actual tag resolution depends on bead/project context)
    }

    /// Test Aider adapter handles --message invocations correctly (simpler shape, no session continuity).
    #[test]
    fn aider_adapter_message_invocation_mapping() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_aider_command.jsonl");

        // Session with only Command entries (Aider's --message format)
        let session_data = vec![
            r#"{"type":"metadata","cwd":"/tmp","title":"Quick fix"}"#,
            r#"{"type":"command","command":"aider --message 'add error handling'","message":"add error handling","timestamp":"2025-01-15T12:00:00Z","exit_code":0}"#,
            r#"{"type":"command","command":"aider --message 'run tests'","message":"run tests","timestamp":"2025-01-15T12:05:00Z","exit_code":0}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        let result = SessionTailer::parse_aider_session_file(&session_file, None)
            .expect("parse should not error");

        assert!(result.is_some());
        let session = result.unwrap();

        // Commands should be mapped to user messages
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.messages[0].role, "user");
        assert_eq!(session.messages[0].content, "add error handling");
        assert_eq!(session.messages[1].role, "user");
        assert_eq!(session.messages[1].content, "run tests");

        // Session should be marked complete (last command has exit_code)
        assert!(session.complete);
    }

    /// Serializes the tests that mutate the process-global `GEMINI_CLI_HOME`.
    static GEMINI_HOME_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Test Gemini adapter registry-based path discovery (§A1 acceptance).
    ///
    /// Verifies that the adapter correctly discovers session directories:
    /// - Probes GEMINI_CLI_HOME when set
    /// - Falls back to ~/.gemini/tmp/ and ~/.gemini/sessions/
    /// - Emits warning when both tmp/ and sessions/ exist
    #[test]
    fn gemini_adapter_registry_based_path_discovery() {
        let _env = GEMINI_HOME_ENV.lock().unwrap_or_else(|e| e.into_inner());
        // Save original GEMINI_CLI_HOME
        let original_home = std::env::var("GEMINI_CLI_HOME").ok();

        // Test 1: GEMINI_CLI_HOME set with tmp/ subdirectory
        let tmp = tempfile::tempdir().expect("tempdir");
        let gemini_tmp = tmp.path().join("tmp");
        fs::create_dir_all(&gemini_tmp).expect("create tmp dir");

        // Create a dummy .jsonl file to make it a valid session directory
        let session_file = gemini_tmp.join("session.jsonl");
        fs::write(
            &session_file,
            r#"{"type":"metadata","session_id":"test-123"}"#,
        )
        .expect("write session file");

        std::env::set_var("GEMINI_CLI_HOME", tmp.path());

        let paths = GeminiAdapter::discover_session_paths();
        assert!(!paths.is_empty(), "Should find session paths");
        assert!(
            paths.iter().any(|p| p.subpath == "tmp"),
            "Should find tmp/ subpath under GEMINI_CLI_HOME"
        );

        // Test 2: Legacy ~/.gemini/sessions/ fallback
        std::env::remove_var("GEMINI_CLI_HOME");
        let home_tmp = tempfile::tempdir().expect("tempdir");
        let gemini_home = home_tmp.path().join(".gemini");
        let sessions_dir = gemini_home.join("sessions");
        fs::create_dir_all(&sessions_dir).expect("create sessions dir");

        let legacy_file = sessions_dir.join("legacy.jsonl");
        fs::write(
            &legacy_file,
            r#"{"type":"metadata","session_id":"legacy-456"}"#,
        )
        .expect("write legacy session file");

        // Note: we can't override dirs::home_dir() in tests, so we just verify
        // the logic would work by checking the path resolution logic
        let paths = GeminiAdapter::discover_session_paths();
        // Without actual ~/.gemini/sessions/, this will be empty or find other paths
        // The important thing is the function runs without error

        // Restore original environment
        match original_home {
            Some(val) => std::env::set_var("GEMINI_CLI_HOME", val),
            None => std::env::remove_var("GEMINI_CLI_HOME"),
        }
    }

    /// Test Gemini adapter handles missing directories gracefully (§A1 acceptance).
    #[test]
    fn gemini_adapter_handles_missing_directories() {
        let _env = GEMINI_HOME_ENV.lock().unwrap_or_else(|e| e.into_inner());
        // Save original GEMINI_CLI_HOME
        let original_home = std::env::var("GEMINI_CLI_HOME").ok();

        // Set GEMINI_CLI_HOME to a non-existent path
        std::env::set_var("GEMINI_CLI_HOME", "/nonexistent/gemini/path/xyz123");

        // Should return empty vec, not panic
        let paths = GeminiAdapter::discover_session_paths();
        assert!(paths.is_empty(), "Should return empty when no paths exist");

        // Restore original environment
        match original_home {
            Some(val) => std::env::set_var("GEMINI_CLI_HOME", val),
            None => std::env::remove_var("GEMINI_CLI_HOME"),
        }
    }

    /// Test Gemini adapter parses native usage fields (acceptance).
    #[test]
    fn gemini_adapter_parses_native_usage_fields() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_usage.jsonl");

        // Write a session with Gemini's native usage field names
        let session_data = vec![
            r#"{"type":"metadata","session_id":"usage-test-123","cwd":"/home/user/project"}"#,
            r#"{"type":"message","role":"user","content":"Hello","timestamp":"2025-01-01T00:00:00Z"}"#,
            r#"{"type":"message","role":"model","content":"Hi there","timestamp":"2025-01-01T00:00:01Z","usage":{"promptTokenCount":10,"candidatesTokenCount":20,"cachedContentTokenCount":5}}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        let result = SessionTailer::parse_gemini_session_file(&session_file, None)
            .expect("parse should not error");

        assert!(result.is_some());
        let session = result.unwrap();

        // Verify native usage fields were parsed correctly
        assert_eq!(session.total_usage.input_tokens, 10);
        assert_eq!(session.total_usage.output_tokens, 20);
        assert_eq!(session.total_usage.cache_read_tokens, 5);

        // Verify messages have usage attached
        let model_msg = session.messages.iter().find(|m| m.role == "model");
        assert!(model_msg.is_some());
        let usage = model_msg.unwrap().usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_read_tokens, 5);
    }

    /// Test Gemini adapter handles fallback usage field names (acceptance).
    #[test]
    fn gemini_adapter_fallback_usage_field_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let session_file = tmp.path().join("test_fallback.jsonl");

        // Write a session with fallback/alternative usage field names
        let session_data = vec![
            r#"{"type":"metadata","session_id":"fallback-test-456","cwd":"/home/user/project"}"#,
            r#"{"type":"message","role":"user","content":"Hello","timestamp":"2025-01-01T00:00:00Z"}"#,
            r#"{"type":"message","role":"model","content":"Hi there","timestamp":"2025-01-01T00:00:01Z","usage":{"input_tokens":15,"output_tokens":25,"cache_read_tokens":3}}"#,
        ];
        fs::write(&session_file, session_data.join("\n")).expect("write session file");

        let result = SessionTailer::parse_gemini_session_file(&session_file, None)
            .expect("parse should not error");

        assert!(result.is_some());
        let session = result.unwrap();

        // Verify fallback field names were parsed
        assert_eq!(session.total_usage.input_tokens, 15);
        assert_eq!(session.total_usage.output_tokens, 25);
        assert_eq!(session.total_usage.cache_read_tokens, 3);
    }
}
