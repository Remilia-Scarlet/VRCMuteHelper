//! Pure-Rust lightweight Markdown and HTML-to-Markdown parsing utilities.
//!
//! This module is intentionally decoupled from any UI toolkit or business
//! feature (such as the updater). It parses a curated, readable Markdown
//! subset into structured [`MarkdownBlock`] values and provides
//! [`html_to_markdown`] to normalize rendered HTML fragments into the same
//! Markdown representation.

mod html;

pub use html::html_to_markdown;

/// Maximum visual nesting depth for list items (`0..=2`) so deeply nested
/// lists remain legible inside compact UI viewports.
pub const MAX_LIST_DEPTH: u8 = 2;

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

/// A single parsed block from a Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownBlock {
    /// Structural kind of this block.
    pub kind: MarkdownBlockKind,
    /// Zero-based visual nesting depth (`0..=MAX_LIST_DEPTH`) for list items.
    pub depth: u8,
    /// Ordered-list prefix such as `"1."`, or empty for other block kinds.
    pub marker: String,
    /// Preserved inline Markdown text (bold, italic, strike, inline code, links).
    pub inline_markdown: String,
    /// Plain-text representation with inline Markdown syntax stripped.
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
/// Unsupported structures (such as tables or raw HTML blocks) degrade cleanly
/// into regular paragraphs without failing.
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
                    inline_markdown: String::new(),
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
                inline_markdown: String::new(),
                plain_text: String::new(),
            });
            i += 1;
            continue;
        }

        // ATX Heading (#, ##, ###...).
        if let Some((kind, content)) = parse_atx_heading(trimmed) {
            list_indents.clear();
            let plain = strip_inline_markdown(&content);
            if !plain.is_empty() {
                blocks.push(MarkdownBlock {
                    kind,
                    depth: 0,
                    marker: String::new(),
                    inline_markdown: content,
                    plain_text: plain,
                });
            }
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
            let plain = strip_inline_markdown(&joined);
            if !plain.is_empty() {
                blocks.push(MarkdownBlock {
                    kind: MarkdownBlockKind::Quote,
                    depth: 0,
                    marker: String::new(),
                    inline_markdown: joined,
                    plain_text: plain,
                });
            }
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
            let plain = strip_inline_markdown(&joined);
            if !plain.is_empty() {
                blocks.push(MarkdownBlock {
                    kind: item.kind,
                    depth,
                    marker: item.marker,
                    inline_markdown: joined,
                    plain_text: plain,
                });
            }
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
        let plain = strip_inline_markdown(&joined);
        if !plain.is_empty() {
            blocks.push(MarkdownBlock {
                kind: MarkdownBlockKind::Paragraph,
                depth: 0,
                marker: String::new(),
                inline_markdown: joined,
                plain_text: plain,
            });
        }
    }

    blocks
}

