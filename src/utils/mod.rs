//! Utils module

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub mod automation_lock;
pub mod coordination;
pub mod net_diag;
pub mod office;
pub mod proxy;
pub mod xlsx;
pub mod xlsx_write;

/// Truncate text to specified character count, add truncation marker
pub fn truncate_output(text: &str, max_chars: usize) -> String {
    if text.chars().count() > max_chars {
        format!(
            "{}...\n[output truncated, {} characters total]",
            text.chars().take(max_chars).collect::<String>(),
            text.chars().count(),
        )
    } else {
        text.to_string()
    }
}

/// Smart truncation: Read/Grep use 60000 + head-tail preservation, others use simple tail truncation.
/// Head-tail keeps 60% head + 40% tail so LLM doesn't miss bottom-of-file logic.
/// 60000 chars ≈ 15000 tokens, matches Read's enlarged 5000-line cap so big files
/// (previously truncated mid-body) now reach the model coherently.
/// task_dispatch 豁免：Exec 报告是给 Leader 的核心交付物，截断等于砍掉工作成果。
pub fn truncate_tool_output(text: &str, max_chars: usize, tool_name: &str) -> String {
    // These producers return bounded candidate pages or one selected locator.
    // Cutting their JSON breaks observation tokens, page cursors and recovery
    // statuses. Preserve valid structured results across every agent loop.
    if matches!(
        tool_name,
        "desktop_semantic_observe"
            | "desktop_semantic_candidate"
            | "desktop_semantic_execute"
            | "desktop_semantic_action"
            | "desktop_agent_step"
            | "desktop_targets_list"
            | "desktop_target_bind"
    ) && serde_json::from_str::<serde_json::Value>(text).is_ok()
    {
        return text.to_owned();
    }
    if tool_name == "task_dispatch" {
        return text.to_string();
    }
    let is_reader = tool_name == "Read" || tool_name == "Grep";
    // web_* 专用档：web_extract 默认抓取 30000（web.rs），截断上限必须高于它，
    // 否则抓取成本已付、模型却只看到头部 8000（原 8000 档，利用率 26.7%），
    // 正文中后段被静默丢弃。取 32000 覆盖默认抓取量，仅用户显式调大
    // max_chars（上限 50000）或超长页才触发截断。
    let is_web = tool_name.starts_with("web_");
    let limit = if is_reader {
        60000
    } else if is_web {
        32000
    } else {
        max_chars
    };

    if text.chars().count() <= limit {
        return text.to_string();
    }

    // Read/Grep 与 web_* 都走头尾保留——单次返回的连续内容（源码/正文）
    // 丢尾部等于丢结论。站内导航、文末结论、代码收尾都在尾部。
    if is_reader || is_web {
        let head_chars = (limit as f64 * 0.6) as usize;
        let tail_chars = (limit as f64 * 0.4) as usize;
        let head: String = text.chars().take(head_chars).collect();
        let tail: String = text
            .chars()
            .rev()
            .take(tail_chars)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let skipped = text.chars().count() - head_chars - tail_chars;
        format!(
            "{}\n\n[中间 {} 字符已截断，原始长度 {} 字符]\n\n{}",
            head,
            skipped,
            text.chars().count(),
            tail
        )
    } else {
        format!(
            "{}...\n[输出已截断，原始长度 {} 字符]",
            text.chars().take(limit).collect::<String>(),
            text.chars().count(),
        )
    }
}

/// Round a byte index down to the nearest valid UTF-8 character boundary.
///
/// When truncating a `&str` via raw byte slicing (e.g. `&s[start..]`), the
/// start index must fall on a char boundary — slicing in the middle of a
/// multi-byte character (CJK, emoji, etc.) will panic.
#[inline]
pub fn floor_char_boundary(s: &str, mut index: usize) -> usize {
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Remove XML/HTML tags that commonly leak from LLM output:
/// - `<think>...</think>` reasoning blocks (MiniMax/DeepSeek)
/// - `<invoke>...</invoke>` / `<parameter>...</parameter>` (tool-call XML format embedded in text)
///
/// Handles cross-chunk splits: matches `<think` (with or without `>`) and strips
/// everything until `</think>`. When no closing tag is found, strips from `<think`
/// to end of text — this is correct for the accumulated text at MessageStop where
/// `</think>` may have been removed by per-chunk stripping.
pub fn strip_think_tags(text: &str) -> String {
    strip_xml_block(text, "<think", "</think>")
}

/// Built-in XML tool-call tag names (without `<>`) that leak from MiniMax /
/// fine-tuned models into `content` text. Providers may declare extra tags via
/// their `quirks().content_tool_tags`; the runtime always passes the union of
/// these and the built-ins to the text cleaner.
pub const BUILTIN_TOOL_TAGS: &[&str] = &["invoke", "command", "parameter", "tool_call"];

/// Strip tool-call XML blocks from text.
///
/// Removes `<invoke>...</invoke>`, `<command>...</command>`,
/// `<parameter>...</parameter>`, and `<tool_call>...</tool_call>` blocks
/// entirely (open tag + content + close tag). These leak from MiniMax /
/// fine-tuned models that embed tool calls as XML in text content.
///
/// Pass additional tag names in `extra_tags` for provider-specific formats.
pub fn strip_tool_xml_tags_with_extra(text: &str, extra_tags: &[&str]) -> String {
    let mut filter = ToolXmlFilter::default();
    let mut result = filter.push(text, extra_tags);
    result.push_str(&filter.finish(extra_tags));
    result
}

/// Backward-compatible wrapper — strips built-in tags only.
pub fn strip_tool_xml_tags(text: &str) -> String {
    strip_tool_xml_tags_with_extra(text, &[])
}

/// Stateful filter for tool-call XML leaked into streamed content.
///
/// Provider output may use tag names with a per-call suffix, for example
/// `tool_call_<id>`. The suffix is part of the tag name, so both opening and
/// closing tags must be matched as a family rather than as one fixed string.
/// Keeping the active tag across chunks also prevents mid-block chunks from
/// being emitted as ordinary assistant text.
#[derive(Default)]
pub struct ToolXmlFilter {
    active: Option<String>,
    pending: String,
}

impl ToolXmlFilter {
    /// Feed one text chunk and return only visible content.
    pub fn push(&mut self, text: &str, extra_tags: &[&str]) -> String {
        let mut buf = std::mem::take(&mut self.pending);
        buf.push_str(text);
        let mut out = String::new();
        let mut pos = 0usize;

        while pos < buf.len() {
            let Some(relative) = buf[pos..].find('<') else {
                if self.active.is_none() {
                    out.push_str(&buf[pos..]);
                }
                pos = buf.len();
                break;
            };
            let start = pos + relative;
            if self.active.is_none() {
                out.push_str(&buf[pos..start]);
            }

            let tail = &buf[start..];
            if let Some((closing, tag, len)) = parse_tool_tag(tail, extra_tags) {
                match (&self.active, closing) {
                    (None, false) => {
                        self.active = Some(tag);
                        pos = start + len;
                        continue;
                    }
                    (Some(active), true) if active == &tag => {
                        self.active = None;
                        pos = start + len;
                        continue;
                    }
                    (None, true) => {
                        // Orphaned closing tag: drop it just like the legacy cleaner.
                        pos = start + len;
                        continue;
                    }
                    _ => {}
                }
            }

            let plausible_prefix = match &self.active {
                None => could_be_tool_tag_prefix(tail, extra_tags, false, None),
                Some(active) => could_be_tool_tag_prefix(tail, extra_tags, true, Some(active)),
            };
            if plausible_prefix {
                pos = start;
                break;
            }

            if self.active.is_none() {
                out.push('<');
            }
            pos = start + 1;
        }

        self.pending = buf[pos..].to_string();
        out
    }

    /// Finish one LLM attempt. A truncated tool block is discarded; a buffered
    /// non-tag fragment is returned so ordinary prose is not lost.
    pub fn finish(&mut self, extra_tags: &[&str]) -> String {
        let pending = std::mem::take(&mut self.pending);
        self.active = None;
        if could_be_tool_tag_prefix(&pending, extra_tags, false, None) {
            String::new()
        } else {
            pending
        }
    }
}

fn is_tool_tag_suffix_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.')
}

/// Parse a complete known tag at the start of `text`.
/// Returns `(is_closing, base_tag_name, consumed_bytes)`.
fn parse_tool_tag(text: &str, extra_tags: &[&str]) -> Option<(bool, String, usize)> {
    let body = text.strip_prefix('<')?;
    let closing = body.starts_with('/');
    let body = if closing { &body[1..] } else { body };

    for base in BUILTIN_TOOL_TAGS.iter().chain(extra_tags.iter()) {
        let Some(rest) = body.strip_prefix(*base) else {
            continue;
        };
        let Some(gt) = rest.find('>') else {
            continue;
        };
        let suffix = rest[..gt].trim_end();
        if suffix.is_empty() || suffix.chars().all(is_tool_tag_suffix_char) {
            return Some((
                closing,
                (*base).to_string(),
                1 + usize::from(closing) + base.len() + gt + 1,
            ));
        }
    }
    None
}

/// Whether `text` is an incomplete prefix of a recognized tag. Used to hold
/// chunk-boundary fragments such as a split opening tag or closing tag.
fn could_be_tool_tag_prefix(
    text: &str,
    extra_tags: &[&str],
    closing_only: bool,
    active: Option<&str>,
) -> bool {
    let Some(body) = text.strip_prefix('<') else {
        return false;
    };
    let closing = body.starts_with('/');
    if closing_only && !closing {
        return false;
    }
    let body = if closing { &body[1..] } else { body };

    for base in BUILTIN_TOOL_TAGS.iter().chain(extra_tags.iter()) {
        if active.is_some_and(|active| active != *base) {
            continue;
        }
        if base.starts_with(body) {
            return true;
        }
        if let Some(suffix) = body.strip_prefix(*base) {
            if suffix.trim_end().chars().all(is_tool_tag_suffix_char) {
                return true;
            }
        }
    }
    false
}

/// Search `haystack` for `close_tag`, accepting optional whitespace
/// before the trailing `>`. Returns `(pos, matched_len)` where `matched_len`
/// accounts for any whitespace consumed.
///
/// Example: searching `</think>` in `"...</think >..."` returns the position
/// of `</think` with `matched_len = 9` (`</think >`).
pub(crate) fn close_tag_search(haystack: &str, close_tag: &str) -> Option<(usize, usize)> {
    // close_tag is e.g. "</think>", we search for the base "</think"
    let base = close_tag.trim_end_matches('>');
    let pos = haystack.find(base)?;
    // After base, skip optional whitespace and expect '>'
    let after = &haystack[pos + base.len()..];
    let ws_end = after
        .char_indices()
        .take_while(|(_, c)| c.is_whitespace())
        .last()
        .map(|(i, _)| i + 1)
        .unwrap_or(0);
    if after[ws_end..].starts_with('>') {
        Some((pos, base.len() + ws_end + 1))
    } else {
        None
    }
}

/// Search `haystack` for the next real `<think` open tag.
///
/// ⚠️ 与入口处防护一致：仅当 `<think` 后紧跟 `>`（或空白 + `>`）才视为
/// think 标签。正文中讨论标签字面量（如 "剥离 <think 标签"）不以 `>` 结尾，
/// 必须跳过——否则嵌套栈会把后续所有内容误吞进 reasoning，正文被截断。
///
/// Returns `(pos, matched_len)` where `matched_len` accounts for the trailing
/// `>` if present (or the leading whitespace consumed before `>`).
fn find_think_open(haystack: &str) -> Option<(usize, usize)> {
    let mut search_from = 0;
    while let Some(pos) = haystack[search_from..].find("<think") {
        let abs = search_from + pos;
        let after_open = &haystack[abs + 6..]; // skip "<think"
        let looks_like_tag = after_open.starts_with('>')
            || (after_open
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(false)
                && after_open.trim_start().starts_with('>'));
        if looks_like_tag {
            // 找到真正标签：len 包含 `>`（或 空白+`>`）
            let after_trimmed = after_open.trim_start();
            let len = if after_open.starts_with('>') {
                7
            } else {
                6 + (after_open.len() - after_trimmed.len()) + 1
            };
            return Some((abs, len));
        }
        // 字面量（如 "剥离 <think 标签"）：跳过 "<think"，继续向后找真标签
        search_from = abs + 6;
    }
    None
}

/// Final sanitisation pass: remove residual tag fragments that survive
/// the main extraction/strip loop. Handles full orphaned close tags and
/// cross-chunk partial fragments like `</think` or `</invoke`.
pub fn clean_think_remnants(text: &str) -> String {
    let mut result = text.replace("</think>", "");
    // Close tags with spurious whitespace (e.g. </think >)
    result = result.replace("</think >", "");
    result = result.replace("</invoke>", "");
    result = result.replace("</parameter>", "");
    // Cross-chunk fragments: partial close tags missing '>'
    result = result.replace("</think", "");
    result = result.replace("</invoke", "");
    result = result.replace("</parameter", "");
    result
}

