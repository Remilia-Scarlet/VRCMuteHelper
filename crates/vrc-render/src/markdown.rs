//! Slint UI adapter for [`vrc_core::markdown`].
//!
//! Converts structured [`vrc_core::markdown::MarkdownBlock`] / [`InlineNode`] trees produced by
//! `vrc_core::markdown::parse_markdown` into Slint [`MarkdownBlockItem`] models
//! consumed by `ui/components/markdown_view.slint` (`MarkdownView`).

use slint::{ModelRc, SharedString, StyledText, VecModel};
use vrc_core::markdown::{max_backtick_run, parse_markdown, InlineNode, MarkdownBlockKind};

use crate::MarkdownBlockItem;

/// Parse a Markdown document into a Slint model for `MarkdownView`.
///
/// Inline syntax trees inside paragraphs, list items, and block quotes are
/// recursively serialized into Slint's safe inline Markdown subset and parsed
/// via `slint::StyledText::from_markdown`, with a clean plain-text fallback.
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
                    build_inline_styled_text(&block.inlines, &block.plain_text)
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

/// Convert a parsed [`InlineNode`] tree into a Slint [`StyledText`], falling
/// back to `StyledText::from_plain_text(plain_fallback)` if Slint rejects any
/// edge-case syntax.
pub fn build_inline_styled_text(inlines: &[InlineNode], plain_fallback: &str) -> StyledText {
    let slint_md = inlines_to_slint_markdown(inlines);
    StyledText::from_markdown(&slint_md)
        .unwrap_or_else(|_| StyledText::from_plain_text(plain_fallback))
}

/// Recursively serialize an [`InlineNode`] syntax tree into a single-paragraph
/// Markdown string within Slint's supported `StyledText` subset:
/// - Leaf `Text` nodes escape `<` as `&lt;` and other ASCII punctuation with `\`,
///   so arbitrary text (like `>500ms` or `Vec<String>`) can never trigger block
///   constructs or unsupported HTML tags.
/// - `Code` nodes are highlighted with `<font color="#7dd3fc">` for dark UI legibility.
/// - `Strong` / `Emphasis` / `Strike` preserve their tree boundaries (avoiding
///   split-span `****` collisions) and insert `\u{200B}` inside delimiters next
///   to punctuation so Slint's CommonMark parser applies CJK emphasis cleanly.
pub(crate) fn inlines_to_slint_markdown(inlines: &[InlineNode]) -> String {
    let mut out = String::new();
    write_nodes(inlines, &mut out);
    out
}

fn write_nodes(nodes: &[InlineNode], out: &mut String) {
    for node in nodes {
        match node {
            InlineNode::Text(text) => escape_slint_markdown_text(text, out),
            InlineNode::Code(code) => {
                let ticks = "`".repeat(max_backtick_run(code) + 1);
                let pad = code.starts_with('`')
                    || code.ends_with('`')
                    || (code.starts_with(' ')
                        && code.ends_with(' ')
                        && code.bytes().any(|b| b != b' '));
                out.push_str("<font color=\"#7dd3fc\">");
                out.push_str(&ticks);
                if pad {
                    out.push(' ');
                }
                out.push_str(code);
                if pad {
                    out.push(' ');
                }
                out.push_str(&ticks);
                out.push_str("</font>");
            }
            InlineNode::Strong(children) => {
                // Emit a single `***` wrapper for `Strong([Emphasis(grand)])`.
                if let [InlineNode::Emphasis(grand)] = children.as_slice() {
                    write_delimited(grand, "***", out);
                } else {
                    write_delimited(children, "**", out);
                }
            }
            InlineNode::Emphasis(children) => write_delimited(children, "*", out),
            InlineNode::Strike(children) => write_delimited(children, "~~", out),
            InlineNode::Link { url, children } => {
                // Hoist a sole outer `Strong` outside `[...](url)` so Slint's
                // `StyledText` parser attaches the URL to the link span cleanly.
                if let [InlineNode::Strong(inner)] = children.as_slice() {
                    let mut link_buf = String::new();
                    write_link(url, inner, &mut link_buf);
                    write_wrapped_str(&link_buf, "**", out);
                } else {
                    write_link(url, children, out);
                }
            }
        }
    }
}

