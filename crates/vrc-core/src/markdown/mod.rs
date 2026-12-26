//! Pure-Rust, zero-dependency lightweight Markdown AST and HTML-to-Markdown utilities.
//!
//! This module is intentionally decoupled from any UI toolkit or business
//! feature (such as the updater). It parses a curated, readable Markdown
//! subset directly into a small nested syntax tree ([`MarkdownBlock`] +
//! [`InlineNode`]) with native CJK emphasis support, and provides
//! [`html_to_markdown`] to normalize rendered HTML fragments into the same
//! Markdown representation.

mod html;

pub use html::html_to_markdown;

/// Maximum visual nesting depth for list items (`0..=2`) so deeply nested
/// lists remain legible inside compact UI viewports.
pub const MAX_LIST_DEPTH: u8 = 2;

/// Recursion depth cap for nested inline constructs (`Strong`, `Emphasis`, `Link`, etc.).
const MAX_INLINE_DEPTH: usize = 8;

/// Structural category of a parsed Markdown block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum MarkdownBlockKind {
    /// Level-1 heading (`# ...`).
    Heading1 = 0,
    /// Level-2 heading (`## ...`).
    Heading2 = 1,
    /// Level-3 or deeper heading (`### ...`).
    Heading3 = 2,
    /// Standard body paragraph.
    Paragraph = 3,
    /// Unordered list item (`- `, `* `, `+ `).
    Bullet = 4,
    /// Ordered list item (`1. `, `2. `, ...).
    Ordered = 5,
    /// Block quote (`> ...`).
    Quote = 6,
    /// Horizontal rule (`---`, `***`, `___`).
    Divider = 7,
    /// Fenced code block (` ``` ... ``` ` or `~~~ ... ~~~`).
    CodeBlock = 8,
}

/// A node in the parsed inline Markdown syntax tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineNode {
    /// Plain literal text with backslash escapes already resolved.
    Text(String),
    /// Inline code span (`` `...` `` or `` ``...`` ``).
    Code(String),
    /// Bold emphasis (`**...**` or non-intraword `__...__`).
    Strong(Vec<InlineNode>),
    /// Italic emphasis (`*...*`).
    Emphasis(Vec<InlineNode>),
    /// Strikethrough (`~~...~~`).
    Strike(Vec<InlineNode>),
    /// Hyperlink (`[children](url)`).
    Link {
        /// Destination URL.
        url: String,
        /// Styled label nodes inside `[...]`.
        children: Vec<InlineNode>,
    },
}

/// A single parsed block from a Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownBlock {
    /// Structural kind of this block.
    pub kind: MarkdownBlockKind,
    /// Zero-based visual nesting depth (`0..=MAX_LIST_DEPTH`) for list items.
    pub depth: u8,
    /// Ordered-list prefix such as `"1."`, or empty for other block kinds.
    pub marker: String,
    /// Parsed inline syntax tree for rich-text renderers.
    pub inlines: Vec<InlineNode>,
    /// Plain-text representation used for headings, code blocks, and fallbacks.
    pub plain_text: String,
}