/// Final sanitisation pass over an arbitrary tag set: removes residual
/// orphaned/truncated close-tag fragments that survive the main
/// extract/strip loops, so they never reach session storage or the frontend.
///
/// The tag set is `think` + [`BUILTIN_TOOL_TAGS`] + `extra_tags` (provider
/// declared). For each tag it removes the three shapes handled by
/// [`clean_think_remnants`]:
/// - complete close tag: `</x>`
/// - close tag with spurious whitespace before `>`: `</x >`
/// - cross-chunk truncated fragment missing `>`: `</x`
///
/// Semantics mirror `clean_think_remnants`: plain `replace`, no boundary
/// folding and no lookahead — safe to run on any text.
pub fn clean_tag_remnants(text: &str, extra_tags: &[&str]) -> String {
    let mut result = text.to_string();
    for tag in std::iter::once("think")
        .chain(BUILTIN_TOOL_TAGS.iter().copied())
        .chain(extra_tags.iter().copied())
    {
        let full = format!("</{}>", tag);
        let spaced = format!("</{} >", tag);
        let partial = format!("</{}", tag);
        result = result.replace(&full, "");
        result = result.replace(&spaced, "");
        result = result.replace(&partial, "");
    }
    result
}

/// Strip a paired XML block (open → close), handling the case where the
/// open tag may or may not include a trailing `>`.
fn strip_xml_block(text: &str, open_tag: &str, close_tag: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut remaining = text;

    while let Some(start) = remaining.find(open_tag) {
        // Keep text before the open tag
        result.push_str(&remaining[..start]);

        // Skip past the open tag
        let after_open = &remaining[start + open_tag.len()..];

        // If the tag has a trailing `>` (e.g. <think> vs <think), skip it
        let after_tag = after_open.strip_prefix('>').unwrap_or(after_open);

        // Find matching close tag (with optional whitespace before '>')
        match close_tag_search(after_tag, close_tag) {
            Some((end, close_len)) => {
                // Strip everything between open and close tags
                remaining = &after_tag[end + close_len..];
            }
            None => {
                // No matching close tag — strip from open tag to end.
                // This is correct for:
                // 1. <think> without </think> in accumulated text (orphaned by per-chunk strip)
                // 2. <think (no >) at chunk boundary — strip the partial tag
                remaining = "";
            }
        }
    }
    result.push_str(remaining);

    clean_think_remnants(&result)
}

/// Extract `<think>...</think>` reasoning blocks from text.
///
/// Returns `(clean_text, reasoning_text)` where:
/// - `clean_text`: text with think blocks removed (and orphaned close tags stripped)
/// - `reasoning_text`: concatenated content from all think blocks
///
/// This is the canonical function for parsing think blocks from accumulated
/// text at MessageStop/Cancelled in `process_events`.
pub fn extract_think_blocks(text: &str) -> (String, String) {
    let mut clean = String::with_capacity(text.len());
    let mut reasoning = String::new();
    let mut remaining = text;

    while let Some(start) = remaining.find("<think") {
        // ⚠️ 仅当 `<think` 后紧跟 `>`（或空白 + `>`）才视为 think 标签。
        // 正文中讨论标签本身的字面量（如 "剥离 <think 标签"）不以 `>` 结尾，
        // 必须跳过，否则会把后续所有内容误吞进 reasoning，导致消息截断。
        let after_open = &remaining[start + 6..]; // skip "<think"
        let looks_like_tag = after_open.starts_with('>')
            || after_open
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(false)
                && {
                    let after_ws = after_open.trim_start();
                    after_ws.starts_with('>')
                };
        if !looks_like_tag {
            // 字面量讨论（不是标签）：保留 `<think` 原文，继续向后查找真正的标签
            clean.push_str(&remaining[..start + 6]);
            remaining = &remaining[start + 6..];
            continue;
        }
        clean.push_str(&remaining[..start]);
        let after_tag = after_open.strip_prefix('>').unwrap_or(after_open);

        // Use stack-based matching to find the correct closing tag.
        // This handles nested <think references inside reasoning content
        // (e.g. when the model discusses "<think>" as part of its analysis).
        let mut depth: u32 = 1;
        let mut search_pos = 0;
        let end: Option<(usize, usize)> = loop {
            // Find next "<think" open (real tag only — literal "<think 标签" skipped)
            let next_open = find_think_open(&after_tag[search_pos..]);

            // Find next "</think>" (close with optional whitespace before '>')
            let next_close = close_tag_search(&after_tag[search_pos..], "</think>");

            match (next_open, next_close) {
                (Some((o, open_len)), Some((c, _))) if o < c => {
                    depth += 1;
                    search_pos += o + open_len;
                }
                (_, Some((c, close_len))) => {
                    depth -= 1;
                    if depth == 0 {
                        break Some((search_pos + c, close_len));
                    }
                    search_pos += c + close_len;
                }
                (Some(_), None) => {
                    // Unclosed nested <think — treat as reasoning
                    break None;
                }
                (None, None) => {
                    break None;
                }
            }
        };
        match end {
            Some((end, close_len)) => {
                reasoning.push_str(&after_tag[..end]);
                let right = &after_tag[end + close_len..];
                if right.is_empty() {
                    // 块在末尾：保留左侧原样（含尾随空白）
                    remaining = right;
                } else if clean.is_empty() {
                    // 块在开头：去掉右侧前导空白（" Done" → "Done"）
                    remaining = right.trim_start();
                } else if clean.ends_with(char::is_whitespace)
                    && right.starts_with(char::is_whitespace)
                {
                    // 双侧空白边界：折叠为单个空格（"Before  x" → "Before x"）
                    let collapsed = clean.trim_end().to_string();
                    clean = collapsed;
                    clean.push(' ');
                    remaining = right.trim_start();
                } else {
                    remaining = right;
                }
            }
            None => {
                // No matching closing tag — treat everything from <think onward as reasoning.
                // This handles: interrupted streaming, chunk-boundary splits where
                // </think> was processed in a previous chunk.
                reasoning.push_str(after_tag);
                remaining = "";
            }
        }
    }

    // Append any remaining text (after last </think> or if no <think found)
    clean.push_str(remaining);

    let clean = clean_think_remnants_folded(&clean);
    // 嵌套场景下 reasoning 含内层标签标记（内容保留、标记剥离）
    let reasoning = clean_think_remnants(&reasoning);
    (clean, reasoning)
}

/// `extract_think_blocks` 专用的残余清理：与 `clean_think_remnants` 相同的
/// 残余标签集合（think/invoke/parameter 完整 + 截断片段），但移除时折叠
/// 边界空白并修剪首尾——被移除的跨 chunk 残余标签处文本应自然衔接。
///
/// 流式路径（agent/common.rs）继续使用 `clean_think_remnants`，不做折叠，
/// 避免吃掉合法的流式空白。
fn clean_think_remnants_folded(text: &str) -> String {
    const FULL_TAGS: &[&str] = &["</think>", "</invoke>", "</parameter>"];
    const PARTIALS: &[&str] = &["</think", "</invoke", "</parameter"];

    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        // 最近的完整闭合标签（允许 '>' 前有空白，借 close_tag_search 处理）
        let full_hit = FULL_TAGS
            .iter()
            .filter_map(|t| close_tag_search(rest, t))
            .min_by_key(|(pos, _)| *pos);
        // 最近的截断片段（缺 '>'）
        let partial_hit = PARTIALS
            .iter()
            .filter_map(|p| rest.find(p).map(|pos| (pos, p.len())))
            .min_by_key(|(pos, _)| *pos);

        // 同位置时优先完整标签（"</think >" 应整体消费，而非只消费 "</think"）
        let hit = match (full_hit, partial_hit) {
            (Some(f), Some(p)) => Some(if f.0 <= p.0 { f } else { p }),
            (Some(f), None) => Some(f),
            (None, Some(p)) => Some(p),
            (None, None) => None,
        };

        let Some((pos, len)) = hit else { break };
        result.push_str(&rest[..pos]);
        let right = &rest[pos + len..];
        if right.is_empty() {
            // 残余在末尾：去掉左侧尾随空白
            let trimmed = result.trim_end().to_string();
            result = trimmed;
            rest = "";
        } else if result.is_empty() {
            // 残余在开头：去掉右侧前导空白
            rest = right.trim_start();
        } else if result.ends_with(char::is_whitespace) && right.starts_with(char::is_whitespace) {
            // 双侧空白边界：折叠为单个空格
            let trimmed = result.trim_end().to_string();
            result = trimmed;
            result.push(' ');
            rest = right.trim_start();
        } else {
            rest = right;
        }
    }
    result.push_str(rest);
    result
}

/// Convert a base64 image data URL to a PNG base64 data URL.
///
/// LLM APIs (MiniMax, etc.) reject `image/bmp`. This function decodes the BMP,
/// re-encodes as PNG, and returns a `data:image/png;base64,...` URL.
///
/// Screenshot tools now emit PNG directly, so the common case short-circuits:
/// a PNG data URL is returned as-is (no decode/re-encode round trip).
pub fn convert_bmp_data_url_to_png(data_url: &str) -> Result<String, String> {
    if data_url.starts_with("data:image/png") {
        return Ok(data_url.to_string());
    }
    let b64 = data_url
        .split(',')
        .nth(1)
        .ok_or_else(|| "invalid data URL format".to_string())?;
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("base64 decode failed: {e}"))?;
    let img = image::load_from_memory(&decoded).map_err(|e| format!("image decode failed: {e}"))?;
    let mut png_buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png_buf, image::ImageFormat::Png)
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(png_buf.into_inner());
    Ok(format!("data:image/png;base64,{}", png_b64))
}

/// Process a streaming text delta chunk, routing `<think>...</think>` content to
/// reasoning (execution-panel timeline with `is_thinking: true`) and non-think
/// text to the chat bubble.
///
/// Uses `AtomicU32` to track think-block nesting depth across streaming chunks.
/// Emits thinking content delta-by-delta in real-time — no buffering.
/// Depth tracking prevents premature close when LLM discusses `` tags.
/// The frontend timeline appends same-kind entries, so each thinking chunk
/// extends the previous one naturally. Orphaned tag fragments (e.g. `</thin`
/// at chunk boundaries) are cosmetic only — `extract_think_blocks` handles
/// the final accumulated text for memory / session storage.
///
/// Returns `(reasoning_to_emit, text_to_emit)` — both owned `String`s.
/// - `reasoning_to_emit`: thinking chunk to stream immediately (Some for each delta)
/// - `text_to_emit`: non-think text; caller emits both in order (reasoning first)
///
/// `extra_tags` are provider-declared tool XML tag names (from
/// `quirks().content_tool_tags`); every non-think text path is cleaned with the
/// union of the built-in set and `extra_tags`.
pub fn process_text_delta(
    text: &str,
    think_depth: &std::sync::atomic::AtomicU32,
    extra_tags: &[&str],
) -> (Option<String>, String) {
    process_text_delta_impl(text, think_depth, extra_tags, None)
}

/// Stateful variant used by live streaming. Unlike the stateless compatibility
/// wrapper, this retains tool-XML state across chunks.
pub fn process_text_delta_with_tool_state(
    text: &str,
    think_depth: &std::sync::atomic::AtomicU32,
    tool_filter: &mut ToolXmlFilter,
    extra_tags: &[&str],
) -> (Option<String>, String) {
    process_text_delta_impl(text, think_depth, extra_tags, Some(tool_filter))
}

fn clean_tool_content(
    text: &str,
    extra_tags: &[&str],
    tool_filter: Option<&mut ToolXmlFilter>,
) -> String {
    match tool_filter {
        Some(filter) => filter.push(text, extra_tags),
        None => strip_tool_xml_tags_with_extra(text, extra_tags),
    }
}

fn process_text_delta_impl(
    text: &str,
    think_depth: &std::sync::atomic::AtomicU32,
    extra_tags: &[&str],
    mut tool_filter: Option<&mut ToolXmlFilter>,
) -> (Option<String>, String) {
    use std::sync::atomic::Ordering;

    let depth = think_depth.load(Ordering::SeqCst);

    if depth > 0 {
        // ── Inside think block(s) — scan for tags with depth tracking ──
        let (reasoning, remaining, new_depth) = scan_think_with_depth(text, depth);
        think_depth.store(new_depth, Ordering::SeqCst);
        let text_out = if new_depth == 0 {
            clean_tool_content(&remaining, extra_tags, tool_filter.as_deref_mut())
        } else {
            String::new()
        };
        (reasoning, text_out)
    } else {
        // ── Not in a think block — look for opening `<think` tag ──
        match text.find("<think") {
            Some(start) => {
                let before = &text[..start];
                let after = &text[start + 6..];
                // ⚠️ 仅当 `<think` 后紧跟 `>`（或空白 + `>`）才视为 think 标签。
                // 正文中讨论标签字面量（如 "剥离 <think 标签"）不以 `>` 结尾——
                // 若误判为标签会把后续所有内容吞进 thinking，消息被截断。
                let looks_like_tag = after.starts_with('>')
                    || (after
                        .chars()
                        .next()
                        .map(|c| c.is_whitespace())
                        .unwrap_or(false)
                        && after.trim_start().starts_with('>'));
                if !looks_like_tag {
                    // 字面量讨论（如 "剥离 <think 标签"）：不是 think 标签，
                    // 整块按普通文本输出，绝不在 start 处截断。
                    return (
                        None,
                        clean_tool_content(text, extra_tags, tool_filter.as_deref_mut()),
                    );
                }
                let after = after.strip_prefix('>').unwrap_or(after);

                // Process from here as if inside think (depth = 1)
                let (reasoning, remaining, new_depth) = scan_think_with_depth(after, 1);
                think_depth.store(new_depth, Ordering::SeqCst);
                let text_out = if new_depth == 0 {
                    // think 块在本 chunk 内完整闭合：折叠 before 尾部与 remaining 头部的
                    // 边界空白（与 extract_think_blocks 的折叠语义一致），避免
                    // "正文\n\n\n\n后续" 式多余空白泄漏进消息气泡。
                    clean_tool_content(
                        &fold_boundary_whitespace(before, &remaining),
                        extra_tags,
                        tool_filter.as_deref_mut(),
                    )
                } else {
                    clean_tool_content(before, extra_tags, tool_filter.as_deref_mut())
                };
                (reasoning, text_out)
            }
            None => (
                None,
                clean_tool_content(text, extra_tags, tool_filter.as_deref_mut()),
            ),
        }
    }
}