fn write_link(url: &str, children: &[InlineNode], out: &mut String) {
    let mut label = String::new();
    write_nodes(children, &mut label);
    out.push('[');
    out.push_str(&label);
    out.push_str("](");
    escape_link_destination(url, out);
    out.push(')');
}

fn write_delimited(children: &[InlineNode], delim: &str, out: &mut String) {
    let mut inner = String::new();
    write_nodes(children, &mut inner);
    if inner.is_empty() {
        return;
    }
    write_wrapped_str(&inner, delim, out);
}

fn write_wrapped_str(inner: &str, delim: &str, out: &mut String) {
    let dch = delim.chars().next().unwrap();
    // Separate adjacent runs of the same delimiter character (e.g. `**a**` + `*b*`).
    if out.ends_with(dch) {
        out.push('\u{200B}');
    }
    // Guard non-alphanumeric boundaries (punctuation, HTML tags, brackets, or
    // edge whitespace) with a zero-width space so Slint's CommonMark/GFM parser
    // always recognizes flanking delimiters (`**`, `*`, `~~`) next to CJK text.
    let need_lead_zws = inner.chars().next().is_some_and(|c| !c.is_alphanumeric());
    let need_trail_zws = inner.chars().last().is_some_and(|c| !c.is_alphanumeric());

    out.push_str(delim);
    if need_lead_zws {
        out.push('\u{200B}');
    }
    out.push_str(inner);
    if need_trail_zws {
        out.push('\u{200B}');
    }
    out.push_str(delim);
}

