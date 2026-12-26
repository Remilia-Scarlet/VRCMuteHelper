//! Lightweight HTML-fragment-to-Markdown converter.
//!
//! Normalizes rendered HTML fragments (such as GitHub `.markdown-body` output)
//! back into the curated Markdown subset consumed by [`super::parse_markdown`],
//! preserving headings, nested unordered/ordered lists, bold/italic/strike,
//! inline code, external links, block quotes, horizontal rules, and code blocks.

use super::max_backtick_run;

#[derive(Debug, Clone, Copy)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

#[derive(Debug, Clone)]
enum InlineKind {
    Strong,
    Emphasis,
    Strike,
    Code,
    Link(Option<String>),
    Quote,
    Pre,
}

#[derive(Debug, Clone)]
struct InlineFrame {
    kind: InlineKind,
    buf: String,
}

/// Convert an HTML fragment into normalized Markdown.
///
/// Non-content subtrees (`<svg>`, `<script>`, `<style>`) and empty anchor tags
/// (such as GitHub heading permalink icons) are dropped cleanly. Malformed or
/// unclosed tags degrade gracefully without losing text content.
pub fn html_to_markdown(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut list_stack: Vec<ListKind> = Vec::new();
    let mut inline_stack: Vec<InlineFrame> = Vec::new();
    let mut skip_depth: usize = 0;
    // Keeps an immediate `<p>` inside `<li>` on the same line as its bullet marker.
    let mut li_just_opened = false;
    let mut in_heading = false;

    let mut chars = html.char_indices().peekable();
    while let Some((start_idx, ch)) = chars.next() {
        if ch == '<' {
            // Skip HTML comments (`<!-- ... -->`).
            if html[start_idx..].starts_with("<!--") {
                if let Some(rel_end) = html[start_idx + 4..].find("-->") {
                    let target = start_idx + 4 + rel_end + 3;
                    while chars.peek().is_some_and(|&(idx, _)| idx < target) {
                        chars.next();
                    }
                    continue;
                }
            }

            // Read tag contents up to closing `>`, respecting quoted attribute values.
            let mut raw_tag = String::new();
            let mut quote: Option<char> = None;
            for (_, tc) in chars.by_ref() {
                if let Some(q) = quote {
                    if tc == q {
                        quote = None;
                    }
                    raw_tag.push(tc);
                } else if tc == '"' || tc == '\'' {
                    quote = Some(tc);
                    raw_tag.push(tc);
                } else if tc == '>' {
                    break;
                } else {
                    raw_tag.push(tc);
                }
            }

            let trimmed_tag = raw_tag.trim();
            if trimmed_tag.is_empty() || trimmed_tag.starts_with('!') {
                continue;
            }
            let is_closing = trimmed_tag.starts_with('/');
            let is_self_closing = trimmed_tag.ends_with('/');
            let tag_body = trimmed_tag
                .trim_start_matches('/')
                .trim_end_matches('/')
                .trim();
            let tag_name = tag_body
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();

            if matches!(tag_name.as_str(), "svg" | "script" | "style") {
                if is_closing {
                    skip_depth = skip_depth.saturating_sub(1);
                } else if !is_self_closing {
                    skip_depth += 1;
                }
                continue;
            }
            if skip_depth > 0 {
                continue;
            }

            // Inside `<pre>`, ignore inner HTML tags except `</pre>`, `<br>`, and an
            // enclosing `</blockquote>` so syntax spans or embedded tags never inject
            // Markdown markers while malformed unclosed `<pre>` still recovers.
            if is_in_pre(&inline_stack) && !(is_closing && tag_name == "blockquote") {
                match (is_closing, tag_name.as_str()) {
                    (true, "pre") => {
                        if let Some(frame) =
                            pop_matching_frame(&mut inline_stack, |k| matches!(k, InlineKind::Pre))
                        {
                            let target = current_output_mut(&mut out, &mut inline_stack);
                            let code = frame.buf.trim_matches(['\r', '\n']);
                            if !code.is_empty() {
                                ensure_blank_line(target);
                                let fence = "`".repeat(max_backtick_run(code).max(2) + 1);
                                target.push_str(&fence);
                                target.push('\n');
                                target.push_str(code);
                                target.push('\n');
                                target.push_str(&fence);
                                target.push_str("\n\n");
                            }
                        }
                    }
                    (false, "br") => {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        target.push('\n');
                    }
                    _ => {}
                }
                continue;
            }

            match (is_closing, tag_name.as_str()) {
                (false, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") => {
                    let target = current_output_mut(&mut out, &mut inline_stack);
                    ensure_blank_line(target);
                    let hashes = match tag_name.as_str() {
                        "h1" => "# ",
                        "h2" => "## ",
                        _ => "### ",
                    };
                    target.push_str(hashes);
                    in_heading = true;
                    li_just_opened = false;
                }
                (true, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") => {
                    in_heading = false;
                    let target = current_output_mut(&mut out, &mut inline_stack);
                    trim_trailing_spaces_on_line(target);
                    ensure_blank_line(target);
                }

                (false, "p") => {
                    in_heading = false;
                    if !li_just_opened {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        if list_stack.is_empty() {
                            ensure_blank_line(target);
                        } else {
                            ensure_newline(target);
                        }
                    }
                    li_just_opened = false;
                }
                (true, "p") => {
                    let target = current_output_mut(&mut out, &mut inline_stack);
                    trim_trailing_spaces_on_line(target);
                    if list_stack.is_empty() {
                        ensure_blank_line(target);
                    } else {
                        ensure_newline(target);
                    }
                }

                (false, "ul") => {
                    in_heading = false;
                    if list_stack.is_empty() {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        ensure_blank_line(target);
                    }
                    list_stack.push(ListKind::Unordered);
                    li_just_opened = false;
                }
                (false, "ol") => {
                    in_heading = false;
                    if list_stack.is_empty() {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        ensure_blank_line(target);
                    }
                    let start = extract_html_attr(tag_body, "start")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .filter(|&n| n > 0)
                        .unwrap_or(1);
                    list_stack.push(ListKind::Ordered(start));
                    li_just_opened = false;
                }
                (true, "ul" | "ol") => {
                    list_stack.pop();
                    if list_stack.is_empty() {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        ensure_blank_line(target);
                    }
                }
                (false, "li") => {
                    let target = current_output_mut(&mut out, &mut inline_stack);
                    ensure_newline(target);
                    let indent = list_stack.len().saturating_sub(1) * 2;
                    for _ in 0..indent {
                        target.push(' ');
                    }
                    match list_stack.last_mut() {
                        Some(ListKind::Ordered(num)) => {
                            target.push_str(&format!("{num}. "));
                            *num += 1;
                        }
                        _ => target.push_str("- "),
                    }
                    li_just_opened = true;
                }
                (true, "li") => {
                    li_just_opened = false;
                    let target = current_output_mut(&mut out, &mut inline_stack);
                    trim_trailing_spaces_on_line(target);
                    ensure_newline(target);
                }

                (false, "br") => {
                    let target = current_output_mut(&mut out, &mut inline_stack);
                    if !target.ends_with('\n') {
                        target.push(' ');
                    }
                }
                (false, "hr") => {
                    in_heading = false;
                    let target = current_output_mut(&mut out, &mut inline_stack);
                    ensure_blank_line(target);
                    target.push_str("---\n\n");
                    li_just_opened = false;
                }

                (false, "blockquote") if !is_self_closing => {
                    in_heading = false;
                    inline_stack.push(InlineFrame {
                        kind: InlineKind::Quote,
                        buf: String::new(),
                    });
                    li_just_opened = false;
                }
                (true, "blockquote") => {
                    if let Some(frame) = pop_matching_frame(&mut inline_stack, |k| {
                        matches!(k, InlineKind::Quote)
                    }) {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        let trimmed = frame.buf.trim();
                        if !trimmed.is_empty() {
                            ensure_blank_line(target);
                            for line in trimmed.lines() {
                                let lt = line.trim();
                                if !lt.is_empty() {
                                    target.push_str("> ");
                                    target.push_str(lt);
                                    target.push('\n');
                                }
                            }
                            ensure_blank_line(target);
                        }
                    }
                }

                (false, "pre") if !is_self_closing => {
                    in_heading = false;
                    inline_stack.push(InlineFrame {
                        kind: InlineKind::Pre,
                        buf: String::new(),
                    });
                    li_just_opened = false;
                }

                (false, "strong" | "b") if !is_self_closing && !in_heading => {
                    inline_stack.push(InlineFrame {
                        kind: InlineKind::Strong,
                        buf: String::new(),
                    });
                }
                (true, "strong" | "b") if !in_heading => {
                    if let Some(frame) = pop_matching_frame(&mut inline_stack, |k| {
                        matches!(k, InlineKind::Strong)
                    }) {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        push_wrapped_inline(target, &frame.buf, "**");
                    }
                }
                (false, "em" | "i") if !is_self_closing && !in_heading => {
                    inline_stack.push(InlineFrame {
                        kind: InlineKind::Emphasis,
                        buf: String::new(),
                    });
                }
                (true, "em" | "i") if !in_heading => {
                    if let Some(frame) = pop_matching_frame(&mut inline_stack, |k| {
                        matches!(k, InlineKind::Emphasis)
                    }) {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        push_wrapped_inline(target, &frame.buf, "*");
                    }
                }
                (false, "del" | "s") if !is_self_closing && !in_heading => {
                    inline_stack.push(InlineFrame {
                        kind: InlineKind::Strike,
                        buf: String::new(),
                    });
                }
                (true, "del" | "s") if !in_heading => {
                    if let Some(frame) = pop_matching_frame(&mut inline_stack, |k| {
                        matches!(k, InlineKind::Strike)
                    }) {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        push_wrapped_inline(target, &frame.buf, "~~");
                    }
                }
                (false, "code") if !is_self_closing && !is_in_pre(&inline_stack) => {
                    inline_stack.push(InlineFrame {
                        kind: InlineKind::Code,
                        buf: String::new(),
                    });
                }
                (true, "code") if !is_in_pre(&inline_stack) => {
                    if let Some(frame) =
                        pop_matching_frame(&mut inline_stack, |k| matches!(k, InlineKind::Code))
                    {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        let leading_ws = frame.buf.starts_with(char::is_whitespace);
                        let trailing_ws = frame.buf.ends_with(char::is_whitespace);
                        let content = frame.buf.trim();
                        if !content.is_empty() {
                            if leading_ws && !target.is_empty() && !target.ends_with([' ', '\n']) {
                                target.push(' ');
                            }
                            let delim = "`".repeat(max_backtick_run(content) + 1);
                            let pad = content.starts_with('`') || content.ends_with('`');
                            target.push_str(&delim);
                            if pad {
                                target.push(' ');
                            }
                            target.push_str(content);
                            if pad {
                                target.push(' ');
                            }
                            target.push_str(&delim);
                            if trailing_ws {
                                target.push(' ');
                            }
                        } else if leading_ws && !target.is_empty() && !target.ends_with([' ', '\n'])
                        {
                            target.push(' ');
                        }
                    }
                }
                (false, "a") if !is_self_closing => {
                    let href = extract_html_attr(tag_body, "href")
                        .map(|h| decode_html_entities(h.trim()));
                    inline_stack.push(InlineFrame {
                        kind: InlineKind::Link(href),
                        buf: String::new(),
                    });
                }
                (true, "a") => {
                    if let Some(frame) = pop_matching_frame(&mut inline_stack, |k| {
                        matches!(k, InlineKind::Link(_))
                    }) {
                        let target = current_output_mut(&mut out, &mut inline_stack);
                        let leading_ws = frame.buf.starts_with(char::is_whitespace);
                        let trailing_ws = frame.buf.ends_with(char::is_whitespace);
                        let label = frame.buf.trim();
                        if !label.is_empty() {
                            if leading_ws && !target.is_empty() && !target.ends_with([' ', '\n']) {
                                target.push(' ');
                            }
                            let href = match frame.kind {
                                InlineKind::Link(h) => h,
                                _ => None,
                            };
                            let is_external = href.as_deref().is_some_and(|u| {
                                u.len() >= 7
                                    && (u.get(..8)
                                        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
                                        || u.get(..7)
                                            .is_some_and(|p| p.eq_ignore_ascii_case("http://")))
                            });
                            if is_external && !in_heading {
                                target.push('[');
                                target.push_str(label);
                                target.push_str("](");
                                target.push_str(href.as_deref().unwrap_or_default());
                                target.push(')');
                            } else {
                                target.push_str(label);
                            }
                            if trailing_ws {
                                target.push(' ');
                            }
                        } else if leading_ws && !target.is_empty() && !target.ends_with([' ', '\n'])
                        {
                            target.push(' ');
                        }
                    }
                }

                _ => {}
            }
            continue;
        }

        if skip_depth > 0 {
            continue;
        }

        // Accumulate raw text chunk until the next `<`.
        let mut end_idx = start_idx + ch.len_utf8();
        while let Some(&(next_idx, next_ch)) = chars.peek() {
            if next_ch == '<' {
                break;
            }
            end_idx = next_idx + next_ch.len_utf8();
            chars.next();
        }
        let decoded = decode_html_entities(&html[start_idx..end_idx]);
        let in_pre = is_in_pre(&inline_stack);
        // Preserve leading spaces inside inline frames (e.g. `Hello<strong> world</strong>`)
        // so the closing handler can hoist them outside the Markdown delimiter.
        let preserve_leading_ws = inline_stack
            .last()
            .is_some_and(|f| !matches!(f.kind, InlineKind::Quote | InlineKind::Pre));
        let target = current_output_mut(&mut out, &mut inline_stack);

        if in_pre {
            target.push_str(&decoded);
        } else {
            append_collapsed_html_text(target, &decoded, preserve_leading_ws);
        }
        if !decoded.trim().is_empty() {
            li_just_opened = false;
        }
    }

    // Flush any unclosed inline frames so malformed HTML never silently loses text.
    while let Some(frame) = inline_stack.pop() {
        let target = current_output_mut(&mut out, &mut inline_stack);
        target.push_str(frame.buf.trim());
    }

    normalize_markdown_lines(&out)
}