/// Parse a Markdown document into an ordered list of structured [`MarkdownBlock`]s.
///
/// Supported block syntax:
/// - Headings: `#`, `##`, `###` (`####`..`######` map to [`MarkdownBlockKind::Heading3`])
/// - Unordered lists: `- `, `* `, `+ ` with up to 3 visual nesting levels
/// - Ordered lists: `1. `, `1) `, ... with up to 3 visual nesting levels
/// - Block quotes: `> ...` (adjacent quote lines merge into one block)
/// - Horizontal rules: `---`, `***`, `___` (3 or more matching characters)
/// - Fenced code blocks: ```` ``` ```` or `~~~`
/// - Paragraphs separated by blank lines
///
/// HTML comments (`<!-- ... -->`) are stripped; unsupported block constructs
/// degrade cleanly into paragraphs without failing.
pub fn parse_markdown(markdown: &str) -> Vec<MarkdownBlock> {
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut blocks: Vec<MarkdownBlock> = Vec::new();
    let mut list_indents: Vec<usize> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Skip standalone HTML comment blocks (`<!-- ... -->`).
        if trimmed.starts_with("<!--") {
            while i < lines.len() {
                let has_end = lines[i].contains("-->");
                i += 1;
                if has_end {
                    break;
                }
            }
            continue;
        }

        // Fenced code block (``` or ~~~).
        if let Some((fence_ch, fence_len)) = detect_code_fence(trimmed) {
            list_indents.clear();
            let mut code_lines = Vec::new();
            i += 1;
            while i < lines.len() {
                let candidate = lines[i].trim();
                if is_closing_fence(candidate, fence_ch, fence_len) {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            let code_text = code_lines.join("\n").trim_end_matches('\n').to_string();
            if !code_text.is_empty() {
                blocks.push(MarkdownBlock {
                    kind: MarkdownBlockKind::CodeBlock,
                    depth: 0,
                    marker: String::new(),
                    inlines: Vec::new(),
                    plain_text: code_text,
                });
            }
            continue;
        }

        // Horizontal rule (---, ***, ___).
        if is_horizontal_rule(trimmed) {
            list_indents.clear();
            blocks.push(MarkdownBlock {
                kind: MarkdownBlockKind::Divider,
                depth: 0,
                marker: String::new(),
                inlines: Vec::new(),
                plain_text: String::new(),
            });
            i += 1;
            continue;
        }

        // ATX Heading (#, ##, ###...).
        if let Some((kind, content)) = parse_atx_heading(trimmed) {
            list_indents.clear();
            push_inline_block(&mut blocks, kind, 0, String::new(), &content);
            i += 1;
            continue;
        }

        // Block quote (> ...), merging consecutive quote lines.
        if let Some(first_quote) = strip_blockquote_prefix(trimmed) {
            list_indents.clear();
            let mut parts = Vec::new();
            if !first_quote.is_empty() {
                parts.push(first_quote.to_string());
            }
            i += 1;
            while i < lines.len() {
                let next_trimmed = lines[i].trim();
                if let Some(rest) = strip_blockquote_prefix(next_trimmed) {
                    if !rest.is_empty() {
                        parts.push(rest.to_string());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            let joined = parts.join(" ");
            push_inline_block(&mut blocks, MarkdownBlockKind::Quote, 0, String::new(), &joined);
            continue;
        }

        // Unordered or ordered list item with soft-wrapped continuation lines.
        if let Some(item) = parse_list_item(line) {
            let depth = resolve_list_depth(&mut list_indents, item.indent);
            let mut parts = vec![item.content.to_string()];
            i += 1;

            while i < lines.len() {
                let next = lines[i];
                let next_trimmed = next.trim();
                if next_trimmed.is_empty() || starts_new_block(next, next_trimmed) {
                    break;
                }
                parts.push(next_trimmed.to_string());
                i += 1;
            }

            let joined = parts.join(" ");
            push_inline_block(&mut blocks, item.kind, depth, item.marker, &joined);
            continue;
        }

        // Standard paragraph: collect consecutive non-block lines.
        list_indents.clear();
        let mut parts = vec![trimmed.to_string()];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let next_trimmed = next.trim();
            if next_trimmed.is_empty() || starts_new_block(next, next_trimmed) {
                break;
            }
            parts.push(next_trimmed.to_string());
            i += 1;
        }
        let joined = parts.join(" ");
        push_inline_block(&mut blocks, MarkdownBlockKind::Paragraph, 0, String::new(), &joined);
    }

    blocks
}

/// Parse a single block's inline Markdown into a nested [`InlineNode`] tree.
///
/// Supports backslash escapes, inline code spans (single or multi-backtick),
/// links `[label](url)`, image-to-alt degradation `![alt](url)`, bold+italic
/// `***...***`, bold `**...**` / `__...__`, italic `*...*`, and strikethrough
/// `~~...~~`. Delimiters work natively next to CJK characters and punctuation
/// without requiring surrounding spaces.
pub fn parse_inlines(input: &str) -> Vec<InlineNode> {
    parse_inlines_rec(input, 0, false)
}

/// Flatten an [`InlineNode`] tree into trimmed plain text.
pub fn plain_text_of_inlines(nodes: &[InlineNode]) -> String {
    let mut out = String::new();
    collect_plain_text(nodes, &mut out);
    out.trim().to_string()
}

/// Return the length of the longest contiguous run of `` ` `` characters in `s`.
pub fn max_backtick_run(s: &str) -> usize {
    let mut best = 0usize;
    let mut cur = 0usize;
    for b in s.bytes() {
        if b == b'`' {
            cur += 1;
            if cur > best {
                best = cur;
            }
        } else {
            cur = 0;
        }
    }
    best
}

fn push_inline_block(
    blocks: &mut Vec<MarkdownBlock>,
    kind: MarkdownBlockKind,
    depth: u8,
    marker: String,
    raw: &str,
) {
    let inlines = parse_inlines(raw);
    let plain_text = plain_text_of_inlines(&inlines);
    if !plain_text.is_empty() {
        blocks.push(MarkdownBlock {
            kind,
            depth,
            marker,
            inlines,
            plain_text,
        });
    }
}

fn collect_plain_text(nodes: &[InlineNode], out: &mut String) {
    for node in nodes {
        match node {
            InlineNode::Text(s) | InlineNode::Code(s) => out.push_str(s),
            InlineNode::Strong(children)
            | InlineNode::Emphasis(children)
            | InlineNode::Strike(children)
            | InlineNode::Link { children, .. } => collect_plain_text(children, out),
        }
    }
}

fn push_text(nodes: &mut Vec<InlineNode>, s: &str) {
    if s.is_empty() {
        return;
    }
    if let Some(InlineNode::Text(last)) = nodes.last_mut() {
        last.push_str(s);
    } else {
        nodes.push(InlineNode::Text(s.to_string()));
    }
}

fn push_char(nodes: &mut Vec<InlineNode>, ch: char) {
    if let Some(InlineNode::Text(last)) = nodes.last_mut() {
        last.push(ch);
    } else {
        nodes.push(InlineNode::Text(ch.to_string()));
    }
}

fn extend_nodes(nodes: &mut Vec<InlineNode>, extra: Vec<InlineNode>) {
    for node in extra {
        match node {
            InlineNode::Text(s) => push_text(nodes, &s),
            other => nodes.push(other),
        }
    }
}

fn parse_inlines_rec(input: &str, depth: usize, in_link: bool) -> Vec<InlineNode> {
    if depth >= MAX_INLINE_DEPTH {
        return if input.is_empty() {
            Vec::new()
        } else {
            vec![InlineNode::Text(input.to_string())]
        };
    }

    let mut nodes: Vec<InlineNode> = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];

        // 1. Backslash escape for ASCII punctuation (`\*`, `\[`, `\<`, `` \` ``, `\\`, ...).
        if b == b'\\' && i + 1 < bytes.len() {
            let next = input[i + 1..].chars().next().unwrap();
            if next.is_ascii_punctuation() {
                push_char(&mut nodes, next);
                i += 1 + next.len_utf8();
                continue;
            }
        }

        // 2. Inline HTML comment (`<!-- ... -->`).
        if b == b'<' && input[i..].starts_with("<!--") {
            if let Some(rel_end) = input[i + 4..].find("-->") {
                i += 4 + rel_end + 3;
                continue;
            }
        }

        // 3. Inline code span (`...` or ``...``).
        if b == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_count = i - start;
            if let Some(rel_end) = find_matching_backticks(&input[i..], tick_count) {
                let raw_code = &input[i..i + rel_end];
                // CommonMark strips one matching pair of outer spaces when the span
                // is non-blank and starts and ends with a space (e.g. `` `edge` ``).
                let code = if raw_code.len() >= 2
                    && raw_code.starts_with(' ')
                    && raw_code.ends_with(' ')
                    && raw_code.bytes().any(|c| c != b' ')
                {
                    &raw_code[1..raw_code.len() - 1]
                } else {
                    raw_code
                };
                nodes.push(InlineNode::Code(code.to_string()));
                i += rel_end + tick_count;
                continue;
            }
            push_text(&mut nodes, &input[start..i]);
            continue;
        }

        // 4. Inline image `![alt](url)` -> degrade to parsed `alt` nodes.
        if b == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some((alt, _url, consumed)) = parse_bracketed_link(&input[i + 1..]) {
                extend_nodes(&mut nodes, parse_inlines_rec(alt, depth + 1, in_link));
                i += 1 + consumed;
                continue;
            }
        }

        // 5. Hyperlink `[label](url)` (nested links degrade to their parsed label).
        if b == b'[' {
            if let Some((label, url, consumed)) = parse_bracketed_link(&input[i..]) {
                let children = parse_inlines_rec(label, depth + 1, true);
                let url = url.trim();
                if !in_link && !url.is_empty() && !children.is_empty() {
                    nodes.push(InlineNode::Link {
                        url: url.to_string(),
                        children,
                    });
                } else {
                    extend_nodes(&mut nodes, children);
                }
                i += consumed;
                continue;
            }
        }

        // 6. Bold+italic (`***...***`).
        if b == b'*' && bytes.get(i + 1) == Some(&b'*') && bytes.get(i + 2) == Some(&b'*') {
            if let Some(rel_end) = find_closing_delim(&input[i + 3..], "***") {
                let inner = &input[i + 3..i + 3 + rel_end];
                if is_valid_emphasis_inner(inner) {
                    let children = parse_inlines_rec(inner, depth + 1, in_link);
                    nodes.push(InlineNode::Strong(vec![InlineNode::Emphasis(children)]));
                    i += 6 + rel_end;
                    continue;
                }
            }
        }

        // 7. Bold (`**...**`), strikethrough (`~~...~~`), or non-intraword `__...__`.
        if matches!(b, b'*' | b'~' | b'_') && bytes.get(i + 1) == Some(&b) {
            let delim = &input[i..i + 2];
            let prev_is_word = input[..i].chars().last().is_some_and(char::is_alphanumeric);
            if b != b'_' || !prev_is_word {
                if let Some(rel_end) = find_closing_delim(&input[i + 2..], delim) {
                    let inner = &input[i + 2..i + 2 + rel_end];
                    if is_valid_emphasis_inner(inner) {
                        let children = parse_inlines_rec(inner, depth + 1, in_link);
                        let node = if b == b'~' {
                            InlineNode::Strike(children)
                        } else {
                            InlineNode::Strong(children)
                        };
                        nodes.push(node);
                        i += 4 + rel_end;
                        continue;
                    }
                }
            }
        }

        // 8. Single `*` italic emphasis (preserving `3 * 4` spacing and `**` runs).
        if b == b'*' && bytes.get(i + 1) != Some(&b'*') {
            if let Some(rel_end) = find_closing_single_star(&input[i + 1..]) {
                let inner = &input[i + 1..i + 1 + rel_end];
                if is_valid_emphasis_inner(inner) {
                    let children = parse_inlines_rec(inner, depth + 1, in_link);
                    nodes.push(InlineNode::Emphasis(children));
                    i += 2 + rel_end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        push_char(&mut nodes, ch);
        i += ch.len_utf8();
    }

    nodes
}

fn is_valid_emphasis_inner(inner: &str) -> bool {
    !inner.is_empty()
        && !inner.starts_with(char::is_whitespace)
        && !inner.ends_with(char::is_whitespace)
}

/// Find the byte offset of the matching closing delimiter (`***`, `**`, `~~`, `__`),
/// skipping backslash escapes, inline code spans, and bracketed links/images.
///
/// For `**`, tracks whether an inner single-`*` italic span is currently open so
/// `**bold *italic***` leaves the first `*` for the inner italic while adjacent
/// spans like `**bold***italic*` or `**a****b**` close at the start of the run.
/// For `__`, rejects intraword candidates followed by an alphanumeric character
/// and continues scanning for a valid closing delimiter.
fn find_closing_delim(haystack: &str, delim: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let dbyte = delim.as_bytes()[0];
    let dlen = delim.len();
    let mut inner_single_star_open = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next = haystack[i + 1..].chars().next().unwrap();
            i += 1 + next.len_utf8();
            continue;
        }
        if b == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_count = i - start;
            if let Some(rel_end) = find_matching_backticks(&haystack[i..], tick_count) {
                i += rel_end + tick_count;
            }
            continue;
        }
        if b == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some((_, _, consumed)) = parse_bracketed_link(&haystack[i + 1..]) {
                i += 1 + consumed;
                continue;
            }
        }
        if b == b'[' {
            if let Some((_, _, consumed)) = parse_bracketed_link(&haystack[i..]) {
                i += consumed;
                continue;
            }
        }
        if b == dbyte {
            let run_start = i;
            while i < bytes.len() && bytes[i] == dbyte {
                i += 1;
            }
            let run_len = i - run_start;
            if dbyte == b'*' && dlen == 2 && run_len == 1 {
                if !inner_single_star_open {
                    if haystack[i..].chars().next().is_some_and(|c| !c.is_whitespace()) {
                        inner_single_star_open = true;
                    }
                } else if !haystack[..run_start].ends_with(char::is_whitespace) {
                    inner_single_star_open = false;
                }
                continue;
            }
            if run_len >= dlen {
                // Only reserve the leading `*` for an open inner italic (`**bold *italic***`).
                let reserve_inner_star = dbyte == b'*'
                    && dlen == 2
                    && inner_single_star_open
                    && run_len >= 3
                    && !haystack[..run_start].ends_with(char::is_whitespace);
                let candidate = if reserve_inner_star {
                    run_start + 1
                } else {
                    run_start
                };
                let inner = &haystack[..candidate];
                let after_close = &haystack[candidate + dlen..];
                let intraword_underscore = dbyte == b'_'
                    && after_close
                        .chars()
                        .next()
                        .is_some_and(char::is_alphanumeric);
                if !inner.is_empty()
                    && !inner.ends_with(char::is_whitespace)
                    && !intraword_underscore
                {
                    return Some(candidate);
                }
            }
            continue;
        }
        let ch = haystack[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    None
}