/// 折叠 think 块边界空白：before 尾部与 remaining 头部都含空白时折叠为单个空格，
/// 与 `extract_think_blocks` 的折叠语义一致（"Before  x" → "Before x"）。
fn fold_boundary_whitespace(before: &str, remaining: &str) -> String {
    if before.is_empty() {
        return remaining.trim_start().to_string();
    }
    if remaining.is_empty() {
        return before.trim_end().to_string();
    }
    let before_ends_ws = before
        .chars()
        .last()
        .map(|c| c.is_whitespace())
        .unwrap_or(false);
    let remaining_starts_ws = remaining
        .chars()
        .next()
        .map(|c| c.is_whitespace())
        .unwrap_or(false);
    if before_ends_ws && remaining_starts_ws {
        let mut out = before.trim_end().to_string();
        out.push(' ');
        out.push_str(remaining.trim_start());
        out
    } else {
        format!("{}{}", before, remaining)
    }
}

/// Scan text for `` close tags, tracking nesting depth.
/// Mimics `extract_think_blocks` stack logic — when both open and close
/// tags exist, processes the earlier one first. This prevents premature
/// close when LLM discusses `` within thinking content.
///
/// Returns (thinking_to_emit, remaining_text, final_depth).
fn scan_think_with_depth(text: &str, mut depth: u32) -> (Option<String>, String, u32) {
    let mut thinking = String::new();
    let mut search_pos = 0usize;

    while search_pos < text.len() && depth > 0 {
        let slice = &text[search_pos..];

        // Find next opening tag: `<think` (real tag only — literal "<think 标签" skipped)
        let next_open = find_think_open(slice);

        // Find next closing tag: `</think>` (supports whitespace before `>`)
        let next_close = close_tag_search(slice, "</think>");

        match (next_open, next_close) {
            (Some((o, open_len)), Some((c, _clen))) if o < c => {
                // Open comes first → depth++
                thinking.push_str(&slice[..o + open_len]);
                depth += 1;
                search_pos += o + open_len;
            }
            (_, Some((c, clen))) => {
                // Close comes first (or only close) → depth--
                thinking.push_str(&slice[..c]);
                depth -= 1;
                if depth == 0 {
                    let remaining = text[search_pos + c + clen..].to_string();
                    let reasoning = if thinking.is_empty() {
                        None
                    } else {
                        Some(thinking)
                    };
                    return (reasoning, remaining, 0);
                }
                search_pos += c + clen;
            }
            (Some((o, open_len)), None) => {
                // Only open tag, no close → everything is thinking
                thinking.push_str(&slice[..o]);
                depth += 1;
                thinking.push_str(&slice[o + open_len..]);
                search_pos = text.len();
            }
            (None, None) => {
                // No tags at all → everything is thinking
                thinking.push_str(slice);
                search_pos = text.len();
            }
        }
    }

    let remaining = if search_pos < text.len() {
        text[search_pos..].to_string()
    } else {
        String::new()
    };
    let reasoning = if thinking.is_empty() {
        None
    } else {
        Some(thinking)
    };
    (reasoning, remaining, depth)
}

/// Resolve the Nuphus project root directory using a 4-level fallback strategy.
///
/// 1. `CARGO_MANIFEST_DIR` env var (set by cargo at compile time) — probe upward for Cargo.toml
/// 2. `current_exe` parent — probe upward for Cargo.toml
/// 3. `current_dir` — probe upward for Cargo.toml
/// 4. Fallback: from cwd probe upward for `.git` or `README.md`
///
/// Falls back to `current_dir` if nothing matches.
pub fn resolve_project_root() -> PathBuf {
    // 1. CARGO_MANIFEST_DIR: 编译时可用，向上探测找 Cargo.toml
    if let Ok(dir) = std::env::var("CARGO_MANIFEST_DIR") {
        let p = PathBuf::from(dir);
        let mut probe = p.clone();
        for _ in 0..4 {
            if probe.join("Cargo.toml").exists() {
                return probe;
            }
            if let Some(parent) = probe.parent() {
                probe = parent.to_path_buf();
            } else {
                break;
            }
        }
        return p;
    }

    // 2. current_exe: 向上探测 6 层找 Cargo.toml
    if let Ok(exe) = std::env::current_exe() {
        let mut p = exe.parent().unwrap_or(&exe).to_path_buf();
        for _ in 0..6 {
            if p.join("Cargo.toml").exists() {
                return p;
            }
            if let Some(parent) = p.parent() {
                p = parent.to_path_buf();
            } else {
                break;
            }
        }
    }

    // 3. cwd: 向上探测 6 层找 Cargo.toml
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut p = cwd.clone();
    for _ in 0..6 {
        if p.join("Cargo.toml").exists() {
            return p;
        }
        if let Some(parent) = p.parent() {
            p = parent.to_path_buf();
        } else {
            break;
        }
    }

    // 4. fallback: 从 cwd 向上找 .git 或 README.md 特征文件
    let mut p = cwd.clone();
    for _ in 0..6 {
        if p.join(".git").exists() || p.join("README.md").exists() {
            return p;
        }
        if let Some(parent) = p.parent() {
            p = parent.to_path_buf();
        } else {
            break;
        }
    }

    tracing::warn!(
        "[utils] could not resolve project root, falling back to current_dir: {:?}",
        cwd
    );
    cwd
}

/// Nuphus 用户数据目录——运行时数据（memory 快照、plan 文件等）的写入根目录。
///
/// 优先级：
/// 1. `NUPHUS_DATA_DIR` 环境变量显式覆盖
/// 2. `dirs::data_dir()/.nuphus`（Windows: `%APPDATA%\.nuphus`，macOS:
///    `~/Library/Application Support/.nuphus`，Linux: `~/.local/share/.nuphus`）——
///    始终指向用户可写目录
/// 3. 兜底 `resolve_project_root()/.nuphus`（`data_dir` 不可用等极端情况）
///
/// 与 `resolve_project_root()` 的区别：后者探测仓库/cwd，发布版会退化到
/// `current_dir`，安装到 Program Files 等受保护目录时写入会 Access Denied。
/// 所有运行时**写入**路径应统一走这里；`resolve_project_root` 保留给路径信任
/// 边界（workspace 内/外判定）等只读场景。
pub fn nuphus_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("NUPHUS_DATA_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Some(data_dir) = dirs::data_dir() {
        return data_dir.join(".nuphus");
    }
    resolve_project_root().join(".nuphus")
}

/// 构建这个二进制的源码树根目录——**仅供判断"是否跑在源码检出里"**。
///
/// ⚠️ 不要拿它做运行时路径：发布版里它是 CI runner 的检出目录
/// （`D:\a\nuphus\nuphus`），用户机上根本不存在。只作为 `plugin_root()` 的
/// "这是开发机"提示，且必须配合 `Cargo.toml` 存在性检查使用。
///
/// 全仓唯一的 `env!("CARGO_MANIFEST_DIR")` 字面量，便于审计。
fn compile_time_workspace_root() -> PathBuf {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| manifest.to_path_buf())
}

/// `plugin/` 运行时根目录——工作流、技能、MCP 配置、知识库、ui-maps 等的唯一来源。
///
/// 按优先级取**第一个存在（或可创建）且可写**的候选：
///
/// 1. `NUPHUS_PLUGIN_DIR`（直接给 plugin 目录）/ `NUPHUS_WORKSPACE`（给其父目录）
/// 2. 源码检出：`compile_time_workspace_root()/plugin`——仅当该根下确有 `Cargo.toml`
///    （真的在源码树里跑）。开发/测试行为与改造前**完全一致**
/// 3. 便携包布局：`<exe 所在目录>/plugin`（不主动创建，只在随包分发时命中）
/// 4. 用户数据目录：`nuphus_data_dir()/plugin`——发布版兜底，始终可写
///
/// 为什么不能继续直接返回编译期路径：CI 的 Windows runner 把仓库检出到
/// `D:\a\nuphus\nuphus`，`env!("CARGO_MANIFEST_DIR")` 会把构建机路径烧进二进制。
/// 用户机上该路径不存在（os error 3）；D 盘是只读介质时更是 ACCESS_DENIED
/// （os error 5），导致 WorkflowEngine 初始化与 wf_save 全挂。
pub fn plugin_root() -> PathBuf {
    static CACHE: OnceLock<PathBuf> = OnceLock::new();
    CACHE.get_or_init(resolve_plugin_root).clone()
}

/// 候选目录 + 是否允许创建。
struct PluginRootCandidate {
    path: PathBuf,
    source: &'static str,
    create: bool,
}

fn resolve_plugin_root() -> PathBuf {
    let exe = std::env::current_exe().ok();
    let data_plugin_dir = nuphus_data_dir().join("plugin");
    let candidates = plugin_root_candidates(
        std::env::var("NUPHUS_PLUGIN_DIR").ok(),
        std::env::var("NUPHUS_WORKSPACE").ok(),
        dev_checkout_root().as_deref(),
        exe.as_deref().and_then(Path::parent),
        &data_plugin_dir,
    );

    if let Some(root) = pick_usable_root(&candidates) {
        return root;
    }

    // 理论上到不了这里（data-dir 允许创建且 NUPHUS_DATA_DIR 兜底可写）。全部失败时
    // 返回兜底路径并打明确 ERROR，让上层报错能看到目标目录，而不是一个 os error。
    tracing::error!(
        "[utils] 无可写的 plugin 根目录，候选: {:?}；回退 {}",
        candidates
            .iter()
            .map(|c| (c.path.display().to_string(), c.source))
            .collect::<Vec<_>>(),
        data_plugin_dir.display()
    );
    data_plugin_dir
}

/// 编译期源码树根——**仅当该根下确有 `Cargo.toml`**（真的在源码树里跑）才返回。
///
/// 与候选构造分开是为了让两条分支各自可断言：发布版里
/// `compile_time_workspace_root()` 是 CI 构建机的路径（`D:\a\nuphus\nuphus`），
/// 用户机上不存在，必须整体跳过而不是当成一个不可写的候选。
fn dev_checkout_root() -> Option<PathBuf> {
    let root = compile_time_workspace_root();
    root.join("Cargo.toml").exists().then_some(root)
}

/// handoff 根目录推导——**纯函数**，`data_dir` 显式入参（测试无需改环境变量）。
///
/// 规则：
/// - `plugin_root` 位于 `data_dir` 之下（发布版：`%APPDATA%\.nuphus\plugin`）→
///   `data_dir/handoff`。handoff 落在用户数据根旁边，避开 `plugin_root.parent()`
///   直接拼 `.nuphus` 造成的 `.nuphus\.nuphus\handoff` 嵌套坑
/// - 否则（开发机：`<repo>/plugin`）→ `plugin_root.parent()/.nuphus/handoff`
///   = `<repo>/.nuphus/handoff`，与收敛前逐字节一致、零迁移
pub fn handoff_root_from(plugin_root: &Path, data_dir: &Path) -> PathBuf {
    if plugin_root.starts_with(data_dir) {
        return data_dir.join("handoff");
    }
    match plugin_root.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(".nuphus").join("handoff"),
        // 退化输入（相对 plugin 根无父目录）：与发布版同样收敛到 data_dir，
        // 绝不拼出依赖 cwd 的 `.nuphus/handoff`
        _ => data_dir.join("handoff"),
    }
}

/// 知识库文档根目录：`{plugin_root}/knowledge`，缺失则创建（root 注入形式，可单测）。
///
/// 干净克隆 / 发布版首启里该目录不存在：**由这里负责创建**（失败仅 warn）。
/// 消费方不得各自判存在性再报「知识库目录找不到」——那是历史两份解析器的病症。
pub fn knowledge_docs_root_at(plugin_root: &Path) -> PathBuf {
    let docs = plugin_root.join("knowledge");
    if let Err(e) = std::fs::create_dir_all(&docs) {
        tracing::warn!("[utils] 创建 knowledge 目录失败 {:?}: {e}", docs);
    }
    docs
}

/// 知识库文档根目录（运行时权威入口）：`plugin_root()/knowledge`。
pub fn knowledge_docs_root() -> PathBuf {
    knowledge_docs_root_at(&plugin_root())
}

/// 知识库索引目录：`nuphus_data_dir()/index`——Tauri 端与 Agent 端共用的唯一来源。
/// 旧实现从 `docs_root` 反推两级父目录再拼 `.nuphus/index`，两侧各推一份必然分裂。
pub fn knowledge_index_dir() -> PathBuf {
    nuphus_data_dir().join("index")
}