fn is_in_pre(stack: &[InlineFrame]) -> bool {
    stack.iter().any(|f| matches!(f.kind, InlineKind::Pre))
}

fn current_output_mut<'a>(out: &'a mut String, stack: &'a mut [InlineFrame]) -> &'a mut String {
    if let Some(frame) = stack.last_mut() {
        &mut frame.buf
    } else {
        out
    }
}

fn pop_matching_frame<F>(stack: &mut Vec<InlineFrame>, predicate: F) -> Option<InlineFrame>
where
    F: Fn(&InlineKind) -> bool,
{
    let pos = stack.iter().rposition(|f| predicate(&f.kind))?;
    while stack.len() - 1 > pos {
        if let Some(inner) = stack.pop() {
            if let Some(parent) = stack.last_mut() {
                parent.buf.push_str(&inner.buf);
            }
        }
    }
    stack.pop()
}

fn ensure_newline(s: &mut String) {
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
}

fn ensure_blank_line(s: &mut String) {
    if s.is_empty() || s.ends_with("\n\n") {
        return;
    }
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s.push('\n');
}

fn trim_trailing_spaces_on_line(s: &mut String) {
    while s.ends_with(' ') || s.ends_with('\t') {
        s.pop();
    }
}

/// Collapse consecutive HTML whitespace while preserving single inter-element
/// spaces (e.g. `新增 <strong>管理服务商</strong> 弹窗`). When `preserve_leading_ws`
/// is true (inside an inline element buffer), a single leading space is retained
/// so the tag closer can hoist it outside the Markdown delimiters.
fn append_collapsed_html_text(target: &mut String, text: &str, preserve_leading_ws: bool) {
    let mut prev_ws = (!preserve_leading_ws && target.is_empty())
        || target.ends_with('\n')
        || target.ends_with(' ')
        || target.ends_with('\t');

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                target.push(' ');
                prev_ws = true;
            }
        } else {
            target.push(ch);
            prev_ws = false;
        }
    }
}