/// Find a closing single `*`, skipping backslash escapes, inline code spans,
/// bracketed links/images, and nested `**` bold pairs inside the italic span.
///
/// Tracks whether an inner `**` bold span is currently open so `*italic **bold***`
/// closes the inner bold before the outer italic, while `*italic***bold**` closes
/// the italic at the first `*` of the run.
fn find_closing_single_star(haystack: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut inner_bold_open = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next = haystack[i + 1..].chars().next().unwrap();
            i += 1 + next.len_utf8();
            continue;
        }
        if b == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_count = i - start;
            if let Some(rel_end) = find_matching_backticks(&haystack[i..], tick_count) {
                i += rel_end + tick_count;
            }
            continue;
        }
        if b == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some((_, _, consumed)) = parse_bracketed_link(&haystack[i + 1..]) {
                i += 1 + consumed;
                continue;
            }
        }
        if b == b'[' {
            if let Some((_, _, consumed)) = parse_bracketed_link(&haystack[i..]) {
                i += consumed;
                continue;
            }
        }
        if b == b'*' {
            let run_start = i;
            while i < bytes.len() && bytes[i] == b'*' {
                i += 1;
            }
            let run_len = i - run_start;
            if run_len == 2 {
                if !inner_bold_open {
                    if haystack[i..].chars().next().is_some_and(|c| !c.is_whitespace()) {
                        inner_bold_open = true;
                    }
                } else if !haystack[..run_start].ends_with(char::is_whitespace) {
                    inner_bold_open = false;
                }
                continue;
            }
            let reserve_inner_bold = inner_bold_open
                && run_len >= 3
                && !haystack[..run_start].ends_with(char::is_whitespace);
            let candidate = if reserve_inner_bold {
                run_start + 2
            } else {
                run_start
            };
            let inner = &haystack[..candidate];
            if !inner.is_empty() && !inner.ends_with(char::is_whitespace) {
                return Some(candidate);
            }
            continue;
        }
        let ch = haystack[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    None
}