/// 按优先级构造候选列表。
///
/// 纯构造、不碰文件系统 —— 「优先级顺序」这条不变量因此可以直接单测，
/// 不必依赖开发机的真实环境（见下方 `plugin_root_stays_repo_plugin_in_dev_checkout`
/// 的注释：原实现直接断言 `plugin_root()`，开发机上设了 `NUPHUS_PLUGIN_DIR` 就会红）。
fn plugin_root_candidates(
    explicit_plugin_dir: Option<String>,
    explicit_workspace: Option<String>,
    dev_root: Option<&Path>,
    exe_dir: Option<&Path>,
    data_plugin_dir: &Path,
) -> Vec<PluginRootCandidate> {
    let mut candidates: Vec<PluginRootCandidate> = Vec::new();

    // 1. 显式覆盖（用户明确指定 → 允许创建，避免"配了却被静默忽略"）。
    //    空串/纯空白视为没配，否则会退化成「当前目录/plugin」这种荒唐结果。
    let trimmed = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(dir) = trimmed(explicit_plugin_dir) {
        candidates.push(PluginRootCandidate {
            path: PathBuf::from(dir),
            source: "NUPHUS_PLUGIN_DIR",
            create: true,
        });
    }
    if let Some(dir) = trimmed(explicit_workspace) {
        candidates.push(PluginRootCandidate {
            path: PathBuf::from(dir).join("plugin"),
            source: "NUPHUS_WORKSPACE",
            create: true,
        });
    }

    // 2. 源码检出（开发/测试）——有 Cargo.toml 才算源码树，不创建
    if let Some(root) = dev_root {
        candidates.push(PluginRootCandidate {
            path: root.join("plugin"),
            source: "dev-checkout",
            create: false,
        });
    }

    // 3. 便携包：plugin/ 与 exe 同级。不创建——否则 dev 下会在 target/debug 里
    //    凭空造一个 plugin/ 并改变解析结果
    if let Some(dir) = exe_dir {
        candidates.push(PluginRootCandidate {
            path: dir.join("plugin"),
            source: "exe-relative",
            create: false,
        });
    }

    // 4. 用户数据目录兜底（自己的根，创建是正确的）
    candidates.push(PluginRootCandidate {
        path: data_plugin_dir.to_path_buf(),
        source: "data-dir",
        create: true,
    });

    candidates
}

/// 取第一个可用候选；`None` = 全部不可用（由调用方回退到兜底路径并报错）。
fn pick_usable_root(candidates: &[PluginRootCandidate]) -> Option<PathBuf> {
    candidates.iter().find(|c| candidate_usable(c)).map(|c| {
        tracing::debug!("[utils] plugin root = {} ({})", c.path.display(), c.source);
        c.path.clone()
    })
}

/// 候选是否可用：存在（或允许创建）**且**真正可写。
///
/// 只读介质上的目录 `create_dir_all` 会假成功（目录已存在），只有真的写文件才
/// 暴露 ACCESS_DENIED —— 所以必须做写探测，不能只看目录是否存在。
fn candidate_usable(c: &PluginRootCandidate) -> bool {
    if c.create {
        if std::fs::create_dir_all(&c.path).is_err() {
            return false;
        }
    } else if !c.path.is_dir() {
        return false;
    }
    let probe = c.path.join(".nuphus-write-probe");
    match std::fs::write(&probe, b"") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 随包只读 plugin 资产表（`src/build.rs` 编译期生成，`plugin/` 相对路径 → 内容）。
mod bundled_assets {
    include!(concat!(env!("OUT_DIR"), "/plugin_assets.rs"));
}

/// 随包只读资产（内置技能 / ui-maps 示例 / mcp 示例配置 / 经验样例）。
pub fn bundled_plugin_assets() -> &'static [(&'static str, &'static [u8])] {
    bundled_assets::BUNDLED_PLUGIN_ASSETS
}

/// 落盘结果统计。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SeedReport {
    /// 新写入的文件数
    pub copied: usize,
    /// 原样安装的资产因内容变化而刷新的文件数
    pub refreshed: usize,
    /// 已存在且无需改动而跳过的文件数
    pub skipped: usize,
    /// 写入失败的文件数
    pub failed: usize,
}

impl SeedReport {
    /// 是否需要向用户/日志交代（有写入或失败）
    pub fn is_notable(&self) -> bool {
        self.copied > 0 || self.refreshed > 0 || self.failed > 0
    }
}

/// 把内嵌的只读资产落盘到当前 plugin 根，使其成为磁盘上真实、可查看的文件。
///
/// 语义（`.assets-version` 记录应用版本，`.assets-manifest.json` 记录已安装内容）：
/// - 文件不存在 → 写入（**copied**）
/// - 内容仍等于上次安装版本 → 按包内内容更新，包括同版本测试包（**refreshed**）
/// - 用户修改过或无法确认来源 → 保留（**skipped**），不因应用升级覆盖自定义内容
/// - workflows/community 等不在随包清单内的用户文件永远不动
///
/// 开发检出内直接跳过：仓库里资产本来就在位，落盘只会往 git 工作区塞 `.assets-version`。
pub fn seed_plugin_assets(app_version: &str) -> SeedReport {
    let target = plugin_root();
    // dev 检出：资产已随 git 到位，不落盘（避免污染工作区）
    if target == compile_time_workspace_root().join("plugin") {
        return SeedReport::default();
    }
    seed_plugin_assets_into(&target, app_version)
}

/// `seed_plugin_assets` 的显式目标版本，便于测试。
pub fn seed_plugin_assets_into(target: &std::path::Path, app_version: &str) -> SeedReport {
    seed_plugin_assets_with(target, app_version, bundled_plugin_assets())
}

/// Stable content identity, not a security signature. Normalize text line
/// endings so assets installed from Windows and macOS packages compare alike.
fn asset_fingerprint(bytes: &[u8]) -> String {
    let normalized = std::str::from_utf8(bytes)
        .ok()
        .map(|s| s.replace("\r\n", "\n"));
    let bytes = normalized
        .as_ref()
        .map(|s| s.trim_end().as_bytes())
        .unwrap_or(bytes);
    let hash = bytes.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    });
    format!("fnv1a-text-v1:{hash:016x}")
}

fn legacy_builtin_fingerprint(path: &str) -> Option<&'static str> {
    // Known pristine assets from the pre-manifest release (b51ed715). This
    // permits its stale RPA instructions to upgrade without overwriting an
    // edited skill. Unknown legacy contents are deliberately preserved.
    match path {
        "skills/builtin/workflow-design/SKILL.md" => Some("fnv1a-text-v1:072fe0d5ec47de1f"),
        "skills/builtin/agent-orchestration/SKILL.md" => Some("fnv1a-text-v1:4a84b01094c53dad"),
        _ => None,
    }
}

fn seed_plugin_assets_with(
    target: &std::path::Path,
    app_version: &str,
    assets: &[(&str, &[u8])],
) -> SeedReport {
    let mut report = SeedReport::default();
    let version_file = target.join(".assets-version");
    let manifest_file = target.join(".assets-manifest.json");
    let mut installed: std::collections::BTreeMap<String, String> = std::fs::read(&manifest_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();

    for (rel, bytes) in assets {
        let dest = target.join(rel);
        let next = asset_fingerprint(bytes);
        let exists = match std::fs::read(&dest) {
            Ok(current) => {
                let current = asset_fingerprint(&current);
                if current == next {
                    installed.insert((*rel).into(), next);
                    report.skipped += 1;
                    continue;
                }
                let previous = installed
                    .get(*rel)
                    .map(String::as_str)
                    .or_else(|| legacy_builtin_fingerprint(rel));
                if previous != Some(current.as_str()) {
                    // Do not bless a local edit as an installed baseline: a
                    // later upgrade must keep preserving that same edit.
                    report.skipped += 1;
                    continue;
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::warn!("[plugin] 读取资产失败 {}: {error}", dest.display());
                report.failed += 1;
                continue;
            }
        };
        if let Ok(metadata) = std::fs::symlink_metadata(&dest) {
            if metadata.file_type().is_symlink() {
                report.skipped += 1;
                continue;
            }
        }
        if let Some(parent) = dest.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!("[plugin] 创建目录失败 {}: {e}", parent.display());
                report.failed += 1;
                continue;
            }
        }
        match std::fs::write(&dest, bytes) {
            Ok(()) => {
                installed.insert((*rel).into(), next);
                if exists {
                    report.refreshed += 1;
                } else {
                    report.copied += 1;
                }
            }
            Err(e) => {
                tracing::warn!("[plugin] 写入资产失败 {}: {e}", dest.display());
                report.failed += 1;
            }
        }
    }

    // Persist successful entries even after a partial failure; the remaining
    // files are retried by their content identity at the next startup.
    let manifest = serde_json::to_vec_pretty(&installed).expect("string map is serializable");
    if let Err(error) = std::fs::write(&manifest_file, manifest) {
        tracing::warn!("[plugin] 写入资产清单失败: {error}");
        report.failed += 1;
    } else if report.failed == 0 {
        if let Err(e) = std::fs::write(&version_file, app_version) {
            tracing::warn!("[plugin] 写入 .assets-version 失败: {e}");
        }
    }
    report
}

/// 应用根目录（`plugin/` 的父目录），cross-platform: Linux/macOS/Windows。
///
/// Nuphus layout: `workspace_root/src/` (lib crate), `workspace_root/src-tauri/` (app)。
/// 开发机上是源码检出根，发布版上是用户数据目录（见 `plugin_root()`）——
/// 因此所有 `workspace_root().join("plugin")` 的调用点自动获得运行时解析。
pub fn workspace_root() -> PathBuf {
    let root = plugin_root();
    root.parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| root.clone())
}

/// Safe Writer — wraps stderr + file, silently discards on write failure
struct SafeWriter {
    file: Option<std::fs::File>,
}

/// 日志单文件体积上限：超过则在下次写入前轮转，保留一份历史文件（`*.log.1`）。
/// 未加此机制时 `nuphus-debug.log` 只 append 从不回收，实测可累积到 40 MB 以上。
const LOG_ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// 按体积轮转日志：超出上限即把当前文件改名为 `<原名>.1`（覆盖上一份历史）。
///
/// `SafeWriter::new` 是 tracing `MakeWriter` 的工厂，每次写入前都会被调用，因此体积
/// 检查放在这里等价于「写入过程中按大小轮转」。轮转失败（例如另一实例正持有该文件）
/// 按尽力而为处理 —— 继续 append，不阻断日志、不影响启动。
///
/// **顺序不可颠倒**：先清旧备份、再 `rename`。反序（先改名再清理）会把刚生成的备份
/// 自己删掉；而把「删旧备份」放在 `rename` 失败之后更糟 —— 改名失败（Windows 上文件
/// 被其他实例持有是常态）时会留下「历史已删、新备份未生成」的空档，历史净丢失。
/// 当前顺序下：删旧备份失败 → 只是历史旧一轮；rename 失败 → 主日志原封不动继续追加。
/// 任何失败路径都不丢数据。
///
/// 说明：`rename` 在 Unix 上可直接覆盖目标，Windows 上语义略有差异；这里统一用
/// 「先让位再改名」，不依赖平台差异。
fn rotate_log_if_oversized(path: &std::path::Path, max_bytes: u64) {
    let oversized = std::fs::metadata(path)
        .map(|meta| meta.len() > max_bytes)
        .unwrap_or(false);
    if !oversized {
        return;
    }
    let backup = path.with_extension("log.1");
    // 先让位：目标已存在时先清掉，再 rename 进来。
    // 注意此处删的是**上一份历史**，删失败不影响本次轮转的正确性；
    // 而 rename 失败时主日志原封不动，只是历史暂缺一轮更新 —— 任何路径都不丢数据。
    if backup.exists() {
        drop(std::fs::remove_file(&backup));
    }
    if let Err(e) = std::fs::rename(path, &backup) {
        tracing::debug!(
            error = %e,
            "日志轮转跳过（当前文件无法改名，可能被其他实例持有），继续追加"
        );
    }
}

impl SafeWriter {
    fn new() -> Self {
        let log_path = std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join("nuphus-debug.log");
        rotate_log_if_oversized(&log_path, LOG_ROTATE_BYTES);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .ok();
        SafeWriter { file }
    }
}

impl std::io::Write for SafeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Write to stderr
        let _ = std::io::stderr().write(buf);
        // Also write to file
        if let Some(ref mut f) = self.file {
            let _ = f.write(buf);
            let _ = f.flush();
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        if let Some(ref mut f) = self.file {
            let _ = f.flush();
        }
        Ok(())
    }
}

// ── 日志折叠（同源高频错误限流）──
//
// 动机（线上事故 2026-10-11）：主 webview 渲染进程死亡后，wry 消息循环对每一次
// 失败的 JS 注入都 `log::error!` 一条——事件推送速率越高，错误洪水越凶
// （实测 46 条/秒，64 秒 2977 条），把 nuphus-debug.log 冲成刷屏现场，用户
// 以为应用崩溃。源头修复（UI 失联检测 + 事件节流，见 src-tauri/emitter.rs）
// 已消除这一特定洪水，但任何「同一样本点高频重复」的日志都应有兜底：
// 本模块对每个 callsite 做窗口限流，折叠数周期性汇总，绝不静默吞掉全部。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// 同源日志放行间隔：同一 callsite 的日志在该窗口内最多输出一条。
pub(crate) const LOG_COLLAPSE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// 每一样本点的折叠状态。
#[derive(Debug, Default)]
pub(crate) struct CollapseCounter {
    /// callsite 地址 → (上次放行时刻, 累计折叠数)。
    sites: Mutex<HashMap<usize, (Instant, u64)>>,
}

