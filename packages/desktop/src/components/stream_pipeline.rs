//! Incremental block-level streaming pipeline (pure `std`, zero GPUI/protocol coupling).
//!
//! Architecture goals:
//! - Committed (sealed) blocks never mutate and never re-parse; views can memoize on
//!   `(block.id, block.revision)` and skip unchanged blocks completely.
//! - Only the open tail block (or open per-channel blocks) accumulates deltas in an
//!   internal `String` using amortized O(delta.len()) `push_str`.
//! - Snapshots reuse a cached `Arc<str>` per `(revision, sealed)` state, so unchanged
//!   blocks hand out an `Arc` pointer clone with zero string copy. Callers should call
//!   `snapshot()` / `snapshots()` at most once per frame, never once per token.
//! - `IncrementalLineIndex` scans only newly appended bytes and maintains UTF-8
//!   char-boundary-safe line offsets, making 100k-line streaming append O(new bytes).
//! - `apply_batch` and `FrameCoalescer` coalesce many token deltas arriving inside one
//!   16-33 ms frame budget into a single `push_str` and single `revision` bump per target.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// Streaming block kinds matching assistant thinking/text and code-cell sub-streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BlockKind {
    Thinking,
    Text,
    CodeStdout,
    CodeResult,
    CodeCellCode,
}

impl BlockKind {
    pub const ALL: [BlockKind; 5] = [
        BlockKind::Thinking,
        BlockKind::Text,
        BlockKind::CodeStdout,
        BlockKind::CodeResult,
        BlockKind::CodeCellCode,
    ];

    #[inline]
    pub const fn index(self) -> usize {
        match self {
            BlockKind::Thinking => 0,
            BlockKind::Text => 1,
            BlockKind::CodeStdout => 2,
            BlockKind::CodeResult => 3,
            BlockKind::CodeCellCode => 4,
        }
    }

    /// Canonical channel name for `push_channel_delta`.
    pub const fn channel_name(self) -> &'static str {
        match self {
            BlockKind::Thinking => "thinking",
            BlockKind::Text => "text",
            BlockKind::CodeStdout => "cell_stdout",
            BlockKind::CodeResult => "cell_result",
            BlockKind::CodeCellCode => "cell_code",
        }
    }

    /// Exact channel name lookup; unknown names return `None`.
    pub fn from_channel(channel_id: &str) -> Option<Self> {
        match channel_id {
            "thinking" => Some(Self::Thinking),
            "text" | "assistant_text" => Some(Self::Text),
            "cell_stdout" | "stdout" => Some(Self::CodeStdout),
            "cell_result" | "result" => Some(Self::CodeResult),
            "cell_code" | "code" => Some(Self::CodeCellCode),
            _ => None,
        }
    }

    /// Infers kind from a channel name, also accepting namespaced channels such as
    /// `thinking:1` or `cell_stdout:cell-3`. Falls back to `Text` when unspecified.
    pub fn for_channel(channel_id: &str) -> Self {
        if let Some(k) = Self::from_channel(channel_id) {
            return k;
        }
        let head = channel_id.split([':', '.', '/']).next().unwrap_or(channel_id);
        Self::from_channel(head).unwrap_or(Self::Text)
    }
}

/// Immutable snapshot handed to the UI once per frame. Cloning `BlockSnapshot`
/// clones an `Arc` pointer (O(1)), never the underlying string bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockSnapshot {
    pub id: u64,
    pub kind: BlockKind,
    pub revision: u64,
    pub text: Arc<str>,
}

impl BlockSnapshot {
    /// Returns true when both snapshots share the exact same `Arc<str>` allocation.
    #[inline]
    pub fn shares_allocation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.text, &other.text)
    }
}

/// Append-only line index that owns its backing text buffer.
///
/// Semantics match `str::split('\n')` exactly:
/// - empty text has 1 line (`""`) with range `(0, 0)`;
/// - trailing `\n` produces a final empty line (`(len, len)`);
/// - `line_range` excludes the terminating `\n` (keeps `\r` on CRLF input).
///
/// Only the newly appended slice is scanned on `append`, and every stored offset
/// sits immediately after `\n` (or is `0` / `len`), which is always a valid UTF-8
/// char boundary. Amortized cost is O(new bytes), independent of total text size.
#[derive(Clone, Debug, Default)]
pub struct IncrementalLineIndex {
    text: String,
    line_starts: Vec<usize>,
}