fn find_matching_backticks(haystack: &str, tick_count: usize) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - start == tick_count {
                return Some(start);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Parse `[label](url)` starting at byte 0, returning `(label, url, consumed_bytes)`.
/// Respects backslash escapes and inline code spans inside `[...]` and balanced
/// parentheses inside `(url)`.
fn parse_bracketed_link(s: &str) -> Option<(&str, &str, usize)> {
    if !s.starts_with('[') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut close_bracket = None;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => {
                let next = s[i + 1..].chars().next().unwrap();
                i += 1 + next.len_utf8();
                continue;
            }
            b'`' => {
                let start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let tick_count = i - start;
                if let Some(rel_end) = find_matching_backticks(&s[i..], tick_count) {
                    i += rel_end + tick_count;
                }
                continue;
            }
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_bracket = Some(i);
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }

    let close_bracket = close_bracket?;
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }

    let mut paren_depth = 0usize;
    let mut close_paren = None;
    let mut j = close_bracket + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' if j + 1 < bytes.len() => {
                let next = s[j + 1..].chars().next().unwrap();
                j += 1 + next.len_utf8();
                continue;
            }
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                if paren_depth == 0 {
                    close_paren = Some(j);
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }

    let close_paren = close_paren?;
    let label = &s[1..close_bracket];
    let url = &s[close_bracket + 2..close_paren];
    Some((label, url, close_paren + 1))
}