/// Wrap inline text with Markdown delimiters (`**`, `*`, `~~`), hoisting outer
/// whitespace outside the delimiters so CommonMark always recognizes them.
fn push_wrapped_inline(target: &mut String, raw: &str, delim: &str) {
    let leading_ws = raw.starts_with(char::is_whitespace);
    let trailing_ws = raw.ends_with(char::is_whitespace);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        if leading_ws && !target.is_empty() && !target.ends_with([' ', '\n']) {
            target.push(' ');
        }
        return;
    }
    if leading_ws && !target.is_empty() && !target.ends_with([' ', '\n']) {
        target.push(' ');
    }
    target.push_str(delim);
    target.push_str(trimmed);
    target.push_str(delim);
    if trailing_ws {
        target.push(' ');
    }
}

fn extract_html_attr<'a>(tag_body: &'a str, attr_name: &str) -> Option<&'a str> {
    let bytes = tag_body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = &tag_body[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let value = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            let val = &tag_body[val_start..i];
            if i < bytes.len() {
                i += 1;
            }
            val
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &tag_body[val_start..i]
        };
        if name.eq_ignore_ascii_case(attr_name) {
            return Some(value);
        }
    }
    None
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            let decoded_char = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                "bull" => Some('•'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded_char {
                out.push(ch);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

/// Normalize trailing spaces and collapse repeated blank lines while preserving
/// leading indentation needed by nested lists and fenced code blocks.
fn normalize_markdown_lines(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = true;
    let mut fence_len: Option<usize> = None;

    for raw_line in raw.lines() {
        let trimmed_end = raw_line.trim_end();
        let trimmed_start = trimmed_end.trim_start();
        if let Some(open_len) = fence_len {
            let ticks = trimmed_start.bytes().take_while(|&b| b == b'`').count();
            if ticks >= open_len && trimmed_start[ticks..].trim().is_empty() {
                fence_len = None;
                lines.push(trimmed_end.to_string());
            } else {
                lines.push(raw_line.to_string());
            }
            prev_blank = false;
            continue;
        }
        let ticks = trimmed_start.bytes().take_while(|&b| b == b'`').count();
        if ticks >= 3 && !trimmed_start[ticks..].contains('`') {
            fence_len = Some(ticks);
            lines.push(trimmed_end.to_string());
            prev_blank = false;
            continue;
        }
        if trimmed_end.trim().is_empty() {
            if !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(trimmed_end.to_string());
            prev_blank = false;
        }
    }

    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_headings_nested_lists_inline_styles_links_and_quotes() {
        let html = r##"
          <div class="markdown-heading">
            <h1 class="heading-element">v1.2.0</h1>
            <a id="user-content-v120" class="anchor" href="#v120"><svg><path d="M0 0"></path></svg></a>
          </div>
          <hr>
          <h2>新增功能</h2>
          <ul>
            <li>
              <p><strong>多服务商模型管理</strong>：</p>
              <ul>
                <li>控制台「模型设置」新增 <strong>管理服务商</strong> 弹窗。</li>
                <li>支持 OpenAI 兼容 <code>/audio/transcriptions</code> &amp; <a href="https://example.com/docs">文档</a>。</li>
              </ul>
            </li>
            <li><strong>手动打字</strong>：同步 <code>/chatbox/typing</code> 气泡。</li>
          </ul>
          <blockquote><p>提示：保留原有 <code>config.json</code> 配置。</p></blockquote>
        "##;

        let md = html_to_markdown(html);
        assert!(md.contains("# v1.2.0"), "{md}");
        assert!(md.contains("---"), "{md}");
        assert!(md.contains("## 新增功能"), "{md}");
        assert!(md.contains("- **多服务商模型管理**："), "{md}");
        assert!(
            md.contains("  - 控制台「模型设置」新增 **管理服务商** 弹窗。"),
            "{md}"
        );
        assert!(md.contains("`/audio/transcriptions`"), "{md}");
        assert!(md.contains("[文档](https://example.com/docs)"), "{md}");
        assert!(md.contains("> 提示：保留原有 `config.json` 配置。"), "{md}");
        assert!(!md.contains("M0 0"), "svg content should be stripped: {md}");
    }

    #[test]
    fn ordered_lists_preserve_start_and_decode_numeric_entities() {
        let html = r#"<ol start="3"><li>First &#39;item&#39; &amp; &#x2713;</li><li>Second <em>item</em></li></ol>"#;
        assert_eq!(html_to_markdown(html), "3. First 'item' & ✓\n4. Second *item*");
    }

    #[test]
    fn unclosed_inline_tags_and_pre_blocks_do_not_drop_content() {
        let html = "<p><strong>未闭合加粗</p><pre><code>line 1\n  line 2</code></pre>";
        let md = html_to_markdown(html);
        assert!(md.contains("未闭合加粗"), "{md}");
        assert!(md.contains("```\nline 1\n  line 2\n```"), "{md}");
    }

    #[test]
    fn unclosed_pre_inside_blockquote_does_not_leak_pre_mode() {
        let html = "<blockquote><pre>raw</blockquote><p>hello   <strong>world</strong></p>";
        let md = html_to_markdown(html);
        assert!(md.contains("> raw"), "{md}");
        assert!(
            md.contains("hello **world**"),
            "whitespace collapsing and inline styles should recover after malformed pre: {md}"
        );
    }

    #[test]
    fn inline_leading_spaces_are_hoisted_outside_markdown_delimiters() {
        let html =
            r#"<p>Hello<strong> world</strong> and<a href="https://example.com"> docs</a>!</p>"#;
        assert_eq!(
            html_to_markdown(html),
            "Hello **world** and [docs](https://example.com)!"
        );
    }

    #[test]
    fn code_spans_and_pre_blocks_containing_multiple_backticks_use_longer_delimiters() {
        let html =
            "<p>Use <code>a `` b</code> and <code>`edge`</code></p><pre><code>```\ncode\n```</code></pre>";
        let md = html_to_markdown(html);
        assert!(md.contains("```a `` b```"), "{md}");
        assert!(md.contains("`` `edge` ``"), "{md}");
        assert!(md.contains("````\n```\ncode\n```\n````"), "{md}");

        let blocks = crate::markdown::parse_markdown(&md);
        assert_eq!(blocks.len(), 2, "{blocks:?}");
        assert_eq!(blocks[0].plain_text, "Use a `` b and `edge`");
        assert_eq!(blocks[1].plain_text, "```\ncode\n```");
    }

    #[test]
    fn pre_ignores_embedded_inline_tags_and_handles_crlf_and_uppercase_https_links() {
        let html = r#"<p><a href="HTTPS://example.com/docs">Docs</a></p><pre><code>\r\n<b>raw</b> <a href="https://example.com">url</a>\r\n</code></pre>"#
            .replace(r"\r\n", "\r\n");
        let md = html_to_markdown(&html);
        assert!(md.contains("[Docs](HTTPS://example.com/docs)"), "{md}");
        assert!(md.contains("```\nraw url\n```"), "{md}");
    }

    #[test]
    fn self_closing_pre_and_blockquote_do_not_leak_block_modes() {
        let html = "<pre/><blockquote/><p>hello   <strong>world</strong></p>";
        assert_eq!(html_to_markdown(html), "hello **world**");
    }
}
