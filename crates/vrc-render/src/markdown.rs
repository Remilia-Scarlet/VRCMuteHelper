//! Slint UI adapter for [`vrc_core::markdown`].
//!
//! Converts generic [`MarkdownBlock`] trees into Slint [`MarkdownBlockItem`]
//! models consumed by `ui/components/markdown_view.slint` (`MarkdownView`),
//! applying Slint-specific inline sanitization and safe plain-text fallbacks.

use slint::{ModelRc, SharedString, StyledText, VecModel};
use vrc_core::markdown::{
    find_matching_backticks, parse_markdown, parse_markdown_link_or_image, MarkdownBlockKind,
};

use crate::MarkdownBlockItem;

/// Parse a Markdown document into a Slint model for `MarkdownView`.
///
/// Inline Markdown inside paragraphs, list items, and block quotes is parsed
/// via `slint::StyledText::from_markdown` after escaping constructs Slint does
/// not support (such as stray `<tag>` literals or inline images). Any block
/// that still fails inline parsing falls back cleanly to plain text so the
/// viewer never errors or drops content.
pub fn build_markdown_model(markdown: &str) -> ModelRc<MarkdownBlockItem> {
    let blocks = parse_markdown(markdown);
    let items: Vec<MarkdownBlockItem> = blocks
        .into_iter()
        .map(|block| {
            let styled_text = match block.kind {
                MarkdownBlockKind::Divider
                | MarkdownBlockKind::CodeBlock
                | MarkdownBlockKind::Heading1
                | MarkdownBlockKind::Heading2
                | MarkdownBlockKind::Heading3 => StyledText::default(),
                MarkdownBlockKind::Paragraph
                | MarkdownBlockKind::Bullet
                | MarkdownBlockKind::Ordered
                | MarkdownBlockKind::Quote => {
                    build_inline_styled_text(&block.inline_markdown, &block.plain_text)
                }
            };
            MarkdownBlockItem {
                kind: block.kind as i32,
                depth: i32::from(block.depth),
                marker: SharedString::from(block.marker),
                styled_text,
                plain_text: SharedString::from(block.plain_text),
            }
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

/// Convert a single inline Markdown string into a Slint [`StyledText`], falling
/// back to `StyledText::from_plain_text(plain_fallback)` if Slint rejects any
/// edge-case syntax.
pub fn build_inline_styled_text(inline_md: &str, plain_fallback: &str) -> StyledText {
    let sanitized = sanitize_inline_markdown_for_slint(inline_md);
    StyledText::from_markdown(&sanitized)
        .unwrap_or_else(|_| StyledText::from_plain_text(plain_fallback))
}

/// Sanitize a single-block inline Markdown string for Slint's strict
/// `StyledText::from_markdown` parser:
/// - Highlights inline code spans with `<font color="#7dd3fc">` for dark UI legibility.
/// - Degrades inline images `![alt](url)` to plain `alt` text (Slint rejects images).
/// - Escapes raw `<` outside backticks so literals like `Vec<String>` or `/<tag>`
///   do not trigger `UnsupportedHtmlTag`.
/// - Escapes accidental leading block markers (`# `, `- `, `> `) inside a paragraph.
/// - Inserts a zero-width space outside `**` at CJK + punctuation boundaries where
///   strict CommonMark delimiter flanking rules would otherwise fail.
pub(crate) fn sanitize_inline_markdown_for_slint(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        // Preserve backslash-escaped characters verbatim so `\`code\`` or `\![alt](url)`
        // are not misparsed as code spans or images. Convert `\<` to `&lt;` instead of
        // `\&lt;` because `\&` would block CommonMark entity decoding.
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = input[i + 1..].chars().next().unwrap();
            if next == '<' {
                out.push_str("&lt;");
            } else {
                out.push('\\');
                out.push(next);
            }
            i += 1 + next.len_utf8();
            continue;
        }

        // Inline code span: `...` or ``...``
        if bytes[i] == b'`' {
            let tick_start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_count = i - tick_start;
            let ticks = &input[tick_start..i];

            if let Some(rel_end) = find_matching_backticks(&input[i..], tick_count) {
                let code_inner = &input[i..i + rel_end];
                out.push_str("<font color=\"#7dd3fc\">");
                out.push_str(ticks);
                out.push_str(code_inner);
                out.push_str(ticks);
                out.push_str("</font>");
                i += rel_end + tick_count;
                continue;
            } else {
                for _ in 0..tick_count {
                    out.push_str("\\`");
                }
                continue;
            }
        }

        // Inline image `![alt](url)` -> plain `alt`.
        if bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some((alt, consumed)) = parse_markdown_link_or_image(&input[i + 1..]) {
                out.push_str(&alt.replace('<', "&lt;"));
                i += 1 + consumed;
                continue;
            }
        }

        // Escape raw `<` outside code spans to avoid Slint's `UnsupportedHtmlTag`.
        if bytes[i] == b'<' {
            out.push_str("&lt;");
            i += 1;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    let trimmed = out.trim_start();
    let escaped_prefix = escape_leading_block_triggers(trimmed);

    fix_cjk_bold_delimiters(&escaped_prefix)
}

/// Prevent inline text inside a paragraph, list item, or quote from being
/// re-interpreted by Slint's Markdown parser as a nested block construct
/// (heading, list, ordered list, blockquote, horizontal rule, or code fence).
fn escape_leading_block_triggers(trimmed: &str) -> String {
    // Heading (`# `..`###### `), unordered list (`- `, `* `, `+ `), blockquote (`> `).
    let leading_hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&leading_hashes)
        && trimmed
            .as_bytes()
            .get(leading_hashes)
            .is_some_and(|&b| b == b' ' || b == b'\t')
    {
        return format!("\\{trimmed}");
    }
    if trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || trimmed.starts_with("> ")
        || trimmed.starts_with("```")
        || trimmed.starts_with("~~~")
    {
        return format!("\\{trimmed}");
    }
    // Horizontal rule (`---`, `***`, `___`).
    if trimmed.len() >= 3 {
        let non_ws: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        if non_ws.len() >= 3
            && matches!(non_ws[0], '-' | '*' | '_')
            && non_ws.iter().all(|&c| c == non_ws[0])
        {
            return format!("\\{trimmed}");
        }
    }
    // Ordered list marker (`1. ` or `1) `): escape the `.` or `)` separator.
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits) {
        let after = &trimmed[digits..];
        if after.starts_with(". ") || after.starts_with(") ") {
            return format!("{}\\{}", &trimmed[..digits], after);
        }
    }
    trimmed.to_string()
}