impl IncrementalLineIndex {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            line_starts: vec![0],
        }
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            text: String::with_capacity(capacity),
            line_starts: vec![0],
        }
    }

    /// Appends new text and indexes only `new_text` bytes. Existing offsets are untouched.
    pub fn append(&mut self, new_text: &str) {
        let base = self.text.len();
        self.text.push_str(new_text);
        // Fast path: most token deltas contain no newline.
        if !new_text.as_bytes().contains(&b'\n') {
            return;
        }
        self.line_starts.reserve(new_text.matches('\n').count());
        let mut search_from = 0usize;
        let bytes = new_text.as_bytes();
        while let Some(pos) = bytes[search_from..].iter().position(|&b| b == b'\n') {
            let abs_nl = base + search_from + pos;
            self.line_starts.push(abs_nl + 1);
            search_from += pos + 1;
        }
    }

    pub fn total_lines(&self) -> usize {
        self.line_starts.len()
    }

    pub fn byte_len(&self) -> usize {
        self.text.len()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn line_starts(&self) -> &[usize] {
        &self.line_starts
    }

    /// Byte range `(start, end)` within `self.text()` for line `idx` (excluding `\n`).
    /// For out-of-range `idx`, returns the empty range `(byte_len, byte_len)`.
    #[inline]
    pub fn line_range(&self, idx: usize) -> (usize, usize) {
        if idx >= self.line_starts.len() {
            let end = self.text.len();
            return (end, end);
        }
        let start = self.line_starts[idx];
        let end = if idx + 1 < self.line_starts.len() {
            self.line_starts[idx + 1] - 1
        } else {
            self.text.len()
        };
        (start, end)
    }

    #[inline]
    pub fn line(&self, idx: usize) -> Option<&str> {
        if idx >= self.line_starts.len() {
            return None;
        }
        let (s, e) = self.line_range(idx);
        Some(&self.text[s..e])
    }

    /// Returns up to `max_lines` line slices starting at `start_line`.
    /// Slices borrow directly from the internal buffer (no per-line allocation).
    pub fn visible_lines(&self, start_line: usize, max_lines: usize) -> Vec<&str> {
        if max_lines == 0 || start_line >= self.line_starts.len() {
            return Vec::new();
        }
        let end = (start_line.saturating_add(max_lines)).min(self.line_starts.len());
        let mut out = Vec::with_capacity(end - start_line);
        for idx in start_line..end {
            let (s, e) = self.line_range(idx);
            out.push(&self.text[s..e]);
        }
        out
    }
}

/// Internal block state. `text` is a reusable `String` for O(1) append; `snapshot`
/// materializes `Arc<str>` at most once per revision change and caches it afterwards.
pub struct StreamBlock {
    pub id: u64,
    pub kind: BlockKind,
    text: String,
    revision: u64,
    open: bool,
    channel_id: Option<String>,
    line_index: IncrementalLineIndex,
    snapshot_cache: RefCell<Option<BlockSnapshot>>,
}

impl StreamBlock {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Explicit channel id when created via `push_channel_delta` or `append_stdout`.
    pub fn channel_id(&self) -> Option<&str> {
        self.channel_id.as_deref()
    }

    pub fn line_count(&self) -> usize {
        self.line_index.total_lines()
    }

    pub fn line_index(&self) -> &IncrementalLineIndex {
        &self.line_index
    }

    /// Cached snapshot: returns a cloned `Arc` pointer without copying string bytes
    /// whenever `revision` has not changed since the previous call.
    pub fn snapshot(&self) -> BlockSnapshot {
        if let Some(cached) = self.snapshot_cache.borrow().as_ref() {
            if cached.revision == self.revision {
                return cached.clone();
            }
        }
        let arc_text = {
            let guard = self.snapshot_cache.borrow();
            match guard.as_ref() {
                Some(prev) if prev.text.len() == self.text.len() => Arc::clone(&prev.text),
                _ => Arc::<str>::from(self.text.as_str()),
            }
        };
        let snap = BlockSnapshot {
            id: self.id,
            kind: self.kind,
            revision: self.revision,
            text: arc_text,
        };
        *self.snapshot_cache.borrow_mut() = Some(snap.clone());
        snap
    }

    fn append_str(&mut self, delta: &str) {
        self.text.push_str(delta);
        self.line_index.append(delta);
        self.revision = self.revision.saturating_add(1);
    }

    fn seal(&mut self) -> bool {
        if self.open {
            self.open = false;
            self.revision = self.revision.saturating_add(1);
            true
        } else {
            false
        }
    }
}

/// Key used internally to track at most one open block per streaming channel.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum TargetKey {
    Default(BlockKind),
    Named(String),
}

/// One delta event in a batch passed to `BlockStreamBuffer::apply_batch`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamDelta {
    pub kind: BlockKind,
    pub channel_id: Option<String>,
    pub delta: String,
}

impl StreamDelta {
    pub fn new(kind: BlockKind, delta: impl Into<String>) -> Self {
        Self {
            kind,
            channel_id: None,
            delta: delta.into(),
        }
    }

    pub fn for_channel(channel_id: &str, delta: impl Into<String>) -> Self {
        Self {
            kind: BlockKind::for_channel(channel_id),
            channel_id: Some(channel_id.to_string()),
            delta: delta.into(),
        }
    }

    pub fn for_typed_channel(channel_id: &str, kind: BlockKind, delta: impl Into<String>) -> Self {
        Self {
            kind,
            channel_id: Some(channel_id.to_string()),
            delta: delta.into(),
        }
    }

    fn key(&self) -> TargetKey {
        match &self.channel_id {
            Some(ch) => TargetKey::Named(ch.clone()),
            None => TargetKey::Default(self.kind),
        }
    }
}

/// Manages a session's ordered `Vec<StreamBlock>` sequence.
///
/// Block IDs are assigned sequentially from 1 with no gaps or removal, so lookup by
/// ID is O(1) array indexing. Sealed blocks are never mutated again.
pub struct BlockStreamBuffer {
    blocks: Vec<StreamBlock>,
    next_block_id: u64,
    default_open: [Option<usize>; 5],
    named_open: HashMap<String, usize>,
    stdout_open: HashMap<usize, usize>,
    last_active: Option<usize>,
    frame_revision: u64,
    total_deltas_applied: u64,
}

impl Default for BlockStreamBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockStreamBuffer {
    pub fn new() -> Self {
        Self {
            blocks: Vec::new(),
            next_block_id: 1,
            default_open: [None; 5],
            named_open: HashMap::new(),
            stdout_open: HashMap::new(),
            last_active: None,
            frame_revision: 0,
            total_deltas_applied: 0,
        }
    }