struct ParsedListItem<'a> {
    kind: MarkdownBlockKind,
    indent: usize,
    marker: String,
    content: &'a str,
}

fn starts_new_block(raw_line: &str, trimmed: &str) -> bool {
    trimmed.starts_with("<!--")
        || detect_code_fence(trimmed).is_some()
        || is_horizontal_rule(trimmed)
        || parse_atx_heading(trimmed).is_some()
        || strip_blockquote_prefix(trimmed).is_some()
        || parse_list_item(raw_line).is_some()
}

fn detect_code_fence(trimmed: &str) -> Option<(char, usize)> {
    let fence_ch = match trimmed.as_bytes().first().copied()? {
        b'`' => '`',
        b'~' => '~',
        _ => return None,
    };
    let fence_len = trimmed.bytes().take_while(|&b| b == fence_ch as u8).count();
    if fence_len < 3 {
        return None;
    }
    if fence_ch == '`' && trimmed[fence_len..].contains('`') {
        return None;
    }
    Some((fence_ch, fence_len))
}

fn is_closing_fence(trimmed: &str, fence_ch: char, open_len: usize) -> bool {
    let count = trimmed.bytes().take_while(|&b| b == fence_ch as u8).count();
    count >= open_len && trimmed[count..].trim().is_empty()
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if matches!(ch, '-' | '*' | '_') {
            if let Some(m) = marker {
                if m != ch {
                    return false;
                }
            } else {
                marker = Some(ch);
            }
            count += 1;
        } else {
            return false;
        }
    }
    count >= 3
}

fn parse_atx_heading(trimmed: &str) -> Option<(MarkdownBlockKind, String)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let mut content = rest.trim();
    if let Some(stripped) = content.strip_suffix('#') {
        let without_hashes = stripped.trim_end_matches('#');
        if without_hashes.is_empty() || without_hashes.ends_with(char::is_whitespace) {
            content = without_hashes.trim_end();
        }
    }
    let kind = match hashes {
        1 => MarkdownBlockKind::Heading1,
        2 => MarkdownBlockKind::Heading2,
        _ => MarkdownBlockKind::Heading3,
    };
    Some((kind, content.to_string()))
}