/// Insert `\u{200B}` outside `**` when strict CommonMark punctuation-flanking
/// rules would fail on CJK text (e.g. `新增**「设置」**弹窗` or `支持**OpenAI：**说明`),
/// properly skipping backslash escapes, multi-backtick code spans, and HTML tags.
fn fix_cjk_bold_delimiters(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_bold = false;
    let mut in_tag = false;
    let bytes = s.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if in_tag {
            let ch = s[i..].chars().next().unwrap();
            if ch == '>' {
                in_tag = false;
            }
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // Preserve backslash-escaped characters verbatim (including `\`` and `\*`).
        if b == b'\\' && i + 1 < bytes.len() {
            let next = s[i + 1..].chars().next().unwrap();
            out.push('\\');
            out.push(next);
            i += 1 + next.len_utf8();
            continue;
        }
        if b == b'<' {
            in_tag = true;
            out.push('<');
            i += 1;
            continue;
        }
        // Skip complete inline code spans (single or multi-backtick) verbatim.
        if b == b'`' {
            let tick_start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let tick_count = i - tick_start;
            out.push_str(&s[tick_start..i]);
            if let Some(rel_end) = find_matching_backticks(&s[i..], tick_count) {
                let end = i + rel_end + tick_count;
                out.push_str(&s[i..end]);
                i = end;
            }
            continue;
        }
        if b == b'*' && bytes.get(i + 1) == Some(&b'*') {
            let prev_char = out.chars().last();
            let next_char = s[i + 2..].chars().next();
            if !in_bold {
                if prev_char.is_some_and(char::is_alphanumeric)
                    && next_char.is_some_and(is_cjk_or_ascii_punct)
                {
                    out.push('\u{200B}');
                }
                out.push_str("**");
                in_bold = true;
            } else {
                out.push_str("**");
                if prev_char.is_some_and(is_cjk_or_ascii_punct)
                    && next_char.is_some_and(char::is_alphanumeric)
                {
                    out.push('\u{200B}');
                }
                in_bold = false;
            }
            i += 2;
            continue;
        }

        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_cjk_or_ascii_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(
            c,
            '（' | '）'
                | '「'
                | '」'
                | '『'
                | '』'
                | '【'
                | '】'
                | '《'
                | '》'
                | '，'
                | '。'
                | '：'
                | '；'
                | '！'
                | '？'
                | '、'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

#[cfg(test)]
mod tests {
    use slint::Model;

    use super::*;

    #[test]
    fn slint_styled_text_accepts_sanitized_inline_markdown_with_cjk_code_and_angles() {
        let samples = [
            "控制台「模型设置」新增 **管理服务商** 弹窗",
            "新增**「模型设置」**弹窗与**OpenAI：**支持",
            "路径 `/audio/transcriptions` 与 `config.json`（保留 Vec<String> 泛型）",
            "支持 *斜体*、~~删除线~~ 与 [发布页](https://github.com/Remilia-Scarlet/VRCMuteHelper)",
            "含图片 ![logo](https://example.com/logo.png) 的说明",
            "含 <tag> 占位符的 `expanded_assets/<tag>` 链接",
            "未闭合反引号 `abc 后接新增**「设置」**弹窗",
            "**OpenAI 兼容 `/audio/transcriptions` 分句转写**协议",
            "双反引号 ``code`with`tick`` 后接新增**「设置」**弹窗",
            "1. 列表内嵌序号前缀",
            "---",
            "```inline",
            "#### 四级前缀",
            r"转义反引号 \`code\` 与 **加粗** 共存",
            r"转义尖括号 expanded_assets/\<tag> 与双反斜杠 C:\\`config.json`",
            r"转义图片前缀 \![logo](https://example.com/logo.png)",
        ];

        for sample in samples {
            let sanitized = sanitize_inline_markdown_for_slint(sample);
            let parsed = StyledText::from_markdown(&sanitized);
            assert!(
                parsed.is_ok(),
                "Slint StyledText failed to parse sanitized inline markdown:\nraw: {sample}\nsanitized: {sanitized}\nerr: {:?}",
                parsed.err()
            );
        }
    }

    #[test]
    fn sanitize_inline_preserves_backslash_escapes_without_breaking_font_tags() {
        let escaped_ticks = sanitize_inline_markdown_for_slint(r"使用 \`code\` 与 **加粗**");
        assert!(
            !escaped_ticks.contains("<font"),
            "escaped backticks must not be wrapped in <font>: {escaped_ticks}"
        );
        assert!(escaped_ticks.contains(r"\`code\`"), "{escaped_ticks}");

        let escaped_angle = sanitize_inline_markdown_for_slint(r"expanded_assets/\<tag>");
        assert_eq!(escaped_angle, "expanded_assets/&lt;tag>");

        let escaped_backslash_before_code =
            sanitize_inline_markdown_for_slint(r"C:\\`config.json`");
        assert!(
            escaped_backslash_before_code
                .contains(r##"C:\\<font color="#7dd3fc">`config.json`</font>"##),
            "{escaped_backslash_before_code}"
        );
    }

    #[test]
    fn build_markdown_model_populates_rows_for_all_block_kinds() {
        let md = "# v1.2.0\n\n---\n\n## 新增\n\n- 一级\n  - 二级 `code`\n\n1. 第一步\n\n> 提示\n\n```\nraw\n```\n\n正文";
        let model = build_markdown_model(md);
        assert_eq!(model.row_count(), 9);
        assert_eq!(model.row_data(0).unwrap().kind, MarkdownBlockKind::Heading1 as i32);
        assert_eq!(model.row_data(1).unwrap().kind, MarkdownBlockKind::Divider as i32);
        assert_eq!(model.row_data(2).unwrap().kind, MarkdownBlockKind::Heading2 as i32);
        assert_eq!(model.row_data(3).unwrap().depth, 0);
        assert_eq!(model.row_data(4).unwrap().depth, 1);
        assert_eq!(model.row_data(5).unwrap().marker.as_str(), "1.");
        assert_eq!(model.row_data(6).unwrap().kind, MarkdownBlockKind::Quote as i32);
        assert_eq!(model.row_data(7).unwrap().kind, MarkdownBlockKind::CodeBlock as i32);
        assert_eq!(model.row_data(8).unwrap().kind, MarkdownBlockKind::Paragraph as i32);
    }
}