fn escape_slint_markdown_text(text: &str, out: &mut String) {
    for ch in text.chars() {
        if ch == '<' {
            out.push_str("&lt;");
        } else if ch.is_ascii_punctuation() {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
}

fn escape_link_destination(url: &str, out: &mut String) {
    for ch in url.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            c if c.is_whitespace() => out.push_str("%20"),
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use slint::Model;

    use super::*;

    #[test]
    fn slint_styled_text_accepts_all_parsed_inline_markdown_edge_cases() {
        let samples = [
            "控制台「模型设置」新增 **管理服务商** 弹窗",
            "新增**「模型设置」**弹窗与**OpenAI：**支持",
            "计算 2 ** 3 后新增**「设置」**与***「粗斜体」***和~~「旧项」~~",
            "**[GitHub](https://github.com)发布**与**`config.json`配置**及**粗体***斜体*",
            "*斜体***粗体**与**a****b**及~~a~~~~b~~",
            "__修复 foo__bar 异常__与*查看 [glob](https://example.com/a*b) 文档*",
            "[outer [inner](https://a.com)](https://b.com)与**<!-- c --> hello**",
            "路径 `/audio/transcriptions` 与 `config.json`（保留 Vec<String> 泛型）",
            "支持 *斜体*、~~删除线~~ 与 [发布页](https://github.com/Remilia-Scarlet/VRCMuteHelper)",
            "带括号链接 [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language)) 与 [`code`](https://example.com)",
            "含图片 ![logo](https://example.com/logo.png) 的说明",
            "含 <tag> 占位符的 `expanded_assets/<tag>` 链接",
            "未闭合反引号 `abc 后接新增**「设置」**弹窗",
            "**OpenAI 兼容 `/audio/transcriptions` 分句转写**协议",
            "双反引号 ``code`with`tick`` 后接新增**「设置」**弹窗",
            "- >500ms 静音自动 **断句** 并保留 `config.json`",
            "- 1. 列表内嵌序号前缀与 `code`",
            "- ---",
            "- ```inline",
            "- #### 四级前缀",
            r"转义反引号 \`code\` 与 **加粗** 共存",
            r"转义尖括号 expanded_assets/\<tag> 与双反斜杠 C:\\`config.json`",
            r"转义图片前缀 \![logo](https://example.com/logo.png)",
        ];

        for sample in samples {
            let blocks = parse_markdown(sample);
            assert!(!blocks.is_empty(), "expected block for: {sample}");
            let slint_md = inlines_to_slint_markdown(&blocks[0].inlines);
            let parsed = StyledText::from_markdown(&slint_md);
            assert!(
                parsed.is_ok(),
                "Slint StyledText failed to parse serialized markdown:\nraw: {sample}\nslint_md: {slint_md}\nerr: {:?}",
                parsed.err()
            );
        }
    }

    #[test]
    fn nested_tree_avoids_four_star_collisions_and_applies_cjk_bold() {
        let blocks = parse_markdown("**[GitHub](https://github.com)发布**与**`config.json`配置**");
        let slint_md = inlines_to_slint_markdown(&blocks[0].inlines);
        assert!(
            !slint_md.contains("****"),
            "tree serialization must not split bold into adjacent ****: {slint_md}"
        );
        assert!(StyledText::from_markdown(&slint_md).is_ok(), "{slint_md}");

        let cjk_blocks = parse_markdown("新增**「模型设置」**弹窗");
        let cjk_md = inlines_to_slint_markdown(&cjk_blocks[0].inlines);
        assert!(cjk_md.contains("**\u{200B}「模型设置」\u{200B}**"), "{cjk_md}");
        let parsed = StyledText::from_markdown(&cjk_md).expect("cjk bold must parse");
        assert_ne!(
            parsed,
            StyledText::from_plain_text(&cjk_md),
            "CJK bold delimiters must be applied rather than rendered literally"
        );

        let strike_blocks = parse_markdown("和~~「旧项」~~测试");
        let strike_md = inlines_to_slint_markdown(&strike_blocks[0].inlines);
        assert!(strike_md.contains("~~\u{200B}「旧项」\u{200B}~~"), "{strike_md}");
        let strike_parsed = StyledText::from_markdown(&strike_md).expect("cjk strike must parse");
        assert_ne!(
            strike_parsed,
            StyledText::from_plain_text(&strike_md),
            "CJK strikethrough delimiters must be applied rather than rendered literally"
        );

        let adj_blocks = parse_markdown("**粗体***斜体*与*斜体***粗体**");
        let adj_md = inlines_to_slint_markdown(&adj_blocks[0].inlines);
        assert_eq!(adj_md, "**粗体**\u{200B}*斜体*与*斜体*\u{200B}**粗体**");
        let adj_parsed = StyledText::from_markdown(&adj_md).expect("adjacent emphasis must parse");
        assert_ne!(
            adj_parsed,
            StyledText::from_plain_text(&adj_md),
            "adjacent emphasis delimiters must be applied cleanly"
        );

        let comment_bold_blocks = parse_markdown("前缀**<!-- c --> hello**后缀");
        let comment_bold_md = inlines_to_slint_markdown(&comment_bold_blocks[0].inlines);
        assert!(comment_bold_md.contains("**\u{200B} hello**"), "{comment_bold_md}");
        let comment_bold_parsed =
            StyledText::from_markdown(&comment_bold_md).expect("comment-trimmed bold must parse");
        assert_ne!(
            comment_bold_parsed,
            StyledText::from_plain_text(&comment_bold_md),
            "leading space inside bold must still apply formatting"
        );
    }

    #[test]
    fn bullet_with_leading_angle_comparison_keeps_bullet_and_parses_in_slint() {
        let blocks = parse_markdown("- >500ms 静音自动 **断句**");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, MarkdownBlockKind::Bullet);
        let slint_md = inlines_to_slint_markdown(&blocks[0].inlines);
        assert!(slint_md.starts_with(r"\>500ms"), "{slint_md}");
        assert!(slint_md.contains("**断句**"), "{slint_md}");
        assert!(StyledText::from_markdown(&slint_md).is_ok(), "{slint_md}");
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