impl CollapseCounter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 是否放行该 callsite 的日志：窗口内首条放行，其余折叠计数。
    pub(crate) fn admit(&self, site: usize, now: Instant) -> bool {
        let mut sites = match self.sites.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        match sites.get_mut(&site) {
            Some((last_pass, folded)) => {
                if now.duration_since(*last_pass) >= LOG_COLLAPSE_WINDOW {
                    *last_pass = now;
                    true
                } else {
                    *folded += 1;
                    false
                }
            }
            None => {
                sites.insert(site, (now, 0));
                true
            }
        }
    }

    /// 取出并清零所有站点的折叠计数（供周期性摘要上报）。
    pub(crate) fn take_folded(&self) -> Vec<(usize, u64)> {
        let mut sites = match self.sites.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut out = Vec::new();
        for (site, (_last, folded)) in sites.iter_mut() {
            if *folded > 0 {
                out.push((*site, *folded));
                *folded = 0;
            }
        }
        out
    }
}

/// tracing 层过滤器：按 callsite 做窗口限流（见 [`CollapseCounter`]）。
///
/// `enabled` 只拿得到 `Metadata`（无事件内容），因此按**输出点**限流而非按
/// 消息内容——对本模块的目标形态（同一点位高频重复，如第三方库的逐条错误）
/// 恰好精确；不同内容走同一 callsite 的场景会共享窗口（最多 10s 少一条），
/// 折叠计数在周期性摘要里可见，诊断信息不丢失。
#[derive(Clone)]
pub(crate) struct CollapseFilter {
    counter: std::sync::Arc<CollapseCounter>,
}

impl CollapseFilter {
    pub(crate) fn new(counter: std::sync::Arc<CollapseCounter>) -> Self {
        Self { counter }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::layer::Filter<S> for CollapseFilter {
    fn enabled(
        &self,
        meta: &tracing::Metadata<'_>,
        _cx: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        // 身份键 = 输出点的 (file, line)：`event!` / `log::error!` 宏的调用位置
        // 对同一 callsite 恒定，且是稳定公共 API（Identifier 的无名字段是
        // doc-hidden 不稳定 API，不碰）。同一行只会展开一个宏，碰撞可忽略。
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if let Some(file) = meta.file() {
            file.hash(&mut hasher);
        }
        if let Some(line) = meta.line() {
            line.hash(&mut hasher);
        }
        let site = hasher.finish() as usize;
        self.counter.admit(site, Instant::now())
    }
}

/// 周期性上报折叠摘要：把「限流期间被折叠了多少条」汇总输出，避免限流
/// 本身变成信息黑洞。**只由 init_logging 在 tokio 运行时内调用一次。**
async fn collapse_summary_loop(counter: std::sync::Arc<CollapseCounter>, sink: &'static str) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let folded = counter.take_folded();
        if folded.is_empty() {
            continue;
        }
        let total: u64 = folded.iter().map(|(_, n)| n).sum();
        tracing::warn!(
            sink,
            window_s = LOG_COLLAPSE_WINDOW.as_secs(),
            sources = folded.len(),
            folded = total,
            "[log-collapse] 高频重复日志已折叠（窗口内同源仅首条输出，详见上方首条）"
        );
    }
}

pub fn init_logging() {
    use tracing_subscriber::layer::{Layer, SubscriberExt};
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, Registry};

    let file_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_writer(SafeWriter::new)
        .with_target(false);

    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_ansi(false);

    // 同源高频错误限流（webview 假死时的 eval 错误洪水即此形态）。
    let file_collapse_counter = std::sync::Arc::new(CollapseCounter::new());
    let stderr_collapse_counter = std::sync::Arc::new(CollapseCounter::new());
    let file_collapse_filter = CollapseFilter::new(file_collapse_counter.clone());
    let stderr_collapse_filter = CollapseFilter::new(stderr_collapse_counter.clone());

    Registry::default()
        .with(
            EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into())
                .add_directive("chromiumoxide=WARN".parse().unwrap()),
        )
        .with(file_layer.with_filter(file_collapse_filter))
        .with(stderr_layer.with_filter(stderr_collapse_filter))
        .init();

    // 折叠摘要：有 tokio 运行时才起（init_logging 在 setup 内调用，正常具备；
    // 无运行时的测试环境跳过，不影响日志限流本身）。
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(collapse_summary_loop(file_collapse_counter, "file"));
        handle.spawn(collapse_summary_loop(stderr_collapse_counter, "stderr"));
    }
}
// ── 项目标签记忆日志（memory/{tag}.md）──
//
// 记忆按「Ctrl+K→项目配置」的 project_dir 派生标签分文件存储：
// 同项目跨会话共享、不同项目互不串扰。active_project_tag 为单一事实源
// （实时读配置），系统提示词的项目注入与记忆定位永远同源。

/// 当前生效的项目标签：实时从项目目录配置派生（空串视为未配置）。
pub fn active_project_tag() -> Option<String> {
    let dir = crate::config::UserPreferences::load().project_dir;
    if dir.trim().is_empty() {
        return None;
    }
    derive_project_tag_from_dir(&dir)
}

/// 当前生效的项目归属：`(派生标签, 配置的完整目录)`，未配置目录 → None。
///
/// 与 [`active_project_tag`] 同源同值（同一派生函数、同一输入），额外返回目录本身：
/// 标签含 8 位路径哈希**不可逆**，会话台「项目文件夹」分组展示必须另存原始路径。
pub fn active_project() -> Option<(String, String)> {
    let dir = crate::config::UserPreferences::load().project_dir;
    if dir.trim().is_empty() {
        return None;
    }
    Some((derive_project_tag_from_dir(&dir)?, dir))
}

/// 标签清洗：保留字母/数字/下划线/连字符/CJK，空格折叠 '-'，空结果回退 default。
pub fn sanitize_memory_tag(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || !ch.is_ascii() {
            out.push(if ch == ' ' { '-' } else { ch });
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed
    }
}

/// 标签 → memory 文件路径；None → default。
pub fn memory_md_path(tag: Option<&str>) -> PathBuf {
    let t = tag
        .map(sanitize_memory_tag)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string());
    nuphus_data_dir().join("memory").join(format!("{t}.md"))
}

/// 当前生效的记忆文件路径——注入与工具写盘统一入口。
pub fn active_memory_md_path() -> PathBuf {
    memory_md_path(active_project_tag().as_deref())
}

/// 当前 Unix 时间戳（毫秒）。
///
/// 单一来源：事件中的 `started_at_ms`、元数据的起点等一律走这里，
/// 避免各处各写一遍 `SystemTime::now()` 造成口径不一。
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── 相对路径基准（唯一解析入口）──
//
// 历史缺陷（issue：产物落错位置）：文件、计划等工具各自 `Path::new(raw)`，相对路径
// 由**进程 cwd** 解析。而 cwd 是应用启动目录（全仓无 `set_current_dir`），于是对话
// 产物落在程序目录 —— 与「对话归属某项目」的产品语义断裂，还会污染安装目录
// （现场证据：每个启动目录都长出一份 nuphus-debug.log，实测最大 14.7 MB）。
//
// 语义定准（一处定义，全仓引用）：
//   1. 绝对路径 → 原样使用；
//   2. 相对路径 → 以**当前项目目录**为基准；
//   3. 未配置项目目录 → 回退进程 cwd（与旧行为一致，不破坏既有用法）。
//
// 基准取「当前生效的项目目录」而非会话诞生时的快照：与记忆标签、系统提示词
// 的取值同源（`active_project_tag` 实时读配置），保证「同一时刻全应用只有一个
// 工作根」——否则文件落点与记忆归属会在切目录后分裂到两处。

/// 当前工作根：项目目录非空则用它，否则回退进程 cwd。
///
/// 未配置项目目录时 cwd 可能取不到（极罕见：进程启动目录已被删除）→ 回退当前盘
/// 根目录，避免返回相对路径导致后续所有解析再次落到 cwd 上。
pub fn work_root() -> PathBuf {
    let project_dir = crate::config::UserPreferences::load().project_dir;
    if !project_dir.trim().is_empty() {
        return PathBuf::from(project_dir.trim());
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from(std::path::MAIN_SEPARATOR.to_string()))
}

/// 是否是已配置的项目目录（区别于回退 cwd 的情形）。
///
/// 系统提示词据此决定是否注入「相对路径以项目目录为基准」——未配置时必须说明
/// 基准是工作目录，避免模型自行推断出「项目目录 = 工作目录」的等价关系。
pub fn has_configured_project_dir() -> bool {
    !crate::config::UserPreferences::load()
        .project_dir
        .trim()
        .is_empty()
}

/// 相对路径解析的**唯一入口**：绝对路径原样返回，相对路径按 [`work_root`] 展开。
///
/// 所有面向用户/模型的路径入口（文件工具、计划工具等）一律走这里，禁止各自
/// `Path::new(raw)` —— 那样每新增一处就多一个可能漂移的基准。
pub fn resolve_user_path(raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        work_root().join(p)
    }
}

#[cfg(test)]
pub(crate) mod path_base_tests {
    use super::{has_configured_project_dir, resolve_user_path, work_root};
    use std::path::PathBuf;

    /// 同一进程内多用例并发改 HOME → 串行执行，避免互相污染。
    /// 跨模块（`tools::definitions::file`）也复用这把锁。
    pub(crate) static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 在隔离的 HOME 下执行：`UserPreferences::load()` 读 `$HOME/.nuphus/preferences.json`，
    /// 改 HOME 即可控制项目目录而不触碰真实用户配置。
    ///
    /// 这组用例守护的是一条产品语义（issue：产物落错位置）：
    /// **相对路径必须以项目目录为基准**。回退到 cwd 会让对话产物落进程序目录。
    fn with_home<T>(project_dir: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _guard = HOME_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "nuphus-path-base-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".nuphus")).expect("建临时 HOME");

        let previous = std::env::var("HOME").ok();
        std::env::set_var("HOME", &dir);

        if let Some(pd) = project_dir {
            let prefs = dir.join(".nuphus").join("preferences.json");
            std::fs::write(
                &prefs,
                format!("{{\"language\":\"zh-CN\",\"project_dir\":{pd:?}}}"),
            )
            .expect("写 preferences");
        }

        let out = f();

        match previous {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    /// 核心断言：配了项目目录时，相对路径展开到项目目录下 —— 而非进程 cwd。
    #[test]
    fn relative_path_resolves_against_project_dir() {
        with_home(Some("E:\\proj\\alpha"), || {
            assert!(has_configured_project_dir(), "应识别为已配置项目目录");
            let resolved = resolve_user_path("probe.txt");
            assert_eq!(
                resolved,
                PathBuf::from("E:\\proj\\alpha").join("probe.txt"),
                "相对路径必须以项目目录为基准"
            );
            // 反向保证：不得等于 cwd 拼接结果（旧缺陷正是落在这里）
            let cwd_join = std::env::current_dir()
                .unwrap_or_default()
                .join("probe.txt");
            assert_ne!(resolved, cwd_join, "不得回退到进程 cwd 基准");
        });
    }

    /// 绝对路径必须原样透传：不受项目目录影响，也不能被二次拼接。
    #[test]
    fn absolute_path_is_untouched() {
        with_home(Some("E:\\proj\\alpha"), || {
            let abs = if cfg!(windows) {
                "D:\\other\\abs.txt"
            } else {
                "/tmp/abs.txt"
            };
            assert_eq!(resolve_user_path(abs), PathBuf::from(abs));
        });
    }

    /// 未配置项目目录 → 回退 cwd（与旧行为一致，不破坏既有用法）。
    #[test]
    fn falls_back_to_cwd_without_project_dir() {
        with_home(None, || {
            assert!(
                !has_configured_project_dir(),
                "未配置时应识别为回退状态（提示词据此声明基准）"
            );
            let expected = std::env::current_dir()
                .unwrap_or_default()
                .join("probe.txt");
            assert_eq!(resolve_user_path("probe.txt"), expected);
            assert_eq!(work_root(), std::env::current_dir().unwrap_or_default());
        });
    }

    /// 空串 / 纯空白等同未配置：避免用户清空输入后基准意外变成空路径。
    #[test]
    fn blank_project_dir_is_treated_as_unset() {
        with_home(Some("   "), || {
            assert!(!has_configured_project_dir());
            let expected = std::env::current_dir().unwrap_or_default().join("a.txt");
            assert_eq!(resolve_user_path("a.txt"), expected);
        });
    }
}

/// 由项目目录派生标签：目录名截 24 字符 + 路径 8 位哈希（同名不同路径不冲突）。
pub fn derive_project_tag_from_dir(dir: &str) -> Option<String> {
    if dir.trim().is_empty() {
        return None;
    }
    let name = std::path::Path::new(dir)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())?;
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dir.hash(&mut hasher);
    Some(format!(
        "{}-{:08x}",
        name.chars().take(24).collect::<String>(),
        hasher.finish() as u32
    ))
}

/// 由标签反查**已知候选目录**：对每个候选目录按 [`derive_project_tag_from_dir`] 派生标签，
/// 与 `tag` 精确相等才返回该目录（返回的是命中的那个写法本身，保证 tag ↔ path 同源同值）。
///
/// 只做「tag 的精确匹配」：不按当前目录、会话内容或时间做任何推断；无候选命中 → None。
/// 每个候选目录还会以「首尾空白 + 结尾分隔符」规范化后的写法再试一次——两者是同一目录
/// 字符串的等价写法，不扩大候选集，仍属精确匹配。
///
/// 用途：一次性回填历史会话归属（`session_meta.project_path`）时，把不可逆的标签还原成
/// 用户已确认过的目录（见 `store::session::backfill_session_project_paths`）。
pub fn dir_for_project_tag(tag: &str, candidates: &[String]) -> Option<String> {
    let tag = tag.trim();
    if tag.is_empty() {
        return None;
    }
    for dir in candidates {
        let trimmed = dir.trim().trim_end_matches(['\\', '/']);
        for variant in [dir.as_str(), trimmed] {
            if variant.is_empty() {
                continue;
            }
            if derive_project_tag_from_dir(variant).as_deref() == Some(tag) {
                return Some(variant.to_string());
            }
        }
    }
    None
}

/// 目录展示名（路径末段）：兼容正反斜杠与结尾分隔符；空路径 → 空串。
///
/// 项目目录 / 书签 / 会话归属路径共用的展示名规则（唯一实现，避免各处各写一套）。
pub fn dir_display_name(dir: &str) -> String {
    dir.trim()
        .trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_string()
}

/// 旧版单文件迁移：memory.md 内容拷为 default 标签（原文件保留）。幂等。
pub fn migrate_legacy_memory_md() {
    let legacy = nuphus_data_dir().join("memory.md");
    if !legacy.exists() {
        return;
    }
    let target = memory_md_path(Some("default"));
    if target.exists() {
        return;
    }
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::copy(&legacy, &target) {
        Ok(_) => tracing::info!("[memory-tag] legacy memory.md migrated to default tag"),
        Err(e) => tracing::warn!("[memory-tag] migrate failed: {e}"),
    }
}

/// 记忆日志单文件容量上限：超出时从头丢弃最旧条目（整条目粒度）
pub const MEMORY_JOURNAL_CAP_BYTES: usize = 32 * 1024;

/// 列出**其它项目**的记忆日志路径（排除当前 active tag），
/// 供 L1 注入尾部构建跨项目索引——用户切换话题到其它项目时，
/// Leader 可直接 read 对应文件恢复项目感知，不因 tag 隔离而失联。
/// 返回 (tag, 绝对路径)，按文件修改时间新→旧排序。
pub fn other_project_memory_paths() -> Vec<(String, PathBuf)> {
    let dir = nuphus_data_dir().join("memory");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return vec![];
    };
    let current_tag = active_project_tag().unwrap_or_else(|| "default".to_string());
    let mut out: Vec<(String, PathBuf, std::time::SystemTime)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.ends_with(".md")
        })
        .filter_map(|e| {
            let path = e.path();
            let tag = path.file_stem()?.to_string_lossy().to_string();
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((tag, path, mtime))
        })
        .filter(|(tag, _, _)| *tag != current_tag)
        .collect();
    out.sort_by_key(|b| std::cmp::Reverse(b.2));
    out.into_iter().map(|(tag, path, _)| (tag, path)).collect()
}