    pub fn blocks(&self) -> &[StreamBlock] {
        &self.blocks
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn frame_revision(&self) -> u64 {
        self.frame_revision
    }

    pub fn total_deltas_applied(&self) -> u64 {
        self.total_deltas_applied
    }

    /// O(1) lookup by stable block ID (IDs start at 1).
    pub fn block_by_id(&self, block_id: u64) -> Option<&StreamBlock> {
        if block_id == 0 {
            return None;
        }
        self.blocks
            .get((block_id - 1) as usize)
            .filter(|b| b.id == block_id)
    }

    /// O(1) cached snapshot lookup by stable block ID.
    pub fn snapshot(&self, block_id: u64) -> Option<BlockSnapshot> {
        self.block_by_id(block_id).map(StreamBlock::snapshot)
    }

    pub fn snapshot_at(&self, index: usize) -> Option<BlockSnapshot> {
        self.blocks.get(index).map(StreamBlock::snapshot)
    }

    /// Snapshots for all blocks. Unchanged blocks reuse their cached `Arc<str>`,
    /// so unchanged blocks cost only an `Arc` pointer clone, never a string copy.
    pub fn snapshots(&self) -> Vec<BlockSnapshot> {
        self.blocks.iter().map(StreamBlock::snapshot).collect()
    }

    /// Returns snapshots only for blocks whose `(id, revision)` changed relative to
    /// `known_revisions`, plus removes no entries. Use with a `HashMap` or slice map
    /// maintained by the UI view layer to avoid rebuilding committed views.
    pub fn changed_snapshots_since(
        &self,
        known_revisions: &HashMap<u64, u64>,
    ) -> Vec<BlockSnapshot> {
        self.blocks
            .iter()
            .filter(|b| known_revisions.get(&b.id).copied() != Some(b.revision))
            .map(StreamBlock::snapshot)
            .collect()
    }

    /// Appends a token delta to the default channel for `kind`.
    ///
    /// O(delta.len()): appends directly to the most recently active open block when
    /// it has the same `kind` and default channel; otherwise seals the previous
    /// default active block and starts a new block. Returns the block's new revision.
    /// Empty `delta` is a no-op that returns the current block revision (or 0).
    pub fn push_delta(&mut self, kind: BlockKind, delta: &str) -> u64 {
        if delta.is_empty() {
            return self.default_open[kind.index()]
                .and_then(|i| self.blocks.get(i))
                .map(|b| b.revision)
                .unwrap_or(0);
        }
        // Strict tail semantics: append only when the current last block is open and
        // has the same kind; otherwise seal the previous default open block and start
        // a fresh block at the end so visual order matches arrival order.
        let tail_match = self
            .blocks
            .last()
            .map(|b| b.open && b.kind == kind && b.channel_id.is_none())
            .unwrap_or(false);
        let idx = if tail_match {
            self.blocks.len() - 1
        } else {
            if let Some(prev) = self.default_open[kind.index()] {
                self.seal_block_index(prev);
            }
            if let Some(tail_idx) = self.blocks.len().checked_sub(1) {
                if self.blocks[tail_idx].open && self.blocks[tail_idx].channel_id.is_none() {
                    self.seal_block_index(tail_idx);
                }
            }
            self.new_block_index(kind, None)
        };
        self.blocks[idx].append_str(delta);
        self.default_open[kind.index()] = Some(idx);
        self.last_active = Some(idx);
        self.total_deltas_applied = self.total_deltas_applied.saturating_add(1);
        self.blocks[idx].revision
    }

    /// Appends a code-cell stdout chunk routed to a dedicated channel per
    /// `cell_index_hint`, so interleaved stdout from two cells never merges.
    /// Returns the target block's new revision.
    pub fn append_stdout(&mut self, cell_index_hint: usize, chunk: &str) -> u64 {
        if chunk.is_empty() {
            return self
                .stdout_open
                .get(&cell_index_hint)
                .and_then(|&ix| self.blocks.get(ix))
                .map(|b| b.revision)
                .unwrap_or(0);
        }
        let idx = match self.stdout_open.get(&cell_index_hint).copied() {
            Some(ix) if self.blocks[ix].open => ix,
            _ => {
                let ch = format!("cell_stdout:{}", cell_index_hint);
                let ix = self.new_block_index(BlockKind::CodeStdout, Some(ch.clone()));
                self.named_open.insert(ch, ix);
                self.stdout_open.insert(cell_index_hint, ix);
                ix
            }
        };
        self.blocks[idx].append_str(chunk);
        self.last_active = Some(idx);
        self.total_deltas_applied = self.total_deltas_applied.saturating_add(1);
        self.blocks[idx].revision
    }

    /// Appends to an explicit named channel (`thinking`, `text`, `cell_stdout`,
    /// `cell_code`, or namespaced IDs like `thinking:0`). Continuous deltas on the
    /// same `channel_id` stay in one open block even when other channels interleave.
    /// Returns the target block's new revision.
    pub fn push_channel_delta(&mut self, channel_id: &str, delta: &str) -> u64 {
        self.push_typed_channel_delta(channel_id, BlockKind::for_channel(channel_id), delta)
    }

    pub fn push_typed_channel_delta(
        &mut self,
        channel_id: &str,
        kind: BlockKind,
        delta: &str,
    ) -> u64 {
        if delta.is_empty() {
            return self
                .named_open
                .get(channel_id)
                .and_then(|&ix| self.blocks.get(ix))
                .map(|b| b.revision)
                .unwrap_or(0);
        }
        let idx = match self.named_open.get(channel_id).copied() {
            Some(ix) if self.blocks[ix].open && self.blocks[ix].kind == kind => ix,
            _ => {
                let ix = self.new_block_index(kind, Some(channel_id.to_string()));
                self.named_open.insert(channel_id.to_string(), ix);
                if channel_id == kind.channel_name() {
                    self.default_open[kind.index()] = Some(ix);
                }
                ix
            }
        };
        self.blocks[idx].append_str(delta);
        self.last_active = Some(idx);
        self.total_deltas_applied = self.total_deltas_applied.saturating_add(1);
        self.blocks[idx].revision
    }

    fn new_block_index(&mut self, kind: BlockKind, channel_id: Option<String>) -> usize {
        let id = self.next_block_id;
        self.next_block_id = self.next_block_id.saturating_add(1);
        let block = StreamBlock {
            id,
            kind,
            text: String::with_capacity(256),
            revision: 0,
            open: true,
            channel_id,
            line_index: IncrementalLineIndex::new(),
            snapshot_cache: RefCell::new(None),
        };
        self.blocks.push(block);
        self.blocks.len() - 1
    }

    fn seal_block_index(&mut self, idx: usize) {
        if idx >= self.blocks.len() {
            return;
        }
        if !self.blocks[idx].seal() {
            return;
        }
        for slot in &mut self.default_open {
            if *slot == Some(idx) {
                *slot = None;
            }
        }
        self.named_open.retain(|_, v| *v != idx);
        self.stdout_open.retain(|_, v| *v != idx);
        if self.last_active == Some(idx) {
            self.last_active = None;
        }
    }

    /// Seals the currently active open block. The next delta opens a fresh block.
    pub fn seal_current(&mut self) {
        if let Some(idx) = self.last_active.take() {
            self.seal_block_index(idx);
        } else if let Some(idx) = self.blocks.iter().rposition(|b| b.open) {
            self.seal_block_index(idx);
        }
    }

    pub fn seal_channel(&mut self, channel_id: &str) {
        if let Some(ix) = self.named_open.get(channel_id).copied() {
            self.seal_block_index(ix);
        }
    }

    /// Seals every open block (use on `AssistantMessageEnd` / `ClearStreaming`).
    pub fn seal_all(&mut self) {
        for idx in 0..self.blocks.len() {
            if self.blocks[idx].open {
                self.blocks[idx].open = false;
                self.blocks[idx].revision = self.blocks[idx].revision.saturating_add(1);
            }
        }
        self.default_open = [None; 5];
        self.named_open.clear();
        self.stdout_open.clear();
        self.last_active = None;
    }

    /// Applies a batch of deltas collected within one UI frame budget.
    ///
    /// Deltas are grouped by target (`Default(kind)` for `push_delta` semantics,
    /// `Named(channel_id)` for `push_channel_delta` semantics) preserving first-seen
    /// group order. Each group's payload is merged into one pre-sized `String` and
    /// appended with a single `push_str`, a single line-index scan, and at most one
    /// `revision` bump on that target's block. `frame_revision` bumps once if any
    /// non-empty delta was applied, and the new `frame_revision` is returned.
    pub fn apply_batch(&mut self, changes: &[StreamDelta]) -> u64 {
        if changes.is_empty() {
            return self.frame_revision;
        }
        struct Group {
            key: TargetKey,
            kind: BlockKind,
            merged: String,
        }
        let mut group_by_key: HashMap<TargetKey, usize> = HashMap::new();
        let mut meta: Vec<(TargetKey, BlockKind, usize)> = Vec::new();

        for ch in changes {
            if ch.delta.is_empty() {
                continue;
            }
            let k = ch.key();
            if let Some(&g) = group_by_key.get(&k) {
                meta[g].2 += ch.delta.len();
            } else {
                group_by_key.insert(k.clone(), meta.len());
                meta.push((k, ch.kind, ch.delta.len()));
            }
        }

        if meta.is_empty() {
            return self.frame_revision;
        }

        let mut groups: Vec<Group> = meta
            .into_iter()
            .map(|(key, kind, byte_len)| Group {
                key,
                kind,
                merged: String::with_capacity(byte_len),
            })
            .collect();

        for ch in changes {
            if ch.delta.is_empty() {
                continue;
            }
            if let Some(&g) = group_by_key.get(&ch.key()) {
                groups[g].merged.push_str(&ch.delta);
            }
        }

        for g in &groups {
            match &g.key {
                TargetKey::Default(kind) => {
                    // Channel-scoped batch semantics: keep appending to this kind's open
                    // block so one batch produces at most one revision bump per channel.
                    let existing = self.default_open[kind.index()]
                        .filter(|&ix| self.blocks[ix].open);
                    let ix = match existing {
                        Some(ix) => ix,
                        None => {
                            let new_ix = self.new_block_index(*kind, None);
                            self.default_open[kind.index()] = Some(new_ix);
                            new_ix
                        }
                    };
                    self.blocks[ix].append_str(&g.merged);
                    self.last_active = Some(ix);
                    self.total_deltas_applied = self.total_deltas_applied.saturating_add(1);
                }
                TargetKey::Named(ch) => {
                    self.push_typed_channel_delta(ch, g.kind, &g.merged);
                }
            }
        }

        self.frame_revision = self.frame_revision.saturating_add(1);
        self.frame_revision
    }
}

/// Frame-level coalescer: buffers network/token deltas arriving faster than the
/// display refresh rate, merging same-target payloads, then drains once per frame.
pub struct FrameCoalescer {
    order: Vec<u64>,
    pos_by_target: HashMap<u64, usize>,
    buffers: Vec<(u64, String)>,
    pending_bytes: usize,
    queued_events: u64,
}

impl Default for FrameCoalescer {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCoalescer {
    pub fn new() -> Self {
        Self {
            order: Vec::new(),
            pos_by_target: HashMap::new(),
            buffers: Vec::new(),
            pending_bytes: 0,
            queued_events: 0,
        }
    }