fn strip_blockquote_prefix(trimmed: &str) -> Option<&str> {
    let rest = trimmed.strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest).trim())
}

fn parse_list_item(line: &str) -> Option<ParsedListItem<'_>> {
    let mut indent = 0usize;
    let mut byte_idx = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => {
                indent += 1;
                byte_idx += 1;
            }
            '\t' => {
                indent += 2;
                byte_idx += 1;
            }
            _ => break,
        }
    }
    let rest = &line[byte_idx..];

    if let Some(first) = rest.bytes().next() {
        if matches!(first, b'-' | b'*' | b'+')
            && rest
                .as_bytes()
                .get(1)
                .is_some_and(|&b| b == b' ' || b == b'\t')
        {
            return Some(ParsedListItem {
                kind: MarkdownBlockKind::Bullet,
                indent,
                marker: String::new(),
                content: rest[2..].trim(),
            });
        }
    }

    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=4).contains(&digits) {
        let after_digits = &rest[digits..];
        if (after_digits.starts_with(". ")
            || after_digits.starts_with(".\t")
            || after_digits.starts_with(") ")
            || after_digits.starts_with(")\t"))
            && after_digits.len() >= 2
        {
            let num = &rest[..digits];
            return Some(ParsedListItem {
                kind: MarkdownBlockKind::Ordered,
                indent,
                marker: format!("{num}."),
                content: after_digits[2..].trim(),
            });
        }
    }

    None
}