/// 按条目切分日志（旧→新）。条目以 '[' 署名行起始、空行分隔；
/// 整条目粒度操作，杜绝 UTF-8 多字节中间截断。无署名头的旧整文件视为单条。
pub fn split_memory_journal(content: &str) -> Vec<&str> {
    let mut blocks: Vec<&str> = Vec::new();
    let len = content.len();
    let mut idx = 0usize;
    let mut start: Option<usize> = None;
    while idx < len {
        if content[idx..].starts_with('[') {
            if let Some(s) = start {
                blocks.push(content[s..idx].trim_end());
            }
            start = Some(idx);
        }
        match content[idx..].find('\n') {
            Some(nl) => idx += nl + 1,
            None => break,
        }
    }
    if let Some(s) = start {
        blocks.push(content[s..len].trim_end());
    }
    blocks.retain(|b| !b.trim().is_empty());
    blocks
}

/// 注入用：从最新（尾部）向前累计 ≤ max_chars 字符，按原时间序拼接。
pub fn memory_journal_tail(content: &str, max_chars: usize) -> String {
    let blocks = split_memory_journal(content);
    let mut picked: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for b in blocks.iter().rev() {
        let cost = b.chars().count() + 2;
        if used + cost > max_chars {
            break;
        }
        used += cost;
        picked.push(b);
    }
    picked.reverse();
    picked.join("\n\n")
}

/// 容量裁剪：超 cap_bytes 时从头丢弃最旧条目。
pub fn trim_memory_journal_to_cap(content: &str, cap_bytes: usize) -> String {
    if content.len() <= cap_bytes {
        return content.to_string();
    }
    let blocks = split_memory_journal(content);
    let mut kept: Vec<&str> = Vec::new();
    let mut total = 0usize;
    for b in blocks.iter().rev() {
        total += b.len() + 2;
        if total > cap_bytes {
            break;
        }
        kept.push(b);
    }
    kept.reverse();
    kept.join("\n\n")
}

/// 同源高频日志折叠（webview 假死时 eval 错误洪水的兜底限流）。
#[cfg(test)]
mod log_collapse_tests {
    use super::{CollapseCounter, LOG_COLLAPSE_WINDOW};
    use std::time::{Duration, Instant};

    #[test]
    fn first_admits_then_collapses_within_window() {
        let c = CollapseCounter::new();
        let t0 = Instant::now();
        assert!(c.admit(1, t0), "窗口内首条必须放行");
        for _ in 0..5 {
            assert!(
                !c.admit(1, t0 + Duration::from_secs(1)),
                "窗口内重复必须折叠"
            );
        }
        // 窗口边界：刚好到期即放行。
        assert!(
            c.admit(1, t0 + LOG_COLLAPSE_WINDOW),
            "窗口到期后的首条必须放行"
        );
    }

    #[test]
    fn distinct_sites_are_independent() {
        let c = CollapseCounter::new();
        let t0 = Instant::now();
        assert!(c.admit(1, t0));
        assert!(c.admit(2, t0), "不同 callsite 互不影响");
        assert!(!c.admit(1, t0 + Duration::from_secs(1)));
    }

    #[test]
    fn take_folded_drains_and_resets() {
        let c = CollapseCounter::new();
        let t0 = Instant::now();
        assert!(c.admit(7, t0));
        c.admit(7, t0 + Duration::from_secs(1));
        c.admit(7, t0 + Duration::from_secs(2));

        let folded = c.take_folded();
        assert_eq!(folded, vec![(7, 2)], "折叠计数应可取出");
        assert!(c.take_folded().is_empty(), "取出后必须清零，不得重复汇报");
    }
}

/// 日志轮转（`SafeWriter`）：只测纯函数 `rotate_log_if_oversized` —— 不触碰
/// `current_dir()` 依赖，全部落在系统临时目录下的独立子目录里。
#[cfg(test)]
mod log_rotation_tests {
    use super::rotate_log_if_oversized;