    pub fn enqueue(&mut self, target: u64, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.queued_events = self.queued_events.saturating_add(1);
        self.pending_bytes += delta.len();
        if let Some(&ix) = self.pos_by_target.get(&target) {
            self.buffers[ix].1.push_str(delta);
        } else {
            let ix = self.buffers.len();
            self.buffers.push((target, String::from(delta)));
            self.pos_by_target.insert(target, ix);
            self.order.push(target);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.buffers.is_empty()
    }

    pub fn target_count(&self) -> usize {
        self.buffers.len()
    }

    pub fn queued_events(&self) -> u64 {
        self.queued_events
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// Drains merged `(target, text)` entries in target first-seen order, clearing
    /// internal state so the next frame starts clean.
    pub fn drain_coalesced(&mut self) -> Vec<(u64, String)> {
        self.order.clear();
        self.pos_by_target.clear();
        self.pending_bytes = 0;
        self.queued_events = 0;
        std::mem::take(&mut self.buffers)
    }
}

/// Memoization slot keyed by `(block_id, content_revision)` for cached Markdown ASTs
/// or prebuilt GPUI view models. Same revision returns cached value with zero work.
pub struct RevisionCache<V> {
    block_id: u64,
    revision: u64,
    value: Option<V>,
}

impl<V> Default for RevisionCache<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> RevisionCache<V> {
    pub fn new() -> Self {
        Self {
            block_id: 0,
            revision: u64::MAX,
            value: None,
        }
    }

    pub fn get_or_compute(
        &mut self,
        block_id: u64,
        revision: u64,
        compute: impl FnOnce() -> V,
    ) -> &V {
        let hit = self.value.is_some()
            && self.block_id == block_id
            && self.revision == revision;
        if !hit {
            let v = compute();
            self.block_id = block_id;
            self.revision = revision;
            self.value = Some(v);
        }
        self.value.as_ref().expect("revision cache populated")
    }
}

/// Finds the byte offset where the trailing open Markdown block begins.
///
/// Scans lines tracking fenced code blocks (` ``` ` or `~~~`). A block boundary is
/// the start of a non-blank line immediately following a blank line (or file start)
/// while outside any fence. Everything before the returned offset forms closed
/// top-level blocks separated by a blank line and can be parsed once and cached;
/// only `markdown[offset..]` (the open paragraph / open fence / active tail) needs
/// re-parsing on the next frame.
pub fn open_block_offset(markdown: &str) -> usize {
    let mut fence: Option<(u8, usize)> = None;
    let mut prev_blank = true;
    let mut block_start = 0usize;
    let bytes = markdown.as_bytes();
    let mut pos = 0usize;

    while pos <= bytes.len() {
        let line_end = bytes[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| pos + rel)
            .unwrap_or(bytes.len());
        let raw_line = &bytes[pos..line_end];
        let line = if raw_line.last() == Some(&b'\r') {
            &raw_line[..raw_line.len() - 1]
        } else {
            raw_line
        };
        let trimmed_start = line.iter().position(|&b| b != b' ' && b != b'\t').unwrap_or(line.len());
        let indent = trimmed_start;
        let content = &line[trimmed_start..];
        let blank = content.is_empty();

        if let Some((fch, flen)) = fence {
            if indent <= 3 && content.len() >= flen && content[..flen].iter().all(|&b| b == fch) {
                // Closing fence line: may have trailing spaces only.
                if content[flen..].iter().all(|&b| b == b' ' || b == b'\t') {
                    fence = None;
                    prev_blank = false;
                } else {
                    prev_blank = blank;
                }
            } else {
                prev_blank = blank;
            }
        } else {
            if indent <= 3 && (content.starts_with(b"```") || content.starts_with(b"~~~")) {
                let fch = content[0];
                let flen = content.iter().take_while(|&&b| b == fch).count();
                let rest = &content[flen..];
                // Opening backtick fence cannot have backticks in info string.
                let is_open = fch == b'~' || !rest.contains(&b'`');
                if is_open {
                    if prev_blank {
                        block_start = pos;
                    }
                    fence = Some((fch, flen));
                    prev_blank = false;
                    if line_end == bytes.len() {
                        break;
                    }
                    pos = line_end + 1;
                    continue;
                }
            }
            if !blank && prev_blank {
                block_start = pos;
            }
            prev_blank = blank;
        }

        if line_end == bytes.len() {
            break;
        }
        pos = line_end + 1;
    }

    if prev_blank {
        // Input ends on blank line(s): everything is closed, nothing left open.
        return markdown.len();
    }
    block_start
}

/// Splits Markdown into `(committed_prefix, open_tail)` at a blank-line block boundary.
pub fn split_committed_tail(markdown: &str) -> (&str, &str) {
    let off = open_block_offset(markdown);
    (&markdown[..off], &markdown[off..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn sample_tokens() -> Vec<String> {
        let pieces = [
            "The ", "quick ", "brown ", "fox ", "jumps\n",
            "中文混排测试", "，增量", "渲染管线\n", "hello ", "world ",
            "paragraph ", "with ", "`code` ", "and **bold**\n\n",
            "```rust\n", "fn main() {\n", "    println!(\"hi\");\n", "}\n", "```\n\n",
            "尾块继续", "streaming ", "token", "!\n",
        ];
        (0..20_000)
            .map(|i| pieces[i % pieces.len()].to_string())
            .collect()
    }

    #[test]
    fn push_delta_coalesces_same_tail_and_seals_correctly() {
        let mut buf = BlockStreamBuffer::new();
        let r1 = buf.push_delta(BlockKind::Thinking, "think ");
        let r2 = buf.push_delta(BlockKind::Thinking, "more");
        assert!(r2 > r1);
        assert_eq!(buf.len(), 1);

        // Different kind opens a new block at tail; first block sealed.
        let rt1 = buf.push_delta(BlockKind::Text, "Answer ");
        assert_eq!(buf.len(), 2);
        assert!(!buf.blocks()[0].is_open());
        assert!(buf.blocks()[1].is_open());
        assert_eq!(buf.blocks()[1].text(), "Answer ");

        buf.seal_current();
        assert!(!buf.blocks()[1].is_open());
        buf.push_delta(BlockKind::Text, "New para");
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.blocks()[1].text(), "Answer ");
        assert_eq!(buf.blocks()[2].text(), "New para");
        assert_ne!(rt1, 0);
        assert_eq!(buf.block_by_id(1).unwrap().text(), "think more");
        assert!(buf.block_by_id(99).is_none());
    }

    #[test]
    fn snapshot_arc_cache_reuses_allocation_until_revision_changes() {
        let mut buf = BlockStreamBuffer::new();
        buf.push_delta(BlockKind::Text, "hello ");
        buf.push_delta(BlockKind::Text, "world");
        let id = buf.blocks()[0].id;
        let s1 = buf.snapshot(id).unwrap();
        let s2 = buf.snapshot(id).unwrap();
        assert!(Arc::ptr_eq(&s1.text, &s2.text), "unchanged revision must reuse Arc");
        assert!(s1.shares_allocation(&s2));
        assert_eq!(&*s1.text, "hello world");

        // Full snapshots also reuse Arc pointer for unchanged blocks.
        buf.push_delta(BlockKind::Thinking, "thinking...");
        let all_a = buf.snapshots();
        let all_b = buf.snapshots();
        assert!(Arc::ptr_eq(&all_a[0].text, &all_b[0].text));
        assert!(Arc::ptr_eq(&all_a[1].text, &all_b[1].text));
        assert_eq!(all_a[0].text, s1.text, "committed text untouched by new block");

        // Mutating block bumps revision -> new Arc allocation with updated content.
        buf.push_delta(BlockKind::Text, " and tail"); // sealed block is not open; opens new tail
        assert_eq!(buf.len(), 3);
        // Reopen block 1? Sealed blocks are immutable; mutate active block 3 then test revision:
        buf.push_delta(BlockKind::Text, "!");
        let s3 = buf.snapshot(buf.blocks()[2].id).unwrap();
        let s4 = buf.snapshot(buf.blocks()[2].id).unwrap();
        assert!(Arc::ptr_eq(&s3.text, &s4.text));
        assert!(!Arc::ptr_eq(&s1.text, &s3.text));
    }

    #[test]
    fn snapshot_arc_ptr_changes_on_new_delta_for_same_open_block() {
        let mut buf = BlockStreamBuffer::new();
        buf.push_delta(BlockKind::Text, "abc");
        let id = buf.blocks()[0].id;
        let s1 = buf.snapshot(id).unwrap();
        let s2 = buf.snapshot(id).unwrap();
        assert!(Arc::ptr_eq(&s1.text, &s2.text));
        buf.push_delta(BlockKind::Text, "def");
        let s3 = buf.snapshot(id).unwrap();
        assert!(!Arc::ptr_eq(&s1.text, &s3.text));
        assert_eq!(&*s3.text, "abcdef");
        let s4 = buf.snapshot(id).unwrap();
        assert!(Arc::ptr_eq(&s3.text, &s4.text));
    }

    #[test]
    fn interleaved_channels_and_stdout_never_cross_contaminate() {
        let mut buf = BlockStreamBuffer::new();
        buf.push_channel_delta("thinking:0", "T0-a");
        buf.push_channel_delta("text:1", "X1-a");
        buf.push_channel_delta("thinking:0", "T0-b");
        buf.append_stdout(0, "cell0 line1\n");
        buf.append_stdout(1, "cell1 out\n");
        buf.append_stdout(0, "cell0 line2\n");

        let t0 = buf.blocks().iter().find(|b| b.channel_id() == Some("thinking:0")).unwrap();
        let x1 = buf.blocks().iter().find(|b| b.channel_id() == Some("text:1")).unwrap();
        assert_eq!(t0.text(), "T0-aT0-b");
        assert_eq!(x1.text(), "X1-a");

        let stdouts: Vec<&StreamBlock> = buf
            .blocks()
            .iter()
            .filter(|b| b.kind == BlockKind::CodeStdout)
            .collect();
        assert_eq!(stdouts.len(), 2, "stdout from different cells must be separate blocks");
        assert!(stdouts.iter().any(|b| b.text() == "cell0 line1\ncell0 line2\n"));
        assert!(stdouts.iter().any(|b| b.text() == "cell1 out\n"));
    }

    #[test]
    fn incremental_line_index_matches_split_property_random_chunks() {
        // Deterministic pseudo-random generator (no external crate).
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u32 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 16) as u32
        };
        let alphabet = ['a', '中', '\n', '\r', '日', ' ', 'β', '\n'];
        let mut src = String::new();
        for _ in 0..12_000 {
            let ch = alphabet[(next_u32() as usize) % alphabet.len()];
            src.push(ch);
            if next_u32() % 5 == 0 {
                src.push('\n');
            }
        }
        let expected: Vec<&str> = src.split('\n').collect();

        // Feed in varying odd chunk sizes (splitting inside UTF-8 boundaries safely
        // only at char boundaries, since caller deltas are &str).
        let mut idx = IncrementalLineIndex::new();
        let mut byte_pos = 0usize;
        let char_indices: Vec<usize> = src.char_indices().map(|(i, _)| i).chain(std::iter::once(src.len())).collect();
        let mut ci = 0usize;
        while ci < char_indices.len() - 1 {
            let step = 1 + (next_u32() as usize) % 37;
            let next_ci = (ci + step).min(char_indices.len() - 1);
            let slice = &src[char_indices[ci]..char_indices[next_ci]];
            idx.append(slice);
            byte_pos += slice.len();
            ci = next_ci;
            assert_eq!(byte_pos, idx.byte_len());
            // Verify current prefix matches incremental split.
            let prefix = &src[..byte_pos];
            let exp_now: Vec<&str> = prefix.split('\n').collect();
            assert_eq!(idx.total_lines(), exp_now.len());
            assert_eq!(idx.text(), prefix);
        }
        assert_eq!(idx.text(), src);
        assert_eq!(idx.total_lines(), expected.len());
        for i in 0..idx.total_lines() {
            assert_eq!(idx.line(i).unwrap(), expected[i], "line {} mismatch", i);
            let (s, e) = idx.line_range(i);
            assert_eq!(&idx.text()[s..e], expected[i]);
            assert!(idx.text().is_char_boundary(s) && idx.text().is_char_boundary(e));
        }

        // Check visible window slice.
        let win = idx.visible_lines(100, 25);
        assert_eq!(win, expected[100..125]);
        assert!(idx.visible_lines(usize::MAX, 10).is_empty());
        assert!(idx.visible_lines(0, 0).is_empty());
    }

    #[test]
    fn ten_thousand_lines_streaming_and_full_block_boundaries() {
        let full: String = (0..10_000)
            .map(|i| format!("line {i} value {}\n", i * 7))
            .collect::<Vec<_>>()
            .concat();
        let mut inc = IncrementalLineIndex::with_capacity(full.len());
        let mut off = 0usize;
        let mut chunk_no = 0usize;
        while off < full.len() {
            // Variable chunk sizes not aligned to newline boundaries.
            let mut end = (off + 1 + (chunk_no * 37 % 211)).min(full.len());
            while !full.is_char_boundary(end) {
                end -= 1;
            }
            if end == off {
                end = (off + 1).min(full.len());
            }
            inc.append(&full[off..end]);
            off = end;
            chunk_no += 1;
        }
        let expected: Vec<&str> = full.split('\n').collect();
        assert_eq!(inc.total_lines(), expected.len());
        for (i, exp) in expected.iter().enumerate() {
            assert_eq!(inc.line(i), Some(*exp));
        }
    }

    #[test]
    fn apply_batch_coalesces_per_channel_with_single_revision_bump() {
        let mut buf = BlockStreamBuffer::new();
        buf.push_delta(BlockKind::Text, "start ");
        let rev_before = buf.blocks()[0].revision();
        let deltas = vec![
            StreamDelta::new(BlockKind::Text, "a"),
            StreamDelta::new(BlockKind::Thinking, "t1"),
            StreamDelta::new(BlockKind::Text, "b"),
            StreamDelta::new(BlockKind::Thinking, "t2"),
            StreamDelta::new(BlockKind::Text, "c"),
        ];
        let fr1 = buf.apply_batch(&deltas);
        assert_eq!(buf.frame_revision(), fr1);
        assert_eq!(buf.blocks()[0].text(), "start abc");
        assert_eq!(buf.blocks()[0].revision(), rev_before + 1, "one revision bump per batch per channel");
        assert_eq!(buf.blocks()[1].text(), "t1t2");
        assert_eq!(buf.blocks()[1].revision(), 1);
        assert_eq!(buf.blocks()[1].kind, BlockKind::Thinking);

        // Empty batch does not bump frame_revision.
        assert_eq!(buf.apply_batch(&[]), fr1);
        // Next batch on same open channel appends and bumps once more.
        buf.apply_batch(&[StreamDelta::new(BlockKind::Text, "d"), StreamDelta::new(BlockKind::Text, "e")]);
        assert_eq!(buf.blocks()[0].text(), "start abcde");
        assert_eq!(buf.blocks()[0].revision(), rev_before + 2);
    }

    #[test]
    fn frame_coalescer_merges_targets_and_drains_clean() {
        let mut fc = FrameCoalescer::new();
        for i in 0..500 {
            fc.enqueue(1, &format!("a{i} "));
            fc.enqueue(2, &format!("b{i} "));
        }
        assert_eq!(fc.queued_events(), 1000);
        assert_eq!(fc.target_count(), 2);
        assert!(fc.pending_bytes() > 0);
        let out = fc.drain_coalesced();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, 1);
        assert_eq!(out[1].0, 2);
        assert!(out[0].1.starts_with("a0 a1 a2 ") && out[0].1.ends_with("a499 "));
        assert!(fc.is_empty());
        assert_eq!(fc.pending_bytes(), 0);
        assert!(fc.drain_coalesced().is_empty());
    }