fn resolve_list_depth(indent_stack: &mut Vec<usize>, indent: usize) -> u8 {
    while let Some(&top) = indent_stack.last() {
        if indent < top {
            indent_stack.pop();
        } else {
            break;
        }
    }
    if indent_stack.last().copied() != Some(indent) {
        indent_stack.push(indent);
    }
    let depth = indent_stack.len().saturating_sub(1);
    depth.min(usize::from(MAX_LIST_DEPTH)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_lists_quotes_dividers_code_and_paragraphs() {
        let md = "\
<!-- auto-generated header comment -->
# v1.2.0

---

## 新增功能

- **多服务商模型管理与第三方 ASR 协议支持：**
  - 控制台「模型设置」新增 **管理服务商** 弹窗。
  - 语音识别新增 **Deepgram** 与 OpenAI 兼容 `/audio/transcriptions` 协议。
    - 三级嵌套说明
- **手动打字**：同步触发 `/chatbox/typing` 气泡。

### 升级步骤

1. 点击「立即更新」
2. 等待程序自动重启
   并保留原有配置

> 注意：旧版自定义模型配置会自动迁移，无需重新填写。

```json
{\"version\": \"1.2.0\"}
```

感谢使用 [VRCMuteHelper](https://github.com/Remilia-Scarlet/VRCMuteHelper)！
";
        let blocks = parse_markdown(md);

        assert_eq!(blocks[0].kind, MarkdownBlockKind::Heading1);
        assert_eq!(blocks[0].plain_text, "v1.2.0");

        assert_eq!(blocks[1].kind, MarkdownBlockKind::Divider);

        assert_eq!(blocks[2].kind, MarkdownBlockKind::Heading2);
        assert_eq!(blocks[2].plain_text, "新增功能");

        assert_eq!(blocks[3].kind, MarkdownBlockKind::Bullet);
        assert_eq!(blocks[3].depth, 0);
        assert!(matches!(
            blocks[3].inlines.first(),
            Some(InlineNode::Strong(_))
        ));

        assert_eq!(blocks[4].kind, MarkdownBlockKind::Bullet);
        assert_eq!(blocks[4].depth, 1);

        assert_eq!(blocks[5].kind, MarkdownBlockKind::Bullet);
        assert_eq!(blocks[5].depth, 1);
        assert!(blocks[5]
            .inlines
            .contains(&InlineNode::Code("/audio/transcriptions".to_string())));

        assert_eq!(blocks[6].kind, MarkdownBlockKind::Bullet);
        assert_eq!(blocks[6].depth, 2);
        assert_eq!(blocks[6].plain_text, "三级嵌套说明");

        assert_eq!(blocks[7].kind, MarkdownBlockKind::Bullet);
        assert_eq!(blocks[7].depth, 0);

        assert_eq!(blocks[8].kind, MarkdownBlockKind::Heading3);
        assert_eq!(blocks[8].plain_text, "升级步骤");

        assert_eq!(blocks[9].kind, MarkdownBlockKind::Ordered);
        assert_eq!(blocks[9].marker, "1.");
        assert_eq!(blocks[9].depth, 0);

        assert_eq!(blocks[10].kind, MarkdownBlockKind::Ordered);
        assert_eq!(blocks[10].marker, "2.");
        assert_eq!(blocks[10].plain_text, "等待程序自动重启 并保留原有配置");

        assert_eq!(blocks[11].kind, MarkdownBlockKind::Quote);
        assert!(blocks[11].plain_text.contains("自动迁移"));

        assert_eq!(blocks[12].kind, MarkdownBlockKind::CodeBlock);
        assert_eq!(blocks[12].plain_text, "{\"version\": \"1.2.0\"}");

        assert_eq!(blocks[13].kind, MarkdownBlockKind::Paragraph);
        assert_eq!(blocks[13].plain_text, "感谢使用 VRCMuteHelper！");
        assert!(blocks[13].inlines.contains(&InlineNode::Link {
            url: "https://github.com/Remilia-Scarlet/VRCMuteHelper".to_string(),
            children: vec![InlineNode::Text("VRCMuteHelper".to_string())],
        }));
    }

    #[test]
    fn four_space_nested_lists_map_to_depth_one_and_clamp_at_max_depth() {
        let md = "- outer\n    - inner\n        - deeper\n            - clamped";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].depth, 0);
        assert_eq!(blocks[1].depth, 1);
        assert_eq!(blocks[2].depth, 2);
        assert_eq!(blocks[3].depth, MAX_LIST_DEPTH);
    }

    #[test]
    fn empty_and_whitespace_only_documents_produce_no_blocks() {
        assert!(parse_markdown("").is_empty());
        assert!(parse_markdown("   \n\r\n\t  ").is_empty());
    }

    #[test]
    fn inline_tree_preserves_nested_cjk_bold_code_links_and_literals() {
        let nodes = parse_inlines(
            "计算 2 ** 3 后新增**「模型设置」**、**[GitHub](https://github.com)发布**、**`config.json`配置**、***「粗斜体」***与~~「旧项」~~",
        );
        assert!(
            nodes.contains(&InlineNode::Strong(vec![InlineNode::Text(
                "「模型设置」".to_string()
            )])),
            "{nodes:?}"
        );
        assert!(
            nodes.contains(&InlineNode::Strong(vec![
                InlineNode::Link {
                    url: "https://github.com".to_string(),
                    children: vec![InlineNode::Text("GitHub".to_string())],
                },
                InlineNode::Text("发布".to_string()),
            ])),
            "{nodes:?}"
        );
        assert!(
            nodes.contains(&InlineNode::Strong(vec![
                InlineNode::Code("config.json".to_string()),
                InlineNode::Text("配置".to_string()),
            ])),
            "{nodes:?}"
        );
        assert!(
            nodes.contains(&InlineNode::Strong(vec![InlineNode::Emphasis(vec![
                InlineNode::Text("「粗斜体」".to_string())
            ])])),
            "{nodes:?}"
        );
        assert!(
            nodes.contains(&InlineNode::Strike(vec![InlineNode::Text(
                "「旧项」".to_string()
            )])),
            "{nodes:?}"
        );
    }

    #[test]
    fn heading_preserves_intraword_underscores_and_bullet_keeps_angle_comparison() {
        let md = "#### 修复 foo__bar__baz 异常 ####\n\n- >500ms 静音自动 **断句**";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].kind, MarkdownBlockKind::Heading3);
        assert_eq!(blocks[0].plain_text, "修复 foo__bar__baz 异常");
        assert_eq!(blocks[1].kind, MarkdownBlockKind::Bullet);
        assert_eq!(
            blocks[1].inlines,
            vec![
                InlineNode::Text(">500ms 静音自动 ".to_string()),
                InlineNode::Strong(vec![InlineNode::Text("断句".to_string())]),
            ]
        );
    }

    #[test]
    fn inline_triple_backtick_line_is_not_a_fence_and_longer_fences_nest_inner_fences() {
        let md = "```inline``` 后接文字\n\n````markdown\n```\nnested\n```\n````\n\n后续正文";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[0].kind, MarkdownBlockKind::Paragraph);
        assert_eq!(blocks[0].plain_text, "inline 后接文字");
        assert_eq!(blocks[1].kind, MarkdownBlockKind::CodeBlock);
        assert_eq!(blocks[1].plain_text, "```\nnested\n```");
        assert_eq!(blocks[2].kind, MarkdownBlockKind::Paragraph);
        assert_eq!(blocks[2].plain_text, "后续正文");
    }

    #[test]
    fn nested_bold_italic_and_multiplication_and_escapes_parse_cleanly() {
        assert_eq!(
            parse_inlines("**bold *italic***"),
            vec![InlineNode::Strong(vec![
                InlineNode::Text("bold ".to_string()),
                InlineNode::Emphasis(vec![InlineNode::Text("italic".to_string())]),
            ])]
        );
        assert_eq!(
            parse_inlines("*italic **bold***"),
            vec![InlineNode::Emphasis(vec![
                InlineNode::Text("italic ".to_string()),
                InlineNode::Strong(vec![InlineNode::Text("bold".to_string())]),
            ])]
        );
        assert_eq!(
            plain_text_of_inlines(&parse_inlines("保留 3 * 4 乘法与 \\*转义\\* 和 ![logo](https://a.com/x.png)")),
            "保留 3 * 4 乘法与 *转义* 和 logo"
        );
    }

    #[test]
    fn adjacent_emphasis_runs_do_not_steal_neighbor_delimiters() {
        assert_eq!(
            parse_inlines("**粗体***斜体*"),
            vec![
                InlineNode::Strong(vec![InlineNode::Text("粗体".to_string())]),
                InlineNode::Emphasis(vec![InlineNode::Text("斜体".to_string())]),
            ]
        );
        assert_eq!(
            parse_inlines("*斜体***粗体**"),
            vec![
                InlineNode::Emphasis(vec![InlineNode::Text("斜体".to_string())]),
                InlineNode::Strong(vec![InlineNode::Text("粗体".to_string())]),
            ]
        );
        assert_eq!(
            parse_inlines("**a****b**"),
            vec![
                InlineNode::Strong(vec![InlineNode::Text("a".to_string())]),
                InlineNode::Strong(vec![InlineNode::Text("b".to_string())]),
            ]
        );
        assert_eq!(
            parse_inlines("~~a~~~~b~~"),
            vec![
                InlineNode::Strike(vec![InlineNode::Text("a".to_string())]),
                InlineNode::Strike(vec![InlineNode::Text("b".to_string())]),
            ]
        );
        assert_eq!(
            parse_inlines("**bold *italic****next*"),
            vec![
                InlineNode::Strong(vec![
                    InlineNode::Text("bold ".to_string()),
                    InlineNode::Emphasis(vec![InlineNode::Text("italic".to_string())]),
                ]),
                InlineNode::Emphasis(vec![InlineNode::Text("next".to_string())]),
            ]
        );
    }

    #[test]
    fn underscore_bold_skips_intraword_underscores_and_links_shield_delimiters() {
        assert_eq!(
            parse_inlines("__修复 foo__bar 异常__"),
            vec![InlineNode::Strong(vec![InlineNode::Text(
                "修复 foo__bar 异常".to_string()
            )])]
        );
        assert_eq!(
            parse_inlines("__a____b__"),
            vec![
                InlineNode::Strong(vec![InlineNode::Text("a".to_string())]),
                InlineNode::Strong(vec![InlineNode::Text("b".to_string())]),
            ]
        );
        assert_eq!(
            parse_inlines("*查看 [glob](https://example.com/a*b) 文档*"),
            vec![InlineNode::Emphasis(vec![
                InlineNode::Text("查看 ".to_string()),
                InlineNode::Link {
                    url: "https://example.com/a*b".to_string(),
                    children: vec![InlineNode::Text("glob".to_string())],
                },
                InlineNode::Text(" 文档".to_string()),
            ])]
        );
        assert_eq!(
            parse_inlines("__查看 [doc](https://example.com/foo__bar/) 文档__"),
            vec![InlineNode::Strong(vec![
                InlineNode::Text("查看 ".to_string()),
                InlineNode::Link {
                    url: "https://example.com/foo__bar/".to_string(),
                    children: vec![InlineNode::Text("doc".to_string())],
                },
                InlineNode::Text(" 文档".to_string()),
            ])]
        );
        assert_eq!(
            parse_inlines("~~查看 [old](https://example.com/~~v1) 文档~~"),
            vec![InlineNode::Strike(vec![
                InlineNode::Text("查看 ".to_string()),
                InlineNode::Link {
                    url: "https://example.com/~~v1".to_string(),
                    children: vec![InlineNode::Text("old".to_string())],
                },
                InlineNode::Text(" 文档".to_string()),
            ])]
        );
    }

    #[test]
    fn nested_links_degrade_inner_link_and_coalesce_adjacent_text() {
        assert_eq!(
            parse_inlines("[outer [inner](https://a.com)](https://b.com)"),
            vec![InlineNode::Link {
                url: "https://b.com".to_string(),
                children: vec![InlineNode::Text("outer inner".to_string())],
            }]
        );
        assert_eq!(
            parse_inlines("含图片 ![logo](https://example.com/logo.png) 的说明"),
            vec![InlineNode::Text("含图片 logo 的说明".to_string())]
        );
    }
}