    /// 独立临时目录（pid + 用例名隔离，避免并行测试互相干扰）
    fn scratch_dir(case: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join("nuphus_log_rotation_tests")
            .join(format!("{}_{}", std::process::id(), case));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[test]
    fn oversized_log_is_rotated_to_backup() {
        let dir = scratch_dir("oversized");
        let log = dir.join("nuphus-debug.log");
        std::fs::write(&log, vec![b'x'; 4096]).expect("写入超限日志");

        rotate_log_if_oversized(&log, 1024);

        assert!(!log.exists(), "超限日志应被移走，交由 append 重新创建");
        let backup = log.with_extension("log.1");
        assert!(backup.exists(), "应保留 .log.1 历史文件");
        assert_eq!(std::fs::metadata(&backup).unwrap().len(), 4096);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn small_log_is_left_untouched() {
        let dir = scratch_dir("small");
        let log = dir.join("nuphus-debug.log");
        std::fs::write(&log, vec![b'x'; 256]).expect("写入小日志");

        rotate_log_if_oversized(&log, 1024);

        assert!(log.exists(), "未超限不应轮转");
        assert!(!log.with_extension("log.1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_log_is_noop() {
        let dir = scratch_dir("missing");
        let log = dir.join("nuphus-debug.log");

        rotate_log_if_oversized(&log, 1024); // 首次运行：不 panic、不创建文件

        assert!(!log.exists());
        assert!(!log.with_extension("log.1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_rotation_keeps_single_backup() {
        let dir = scratch_dir("repeat");
        let log = dir.join("nuphus-debug.log");
        let backup = log.with_extension("log.1");

        std::fs::write(&log, vec![b'a'; 4096]).expect("第一份");
        rotate_log_if_oversized(&log, 1024);
        std::fs::write(&log, vec![b'b'; 2048]).expect("第二份");
        rotate_log_if_oversized(&log, 1024);

        // 只保留最近一份历史：内容应是第二份
        assert_eq!(std::fs::metadata(&backup).unwrap().len(), 2048);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：`rename` 失败时**不得**删除既有历史。
    ///
    /// 历史缺陷是顺序问题——先删备份再改名。改名失败时（Windows 上文件被其他实例
    /// 持有是常态）会留下「历史已删、新备份未生成」的空档，历史日志净丢失。
    ///
    /// 构造可控失败：把备份路径占位成**目录** → `rename` 到该路径必然失败
    /// （与平台无关），而超限判定仍由主日志文件的大小正常触发。
    #[test]
    fn failed_rename_keeps_existing_backup() {
        let dir = scratch_dir("rename_fail");
        let log = dir.join("nuphus-debug.log");
        let backup = log.with_extension("log.1");

        // 既有历史：占位成目录（rename 无法覆盖目录 → 必定失败）
        std::fs::create_dir_all(&backup).expect("备份路径占位为目录");
        std::fs::write(backup.join("keep.txt"), b"history").expect("历史内容");

        // 超限主日志（4096 > 1024）
        std::fs::write(&log, vec![b'x'; 4096]).expect("超限主日志");

        rotate_log_if_oversized(&log, 1024);

        // 关键断言：失败路径不得删掉既有历史，主日志原样保留（由 append 继续增长）
        assert!(backup.is_dir(), "rename 失败时既有历史不得被删除");
        assert!(backup.join("keep.txt").exists(), "既有历史内容必须保留");
        assert_eq!(std::fs::metadata(&log).unwrap().len(), 4096);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod dual_sink_logging_tests {
    use super::{CollapseCounter, CollapseFilter};
    use std::io::Write;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Layer, SubscriberExt};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = Buffer;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn separate_collapse_counters_feed_file_and_stderr() {
        let file_buf = Buffer::default();
        let stderr_buf = Buffer::default();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(file_buf.clone())
                    .with_filter(CollapseFilter::new(Arc::new(CollapseCounter::new()))),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(stderr_buf.clone())
                    .with_filter(CollapseFilter::new(Arc::new(CollapseCounter::new()))),
            );

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("dual sink probe");
        });

        assert!(
            !file_buf.0.lock().unwrap().is_empty(),
            "文件 sink 必须收到窗口内首条日志（共用计数器会被外层 stderr 抢先消费）"
        );
        assert!(
            !stderr_buf.0.lock().unwrap().is_empty(),
            "stderr sink 必须收到窗口内首条日志"
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn desktop_pages_survive_workflow_output_pipeline() {
        for name in [
            "desktop_semantic_observe",
            "desktop_agent_step",
            "desktop_targets_list",
        ] {
            let original = serde_json::json!({
                "observation_token": "obs:test", "next_cursor": 20,
                "candidates": [{"id": "candidate:1", "label": "界面内容".repeat(2300)}]
            })
            .to_string();
            let filtered = crate::filter::ToolOutputFilter::apply(name, &original);
            let filtered =
                crate::security::injection::process_external_output(name, None, &filtered);
            let result = super::truncate_tool_output(&filtered, 8000, name);
            assert_eq!(result, original);
            assert!(serde_json::from_str::<serde_json::Value>(&result).is_ok());
        }
        assert!(
            super::truncate_tool_output(&"x".repeat(9000), 8000, "desktop_semantic_observe")
                .contains("截断")
        );
    }
    use super::*;

    // ── extract_think_blocks ──────────────────────────────────────────

    #[test]
    fn normal_think_block() {
        let (clean, reasoning) =
            extract_think_blocks("Before <think>I am thinking</think> responseAfter");
        assert_eq!(clean, "Before responseAfter");
        assert_eq!(reasoning, "I am thinking");
    }

    #[test]
    fn no_think_block() {
        let (clean, reasoning) = extract_think_blocks("Plain text");
        assert_eq!(clean, "Plain text");
        assert_eq!(reasoning, "");
    }

    #[test]
    fn multiple_think_blocks() {
        let (clean, reasoning) =
            extract_think_blocks("A <think>first</think> <think>second</think>Finally");
        assert_eq!(clean, "A Finally");
        assert_eq!(reasoning, "firstsecond");
    }

    #[test]
    fn nested_think_block() {
        // Model discusses think tags inside reasoning
        let (clean, reasoning) = extract_think_blocks(
            "<think>outer model says <think>inner</think> message outer</think> Done",
        );
        // The inner <think> block should nest, everything between outer <think> is reasoning
        assert_eq!(clean, "Done");
        assert!(reasoning.contains("model says"));
        assert!(reasoning.contains("inner"));
        // The inner tags shouldn't appear in clean
        assert!(!reasoning.contains("</think>"));
    }

    #[test]
    fn close_tag_with_whitespace() {
        // Model outputs </think > with a space before >
        let (clean, reasoning) =
            extract_think_blocks("Before <think>I am thinking</think > responseAfter");
        assert_eq!(clean, "Before responseAfter");
        assert_eq!(reasoning, "I am thinking");
    }

    #[test]
    fn close_tag_with_multiple_spaces() {
        let (clean, reasoning) =
            extract_think_blocks("Before <think>I am thinking</think  > responseAfter");
        assert_eq!(clean, "Before responseAfter");
        assert_eq!(reasoning, "I am thinking");
    }

    #[test]
    fn bare_thinking_keyword_not_tag() {
        // "thinking" without angle brackets should pass through
        let (clean, reasoning) =
            extract_think_blocks("I am thinking about this. It makes me think.");
        assert_eq!(clean, "I am thinking about this. It makes me think.");
        assert_eq!(reasoning, "");
    }

    #[test]
    fn orphaned_close_tag() {
        // Close tag without open tag (cross-chunk artifact)
        let (clean, reasoning) = extract_think_blocks("Some text </think> without think block");
        assert_eq!(clean, "Some text without think block");
        assert_eq!(reasoning, "");
    }

    #[test]
    fn partial_close_tag_fragment() {
        // Cross-chunk fragment: </think (no >)
        let (clean, reasoning) = extract_think_blocks("Text with broken tag </think");
        assert_eq!(clean, "Text with broken tag");
        assert_eq!(reasoning, "");
    }

    #[test]
    fn unclosed_think_tag() {
        // Opening <think> without closing — treats as reasoning
        let (clean, reasoning) = extract_think_blocks("Intro <think>unfinished");
        assert_eq!(clean, "Intro ");
        assert_eq!(reasoning, "unfinished");
    }

    #[test]
    fn empty_think_block() {
        let (clean, reasoning) = extract_think_blocks("Before <think></think>");
        assert_eq!(clean, "Before ");
        assert_eq!(reasoning, "");
    }

    // ── clean_think_remnants ──────────────────────────────────────────

    #[test]
    fn clean_removes_full_close_tag() {
        assert_eq!(clean_think_remnants("text</think>"), "text");
    }

    #[test]
    fn clean_removes_close_with_space() {
        assert_eq!(clean_think_remnants("text</think >"), "text");
    }

    #[test]
    fn clean_removes_partial_close() {
        assert_eq!(clean_think_remnants("text</think"), "text");
    }

    #[test]
    fn clean_removes_invoke_tags() {
        assert_eq!(clean_think_remnants("a</invoke>b</parameter>c"), "abc");
    }

    // ── self-reference 防护：正文讨论 <think 字面量不截断 ──────────────

    #[test]
    fn literal_think_text_not_truncated() {
        // 回复正文中出现 "剥离 <think 标签" 这类字面量（不以 > 结尾），
        // 不能把后续所有内容误吞进 reasoning —— 曾经导致消息在 "剥离 <think" 处截断。
        let input = "完整证据链：为什么今天之前从未出现\n剥离 <think 标签时后续内容必须保留";
        let (clean, reasoning) = extract_think_blocks(input);
        assert_eq!(clean, input);
        assert_eq!(reasoning, "");
    }

    #[test]
    fn literal_think_with_real_block() {
        // 既有字面量又有真实 think 块：字面量保留、真实块剥离
        let input = "正文讨论 <think 字面量 <think>真实思考</think> 后续正文";
        let (clean, reasoning) = extract_think_blocks(input);
        assert_eq!(clean, "正文讨论 <think 字面量 后续正文");
        assert_eq!(reasoning, "真实思考");
    }

    #[test]
    fn process_delta_literal_think_not_truncated() {
        use std::sync::atomic::AtomicU32;
        let depth = AtomicU32::new(0);
        let (reasoning, text_out) =
            process_text_delta("剥离 <think 标签时后续内容必须保留", &depth, &[]);
        assert!(reasoning.is_none());
        assert_eq!(text_out, "剥离 <think 标签时后续内容必须保留");
        assert_eq!(depth.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    fn clean_streamed_tool_chunks(chunks: &[&str]) -> String {
        use std::sync::atomic::AtomicU32;

        let depth = AtomicU32::new(0);
        let mut filter = ToolXmlFilter::default();
        let mut out = String::new();
        for chunk in chunks {
            let (_, text) = process_text_delta_with_tool_state(chunk, &depth, &mut filter, &[]);
            out.push_str(&text);
        }
        out.push_str(&filter.finish(&[]));
        out
    }

    #[test]
    fn streamed_tool_call_with_id_suffix_is_fully_hidden() {
        assert_eq!(
            clean_streamed_tool_chunks(&[
                "前<tool_call_abc>{\"name\":",
                "\"Read\"}</tool_call_abc>后",
            ]),
            "前后"
        );
    }

    #[test]
    fn streamed_tool_call_tags_may_span_chunks() {
        assert_eq!(
            clean_streamed_tool_chunks(&["前<tool_", "call_abc>hidden</tool_", "call_abc>后",]),
            "前后"
        );
    }

    #[test]
    fn terminal_tool_call_with_id_suffix_preserves_following_text() {
        assert_eq!(
            strip_tool_xml_tags_with_extra("前<tool_call_abc>hidden</tool_call_abc>后", &[]),
            "前后"
        );
    }

    #[test]
    fn streamed_literal_tool_tag_text_is_preserved() {
        assert_eq!(
            clean_streamed_tool_chunks(&["讨论 <tool_call 标签", " 后续"]),
            "讨论 <tool_call 标签 后续"
        );
    }

    #[test]
    fn truncated_streamed_tool_call_does_not_leak() {
        assert_eq!(
            clean_streamed_tool_chunks(&["前<tool_call_abc>hidden"]),
            "前"
        );
    }

    #[test]
    fn stateful_tool_filter_runs_after_think_block() {
        use std::sync::atomic::AtomicU32;

        let depth = AtomicU32::new(0);
        let mut filter = ToolXmlFilter::default();
        let (reasoning, text) = process_text_delta_with_tool_state(
            "<think>思考</think>前<tool_call_abc>hidden</tool_call_abc>后",
            &depth,
            &mut filter,
            &[],
        );
        assert_eq!(reasoning.as_deref(), Some("思考"));
        assert_eq!(text, "前后");
    }

    // ── 标签闭合：think 块内讨论 <think 字面量不应破坏闭合 ──────────────

    #[test]
    fn nested_literal_think_keeps_close() {
        // think 块内部讨论 "<think 标签"（不以 > 结尾）：不能被当作嵌套 open，
        // 否则栈永不归零，close 之后的正文本会被吞进 reasoning。
        let input = "前文 <think>思考：不要剥离 <think 标签 否则坏</think> 后文";
        let (clean, reasoning) = extract_think_blocks(input);
        assert_eq!(clean, "前文 后文");
        assert!(reasoning.contains("思考：不要剥离 <think 标签 否则坏"));
        assert!(!reasoning.contains("后文"));
    }

    #[test]
    fn process_delta_nested_literal_think_keeps_close() {
        use std::sync::atomic::AtomicU32;
        let depth = AtomicU32::new(1); // 已在 think 块内（跨 chunk 场景）
        let (reasoning, text_out) = process_text_delta(
            "思考：不要剥离 <think 标签 否则坏</think> 后文",
            &depth,
            &[],
        );
        assert!(reasoning.is_some());
        let r = reasoning.unwrap();
        assert!(r.contains("思考：不要剥离 <think 标签 否则坏"));
        assert_eq!(text_out.trim(), "后文");
        assert_eq!(depth.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // ── clean_tag_remnants（think + BUILTIN_TOOL_TAGS + extra_tags）──────────

    #[test]
    fn clean_tag_remnants_removes_full_close_tags() {
        // 完整闭合 + built-in tool 标签：非 MiniMax（extra 为空）下残余闭合被剥除
        assert_eq!(clean_tag_remnants("text</think>", &[]), "text");
        assert_eq!(
            clean_tag_remnants("a</invoke>b</command>c</parameter>d</tool_call>e", &[]),
            "abcde"
        );
    }

    #[test]
    fn clean_tag_remnants_removes_close_with_space() {
        // '>' 前空白形态：</x >（单空格）
        assert_eq!(clean_tag_remnants("text</think >", &[]), "text");
        assert_eq!(clean_tag_remnants("a</tool_call >b</invoke >c", &[]), "abc");
    }

    #[test]
    fn clean_tag_remnants_removes_partial_close() {
        // 跨 chunk 截断：缺 '>' 的残余片段
        assert_eq!(clean_tag_remnants("text</tool_call", &[]), "text");
        assert_eq!(clean_tag_remnants("text</think", &[]), "text");
        assert_eq!(
            clean_tag_remnants("a</invoke b</command c</parameter d</tool_call", &[]),
            "a b c d"
        );
    }

    #[test]
    fn clean_tag_remnants_handles_extra_tags() {
        // provider 声明 extra_tags：完整闭合 / '>' 前空白 / 截断 各形态
        assert_eq!(
            clean_tag_remnants("a</function_call>b", &["function_call"]),
            "ab"
        );
        assert_eq!(clean_tag_remnants("a</tool >b", &["tool"]), "ab");
        assert_eq!(clean_tag_remnants("a</action", &["action"]), "a");
        // 与 think + built-in 标签混合
        assert_eq!(
            clean_tag_remnants("x</think>y</tool_call>z</action", &["action"]),
            "xyz"
        );
    }

    #[test]
    fn clean_tag_remnants_leaves_plain_text_untouched() {
        // 无标签正文不受影响（普通 replace，无边界折叠）
        let input = "普通正文 </html 讨论 </div> 标签";
        assert_eq!(clean_tag_remnants(input, &["function_call"]), input);
    }

    // ── process_text_delta + extra_tags（provider 声明 function_call 剥离）────

    #[test]
    fn process_delta_strips_extra_function_call_block() {
        use std::sync::atomic::AtomicU32;
        let depth = AtomicU32::new(0);
        // 无 think 块：extra 标签整块剥离
        let (reasoning, text_out) = process_text_delta(
            "hi <function_call>{\"name\":\"x\"}</function_call> there",
            &depth,
            &["function_call", "tool", "action"],
        );
        assert!(reasoning.is_none());
        assert_eq!(text_out, "hi  there");
        assert_eq!(depth.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn process_delta_extra_tags_with_think_block() {
        use std::sync::atomic::AtomicU32;
        let depth = AtomicU32::new(0);
        // think 块拆离 + extra 标签在 content 侧被剥离
        let (reasoning, text_out) = process_text_delta(
            "前 <think>思考</think><function_call>{\"name\":\"x\"}</function_call>后",
            &depth,
            &["function_call", "tool", "action"],
        );
        assert!(reasoning.is_some());
        assert_eq!(reasoning.unwrap(), "思考");
        assert_eq!(text_out, "前 后");
        assert_eq!(depth.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    // ── plugin_root / workspace_root 运行时解析 ─────────────────────

    /// 允许创建时，候选应被创建并通过写探测（探测文件不得残留）。
    #[test]
    fn plugin_candidate_creates_when_allowed() {
        let dir = std::env::temp_dir().join(format!("nuphus_pr_create_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let c = PluginRootCandidate {
            path: dir.clone(),
            source: "test",
            create: true,
        };
        assert!(candidate_usable(&c), "create=true 且路径可写时应通过");
        assert!(dir.is_dir(), "目录应被创建");
        assert!(
            !dir.join(".nuphus-write-probe").exists(),
            "写探测文件应被清理，不能留在目录里"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// create=false 时，不存在的目录必须被拒绝且不得被创建
    /// （这条守的是"便携包候选不能凭空造目录"——否则 dev 下会在 target/debug 里
    /// 造出 plugin/ 并抢走解析结果）。
    #[test]
    fn plugin_candidate_rejects_missing_dir_when_create_false() {
        let dir = std::env::temp_dir().join(format!("nuphus_pr_missing_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let c = PluginRootCandidate {
            path: dir.clone(),
            source: "test",
            create: false,
        };
        assert!(
            !candidate_usable(&c),
            "不存在的目录在 create=false 时必须被拒绝"
        );
        assert!(!dir.exists(), "create=false 不得创建目录");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归护栏：在源码检出内运行时，plugin 根必须仍是仓库的 plugin/。
    /// 若这条挂了，说明开发/测试环境的共享状态被改到了用户数据目录——
    /// 那是破坏性变更，必须先修这里再发版。
    ///
    /// 护栏只断言**决策函数在「无显式覆盖」下**的结果，不读开发机的真实环境：
    /// `NUPHUS_PLUGIN_DIR` / `NUPHUS_WORKSPACE` 是既定的最高优先级覆盖
    /// （见 `plugin_root_explicit_override_wins`），开发机上为安装版设过它之后，
    /// 直接断言 `plugin_root()` 就会红 —— 那是把「开发机配置」当成了「代码行为」，
    /// 属隔离性缺陷而非行为 bug。
    #[test]
    fn plugin_root_stays_repo_plugin_in_dev_checkout() {
        let dev_root =
            dev_checkout_root().expect("测试应跑在源码检出内（编译期工作区根下应有 Cargo.toml）");

        // 无显式覆盖：源码检出优先于 exe 同级与用户数据目录
        let candidates = plugin_root_candidates(
            None,
            None,
            Some(&dev_root),
            Some(Path::new("C:/nonexistent/exe-dir")),
            Path::new("C:/nonexistent/data-dir/plugin"),
        );
        assert_eq!(
            candidates.first().map(|c| c.source),
            Some("dev-checkout"),
            "无显式覆盖时，源码检出必须是第一优先级"
        );

        let picked = pick_usable_root(&candidates).expect("源码检出内应解析出可写的 plugin 根");
        assert_eq!(
            picked,
            dev_root.join("plugin"),
            "plugin 根应指向仓库 plugin/"
        );
        // workspace_root() 即 plugin 根的父目录；这里对解析结果断言同一关系，
        // 避免依赖 OnceLock 缓存与真实环境变量。
        assert_eq!(
            picked.parent(),
            Some(dev_root.as_path()),
            "workspace_root 应仍是仓库根"
        );
    }

    /// 显式覆盖是最高优先级（用户明确指定 → 优先，且允许创建）。
    ///
    /// 这条正是开发机上原护栏会红的根源：设了 `NUPHUS_PLUGIN_DIR` 之后源码检出
    /// 不再胜出 —— 这是既定语义，不是 bug。
    #[test]
    fn plugin_root_explicit_override_wins() {
        let dev_root = Path::new("C:/dev/nuphus");
        let data_dir = Path::new("C:/data/nuphus/plugin");

        let cs = plugin_root_candidates(
            Some("D:/custom/plugin".to_string()),
            None,
            Some(dev_root),
            None,
            data_dir,
        );
        assert_eq!(cs[0].source, "NUPHUS_PLUGIN_DIR");
        assert_eq!(cs[0].path, PathBuf::from("D:/custom/plugin"));
        assert!(
            cs[0].create,
            "显式覆盖必须允许创建，否则「配了却被静默忽略」"
        );

        // NUPHUS_WORKSPACE 给的是父目录，plugin 子目录由解析器补上；首尾空白裁掉
        let cs = plugin_root_candidates(
            None,
            Some("  D:/ws  ".to_string()),
            Some(dev_root),
            None,
            data_dir,
        );
        assert_eq!(cs[0].source, "NUPHUS_WORKSPACE");
        assert_eq!(cs[0].path, PathBuf::from("D:/ws").join("plugin"));

        // 空串 / 纯空白等于没配（否则会退化成「当前目录/plugin」）
        let cs = plugin_root_candidates(
            Some("   ".to_string()),
            Some(String::new()),
            Some(dev_root),
            None,
            data_dir,
        );
        assert_eq!(cs[0].source, "dev-checkout");
    }

    /// 发布版（不在源码树内）的兜底顺序：exe 同级优先于用户数据目录，且都不主动创建。
    #[test]
    fn plugin_root_release_fallback_order_is_exe_then_data_dir() {
        let cs = plugin_root_candidates(
            None,
            None,
            None,
            Some(Path::new("C:/app")),
            Path::new("C:/data/nuphus/plugin"),
        );
        assert_eq!(
            cs.iter().map(|c| c.source).collect::<Vec<_>>(),
            vec!["exe-relative", "data-dir"]
        );
        assert!(!cs[0].create, "便携包布局只探测存在性，不得凭空创建");
        assert!(cs[1].create, "用户数据目录是兜底，允许创建");
    }

    /// 源码检出不可用时降级到可写的用户数据目录（真实目录，覆盖 create 分支）。
    #[test]
    fn plugin_root_falls_back_to_writable_data_dir() {
        let dir = std::env::temp_dir().join(format!("nuphus_pr_fallback_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data_plugin = dir.join("plugin");

        let cs = plugin_root_candidates(
            None,
            None,
            Some(Path::new("C:/definitely/not/a/checkout")),
            Some(Path::new("C:/definitely/not/an/exe/dir")),
            &data_plugin,
        );
        assert_eq!(pick_usable_root(&cs), Some(data_plugin.clone()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── handoff / knowledge 路径权威派生 ─────────────────────────────

    /// 开发机（plugin 根在源码检出内，不在 data_dir 之下）：
    /// handoff 仍解析到 `<repo>/.nuphus/handoff`，零迁移。
    #[test]
    fn handoff_root_from_dev_checkout_stays_repo_dot_nuphus() {
        let repo = Path::new("C:/Users/Administrator/Nuphus");
        let data_dir = Path::new("C:/Users/Administrator/AppData/Roaming/.nuphus");
        let root = super::handoff_root_from(&repo.join("plugin"), data_dir);
        assert_eq!(
            root,
            repo.join(".nuphus").join("handoff"),
            "开发机行为必须不变：handoff 仍在仓库 .nuphus/handoff"
        );
    }

    /// 发布版（plugin 根落在 data_dir 之下）：handoff 收敛到 data_dir/handoff，
    /// 不得出现 `.nuphus/.nuphus/handoff` 嵌套。
    #[test]
    fn handoff_root_from_data_dir_plugin_avoids_nested_dot_nuphus() {
        let data_dir = Path::new("C:/Users/x/AppData/Roaming/.nuphus");
        let root = super::handoff_root_from(&data_dir.join("plugin"), data_dir);
        assert_eq!(root, data_dir.join("handoff"));
        assert!(
            !root.to_string_lossy().contains(".nuphus\\.nuphus")
                && !root.to_string_lossy().contains(".nuphus/.nuphus"),
            "不得出现 data_dir 内二次嵌套 .nuphus，实际 {:?}",
            root
        );
    }

    /// docs 根在干净克隆 / 发布版首启里不存在——创建它，而不是让工具报错。
    #[test]
    fn knowledge_docs_root_at_creates_missing_dir() {
        let dir = std::env::temp_dir().join(format!(
            "nuphus-utils-knowledge-{}-{}",
            std::process::id(),
            "docs_root"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let docs = super::knowledge_docs_root_at(&dir);
        assert_eq!(docs, dir.join("knowledge"));
        assert!(
            docs.is_dir(),
            "knowledge 目录缺失时必须由解析侧创建，否则两侧工具只会报「目录找不到」"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 索引目录必须挂在 nuphus_data_dir()/index 单一来源下（Tauri 与 Agent 共用），
    /// 不得从 docs_root 反推两级。
    #[test]
    fn knowledge_index_dir_hangs_under_data_dir() {
        let idx = super::knowledge_index_dir();
        assert_eq!(idx.file_name(), Some(std::ffi::OsStr::new("index")));
        assert_eq!(
            idx.parent(),
            Some(super::nuphus_data_dir().as_path()),
            "索引目录唯一来源 = nuphus_data_dir()/index，禁止从 docs_root 反推"
        );
    }

    // ── 随包只读资产内嵌 / 落盘 ─────────────────────────────────────

    fn seed_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nuphus_seed_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 内嵌表的结构性护栏——这条挂了说明发布版会带上开发机的用户数据。
    #[test]
    fn bundled_assets_exclude_user_state() {
        let assets = bundled_plugin_assets();
        assert!(
            !assets.is_empty(),
            "只读资产表不应为空（build.rs 没收到资产？）"
        );

        // 绝不能出现在表里的前缀：这些是用户/运行时生成的状态，git 也是忽略的。
        // 注：knowledge/nuphus-self/ 是随包政策文档（git 跟踪），已从本清单移除——
        // 它是允许内嵌的只读资产，Agent 提示词在发布版按锚点路径读它。
        const FORBIDDEN: &[&str] = &[
            "workflows/",
            "skills/community/",
            "chat-agents/",
            "custom-agents/",
            "apps/",
            "ui-maps/im/",
            "ui-maps/media/",
            "ui-maps/terminal/",
        ];
        for (rel, bytes) in assets {
            for bad in FORBIDDEN {
                assert!(
                    !rel.starts_with(bad),
                    "用户状态混进了内嵌资产表: {rel}（前缀 {bad}）——\
                     发布版会把开发机数据烤进二进制，必须修 build.rs 的 allowlist"
                );
            }
            assert!(
                !rel.starts_with('/'),
                "资产键应为 plugin/ 下的相对路径: {rel}"
            );
            assert!(!rel.contains(".."), "资产键不应含 ..: {rel}");
            assert!(!rel.contains('\\'), "资产键应统一用正斜杠: {rel}");
            assert!(!bytes.is_empty(), "资产内容不应为空: {rel}");
        }

        // 内置技能必须在内（安装版"一个内置技能都看不到"正是本次要修的缺口）
        assert!(
            assets.iter().any(|(r, _)| r.starts_with("skills/builtin/")),
            "内置技能必须在只读资产表内"
        );
    }

    /// 空目录首启：资产全部落盘，并记录版本。
    #[test]
    fn seed_copies_all_assets_into_empty_root() {
        let dir = seed_test_dir("empty");
        let report = seed_plugin_assets_into(&dir, "1.0.0");
        let total = bundled_plugin_assets().len();

        assert_eq!(report.copied, total, "空目录应写入全部资产");
        assert_eq!(report.skipped, 0);
        assert_eq!(report.failed, 0);
        assert!(report.is_notable());

        // 内容与内嵌表逐字节一致
        for (rel, bytes) in bundled_plugin_assets() {
            let on_disk =
                std::fs::read(dir.join(rel)).unwrap_or_else(|e| panic!("资产未落盘 {rel}: {e}"));
            assert_eq!(&on_disk, bytes, "落盘内容与内嵌不一致: {rel}");
        }
        assert_eq!(
            std::fs::read_to_string(dir.join(".assets-version"))
                .unwrap()
                .trim(),
            "1.0.0"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同版本重启：不重写，且不动用户自己造的文件。
    #[test]
    fn seed_is_idempotent_and_preserves_user_state() {
        let dir = seed_test_dir("idem");
        let total = bundled_plugin_assets().len();
        seed_plugin_assets_into(&dir, "1.0.0");

        // 模拟用户数据：资产清单之外的路径
        let user_file = dir.join("workflows").join("mine.json");
        std::fs::create_dir_all(user_file.parent().unwrap()).unwrap();
        std::fs::write(&user_file, b"{\"user\":true}").unwrap();

        let report = seed_plugin_assets_into(&dir, "1.0.0");
        assert_eq!(report.copied, 0, "同版本不应重复写入");
        assert_eq!(report.refreshed, 0, "同版本不应覆盖");
        assert_eq!(report.skipped, total, "同版本应全部跳过");
        assert!(!report.is_notable(), "无变化时不应打日志");
        assert_eq!(
            std::fs::read(&user_file).unwrap(),
            b"{\"user\":true}",
            "用户文件必须原样保留"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 版本升级同样保留用户修改过的内置文件与自建技能。
    #[test]
    fn seed_refreshes_on_version_change_without_touching_user_state() {
        let dir = seed_test_dir("bump");
        let total = bundled_plugin_assets().len();
        seed_plugin_assets_into(&dir, "1.0.0");

        let user_file = dir
            .join("skills")
            .join("community")
            .join("mine")
            .join("SKILL.md");
        std::fs::create_dir_all(user_file.parent().unwrap()).unwrap();
        std::fs::write(&user_file, b"user skill").unwrap();

        // 改掉一个资产文件，模拟"被改坏了/版本旧了"
        let victim = bundled_plugin_assets()[0].0;
        std::fs::write(dir.join(victim), b"stale").unwrap();

        let report = seed_plugin_assets_into(&dir, "2.0.0");
        assert_eq!(report.refreshed, 0, "应用版本变化不覆盖本地自定义内容");
        assert_eq!(report.skipped, total);
        assert_eq!(report.copied, 0);
        assert_eq!(report.failed, 0);
        assert_eq!(
            std::fs::read(dir.join(victim)).unwrap(),
            b"stale",
            "版本升级不能覆盖用户改过的内置资产"
        );
        assert_eq!(
            std::fs::read(&user_file).unwrap(),
            b"user skill",
            "版本升级也不得动用户状态"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".assets-version"))
                .unwrap()
                .trim(),
            "2.0.0"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_refreshes_changed_content_even_when_app_version_does_not_change() {
        let dir = seed_test_dir("same-version-new-assets");
        let old: &[(&str, &[u8])] = &[("skills/builtin/demo/SKILL.md", b"old instruction")];
        let new: &[(&str, &[u8])] = &[("skills/builtin/demo/SKILL.md", b"semantic first")];
        assert_eq!(seed_plugin_assets_with(&dir, "1.0.0", old).copied, 1);
        let report = seed_plugin_assets_with(&dir, "1.0.0", new);
        assert_eq!(report.refreshed, 1);
        assert_eq!(std::fs::read(dir.join(new[0].0)).unwrap(), new[0].1);
        assert_eq!(seed_plugin_assets_with(&dir, "1.0.0", new).skipped, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seed_never_adopts_local_edits_as_a_replaceable_baseline() {
        let dir = seed_test_dir("custom-asset");
        let old: &[(&str, &[u8])] = &[("skills/builtin/demo/SKILL.md", b"original")];
        let new: &[(&str, &[u8])] = &[("skills/builtin/demo/SKILL.md", b"updated")];
        seed_plugin_assets_with(&dir, "1", old);
        let path = dir.join(old[0].0);
        std::fs::write(&path, b"my customization").unwrap();
        for version in ["1", "2", "3"] {
            assert_eq!(seed_plugin_assets_with(&dir, version, new).skipped, 1);
            assert_eq!(std::fs::read(&path).unwrap(), b"my customization");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn asset_identity_is_portable_and_unknown_legacy_files_are_preserved() {
        assert_eq!(
            asset_fingerprint(b"line 1\r\nline 2\r\n"),
            asset_fingerprint(b"line 1\nline 2\n")
        );
        let dir = seed_test_dir("legacy-custom");
        let asset: &[(&str, &[u8])] = &[("unknown.txt", b"bundled")];
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("unknown.txt"), b"existing customization").unwrap();
        assert_eq!(seed_plugin_assets_with(&dir, "2", asset).skipped, 1);
        assert_eq!(
            std::fs::read(dir.join("unknown.txt")).unwrap(),
            b"existing customization"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