    #[test]
    fn revision_cache_skips_recompute_for_same_revision() {
        let mut cache = RevisionCache::new();
        let mut computes = 0u32;
        let v1 = cache.get_or_compute(7, 3, || {
            computes += 1;
            "parsed AST".to_string()
        });
        assert_eq!(v1, "parsed AST");
        let v2 = cache.get_or_compute(7, 3, || {
            computes += 1;
            "recomputed".to_string()
        });
        assert_eq!(v2, "parsed AST");
        assert_eq!(computes, 1);
        let v3 = cache.get_or_compute(7, 4, || {
            computes += 1;
            "v4".to_string()
        });
        assert_eq!(v3, "v4");
        assert_eq!(computes, 2);
    }

    #[test]
    fn open_block_boundary_respects_fences_and_paragraphs() {
        let md = "Para 1 closed.\n\nPara 2 closed too.\n\nActive paragraph still typing";
        let (committed, tail) = split_committed_tail(md);
        assert_eq!(committed, "Para 1 closed.\n\nPara 2 closed too.\n\n");
        assert_eq!(tail, "Active paragraph still typing");

        // Unclosed code fence swallows subsequent blank lines into the open block.
        let md2 = "Intro closed.\n\n```python\nx = 1\n\ny = 2";
        let (c2, t2) = split_committed_tail(md2);
        assert_eq!(c2, "Intro closed.\n\n");
        assert_eq!(t2, "```python\nx = 1\n\ny = 2");

        // Closed fence followed by blank line: tail is only after the fence block.
        let md3 = "Intro.\n\n```rust\nfn a() {}\n```\n\nTail text";
        let (c3, t3) = split_committed_tail(md3);
        assert_eq!(c3, "Intro.\n\n```rust\nfn a() {}\n```\n\n");
        assert_eq!(t3, "Tail text");

        // Tilde fence with CRLF line endings.
        let md4 = "First\r\n\r\n~~~\r\ncode\r\n~~~\r\n\r\nNext block";
        assert_eq!(open_block_offset(md4), md4.len() - "Next block".len());

        // Pure closed content ending in blank lines has nothing open.
        assert_eq!(open_block_offset("A\n\n"), 3);
        assert_eq!(open_block_offset(""), 0);
        assert_eq!(open_block_offset("Only"), 0);
    }