/// Strip common inline Markdown control characters (`**`, `__`, `*`, `~~`,
/// `` ` ``, `[label](url)`, `![alt](url)`, backslash escapes) into clean plain
/// text suitable for headings and rich-text fallbacks.
pub fn strip_inline_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Escaped ASCII punctuation (e.g. `\*`, `\[`).
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = input[i + 1..].chars().next().unwrap();
            if next.is_ascii_punctuation() {
                out.push(next);
                i += 1 + next.len_utf8();
                continue;
            }
        }

        // Inline code span: emit raw code content without backticks.
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_count = i - start;
            if let Some(rel_end) = find_matching_backticks(&input[i..], tick_count) {
                out.push_str(input[i..i + rel_end].trim());
                i += rel_end + tick_count;
                continue;
            }
            out.push_str(&input[start..i]);
            continue;
        }

        // Inline image `![alt](url)` -> `alt`.
        if bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some((alt, consumed)) = parse_markdown_link_or_image(&input[i + 1..]) {
                out.push_str(&strip_inline_markdown(&alt));
                i += 1 + consumed;
                continue;
            }
        }

        // Inline link `[label](url)` -> `label`.
        if bytes[i] == b'[' {
            if let Some((label, consumed)) = parse_markdown_link_or_image(&input[i..]) {
                out.push_str(&strip_inline_markdown(&label));
                i += consumed;
                continue;
            }
        }

        // Paired `***` / `___` bold+italic markers (must precede `**` / `__`).
        if (bytes[i] == b'*' || bytes[i] == b'_')
            && bytes.get(i + 1) == Some(&bytes[i])
            && bytes.get(i + 2) == Some(&bytes[i])
        {
            let delim = &input[i..i + 3];
            if let Some(rel_end) = input[i + 3..].find(delim) {
                let inner = &input[i + 3..i + 3 + rel_end];
                out.push_str(&strip_inline_markdown(inner));
                i += 6 + rel_end;
                continue;
            }
        }

        // Paired `**`, `__`, `~~` markers.
        if (bytes[i] == b'*' || bytes[i] == b'_' || bytes[i] == b'~')
            && bytes.get(i + 1) == Some(&bytes[i])
        {
            let delim = &input[i..i + 2];
            if let Some(rel_end) = input[i + 2..].find(delim) {
                let inner = &input[i + 2..i + 2 + rel_end];
                out.push_str(&strip_inline_markdown(inner));
                i += 4 + rel_end;
                continue;
            }
        }

        // Single `*` emphasis (preserve standalone multiplication like `3 * 4`).
        if bytes[i] == b'*' {
            if let Some(rel_end) = input[i + 1..].find('*') {
                let inner = &input[i + 1..i + 1 + rel_end];
                if !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') {
                    out.push_str(&strip_inline_markdown(inner));
                    i += 2 + rel_end;
                    continue;
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out.trim().to_string()
}

/// Find the byte offset of the matching closing backtick run of exact length `tick_count`.
pub fn find_matching_backticks(haystack: &str, tick_count: usize) -> Option<usize> {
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

/// Parse a Markdown `[label](url)` segment starting at byte 0, returning `(label, consumed_bytes)`.
pub fn parse_markdown_link_or_image(s: &str) -> Option<(String, usize)> {
    if !s.starts_with('[') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut close_bracket = None;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close_bracket = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let close_bracket = close_bracket?;
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }
    let mut paren_depth = 0usize;
    let mut close_paren = None;
    for (idx, &b) in bytes.iter().enumerate().skip(close_bracket + 1) {
        match b {
            b'(' => paren_depth += 1,
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                if paren_depth == 0 {
                    close_paren = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let close_paren = close_paren?;
    let label = s[1..close_bracket].to_string();
    Some((label, close_paren + 1))
}

struct ParsedListItem<'a> {
    kind: MarkdownBlockKind,
    indent: usize,
    marker: String,
    content: &'a str,
}

fn starts_new_block(raw_line: &str, trimmed: &str) -> bool {
    detect_code_fence(trimmed).is_some()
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
    // CommonMark forbids backticks in a backtick fence's info string; this also
    // prevents single-line triple-backtick inline code (e.g. ```foo```) from
    // being misparsed as an unclosed fenced code block.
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
    // Strip optional closing `###` sequence when preceded by whitespace.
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

    // Unordered list marker: `- `, `* `, `+ `.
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

    // Ordered list marker: `1. ` or `1) ` (up to 4 digits).
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=4).contains(&digits) {
        let after_digits = &rest[digits..];
        if (after_digits.starts_with(". ") || after_digits.starts_with(") "))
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

/// Map arbitrary editor indentation (2-space, 3-space, or 4-space) onto clean
/// monotonic visual nesting depths `0..=MAX_LIST_DEPTH`.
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
        assert!(blocks[3].inline_markdown.contains("**多服务商模型管理"));

        assert_eq!(blocks[4].kind, MarkdownBlockKind::Bullet);
        assert_eq!(blocks[4].depth, 1);

        assert_eq!(blocks[5].kind, MarkdownBlockKind::Bullet);
        assert_eq!(blocks[5].depth, 1);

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
    fn strip_inline_markdown_removes_markers_and_preserves_literals() {
        assert_eq!(
            strip_inline_markdown("**加粗** 与 `code` 及 [链接](https://example.com)"),
            "加粗 与 code 及 链接"
        );
        assert_eq!(
            strip_inline_markdown("保留 3 * 4 乘法与 \\*转义\\*"),
            "保留 3 * 4 乘法与 *转义*"
        );
        assert_eq!(
            strip_inline_markdown("图片 ![icon](https://example.com/a.png) 文本"),
            "图片 icon 文本"
        );
        assert_eq!(
            strip_inline_markdown("***粗斜体*** 与 ___下划线粗斜体___"),
            "粗斜体 与 下划线粗斜体"
        );
    }

    #[test]
    fn heading_levels_and_closing_hashes_parse_cleanly() {
        let blocks = parse_markdown("#### 四级标题 ####\n#NotHeading");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].kind, MarkdownBlockKind::Heading3);
        assert_eq!(blocks[0].plain_text, "四级标题");
        assert_eq!(blocks[1].kind, MarkdownBlockKind::Paragraph);
        assert_eq!(blocks[1].plain_text, "#NotHeading");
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
}