    #[test]
    fn changed_snapshots_only_return_dirty_blocks() {
        let mut buf = BlockStreamBuffer::new();
        buf.push_delta(BlockKind::Thinking, "done thinking");
        buf.seal_current();
        buf.push_delta(BlockKind::Text, "hello");
        let snaps = buf.snapshots();
        let mut known = HashMap::new();
        for s in &snaps {
            known.insert(s.id, s.revision);
        }
        assert!(buf.changed_snapshots_since(&known).is_empty());
        buf.push_delta(BlockKind::Text, " world");
        let dirty = buf.changed_snapshots_since(&known);
        assert_eq!(dirty.len(), 1);
        assert_eq!(&*dirty[0].text, "hello world");
        // First block snapshot still shares allocation with previous snapshot.
        assert!(snaps[0].shares_allocation(&buf.snapshot(snaps[0].id).unwrap()));
    }


    #[test]
    fn seal_bumps_revision_but_reuses_text_arc_and_updates_content_on_append() {
        let mut buf = BlockStreamBuffer::new();
        buf.push_delta(BlockKind::Text, "hello");
        let id = buf.blocks()[0].id;
        let s1 = buf.snapshot(id).unwrap();
        buf.seal_current();
        let s2 = buf.snapshot(id).unwrap();
        assert_ne!(s1.revision, s2.revision, "seal should bump revision");
        assert!(Arc::ptr_eq(&s1.text, &s2.text), "seal must reuse Arc bytes");
        buf.push_delta(BlockKind::Text, " world");
        let id2 = buf.blocks()[1].id;
        let a = buf.snapshot(id2).unwrap();
        buf.push_delta(BlockKind::Text, " more");
        let b = buf.snapshot(id2).unwrap();
        assert_eq!(&*b.text, " world more");
        assert!(!Arc::ptr_eq(&a.text, &b.text), "appended text must allocate fresh Arc");
    }

    #[test]
    fn bench_20000_token_deltas_under_20ms() {
        let tokens = sample_tokens();
        // Warm up allocator once outside timing? Measure cold buffer directly (stricter).
        let mut buf = BlockStreamBuffer::new();
        let t0 = Instant::now();
        for t in &tokens {
            buf.push_delta(BlockKind::Text, t);
        }
        let elapsed = t0.elapsed();
        let expected: String = tokens.concat();
        assert_eq!(buf.len(), 1);
        assert_eq!(buf.blocks()[0].text(), expected.as_str());
        assert_eq!(buf.blocks()[0].line_count(), expected.split('\n').count());
        let s1 = buf.snapshot(1).unwrap();
        let s2 = buf.snapshot(1).unwrap();
        assert!(Arc::ptr_eq(&s1.text, &s2.text));
        eprintln!(
            "20,000 push_delta elapsed: {:?} (limit {:?})",
            elapsed,
            Duration::from_millis(20)
        );
        assert!(
            elapsed < Duration::from_millis(20),
            "20,000 push_delta took {:?}, expected < 20ms",
            elapsed
        );
    }
}
